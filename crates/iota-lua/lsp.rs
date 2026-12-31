//! LSP server registry, activation, and document sync (`docs/lsp.org`).
//!
//! The mechanism/policy split: `iota-lsp` implements the wire protocol
//! (framing, the actor pair, lifecycle), and this module decides *which*
//! servers exist and *when* buffers talk to them. [`LspState`] app-data
//! holds the registry that Lua populates, running instances keyed
//! `(server name, root)`, and the per-buffer sync ledger `{ uri, opened,
//! dirty, deadline, last_flushed_version }`.
//!
//! Sync is debounced full text: edits are noticed by a post-segment
//! sweep ([`note_edits`]) that compares buffer versions against the
//! ledger — the buffer's mutation path itself stays untouched — and arms
//! a deadline plus a scheduler timer that rings the doorbell. The wake
//! path ([`drain`]) pumps instance events and flushes due buffers; a
//! flush is a `clone_box` snapshot handed to the writer task, which
//! renders it to JSON off the interactive thread.
//! [`flush_before_request`] is the request barrier: send ordering
//! through the writer queue is the only synchronization.
//!
//! Position contract (`docs/lsp.org`): wire positions are line/character
//! in the negotiated encoding (UTF-16 unless the server declared
//! otherwise); internal positions are byte offsets, and the LSP document
//! version is the buffer's version at flush. Navigation converts
//! tolerantly: an out-of-range position clamps to the nearest valid one,
//! because landing near a stale or generous location is still useful.
//! Mutation does the opposite: a workspace edit, a formatting response,
//! or a completion item's edits are validated strictly and applied
//! all-or-nothing, so one malformed or overlapping entry gets the whole
//! batch refused, and the readable remainder is not applied either.

use std::cell::OnceCell;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use iota_core::buffer::{Buffer, BufferId};
use iota_core::completion::CANDIDATE_CAP;
use iota_core::edit::EditOp;
use iota_core::editor::Editor;
use iota_core::io::FileIdentity;
use iota_core::textstore::TextStore;
use iota_core::view::ViewId;
use iota_lsp::ResponseError;
use iota_lsp::instance::{
    Event, Lifecycle, RequestToken, SERVER_DIED, ServerInstance, ShutdownOutcome,
};
use iota_lsp::message::{METHOD_NOT_FOUND, RequestId};
use iota_lsp::transport::{ChildTransport, Transport};
use iota_lsp::uri::{file_uri, uri_to_path};
use mlua::{IntoLuaMulti, Lua, LuaSerdeExt};
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::buffer::BufferHandle;
use crate::diagnostics;
use crate::io_effects::{canonical_path, resolve_path};
use crate::scheduler::Scheduler;
use crate::syntax;

/// Debounce between an edit and its `didChange` flush. Servers debounce
/// analysis internally, so finer granularity gains nothing.
pub const LSP_SYNC_DEBOUNCE: Duration = Duration::from_millis(150);

/// How long a stopping server gets to answer `shutdown` and exit before it
/// is killed. Quitting waits for this, so it bounds how long a hung
/// server can delay quitting. Servers shut down in parallel, so several cost
/// no more than one.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

/// How long a server outlives its last document. Closing one file on the way
/// to the next must not cost a reindex, which takes a large project minutes;
/// past that, an unused index only takes up memory, often gigabytes of it.
const IDLE_STOP: Duration = Duration::from_secs(5 * 60);

/// The doorbell rung by the flush timer (a waker as in `syntax_jobs`).
type Waker = Arc<dyn Fn() + Send + Sync>;

/// How ensure turns a registered spec into a byte pipe. Production is
/// [`ChildTransport::spawn`]; tests substitute the in-memory scripted
/// peer, which the `Transport` trait allows.
pub type TransportFactory =
    Box<dyn Fn(&str, &[String], &Utf8Path) -> std::io::Result<Box<dyn Transport>> + Send>;

/// A server registration (`iota.lsp.register`): policy supplied entirely by
/// Lua.
struct ServerSpec {
    name: String,
    cmd: String,
    args: Vec<String>,
    languages: Vec<String>,
    root_markers: Vec<String>,
    settings: Option<Value>,
}

/// One running server: the `(name, root)`-keyed instance and the buffers
/// attached to it.
struct Instance {
    name: String,
    root: Utf8PathBuf,
    server: ServerInstance,
    buffers: Vec<BufferId>,
    /// When to stop it for having no buffers ([`IDLE_STOP`]); `None` while
    /// it has any.
    stop_at: Option<Instant>,
}

/// Per-buffer sync ledger. `opened` stays false until the instance
/// reaches `Ready`: `didOpen` follows `initialized`, and its snapshot is
/// taken at send time so that nothing typed while the server booted is
/// lost.
struct BufferSync {
    instance: u64,
    /// The attached file, resolved ([`resolve_path`]). Anything the server
    /// names is matched against it. The URI is only its spelling on the
    /// outgoing wire, since servers escape the same path differently.
    path: Utf8PathBuf,
    uri: String,
    language_id: String,
    opened: bool,
    dirty: bool,
    deadline: Option<Instant>,
    last_flushed_version: u64,
}

/// Which feature a pending request belongs to: picked at stage time, and
/// consumed at take time to choose the response normalization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestKind {
    Hover,
    Definition,
    References,
    Signature,
    Formatting,
    Rename,
    CodeAction,
    /// Follow-up minted by an action pick, never by `__request`.
    CodeActionResolve,
    /// Follow-up minted by an action pick, never by `__request`.
    ExecuteCommand,
    WorkspaceSymbol,
    Completion,
    /// Follow-up minted by an accept's finish, never by `__request`.
    CompletionResolve,
}

impl RequestKind {
    fn method(self) -> &'static str {
        match self {
            RequestKind::Hover => "textDocument/hover",
            RequestKind::Definition => "textDocument/definition",
            RequestKind::References => "textDocument/references",
            RequestKind::Signature => "textDocument/signatureHelp",
            RequestKind::Formatting => "textDocument/formatting",
            RequestKind::Rename => "textDocument/rename",
            RequestKind::CodeAction => "textDocument/codeAction",
            RequestKind::CodeActionResolve => "codeAction/resolve",
            RequestKind::ExecuteCommand => "workspace/executeCommand",
            RequestKind::WorkspaceSymbol => "workspace/symbol",
            RequestKind::Completion => "textDocument/completion",
            RequestKind::CompletionResolve => "completionItem/resolve",
        }
    }

    /// Whether responses of this kind stage edits to apply. Mutating
    /// requests broaden the flush barrier to the whole instance and snapshot
    /// flushed versions, which the guard checks at the eventual apply.
    fn mutating(self) -> bool {
        matches!(
            self,
            RequestKind::Formatting
                | RequestKind::Rename
                | RequestKind::CodeAction
                | RequestKind::CodeActionResolve
        )
    }
}

/// Fired to queue the parked command's resumption (a waiter like
/// `search_wait`'s): it sends through the dispatcher's gate and rings the
/// doorbell, never touching Lua or app-data.
type RequestWaiter = Box<dyn FnOnce() + Send>;

/// One staged request: minted by [`request_for`], resolved by the
/// pump's `Event::Response` handling, consumed by [`take_response`] on
/// the resumed segment. The payload stays here, and Lua holds only the
/// token across the park.
struct PendingLspRequest {
    instance: u64,
    request_id: RequestId,
    kind: RequestKind,
    utf16: bool,
    /// The requesting buffer. It is the implied edit target for
    /// `Formatting`, whose response carries bare `TextEdit[]` naming no
    /// document.
    buffer: Option<BufferId>,
    /// Mutating kinds only: every opened buffer of the instance and its
    /// flushed version at request time, which is what the server computed
    /// against. "Last flushed" alone would race the debounce (an edit and its
    /// flush landing mid-request make the versions equal again while the
    /// response is stale).
    /// `CompletionResolve` uses it too: the single-buffer guard anchor
    /// pinned when the accept's finish sent the resolve.
    flushed: HashMap<BufferId, u64>,
    /// `Completion` only: what the server was sent.
    completion: Option<CompletionSnapshot>,
    waiter: Option<RequestWaiter>,
    response: Option<Result<Value, ResponseError>>,
}

/// What a completion response's positions refer to, the *S* coordinates:
/// the text as it was flushed, and the byte offsets the request named in
/// it.
///
/// Every position in the response — a `textEdit` range, an
/// `additionalTextEdits` range — is a position in *this* text, not in
/// whatever the buffer holds when the response lands or when the user
/// accepts. Keeping the snapshot lets them be converted exactly; without it
/// they would be clamped against text that has since changed. The rope clone
/// is structural (`Buffer::snapshot_store`), so keeping one per in-flight
/// request costs a pointer, not a copy of the file.
struct CompletionSnapshot {
    /// The buffer version of the snapshot text, equal to the entry's
    /// `last_flushed_version`, since the request barrier flushes
    /// immediately before the send. Accept's guard short-circuits on it: an
    /// unchanged version means nothing was typed and no remapping is
    /// needed.
    version: u64,
    /// The request position's byte offset.
    head: usize,
    /// The session anchor's byte offset, where the prefix starts.
    anchor: usize,
    text: Box<dyn TextStore>,
}

/// An item's eager `additionalTextEdits`, resolved at *response* time,
/// which is the only moment their positions are unambiguous.
enum EagerExtras {
    Ready {
        /// `(start, end, text)` byte triples in the request snapshot's
        /// coordinates, ordered and known not to overlap each other or the
        /// candidate's own replaced span.
        edits: Vec<ConvertedEdit>,
        /// How far that replaced span reaches either side of the session's
        /// anchor and head. The span itself is not kept: it moves with
        /// the caret, so the accept re-derives it from the live offsets and
        /// re-checks the overlap against *that*.
        extends: (u32, u32),
    },
    /// The server's edit set could not be resolved into a coherent
    /// non-overlapping batch; the string says why, for the response-time
    /// log and for the message the accept surfaces. The candidate still
    /// completes (its main edit is what the user asked for), but its
    /// extras are dropped, and it does not fall through to a resolve round
    /// trip for edits already known bad.
    Rejected(String),
}

/// One completion response's raw items, stashed at take time (an item can
/// carry documentation and edits Lua never needs) and consumed by the
/// accept's finish, for eager `additionalTextEdits` or for the
/// `completionItem/resolve` round trip. Bounded by
/// [`MAX_COMPLETION_BATCHES`]; an evicted batch degrades accept to the
/// main edit only.
struct CompletionBatch {
    instance: u64,
    buffer: BufferId,
    utf16: bool,
    items: Vec<Value>,
    /// By item index; absent means the item carried no `additionalTextEdits`.
    eager: HashMap<usize, EagerExtras>,
    /// The coordinates `eager` is expressed in, and the reference that
    /// accept's typed-ahead remap measures against.
    snapshot: CompletionSnapshot,
}

/// Retained completion batches (FIFO): a live session references at most
/// one batch per source, so this bound only sheds batches of already-dead
/// sessions that no discard reached.
const MAX_COMPLETION_BATCHES: usize = 8;

/// The batch-level facts of one completion response, beside its items:
/// the server's `isIncomplete` (which arms the re-query consult) and
/// whether items were dropped off the end before conversion, which the
/// policy layer forwards to the store so that the panel footer is accurate.
#[derive(Clone, Copy)]
struct BatchFlags {
    incomplete: bool,
    clipped: bool,
}

/// One `TextEdit` as it came off the wire: range in the negotiated
/// encoding, converted to byte offsets only at apply time, against the
/// buffer text the version guard has just pinned.
struct WireEdit {
    start: (u64, u64),
    end: (u64, u64),
    text: String,
}

/// One file's share of a staged workspace edit.
struct StagedFileEdits {
    path: Utf8PathBuf,
    edits: Vec<WireEdit>,
    /// `Some((buffer, expected_version))` when the file was open at stage
    /// time; the all-or-nothing guard re-checks it at apply. `None` marks
    /// a gather target Lua loads into a detached buffer.
    open: Option<(BufferId, u64)>,
    /// A gather target's file as it was when the edit was staged, `None`
    /// when there was none: the gather must load that same file, since the
    /// server's positions index its text. The workspace-edit preview holds
    /// a staged edit for as long as a person takes to answer.
    disk: Option<FileIdentity>,
}

/// A workspace edit between its three stages: staged by the response,
/// populated by the gather (`__adopt`), consumed by `__apply_edit`, or
/// evicted by the C-g sweep, which closes the adopted buffers.
struct StagedEdit {
    files: Vec<StagedFileEdits>,
    utf16: bool,
    /// Detached buffers the gather created, keyed by target path. Owned by
    /// the staging so an abort (Rust or sweep) can close them.
    loaded: HashMap<Utf8PathBuf, BufferId>,
}

/// A code-action response awaiting the user's numbered pick: the raw
/// actions stay here (an action can carry a full workspace edit), and Lua
/// gets only the titles.
struct StagedActions {
    instance: u64,
    utf16: bool,
    flushed: HashMap<BufferId, u64>,
    actions: Vec<Value>,
}

struct LspState {
    scheduler: Arc<Scheduler>,
    handle: tokio::runtime::Handle,
    waker: Mutex<Waker>,
    factory: TransportFactory,
    debounce: Duration,
    idle_stop: Duration,
    registry: Vec<ServerSpec>,
    instances: HashMap<u64, Instance>,
    next_instance: u64,
    /// Servers on their way out ([`retire`]), so that quitting can wait for
    /// them.
    retiring: Vec<tokio::task::JoinHandle<()>>,
    /// The buffers left without a server because theirs could not start,
    /// keyed by the `(name, root)` it was meant to run as. `:lsp-restart`
    /// tries again for these, and they also attach once that server does
    /// start.
    waiting: HashMap<(String, Utf8PathBuf), Vec<BufferId>>,
    sync: HashMap<BufferId, BufferSync>,
    /// The resolved path each buffer had when [`ensure_buffer`] last ran,
    /// whatever came of it (`None` for a buffer without one). A save under
    /// another path re-ensures; a save under the same one does not, so a
    /// server that failed to start is not started again by every save.
    ensured: HashMap<BufferId, Option<Utf8PathBuf>>,
    next_request: u64,
    pending: HashMap<u64, PendingLspRequest>,
    staged_edits: HashMap<u64, StagedEdit>,
    staged_actions: HashMap<u64, StagedActions>,
    completion_batches: HashMap<u64, CompletionBatch>,
    /// Insertion order of `completion_batches`, for FIFO eviction.
    batch_order: std::collections::VecDeque<u64>,
}

/// Install the LSP layer with the production child-process transport
/// and the default debounce. The server calls this once at startup;
/// absent it, `iota.lsp.*` soft-fails (headless embeddings).
pub fn install(lua: &Lua, scheduler: Arc<Scheduler>) -> mlua::Result<()> {
    let factory: TransportFactory = Box::new(|cmd, args, root| {
        ChildTransport::spawn(cmd, args, root).map(|t| Box::new(t) as Box<dyn Transport>)
    });
    install_with(lua, scheduler, LSP_SYNC_DEBOUNCE, factory)
}

/// [`install`] with an explicit debounce and transport factory; tests
/// use a tiny debounce and the scripted peer.
pub fn install_with(
    lua: &Lua,
    scheduler: Arc<Scheduler>,
    debounce: Duration,
    factory: TransportFactory,
) -> mlua::Result<()> {
    let handle = scheduler.handle().clone();
    let waker: Waker = Arc::new(|| {});
    lua.set_app_data(LspState {
        scheduler,
        handle,
        waker: Mutex::new(waker),
        factory,
        debounce,
        idle_stop: IDLE_STOP,
        registry: Vec::new(),
        instances: HashMap::new(),
        next_instance: 0,
        retiring: Vec::new(),
        waiting: HashMap::new(),
        sync: HashMap::new(),
        ensured: HashMap::new(),
        next_request: 0,
        pending: HashMap::new(),
        staged_edits: HashMap::new(),
        staged_actions: HashMap::new(),
        completion_batches: HashMap::new(),
        batch_order: std::collections::VecDeque::new(),
    });
    register_bindings(lua)
}

/// Set the doorbell rung by flush timers and server traffic. No-op
/// default; the server installs one that enqueues its wake event.
pub fn set_waker(lua: &Lua, waker: Arc<dyn Fn() + Send + Sync>) {
    if let Some(state) = lua.app_data_ref::<LspState>() {
        *state.waker.lock() = Arc::clone(&waker);
    }
    // Instances started before this call carry the placeholder no-op
    // waker; the server sets the real one before any ensure can run.
}

// ── The wake path ────────────────────────────────────────────────────

/// Drain inbound server traffic, flush due buffers, and stop servers that
/// have been without a document for long enough. Called by the
/// server on each doorbell wake; never blocks. Returns the buffers whose
/// diagnostics changed, so that the server can render their windows (as
/// `syntax_jobs::install_ready` does).
pub fn drain(lua: &Lua) -> Vec<BufferId> {
    pump_instances(lua);
    flush_due(lua);
    stop_idle(lua);
    diagnostics::take_repaint(lua)
}

/// The post-segment sweep: derive `dirty` from a version mismatch and
/// arm the flush deadline (the buffer's mutation path stays untouched; a
/// handful of u64 compares per segment is the entire keystroke cost). One
/// timer job covers each sweep's newly dirty buffers, since they all get
/// the same deadline.
pub fn note_edits(lua: &Lua) {
    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return;
    };
    let Some(editor) = lua.app_data_ref::<Editor>() else {
        return;
    };
    let state = &mut *state;
    let mut armed = false;
    for (id, entry) in state.sync.iter_mut() {
        if !entry.opened || entry.dirty {
            continue;
        }
        let ready = state
            .instances
            .get(&entry.instance)
            .is_some_and(|i| i.server.state() == Lifecycle::Ready);
        if !ready {
            continue;
        }
        let Some(buffer) = editor.buffer(*id) else {
            continue;
        };
        if buffer.version() != entry.last_flushed_version {
            entry.dirty = true;
            entry.deadline = Some(Instant::now() + state.debounce);
            armed = true;
        }
    }
    if armed {
        ring_after(state, state.debounce);
    }
}

/// Ring the doorbell once `delay` has passed, so [`drain`] sees a deadline
/// come due on an otherwise idle loop.
fn ring_after(state: &LspState, delay: Duration) {
    let waker = state.waker.lock().clone();
    state.scheduler.spawn(move |_cancel| async move {
        tokio::time::sleep(delay).await;
        waker();
        Ok(())
    });
}

/// The request barrier: flush this buffer now if its text has changed
/// since the last flush. Send ordering through the writer queue makes the
/// request see current text without locks. The request shims call this
/// before every send, and `didSave` uses it too.
pub fn flush_before_request(lua: &Lua, id: BufferId) {
    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return;
    };
    let Some(editor) = lua.app_data_ref::<Editor>() else {
        return;
    };
    let state = &mut *state;
    let Some(entry) = state.sync.get_mut(&id) else {
        return;
    };
    let Some(instance) = state.instances.get_mut(&entry.instance) else {
        return;
    };
    flush_entry(&editor, instance, id, entry);
}

fn pump_instances(lua: &Lua) {
    // Installing a publish mints marks (which needs a mutable editor) and
    // calls into Lua for style policy. The borrows this loop holds allow
    // neither, so inbound diagnostics are collected here and installed after.
    // Responses only need the pending map; they are collected too and staged
    // in one pass right after the loop.
    let mut publishes: Vec<(BufferId, Value, bool)> = Vec::new();
    let mut cleared: Vec<BufferId> = Vec::new();
    let mut responses: Vec<(RequestToken, Result<Value, ResponseError>)> = Vec::new();
    let Some(mut state_guard) = lua.app_data_mut::<LspState>() else {
        return;
    };
    let Some(editor_guard) = lua.app_data_ref::<Editor>() else {
        return;
    };
    let state = &mut *state_guard;
    let editor = &*editor_guard;
    for instance in state.instances.values_mut() {
        for event in instance.server.pump() {
            match event {
                Event::Initialized => {
                    log::info!("lsp: {} ({}) ready", instance.name, instance.root);
                    // Send the deferred didOpens. The snapshot is taken at
                    // send time, so edits made while the server booted are
                    // part of the opening text.
                    for id in instance.buffers.clone() {
                        if let Some(entry) = state.sync.get_mut(&id)
                            && !entry.opened
                        {
                            send_did_open(editor, instance, id, entry);
                        }
                    }
                }
                Event::InitializeFailed(err) => {
                    log::warn!(
                        "lsp: {} ({}) rejected initialize: {} (code {})",
                        instance.name,
                        instance.root,
                        err.message,
                        err.code
                    );
                }
                Event::Exited => {
                    // Detach: attached buffers become server-less and
                    // inert, and their diagnostics are cleared below. There
                    // is no auto-restart; `:lsp-restart` re-ensures.
                    log::warn!("lsp: {} ({}) exited", instance.name, instance.root);
                    for id in &instance.buffers {
                        if let Some(entry) = state.sync.get_mut(id) {
                            entry.opened = false;
                            entry.dirty = false;
                            entry.deadline = None;
                        }
                        cleared.push(*id);
                    }
                }
                Event::Response { token, result } => responses.push((token, result)),
                Event::Notification { method, params } => {
                    if method == "textDocument/publishDiagnostics" {
                        if let Some(publish) =
                            gate_publish(editor, &state.sync, &instance.server, params)
                        {
                            publishes.push(publish);
                        }
                    } else {
                        log::debug!("lsp: unhandled notification {method}");
                    }
                }
                Event::ServerRequest { id, method, .. } => {
                    log::debug!("lsp: declining server request {method}");
                    instance.server.respond(
                        id,
                        Err(iota_lsp::ResponseError {
                            code: METHOD_NOT_FOUND,
                            message: format!("iota does not handle {method}"),
                            data: None,
                        }),
                    );
                }
            }
        }
    }
    // Stage responses and wake their parked commands (stage the result,
    // fire the waiter, which queues the resume and rings the doorbell). A
    // token with no pending entry was evicted by the C-g sweep. Its
    // resumption would be discarded anyway, so the late response is dropped
    // here.
    for (token, result) in responses {
        match state.pending.get_mut(&token.0) {
            Some(pending) => {
                pending.response = Some(result);
                if let Some(waiter) = pending.waiter.take() {
                    waiter();
                }
            }
            None => log::debug!("lsp: dropping response for evicted token {token:?}"),
        }
    }
    drop(editor_guard);
    drop(state_guard);
    if !cleared.is_empty()
        && let Some(mut editor) = lua.app_data_mut::<Editor>()
    {
        for id in cleared {
            diagnostics::clear(lua, &mut editor, id);
        }
    }
    for (id, diags, utf16) in publishes {
        if diagnostics::publish(lua, id, &diags, utf16) {
            fire_diagnostics_hook(lua, id);
        }
    }
}

/// Admit a `publishDiagnostics` only when its positions are valid against
/// the buffer's *current* text: the target must be an open attachment, the
/// publish's version (when carried) must be the last flushed one, and the
/// buffer must not have been edited since that flush. A dropped publish
/// leaves the previous set painted — its marks have remapped across the
/// edits — and the next debounced flush provokes a fresh publish, so
/// staleness is bounded by the debounce plus server think time.
fn gate_publish(
    editor: &Editor,
    sync: &HashMap<BufferId, BufferSync>,
    server: &ServerInstance,
    mut params: Value,
) -> Option<(BufferId, Value, bool)> {
    let uri = params["uri"].as_str()?;
    let path = server_path(uri)?;
    let (&id, entry) = sync.iter().find(|(_, entry)| entry.path == path)?;
    if !entry.opened {
        log::debug!("lsp: dropping publish for unattached {uri}");
        return None;
    }
    let flushed = i64::from(version_i32(entry.last_flushed_version));
    if let Some(version) = params["version"].as_i64()
        && version != flushed
    {
        log::debug!("lsp: dropping stale publish for {uri} (v{version}, flushed v{flushed})");
        return None;
    }
    if editor.buffer(id).map(|b| b.version()) != Some(entry.last_flushed_version) {
        log::debug!("lsp: dropping typed-ahead publish for {uri}");
        return None;
    }
    let utf16 = !server.utf8_positions();
    Some((id, params["diagnostics"].take(), utf16))
}

/// The typed `diagnostics-updated` event: fired after an installed publish
/// so statuslines and extensions can react without polling. It is fine for
/// the hook policy to be absent (headless embeddings).
fn fire_diagnostics_hook(lua: &Lua, id: BufferId) {
    let run = lua
        .globals()
        .get::<mlua::Table>("iota")
        .and_then(|iota| iota.get::<mlua::Table>("hook"))
        .and_then(|hook| hook.get::<mlua::Function>("run"));
    let Ok(run) = run else {
        return;
    };
    let fired = lua.create_table().and_then(|payload| {
        payload.set("buffer", lua.create_userdata(BufferHandle::new(id))?)?;
        run.call::<()>(("diagnostics-updated", payload))
    });
    if let Err(err) = fired {
        log::warn!("diagnostics-updated hook failed: {err}");
    }
}

fn flush_due(lua: &Lua) {
    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return;
    };
    let Some(editor) = lua.app_data_ref::<Editor>() else {
        return;
    };
    let state = &mut *state;
    let now = Instant::now();
    let mut vanished: Vec<BufferId> = Vec::new();
    for (id, entry) in state.sync.iter_mut() {
        if editor.buffer(*id).is_none() {
            vanished.push(*id);
            continue;
        }
        if !entry.dirty || entry.deadline.is_none_or(|deadline| deadline > now) {
            continue;
        }
        let Some(instance) = state.instances.get_mut(&entry.instance) else {
            continue;
        };
        flush_entry(&editor, instance, *id, entry);
    }
    for id in vanished {
        forget_buffer(lua, state, &editor, id);
    }
}

/// Drop everything held for a buffer that is closing or gone.
fn forget_buffer(lua: &Lua, state: &mut LspState, editor: &Editor, id: BufferId) {
    detach_entry(state, editor, id);
    state.ensured.remove(&id);
    state.waiting.retain(|_, buffers| {
        buffers.retain(|b| *b != id);
        !buffers.is_empty()
    });
    state
        .completion_batches
        .retain(|_, batch| batch.buffer != id);
    let batches = &state.completion_batches;
    state
        .batch_order
        .retain(|token| batches.contains_key(token));
    // Its marks go with the buffer, so the record is forgotten rather than
    // cleared: nothing shows it, nothing repaints.
    diagnostics::remove(lua, id);
}

/// Flush one buffer if its text moved past the last flush. LSP version
/// = buffer version at flush (a 1:1 mapping over flushed states).
fn flush_entry(editor: &Editor, instance: &mut Instance, id: BufferId, entry: &mut BufferSync) {
    if !entry.opened || instance.server.state() != Lifecycle::Ready {
        return;
    }
    let Some(buffer) = editor.buffer(id) else {
        return;
    };
    let version = buffer.version();
    if version != entry.last_flushed_version {
        let _ =
            instance
                .server
                .did_change(&entry.uri, version_i32(version), buffer.snapshot_store());
        entry.last_flushed_version = version;
        log::debug!("lsp: didChange {} v{version}", entry.uri);
    }
    entry.dirty = false;
    entry.deadline = None;
}

/// Flush every opened buffer of the instance `iid`, so that write ordering
/// makes the server act on current text. Returns the version each was flushed
/// at.
fn flush_instance(
    editor: &Editor,
    instance: &mut Instance,
    iid: u64,
    sync: &mut HashMap<BufferId, BufferSync>,
) -> HashMap<BufferId, u64> {
    let mut flushed = HashMap::new();
    for (&id, entry) in sync.iter_mut() {
        if entry.instance == iid && entry.opened {
            flush_entry(editor, instance, id, entry);
            flushed.insert(id, entry.last_flushed_version);
        }
    }
    flushed
}

fn send_did_open(editor: &Editor, instance: &mut Instance, id: BufferId, entry: &mut BufferSync) {
    let Some(buffer) = editor.buffer(id) else {
        return;
    };
    let version = buffer.version();
    let _ = instance.server.did_open(
        &entry.uri,
        &entry.language_id,
        version_i32(version),
        buffer.snapshot_store(),
    );
    entry.opened = true;
    entry.dirty = false;
    entry.deadline = None;
    entry.last_flushed_version = version;
    log::debug!("lsp: didOpen {} v{version}", entry.uri);
}

/// Remove a buffer's attachment: final flush (didClose must be ordered
/// after the last change), then `didClose`, then forget the ledger row. The
/// last one to go starts the server's [`IDLE_STOP`] countdown.
fn detach_entry(state: &mut LspState, editor: &Editor, id: BufferId) {
    let Some(mut entry) = state.sync.remove(&id) else {
        return;
    };
    let Some(instance) = state.instances.get_mut(&entry.instance) else {
        return;
    };
    instance.buffers.retain(|b| *b != id);
    if entry.opened && instance.server.state() == Lifecycle::Ready {
        flush_entry(editor, instance, id, &mut entry);
        let _ = instance.server.send_notification(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": entry.uri } }),
        );
        log::debug!("lsp: didClose {}", entry.uri);
    }
    if instance.buffers.is_empty() {
        instance.stop_at = Some(Instant::now() + state.idle_stop);
        ring_after(state, state.idle_stop);
    }
}

// ── Stopping servers ─────────────────────────────────────────────────

/// Wind an instance down off this thread: `shutdown`, `exit`, and the kill
/// if it is still there after [`SHUTDOWN_GRACE`]. The caller has already
/// dealt with its buffers and its in-flight requests.
fn retire(state: &mut LspState, instance: Instance) {
    let Instance {
        name, root, server, ..
    } = instance;
    state.retiring.retain(|task| !task.is_finished());
    state.retiring.push(state.handle.spawn(async move {
        match server.shutdown(SHUTDOWN_GRACE).await {
            ShutdownOutcome::Clean => log::info!("lsp: {name} ({root}) stopped"),
            ShutdownOutcome::Killed => {
                log::warn!("lsp: {name} ({root}) did not exit when asked; killed");
            }
        }
    }));
}

/// Stop the servers whose [`IDLE_STOP`] countdown ran out. A crashed one goes
/// the same way, so the next file to open starts it afresh.
fn stop_idle(lua: &Lua) {
    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return;
    };
    let state = &mut *state;
    let now = Instant::now();
    let idle: Vec<u64> = state
        .instances
        .iter()
        .filter(|(_, instance)| instance.stop_at.is_some_and(|at| at <= now))
        .map(|(&iid, _)| iid)
        .collect();
    for iid in idle {
        fail_pending_for(state, iid, "language server stopped");
        if let Some(instance) = state.instances.remove(&iid) {
            retire(state, instance);
        }
    }
}

/// Stop every server and wait for them to exit, at most a little over
/// [`SHUTDOWN_GRACE`]. The serve loop calls this on its way out; the wait is
/// what lets servers finish writing their caches, since the runtime that runs
/// the shutdown tasks ends with the loop.
pub fn shutdown_all(lua: &Lua) {
    /// What the tasks may need past their own deadline to notice it.
    const SLACK: Duration = Duration::from_millis(250);

    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return;
    };
    let state = &mut *state;
    state.sync.clear();
    for (_, instance) in std::mem::take(&mut state.instances) {
        retire(state, instance);
    }
    let retiring = std::mem::take(&mut state.retiring);
    if retiring.is_empty() {
        return;
    }
    let (gone, all_gone) = crossbeam_channel::bounded::<()>(1);
    state.handle.spawn(async move {
        for task in retiring {
            let _ = task.await;
        }
        let _ = gone.send(());
    });
    if all_gone.recv_timeout(SHUTDOWN_GRACE + SLACK).is_err() {
        log::warn!("lsp: quitting before every language server has stopped");
    }
}

// ── Ensure / activation ──────────────────────────────────────────────

pub(crate) enum EnsureOutcome {
    /// Attached (now or already) to this named server.
    Attached(String),
    /// Nothing applies (no language, no path, or no registered server);
    /// any previous attachment was closed.
    Detached,
    /// Environmental failure starting the server (DESIGN §9: `nil, err`).
    Failed { code: &'static str, message: String },
}

/// Resolve `(registered server, root)` for this buffer and attach it,
/// starting or reusing the `(name, root)` instance. Idempotent: re-ensuring
/// an unchanged attachment is a no-op; a changed language, path, or root
/// closes the old attachment first. A buffer with no language/path/matching
/// spec detaches.
///
/// When the server could not start before and now runs, the buffers that were
/// waiting for it attach along with this one.
pub(crate) fn ensure_buffer(lua: &Lua, id: BufferId) -> EnsureOutcome {
    let outcome = attach_buffer(lua, id);
    if matches!(outcome, EnsureOutcome::Attached(_)) {
        for other in take_waiting_with(lua, id) {
            attach_buffer(lua, other);
        }
    }
    outcome
}

/// The buffers waiting for the server `id` is attached to, taken off the
/// waiting list.
fn take_waiting_with(lua: &Lua, id: BufferId) -> Vec<BufferId> {
    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return Vec::new();
    };
    let state = &mut *state;
    if state.waiting.is_empty() {
        return Vec::new();
    }
    state
        .sync
        .get(&id)
        .and_then(|entry| state.instances.get(&entry.instance))
        .and_then(|i| state.waiting.remove(&(i.name.clone(), i.root.clone())))
        .unwrap_or_default()
}

fn attach_buffer(lua: &Lua, id: BufferId) -> EnsureOutcome {
    let language = syntax::language_of(lua, id);
    let (path, workspace_root) = {
        let Some(editor) = lua.app_data_ref::<Editor>() else {
            return EnsureOutcome::Detached;
        };
        let path = editor.buffer(id).and_then(resolved_file_path);
        // The buffer's own workspace, not the default one: two projects open
        // at once fall back to two roots.
        let root = editor
            .workspace_of(id)
            .and_then(|ws| editor.workspace(ws))
            .and_then(|w| w.root().map(|r| r.to_owned()));
        (path, root)
    };
    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return EnsureOutcome::Detached;
    };
    let state = &mut *state;
    state.ensured.insert(id, path.clone());

    let desired = language.as_ref().and_then(|language| {
        let path = path?;
        let spec_idx = state
            .registry
            .iter()
            .position(|s| s.languages.iter().any(|l| l == language))?;
        let start = path
            .parent()
            .map(|p| p.to_owned())
            .unwrap_or_else(|| Utf8PathBuf::from("/"));
        let root = resolve_root(
            &start,
            &state.registry[spec_idx].root_markers,
            workspace_root.as_deref(),
        );
        Some((spec_idx, root, path, language.clone()))
    });

    let Some((spec_idx, root, path, language)) = desired else {
        if state.sync.contains_key(&id)
            && let Some(mut editor) = lua.app_data_mut::<Editor>()
        {
            detach_entry(state, &editor, id);
            // A server-less buffer shows no squiggles; the waker ring gets the
            // cleared windows repainted on the next drain.
            if diagnostics::clear(lua, &mut editor, id) {
                (state.waker.lock().clone())();
            }
        }
        return EnsureOutcome::Detached;
    };
    let spec_name = state.registry[spec_idx].name.clone();

    if let Some(entry) = state.sync.get(&id) {
        let unchanged = entry.path == path
            && entry.language_id == language
            && state
                .instances
                .get(&entry.instance)
                .is_some_and(|i| i.name == spec_name && i.root == root);
        if unchanged {
            return EnsureOutcome::Attached(spec_name);
        }
        if let Some(mut editor) = lua.app_data_mut::<Editor>() {
            detach_entry(state, &editor, id);
            // The re-attach below replaces the document (`:e`, language
            // switch): the old document's diagnostics no longer apply.
            if diagnostics::clear(lua, &mut editor, id) {
                (state.waker.lock().clone())();
            }
        }
    }

    let existing = state
        .instances
        .iter()
        .find(|(_, i)| i.name == spec_name && i.root == root)
        .map(|(k, _)| *k);
    let iid = match existing {
        Some(iid) => iid,
        None => {
            let (cmd, args, settings) = {
                let spec = &state.registry[spec_idx];
                (spec.cmd.clone(), spec.args.clone(), spec.settings.clone())
            };
            let transport = {
                // The child's pipes register with the runtime's reactor.
                let _guard = state.handle.enter();
                match (state.factory)(&cmd, &args, &root) {
                    Ok(transport) => transport,
                    Err(err) => {
                        let waiting = state.waiting.entry((spec_name, root)).or_default();
                        if !waiting.contains(&id) {
                            waiting.push(id);
                        }
                        return EnsureOutcome::Failed {
                            code: "spawn_failed",
                            message: format!("{cmd}: {err}"),
                        };
                    }
                }
            };
            let waker = state.waker.lock().clone();
            let server = ServerInstance::start(
                transport,
                &state.handle,
                waker,
                initialize_params(&root, settings.as_ref()),
            );
            log::info!("lsp: starting {spec_name} for {language} (root {root})");
            let iid = state.next_instance;
            state.next_instance += 1;
            state.instances.insert(
                iid,
                Instance {
                    name: spec_name.clone(),
                    root,
                    server,
                    buffers: Vec::new(),
                    stop_at: None,
                },
            );
            iid
        }
    };

    state.sync.insert(
        id,
        BufferSync {
            instance: iid,
            uri: file_uri(&path),
            path,
            language_id: language,
            opened: false,
            dirty: false,
            deadline: None,
            last_flushed_version: 0,
        },
    );
    if let Some(instance) = state.instances.get_mut(&iid) {
        if !instance.buffers.contains(&id) {
            instance.buffers.push(id);
        }
        instance.stop_at = None;
        if instance.server.state() == Lifecycle::Ready
            && let Some(editor) = lua.app_data_ref::<Editor>()
            && let Some(entry) = state.sync.get_mut(&id)
        {
            send_did_open(&editor, instance, id, entry);
        }
    }
    EnsureOutcome::Attached(spec_name)
}

/// Flush any pending change, then announce the save (`didSave`,
/// includeText false). The `buffer-save` typed event calls this.
///
/// A save that gave the buffer another path (save-as, a scratch buffer's
/// first save) re-ensures first. The attachment names a document by path,
/// and if it stayed on the old one, the server's next edit of that file
/// would be applied to this buffer. Returns that ensure's outcome, `None`
/// when none ran.
pub(crate) fn did_save_for(lua: &Lua, id: BufferId) -> Option<EnsureOutcome> {
    let moved = {
        let state = lua.app_data_ref::<LspState>()?;
        let editor = lua.app_data_ref::<Editor>()?;
        let path = editor.buffer(id).and_then(resolved_file_path);
        state.ensured.get(&id).cloned().flatten() != path
    };
    let outcome = moved.then(|| ensure_buffer(lua, id));
    flush_before_request(lua, id);
    announce_save(lua, id);
    outcome
}

fn announce_save(lua: &Lua, id: BufferId) {
    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return;
    };
    let state = &mut *state;
    let Some(entry) = state.sync.get(&id) else {
        return;
    };
    if !entry.opened {
        return;
    }
    let Some(instance) = state.instances.get_mut(&entry.instance) else {
        return;
    };
    if instance.server.state() != Lifecycle::Ready {
        return;
    }
    let _ = instance.server.send_notification(
        "textDocument/didSave",
        json!({ "textDocument": { "uri": entry.uri } }),
    );
    log::debug!("lsp: didSave {}", entry.uri);
}

/// Stop this buffer's server and ensure every buffer that was attached to
/// it again. This is the `:lsp-restart` verb (the manual recovery; there is
/// no automatic one). Also the retry for a server that could not start,
/// from any of the buffers waiting for it. Returns the server's name, or the
/// `(code, message)` of what went wrong.
///
/// The old server winds down in the background, alongside the new one.
pub(crate) fn restart_for(lua: &Lua, id: BufferId) -> Result<String, (&'static str, String)> {
    let no_server = || {
        (
            "no_server",
            "no language server attached to this buffer".to_owned(),
        )
    };
    let (orphans, waker) = {
        let mut state = lua.app_data_mut::<LspState>().ok_or_else(no_server)?;
        let state = &mut *state;
        let attached = state.sync.get(&id).map(|entry| entry.instance);
        let orphans = match attached.and_then(|iid| Some((iid, state.instances.remove(&iid)?))) {
            Some((iid, mut instance)) => {
                let buffers = std::mem::take(&mut instance.buffers);
                for buffer in &buffers {
                    state.sync.remove(buffer);
                }
                // Nothing pumps a retiring server, so no SERVER_DIED
                // synthesis will arrive for its in-flight requests. Fail
                // them here, or their parked commands hang until C-g.
                fail_pending_for(state, iid, "language server restarted");
                log::info!("lsp: restarting {} ({})", instance.name, instance.root);
                retire(state, instance);
                buffers
            }
            None => {
                let key = state
                    .waiting
                    .iter()
                    .find(|(_, buffers)| buffers.contains(&id))
                    .map(|(key, _)| key.clone())
                    .ok_or_else(no_server)?;
                state.waiting.remove(&key).unwrap_or_default()
            }
        };
        (orphans, state.waker.lock().clone())
    };
    // Squiggles clear now rather than lingering until the fresh server's
    // first publish; the waker ring repaints the cleared windows.
    let mut any_cleared = false;
    if let Some(mut editor) = lua.app_data_mut::<Editor>() {
        for buffer in &orphans {
            any_cleared |= diagnostics::clear(lua, &mut editor, *buffer);
        }
    }
    if any_cleared {
        waker();
    }
    let mut name = None;
    let mut failure = None;
    for buffer in orphans {
        match ensure_buffer(lua, buffer) {
            EnsureOutcome::Attached(attached) => name = Some(attached),
            EnsureOutcome::Failed { code, message } => failure = Some((code, message)),
            EnsureOutcome::Detached => {}
        }
    }
    match failure {
        Some(failure) => Err(failure),
        None => name.ok_or_else(no_server),
    }
}

// ── Requests ─────────────────────────────────────────────────────────

/// Stage and send one feature request for `id`'s attachment: run the
/// flush barrier, gate on lifecycle and capabilities (fail fast, no wire
/// round trip), encode the position per the negotiated encoding, and hand
/// the request to the writer task. Returns the staging token the caller
/// yields as `{__effect = "lsp", token}`, or `nil, err` (the DESIGN §9
/// convention for environmental failures) before anything parks.
fn request_for(
    lua: &Lua,
    id: BufferId,
    kind: RequestKind,
    offset: usize,
    extra: Option<mlua::Value>,
) -> mlua::Result<mlua::MultiValue> {
    flush_before_request(lua, id);
    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return lsp_failure(lua, "unavailable", "lsp unavailable".to_owned());
    };
    let Some(editor) = lua.app_data_ref::<Editor>() else {
        return lsp_failure(lua, "unavailable", "lsp unavailable".to_owned());
    };
    let state = &mut *state;
    let no_server = "no language server attached to this buffer";
    let (Some(entry), Some(buffer)) = (state.sync.get(&id), editor.buffer(id)) else {
        return lsp_failure(lua, "no_server", no_server.to_owned());
    };
    let iid = entry.instance;
    let uri = entry.uri.clone();
    let opened = entry.opened;
    let Some(instance) = state.instances.get_mut(&iid) else {
        return lsp_failure(lua, "no_server", no_server.to_owned());
    };
    if instance.server.state() == Lifecycle::Dead {
        return lsp_failure(lua, "lsp_down", format!("{} is down", instance.name));
    }
    // `opened` implies `Ready`: the document only exists on the server
    // after the deferred didOpen, so a booting server fails fast
    // rather than queueing a request against a file it has never seen.
    if !opened {
        return lsp_failure(lua, "not_ready", format!("{} is starting", instance.name));
    }
    let method = kind.method();
    if !instance.server.supports(method) {
        return lsp_failure(
            lua,
            "unsupported",
            format!("{} does not support {method}", instance.name),
        );
    }
    // A mutating request can touch any document the server holds, so the
    // barrier broadens, and the flushed versions are kept for the apply guard
    // to compare against.
    let flushed = if kind.mutating() {
        flush_instance(&editor, instance, iid, &mut state.sync)
    } else {
        HashMap::new()
    };
    let utf16 = !instance.server.utf8_positions();
    let (line, character) = offset_to_position(buffer, offset, utf16);
    let params = match kind {
        RequestKind::Formatting => {
            let Some(mlua::Value::Table(indent)) = &extra else {
                return Err(mlua::Error::runtime("formatting requires the indentation"));
            };
            json!({
                "textDocument": { "uri": uri },
                "options": {
                    "tabSize": indent.get::<u32>("tab_size")?,
                    "insertSpaces": indent.get::<bool>("insert_spaces")?,
                },
            })
        }
        RequestKind::Rename => {
            let Some(mlua::Value::String(name)) = &extra else {
                return Err(mlua::Error::runtime("rename requires a new name"));
            };
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
                "newName": name.to_str()?.to_owned(),
            })
        }
        RequestKind::CodeAction => {
            let position = json!({ "line": line, "character": character });
            json!({
                "textDocument": { "uri": uri },
                "range": { "start": position, "end": position },
                "context": { "diagnostics": diagnostics_at(lua, buffer, id, offset, utf16) },
            })
        }
        // Instance-scoped, not document-scoped: the buffer only picked
        // which server receives the query. An empty query is legal and means
        // "everything", ranked by the server.
        RequestKind::WorkspaceSymbol => {
            let Some(mlua::Value::String(query)) = &extra else {
                return Err(mlua::Error::runtime("symbols requires a query"));
            };
            json!({ "query": query.to_str()?.to_owned() })
        }
        // No `context`: trigger classification is optional and the response
        // shape does not depend on it. The prefix the position implies was
        // flushed by the request barrier above.
        RequestKind::Completion => json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character },
        }),
        _ => {
            let mut params = json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            });
            if kind == RequestKind::References {
                params["context"] = json!({ "includeDeclaration": true });
            }
            params
        }
    };
    // A completion request keeps the text it was computed against:
    // `offset` is the request head and the source passes its session
    // anchor's byte offset as `extra`, so every position the response
    // carries resolves in the same coordinates the server answered in. The
    // request barrier above just flushed, so the buffer version *is* the
    // entry's `last_flushed_version`, the version the server holds.
    let completion = match (kind, &extra) {
        (RequestKind::Completion, extra) => {
            // `anchor <= head <= len` is the invariant every reader of the
            // snapshot relies on to slice it; clamp here rather than trust
            // a caller, since `__request` is reachable from any Lua.
            let head = offset.min(buffer.len_bytes());
            let anchor = match extra {
                Some(mlua::Value::Integer(anchor)) if *anchor >= 0 => (*anchor as usize).min(head),
                _ => head,
            };
            Some(CompletionSnapshot {
                version: buffer.version(),
                head,
                anchor,
                text: buffer.snapshot_store(),
            })
        }
        _ => None,
    };
    let token = state.next_request;
    state.next_request += 1;
    let request_id = match instance
        .server
        .send_request(method, params, RequestToken(token))
    {
        Ok(request_id) => request_id,
        Err(_) => return lsp_failure(lua, "lsp_down", format!("{} is down", instance.name)),
    };
    state.pending.insert(
        token,
        PendingLspRequest {
            instance: iid,
            request_id,
            kind,
            utf16,
            buffer: Some(id),
            flushed,
            completion,
            waiter: None,
            response: None,
        },
    );
    log::debug!("lsp: {method} sent as token {token}");
    token.into_lua_multi(lua)
}

/// The store's diagnostics overlapping `offset`, re-encoded to wire shape
/// for a code-action context, which servers use to decide which quickfixes
/// apply at the cursor.
fn diagnostics_at(lua: &Lua, buffer: &Buffer, id: BufferId, offset: usize, utf16: bool) -> Value {
    let rows = diagnostics::rows(lua, buffer, id, Some((offset, offset + 1)));
    let list: Vec<Value> = rows
        .iter()
        .map(|row| {
            let (from_line, from_char) = offset_to_position(buffer, row.from, utf16);
            let (to_line, to_char) = offset_to_position(buffer, row.to, utf16);
            let mut diag = json!({
                "range": {
                    "start": { "line": from_line, "character": from_char },
                    "end": { "line": to_line, "character": to_char },
                },
                "severity": match row.severity {
                    diagnostics::Severity::Error => 1,
                    diagnostics::Severity::Warning => 2,
                    diagnostics::Severity::Info => 3,
                    diagnostics::Severity::Hint => 4,
                },
                "message": row.message.as_str(),
            });
            if let Some(code) = &row.code {
                diag["code"] = json!(code);
            }
            diag
        })
        .collect();
    Value::Array(list)
}

/// Park `waiter` on `token`'s response, as `search_wait` does (called by
/// the dispatcher's `lsp` effect arm). A token whose response already
/// landed — or that no longer exists, evicted by the C-g sweep — fires
/// immediately so the just-yielded command resumes on the next pump
/// instead of hanging; [`take_response`] classifies what it finds. Raises
/// when the layer is not installed: an `lsp` yield can only carry a token
/// this module minted.
pub(crate) fn register_request_waiter(
    lua: &Lua,
    token: u64,
    waiter: RequestWaiter,
) -> mlua::Result<()> {
    let fire = {
        let Some(mut state) = lua.app_data_mut::<LspState>() else {
            return Err(mlua::Error::external(
                "lsp layer not installed (call lsp::install)",
            ));
        };
        match state.pending.get_mut(&token) {
            None => Some(waiter),
            Some(pending) if pending.response.is_some() => Some(waiter),
            Some(pending) => {
                pending.waiter = Some(waiter);
                None
            }
        }
    };
    if let Some(fire) = fire {
        fire();
    }
    Ok(())
}

/// Consume `token`'s staged response on the resumed segment: normalize
/// the raw JSON into the feature's Lua shape in one bulk crossing (the
/// megabytes stay in Rust and Lua gets rows). `nil` means the server had
/// nothing there, and `nil, err` means an environmental failure.
fn take_response(lua: &Lua, token: u64) -> mlua::Result<mlua::MultiValue> {
    let (pending, open_buffers) = {
        let Some(mut state) = lua.app_data_mut::<LspState>() else {
            return lsp_failure(lua, "unavailable", "lsp unavailable".to_owned());
        };
        let state = &mut *state;
        let pending = state.pending.remove(&token);
        // Locations resolve exactly against buffers the ledger holds open
        // (current text known); everything else passes wire coordinates
        // through, clamped later at jump time.
        let open: HashMap<Utf8PathBuf, BufferId> = state
            .sync
            .iter()
            .map(|(&id, entry)| (entry.path.clone(), id))
            .collect();
        (pending, open)
    };
    let Some(pending) = pending else {
        return lsp_failure(lua, "cancelled", "request was cancelled".to_owned());
    };
    let result = match pending.response {
        None => return lsp_failure(lua, "cancelled", "request was cancelled".to_owned()),
        Some(Err(err)) => {
            let code = if err.code == SERVER_DIED {
                "lsp_down"
            } else {
                "lsp_error"
            };
            return lsp_failure(lua, code, err.message);
        }
        Some(Ok(result)) => result,
    };
    match pending.kind {
        RequestKind::Hover => match normalize_hover(&result) {
            None => mlua::Value::Nil.into_lua_multi(lua),
            Some(contents) => {
                let table = lua.create_table()?;
                table.set("contents", contents)?;
                table.into_lua_multi(lua)
            }
        },
        RequestKind::Signature => match normalize_signature(&result, pending.utf16) {
            None => mlua::Value::Nil.into_lua_multi(lua),
            Some(signature) => {
                let table = lua.create_table()?;
                table.set("label", signature.label)?;
                let parameters = lua.create_table()?;
                for (i, (start, stop)) in signature.parameters.iter().enumerate() {
                    let range = lua.create_table()?;
                    range.set("start", *start)?;
                    range.set("stop", *stop)?;
                    parameters.set(i + 1, range)?;
                }
                table.set("parameters", parameters)?;
                if let Some(active) = signature.active_parameter {
                    table.set("active_parameter", active + 1)?;
                }
                if let Some(documentation) = signature.documentation {
                    table.set("documentation", documentation)?;
                }
                table.into_lua_multi(lua)
            }
        },
        RequestKind::Definition | RequestKind::References => {
            let mut rows: Vec<LocationRow> = normalize_locations(&result)
                .into_iter()
                .filter_map(|location| {
                    resolve_location(lua, &open_buffers, pending.utf16, location)
                })
                .collect();
            if rows.is_empty() {
                return mlua::Value::Nil.into_lua_multi(lua);
            }
            rows.sort_by(|a, b| (&a.path, a.line, a.col).cmp(&(&b.path, b.line, b.col)));
            locations_table(lua, &rows, pending.utf16)?.into_lua_multi(lua)
        }
        RequestKind::WorkspaceSymbol => {
            // The row's display text is the symbol, not the line, because a
            // symbol list is read by name. Server order is relevance order;
            // keep it.
            let rows: Vec<LocationRow> = normalize_symbols(&result)
                .into_iter()
                .filter_map(|(location, label)| {
                    let mut row = resolve_location(lua, &open_buffers, pending.utf16, location)?;
                    row.text = label;
                    Some(row)
                })
                .collect();
            if rows.is_empty() {
                return mlua::Value::Nil.into_lua_multi(lua);
            }
            locations_table(lua, &rows, pending.utf16)?.into_lua_multi(lua)
        }
        RequestKind::Formatting => {
            // Bare `TextEdit[]` naming no document: the target is the
            // requesting buffer (the single-buffer degenerate case of a
            // workspace edit).
            let edits = match normalize_text_edits(&result) {
                Ok(edits) => edits,
                Err(message) => return lsp_failure(lua, "lsp_error", message),
            };
            let (Some(buffer_id), false) = (pending.buffer, edits.is_empty()) else {
                return mlua::Value::Nil.into_lua_multi(lua);
            };
            let Some(path) = open_buffers
                .iter()
                .find_map(|(path, &id)| (id == buffer_id).then(|| path.clone()))
            else {
                return lsp_failure(lua, "no_server", "buffer detached mid-request".to_owned());
            };
            stage_edit_summary(lua, vec![(path, edits)], pending.utf16, &pending.flushed)
        }
        RequestKind::Rename => {
            let files = match normalize_workspace_edit(&result) {
                Ok(files) => files,
                Err(message) => return lsp_failure(lua, "lsp_error", message),
            };
            if files.is_empty() {
                return mlua::Value::Nil.into_lua_multi(lua);
            }
            stage_edit_summary(lua, files, pending.utf16, &pending.flushed)
        }
        RequestKind::CodeAction => {
            let actions = into_items(result);
            if actions.is_empty() {
                return mlua::Value::Nil.into_lua_multi(lua);
            }
            let titles = lua.create_table()?;
            for (i, action) in actions.iter().enumerate() {
                titles.set(i + 1, action["title"].as_str().unwrap_or("(untitled)"))?;
            }
            let stash_token = {
                let Some(mut state) = lua.app_data_mut::<LspState>() else {
                    return lsp_failure(lua, "unavailable", "lsp unavailable".to_owned());
                };
                let token = state.next_request;
                state.next_request += 1;
                state.staged_actions.insert(
                    token,
                    StagedActions {
                        instance: pending.instance,
                        utf16: pending.utf16,
                        flushed: pending.flushed,
                        actions,
                    },
                );
                token
            };
            let table = lua.create_table()?;
            table.set("pick", stash_token)?;
            table.set("titles", titles)?;
            table.into_lua_multi(lua)
        }
        RequestKind::CodeActionResolve => action_outcome(
            lua,
            &result,
            pending.instance,
            pending.utf16,
            &pending.flushed,
            true,
        ),
        RequestKind::ExecuteCommand => {
            // The response payload is command-defined and nothing consumes
            // it; only the completion of the round trip is used. Side effects
            // the server pushes back as `workspace/applyEdit` do not happen:
            // server-to-client requests are declined.
            let table = lua.create_table()?;
            table.set("executed", true)?;
            table.into_lua_multi(lua)
        }
        RequestKind::Completion => {
            // `CompletionItem[] | CompletionList | null`. An empty batch
            // still crosses to Lua when `isIncomplete` is set, because
            // installing it clears the source's stale batch and arms the
            // re-query.
            let incomplete = result["isIncomplete"].as_bool().unwrap_or(false);
            let mut items = into_items(result);
            if items.is_empty() && !incomplete {
                return mlua::Value::Nil.into_lua_multi(lua);
            }
            // Unreachable: `request_for` builds the snapshot for every
            // completion request. Without it there are no coordinates to
            // read the response in, so nothing is served.
            let Some(snapshot) = pending.completion else {
                return mlua::Value::Nil.into_lua_multi(lua);
            };
            // A server under no obligation to bound its answer can send
            // tens of thousands of items, and the row build is the
            // expensive half of this segment: a Lua table, a range
            // validation and an eager-extras conversion for each item. The
            // store will not hold more than `CANDIDATE_CAP` of them anyway,
            // so converting the surplus would be wasted work. Truncation
            // cuts a *suffix* and the stash keeps the truncated vector,
            // because `data_item` is an index into it.
            let clipped = items.len() > CANDIDATE_CAP;
            if clipped {
                items.truncate(CANDIDATE_CAP);
            }
            completion_rows(
                lua,
                pending.instance,
                pending.buffer,
                pending.utf16,
                snapshot,
                BatchFlags {
                    incomplete,
                    clipped,
                },
                items,
            )
        }
        RequestKind::CompletionResolve => {
            // Only the resolved item's `additionalTextEdits` are used (the
            // auto-import); its main edit was applied at accept and is
            // ignored here. The edits stage against the guard recorded when
            // the finish sent the resolve, so if the buffer has changed since,
            // the whole set is refused ("stale …") and none of it applied.
            let edits = match normalize_text_edits(&result["additionalTextEdits"]) {
                Ok(edits) => edits,
                Err(message) => return lsp_failure(lua, "lsp_error", message),
            };
            let (Some(buffer_id), false) = (pending.buffer, edits.is_empty()) else {
                return mlua::Value::Nil.into_lua_multi(lua);
            };
            let Some(path) = open_buffers
                .iter()
                .find_map(|(path, &id)| (id == buffer_id).then(|| path.clone()))
            else {
                return lsp_failure(lua, "no_server", "buffer detached mid-request".to_owned());
            };
            stage_edit_summary(lua, vec![(path, edits)], pending.utf16, &pending.flushed)
        }
    }
}

/// Resolve one item's `textEdit` range into the `(extend_left,
/// extend_right)` byte counts a candidate carries, in the request
/// snapshot's coordinates.
///
/// `Ok(None)` means the item named no range and completes the session
/// prefix as the anchor already describes it. `Err(())` means the range is
/// not a span this session can honor (a different line, a start after the
/// anchor, an end before the request head, or an inverted range), and the
/// candidate is dropped rather than allowed to replace text the user never
/// asked about. The line check runs on the *wire* values because
/// [`position_to_offset_in`] clamps: a far-away line would otherwise
/// convert to EOF and read as an enormous extension.
fn edit_extensions(
    snapshot: &CompletionSnapshot,
    range: &Value,
    head_line: u64,
    utf16: bool,
) -> Result<Option<(u32, u32)>, ()> {
    let position = |key: &str| {
        let p = range.get(key)?;
        Some((p["line"].as_u64()?, p["character"].as_u64()?))
    };
    let Some(start_position) = position("start") else {
        return Ok(None);
    };
    let Some(end_position) = position("end") else {
        return Err(());
    };
    if start_position.0 != head_line || end_position.0 != head_line {
        return Err(());
    }
    let start = position_to_offset_in(&*snapshot.text, start_position, utf16);
    let end = position_to_offset_in(&*snapshot.text, end_position, utf16);
    if start > end || start > snapshot.anchor || end < snapshot.head {
        return Err(());
    }
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    Ok(Some((
        count(snapshot.anchor - start),
        count(end - snapshot.head),
    )))
}

/// Resolve one item's eager `additionalTextEdits` into the request
/// snapshot's coordinates, or refuse the set whole.
///
/// Response time is the only moment these positions are unambiguous, so
/// this is where they become byte offsets. The whole set is refused, and
/// none of it kept, when an entry is unreadable, names a line outside the
/// snapshot, comes back inverted, overlaps another edit, or overlaps the
/// candidate's own replaced span. That span is the session's span widened
/// by `extends` (a byte count for each side). It belongs to the main edit,
/// and a second edit inside it would be applied against text the first one
/// has already changed.
fn eager_extras(
    snapshot: &CompletionSnapshot,
    item: &Value,
    extends: (u32, u32),
    utf16: bool,
) -> Option<EagerExtras> {
    // Applying the readable half of an import would leave a `use` line
    // without the symbol it was paired with (or the reverse), so an
    // unreadable entry rejects the whole set rather than dropping just that
    // entry.
    let edits = match normalize_text_edits(&item["additionalTextEdits"]) {
        Ok(edits) => edits,
        Err(message) => return Some(EagerExtras::Rejected(message)),
    };
    if edits.is_empty() {
        return None;
    }
    let lines = snapshot.text.len_lines() as u64;
    let mut converted: Vec<ConvertedEdit> = Vec::with_capacity(edits.len());
    for edit in &edits {
        if edit.start.0 >= lines || edit.end.0 >= lines {
            return Some(EagerExtras::Rejected(
                "an edit names a line off the document".to_owned(),
            ));
        }
        let start = position_to_offset_in(&*snapshot.text, edit.start, utf16);
        let end = position_to_offset_in(&*snapshot.text, edit.end, utf16);
        if start > end {
            return Some(EagerExtras::Rejected(
                "an edit's range is inverted".to_owned(),
            ));
        }
        converted.push((start, end, edit.text.clone()));
    }
    converted.sort_by_key(|&(start, end, _)| (start, end));
    if converted.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Some(EagerExtras::Rejected("two edits overlap".to_owned()));
    }
    let span = (
        snapshot.anchor.saturating_sub(extends.0 as usize),
        snapshot.head.saturating_add(extends.1 as usize),
    );
    if converted
        .iter()
        .any(|&(start, end, _)| start < span.1 && end > span.0)
    {
        return Some(EagerExtras::Rejected(
            "an edit overlaps the completion's own span".to_owned(),
        ));
    }
    Some(EagerExtras::Ready {
        edits: converted,
        extends,
    })
}

/// Build the Lua row batch for a completion response and stash the raw
/// items. Each row carries what the candidate store holds plus
/// `data_batch`/`data_item` back-references into the stash for the accept's
/// finish. `replace_before` / `replace_after` are the byte distances the
/// server's `textEdit` reaches either side of the session's own span. Both
/// are resolved in the request snapshot, which is the only text those
/// positions ever referred to. The [`BatchFlags`] are set on the batch
/// table beside the rows.
fn completion_rows(
    lua: &Lua,
    instance: u64,
    buffer_id: Option<BufferId>,
    utf16: bool,
    snapshot: CompletionSnapshot,
    flags: BatchFlags,
    items: Vec<Value>,
) -> mlua::Result<mlua::MultiValue> {
    let batch_token = {
        let Some(mut state) = lua.app_data_mut::<LspState>() else {
            return lsp_failure(lua, "unavailable", "lsp unavailable".to_owned());
        };
        let token = state.next_request;
        state.next_request += 1;
        token
    };
    let rows = lua.create_table()?;
    let head_line = snapshot.text.byte_to_line(snapshot.head) as u64;
    let mut refused: (usize, Option<String>) = (0, None);
    let mut eager: HashMap<usize, EagerExtras> = HashMap::new();
    {
        for (index, item) in items.iter().enumerate() {
            let Some(label) = item["label"].as_str() else {
                continue;
            };
            // `textEdit` (plain, or the insert half of an undeclared
            // InsertReplaceEdit) wins over `insertText` over the label.
            let edit = &item["textEdit"];
            let range = if edit["range"].is_object() {
                &edit["range"]
            } else {
                &edit["insert"]
            };
            let Ok(extensions) = edit_extensions(&snapshot, range, head_line, utf16) else {
                refused.0 += 1;
                refused.1.get_or_insert_with(|| label.to_owned());
                continue;
            };
            let row = lua.create_table()?;
            row.set("label", label)?;
            if let Some(kind) = item["kind"].as_u64().and_then(completion_kind_name) {
                row.set("kind", kind)?;
            }
            if let Some(detail) = item["detail"].as_str() {
                row.set("detail", detail)?;
            }
            if let Some(sort_text) = item["sortText"].as_str() {
                row.set("sort_text", sort_text)?;
            }
            if let Some(filter_text) = item["filterText"].as_str() {
                row.set("filter_text", filter_text)?;
            }
            let insert = edit["newText"]
                .as_str()
                .or_else(|| item["insertText"].as_str())
                .unwrap_or(label);
            let (insert, caret) = if item["insertTextFormat"].as_u64() == Some(2) {
                strip_snippet(insert)
            } else {
                (insert.to_owned(), None)
            };
            if insert != label {
                row.set("insert_text", insert)?;
            }
            if let Some(caret) = caret {
                row.set("caret_offset", caret)?;
            }
            let extensions = extensions.unwrap_or((0, 0));
            if extensions.0 > 0 {
                row.set("replace_before", extensions.0)?;
            }
            if extensions.1 > 0 {
                row.set("replace_after", extensions.1)?;
            }
            if let Some(extras) = eager_extras(&snapshot, item, extensions, utf16) {
                if let EagerExtras::Rejected(reason) = &extras {
                    log::warn!(
                        "lsp: refusing the additionalTextEdits of completion item \
                         '{label}': {reason}"
                    );
                }
                eager.insert(index, extras);
            }
            row.set("data_batch", batch_token)?;
            row.set("data_item", index)?;
            rows.push(row)?;
        }
    }
    if let (count, Some(first)) = &refused {
        log::warn!(
            "lsp: dropped {count} completion item(s) whose textEdit range does \
             not span the completed word (first: {first})"
        );
    }
    if let Some(mut state) = lua.app_data_mut::<LspState>() {
        let state = &mut *state;
        state.completion_batches.insert(
            batch_token,
            CompletionBatch {
                instance,
                buffer: buffer_id.unwrap_or_default(),
                utf16,
                items,
                eager,
                snapshot,
            },
        );
        state.batch_order.push_back(batch_token);
        while state.batch_order.len() > MAX_COMPLETION_BATCHES {
            if let Some(evicted) = state.batch_order.pop_front() {
                state.completion_batches.remove(&evicted);
            }
        }
    }
    let table = lua.create_table()?;
    table.set("batch", batch_token)?;
    table.set("incomplete", flags.incomplete)?;
    if flags.clipped {
        table.set("clipped", true)?;
    }
    table.set("items", rows)?;
    table.into_lua_multi(lua)
}

/// Short column names for `CompletionItemKind` (the `completion.kind`
/// paint). They are terse because the panel is a menu.
fn completion_kind_name(kind: u64) -> Option<&'static str> {
    Some(match kind {
        1 => "text",
        2 => "method",
        3 => "fn",
        4 => "ctor",
        5 => "field",
        6 => "var",
        7 => "class",
        8 => "iface",
        9 => "mod",
        10 => "prop",
        11 => "unit",
        12 => "value",
        13 => "enum",
        14 => "kw",
        15 => "snippet",
        16 => "color",
        17 => "file",
        18 => "ref",
        19 => "dir",
        20 => "member",
        21 => "const",
        22 => "struct",
        23 => "event",
        24 => "op",
        25 => "type",
        _ => return None,
    })
}

/// A tolerant snippet stripper, run only on `insertTextFormat: 2`
/// payloads. The declared `snippetSupport: false` makes conforming servers
/// send plain text, so this is defense in depth, not a feature.
/// Tab stops (`$n`/`${n}`) collapse to nothing, `${n:placeholder}` to its
/// placeholder (recursively), `${n|a,b|}` to its first choice; the first
/// `$0` marks the final caret as a byte offset into the stripped text.
/// `\` escapes the next character; anything unrecognized (variables,
/// malformed forms) passes through literally.
fn strip_snippet(text: &str) -> (String, Option<u32>) {
    let mut out = String::new();
    let mut caret = None;
    strip_snippet_into(text, &mut out, &mut caret, 0);
    (out, caret.map(|offset: usize| offset as u32))
}

fn strip_snippet_into(text: &str, out: &mut String, caret: &mut Option<usize>, depth: usize) {
    if depth > 4 {
        out.push_str(text);
        return;
    }
    let mut rest = text;
    while let Some(at) = rest.find(['\\', '$']) {
        out.push_str(&rest[..at]);
        let mut tail = rest[at..].chars();
        match tail.next() {
            Some('\\') => {
                // Escaped character passes through (`\$`, `\}`, `\\`);
                // a trailing lone backslash stays literal.
                match tail.next() {
                    Some(escaped) => {
                        out.push(escaped);
                        rest = &rest[at + 1 + escaped.len_utf8()..];
                    }
                    None => {
                        out.push('\\');
                        rest = "";
                    }
                }
            }
            _ => {
                // A `$` form. `body` is what follows the dollar.
                let body = &rest[at + 1..];
                if let Some(stop) = strip_tab_stop(body, out, caret, depth) {
                    rest = &body[stop..];
                } else {
                    out.push('$');
                    rest = body;
                }
            }
        }
    }
    out.push_str(rest);
}

/// Consume one tab-stop form at the start of `body`, appending its
/// collapsed text. Returns the consumed byte length, or `None` when the
/// form is not a tab stop (caller keeps the `$` literal).
fn strip_tab_stop(
    body: &str,
    out: &mut String,
    caret: &mut Option<usize>,
    depth: usize,
) -> Option<usize> {
    let digits = body.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 {
        // `$n`
        if body[..digits].trim_start_matches('0').is_empty() && caret.is_none() {
            *caret = Some(out.len());
        }
        return Some(digits);
    }
    let inner = body.strip_prefix('{')?;
    let close = brace_end(inner)?;
    let content = &inner[..close];
    let digits = content.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        // `${VAR…}` — a variable, not a tab stop; passes through literally.
        return None;
    }
    let is_final = content[..digits].trim_start_matches('0').is_empty();
    let tail = &content[digits..];
    if tail.is_empty() {
        // `${n}`
        if is_final && caret.is_none() {
            *caret = Some(out.len());
        }
    } else if let Some(placeholder) = tail.strip_prefix(':') {
        // `${n:placeholder}` — recursively strippable.
        strip_snippet_into(placeholder, out, caret, depth + 1);
    } else {
        // `${n|first,…|}` — the first choice stands in.
        let choices = tail.strip_prefix('|')?;
        let first = choices.split([',', '|']).next().unwrap_or_default();
        out.push_str(first);
    }
    // `{` + content + `}`.
    Some(1 + close + 1)
}

/// Byte offset of the `}` closing the brace group opened just before
/// `inner`, honoring nesting and `\` escapes. `None` when unclosed.
fn brace_end(inner: &str) -> Option<usize> {
    let mut level = 0usize;
    let mut escaped = false;
    for (at, c) in inner.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '{' => level += 1,
            '}' if level == 0 => return Some(at),
            '}' => level -= 1,
            _ => {}
        }
    }
    None
}

/// The LSP part of the C-g sweep: evict every pending request and send a
/// best-effort `$/cancelRequest` for ids still in flight. Waiters are
/// dropped unfired, since the sweep runs after `cancel_all` has already
/// dropped the parked commands. A response landing after the sweep finds no
/// token in the pump and is dropped there. The edit and action staging is
/// swept too: the detached buffers that staged edits' gathers created are
/// closed (nobody is left to apply or discard them), and action stashes are
/// dropped.
pub fn clear_requests(lua: &Lua) {
    let loaded: Vec<BufferId> = {
        let Some(mut state) = lua.app_data_mut::<LspState>() else {
            return;
        };
        let state = &mut *state;
        for (_, pending) in state.pending.drain() {
            if pending.response.is_none()
                && let Some(instance) = state.instances.get_mut(&pending.instance)
            {
                let _ = instance.server.send_notification(
                    "$/cancelRequest",
                    json!({ "id": pending.request_id.to_json() }),
                );
            }
        }
        state.staged_actions.clear();
        state.completion_batches.clear();
        state.batch_order.clear();
        state
            .staged_edits
            .drain()
            .flat_map(|(_, staged)| staged.loaded.into_values())
            .collect()
    };
    close_loaded(lua, loaded);
}

/// Close the buffers a gather created. No app data may be borrowed.
fn close_loaded(lua: &Lua, loaded: impl IntoIterator<Item = BufferId>) {
    for id in loaded {
        if let Err(err) = crate::buffer::close(lua, id) {
            log::warn!("lsp: a buffer loaded for an edit did not close: {err}");
        }
    }
}

/// Fail every in-flight request against `iid` with a synthesized
/// `SERVER_DIED`, waking the parked commands to resume `nil, lsp_down`.
fn fail_pending_for(state: &mut LspState, iid: u64, message: &str) {
    for pending in state.pending.values_mut().filter(|p| p.instance == iid) {
        if pending.response.is_none() {
            pending.response = Some(Err(ResponseError {
                code: SERVER_DIED,
                message: message.to_owned(),
                data: None,
            }));
            if let Some(waiter) = pending.waiter.take() {
                waiter();
            }
        }
    }
}

// ── Workspace edits (gather async, apply sync, all-or-nothing) ───────

/// Classify one target file of a workspace edit and pin its guard.
///
/// Ledger-attached buffers are pinned to the version flushed at request
/// time. An open but unattached buffer (the server computed from disk) is
/// safe only while unmodified, and is pinned to its current version. So is
/// one open under another path of the same file, attached or not, because the
/// server keeps the two paths apart. Everything else is a gather target. `Err`
/// is the environmental `(code, message)`.
fn classify_target(
    editor: &Editor,
    ledger: &HashMap<Utf8PathBuf, BufferId>,
    unattached: &HashMap<Utf8PathBuf, BufferId>,
    flushed: &HashMap<BufferId, u64>,
    aliases: &Aliases,
    path: &Utf8Path,
) -> Result<Option<(BufferId, u64)>, (&'static str, String)> {
    if let Some(&id) = ledger.get(path) {
        let Some(expected) = flushed.get(&id).copied() else {
            return Err((
                "stale",
                format!("{path} attached after the request — rerun"),
            ));
        };
        let Some(buffer) = editor.buffer(id) else {
            return Err(("stale", format!("{path} was closed — rerun")));
        };
        if buffer.version() != expected {
            return Err(("stale", format!("{path} changed since the request — rerun")));
        }
        return Ok(Some((id, expected)));
    }
    let Some((id, buffer)) = unattached
        .get(path)
        .copied()
        .or_else(|| aliases.holder(editor, path))
        .and_then(|id| Some((id, editor.buffer(id)?)))
    else {
        return Ok(None);
    };
    if buffer.is_modified() {
        return Err(("stale", format!("{path} has unsaved changes — save first")));
    }
    Ok(Some((id, buffer.version())))
}

/// The open buffers by the filesystem's own path of their file, for a target
/// that no buffer has under the server's spelling: a file reached through a
/// symlink is the same file. Built on the first such target, with one
/// `realpath` per open file.
#[derive(Default)]
struct Aliases(OnceCell<HashMap<String, BufferId>>);

impl Aliases {
    fn holder(&self, editor: &Editor, path: &Utf8Path) -> Option<BufferId> {
        let canonical = canonical_path(path.as_str())?;
        self.0
            .get_or_init(|| {
                editor
                    .buffer_ids()
                    .filter_map(|id| {
                        let path = editor.buffer(id)?.file_path()?;
                        Some((canonical_path(path.as_str())?, id))
                    })
                    .collect()
            })
            .get(&canonical)
            .copied()
    }
}

/// The file at `path` as the gather's load will see it, symlinks followed:
/// one synchronous stat per file a staged edit reaches that no buffer
/// holds. It runs while a response is being staged, never on a keystroke.
fn disk_identity_of(path: &Utf8Path) -> Option<FileIdentity> {
    fs_err::metadata(path)
        .ok()
        .map(|metadata| FileIdentity::from_metadata(&metadata))
}

/// Stage a normalized workspace edit, the first of stage, gather and apply:
/// classify every target, pin the guards, and hand Lua the summary —
/// `{ edit = token, files = { { path, open, edits } … } }`. The edits
/// themselves stay here. Any guard failure refuses the whole edit now,
/// before anything is staged.
fn stage_edit_summary(
    lua: &Lua,
    files: Vec<(Utf8PathBuf, Vec<WireEdit>)>,
    utf16: bool,
    flushed: &HashMap<BufferId, u64>,
) -> mlua::Result<mlua::MultiValue> {
    let staged = {
        let Some(mut state) = lua.app_data_mut::<LspState>() else {
            return lsp_failure(lua, "unavailable", "lsp unavailable".to_owned());
        };
        let Some(editor) = lua.app_data_ref::<Editor>() else {
            return lsp_failure(lua, "unavailable", "lsp unavailable".to_owned());
        };
        let state = &mut *state;
        let ledger: HashMap<Utf8PathBuf, BufferId> = state
            .sync
            .iter()
            .map(|(&id, entry)| (entry.path.clone(), id))
            .collect();
        // Resolved once per response: a rename can reach every file of a
        // project while a hundred buffers are open.
        let mut unattached: HashMap<Utf8PathBuf, BufferId> = HashMap::new();
        for id in editor.buffer_ids() {
            if !state.sync.contains_key(&id)
                && let Some(path) = editor.buffer(id).and_then(resolved_file_path)
            {
                unattached.entry(path).or_insert(id);
            }
        }
        let aliases = Aliases::default();
        let mut staged_files: Vec<StagedFileEdits> = Vec::new();
        for (path, edits) in files {
            let open =
                match classify_target(&editor, &ledger, &unattached, flushed, &aliases, &path) {
                    Ok(open) => open,
                    Err((code, message)) => return lsp_failure(lua, code, message),
                };
            // Each path's edits were computed against the file as it is, so
            // the second set would land on text the first has moved.
            if let Some((id, _)) = open
                && let Some(twin) = staged_files
                    .iter()
                    .find(|file| file.open.is_some_and(|(other, _)| other == id))
            {
                let message = format!("{} and {path} are the same file", twin.path);
                return lsp_failure(lua, "lsp_error", message);
            }
            let disk = if open.is_none() {
                disk_identity_of(&path)
            } else {
                None
            };
            staged_files.push(StagedFileEdits {
                path,
                edits,
                open,
                disk,
            });
        }
        let rows: Vec<_> = staged_files
            .iter()
            .map(|f| (f.path.clone(), f.open.is_some(), f.edits.len()))
            .collect();
        let token = state.next_request;
        state.next_request += 1;
        state.staged_edits.insert(
            token,
            StagedEdit {
                files: staged_files,
                utf16,
                loaded: HashMap::new(),
            },
        );
        (token, rows)
    };
    let (token, rows) = staged;
    let list = lua.create_table()?;
    for (i, (path, open, edits)) in rows.iter().enumerate() {
        let entry = lua.create_table()?;
        entry.set("path", path.as_str())?;
        entry.set("open", *open)?;
        entry.set("edits", *edits)?;
        list.set(i + 1, entry)?;
    }
    let table = lua.create_table()?;
    table.set("edit", token)?;
    table.set("files", list)?;
    table.into_lua_multi(lua)
}

/// Record a gather-loaded detached buffer against its staged edit, so the
/// staging owns it: an abort — Rust-side or the C-g sweep — closes it.
/// A missing token means the staging was already evicted, and the `false`
/// returned tells the gather to stop.
fn adopt_loaded(lua: &Lua, token: u64, path: Utf8PathBuf, id: BufferId) -> bool {
    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return false;
    };
    match state.staged_edits.get_mut(&token) {
        Some(staged) => {
            staged.loaded.insert(path, id);
            true
        }
        None => false,
    }
}

/// Drop a staged edit and close every buffer its gather created, for the
/// Lua-side failure paths.
fn discard_edit(lua: &Lua, token: u64) {
    let staged = lua
        .app_data_mut::<LspState>()
        .and_then(|mut state| state.staged_edits.remove(&token));
    let Some(staged) = staged else {
        return;
    };
    close_loaded(lua, staged.loaded.into_values());
}

/// One wire edit resolved against a buffer: `(start, end, replacement)`
/// byte offsets into the text the version guard pinned.
type ConvertedEdit = (usize, usize, String);

/// One file's edits converted to byte offsets against its buffer's
/// current text, validated: ranges ordered, in bounds by clamping, and
/// non-overlapping (ties between zero-width inserts allowed). Returned
/// ascending by position with array order preserved on ties.
fn convert_file_edits(
    buffer: &Buffer,
    edits: &[WireEdit],
    utf16: bool,
) -> Result<Vec<ConvertedEdit>, String> {
    let mut converted: Vec<ConvertedEdit> = Vec::with_capacity(edits.len());
    for edit in edits {
        let start = position_to_offset(buffer, edit.start, utf16);
        let end = position_to_offset(buffer, edit.end, utf16);
        if end < start {
            return Err("server sent an inverted edit range".to_owned());
        }
        converted.push((start, end, edit.text.clone()));
    }
    converted.sort_by_key(|&(start, end, _)| (start, end));
    for pair in converted.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err("server sent overlapping edits".to_owned());
        }
    }
    Ok(converted)
}

/// Consume a staged edit and apply it, the last step: re-check every
/// pinned version, convert and validate every file's edits, and only
/// then mutate, with one `transact_buffer` undo node per buffer. Any failure
/// aborts the whole apply with nothing written and the gather buffers
/// closed. Resumes `{ applied = n }` to the echoing command.
fn apply_staged_edit(lua: &Lua, token: u64) -> mlua::Result<mlua::MultiValue> {
    let staged = lua
        .app_data_mut::<LspState>()
        .and_then(|mut state| state.staged_edits.remove(&token));
    let Some(staged) = staged else {
        return lsp_failure(lua, "cancelled", "edit was cancelled".to_owned());
    };
    // Closing a buffer needs the editor free, so the failures come out here.
    let applied = match lua.app_data_mut::<Editor>() {
        Some(mut editor) => apply_to_buffers(&mut editor, &staged),
        None => Err(("unavailable", "lsp unavailable".to_owned())),
    };
    match applied {
        Ok(applied) => {
            let table = lua.create_table()?;
            table.set("applied", applied)?;
            table.into_lua_multi(lua)
        }
        Err((code, message)) => {
            close_loaded(lua, staged.loaded.into_values());
            lsp_failure(lua, code, message)
        }
    }
}

/// Edit every buffer `staged` names, or none of them. Returns the number of
/// edits, or the code and message of what stood in the way.
fn apply_to_buffers(
    editor: &mut Editor,
    staged: &StagedEdit,
) -> Result<usize, (&'static str, String)> {
    // Resolve and validate everything before touching anything.
    let mut batches: Vec<(BufferId, Vec<ConvertedEdit>)> = Vec::new();
    for file in &staged.files {
        let id = match file.open {
            Some((id, expected)) => {
                if editor.buffer(id).map(Buffer::version) != Some(expected) {
                    let message = format!("{} changed during the edit — rerun", file.path);
                    return Err(("stale", message));
                }
                id
            }
            None => match staged.loaded.get(&file.path) {
                Some(&id) => id,
                None => {
                    let message = format!("{} was not loaded", file.path);
                    return Err(("io_read", message));
                }
            },
        };
        let Some(buffer) = editor.buffer(id) else {
            let message = format!("{} was closed mid-edit", file.path);
            return Err(("stale", message));
        };
        if file.open.is_none() && buffer.disk_identity() != file.disk {
            let message = format!("{} changed on disk during the edit — rerun", file.path);
            return Err(("stale", message));
        }
        match convert_file_edits(buffer, &file.edits, staged.utf16) {
            Ok(converted) => batches.push((id, converted)),
            Err(message) => return Err(("lsp_error", message)),
        }
    }

    let mut applied = 0usize;
    for (id, converted) in batches {
        let result = editor.transact_buffer(id, |buf| {
            // Descending application: each edit is its own mini-batch so a
            // replace never ties an unrelated insert inside one `apply`
            // (whose conservative overlap rule would drop it). Reverse
            // order keeps same-position inserts in array order and leaves
            // lower offsets untouched by higher applications.
            for (start, end, text) in converted.iter().rev() {
                let mut ops = Vec::with_capacity(2);
                if end > start {
                    ops.push(EditOp::Delete {
                        range: *start..*end,
                    });
                }
                if !text.is_empty() {
                    ops.push(EditOp::Insert {
                        at: *start,
                        text: text.clone(),
                    });
                }
                if ops.is_empty() {
                    continue;
                }
                let outcome = buf.apply(&ops)?;
                if !outcome.dropped.is_empty() {
                    log::error!(
                        "lsp apply dropped {} op(s) from an edit validated non-overlapping",
                        outcome.dropped.len()
                    );
                }
                applied += 1;
            }
            Ok(())
        });
        if let Err(err) = result {
            // Unreachable (validated above). If it happens anyway, stop
            // rather than continue half-applied.
            let message = format!("apply failed: {err}");
            return Err(("lsp_error", message));
        }
    }
    Ok(applied)
}

/// Decide what a picked (or freshly resolved) code action means next:
/// stage its edit, send its command, or park again on a resolve round
/// trip, surfaced to Lua as `{ edit … }`, `{ command = token }`, or
/// `{ resolve = token }` (`nil` when the action carries nothing). The command
/// of an action that has an edit too runs after the edit, so it is stashed as
/// a pick of its own and the edit's table names it: `{ edit …, next = token }`.
/// `resolved`
/// says that the action is already the answer to a resolve. Asking again would
/// get the same answer, so one that still carries nothing ends here.
fn action_outcome(
    lua: &Lua,
    action: &Value,
    instance: u64,
    utf16: bool,
    flushed: &HashMap<BufferId, u64>,
    resolved: bool,
) -> mlua::Result<mlua::MultiValue> {
    // A `Command` literal has a string `command`; a `CodeAction` nests one.
    let command = match &action["command"] {
        Value::String(_) => Some(action),
        Value::Object(_) => Some(&action["command"]),
        _ => None,
    };
    if action["edit"].is_object() {
        let files = match normalize_workspace_edit(&action["edit"]) {
            Ok(files) => files,
            Err(message) => return lsp_failure(lua, "lsp_error", message),
        };
        if !files.is_empty() {
            let outcome = stage_edit_summary(lua, files, utf16, flushed)?;
            if let Some(command) = command
                && let Some(mlua::Value::Table(summary)) = outcome.front()
                && let Some(mut state) = lua.app_data_mut::<LspState>()
            {
                let token = state.next_request;
                state.next_request += 1;
                state.staged_actions.insert(
                    token,
                    StagedActions {
                        instance,
                        utf16,
                        flushed: HashMap::new(),
                        actions: vec![command.clone()],
                    },
                );
                summary.set("next", token)?;
            }
            return Ok(outcome);
        }
    }
    if let Some(command) = command {
        let params = json!({
            "command": command["command"],
            "arguments": command["arguments"],
        });
        return match send_follow_up(lua, instance, RequestKind::ExecuteCommand, params, utf16) {
            Ok(token) => {
                let table = lua.create_table()?;
                table.set("command", token)?;
                table.into_lua_multi(lua)
            }
            Err((code, message)) => lsp_failure(lua, code, message),
        };
    }
    // Neither edit nor command: the action arrived lazy and needs the
    // resolve round trip to fill in its edit, which is another yield.
    if !resolved && action.is_object() && !action["title"].is_null() {
        return match send_follow_up(
            lua,
            instance,
            RequestKind::CodeActionResolve,
            action.clone(),
            utf16,
        ) {
            Ok(token) => {
                let Some(mut state) = lua.app_data_mut::<LspState>() else {
                    return lsp_failure(lua, "unavailable", "lsp unavailable".to_owned());
                };
                if let Some(pending) = state.pending.get_mut(&token) {
                    pending.flushed = flushed.clone();
                }
                drop(state);
                let table = lua.create_table()?;
                table.set("resolve", token)?;
                table.into_lua_multi(lua)
            }
            Err((code, message)) => lsp_failure(lua, code, message),
        };
    }
    mlua::Value::Nil.into_lua_multi(lua)
}

/// Send a pick-initiated follow-up request (`workspace/executeCommand`,
/// `codeAction/resolve`) against `instance`, minting a pending entry the
/// usual park/take cycle consumes. A command acts on the documents as they
/// are, the action's own edit included, so it flushes them first. A resolve
/// has no new barrier: the flushed snapshot still guards any edit the
/// response stages.
fn send_follow_up(
    lua: &Lua,
    instance: u64,
    kind: RequestKind,
    params: Value,
    utf16: bool,
) -> Result<u64, (&'static str, String)> {
    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return Err(("unavailable", "lsp unavailable".to_owned()));
    };
    let Some(editor) = lua.app_data_ref::<Editor>() else {
        return Err(("unavailable", "lsp unavailable".to_owned()));
    };
    let state = &mut *state;
    let Some(inst) = state.instances.get_mut(&instance) else {
        return Err(("lsp_down", "server is gone".to_owned()));
    };
    let method = kind.method();
    if !inst.server.supports(method) {
        return Err((
            "unsupported",
            format!("{} does not support {method}", inst.name),
        ));
    }
    if matches!(kind, RequestKind::ExecuteCommand) {
        flush_instance(&editor, inst, instance, &mut state.sync);
    }
    let token = state.next_request;
    state.next_request += 1;
    let request_id = match inst
        .server
        .send_request(method, params, RequestToken(token))
    {
        Ok(request_id) => request_id,
        Err(_) => return Err(("lsp_down", format!("{} is down", inst.name))),
    };
    state.pending.insert(
        token,
        PendingLspRequest {
            instance,
            request_id,
            kind,
            utf16,
            buffer: None,
            flushed: HashMap::new(),
            completion: None,
            waiter: None,
            response: None,
        },
    );
    log::debug!("lsp: {method} sent as token {token}");
    Ok(token)
}

/// Apply a just-accepted candidate's eager `additionalTextEdits`, inside
/// the accept's undo hold and *before* its main edit.
///
/// The edits are in the request snapshot's coordinates (*S*); the buffer
/// is at accept time (*A*). The two differ only by what the user typed
/// while the response was in flight. While the session lives, that is an
/// insertion at the caret: the prefix grows, the anchor stays put, and
/// nothing else moves. `anchor` and `head` are the session's live offsets,
/// read before any mutation. The guard checks that this is what happened, and
/// only then shifts each offset past the request head by the typed-ahead
/// delta. Anything else refuses the whole set, because an auto-import
/// placed at a position computed from text that changed for some other
/// reason silently corrupts the buffer. An unchanged version skips the
/// shift, because the text is the text the offsets were resolved against.
/// The overlap check against the span the accept replaces is never skipped;
/// it is redone here on the remapped offsets. That span follows the caret
/// rather than the text, so it can move over an edit while the version stays
/// the same, and it can grow over an edit that begins at the request head
/// and therefore does not shift.
///
/// Applied here rather than after the main edit because *these* are the
/// coordinates the server sent: the main edit is caret-relative and its
/// cursor marks remap across whatever this writes.
fn completion_extras(
    lua: &Lua,
    view_id: ViewId,
    batch: u64,
    index: usize,
    anchor: usize,
    head: usize,
) -> mlua::Result<mlua::MultiValue> {
    let nil = |lua: &Lua| mlua::Value::Nil.into_lua_multi(lua);
    let Some(editor) = lua.app_data_ref::<Editor>() else {
        return nil(lua);
    };
    let Some(state) = lua.app_data_ref::<LspState>() else {
        return nil(lua);
    };
    let Some(id) = editor.view(view_id).map(|view| view.buffer_id()) else {
        return nil(lua);
    };
    let (Some(stash), Some(buffer)) = (state.completion_batches.get(&batch), editor.buffer(id))
    else {
        return nil(lua);
    };
    if stash.buffer != id {
        return nil(lua);
    }
    let (edits, extends) = match stash.eager.get(&index) {
        Some(EagerExtras::Ready { edits, extends }) => (edits, *extends),
        // The set was refused at response time. The accept itself is
        // landing, so say once that the server's extra edits are not part of
        // it. Silently dropping an auto-import would leave a completion that
        // does not compile, with no explanation.
        Some(EagerExtras::Rejected(reason)) => {
            return lsp_failure(
                lua,
                "rejected",
                format!(
                    "auto-import edits from the server were rejected ({reason}); \
                     only the completion was inserted"
                ),
            );
        }
        None => return nil(lua),
    };
    let snapshot = &stash.snapshot;
    let stale = |lua: &Lua| {
        let path = state
            .sync
            .get(&id)
            .map_or_else(|| "the buffer".to_owned(), |entry| entry.path.to_string());
        lsp_failure(
            lua,
            "stale",
            format!("{path} changed since the completion request — rerun"),
        )
    };
    let delta = if buffer.version() == snapshot.version {
        // Nothing was typed, so every offset still names the text it was
        // resolved against and the remap below is the identity.
        0
    } else {
        let Some(delta) = head.checked_sub(snapshot.head) else {
            return stale(lua);
        };
        let grew = buffer.len_bytes() == snapshot.text.len_bytes() + delta;
        let typed = buffer
            .slice(anchor, head)
            .is_ok_and(|now| now.starts_with(&snapshot.text.slice(snapshot.anchor..snapshot.head)));
        if anchor != snapshot.anchor || !grew || !typed {
            return stale(lua);
        }
        delta
    };
    // An offset at or before the request head is unaffected by the
    // typed-ahead insertion; everything past it moved by `delta`.
    let shift = |offset: usize| {
        if offset <= snapshot.head {
            offset
        } else {
            offset + delta
        }
    };
    let remapped: Vec<ConvertedEdit> = edits
        .iter()
        .map(|(start, end, text)| (shift(*start), shift(*end), text.clone()))
        .collect();
    // The response-time overlap check, redone on the remapped offsets
    // against the span the accept is *now* about to replace. That span can
    // differ from the one the set was checked against in two ways: a
    // refilter moves the caret without touching the text, and typed-ahead
    // carries the head right past an edit that begins at the request head,
    // which the shift leaves in place by design. Either way, an edit that
    // did not overlap the request-time span can fall inside the live one.
    // The set is refused then, because two edits into one span would corrupt
    // the text.
    let live = (
        anchor.saturating_sub(extends.0 as usize),
        head.saturating_add(extends.1 as usize)
            .min(buffer.len_bytes()),
    );
    if remapped
        .iter()
        .any(|&(start, end, _)| start < live.1 && end > live.0)
    {
        return stale(lua);
    }
    drop(state);
    drop(editor);

    let Some(mut editor) = lua.app_data_mut::<Editor>() else {
        return nil(lua);
    };
    // Through the *view*, not `transact_buffer`: the accept's undo hold
    // coalesces a transaction only while the pending group belongs to the
    // holding view, and a view-less transaction leaves it unattributed.
    // That would put the main edit in a second node.
    let applied = editor.transact(view_id, |_view, buf| {
        // Descending, one `apply` per edit, as the workspace-edit apply does
        // and for the same reason: a batch that ties a replace and an
        // unrelated insert is resolved conservatively.
        for (start, end, text) in remapped.iter().rev() {
            let mut ops = Vec::with_capacity(2);
            if end > start {
                ops.push(EditOp::Delete {
                    range: *start..*end,
                });
            }
            if !text.is_empty() {
                ops.push(EditOp::Insert {
                    at: *start,
                    text: text.clone(),
                });
            }
            if !ops.is_empty() {
                buf.apply(&ops)?;
            }
        }
        Ok(())
    });
    match applied {
        Ok(()) => {
            // The main edit follows in this same segment through positional
            // APIs; the guard above is the acknowledgment the staleness
            // check requires (DESIGN §4.2).
            let version = editor.buffer(id).map(Buffer::version).unwrap_or_default();
            crate::stale::bless(lua, id, version);
            let table = lua.create_table()?;
            table.set("applied", remapped.len())?;
            table.into_lua_multi(lua)
        }
        // Unreachable (validated at response time). If it happens anyway,
        // fail rather than leave a half-applied set behind.
        Err(err) => lsp_failure(lua, "lsp_error", format!("apply failed: {err}")),
    }
}

/// The accept's finish: what remains to be done for a just-accepted
/// candidate beyond its main edit. `nil` when nothing (eager extras already
/// applied, batch evicted, resolve unsupported, server gone). The accept has
/// already succeeded, so a failure here only degrades it.
///
/// This handles only the resolve case: a `data`-carrying item with no eager
/// `additionalTextEdits` sends `completionItem/resolve` and returns
/// `{ resolve = token }` for the accept tail to park on, with the guard
/// pinned at the flush this send forced, which is the single-buffer
/// degenerate case of a workspace edit. Because the send happens after the
/// main insert, a resolved item's edits are in *post-insert* coordinates and
/// are converted against the post-insert text, which is what the pinned
/// guard asserts is still there. Eager extras take the opposite path —
/// request coordinates, applied before the main edit by
/// [`completion_extras`] — because the server computed them before the
/// insert existed.
fn completion_finish(
    lua: &Lua,
    id: BufferId,
    batch: u64,
    index: usize,
) -> mlua::Result<mlua::MultiValue> {
    let nil = |lua: &Lua| mlua::Value::Nil.into_lua_multi(lua);
    let (resolve_item, instance, utf16) = {
        let Some(state) = lua.app_data_ref::<LspState>() else {
            return nil(lua);
        };
        let Some(stash) = state.completion_batches.get(&batch) else {
            return nil(lua);
        };
        if stash.buffer != id {
            return nil(lua);
        }
        let Some(item) = stash.items.get(index) else {
            return nil(lua);
        };
        // An item whose eager set was refused does not fall through to a
        // resolve: the server already said what it wanted applied.
        let needs_resolve = !stash.eager.contains_key(&index) && !item["data"].is_null();
        (
            needs_resolve.then(|| item.clone()),
            stash.instance,
            stash.utf16,
        )
    };
    let Some(item) = resolve_item else {
        return nil(lua);
    };
    flush_before_request(lua, id);
    let token = {
        let Some(mut state) = lua.app_data_mut::<LspState>() else {
            return nil(lua);
        };
        let state = &mut *state;
        let flushed_version = state.sync.get(&id).map(|entry| entry.last_flushed_version);
        let Some(inst) = state.instances.get_mut(&instance) else {
            return nil(lua);
        };
        if inst.server.state() == Lifecycle::Dead || !inst.server.supports("completionItem/resolve")
        {
            return nil(lua);
        }
        let token = state.next_request;
        state.next_request += 1;
        let Ok(request_id) =
            inst.server
                .send_request("completionItem/resolve", item, RequestToken(token))
        else {
            return nil(lua);
        };
        state.pending.insert(
            token,
            PendingLspRequest {
                instance,
                request_id,
                kind: RequestKind::CompletionResolve,
                utf16,
                buffer: Some(id),
                flushed: flushed_version
                    .map(|version| HashMap::from([(id, version)]))
                    .unwrap_or_default(),
                completion: None,
                waiter: None,
                response: None,
            },
        );
        token
    };
    log::debug!("lsp: completionItem/resolve sent as token {token}");
    let table = lua.create_table()?;
    table.set("resolve", token)?;
    table.into_lua_multi(lua)
}

/// A buffer is being closed from Lua: detach it and drop what is held for
/// it before the editor entry disappears, since `didClose` still reads that
/// entry.
pub(crate) fn buffer_closed(lua: &Lua, id: BufferId) {
    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return;
    };
    let Some(editor) = lua.app_data_ref::<Editor>() else {
        return;
    };
    forget_buffer(lua, &mut state, &editor, id);
}

/// Bare `TextEdit[]` (a formatting response, or one file's slot in a
/// workspace edit). One malformed entry — a missing range or `newText`,
/// or a line/character that isn't a non-negative integer — gets the whole
/// batch refused rather than just that entry dropped: applying the
/// readable remainder would apply a fragment of an edit set the server
/// never intended to be split. For the same reason a workspace edit is
/// refused whole over an unsupported resource operation. A
/// container that is present but not an array (an object, a string, a
/// number) is refused the same way; `null` and an absent key are the
/// legitimate "no edits" cases and pass through as empty. Validation beyond
/// readability (ranges, overlap) still runs against the buffer at apply
/// time.
fn normalize_text_edits(result: &Value) -> Result<Vec<WireEdit>, String> {
    let edits = match result {
        Value::Null => return Ok(Vec::new()),
        Value::Array(edits) => edits,
        _ => {
            return Err("the edit list is not an array, \
                         so the edit set was rejected"
                .to_owned());
        }
    };
    edits.iter().map(normalize_text_edit).collect()
}

fn normalize_text_edit(edit: &Value) -> Result<WireEdit, String> {
    fn missing() -> String {
        "an edit is missing its range or newText, so the edit set was rejected".to_owned()
    }
    fn position(point: &Value) -> Result<(u64, u64), String> {
        let line = point.get("line").ok_or_else(missing)?;
        let character = point.get("character").ok_or_else(missing)?;
        match (line.as_u64(), character.as_u64()) {
            (Some(line), Some(character)) => Ok((line, character)),
            _ => Err(
                "an edit's line or character is not a non-negative integer, \
                      so the edit set was rejected"
                    .to_owned(),
            ),
        }
    }

    let range = edit.get("range").ok_or_else(missing)?;
    let start = position(range.get("start").ok_or_else(missing)?)?;
    let end = position(range.get("end").ok_or_else(missing)?)?;
    let text = edit
        .get("newText")
        .and_then(Value::as_str)
        .ok_or_else(missing)?;
    Ok(WireEdit {
        start,
        end,
        text: text.to_owned(),
    })
}

/// A `WorkspaceEdit` flattened to per-path edit lists. Both encodings
/// land here, and `documentChanges` wins when present (the spec's rule).
/// Resource operations (create/rename/delete file) get the whole edit
/// refused, because applying the text half of an edit whose file operations
/// were skipped would corrupt the workspace.
fn normalize_workspace_edit(result: &Value) -> Result<Vec<(Utf8PathBuf, Vec<WireEdit>)>, String> {
    let mut files: Vec<(Utf8PathBuf, Vec<WireEdit>)> = Vec::new();
    let mut push = |uri: &str, edits: Vec<WireEdit>| -> Result<(), String> {
        let Some(path) = server_path(uri) else {
            return Err(format!("edit targets a non-file uri: {uri}"));
        };
        match files.iter_mut().find(|(p, _)| p == &path) {
            Some((_, existing)) => existing.extend(edits),
            None => files.push((path, edits)),
        }
        Ok(())
    };
    if let Some(changes) = result["documentChanges"].as_array() {
        for change in changes {
            if let Some(uri) = change["textDocument"]["uri"].as_str() {
                push(uri, normalize_text_edits(&change["edits"])?)?;
            } else if change["kind"].is_string() {
                return Err("edit contains file operations (unsupported)".to_owned());
            }
        }
    } else if let Some(changes) = result["changes"].as_object() {
        for (uri, edits) in changes {
            push(uri, normalize_text_edits(edits)?)?;
        }
    }
    files.retain(|(_, edits)| !edits.is_empty());
    Ok(files)
}

/// One display-ready location row for the definition/references surfaces:
/// 1-based line/col (byte-exact when resolved against an open buffer,
/// wire passthrough otherwise), the 0-based wire character kept for exact
/// re-resolution after a cross-file load, and the target line's text
/// (empty for unopened files).
struct LocationRow {
    path: Utf8PathBuf,
    line: u64,
    col: u64,
    character: u64,
    text: String,
}

fn resolve_location(
    lua: &Lua,
    open_buffers: &HashMap<Utf8PathBuf, BufferId>,
    utf16: bool,
    (uri, line, character): (String, u64, u64),
) -> Option<LocationRow> {
    let path = server_path(&uri)?;
    let resolved = open_buffers.get(&path).and_then(|&id| {
        let editor = lua.app_data_ref::<Editor>()?;
        let buffer = editor.buffer(id)?;
        let offset = position_to_offset(buffer, (line, character), utf16);
        let (display_line, display_col) = buffer.byte_to_line_col(offset).ok()?;
        let text = buffer
            .line(display_line)
            .map(|text| text.trim_end_matches(['\n', '\r']).to_owned())
            .unwrap_or_default();
        Some((display_line as u64 + 1, display_col as u64 + 1, text))
    });
    let (line, col, text) = resolved.unwrap_or((line + 1, character + 1, String::new()));
    Some(LocationRow {
        path,
        line,
        col,
        character,
        text,
    })
}

/// Hover contents, flattened to one string: `MarkupContent`, a bare
/// `MarkedString`, or an array of them (joined by blank lines). `None`
/// for a null result or all-empty contents.
fn normalize_hover(result: &Value) -> Option<String> {
    fn marked_string(value: &Value) -> Option<String> {
        match value {
            Value::String(s) => Some(s.clone()),
            Value::Object(_) => value["value"].as_str().map(str::to_owned),
            _ => None,
        }
    }
    let contents = result.get("contents")?;
    let text = match contents {
        Value::Array(items) => items
            .iter()
            .filter_map(marked_string)
            .filter(|part| !part.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        other => marked_string(other)?,
    };
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Definition/references targets as `(uri, line, character)` triples —
/// `Location`, `Location[]`, and `LocationLink[]` all flatten here (links
/// point at their `targetSelectionRange`, the name itself).
fn normalize_locations(result: &Value) -> Vec<(String, u64, u64)> {
    fn location(value: &Value) -> Option<(String, u64, u64)> {
        let (uri, start) = if let Some(uri) = value["uri"].as_str() {
            (uri, &value["range"]["start"])
        } else {
            let uri = value["targetUri"].as_str()?;
            (uri, &value["targetSelectionRange"]["start"])
        };
        Some((
            uri.to_owned(),
            start["line"].as_u64().unwrap_or(0),
            start["character"].as_u64().unwrap_or(0),
        ))
    }
    match result {
        Value::Array(items) => items.iter().filter_map(location).collect(),
        Value::Object(_) => location(result).into_iter().collect(),
        _ => Vec::new(),
    }
}

/// Location rows as the `{locations, utf16}` table the list commands
/// consume (the results-buffer grammar).
fn locations_table(lua: &Lua, rows: &[LocationRow], utf16: bool) -> mlua::Result<mlua::Table> {
    let list = lua.create_table()?;
    for (i, row) in rows.iter().enumerate() {
        let entry = lua.create_table()?;
        entry.set("path", row.path.as_str())?;
        entry.set("line", row.line)?;
        entry.set("col", row.col)?;
        entry.set("character", row.character)?;
        entry.set("text", row.text.as_str())?;
        list.set(i + 1, entry)?;
    }
    let table = lua.create_table()?;
    table.set("locations", list)?;
    table.set("utf16", utf16)?;
    Ok(table)
}

/// `workspace/symbol` results as `((uri, line, character), label)` rows —
/// `SymbolInformation[]` and `WorkspaceSymbol[]` both flatten here. A
/// `WorkspaceSymbol` may carry a range-less `{uri}` location, but only
/// when the client declared `resolveSupport`. iota does not, so a missing
/// range is a server bug, tolerated by clamping to the file's start.
fn normalize_symbols(result: &Value) -> Vec<((String, u64, u64), String)> {
    let Value::Array(items) = result else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let name = item["name"].as_str()?;
            let uri = item["location"]["uri"].as_str()?.to_owned();
            let start = &item["location"]["range"]["start"];
            let line = start["line"].as_u64().unwrap_or(0);
            let character = start["character"].as_u64().unwrap_or(0);
            let mut label = match symbol_kind_name(item["kind"].as_u64()) {
                Some(kind) => format!("{name} [{kind}]"),
                None => name.to_owned(),
            };
            if let Some(container) = item["containerName"].as_str().filter(|c| !c.is_empty()) {
                label.push_str(" — ");
                label.push_str(container);
            }
            Some(((uri, line, character), label))
        })
        .collect()
}

/// `SymbolKind` (LSP 3.17 §symbolKind) as a display word. Unknown values
/// read as `None`, so the label omits the bracket.
fn symbol_kind_name(kind: Option<u64>) -> Option<&'static str> {
    Some(match kind? {
        1 => "file",
        2 => "module",
        3 => "namespace",
        4 => "package",
        5 => "class",
        6 => "method",
        7 => "property",
        8 => "field",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "function",
        13 => "variable",
        14 => "constant",
        15 => "string",
        16 => "number",
        17 => "boolean",
        18 => "array",
        19 => "object",
        20 => "key",
        21 => "null",
        22 => "enum member",
        23 => "struct",
        24 => "event",
        25 => "operator",
        26 => "type parameter",
        _ => return None,
    })
}

/// The active signature, normalized for the panel: its label, each
/// parameter as a `[start, stop)` byte range into that label, which one is
/// active, and its documentation flattened to text.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SignatureHelp {
    label: String,
    parameters: Vec<(usize, usize)>,
    /// 0-based index into `parameters` — the kept list, so a parameter the
    /// label could not place never shifts the highlight onto a neighbor.
    active_parameter: Option<usize>,
    documentation: Option<String>,
}

/// A `string | MarkupContent` documentation field, trimmed; `None` when
/// absent or blank.
fn documentation_text(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(s) => s.as_str(),
        Value::Object(_) => value["value"].as_str()?,
        _ => return None,
    };
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Map an offset in the negotiated encoding's units onto a byte offset of
/// `label`; `None` past the end or inside a scalar.
fn label_unit_to_byte(label: &str, unit: u64, utf16: bool) -> Option<usize> {
    let unit = usize::try_from(unit).ok()?;
    if !utf16 {
        return (unit <= label.len() && label.is_char_boundary(unit)).then_some(unit);
    }
    let mut units = 0usize;
    for (byte, c) in label.char_indices() {
        if units == unit {
            return Some(byte);
        }
        if units > unit {
            return None;
        }
        units += c.len_utf16();
    }
    (units == unit).then_some(label.len())
}

/// The active signature with its parameters placed in the label.
/// `ParameterInformation.label` is either a substring of the signature
/// label — placed left to right, so a repeated name finds its own
/// occurrence — or a `[start, end]` pair of offsets in the negotiated
/// encoding. A parameter the label cannot place is dropped, and the
/// active index follows the kept list.
fn normalize_signature(result: &Value, utf16: bool) -> Option<SignatureHelp> {
    let signatures = result.get("signatures")?.as_array()?;
    let active = result["activeSignature"].as_u64().unwrap_or(0) as usize;
    let signature = signatures.get(active).or_else(|| signatures.first())?;
    let label = signature["label"].as_str()?.to_owned();

    let mut parameters = Vec::new();
    // The wire index each kept parameter came from, for the active lookup.
    let mut kept_from = Vec::new();
    let mut cursor = 0usize;
    if let Some(params) = signature["parameters"].as_array() {
        for (index, param) in params.iter().enumerate() {
            let range = match &param["label"] {
                Value::String(name) if !name.is_empty() => label[cursor..]
                    .find(name.as_str())
                    .map(|at| (cursor + at, cursor + at + name.len())),
                Value::Array(pair) => match (pair.first(), pair.get(1)) {
                    (Some(start), Some(end)) => {
                        let start = label_unit_to_byte(&label, start.as_u64()?, utf16);
                        let end = label_unit_to_byte(&label, end.as_u64()?, utf16);
                        match (start, end) {
                            (Some(start), Some(end)) if start < end => Some((start, end)),
                            _ => None,
                        }
                    }
                    _ => None,
                },
                _ => None,
            };
            if let Some((start, end)) = range {
                cursor = cursor.max(end);
                parameters.push((start, end));
                kept_from.push(index);
            }
        }
    }
    // 3.16: the signature's own activeParameter overrides the top-level one.
    let active_parameter = signature["activeParameter"]
        .as_u64()
        .or_else(|| result["activeParameter"].as_u64())
        .and_then(|wire| kept_from.iter().position(|&from| from as u64 == wire));
    Some(SignatureHelp {
        label,
        parameters,
        active_parameter,
        documentation: documentation_text(&signature["documentation"]),
    })
}

/// Convert one LSP position to a byte offset against `text`. Publishes are
/// gated on version equality, request-time conversions run against
/// just-flushed text, and response-time conversions run against the
/// retained request snapshot, so `text` always *is* the text the position
/// refers to. Everything clamps: a line past the end goes to EOF, a column
/// past the content to the content end, and a column mid-codepoint to the
/// boundary before it. A caller that must not act on a clamped answer checks
/// the wire line itself (`completion_rows`).
///
/// Every step is an index lookup, never a walk of the line: a server can
/// name thousands of positions on one line of a minified file.
fn position_to_offset_in(
    text: &dyn TextStore,
    (line, character): (u64, u64),
    utf16: bool,
) -> usize {
    let line = usize::try_from(line).unwrap_or(usize::MAX);
    if line >= text.len_lines() {
        return text.len_bytes();
    }
    let character = usize::try_from(character).unwrap_or(usize::MAX);
    let start = text.line_to_byte(line);
    let end = start + text.line_content_len_bytes(line);
    if utf16 {
        let unit = text.byte_to_utf16(start).saturating_add(character);
        return text.utf16_to_byte(unit.min(text.byte_to_utf16(end)));
    }
    let mut offset = start.saturating_add(character).min(end);
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

pub(crate) fn position_to_offset(buffer: &Buffer, position: (u64, u64), utf16: bool) -> usize {
    position_to_offset_in(buffer.store(), position, utf16)
}

/// [`position_to_offset`]'s inverse, for request params: a byte offset
/// (clamped to the buffer) becomes `(line, character)` in the negotiated
/// encoding. In UTF-16 an offset inside a character maps to the character's
/// end.
fn offset_to_position(buffer: &Buffer, offset: usize, utf16: bool) -> (u64, u64) {
    let text = buffer.store();
    let mut offset = offset.min(text.len_bytes());
    let line = text.byte_to_line(offset);
    let start = text.line_to_byte(line);
    if !utf16 {
        return (line as u64, (offset - start) as u64);
    }
    while !text.is_char_boundary(offset) {
        offset += 1;
    }
    let units = text.byte_to_utf16(offset) - text.byte_to_utf16(start);
    (line as u64, units as u64)
}

// ── Helpers ──────────────────────────────────────────────────────────

fn version_i32(version: u64) -> i32 {
    i32::try_from(version).unwrap_or(i32::MAX)
}

/// The file `buffer` names, resolved as every other path is: against the
/// process working directory, `.` and `..` folded.
fn resolved_file_path(buffer: &Buffer) -> Option<Utf8PathBuf> {
    buffer.file_path().map(|path| resolve_path(path.as_str()))
}

/// The file a server's URI names, in the form [`resolved_file_path`] gives,
/// so the two compare as paths whatever the server escapes in its URIs. (Path
/// equality also ignores a Windows drive letter's case, on which servers
/// differ.) `None` for a URI that is no `file://` path.
fn server_path(uri: &str) -> Option<Utf8PathBuf> {
    uri_to_path(uri).map(|path| resolve_path(path.as_str()))
}

/// The entries of a list response, moved out of it: a bare array, or the
/// `items` of a list object. A server may send tens of thousands of entries
/// to a caller that keeps a fraction. Empty for any other shape.
fn into_items(result: Value) -> Vec<Value> {
    match result {
        Value::Array(items) => items,
        Value::Object(mut list) => match list.remove("items") {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Walk `root_markers` up from the file's directory; first hit wins.
/// No marker anywhere falls back to the workspace root, then to the
/// file's own directory.
fn resolve_root(
    start: &Utf8Path,
    markers: &[String],
    workspace_root: Option<&Utf8Path>,
) -> Utf8PathBuf {
    if !markers.is_empty() {
        let mut dir = Some(start);
        while let Some(d) = dir {
            if markers.iter().any(|marker| d.join(marker).exists()) {
                return d.to_owned();
            }
            dir = d.parent();
        }
    }
    workspace_root
        .map(|r| r.to_owned())
        .unwrap_or_else(|| start.to_owned())
}

/// The negotiated capability set: utf-8 offered first, sync kind Full,
/// `willSaveWaitUntil` declined because a save must not wait for a server
/// round trip, and every feature iota requests declared up front.
fn initialize_params(root: &Utf8Path, settings: Option<&Value>) -> Value {
    let root_uri = file_uri(root);
    let mut params = json!({
        "processId": std::process::id(),
        "rootUri": root_uri,
        "workspaceFolders": [{
            "uri": root_uri,
            "name": root.file_name().unwrap_or("root"),
        }],
        "capabilities": {
            "general": { "positionEncodings": ["utf-8", "utf-16"] },
            "textDocument": {
                "synchronization": {
                    "willSave": false,
                    "willSaveWaitUntil": false,
                    "didSave": true,
                },
                "publishDiagnostics": { "versionSupport": true },
                "hover": {},
                "definition": {},
                "references": {},
                "signatureHelp": {},
                "rename": {},
                "formatting": {},
                // `snippetSupport` is declared false so that conforming
                // servers send plain-text inserts, and having no snippet
                // engine then loses nothing. `insertReplaceSupport` stays
                // undeclared for the same reason: plain `TextEdit` only.
                // `resolveSupport` is required, as codeActionLiteralSupport
                // is: rust-analyzer withholds import-adding completions
                // entirely unless the client defers some expensive property,
                // and `additionalTextEdits` alone does not qualify (it wants
                // documentation or detail lazy too). `documentation` is the
                // one to defer, since nothing shows it, while `detail` stays
                // eager for the panel column.
                "completion": {
                    "completionItem": {
                        "snippetSupport": false,
                        "resolveSupport": {
                            "properties": ["documentation", "additionalTextEdits"],
                        },
                    },
                },
                // Literal support is required: rust-analyzer withholds
                // its assists entirely from clients that omit it.
                "codeAction": {
                    "codeActionLiteralSupport": {
                        "codeActionKind": { "valueSet": [
                            "", "quickfix", "refactor", "refactor.extract",
                            "refactor.inline", "refactor.rewrite",
                            "source", "source.organizeImports",
                        ] },
                    },
                },
            },
            "workspace": {
                "symbol": {},
                "workspaceFolders": true,
                // Text-document edits in either encoding apply; resource
                // operations stay undeclared, and an edit that carries one is
                // refused whole rather than half applied.
                "workspaceEdit": { "documentChanges": true, "failureHandling": "abort" },
            },
        },
    });
    if let (Some(obj), Some(settings)) = (params.as_object_mut(), settings) {
        obj.insert("initializationOptions".into(), settings.clone());
    }
    params
}

// ── Lua bindings (`iota.lsp.__*`; policy wrappers in core/lsp.lua) ───

fn lsp_failure(lua: &Lua, code: &str, message: String) -> mlua::Result<mlua::MultiValue> {
    let err = lua.create_table()?;
    err.set("code", code)?;
    err.set("message", message)?;
    Ok(mlua::MultiValue::from_vec(vec![
        mlua::Value::Nil,
        mlua::Value::Table(err),
    ]))
}

fn register_bindings(lua: &Lua) -> mlua::Result<()> {
    let iota: mlua::Table = lua.globals().get("iota")?;
    let lsp: mlua::Table = match iota.get::<Option<mlua::Table>>("lsp")? {
        Some(table) => table,
        None => {
            let table = lua.create_table()?;
            iota.set("lsp", &table)?;
            table
        }
    };

    lsp.set(
        "__register",
        lua.create_function(|lua, spec: mlua::Table| {
            let name: String = spec
                .get::<Option<String>>("name")?
                .ok_or_else(|| mlua::Error::runtime("lsp.register: `name` is required"))?;
            let cmd: String = spec
                .get::<Option<String>>("cmd")?
                .ok_or_else(|| mlua::Error::runtime("lsp.register: `cmd` is required"))?;
            let languages: Vec<String> = spec
                .get::<Option<Vec<String>>>("languages")?
                .filter(|l| !l.is_empty())
                .ok_or_else(|| {
                    mlua::Error::runtime("lsp.register: `languages` must be a non-empty list")
                })?;
            let args: Vec<String> = spec.get::<Option<Vec<String>>>("args")?.unwrap_or_default();
            let root_markers: Vec<String> = spec
                .get::<Option<Vec<String>>>("root_markers")?
                .unwrap_or_default();
            let settings = match spec.get::<mlua::Value>("settings")? {
                mlua::Value::Nil => None,
                value => Some(lua.from_value::<Value>(value)?),
            };
            let Some(mut state) = lua.app_data_mut::<LspState>() else {
                return Ok(());
            };
            let spec = ServerSpec {
                name,
                cmd,
                args,
                languages,
                root_markers,
                settings,
            };
            // Re-registering a name replaces it (config reload); running
            // instances keep their original spec until restarted.
            match state.registry.iter().position(|s| s.name == spec.name) {
                Some(at) => state.registry[at] = spec,
                None => state.registry.push(spec),
            }
            Ok(())
        })?,
    )?;

    lsp.set(
        "__ensure",
        lua.create_function(|lua, buffer: mlua::AnyUserData| {
            let id = buffer.borrow::<BufferHandle>()?.id();
            match ensure_buffer(lua, id) {
                EnsureOutcome::Attached(name) => name.into_lua_multi(lua),
                EnsureOutcome::Detached => Ok(mlua::MultiValue::new()),
                EnsureOutcome::Failed { code, message } => lsp_failure(lua, code, message),
            }
        })?,
    )?;

    lsp.set(
        "__instances",
        lua.create_function(|lua, ()| {
            let list = lua.create_table()?;
            let Some(state) = lua.app_data_ref::<LspState>() else {
                return Ok(list);
            };
            let mut instances: Vec<&Instance> = state.instances.values().collect();
            instances.sort_by(|a, b| (&a.name, &a.root).cmp(&(&b.name, &b.root)));
            for (i, instance) in instances.iter().enumerate() {
                let row = lua.create_table()?;
                row.set("name", instance.name.as_str())?;
                row.set("root", instance.root.as_str())?;
                row.set(
                    "state",
                    match instance.server.state() {
                        Lifecycle::Starting => "starting",
                        Lifecycle::Ready => "ready",
                        Lifecycle::Dead => "dead",
                    },
                )?;
                row.set("buffers", instance.buffers.len())?;
                list.set(i + 1, row)?;
            }
            Ok(list)
        })?,
    )?;

    lsp.set(
        "__diagnostics",
        lua.create_function(|lua, ()| {
            let list = lua.create_table()?;
            let ids = diagnostics::buffers(lua);
            let Some(editor) = lua.app_data_ref::<Editor>() else {
                return Ok(list);
            };
            // Flat display-ready rows across every buffer holding
            // diagnostics, sorted by (path, offset) — one bulk crossing for
            // the `lsp-diagnostics` results fill.
            let mut rows = Vec::new();
            for id in ids {
                let Some(buffer) = editor.buffer(id) else {
                    continue;
                };
                // Resolved, so the display can make it root-relative and the
                // jump can find the file again from there.
                let Some(path) = resolved_file_path(buffer).map(Utf8PathBuf::into_string) else {
                    continue;
                };
                for row in diagnostics::rows(lua, buffer, id, None) {
                    let (line, col) = buffer.byte_to_line_col(row.from).unwrap_or((0, 0));
                    rows.push((path.clone(), line, col, row));
                }
            }
            rows.sort_by(|a, b| (&a.0, a.3.from).cmp(&(&b.0, b.3.from)));
            for (i, (path, line, col, row)) in rows.iter().enumerate() {
                let entry = lua.create_table()?;
                entry.set("path", path.as_str())?;
                entry.set("line", line + 1)?;
                entry.set("col", col + 1)?;
                entry.set("severity", row.severity.name())?;
                entry.set("message", row.message.as_str())?;
                if let Some(code) = &row.code {
                    entry.set("code", code.as_str())?;
                }
                list.set(i + 1, entry)?;
            }
            Ok(list)
        })?,
    )?;

    lsp.set(
        "__restart",
        lua.create_function(|lua, buffer: mlua::AnyUserData| {
            let id = buffer.borrow::<BufferHandle>()?.id();
            match restart_for(lua, id) {
                Ok(name) => name.into_lua_multi(lua),
                Err((code, message)) => lsp_failure(lua, code, message),
            }
        })?,
    )?;

    lsp.set(
        "__did_save",
        lua.create_function(|lua, buffer: mlua::AnyUserData| {
            let id = buffer.borrow::<BufferHandle>()?.id();
            match did_save_for(lua, id) {
                Some(EnsureOutcome::Failed { code, message }) => lsp_failure(lua, code, message),
                _ => Ok(mlua::MultiValue::new()),
            }
        })?,
    )?;

    lsp.set(
        "__request",
        lua.create_function(
            |lua,
             (buffer, kind, offset, extra): (
                mlua::AnyUserData,
                String,
                usize,
                Option<mlua::Value>,
            )| {
                let id = buffer.borrow::<BufferHandle>()?.id();
                let kind = match kind.as_str() {
                    "hover" => RequestKind::Hover,
                    "definition" => RequestKind::Definition,
                    "references" => RequestKind::References,
                    "signature" => RequestKind::Signature,
                    "formatting" => RequestKind::Formatting,
                    "rename" => RequestKind::Rename,
                    "code_action" => RequestKind::CodeAction,
                    "symbols" => RequestKind::WorkspaceSymbol,
                    "completion" => RequestKind::Completion,
                    other => {
                        return Err(mlua::Error::runtime(format!(
                            "unknown lsp request kind: {other}"
                        )));
                    }
                };
                request_for(lua, id, kind, offset, extra)
            },
        )?,
    )?;

    lsp.set(
        "__take",
        lua.create_function(|lua, token: u64| take_response(lua, token))?,
    )?;

    // The gather step: register a detached buffer against its staged
    // edit so the staging owns it across the io parks.
    lsp.set(
        "__adopt",
        lua.create_function(
            |lua, (token, path, buffer): (u64, String, mlua::AnyUserData)| {
                let id = buffer.borrow::<BufferHandle>()?.id();
                if adopt_loaded(lua, token, Utf8PathBuf::from(path), id) {
                    true.into_lua_multi(lua)
                } else {
                    lsp_failure(lua, "cancelled", "edit was cancelled".to_owned())
                }
            },
        )?,
    )?;

    lsp.set(
        "__discard_edit",
        lua.create_function(|lua, token: u64| {
            discard_edit(lua, token);
            Ok(())
        })?,
    )?;

    lsp.set(
        "__apply_edit",
        lua.create_function(|lua, token: u64| apply_staged_edit(lua, token))?,
    )?;

    lsp.set(
        "__action_pick",
        lua.create_function(|lua, (token, index): (u64, usize)| {
            let stash = {
                let Some(mut state) = lua.app_data_mut::<LspState>() else {
                    return lsp_failure(lua, "unavailable", "lsp unavailable".to_owned());
                };
                state.staged_actions.remove(&token)
            };
            let Some(stash) = stash else {
                return lsp_failure(lua, "cancelled", "code actions were cancelled".to_owned());
            };
            let Some(action) = index.checked_sub(1).and_then(|i| stash.actions.get(i)) else {
                return lsp_failure(lua, "cancelled", "no such action".to_owned());
            };
            action_outcome(
                lua,
                action,
                stash.instance,
                stash.utf16,
                &stash.flushed,
                false,
            )
        })?,
    )?;

    lsp.set(
        "__action_discard",
        lua.create_function(|lua, token: u64| {
            if let Some(mut state) = lua.app_data_mut::<LspState>() {
                state.staged_actions.remove(&token);
            }
            Ok(())
        })?,
    )?;

    // The completion source's capability probe: `nil` until the buffer's
    // instance is Ready and advertises `completionProvider`, else
    // `{ trigger_chars, resolve }`. Cheap enough for the auto consult to call
    // per empty-prefix keystroke.
    lsp.set(
        "__completion_caps",
        lua.create_function(|lua, buffer: mlua::AnyUserData| {
            let id = buffer.borrow::<BufferHandle>()?.id();
            let Some(state) = lua.app_data_ref::<LspState>() else {
                return Ok(mlua::Value::Nil);
            };
            let Some(entry) = state.sync.get(&id) else {
                return Ok(mlua::Value::Nil);
            };
            // `opened` implies `Ready` (didOpen is deferred until then), the
            // same fail-fast gate `request_for` applies.
            if !entry.opened {
                return Ok(mlua::Value::Nil);
            }
            let Some(instance) = state.instances.get(&entry.instance) else {
                return Ok(mlua::Value::Nil);
            };
            if !instance.server.supports("textDocument/completion") {
                return Ok(mlua::Value::Nil);
            }
            let caps = lua.create_table()?;
            caps.set(
                "trigger_chars",
                instance.server.completion_trigger_characters(),
            )?;
            caps.set(
                "resolve",
                instance.server.supports("completionItem/resolve"),
            )?;
            Ok(mlua::Value::Table(caps))
        })?,
    )?;

    // The accept's finish: eager extras staged now, or a resolve token
    // for the accept tail to park on. See [`completion_finish`].
    lsp.set(
        "__completion_finish",
        lua.create_function(
            |lua, (buffer, batch, item): (mlua::AnyUserData, u64, usize)| {
                let id = buffer.borrow::<BufferHandle>()?.id();
                completion_finish(lua, id, batch, item)
            },
        )?,
    )?;

    // The eager half of the accept's finish: apply the item's
    // `additionalTextEdits` now, remapped from the request snapshot onto
    // the session's live `anchor`/`head`. Called inside the accept's undo
    // hold and before its main edit, so the whole accept is one node.
    lsp.set(
        "__completion_extras",
        lua.create_function(
            |lua,
             (view, batch, item, anchor, head): (
                mlua::AnyUserData,
                u64,
                usize,
                usize,
                usize,
            )| {
                let view_id = view.borrow::<crate::view::ViewHandle>()?.view_id();
                completion_extras(lua, view_id, batch, item, anchor, head)
            },
        )?,
    )?;

    // Drop a superseded batch stash (a re-query replaced it, or the
    // trampoline saw its session end).
    lsp.set(
        "__completion_discard",
        lua.create_function(|lua, token: u64| {
            if let Some(mut state) = lua.app_data_mut::<LspState>() {
                state.completion_batches.remove(&token);
                state.batch_order.retain(|&t| t != token);
            }
            Ok(())
        })?,
    )?;

    // Best-effort cancellation of one in-flight request (a re-query after
    // `isIncomplete` supersedes its predecessor). The entry is evicted and
    // `$/cancelRequest` sent; a parked waiter still fires so the superseded
    // trampoline resumes into the `cancelled` failure instead of hanging.
    lsp.set(
        "__cancel",
        lua.create_function(|lua, token: u64| {
            let waiter = {
                let Some(mut state) = lua.app_data_mut::<LspState>() else {
                    return Ok(());
                };
                let state = &mut *state;
                let Some(pending) = state.pending.remove(&token) else {
                    return Ok(());
                };
                if pending.response.is_none()
                    && let Some(instance) = state.instances.get_mut(&pending.instance)
                {
                    let _ = instance.server.send_notification(
                        "$/cancelRequest",
                        json!({ "id": pending.request_id.to_json() }),
                    );
                }
                pending.waiter
            };
            if let Some(waiter) = waiter {
                waiter();
            }
            Ok(())
        })?,
    )?;

    // Converts a wire position to a byte offset, clamped and with no
    // staleness guard. Jump targets are version-tolerant by design:
    // land nearby rather than raise, as a project-search result jump does
    // when the text has drifted.
    lsp.set(
        "__position_offset",
        lua.create_function(
            |lua, (buffer, line, character, utf16): (mlua::AnyUserData, u64, u64, bool)| {
                let id = buffer.borrow::<BufferHandle>()?.id();
                let Some(editor) = lua.app_data_ref::<Editor>() else {
                    return Ok(0);
                };
                let Some(buffer) = editor.buffer(id) else {
                    return Ok(0);
                };
                Ok(position_to_offset(buffer, (line, character), utf16))
            },
        )?,
    )?;

    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use crossbeam_channel::{Receiver, unbounded};
    use iota_lsp::message::Message;
    use iota_lsp::transport::{ScriptedPeer, scripted_pair};
    use tokio::runtime::Handle;

    use super::*;
    use crate::command::Dispatcher;
    use crate::runtime::LuaRuntime;
    use crate::{register, ui};

    /// A factory-recorded spawn: what ensure asked for, plus the far end
    /// of the wire for the test to script.
    struct Spawn {
        cmd: String,
        root: Utf8PathBuf,
        peer: ScriptedPeer,
    }

    /// Full runtime with the LSP layer on an in-memory transport. The
    /// `Dispatcher` must outlive the test (command.lua binds into it).
    fn setup(debounce: Duration) -> (LuaRuntime, Dispatcher, Receiver<Spawn>) {
        setup_with_factory(debounce, None)
    }

    fn setup_with_factory(
        debounce: Duration,
        failing: Option<&'static str>,
    ) -> (LuaRuntime, Dispatcher, Receiver<Spawn>) {
        let runtime = LuaRuntime::new(Editor::new()).unwrap();
        ui::install(runtime.lua()).unwrap();
        register::install(runtime.lua()).unwrap();
        let scheduler = Arc::new(Scheduler::new(Handle::current()));
        let dispatcher = Dispatcher::new(Arc::clone(&scheduler));
        dispatcher.install(runtime.lua()).unwrap();
        let (tx, rx) = unbounded();
        let factory: TransportFactory = match failing {
            Some(message) => Box::new(move |_, _, _| Err(std::io::Error::other(message))),
            None => Box::new(move |cmd, _args, root| {
                let (transport, peer) = scripted_pair();
                let _ = tx.send(Spawn {
                    cmd: cmd.to_owned(),
                    root: root.to_owned(),
                    peer,
                });
                Ok(Box::new(transport))
            }),
        };
        install_with(runtime.lua(), scheduler, debounce, factory).unwrap();
        crate::keymap::install(runtime.lua()).unwrap();
        (runtime, dispatcher, rx)
    }

    /// A tempdir laid out as a project: `Cargo.toml` marker at the root,
    /// the file itself under `src/`.
    fn project_dir() -> (tempfile::TempDir, Utf8PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        fs_err::write(root.join("Cargo.toml").as_std_path(), "[package]").unwrap();
        fs_err::create_dir_all(root.join("src").as_std_path()).unwrap();
        (dir, root)
    }

    /// Quote `s` as a Lua string literal. Tempdir paths on Windows contain
    /// backslashes (and canonicalize's `\\?\` verbatim prefix), which a bare
    /// interpolation turns into invalid Lua escape sequences.
    fn lua_str(s: &str) -> String {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }

    /// Create a buffer with `path`, expose it to Lua as global `name`,
    /// and fire `buffer-open`, the real activation path: mode detection
    /// attaches the rust grammar, then the lsp-ensure tail runs.
    fn open_rust_buffer(runtime: &LuaRuntime, path: &Utf8Path, name: &str) -> BufferId {
        open_rust_buffer_with(runtime, path, name, "fn main() {}\n")
    }

    fn open_rust_buffer_with(
        runtime: &LuaRuntime,
        path: &Utf8Path,
        name: &str,
        text: &str,
    ) -> BufferId {
        let lua = runtime.lua();
        let id = {
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            let id = editor.create_buffer_from_text(text);
            editor
                .buffer_mut(id)
                .unwrap()
                .set_file_path(Some(path.to_owned()));
            id
        };
        let handle = lua.create_userdata(BufferHandle::new(id)).unwrap();
        lua.globals().set(name, handle).unwrap();
        runtime
            .exec(&format!(
                "iota.hook.run('buffer-open', {{ buffer = {name}, path = {} }})",
                lua_str(path.as_str())
            ))
            .unwrap();
        id
    }

    fn register_rust_analyzer(runtime: &LuaRuntime) {
        runtime
            .exec(
                r#"iota.lsp.register{
                    name = "rust-analyzer", cmd = "ra", languages = {"rust"},
                    root_markers = {"Cargo.toml"},
                }"#,
            )
            .unwrap();
    }

    fn edit_buffer(runtime: &LuaRuntime, id: BufferId, text: &str) {
        let lua = runtime.lua();
        let mut editor = lua.app_data_mut::<Editor>().unwrap();
        editor.buffer_mut(id).unwrap().insert(0, text).unwrap();
    }

    fn buffer_version(runtime: &LuaRuntime, id: BufferId) -> u64 {
        let lua = runtime.lua();
        let editor = lua.app_data_ref::<Editor>().unwrap();
        editor.buffer(id).unwrap().version()
    }

    fn only_instance_state(runtime: &LuaRuntime) -> Lifecycle {
        let lua = runtime.lua();
        let state = lua.app_data_ref::<LspState>().unwrap();
        let mut states = state.instances.values();
        let only = states.next().unwrap().server.state();
        assert!(states.next().is_none());
        only
    }

    async fn recv_msg(peer: &mut ScriptedPeer) -> Message {
        tokio::time::timeout(Duration::from_secs(2), peer.recv())
            .await
            .expect("timed out waiting for a message")
            .expect("peer saw EOF")
    }

    async fn expect_silence(peer: &mut ScriptedPeer) {
        assert!(
            tokio::time::timeout(Duration::from_millis(100), peer.recv())
                .await
                .is_err(),
            "expected no traffic"
        );
    }

    /// Answer `initialize` declaring `capabilities`, returning the request
    /// params for assertions.
    async fn answer_initialize_with(peer: &mut ScriptedPeer, capabilities: Value) -> Value {
        let Message::Request { id, method, params } = recv_msg(peer).await else {
            panic!("expected the initialize request");
        };
        assert_eq!(method, "initialize");
        peer.send(Message::Response {
            id,
            result: Ok(serde_json::json!({ "capabilities": capabilities })),
        })
        .await
        .unwrap();
        params
    }

    /// Answer `initialize`, returning its params for assertions.
    async fn answer_initialize(peer: &mut ScriptedPeer) -> Value {
        answer_initialize_with(peer, serde_json::json!({})).await
    }

    /// Every capability the request shims probe for.
    fn full_caps() -> Value {
        json!({
            "hoverProvider": true,
            "definitionProvider": true,
            "referencesProvider": true,
            "signatureHelpProvider": {},
            "documentFormattingProvider": true,
            "renameProvider": true,
            "codeActionProvider": { "resolveProvider": true },
            "executeCommandProvider": { "commands": ["test.cmd"] },
            "workspaceSymbolProvider": true,
            "completionProvider": { "triggerCharacters": ["."], "resolveProvider": true },
        })
    }

    async fn drain_until_ready(runtime: &LuaRuntime) {
        for _ in 0..200 {
            drain(runtime.lua());
            if only_instance_state(runtime) == Lifecycle::Ready {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("instance never reached Ready");
    }

    /// The full opening sequence: register, open, handshake, drain — up to
    /// and including the didOpen. Returns the wired-up pieces.
    async fn ready_project(
        debounce: Duration,
    ) -> (
        LuaRuntime,
        Dispatcher,
        tempfile::TempDir,
        Utf8PathBuf,
        BufferId,
        ScriptedPeer,
    ) {
        ready_project_with(debounce, full_caps()).await
    }

    /// [`ready_project`] with an explicit initialize capability set.
    async fn ready_project_with(
        debounce: Duration,
        capabilities: Value,
    ) -> (
        LuaRuntime,
        Dispatcher,
        tempfile::TempDir,
        Utf8PathBuf,
        BufferId,
        ScriptedPeer,
    ) {
        let (runtime, dispatcher, spawns) = setup(debounce);
        let (dir, root) = project_dir();
        register_rust_analyzer(&runtime);
        let id = open_rust_buffer(&runtime, &root.join("src").join("main.rs"), "b1");
        let mut spawn = spawns.try_recv().expect("ensure should spawn a server");
        assert_eq!(spawn.root, root);
        answer_initialize_with(&mut spawn.peer, capabilities).await;
        drain_until_ready(&runtime).await;
        let Message::Notification { method, .. } = recv_msg(&mut spawn.peer).await else {
            panic!("expected initialized");
        };
        assert_eq!(method, "initialized");
        let Message::Notification { method, params } = recv_msg(&mut spawn.peer).await else {
            panic!("expected didOpen");
        };
        assert_eq!(method, "textDocument/didOpen");
        assert_eq!(params["textDocument"]["text"], "fn main() {}\n");
        (runtime, dispatcher, dir, root, id, spawn.peer)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn ensure_resolves_root_negotiates_utf8_and_defers_didopen() {
        let (runtime, _dispatcher, spawns) = setup(Duration::from_millis(30));
        let (_dir, root) = project_dir();
        register_rust_analyzer(&runtime);
        let file = root.join("src").join("main.rs");
        let id = open_rust_buffer(&runtime, &file, "b1");

        let mut spawn = spawns.try_recv().expect("ensure should spawn");
        assert_eq!(spawn.cmd, "ra");
        // Root walked up from src/ to the Cargo.toml marker.
        assert_eq!(spawn.root, root);

        let params = answer_initialize(&mut spawn.peer).await;
        assert_eq!(params["rootUri"], file_uri(&root));
        assert_eq!(
            params["capabilities"]["general"]["positionEncodings"][0],
            "utf-8"
        );

        drain_until_ready(&runtime).await;
        let Message::Notification { method, .. } = recv_msg(&mut spawn.peer).await else {
            panic!("expected initialized");
        };
        assert_eq!(method, "initialized");
        // didOpen only after Ready — never while starting.
        let Message::Notification { method, params } = recv_msg(&mut spawn.peer).await else {
            panic!("expected didOpen");
        };
        assert_eq!(method, "textDocument/didOpen");
        assert_eq!(params["textDocument"]["uri"], file_uri(&file));
        assert_eq!(params["textDocument"]["languageId"], "rust");
        assert_eq!(
            params["textDocument"]["version"],
            version_i32(buffer_version(&runtime, id))
        );
        assert_eq!(params["textDocument"]["text"], "fn main() {}\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn edits_debounce_into_one_didchange_with_version_mapping() {
        let (runtime, _d, _dir, _root, id, mut peer) =
            ready_project(Duration::from_millis(30)).await;

        edit_buffer(&runtime, id, "a");
        note_edits(runtime.lua());
        edit_buffer(&runtime, id, "b");
        drain(runtime.lua()); // deadline not reached: nothing flushes

        tokio::time::sleep(Duration::from_millis(60)).await;
        drain(runtime.lua());
        let Message::Notification { method, params } = recv_msg(&mut peer).await else {
            panic!("expected didChange");
        };
        assert_eq!(method, "textDocument/didChange");
        // Both keystrokes coalesced into one flush carrying the final
        // text, versioned at the buffer's version at flush time.
        assert_eq!(params["contentChanges"][0]["text"], "bafn main() {}\n");
        assert_eq!(
            params["textDocument"]["version"],
            version_i32(buffer_version(&runtime, id))
        );
        expect_silence(&mut peer).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn barrier_flushes_immediately_without_waiting_for_the_deadline() {
        let (runtime, _d, _dir, _root, id, mut peer) = ready_project(Duration::from_secs(60)).await;

        edit_buffer(&runtime, id, "x");
        // No sweep, no deadline. The barrier works off the version
        // compare alone, so a request in the same segment still syncs.
        flush_before_request(runtime.lua(), id);
        let Message::Notification { method, params } = recv_msg(&mut peer).await else {
            panic!("expected didChange");
        };
        assert_eq!(method, "textDocument/didChange");
        assert_eq!(params["contentChanges"][0]["text"], "xfn main() {}\n");

        // Clean buffer: the barrier sends nothing.
        flush_before_request(runtime.lua(), id);
        expect_silence(&mut peer).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn buffer_save_event_flushes_then_sends_didsave() {
        let (runtime, _d, _dir, _root, id, mut peer) = ready_project(Duration::from_secs(60)).await;

        edit_buffer(&runtime, id, "y");
        runtime
            .exec("iota.hook.run('buffer-save', { buffer = b1 })")
            .unwrap();
        // The pending change precedes the save announcement
        // (flush-on-didSave ordering).
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected didChange");
        };
        assert_eq!(method, "textDocument/didChange");
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected didSave");
        };
        assert_eq!(method, "textDocument/didSave");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn path_change_closes_the_old_document_and_opens_the_new() {
        let (runtime, _d, _dir, root, id, mut peer) = ready_project(Duration::from_secs(60)).await;
        let old_uri = file_uri(&root.join("src").join("main.rs"));
        let new_path = root.join("src").join("lib.rs");

        {
            let lua = runtime.lua();
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            editor
                .buffer_mut(id)
                .unwrap()
                .set_file_path(Some(new_path.clone()));
        }
        runtime
            .exec(&format!(
                "iota.hook.run('buffer-open', {{ buffer = b1, path = {} }})",
                lua_str(new_path.as_str())
            ))
            .unwrap();

        let Message::Notification { method, params } = recv_msg(&mut peer).await else {
            panic!("expected didClose");
        };
        assert_eq!(method, "textDocument/didClose");
        assert_eq!(params["textDocument"]["uri"], old_uri);
        let Message::Notification { method, params } = recv_msg(&mut peer).await else {
            panic!("expected didOpen");
        };
        assert_eq!(method, "textDocument/didOpen");
        assert_eq!(params["textDocument"]["uri"], file_uri(&new_path));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn same_root_shares_an_instance_and_other_roots_get_their_own() {
        let (runtime, _dispatcher, spawns) = setup(Duration::from_millis(30));
        let (_dir, root) = project_dir();
        register_rust_analyzer(&runtime);
        open_rust_buffer(&runtime, &root.join("src").join("main.rs"), "b1");
        let mut spawn = spawns.try_recv().unwrap();
        answer_initialize(&mut spawn.peer).await;
        drain_until_ready(&runtime).await;

        // Second buffer, same root: no new spawn, its didOpen goes to the
        // existing instance.
        open_rust_buffer(&runtime, &root.join("src").join("other.rs"), "b2");
        assert!(spawns.try_recv().is_err(), "same root must reuse");
        let mut opened = Vec::new();
        for _ in 0..3 {
            if let Message::Notification { method, params } = recv_msg(&mut spawn.peer).await
                && method == "textDocument/didOpen"
            {
                opened.push(params["textDocument"]["uri"].clone());
            }
        }
        assert_eq!(opened.len(), 2, "both buffers open on the one instance");

        // A different root spawns its own instance (the (name, root) key).
        let (_dir2, root2) = project_dir();
        open_rust_buffer(&runtime, &root2.join("src").join("main.rs"), "b3");
        let second = spawns.try_recv().expect("new root spawns a new server");
        assert_eq!(second.root, root2);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn no_markers_falls_back_to_the_workspace_root() {
        let (runtime, _dispatcher, spawns) = setup(Duration::from_millis(30));
        let (_dir, root) = project_dir();
        {
            let lua = runtime.lua();
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            let workspace = editor.default_workspace();
            editor
                .workspace_mut(workspace)
                .unwrap()
                .set_root(Some(root.clone()));
        }
        runtime
            .exec(r#"iota.lsp.register{ name = "ra", cmd = "ra", languages = {"rust"} }"#)
            .unwrap();
        open_rust_buffer(&runtime, &root.join("src").join("main.rs"), "b1");
        let spawn = spawns.try_recv().unwrap();
        assert_eq!(spawn.root, root, "the workspace root is the fallback");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crash_detaches_and_restart_reattaches() {
        let (runtime, _d, _dir, _root, id, peer) = ready_project(Duration::from_secs(60)).await;

        peer.close();
        for _ in 0..200 {
            drain(runtime.lua());
            if only_instance_state(&runtime) == Lifecycle::Dead {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(only_instance_state(&runtime), Lifecycle::Dead);
        {
            let lua = runtime.lua();
            let state = lua.app_data_ref::<LspState>().unwrap();
            assert!(!state.sync[&id].opened, "exit detaches the buffer");
        }
        // Editing a detached buffer flushes nothing and does not panic.
        edit_buffer(&runtime, id, "z");
        note_edits(runtime.lua());
        drain(runtime.lua());

        // Recovery is manual. Restart re-runs ensure for the instance's
        // buffers against a fresh spawn.
        let spawns = restart_spawns(&runtime);
        let name = restart_for(runtime.lua(), id).ok();
        assert_eq!(name.as_deref(), Some("rust-analyzer"));
        let mut spawn = spawns.try_recv().expect("restart spawns anew");
        answer_initialize(&mut spawn.peer).await;
        drain_until_ready(&runtime).await;
        let Message::Notification { method, .. } = recv_msg(&mut spawn.peer).await else {
            panic!("expected initialized");
        };
        assert_eq!(method, "initialized");
        let Message::Notification { method, .. } = recv_msg(&mut spawn.peer).await else {
            panic!("expected didOpen");
        };
        assert_eq!(method, "textDocument/didOpen");
    }

    /// The non-response messages sent to the peer, by method, until nothing
    /// arrives for a moment.
    async fn methods_sent(peer: &mut ScriptedPeer) -> Vec<String> {
        let mut methods = Vec::new();
        while let Ok(Some(message)) =
            tokio::time::timeout(Duration::from_millis(100), peer.recv()).await
        {
            if let Message::Request { method, .. } | Message::Notification { method, .. } = message
            {
                methods.push(method);
            }
        }
        methods
    }

    /// Play a server that shuts down as the protocol says: answer
    /// `shutdown`, hang up on `exit`. Returns every method it was sent.
    async fn play_shutdown(mut peer: ScriptedPeer) -> Vec<String> {
        let mut methods = Vec::new();
        while let Some(message) = peer.recv().await {
            match message {
                Message::Request { id, method, .. } => {
                    methods.push(method);
                    let result = Ok(Value::Null);
                    peer.send(Message::Response { id, result }).await.unwrap();
                }
                Message::Notification { method, .. } => {
                    let last = method == "exit";
                    methods.push(method);
                    if last {
                        break;
                    }
                }
                Message::Response { .. } => {}
            }
        }
        methods
    }

    fn instance_count(runtime: &LuaRuntime) -> usize {
        let state = runtime.lua().app_data_ref::<LspState>().unwrap();
        state.instances.len()
    }

    fn set_idle_stop(runtime: &LuaRuntime, after: Duration) {
        let mut state = runtime.lua().app_data_mut::<LspState>().unwrap();
        state.idle_stop = after;
    }

    /// Make every further spawn fail with `message`.
    fn fail_spawns(runtime: &LuaRuntime, message: &'static str) {
        let mut state = runtime.lua().app_data_mut::<LspState>().unwrap();
        state.factory = Box::new(move |_, _, _| Err(std::io::Error::other(message)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn quitting_shuts_the_server_down_by_the_protocol() {
        let (runtime, _d, _dir, _root, _id, peer) = ready_project(Duration::from_secs(60)).await;
        let server = tokio::spawn(play_shutdown(peer));
        let begun = Instant::now();
        shutdown_all(runtime.lua());
        assert!(begun.elapsed() < SHUTDOWN_GRACE / 2, "an answer is enough");
        assert_eq!(server.await.unwrap(), ["shutdown", "exit"]);
        assert_eq!(instance_count(&runtime), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn quitting_waits_for_silent_servers_together_and_not_for_long() {
        let (runtime, _d, spawns) = setup(Duration::from_secs(60));
        register_rust_analyzer(&runtime);
        let projects: Vec<_> = (0..3).map(|_| project_dir()).collect();
        let mut peers = Vec::new();
        for (i, (_dir, root)) in projects.iter().enumerate() {
            open_rust_buffer(&runtime, &root.join("src/main.rs"), &format!("b{i}"));
            let mut peer = spawns.try_recv().unwrap().peer;
            answer_initialize(&mut peer).await;
            peers.push(peer);
        }
        let begun = Instant::now();
        shutdown_all(runtime.lua());
        assert!(begun.elapsed() < SHUTDOWN_GRACE * 2);
        drop(peers);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_restart_shuts_the_old_server_down_without_waiting_for_it() {
        let (runtime, _d, _dir, _root, id, mut old) = ready_project(Duration::from_secs(60)).await;
        let spawns = restart_spawns(&runtime);
        let begun = Instant::now();
        restart_for(runtime.lua(), id).unwrap();
        assert!(begun.elapsed() < SHUTDOWN_GRACE / 4);
        spawns
            .try_recv()
            .expect("the new server is already starting");
        let Message::Request { method, .. } = recv_msg(&mut old).await else {
            panic!("expected the shutdown request");
        };
        assert_eq!(method, "shutdown");
        let Message::Notification { method, .. } = recv_msg(&mut old).await else {
            panic!("expected the exit notification");
        };
        assert_eq!(method, "exit");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn quitting_waits_for_a_server_a_restart_is_still_stopping() {
        let (runtime, _d, _dir, _root, id, silent) = ready_project(Duration::from_secs(60)).await;
        fail_spawns(&runtime, "no such binary");
        assert!(restart_for(runtime.lua(), id).is_err());
        let begun = Instant::now();
        shutdown_all(runtime.lua());
        assert!(begun.elapsed() > SHUTDOWN_GRACE / 2);
        drop(silent);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_stops_once_its_last_document_has_been_closed_a_while() {
        let (runtime, _d, _dir, root, _id, peer) = ready_project(Duration::from_secs(60)).await;
        set_idle_stop(&runtime, Duration::from_millis(300));
        open_rust_buffer(&runtime, &root.join("src/other.rs"), "b2");
        // The timer rings the doorbell itself: nothing else wakes an idle
        // editor.
        let (rang, rings) = unbounded();
        set_waker(
            runtime.lua(),
            Arc::new(move || {
                let _ = rang.send(());
            }),
        );
        let server = tokio::spawn(play_shutdown(peer));
        runtime.exec("b1:close()").unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        drain(runtime.lua());
        assert_eq!(instance_count(&runtime), 1, "one document is still open");
        assert!(rings.try_recv().is_err());

        runtime.exec("b2:close()").unwrap();
        drain(runtime.lua());
        assert_eq!(instance_count(&runtime), 1, "not at once");
        rings
            .recv_timeout(Duration::from_secs(5))
            .expect("the countdown ends in a wake");
        drain(runtime.lua());
        assert_eq!(instance_count(&runtime), 0);
        assert_eq!(
            server.await.unwrap(),
            [
                "textDocument/didOpen",
                "textDocument/didClose",
                "textDocument/didClose",
                "shutdown",
                "exit"
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_document_opened_in_time_keeps_the_server() {
        let (runtime, _d, _dir, root, _id, mut peer) = ready_project(Duration::from_secs(60)).await;
        set_idle_stop(&runtime, Duration::from_millis(50));
        runtime.exec("b1:close()").unwrap();
        open_rust_buffer(&runtime, &root.join("src/other.rs"), "b2");
        tokio::time::sleep(Duration::from_millis(100)).await;
        drain(runtime.lua());
        assert_eq!(only_instance_state(&runtime), Lifecycle::Ready);
        assert_eq!(
            methods_sent(&mut peer).await,
            ["textDocument/didClose", "textDocument/didOpen"]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_closed_buffer_leaves_nothing_behind() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let uri = file_uri(&root.join("src/main.rs"));
        let publish = publish_msg(&uri, 0, one_diag(0, 2, "stays?"));
        peer.send(publish).await.unwrap();
        drain_until_repaint(&runtime).await;
        assert_ne!(diagnostics::epoch(runtime.lua(), id), 0);
        seed_prefix(&runtime, id);
        lsp_only_sources(&runtime);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        let result = Ok(json!([{ "label": "seated" }]));
        peer.send(Message::Response { id: rid, result })
            .await
            .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        let batches = || {
            let state = runtime.lua().app_data_ref::<LspState>().unwrap();
            (state.completion_batches.len(), state.batch_order.len())
        };
        assert_eq!(batches(), (1, 1));

        runtime.exec("b1:close()").unwrap();
        assert_eq!(diagnostics::epoch(runtime.lua(), id), 0);
        assert_eq!(batches(), (0, 0));
        let state = runtime.lua().app_data_ref::<LspState>().unwrap();
        assert!(state.sync.is_empty() && state.ensured.is_empty());
    }

    /// Both buffers of a project whose restart just failed.
    async fn failed_restart() -> (LuaRuntime, Dispatcher, tempfile::TempDir, [BufferId; 2]) {
        let (runtime, d, dir, root, first, _peer) = ready_project(Duration::from_secs(60)).await;
        let second = open_rust_buffer(&runtime, &root.join("src/other.rs"), "b2");
        fail_spawns(&runtime, "no such binary");
        for id in [first, second, first] {
            let (code, message) = restart_for(runtime.lua(), id).unwrap_err();
            assert_eq!(code, "spawn_failed", "{message}");
        }
        assert_eq!(instance_count(&runtime), 0);
        (runtime, d, dir, [first, second])
    }

    fn attached(runtime: &LuaRuntime) -> std::collections::HashSet<BufferId> {
        let state = runtime.lua().app_data_ref::<LspState>().unwrap();
        state.sync.keys().copied().collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_restart_can_be_run_again_for_every_buffer_it_left() {
        let (runtime, _d, _dir, ids) = failed_restart().await;
        let spawns = restart_spawns(&runtime);
        let name = restart_for(runtime.lua(), ids[1]).unwrap();
        assert_eq!(name, "rust-analyzer");
        assert_eq!(attached(&runtime), ids.into());
        spawns.try_recv().unwrap();
        assert!(spawns.try_recv().is_err(), "one server for both");
        let state = runtime.lua().app_data_ref::<LspState>().unwrap();
        assert!(state.waiting.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_opened_after_a_failed_restart_brings_the_others_back() {
        let (runtime, _d, dir, ids) = failed_restart().await;
        let spawns = restart_spawns(&runtime);
        let root = Utf8Path::from_path(dir.path()).unwrap();
        let third = open_rust_buffer(&runtime, &root.join("src/third.rs"), "b3");
        assert_eq!(attached(&runtime), [ids[0], ids[1], third].into());
        spawns.try_recv().unwrap();
        assert!(spawns.try_recv().is_err(), "one server for all");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_buffer_closed_while_it_waits_for_a_server_is_forgotten() {
        let (runtime, _d, _dir, ids) = failed_restart().await;
        runtime.exec("b1:close()").unwrap();
        let _spawns = restart_spawns(&runtime);
        restart_for(runtime.lua(), ids[1]).unwrap();
        assert_eq!(attached(&runtime), [ids[1]].into());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn restarting_reports_why_the_server_cannot_start() {
        let (runtime, mut dispatcher, _dir, _root, id, _peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        fail_spawns(&runtime, "no such binary");
        for _ in 0..2 {
            run_command(&runtime, &mut dispatcher, "lsp-restart");
            let texts = ui_texts(&runtime);
            assert!(
                texts.iter().any(|text| text.contains("no such binary")),
                "{texts:?}"
            );
        }
    }

    /// Swap the installed factory for a fresh recording one (the setup
    /// factory's receiver was consumed by the first spawn assertions).
    fn restart_spawns(runtime: &LuaRuntime) -> Receiver<Spawn> {
        let (tx, rx) = unbounded();
        let lua = runtime.lua();
        let mut state = lua.app_data_mut::<LspState>().unwrap();
        state.factory = Box::new(move |cmd, _args, root| {
            let (transport, peer) = scripted_pair();
            let _ = tx.send(Spawn {
                cmd: cmd.to_owned(),
                root: root.to_owned(),
                peer,
            });
            Ok(Box::new(transport))
        });
        rx
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn spawn_failure_surfaces_as_nil_err() {
        let (runtime, _dispatcher, _spawns) =
            setup_with_factory(Duration::from_millis(30), Some("no such binary"));
        let (_dir, root) = project_dir();
        register_rust_analyzer(&runtime);
        let id = open_rust_buffer(&runtime, &root.join("src").join("main.rs"), "b1");
        // The hook path only put the error in the message area; the direct
        // call classifies it (DESIGN §9: environmental → nil, err).
        match ensure_buffer(runtime.lua(), id) {
            EnsureOutcome::Failed { code, message } => {
                assert_eq!(code, "spawn_failed");
                assert!(message.contains("no such binary"));
            }
            _ => panic!("expected a spawn failure"),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn instances_surface_reports_status_rows() {
        let (runtime, _d, _dir, _root, _id, _peer) = ready_project(Duration::from_secs(60)).await;
        runtime
            .exec(
                r#"
                local list = iota.lsp.instances()
                assert(#list == 1, "one instance")
                assert(list[1].name == "rust-analyzer", list[1].name)
                assert(list[1].state == "ready", list[1].state)
                assert(list[1].buffers == 1, tostring(list[1].buffers))
                "#,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unmatched_files_spawn_nothing() {
        let (runtime, _dispatcher, spawns) = setup(Duration::from_millis(30));
        let (_dir, root) = project_dir();
        register_rust_analyzer(&runtime);
        // A .txt file: no language mode attaches, no server matches.
        let lua = runtime.lua();
        let id = {
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            let id = editor.create_buffer_from_text("notes");
            editor
                .buffer_mut(id)
                .unwrap()
                .set_file_path(Some(root.join("notes.txt")));
            id
        };
        let handle = lua.create_userdata(BufferHandle::new(id)).unwrap();
        lua.globals().set("bt", handle).unwrap();
        runtime
            .exec(&format!(
                "iota.hook.run('buffer-open', {{ buffer = bt, path = {} }})",
                lua_str(root.join("notes.txt").as_str())
            ))
            .unwrap();
        assert!(spawns.try_recv().is_err());
    }

    // ── Diagnostics ──────────────────────────────────────────────────

    fn publish_msg(uri: &str, version: i32, diagnostics: Value) -> Message {
        Message::Notification {
            method: "textDocument/publishDiagnostics".into(),
            params: json!({ "uri": uri, "version": version, "diagnostics": diagnostics }),
        }
    }

    fn one_diag(from: u64, to: u64, message: &str) -> Value {
        json!([{
            "range": {
                "start": { "line": 0, "character": from },
                "end": { "line": 0, "character": to },
            },
            "severity": 1,
            "message": message,
        }])
    }

    /// Drain until a publish lands (the repaint report is the signal).
    async fn drain_until_repaint(runtime: &LuaRuntime) -> Vec<BufferId> {
        for _ in 0..200 {
            let repainted = drain(runtime.lua());
            if !repainted.is_empty() {
                return repainted;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no diagnostics were installed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn publish_installs_diagnostics_and_fires_the_hook() {
        let (runtime, _d, _dir, root, id, mut peer) = ready_project(Duration::from_secs(60)).await;
        runtime
            .exec(
                r#"
                hooked = false
                iota.hook.add("diagnostics-updated", function(p)
                  hooked = p.buffer:id() == b1:id()
                end, { id = "test-probe" })
                "#,
            )
            .unwrap();

        let uri = file_uri(&root.join("src").join("main.rs"));
        let version = version_i32(buffer_version(&runtime, id));
        peer.send(publish_msg(&uri, version, one_diag(3, 7, "boom")))
            .await
            .unwrap();

        let repainted = drain_until_repaint(&runtime).await;
        assert_eq!(repainted, vec![id]);
        runtime
            .exec(
                r#"
                assert(hooked, "diagnostics-updated must fire")
                local d = b1:diagnostics()
                assert(#d == 1, #d)
                assert(d[1].from == 3 and d[1].to == 7, d[1].from .. ":" .. d[1].to)
                assert(d[1].message == "boom")
                "#,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stale_and_typed_ahead_publishes_drop() {
        let (runtime, _d, _dir, root, id, mut peer) = ready_project(Duration::from_secs(60)).await;
        let uri = file_uri(&root.join("src").join("main.rs"));
        let flushed = version_i32(buffer_version(&runtime, id));

        // A publish for a version we never flushed drops; the valid one
        // sent after it is the only set that lands.
        peer.send(publish_msg(&uri, flushed + 7, one_diag(0, 2, "stale")))
            .await
            .unwrap();
        peer.send(publish_msg(&uri, flushed, one_diag(3, 7, "ok")))
            .await
            .unwrap();
        drain_until_repaint(&runtime).await;
        runtime
            .exec(r#"local d = b1:diagnostics(); assert(#d == 1 and d[1].message == "ok")"#)
            .unwrap();

        // Typed ahead of the flush: a publish echoing the flushed version
        // is still dropped, because its positions describe text the buffer
        // has since changed. The next flush's publish lands.
        edit_buffer(&runtime, id, "z");
        peer.send(publish_msg(&uri, flushed, one_diag(0, 4, "late")))
            .await
            .unwrap();
        flush_before_request(runtime.lua(), id);
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected didChange");
        };
        assert_eq!(method, "textDocument/didChange");
        let fresh = version_i32(buffer_version(&runtime, id));
        peer.send(publish_msg(&uri, fresh, one_diag(0, 4, "fresh")))
            .await
            .unwrap();
        drain_until_repaint(&runtime).await;
        runtime
            .exec(r#"local d = b1:diagnostics(); assert(#d == 1 and d[1].message == "fresh")"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn server_exit_clears_diagnostics_and_reports_the_repaint() {
        let (runtime, _d, _dir, root, id, mut peer) = ready_project(Duration::from_secs(60)).await;
        let uri = file_uri(&root.join("src").join("main.rs"));
        let version = version_i32(buffer_version(&runtime, id));
        peer.send(publish_msg(&uri, version, one_diag(3, 7, "doomed")))
            .await
            .unwrap();
        drain_until_repaint(&runtime).await;

        peer.close();
        let mut repainted = Vec::new();
        for _ in 0..200 {
            repainted = drain(runtime.lua());
            if only_instance_state(&runtime) == Lifecycle::Dead && !repainted.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // A server-less buffer shows no squiggles, and the clear is
        // reported so its windows repaint clean.
        assert_eq!(repainted, vec![id]);
        runtime
            .exec("assert(#b1:diagnostics() == 0, 'exit must clear diagnostics')")
            .unwrap();
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        assert_eq!(editor.buffer(id).unwrap().mark_count(), 0, "marks freed");
    }

    // ── Requests ─────────────────────────────────────────────────────

    /// Open a view over `id` and expose it to Lua as global `name`.
    fn open_view(runtime: &LuaRuntime, id: BufferId, name: &str) -> ViewId {
        let lua = runtime.lua();
        let view = {
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            editor.open_view(id).unwrap()
        };
        lua.globals()
            .set(name, crate::view::ViewHandle::new(view))
            .unwrap();
        view
    }

    /// Define a probe command running `body` and dispatch it once.
    fn dispatch_probe(runtime: &LuaRuntime, dispatcher: &mut Dispatcher, body: &str) {
        runtime
            .exec(&format!(
                "iota.command.define('t-probe', function() {body} end)"
            ))
            .unwrap();
        dispatcher.dispatch(runtime.lua(), "t-probe").unwrap();
    }

    /// Drain and pump until nothing is parked: the serve loop's wake cycle,
    /// run by hand.
    async fn resolve_parked(runtime: &LuaRuntime, dispatcher: &mut Dispatcher) {
        for _ in 0..400 {
            drain(runtime.lua());
            let _ = dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(5))
                .unwrap();
            if dispatcher.parked_count() == 0 {
                return;
            }
        }
        panic!("parked command never resumed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hover_flushes_the_barrier_parks_and_resumes_with_contents() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        edit_buffer(&runtime, id, "x");
        open_view(&runtime, id, "v1");
        runtime
            .exec("v1:set_selections({ { anchor = 3, head = 3 } })")
            .unwrap();
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            r#"
            local h, e = iota.lsp.hover(v1)
            got = h and h.contents or (e and e.code)
            "#,
        );
        // Parked at the yield, and the park surfaced for the server's
        // owner-attribution bookkeeping.
        assert_eq!(dispatcher.parked_count(), 1);
        assert_eq!(dispatcher.take_newly_demoted().len(), 1);

        // Wire order: the dirty buffer's flush entered the queue before the
        // request did (the request barrier).
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected didChange");
        };
        assert_eq!(method, "textDocument/didChange");
        let Message::Request {
            id: rid,
            method,
            params,
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the hover request");
        };
        assert_eq!(method, "textDocument/hover");
        assert_eq!(
            params["textDocument"]["uri"],
            file_uri(&root.join("src").join("main.rs"))
        );
        assert_eq!(params["position"]["line"], 0);
        assert_eq!(params["position"]["character"], 3);

        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({"contents": {"kind": "markdown", "value": "a **doc**"}})),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime
            .exec(r#"assert(got == "a **doc**", tostring(got))"#)
            .unwrap();
    }

    /// Run `name` as a command from `v1` with a real ctx.
    fn run_command(runtime: &LuaRuntime, dispatcher: &mut Dispatcher, name: &str) {
        dispatch_body(
            runtime,
            dispatcher,
            &format!(
                r#"iota.command.run({{ view = v1, buffer = v1:buffer(), client = 1 }}, "{name}")"#
            ),
        );
    }

    /// Answer the one request `method` the peer is about to see with `result`.
    async fn answer_request(peer: &mut ScriptedPeer, method: &str, result: Value) {
        let Message::Request {
            id: rid,
            method: seen,
            ..
        } = recv_msg(peer).await
        else {
            panic!("expected the {method} request");
        };
        assert_eq!(seen, method);
        peer.send(Message::Response {
            id: rid,
            result: Ok(result),
        })
        .await
        .unwrap();
    }

    /// Hover shows on the panel at the caret, the overflow folded into a
    /// footer that names the command that shows the rest.
    #[tokio::test(flavor = "multi_thread")]
    async fn hover_opens_a_panel_at_the_caret_with_an_overflow_footer() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        runtime
            .exec("v1:set_selections({ { anchor = 3, head = 3 } })")
            .unwrap();
        run_command(&runtime, &mut dispatcher, "lsp-hover");
        let twelve: Vec<String> = (1..=12).map(|i| format!("line {i}")).collect();
        answer_request(
            &mut peer,
            "textDocument/hover",
            json!({"contents": {"kind": "markdown", "value": twelve.join("\n")}}),
        )
        .await;
        resolve_parked(&runtime, &mut dispatcher).await;

        let data = crate::panel::winner(runtime.lua(), view).expect("the hover panel");
        assert!(matches!(
            data.anchor,
            crate::panel::PanelDataAnchor::Text { line: 0, col: 3 }
        ));
        let texts = panel_texts(&data);
        assert_eq!(texts.len(), 10, "panel.max_height rows");
        assert_eq!(texts[..9], twelve[..9]);
        assert_eq!(texts[9], "(3 more — lsp-hover-doc)");
        assert_eq!(data.selected, None);
        assert_eq!(view_state(&runtime, view), "insert", "hover is not modal");
        // The full text is still in the results window.
        run_command(&runtime, &mut dispatcher, "lsp-hover-doc");
        let in_results: bool = runtime
            .lua()
            .load(
                r#"for _, b in ipairs(iota.buffers()) do
                     if b:text():find("^line 1\nline 2") then return b:name() == "Hover" end
                   end
                   return false"#,
            )
            .eval()
            .unwrap();
        assert!(in_results, "lsp-hover-doc filled a results buffer");

        // A short hover is its own rows, no footer; markdown stays text.
        run_command(&runtime, &mut dispatcher, "lsp-hover");
        answer_request(
            &mut peer,
            "textDocument/hover",
            json!({"contents": "**bold** doc\nsecond"}),
        )
        .await;
        resolve_parked(&runtime, &mut dispatcher).await;
        let data = crate::panel::winner(runtime.lua(), view).unwrap();
        assert_eq!(panel_texts(&data), ["**bold** doc", "second"]);
    }

    /// The panel sweep covers a parked producer: the caret moved while the
    /// request was in flight, so the hover that lands is never painted.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_hover_landing_after_the_caret_left_the_line_is_swept_unpainted() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        edit_buffer(&runtime, id, "x\n");
        let view = open_view(&runtime, id, "v1");
        runtime
            .exec("v1:set_selections({ { anchor = 0, head = 0 } })")
            .unwrap();
        run_command(&runtime, &mut dispatcher, "lsp-hover");
        let Message::Notification { .. } = recv_msg(&mut peer).await else {
            panic!("expected didChange");
        };
        runtime
            .exec("v1:set_selections({ { anchor = 3, head = 3 } })")
            .unwrap();
        answer_request(&mut peer, "textDocument/hover", json!({"contents": "late"})).await;
        resolve_parked(&runtime, &mut dispatcher).await;
        assert!(
            crate::panel::winner(runtime.lua(), view).is_some(),
            "shown at the old anchor"
        );
        // The server runs this sweep before the segment's render.
        crate::panel::sweep(runtime.lua());
        assert!(crate::panel::winner(runtime.lua(), view).is_none());
    }

    /// The active parameter is styled apart on the signature row, and the
    /// documentation's first line follows.
    #[tokio::test(flavor = "multi_thread")]
    async fn signature_help_highlights_the_active_parameter_on_the_panel() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        runtime
            .exec("v1:set_selections({ { anchor = 3, head = 3 } })")
            .unwrap();
        run_command(&runtime, &mut dispatcher, "lsp-signature");
        answer_request(
            &mut peer,
            "textDocument/signatureHelp",
            json!({
                "signatures": [{
                    "label": "f(a: i32, b: String) -> u8",
                    "parameters": [{"label": "a: i32"}, {"label": "b: String"}],
                    "documentation": "Adds things.\nAt length.",
                }],
                "activeParameter": 1,
            }),
        )
        .await;
        resolve_parked(&runtime, &mut dispatcher).await;

        let data = crate::panel::winner(runtime.lua(), view).expect("the signature panel");
        let style = |group: &str| {
            crate::highlight::style_for_group(runtime.lua(), group)
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            data.rows[0],
            vec![
                ("f(a: i32, ".to_owned(), style("panel.text")),
                ("b: String".to_owned(), style("panel.selected")),
                (") -> u8".to_owned(), style("panel.text")),
            ]
        );
        assert_eq!(
            data.rows[1],
            vec![("Adds things.".to_owned(), style("panel.detail"))]
        );
        assert_eq!(data.rows.len(), 2);

        // No active parameter: the label alone, one span.
        run_command(&runtime, &mut dispatcher, "lsp-signature");
        answer_request(
            &mut peer,
            "textDocument/signatureHelp",
            json!({"signatures": [{"label": "g()"}]}),
        )
        .await;
        resolve_parked(&runtime, &mut dispatcher).await;
        let data = crate::panel::winner(runtime.lua(), view).unwrap();
        assert_eq!(
            data.rows,
            vec![vec![("g()".to_owned(), style("panel.text"))]]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn positions_encode_per_the_negotiated_encoding() {
        // Spec-default UTF-16: "αβ" is 2 units for its 4 bytes.
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        edit_buffer(&runtime, id, "αβ");
        open_view(&runtime, id, "v1");
        runtime
            .exec("v1:set_selections({ { anchor = 4, head = 4 } })")
            .unwrap();
        dispatch_probe(&runtime, &mut dispatcher, "iota.lsp.hover(v1)");
        let Message::Notification { .. } = recv_msg(&mut peer).await else {
            panic!("expected didChange");
        };
        let Message::Request {
            id: rid, params, ..
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the hover request");
        };
        assert_eq!(params["position"]["character"], 2);
        peer.send(Message::Response {
            id: rid,
            result: Ok(Value::Null),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        // A server that accepted the utf-8 offer gets byte offsets.
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) = ready_project_with(
            Duration::from_secs(60),
            json!({"hoverProvider": true, "positionEncoding": "utf-8"}),
        )
        .await;
        edit_buffer(&runtime, id, "αβ");
        open_view(&runtime, id, "v1");
        runtime
            .exec("v1:set_selections({ { anchor = 4, head = 4 } })")
            .unwrap();
        dispatch_probe(&runtime, &mut dispatcher, "iota.lsp.hover(v1)");
        let Message::Notification { .. } = recv_msg(&mut peer).await else {
            panic!("expected didChange");
        };
        let Message::Request {
            id: rid, params, ..
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the hover request");
        };
        assert_eq!(params["position"]["character"], 4);
        peer.send(Message::Response {
            id: rid,
            result: Ok(Value::Null),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unsupported_and_unattached_requests_fail_fast_without_traffic() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project_with(Duration::from_secs(60), json!({})).await;
        open_view(&runtime, id, "v1");
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            r#"
            local _, e = iota.lsp.hover(v1)
            got = e and e.code
            "#,
        );
        // Failed before the yield: nothing parked, nothing on the wire.
        assert_eq!(dispatcher.parked_count(), 0);
        runtime
            .exec(r#"assert(got == "unsupported", tostring(got))"#)
            .unwrap();
        expect_silence(&mut peer).await;

        // A buffer with no attachment at all.
        let scratch = {
            let lua = runtime.lua();
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            editor.create_buffer_from_text("plain\n")
        };
        open_view(&runtime, scratch, "v2");
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            r#"
            local _, e = iota.lsp.references(v2)
            got = e and e.code
            "#,
        );
        assert_eq!(dispatcher.parked_count(), 0);
        runtime
            .exec(r#"assert(got == "no_server", tostring(got))"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn crash_mid_request_resumes_nil_lsp_down() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            r#"
            local _, e = iota.lsp.hover(v1)
            got = e and e.code or "unexpected"
            "#,
        );
        let Message::Request { .. } = recv_msg(&mut peer).await else {
            panic!("expected the hover request");
        };
        // EOF: the instance synthesizes SERVER_DIED for the in-flight id
        // (a crash mid-request), which classifies as lsp_down.
        peer.close();
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime
            .exec(r#"assert(got == "lsp_down", tostring(got))"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_sweep_evicts_pending_and_sends_cancel_request() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            r#"
            iota.lsp.hover(v1)
            got = "resumed"
            "#,
        );
        let Message::Request { id: rid, .. } = recv_msg(&mut peer).await else {
            panic!("expected the hover request");
        };
        // The sweep's order: parked commands drop first, then the LSP part
        // evicts its staging and tells the server (best-effort).
        dispatcher.cancel_all();
        clear_requests(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 0);
        let Message::Notification { method, params } = recv_msg(&mut peer).await else {
            panic!("expected $/cancelRequest");
        };
        assert_eq!(method, "$/cancelRequest");
        assert_eq!(params["id"], rid.to_json());
        {
            let lua = runtime.lua();
            let state = lua.app_data_ref::<LspState>().unwrap();
            assert!(state.pending.is_empty(), "eviction leaves no orphans");
        }
        // A response arriving after the sweep resolves and resumes nothing.
        peer.send(Message::Response {
            id: rid,
            result: Ok(Value::Null),
        })
        .await
        .unwrap();
        for _ in 0..10 {
            drain(runtime.lua());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(50))
                .unwrap()
        );
        runtime.exec("assert(got == nil)").unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn definition_locations_resolve_open_buffers_and_pass_files_through() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "got = { iota.lsp.definition(v1) }",
        );
        let Message::Request {
            id: rid, method, ..
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the definition request");
        };
        assert_eq!(method, "textDocument/definition");
        let open_uri = file_uri(&root.join("src").join("main.rs"));
        let other_uri = file_uri(&root.join("src").join("other.rs"));
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([
                { "uri": other_uri, "range": {
                    "start": { "line": 9, "character": 2 },
                    "end": { "line": 9, "character": 6 } } },
                { "uri": open_uri, "range": {
                    "start": { "line": 0, "character": 3 },
                    "end": { "line": 0, "character": 7 } } },
            ])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime
            .exec(&format!(
                r#"
                local r = got[1]
                assert(r and #r.locations == 2, "two locations expected")
                assert(r.utf16 == true)
                -- Sorted by path; the open buffer's row is byte-exact and
                -- carries its line text, the unopened file passes through.
                local a, b = r.locations[1], r.locations[2]
                assert(a.path == {}, a.path)
                assert(a.line == 1 and a.col == 4, a.line .. ":" .. a.col)
                assert(a.text == "fn main() {{}}", a.text)
                assert(b.path == {}, b.path)
                assert(b.line == 10 and b.col == 3, b.line .. ":" .. b.col)
                assert(b.text == "", b.text)
                "#,
                lua_str(root.join("src").join("main.rs").as_str()),
                lua_str(root.join("src").join("other.rs").as_str()),
            ))
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn workspace_symbols_keep_server_order_and_label_rows_with_the_symbol() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"got = { iota.lsp.symbols(v1, "ma") }"#,
        );
        let Message::Request {
            id: rid,
            method,
            params,
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the symbol request");
        };
        assert_eq!(method, "workspace/symbol");
        assert_eq!(params, json!({ "query": "ma" }));
        let open_uri = file_uri(&root.join("src").join("main.rs"));
        let other_uri = file_uri(&root.join("src").join("zzz.rs"));
        // Relevance order deliberately disagrees with path order: the
        // pass-through file arriving first proves no re-sort happens.
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([
                { "name": "map_all", "kind": 12, "containerName": "zzz",
                  "location": { "uri": other_uri, "range": {
                      "start": { "line": 4, "character": 7 },
                      "end": { "line": 4, "character": 14 } } } },
                { "name": "main", "kind": 12,
                  "location": { "uri": open_uri, "range": {
                      "start": { "line": 0, "character": 3 },
                      "end": { "line": 0, "character": 7 } } } },
            ])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime
            .exec(&format!(
                r#"
                local r = got[1]
                assert(r and #r.locations == 2, "two symbols expected")
                local a, b = r.locations[1], r.locations[2]
                assert(a.path == {}, a.path)
                assert(a.line == 5 and a.col == 8, a.line .. ":" .. a.col)
                assert(a.text == "map_all [function] — zzz", a.text)
                assert(b.path == {}, b.path)
                assert(b.line == 1 and b.col == 4, b.line .. ":" .. b.col)
                assert(b.text == "main [function]", b.text)
                "#,
                lua_str(root.join("src").join("zzz.rs").as_str()),
                lua_str(root.join("src").join("main.rs").as_str()),
            ))
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn foreign_edits_during_the_park_stale_the_resumed_segment() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            r#"
            iota.lsp.hover(v1)
            local ok, err = pcall(function() b1:insert(0, "!") end)
            got = ok and "applied" or tostring(err)
            "#,
        );
        let Message::Request { id: rid, .. } = recv_msg(&mut peer).await else {
            panic!("expected the hover request");
        };
        // A foreign segment edits while the command is parked: the E_STALE
        // guard composes unchanged with the lsp effect (DESIGN §4.2).
        edit_buffer(&runtime, id, "zz");
        peer.send(Message::Response {
            id: rid,
            result: Ok(Value::Null),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime.exec(r#"assert(got:find("E_STALE"), got)"#).unwrap();
    }

    /// Signature help carries its parameters as byte offsets into the label,
    /// the active one resolved, and its documentation flattened. That is enough
    /// for the panel to style the active parameter apart.
    #[test]
    fn signature_help_normalizes_parameters_to_label_offsets() {
        // String parameter labels are substrings of the signature label.
        let sig = normalize_signature(
            &json!({
                "signatures": [{
                    "label": "f(a: i32, b: String) -> u8",
                    "parameters": [{"label": "a: i32"}, {"label": "b: String"}],
                    "documentation": "Adds things.",
                }],
                "activeSignature": 0,
                "activeParameter": 1,
            }),
            true,
        )
        .unwrap();
        assert_eq!(sig.label, "f(a: i32, b: String) -> u8");
        assert_eq!(sig.parameters, vec![(2, 8), (10, 19)]);
        assert_eq!(sig.active_parameter, Some(1));
        assert_eq!(sig.documentation.as_deref(), Some("Adds things."));

        // Offset labels count in the negotiated encoding (UTF-16 here):
        // "αβ" is two units for four bytes, so the parameter lands at byte
        // 6..9. The signature's own activeParameter (3.16) overrides the
        // top-level one; MarkupContent documentation flattens like hover.
        let sig = normalize_signature(
            &json!({
                "signatures": [{
                    "label": "g(αβ, c)",
                    "parameters": [{"label": [2, 4]}, {"label": [6, 7]}],
                    "activeParameter": 1,
                    "documentation": {"kind": "markdown", "value": "**doc**"},
                }],
                "activeParameter": 0,
            }),
            true,
        )
        .unwrap();
        assert_eq!(sig.parameters, vec![(2, 6), (8, 9)]);
        assert_eq!(sig.active_parameter, Some(1));
        assert_eq!(sig.documentation.as_deref(), Some("**doc**"));

        // The same offsets under a UTF-8 negotiation are bytes already.
        let sig = normalize_signature(
            &json!({
                "signatures": [{
                    "label": "g(αβ, c)",
                    "parameters": [{"label": [2, 6]}],
                }],
            }),
            false,
        )
        .unwrap();
        assert_eq!(sig.parameters, vec![(2, 6)]);
        assert_eq!(sig.active_parameter, None);
        assert_eq!(sig.documentation, None);

        // A parameter the label does not contain, an out-of-range active
        // index, and an offset past the label are dropped rather than
        // guessed; a label with no parameters has none.
        let sig = normalize_signature(
            &json!({
                "signatures": [{
                    "label": "h(x)",
                    "parameters": [{"label": "nope"}, {"label": "x"}, {"label": [3, 99]}],
                }],
                "activeParameter": 7,
            }),
            true,
        )
        .unwrap();
        assert_eq!(sig.parameters, vec![(2, 3)]);
        assert_eq!(sig.active_parameter, None);
    }

    #[test]
    fn normalization_flattens_the_wire_shapes() {
        assert_eq!(normalize_hover(&json!(null)), None);
        assert_eq!(
            normalize_hover(&json!({"contents": "plain"})).as_deref(),
            Some("plain")
        );
        assert_eq!(
            normalize_hover(&json!({"contents": {"kind": "markdown", "value": "md"}})).as_deref(),
            Some("md")
        );
        assert_eq!(
            normalize_hover(&json!({"contents": [
                {"language": "rust", "value": "fn f()"},
                "doc line",
                "",
            ]}))
            .as_deref(),
            Some("fn f()\n\ndoc line")
        );
        assert_eq!(normalize_hover(&json!({"contents": "  "})), None);

        assert_eq!(normalize_signature(&json!(null), true), None);
        assert_eq!(
            normalize_signature(
                &json!({
                    "signatures": [{"label": "f(a)"}, {"label": "f(a, b)"}],
                    "activeSignature": 1,
                }),
                true
            )
            .map(|s| s.label),
            Some("f(a, b)".to_owned())
        );
        // An out-of-range active index falls back to the first signature.
        assert_eq!(
            normalize_signature(
                &json!({"signatures": [{"label": "f()"}], "activeSignature": 9}),
                true
            )
            .map(|s| s.label),
            Some("f()".to_owned())
        );

        assert_eq!(
            normalize_locations(&json!({
                "uri": "file:///a.rs",
                "range": {"start": {"line": 1, "character": 2},
                          "end": {"line": 1, "character": 3}},
            })),
            vec![("file:///a.rs".to_owned(), 1, 2)]
        );
        // LocationLinks point at their targetSelectionRange, the name.
        assert_eq!(
            normalize_locations(&json!([{
                "targetUri": "file:///b.rs",
                "targetRange": {"start": {"line": 0, "character": 0},
                                "end": {"line": 9, "character": 0}},
                "targetSelectionRange": {"start": {"line": 4, "character": 7},
                                         "end": {"line": 4, "character": 9}},
            }])),
            vec![("file:///b.rs".to_owned(), 4, 7)]
        );
        assert!(normalize_locations(&json!(null)).is_empty());
    }

    // ── Mutating requests ────────────────────────────────────────────

    /// Like [`dispatch_probe`] but string-concatenated, so probe bodies
    /// may contain Lua table constructors (braces break `format!`).
    fn dispatch_body(runtime: &LuaRuntime, dispatcher: &mut Dispatcher, body: &str) {
        let mut code = String::from("iota.command.define('t5-probe', function() ");
        code.push_str(body);
        code.push_str(" end)");
        runtime.exec(&code).unwrap();
        dispatcher.dispatch(runtime.lua(), "t5-probe").unwrap();
    }

    fn text_of(runtime: &LuaRuntime, id: BufferId) -> String {
        let lua = runtime.lua();
        let editor = lua.app_data_ref::<Editor>().unwrap();
        editor.buffer(id).unwrap().text()
    }

    fn is_modified(runtime: &LuaRuntime, id: BufferId) -> bool {
        let lua = runtime.lua();
        let editor = lua.app_data_ref::<Editor>().unwrap();
        editor.buffer(id).unwrap().is_modified()
    }

    fn buffer_count(runtime: &LuaRuntime) -> usize {
        let lua = runtime.lua();
        let editor = lua.app_data_ref::<Editor>().unwrap();
        editor.buffer_ids().count()
    }

    fn staged_counts(runtime: &LuaRuntime) -> (usize, usize) {
        let lua = runtime.lua();
        let state = lua.app_data_ref::<LspState>().unwrap();
        (state.staged_edits.len(), state.staged_actions.len())
    }

    fn ui_texts(runtime: &LuaRuntime) -> Vec<String> {
        let lua = runtime.lua();
        let effects = lua.app_data_ref::<ui::UiEffects>().unwrap();
        effects
            .drain()
            .into_iter()
            .filter_map(|e| match e {
                ui::UiEffect::Status(s) | ui::UiEffect::Message(s) => Some(s),
                _ => None,
            })
            .collect()
    }

    /// Run the loop until the parked command asks its next question,
    /// answer it with `answer`, and return the question.
    async fn answer_prompt(
        runtime: &LuaRuntime,
        dispatcher: &mut Dispatcher,
        answer: &str,
    ) -> String {
        let (cid, message) = next_prompt(runtime, dispatcher).await;
        dispatcher.resolve(cid, Some(answer.to_owned()));
        dispatcher.pump(runtime.lua()).unwrap();
        message
    }

    /// Run the loop until the parked command asks its next question.
    async fn next_prompt(
        runtime: &LuaRuntime,
        dispatcher: &mut Dispatcher,
    ) -> (crate::command::CommandId, String) {
        for _ in 0..400 {
            drain(runtime.lua());
            let _ = dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(5))
                .unwrap();
            let asked = {
                let requests = runtime
                    .lua()
                    .app_data_ref::<crate::client_request::ClientRequests>()
                    .unwrap();
                requests.drain().into_iter().find_map(|e| match e {
                    crate::client_request::ClientRequestEffect::Prompt {
                        message, command, ..
                    } => Some((command, message)),
                    _ => None,
                })
            };
            if let Some(asked) = asked {
                return asked;
            }
        }
        panic!("the command never asked");
    }

    /// Pump until the workspace-edit gather has parked on its io read: a staged
    /// edit exists and the command is still parked.
    async fn pump_until_gathering(runtime: &LuaRuntime, dispatcher: &mut Dispatcher) {
        for _ in 0..400 {
            drain(runtime.lua());
            let _ = dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(5))
                .unwrap();
            if staged_counts(runtime).0 == 1 {
                assert_eq!(
                    dispatcher.parked_count(),
                    1,
                    "gather should still be parked"
                );
                return;
            }
        }
        panic!("the gather never staged its edit");
    }

    /// Pump until the apply is behind us and the command has parked again:
    /// the save tail. `__apply_edit` consumes the staging, so an empty
    /// staging under a still-parked command can only be a save's io park.
    ///
    /// The save stays open until the caller pumps again, since each
    /// `pump_blocking` resumes one segment and the check follows it. That
    /// holds only from short of the apply: after [`pump_until_gathering`],
    /// or with the command's question resolved and not yet pumped.
    async fn pump_until_save_tail(runtime: &LuaRuntime, dispatcher: &mut Dispatcher) {
        for _ in 0..400 {
            drain(runtime.lua());
            let _ = dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(5))
                .unwrap();
            if staged_counts(runtime).0 == 0 && dispatcher.parked_count() == 1 {
                return;
            }
        }
        panic!("the command never reached its save tail");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn formatting_applies_the_servers_edits_as_one_undo_node() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"
            local s, e = iota.lsp.format(v1:buffer())
            if e then got = e.code return end
            if not s then got = "clean" return end
            local r, ae = iota.lsp.apply_edit(s)
            got = r and r.applied or ae.code
            "#,
        );
        assert_eq!(dispatcher.parked_count(), 1);
        let Message::Request {
            id: rid,
            method,
            params,
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the formatting request");
        };
        assert_eq!(method, "textDocument/formatting");
        // The tab width came from the Lua-side indent policy (rust: 4).
        assert_eq!(params["options"]["tabSize"], 4);
        assert_eq!(params["options"]["insertSpaces"], true);
        // Two disjoint edits against "fn main() {}\n": rename the fn and
        // append after the braces.
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([
                {"range": {"start": {"line": 0, "character": 3},
                           "end": {"line": 0, "character": 7}},
                 "newText": "tidy"},
                {"range": {"start": {"line": 0, "character": 12},
                           "end": {"line": 0, "character": 12}},
                 "newText": " // ok"},
            ])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime.exec("assert(got == 2, tostring(got))").unwrap();
        assert_eq!(text_of(&runtime, id), "fn tidy() {} // ok\n");
        // One undo node: a single undo restores the pre-format text.
        runtime.exec("v1:undo()").unwrap();
        assert_eq!(text_of(&runtime, id), "fn main() {}\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn formatting_a_buffer_indented_with_tabs_asks_for_tabs() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        runtime
            .exec(
                "iota.settings.set('indent.use_tabs', true, { buffer = v1:buffer() })
                 assert(iota.syntax.indent_unit(v1:buffer()) == '\\t', 'control: tabs in effect')",
            )
            .unwrap();
        run_in(&runtime, &mut dispatcher, view, "lsp-format");
        let (_, method, params) = next_request(&mut peer, 2000).await.expect("a request");
        assert_eq!(method, "textDocument/formatting", "control");
        assert_eq!(
            params["options"],
            json!({ "tabSize": 8, "insertSpaces": false }),
            "tab_width is at its default of 8"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn formatting_refuses_a_malformed_edit_and_leaves_the_buffer_untouched() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"
            local s, e = iota.lsp.format(v1:buffer())
            if e then
              got = e.message
              iota.message("lsp: " .. e.message)
              return
            end
            got = "no error"
            "#,
        );
        let Message::Request {
            id: rid, method, ..
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the formatting request");
        };
        assert_eq!(method, "textDocument/formatting");
        // One good edit and one with no `newText`: the whole set is refused,
        // so the buffer is not left half formatted.
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([
                {"range": {"start": {"line": 0, "character": 3},
                           "end": {"line": 0, "character": 7}},
                 "newText": "tidy"},
                {"range": {"start": {"line": 0, "character": 12},
                           "end": {"line": 0, "character": 12}}},
            ])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime
            .exec(r#"assert(got:find("rejected", 1, true), got)"#)
            .unwrap();
        assert_eq!(text_of(&runtime, id), "fn main() {}\n");
        let texts = ui_texts(&runtime);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].starts_with("lsp: "), "{texts:?}");
        assert!(texts[0].contains("rejected"), "{texts:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rename_flushes_the_whole_instance_and_applies_per_buffer_undo_nodes() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let other = root.join("src").join("util.rs");
        let b2 = open_rust_buffer(&runtime, &other, "b2");
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected didOpen for util.rs");
        };
        assert_eq!(method, "textDocument/didOpen");
        open_view(&runtime, id, "v1");
        open_view(&runtime, b2, "v2");
        // b2 gains an unflushed edit: the broadened barrier must flush it
        // before the rename request enters the same queue.
        edit_buffer(&runtime, b2, "x");
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"
            local s, e = iota.lsp.rename(v1, "renamed")
            if e then got = e.code return end
            local r, ae = iota.lsp.apply_edit(s)
            got = r and (r.applied .. " in " .. r.buffers) or ae.code
            "#,
        );
        let Message::Notification { method, params } = recv_msg(&mut peer).await else {
            panic!("expected the barrier didChange");
        };
        assert_eq!(method, "textDocument/didChange");
        assert_eq!(params["textDocument"]["uri"], file_uri(&other));
        let Message::Request {
            id: rid,
            method,
            params,
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the rename request");
        };
        assert_eq!(method, "textDocument/rename");
        assert_eq!(params["newName"], "renamed");
        let uri1 = file_uri(&root.join("src").join("main.rs"));
        let uri2 = file_uri(&other);
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({"changes": {
                uri1: [{"range": {"start": {"line": 0, "character": 3},
                                  "end": {"line": 0, "character": 7}},
                        "newText": "renamed"}],
                uri2: [{"range": {"start": {"line": 0, "character": 4},
                                  "end": {"line": 0, "character": 8}},
                        "newText": "renamed"}],
            }})),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime
            .exec(r#"assert(got == "2 in 2", tostring(got))"#)
            .unwrap();
        assert_eq!(text_of(&runtime, id), "fn renamed() {}\n");
        assert_eq!(text_of(&runtime, b2), "xfn renamed() {}\n");
        // One undo node per buffer: each single undo unwinds only the
        // rename there (b2's earlier manual edit is its own node).
        runtime.exec("v1:undo() v2:undo()").unwrap();
        assert_eq!(text_of(&runtime, id), "fn main() {}\n");
        assert_eq!(text_of(&runtime, b2), "xfn main() {}\n");
        assert_eq!(staged_counts(&runtime), (0, 0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_malformed_rename_edit_leaves_every_buffer_untouched() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let other = root.join("src").join("util.rs");
        let b2 = open_rust_buffer(&runtime, &other, "b2");
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected didOpen for util.rs");
        };
        assert_eq!(method, "textDocument/didOpen");
        open_view(&runtime, id, "v1");
        open_view(&runtime, b2, "v2");
        // The real command end to end, the new name given.
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"iota.command.run({ view = v1, buffer = v1:buffer() }, "lsp-rename", { "renamed" })"#,
        );
        let Message::Request {
            id: rid,
            method,
            params,
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the rename request");
        };
        assert_eq!(method, "textDocument/rename");
        assert_eq!(params["newName"], "renamed");
        let uri1 = file_uri(&root.join("src").join("main.rs"));
        let uri2 = file_uri(&other);
        // main.rs's edit is clean; util.rs's has no `newText`. The rename
        // is refused whole, so neither buffer is touched.
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({"changes": {
                uri1: [{"range": {"start": {"line": 0, "character": 3},
                                  "end": {"line": 0, "character": 7}},
                        "newText": "renamed"}],
                uri2: [{"range": {"start": {"line": 0, "character": 4},
                                  "end": {"line": 0, "character": 8}}}],
            }})),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        assert_eq!(text_of(&runtime, id), "fn main() {}\n");
        assert_eq!(text_of(&runtime, b2), "fn main() {}\n");
        let texts = ui_texts(&runtime);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].starts_with("lsp: "), "{texts:?}");
        assert!(texts[0].contains("rejected"), "{texts:?}");
        assert_eq!(staged_counts(&runtime), (0, 0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rename_loads_edits_saves_and_closes_an_unopened_file() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        let baseline = buffer_count(&runtime);
        // The real command end to end, the new name given.
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"iota.command.run({ view = v1, buffer = v1:buffer() }, "lsp-rename", { "new_name" })"#,
        );
        let Message::Request {
            id: rid,
            method,
            params,
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the rename request");
        };
        assert_eq!(method, "textDocument/rename");
        assert_eq!(params["newName"], "new_name");
        let uri1 = file_uri(&root.join("src").join("main.rs"));
        let uri2 = file_uri(&lib);
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({"changes": {
                uri1: [{"range": {"start": {"line": 0, "character": 3},
                                  "end": {"line": 0, "character": 7}},
                        "newText": "new_name"}],
                uri2: [{"range": {"start": {"line": 0, "character": 7},
                                  "end": {"line": 0, "character": 15}},
                        "newText": "new_name"}],
            }})),
        })
        .await
        .unwrap();
        // Two files, one unopened: the preview gate asks.
        let question = answer_prompt(&runtime, &mut dispatcher, "y").await;
        assert_eq!(question, "Apply 2 edits in 2 files? (y/n) ");
        resolve_parked(&runtime, &mut dispatcher).await;
        assert_eq!(text_of(&runtime, id), "fn new_name() {}\n");
        // The unopened file went through load → apply → save → close.
        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
            "pub fn new_name() {}\n"
        );
        assert_eq!(buffer_count(&runtime), baseline, "detached buffer closed");
        assert_eq!(staged_counts(&runtime), (0, 0));
        // The rename echo reports the scope of the change.
        assert!(
            ui_texts(&runtime)
                .iter()
                .any(|m| m == "renamed in 2 buffers (1 loaded, saved)"),
            "missing the honest-scope echo"
        );
    }

    /// The buffer bound to `path`, if one is still open.
    fn buffer_for_path(runtime: &LuaRuntime, path: &Utf8Path) -> Option<BufferId> {
        let lua = runtime.lua();
        let editor = lua.app_data_ref::<Editor>().unwrap();
        editor
            .buffer_ids()
            .find(|id| editor.buffer(*id).and_then(|buf| buf.file_path()) == Some(path))
    }

    fn views_on(runtime: &LuaRuntime, id: BufferId) -> usize {
        let lua = runtime.lua();
        let editor = lua.app_data_ref::<Editor>().unwrap();
        editor.views_of(id).count()
    }

    /// Rename through a real ctx — a client, so retained buffers can reach a
    /// window — reporting the save tally as `saved/loaded/#failed/first code`.
    const RENAME_PROBE: &str = r#"
        local ctx = { view = v1, buffer = v1:buffer(), client = 1 }
        local s, e = iota.lsp.rename(v1, "new_name")
        if e then got = e.code return end
        local r, ae = iota.lsp.apply_edit(s, ctx)
        if not r then got = ae.code return end
        got = string.format("%d/%d/%d/%s", r.saved, r.loaded, #r.failed,
          r.failed[1] and r.failed[1].code or "none")
        first_path = r.failed[1] and r.failed[1].path or ""
        first_message = r.failed[1] and r.failed[1].message or ""
    "#;

    /// Answer a pending `textDocument/rename` with one edit per entry of
    /// `files`: the range `(line, from..to)` becomes `new_name`.
    async fn answer_rename(peer: &mut ScriptedPeer, files: &[(&Utf8Path, u32, u32, u32)]) {
        let Message::Request {
            id: rid, method, ..
        } = recv_msg(peer).await
        else {
            panic!("expected the rename request");
        };
        assert_eq!(method, "textDocument/rename");
        let mut changes = serde_json::Map::new();
        for (path, line, from, to) in files {
            changes.insert(
                file_uri(path),
                json!([{"range": {"start": {"line": line, "character": from},
                                  "end": {"line": line, "character": to}},
                        "newText": "new_name"}]),
            );
        }
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({ "changes": changes })),
        })
        .await
        .unwrap();
    }

    /// A gather target that is not valid UTF-8: its load is lossy, so the
    /// save refuses. The buffer holding the rename must survive that refusal
    /// and stay reachable, rather than being closed with the edit inside it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_save_keeps_the_renamed_buffer_and_shows_it() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), b"pub fn old_name() {}\n\xFF").unwrap();
        open_view(&runtime, id, "v1");
        let baseline = buffer_count(&runtime);
        dispatch_body(&runtime, &mut dispatcher, RENAME_PROBE);
        answer_rename(
            &mut peer,
            &[
                (&root.join("src").join("main.rs"), 0, 3, 7),
                (&lib, 0, 7, 15),
            ],
        )
        .await;
        resolve_parked(&runtime, &mut dispatcher).await;

        runtime
            .exec(r#"assert(got == "0/1/1/lossy_load", tostring(got))"#)
            .unwrap();
        runtime
            .exec(&format!(
                "assert(first_path == {}, first_path)",
                lua_str(lib.as_str())
            ))
            .unwrap();
        // The refusal message says how to get past it.
        assert!(
            runtime
                .eval::<String>("first_message")
                .unwrap()
                .contains("acknowledge_lossy_load"),
            "the lossy refusal must name its acknowledgment path"
        );
        // The edit is still in the editor, in a buffer with a window on it.
        assert_eq!(buffer_count(&runtime), baseline + 1, "the buffer was kept");
        let kept = buffer_for_path(&runtime, &lib).expect("the target buffer is still open");
        assert!(text_of(&runtime, kept).contains("new_name"));
        assert_eq!(views_on(&runtime, kept), 1, "the kept buffer got a window");
        // Nothing reached disk, so the file's own bytes are intact.
        assert_eq!(
            fs_err::read(lib.as_std_path()).unwrap(),
            b"pub fn old_name() {}\n\xFF"
        );
        assert_eq!(staged_counts(&runtime), (0, 0));
    }

    /// The same refusal through the real command: the echo may not stop at
    /// "renamed in 2 buffers" when one of them is only in a buffer.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_rename_echo_names_the_file_it_could_not_save() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), b"pub fn old_name() {}\n\xFF").unwrap();
        open_view(&runtime, id, "v1");
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"iota.command.run({ view = v1, buffer = v1:buffer(), client = 1 },
                                "lsp-rename", { "new_name" })"#,
        );
        answer_rename(
            &mut peer,
            &[
                (&root.join("src").join("main.rs"), 0, 3, 7),
                (&lib, 0, 7, 15),
            ],
        )
        .await;
        answer_prompt(&runtime, &mut dispatcher, "y").await;
        resolve_parked(&runtime, &mut dispatcher).await;

        let texts = ui_texts(&runtime);
        assert!(
            texts.iter().any(|m| *m
                == format!(
                    "renamed in 2 buffers (1 loaded, 0 of 1 saved); \
                     not saved, kept open: {lib} (lossy_load)"
                )),
            "the echo must name the file that did not save: {texts:?}"
        );
    }

    /// The same rule for a write that actually fails: the target sits under
    /// a directory that does not exist, so `write_atomic` errs.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_write_keeps_the_renamed_buffer() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let unwritable = root.join("no-such-dir").join("gone.rs");
        open_view(&runtime, id, "v1");
        let baseline = buffer_count(&runtime);
        dispatch_body(&runtime, &mut dispatcher, RENAME_PROBE);
        answer_rename(
            &mut peer,
            &[
                (&root.join("src").join("main.rs"), 0, 3, 7),
                // The file does not exist, so the gather loads it empty (as
                // opening a missing path does) and the edit inserts into
                // nothing.
                (&unwritable, 0, 0, 0),
            ],
        )
        .await;
        resolve_parked(&runtime, &mut dispatcher).await;

        runtime
            .exec(r#"assert(got == "0/1/1/io_write", tostring(got))"#)
            .unwrap();
        assert_eq!(buffer_count(&runtime), baseline + 1);
        let kept = buffer_for_path(&runtime, &unwritable).expect("the buffer is still open");
        assert_eq!(text_of(&runtime, kept), "new_name");
        assert!(!unwritable.exists(), "the write never landed");
        assert_eq!(staged_counts(&runtime), (0, 0));
    }

    /// Three files, one of each kind: already open, saved and closed, and
    /// refused. Only the one that reached disk may be closed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_partly_saved_rename_closes_only_what_it_wrote() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let util = root.join("src").join("util.rs");
        fs_err::write(util.as_std_path(), "pub fn old_name() {}\n").unwrap();
        let unwritable = root.join("no-such-dir").join("gone.rs");
        open_view(&runtime, id, "v1");
        let baseline = buffer_count(&runtime);
        dispatch_body(&runtime, &mut dispatcher, RENAME_PROBE);
        answer_rename(
            &mut peer,
            &[
                (&root.join("src").join("main.rs"), 0, 3, 7),
                (&util, 0, 7, 15),
                (&unwritable, 0, 0, 0),
            ],
        )
        .await;
        resolve_parked(&runtime, &mut dispatcher).await;

        runtime
            .exec(r#"assert(got == "1/2/1/io_write", tostring(got))"#)
            .unwrap();
        assert_eq!(
            fs_err::read_to_string(util.as_std_path()).unwrap(),
            "pub fn new_name() {}\n"
        );
        assert!(
            buffer_for_path(&runtime, &util).is_none(),
            "the saved buffer closed"
        );
        assert!(
            buffer_for_path(&runtime, &unwritable).is_some(),
            "the refused buffer stayed"
        );
        assert_eq!(buffer_count(&runtime), baseline + 1);
    }

    /// A kept buffer can still be saved: once the cause of the refusal is
    /// gone, the ordinary `:w` path saves it straight out of the window
    /// `surface_kept` gave it, the same as any other buffer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_surfaced_kept_buffer_saves_from_its_own_window() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let unwritable = root.join("no-such-dir").join("gone.rs");
        open_view(&runtime, id, "v1");
        dispatch_body(&runtime, &mut dispatcher, RENAME_PROBE);
        answer_rename(
            &mut peer,
            &[
                (&root.join("src").join("main.rs"), 0, 3, 7),
                (&unwritable, 0, 0, 0),
            ],
        )
        .await;
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime
            .exec(r#"assert(got == "0/1/1/io_write", tostring(got))"#)
            .unwrap();
        let kept = buffer_for_path(&runtime, &unwritable).expect("the buffer is still open");
        assert_eq!(views_on(&runtime, kept), 1, "the kept buffer got a window");

        let view_id = {
            let lua = runtime.lua();
            let editor = lua.app_data_ref::<Editor>().unwrap();
            editor
                .views_of(kept)
                .next()
                .expect("the surfaced window has a view")
        };
        runtime
            .lua()
            .globals()
            .set("kept_view", crate::view::ViewHandle::new(view_id))
            .unwrap();

        // The cause of the earlier refusal is gone: the directory now exists.
        fs_err::create_dir(root.join("no-such-dir").as_std_path()).unwrap();
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"
            local ok, err = iota.io.save(kept_view)
            got2 = ok and "saved" or err.code
            "#,
        );
        resolve_parked(&runtime, &mut dispatcher).await;

        runtime
            .exec(r#"assert(got2 == "saved", tostring(got2))"#)
            .unwrap();
        assert_eq!(
            fs_err::read_to_string(unwritable.as_std_path()).unwrap(),
            "new_name"
        );
        assert!(!is_modified(&runtime, kept), "the save cleared modified");
    }

    /// SURFACE_CAP (runtime/core/lsp.lua) caps the windows a mass failure
    /// opens at 4; one target past that is enough to prove both halves at
    /// once through the real command: the cap holds, and the echo still
    /// names every file the cap left windowless.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rename_past_the_surface_cap_windows_only_the_cap() {
        const SURFACE_CAP: usize = 4;
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        let targets: Vec<Utf8PathBuf> = (0..SURFACE_CAP + 1)
            .map(|n| root.join("no-such-dir").join(format!("gone{n}.rs")))
            .collect();
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"iota.command.run({ view = v1, buffer = v1:buffer(), client = 1 },
                                "lsp-rename", { "new_name" })"#,
        );
        let answers: Vec<(&Utf8Path, u32, u32, u32)> =
            targets.iter().map(|p| (p.as_path(), 0, 0, 0)).collect();
        answer_rename(&mut peer, &answers).await;
        answer_prompt(&runtime, &mut dispatcher, "y").await;
        resolve_parked(&runtime, &mut dispatcher).await;

        let mut windows = 0;
        for (i, target) in targets.iter().enumerate() {
            let kept = buffer_for_path(&runtime, target)
                .unwrap_or_else(|| panic!("target {i} should still be open"));
            windows += views_on(&runtime, kept);
        }
        assert_eq!(windows, SURFACE_CAP, "only the cap gets a window");

        let texts = ui_texts(&runtime);
        for target in &targets {
            assert!(
                texts
                    .iter()
                    .any(|m| m.contains(&format!("{target} (io_write)"))),
                "the echo must name every failed file, cap or no cap: {texts:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_after_the_request_fails_the_stage_with_stale() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"
            local s, e = iota.lsp.rename(v1, "z")
            got = e and e.code or "staged"
            "#,
        );
        let Message::Request { id: rid, .. } = recv_msg(&mut peer).await else {
            panic!("expected the rename request");
        };
        // The user types while the request is in flight: the response is
        // computed against text the buffer no longer holds.
        edit_buffer(&runtime, id, "y");
        let uri = file_uri(&root.join("src").join("main.rs"));
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({"changes": {
                uri: [{"range": {"start": {"line": 0, "character": 3},
                                 "end": {"line": 0, "character": 7}},
                       "newText": "z"}],
            }})),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime
            .exec(r#"assert(got == "stale", tostring(got))"#)
            .unwrap();
        assert_eq!(text_of(&runtime, id), "yfn main() {}\n", "nothing applied");
        assert_eq!(staged_counts(&runtime), (0, 0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_during_the_gather_aborts_the_whole_apply() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        let baseline = buffer_count(&runtime);
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"
            local s, e = iota.lsp.rename(v1, "z")
            if e then got = e.code return end
            local r, ae = iota.lsp.apply_edit(s)
            got = r and "applied" or ae.code
            "#,
        );
        let Message::Request { id: rid, .. } = recv_msg(&mut peer).await else {
            panic!("expected the rename request");
        };
        let uri1 = file_uri(&root.join("src").join("main.rs"));
        let uri2 = file_uri(&lib);
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({"changes": {
                uri1: [{"range": {"start": {"line": 0, "character": 3},
                                  "end": {"line": 0, "character": 7}},
                        "newText": "z"}],
                uri2: [{"range": {"start": {"line": 0, "character": 7},
                                  "end": {"line": 0, "character": 15}},
                        "newText": "z"}],
            }})),
        })
        .await
        .unwrap();
        // Let the stage pass and the gather park on its io read, then land
        // an edit in the open target: the apply-time guard must refuse.
        pump_until_gathering(&runtime, &mut dispatcher).await;
        edit_buffer(&runtime, id, "w");
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime
            .exec(r#"assert(got == "stale", tostring(got))"#)
            .unwrap();
        // All-or-nothing across domains: the open buffer holds only the
        // manual edit, the disk file is untouched, the gather buffer is
        // closed, the staging is gone.
        assert_eq!(text_of(&runtime, id), "wfn main() {}\n");
        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
            "pub fn old_name() {}\n"
        );
        assert_eq!(buffer_count(&runtime), baseline);
        assert_eq!(staged_counts(&runtime), (0, 0));
    }

    /// Drive `lsp-code-action` to its pick: dispatch with a real ctx, answer
    /// the codeAction request with `actions`, pump until the pick panel is up
    /// on `view`. Returns the panel's row texts.
    async fn code_action_to_pick(
        runtime: &LuaRuntime,
        dispatcher: &mut Dispatcher,
        peer: &mut ScriptedPeer,
        view: ViewId,
        actions: Value,
    ) -> Vec<String> {
        let before = crate::panel::epoch(runtime.lua(), view);
        dispatch_body(
            runtime,
            dispatcher,
            r#"iota.command.run({ view = v1, buffer = v1:buffer(), client = 1 },
                                "lsp-code-action")"#,
        );
        // A dirty buffer flushes first (the request barrier): skip the
        // didChange.
        let (rid, method, params) = loop {
            match recv_msg(peer).await {
                Message::Request { id, method, params } => break (id, method, params),
                Message::Notification { .. } => continue,
                other => panic!("expected the codeAction request, got {other:?}"),
            }
        };
        assert_eq!(method, "textDocument/codeAction");
        assert_eq!(params["context"]["diagnostics"], json!([]));
        peer.send(Message::Response {
            id: rid,
            result: Ok(actions),
        })
        .await
        .unwrap();
        for _ in 0..400 {
            drain(runtime.lua());
            let _ = dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(5))
                .unwrap();
            // The new pick's panel, not one already open: its show moves the
            // epoch past where this call started.
            if staged_counts(runtime).1 == 1
                && crate::panel::epoch(runtime.lua(), view) > before
                && let Some(data) = crate::panel::winner(runtime.lua(), view)
            {
                assert_eq!(view_state(runtime, view), "pick");
                assert_eq!(data.selected, Some(0), "the first row starts selected");
                return panel_texts(&data);
            }
        }
        panic!("the pick panel never arrived");
    }

    fn panel_texts(data: &crate::panel::PanelData) -> Vec<String> {
        data.rows
            .iter()
            .map(|row| row.iter().map(|(text, _)| text.as_str()).collect())
            .collect()
    }

    fn view_state(runtime: &LuaRuntime, view: ViewId) -> String {
        let lua = runtime.lua();
        let editor = lua.app_data_ref::<Editor>().unwrap();
        editor.view(view).unwrap().state().to_owned()
    }

    /// One key through the router into `view` — the pick is a state, so
    /// its keys arrive the way a client's do.
    fn pick_key(runtime: &LuaRuntime, dispatcher: &mut Dispatcher, view: ViewId, token: &str) {
        let text = (token.len() == 1).then_some(token);
        crate::keymap::InputRouter::new()
            .feed_key(runtime.lua(), dispatcher, 1, view, token, text)
            .unwrap();
    }

    fn two_actions(edit_uri: &str) -> Value {
        json!([
            {"title": "run it", "command": "test.cmd", "arguments": [1]},
            {"title": "fix it", "edit": {"changes": {
                edit_uri: [{"range": {"start": {"line": 0, "character": 3},
                                      "end": {"line": 0, "character": 7}},
                            "newText": "fixed"}],
            }}},
        ])
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_picked_code_action_applies_its_edit() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        let titles = code_action_to_pick(
            &runtime,
            &mut dispatcher,
            &mut peer,
            view,
            two_actions(&uri),
        )
        .await;
        assert_eq!(titles, ["run it", "fix it"]);
        // The smoke's recipe: `C-n` moves the selection, `<cr>` accepts it.
        pick_key(&runtime, &mut dispatcher, view, "C-n");
        let data = crate::panel::winner(runtime.lua(), view).unwrap();
        assert_eq!(data.selected, Some(1));
        assert_eq!(
            text_of(&runtime, id),
            "fn main() {}\n",
            "moving applies nothing"
        );
        pick_key(&runtime, &mut dispatcher, view, "<cr>");
        resolve_parked(&runtime, &mut dispatcher).await;
        assert_eq!(text_of(&runtime, id), "fn fixed() {}\n");
        assert_eq!(staged_counts(&runtime), (0, 0));
        assert!(
            ui_texts(&runtime)
                .iter()
                .any(|m| m == "applied: fix it (1 edit)"),
            "missing the applied echo"
        );
        // Accepting leaves the pick: panel gone, resting state back.
        assert!(crate::panel::winner(runtime.lua(), view).is_none());
        assert_eq!(view_state(&runtime, view), "insert");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_pick_accepts_by_number_and_wraps_its_selection() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        code_action_to_pick(
            &runtime,
            &mut dispatcher,
            &mut peer,
            view,
            two_actions(&uri),
        )
        .await;
        // `C-p` from the first row wraps to the last; `<up>`/`<down>` are
        // the same motions.
        pick_key(&runtime, &mut dispatcher, view, "C-p");
        assert_eq!(
            crate::panel::winner(runtime.lua(), view).unwrap().selected,
            Some(1)
        );
        pick_key(&runtime, &mut dispatcher, view, "<down>");
        assert_eq!(
            crate::panel::winner(runtime.lua(), view).unwrap().selected,
            Some(0)
        );
        pick_key(&runtime, &mut dispatcher, view, "<up>");
        assert_eq!(
            crate::panel::winner(runtime.lua(), view).unwrap().selected,
            Some(1)
        );
        // A digit picks by number regardless of the selection.
        pick_key(&runtime, &mut dispatcher, view, "2");
        resolve_parked(&runtime, &mut dispatcher).await;
        assert_eq!(text_of(&runtime, id), "fn fixed() {}\n");
        assert_eq!(view_state(&runtime, view), "insert");
        // A number past the list is refused and keeps the pick open.
        code_action_to_pick(
            &runtime,
            &mut dispatcher,
            &mut peer,
            view,
            two_actions(&uri),
        )
        .await;
        pick_key(&runtime, &mut dispatcher, view, "9");
        assert!(
            ui_texts(&runtime)
                .iter()
                .any(|m| m == "no such code action")
        );
        assert_eq!(view_state(&runtime, view), "pick");
        assert_eq!(staged_counts(&runtime), (0, 1));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_pick_paints_the_selected_action_apart() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        code_action_to_pick(
            &runtime,
            &mut dispatcher,
            &mut peer,
            view,
            two_actions(&uri),
        )
        .await;
        let style = |group: &str| {
            crate::highlight::style_for_group(runtime.lua(), group)
                .unwrap()
                .unwrap()
        };
        let (text, selected) = (style("panel.text"), style("panel.selected"));
        let styles = || -> Vec<u32> {
            let data = crate::panel::winner(runtime.lua(), view).unwrap();
            data.rows.iter().map(|row| row[0].1).collect()
        };
        assert_eq!(styles(), [selected, text]);
        pick_key(&runtime, &mut dispatcher, view, "C-n");
        assert_eq!(styles(), [text, selected]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn clicking_a_code_action_runs_that_one() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        let actions = (0..12)
            .map(|n| {
                json!({"title": format!("fix {n}"), "edit": {"changes": {
                    uri.as_str(): [{"range": {"start": {"line": 0, "character": 3},
                                              "end": {"line": 0, "character": 7}},
                                    "newText": format!("fixed_{n}")}],
                }}})
            })
            .collect();
        code_action_to_pick(
            &runtime,
            &mut dispatcher,
            &mut peer,
            view,
            Value::Array(actions),
        )
        .await;
        // Wrap to the last of 12: the page of ten shows the third onwards.
        pick_key(&runtime, &mut dispatcher, view, "C-p");
        let data = crate::panel::winner(runtime.lua(), view).unwrap();
        assert_eq!(data.selected, Some(9));
        assert_eq!(panel_texts(&data)[1], "fix 3");
        let serial = crate::panel::epoch(runtime.lua(), view);
        let target = crate::panel::click_target(runtime.lua(), view, serial, 1).unwrap();
        let args = [target.producer, target.row.to_string(), "0".to_owned()];
        assert!(
            crate::keymap::InputRouter::new()
                .feed_command(
                    runtime.lua(),
                    &mut dispatcher,
                    1,
                    view,
                    "panel-click",
                    &args
                )
                .unwrap()
        );
        resolve_parked(&runtime, &mut dispatcher).await;
        assert_eq!(text_of(&runtime, id), "fn fixed_3() {}\n");
        assert_eq!(staged_counts(&runtime), (0, 0));
        assert!(crate::panel::winner(runtime.lua(), view).is_none());
        assert_eq!(view_state(&runtime, view), "insert");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pick_ignores_unbound_keys_and_pastes() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        code_action_to_pick(
            &runtime,
            &mut dispatcher,
            &mut peer,
            view,
            two_actions(&uri),
        )
        .await;
        pick_key(&runtime, &mut dispatcher, view, "x");
        pick_key(&runtime, &mut dispatcher, view, "<tab>");
        runtime
            .exec(
                r#"iota.keymap.commit_text({ view = v1, buffer = v1:buffer(), client = 1,
                                            state = v1:state(), text = "zz" })"#,
            )
            .unwrap();
        assert_eq!(
            text_of(&runtime, id),
            "fn main() {}\n",
            "the buffer is untouched"
        );
        assert_eq!(view_state(&runtime, view), "pick");
        assert_eq!(staged_counts(&runtime), (0, 1));
        assert!(crate::panel::winner(runtime.lua(), view).is_some());
        expect_silence(&mut peer).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn escape_cancels_the_pick() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        code_action_to_pick(
            &runtime,
            &mut dispatcher,
            &mut peer,
            view,
            two_actions(&uri),
        )
        .await;
        pick_key(&runtime, &mut dispatcher, view, "<esc>");
        assert_eq!(staged_counts(&runtime), (0, 0), "stash discarded");
        assert!(crate::panel::winner(runtime.lua(), view).is_none());
        assert_eq!(view_state(&runtime, view), "insert");
        assert!(
            ui_texts(&runtime)
                .iter()
                .any(|m| m == "code action cancelled")
        );
        expect_silence(&mut peer).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_view_closed_with_a_pick_open_drops_its_stash() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        code_action_to_pick(
            &runtime,
            &mut dispatcher,
            &mut peer,
            view,
            two_actions(&uri),
        )
        .await;
        {
            let lua = runtime.lua();
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            editor.close_view(view).unwrap();
        }
        // The server's side of a view close: the store step, then the hook
        // the Lua stash listens on.
        crate::panel::forget_view(runtime.lua(), view);
        crate::view::notify_view_closed(runtime.lua(), view);
        assert_eq!(
            staged_counts(&runtime),
            (0, 0),
            "the engine stash died with the view"
        );
        // An apply against the dead view is a no-op with a message.
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"iota.command.run({ view = v1, buffer = iota.buffers()[1], client = 1 },
                                "lsp-code-action-apply")"#,
        );
        assert!(
            ui_texts(&runtime)
                .iter()
                .any(|m| m == "no code action to apply")
        );
        expect_silence(&mut peer).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_code_action_request_replaces_an_open_pick() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        code_action_to_pick(
            &runtime,
            &mut dispatcher,
            &mut peer,
            view,
            two_actions(&uri),
        )
        .await;
        pick_key(&runtime, &mut dispatcher, view, "C-n");
        // Re-asking from inside the pick: the old stash goes, the new pick
        // starts fresh and still returns to the state the first entered from.
        let titles = code_action_to_pick(
            &runtime,
            &mut dispatcher,
            &mut peer,
            view,
            json!([{"title": "only", "command": "test.cmd", "arguments": []}]),
        )
        .await;
        assert_eq!(titles, ["only"]);
        assert_eq!(staged_counts(&runtime), (0, 1), "one stash, not two");
        pick_key(&runtime, &mut dispatcher, view, "<esc>");
        assert_eq!(view_state(&runtime, view), "insert");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_declined_pick_discards_the_stash_without_traffic() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        code_action_to_pick(
            &runtime,
            &mut dispatcher,
            &mut peer,
            view,
            two_actions(&uri),
        )
        .await;
        pick_key(&runtime, &mut dispatcher, view, "C-g");
        assert_eq!(text_of(&runtime, id), "fn main() {}\n");
        assert_eq!(staged_counts(&runtime), (0, 0), "stash discarded");
        assert!(crate::panel::winner(runtime.lua(), view).is_none());
        assert_eq!(view_state(&runtime, view), "insert");
        assert!(
            ui_texts(&runtime)
                .iter()
                .any(|m| m == "code action cancelled")
        );
        expect_silence(&mut peer).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_action_executes_via_the_server() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        code_action_to_pick(
            &runtime,
            &mut dispatcher,
            &mut peer,
            view,
            two_actions(&uri),
        )
        .await;
        pick_key(&runtime, &mut dispatcher, view, "1");
        let Message::Request {
            id: rid,
            method,
            params,
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the executeCommand request");
        };
        assert_eq!(method, "workspace/executeCommand");
        assert_eq!(params["command"], "test.cmd");
        assert_eq!(params["arguments"], json!([1]));
        peer.send(Message::Response {
            id: rid,
            result: Ok(Value::Null),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        assert!(ui_texts(&runtime).iter().any(|m| m == "executed: run it"));
    }

    /// The next request the client sends within `ms`, skipping notifications.
    async fn next_request(peer: &mut ScriptedPeer, ms: u64) -> Option<(RequestId, String, Value)> {
        loop {
            match tokio::time::timeout(Duration::from_millis(ms), peer.recv()).await {
                Ok(Some(Message::Request { id, method, params })) => {
                    return Some((id, method, params));
                }
                Ok(Some(_)) => {}
                _ => return None,
            }
        }
    }

    async fn respond(peer: &mut ScriptedPeer, id: RequestId, result: Value) {
        peer.send(Message::Response {
            id,
            result: Ok(result),
        })
        .await
        .unwrap();
    }

    /// The serve loop's wake cycle for a while: drain, then resume whatever is
    /// ready, reporting a raised command the way the server does.
    async fn wake_for_a_while(runtime: &LuaRuntime, dispatcher: &mut Dispatcher) {
        for _ in 0..40 {
            drain(runtime.lua());
            if let Err(err) = dispatcher.pump_blocking(runtime.lua(), Duration::from_millis(5)) {
                ui::report_error(runtime.lua(), "a resumed command", &err);
            }
        }
    }

    /// Pick the only action and answer every `codeAction/resolve` with
    /// `reply`, giving up after `limit` of them.
    async fn resolves_once(action: Value, reply: Value, limit: usize) {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        code_action_to_pick(&runtime, &mut dispatcher, &mut peer, view, json!([action])).await;
        ui_texts(&runtime);
        pick_key(&runtime, &mut dispatcher, view, "<cr>");
        let mut resolves = 0;
        while resolves < limit {
            let Some((rid, method, _)) = next_request(&mut peer, 500).await else {
                break;
            };
            assert_eq!(method, "codeAction/resolve");
            resolves += 1;
            respond(&mut peer, rid, reply.clone()).await;
            wake_for_a_while(&runtime, &mut dispatcher).await;
        }
        assert_eq!(resolves, 1);
        assert_eq!(dispatcher.parked_count(), 0);
        assert_eq!(ui_texts(&runtime), ["nothing to apply"]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_resolve_reply_with_neither_edit_nor_command_is_final() {
        let action = json!({"title": "lazy", "data": 1});
        resolves_once(action.clone(), action, 8).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_resolve_reply_with_an_empty_edit_is_final() {
        resolves_once(
            json!({"title": "lazy", "data": 1}),
            json!({"title": "lazy", "data": 1, "edit": {"changes": {}}}),
            8,
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_lazy_action_resolves_then_applies() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        let lazy = json!([{"title": "lazy fix", "data": {"k": 1}}]);
        code_action_to_pick(&runtime, &mut dispatcher, &mut peer, view, lazy).await;
        pick_key(&runtime, &mut dispatcher, view, "1");
        // The pick found neither edit nor command: a resolve round trip,
        // carrying the raw action as params, which is another yield.
        let Message::Request {
            id: rid,
            method,
            params,
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the resolve request");
        };
        assert_eq!(method, "codeAction/resolve");
        assert_eq!(params["title"], "lazy fix");
        assert_eq!(params["data"]["k"], 1);
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({"title": "lazy fix", "edit": {"changes": {
                uri: [{"range": {"start": {"line": 0, "character": 3},
                                 "end": {"line": 0, "character": 7}},
                       "newText": "lazier"}],
            }}})),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        assert_eq!(text_of(&runtime, id), "fn lazier() {}\n");
        assert!(
            ui_texts(&runtime)
                .iter()
                .any(|m| m == "applied: lazy fix (1 edit)")
        );
    }

    /// An action whose second file cannot be written: the echo must say so
    /// rather than claim the action was applied.
    fn run_in(runtime: &LuaRuntime, dispatcher: &mut Dispatcher, view: ViewId, name: &str) {
        crate::test_support::cmd(
            &mut crate::keymap::InputRouter::new(),
            runtime,
            dispatcher,
            view,
            name,
            &[],
        );
    }

    fn rename_main_edit(uri: &str) -> Value {
        json!({"changes": { uri: [{"range": {"start": {"line": 0, "character": 3},
                                             "end": {"line": 0, "character": 7}},
                                   "newText": "fixed"}] }})
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_code_action_with_an_edit_and_a_command_does_both_in_that_order() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        let actions = json!([{"title": "both", "edit": rename_main_edit(&uri),
            "command": {"title": "then", "command": "test.cmd", "arguments": [1]}}]);
        code_action_to_pick(&runtime, &mut dispatcher, &mut peer, view, actions).await;
        ui_texts(&runtime);
        pick_key(&runtime, &mut dispatcher, view, "<cr>");
        assert_eq!(text_of(&runtime, id), "fn fixed() {}\n");
        // The server runs the command on the edited text.
        let Message::Notification { method, params } = recv_msg(&mut peer).await else {
            panic!("expected didChange before the command");
        };
        assert_eq!(method, "textDocument/didChange");
        assert_eq!(params["contentChanges"][0]["text"], "fn fixed() {}\n");
        let (rid, method, params) = next_request(&mut peer, 2000).await.expect("the command");
        assert_eq!(method, "workspace/executeCommand");
        assert_eq!(params["command"], "test.cmd");
        assert_eq!(params["arguments"], json!([1]));
        respond(&mut peer, rid, Value::Null).await;
        resolve_parked(&runtime, &mut dispatcher).await;
        assert_eq!(ui_texts(&runtime), ["applied: both (1 edit)"]);
        assert_eq!(staged_counts(&runtime), (0, 0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn declining_a_code_actions_edit_drops_its_command() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        runtime
            .exec("iota.settings.set('lsp.confirm_edits', 'always')")
            .unwrap();
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        let actions = json!([{"title": "both", "edit": rename_main_edit(&uri),
            "command": {"title": "then", "command": "test.cmd"}}]);
        code_action_to_pick(&runtime, &mut dispatcher, &mut peer, view, actions).await;
        pick_key(&runtime, &mut dispatcher, view, "<cr>");
        assert_eq!(staged_counts(&runtime), (1, 1), "control: both wait");
        answer_prompt(&runtime, &mut dispatcher, "n").await;
        assert_eq!(text_of(&runtime, id), "fn main() {}\n");
        assert_eq!(staged_counts(&runtime), (0, 0));
        expect_silence(&mut peer).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_code_action_reports_the_save_it_could_not_make() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let unwritable = root.join("no-such-dir").join("gone.rs");
        let main_uri = file_uri(&root.join("src").join("main.rs"));
        let bad_uri = file_uri(&unwritable);
        let actions = json!([{"title": "fix it", "edit": {"changes": {
            main_uri: [{"range": {"start": {"line": 0, "character": 3},
                                  "end": {"line": 0, "character": 7}},
                        "newText": "fixed"}],
            bad_uri: [{"range": {"start": {"line": 0, "character": 0},
                                 "end": {"line": 0, "character": 0}},
                       "newText": "fixed"}],
        }}}]);
        code_action_to_pick(&runtime, &mut dispatcher, &mut peer, view, actions).await;
        pick_key(&runtime, &mut dispatcher, view, "1");
        answer_prompt(&runtime, &mut dispatcher, "y").await;
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(text_of(&runtime, id), "fn fixed() {}\n");
        let texts = ui_texts(&runtime);
        assert!(
            texts.iter().any(|m| m
                == &format!(
                    "partly applied: fix it (2 edits); \
                     not saved, kept open: {unwritable} (io_write)"
                )),
            "the echo must name the file that did not save: {texts:?}"
        );
        assert!(
            !texts.iter().any(|m| m.starts_with("applied:")),
            "no unqualified success while a save failed: {texts:?}"
        );
        assert!(buffer_for_path(&runtime, &unwritable).is_some());
    }

    /// A picked action's workspace edit with a malformed TextEdit is refused
    /// whole, as formatting and rename edits are.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_code_action_refuses_a_malformed_edit_and_leaves_the_buffer_untouched() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let uri = file_uri(&root.join("src").join("main.rs"));
        let actions = json!([{"title": "fix it", "edit": {"changes": {
            uri: [{"range": {"start": {"line": 0, "character": 3},
                             "end": {"line": 0, "character": 7}}}],
        }}}]);
        code_action_to_pick(&runtime, &mut dispatcher, &mut peer, view, actions).await;
        pick_key(&runtime, &mut dispatcher, view, "1");

        assert_eq!(text_of(&runtime, id), "fn main() {}\n");
        let texts = ui_texts(&runtime);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].starts_with("lsp: "), "{texts:?}");
        assert!(texts[0].contains("rejected"), "{texts:?}");
        assert_eq!(staged_counts(&runtime), (0, 0));
    }

    // ── The workspace-edit preview (docs/workspaces_sessions.org) ────

    /// Run the real `lsp-rename` from client 1's window over `v1` and answer
    /// it with one edit per file: `main.rs` (open) and each of `more`, whose
    /// text is `pub fn old_name() {}`.
    async fn rename_through_the_command(
        runtime: &LuaRuntime,
        dispatcher: &mut Dispatcher,
        peer: &mut ScriptedPeer,
        root: &Utf8Path,
        more: &[&Utf8Path],
    ) {
        start_rename(runtime, dispatcher);
        let main = root.join("src").join("main.rs");
        let mut files = vec![(main.as_path(), 0, 3, 7)];
        files.extend(more.iter().map(|path| (*path, 0, 7, 15)));
        answer_rename(peer, &files).await;
    }

    /// Run the real `lsp-rename` from client 1's window over `v1` up to the
    /// request: the new name given, the server not yet answered.
    fn start_rename(runtime: &LuaRuntime, dispatcher: &mut Dispatcher) {
        dispatch_body(
            runtime,
            dispatcher,
            r#"iota.command.run({ view = v1, buffer = v1:buffer(), client = 1 },
                                "lsp-rename", { "new_name" })"#,
        );
    }

    /// Put the caret of the results window on `path`'s row, focus that
    /// window, and return its view.
    fn caret_on_row(runtime: &LuaRuntime, path: &Utf8Path) -> ViewId {
        runtime.lua().globals().set("ROW", path.as_str()).unwrap();
        let results: mlua::AnyUserData = runtime
            .lua()
            .load(
                r#"for _, b in ipairs(iota.buffers()) do
                     if iota.buffer.is_transient(b) then
                       local at = b:text():find(ROW .. "  ", 1, true) - 1
                       local v = b:views()[1]
                       v:set_selections({ { anchor = at, head = at } })
                       iota.window.focus_view({ client = 1, view = v, buffer = b }, v:id())
                       return v
                     end
                   end"#,
            )
            .eval()
            .unwrap();
        results
            .borrow::<crate::view::ViewHandle>()
            .unwrap()
            .view_id()
    }

    /// The results buffer's text — the preview's rows — if one exists.
    fn results_text(runtime: &LuaRuntime) -> Option<String> {
        runtime
            .lua()
            .load(
                r#"for _, b in ipairs(iota.buffers()) do
                     if iota.buffer.is_transient(b) then return b:text() end
                   end"#,
            )
            .eval()
            .unwrap()
    }

    /// The preview's rows, sorted, because the server picks its own file
    /// order.
    fn result_rows(runtime: &LuaRuntime) -> Vec<String> {
        let text = results_text(runtime).expect("no results buffer");
        let mut rows: Vec<String> = text.lines().map(str::to_owned).collect();
        rows.sort();
        rows
    }

    /// Every status and message since the last drain, and the last layout:
    /// its focused view and every view it shows.
    fn drain_ui(runtime: &LuaRuntime) -> (Vec<String>, Option<(ViewId, Vec<ViewId>)>) {
        let effects = runtime
            .lua()
            .app_data_ref::<ui::UiEffects>()
            .unwrap()
            .drain();
        let mut texts = Vec::new();
        let mut layout = None;
        for effect in effects {
            match effect {
                ui::UiEffect::Status(s) | ui::UiEffect::Message(s) => texts.push(s),
                ui::UiEffect::Layout {
                    focused, windows, ..
                } => layout = Some((focused, windows.iter().map(|w| w.view).collect())),
                _ => {}
            }
        }
        (texts, layout)
    }

    fn view_of(runtime: &LuaRuntime, id: BufferId) -> ViewId {
        let lua = runtime.lua();
        let editor = lua.app_data_ref::<Editor>().unwrap();
        editor.views_of(id).next().expect("no view on the buffer")
    }

    fn path_in(runtime: &LuaRuntime, view: ViewId) -> Option<Utf8PathBuf> {
        let lua = runtime.lua();
        let editor = lua.app_data_ref::<Editor>().unwrap();
        let buffer = editor.view(view)?.buffer_id();
        editor.buffer(buffer)?.file_path().map(Utf8Path::to_owned)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_two_file_rename_shows_its_files_and_applies_on_yes() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let main = root.join("src").join("main.rs");
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[&lib]).await;

        let (cid, question) = next_prompt(&runtime, &mut dispatcher).await;
        assert_eq!(question, "Apply 2 edits in 2 files? (y/n) ");
        assert_eq!(
            result_rows(&runtime),
            vec![
                format!("{lib}  1 edit  load"),
                format!("{main}  1 edit  open")
            ]
        );
        let named: bool = runtime
            .lua()
            .load(
                r#"for _, b in ipairs(iota.buffers()) do
                     if iota.buffer.is_transient(b) then return b:name() == "Edit preview" end
                   end"#,
            )
            .eval()
            .unwrap();
        assert!(named, "the preview window is called what it is");
        assert_eq!(
            text_of(&runtime, id),
            "fn main() {}\n",
            "nothing applied yet"
        );
        dispatcher.resolve(cid, Some("y".to_owned()));
        dispatcher.pump(runtime.lua()).unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(text_of(&runtime, id), "fn new_name() {}\n");
        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
            "pub fn new_name() {}\n"
        );
        assert_eq!(
            result_rows(&runtime),
            vec![format!("{lib}  saved"), format!("{main}  edited")]
        );
        let (texts, layout) = drain_ui(&runtime);
        assert!(
            texts
                .iter()
                .any(|m| m == "renamed in 2 buffers (1 loaded, saved)"),
            "{texts:?}"
        );
        assert_eq!(
            layout.map(|(focused, _)| focused),
            Some(view_of(&runtime, id)),
            "the answer hands focus back to the window the rename ran from"
        );
        assert_eq!(staged_counts(&runtime), (0, 0));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rename_confined_to_the_open_buffer_applies_without_asking() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[]).await;
        // A prompt would leave the command parked, and this would panic.
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(text_of(&runtime, id), "fn new_name() {}\n");
        assert_eq!(results_text(&runtime), None, "no preview window");
        assert!(
            ui_texts(&runtime)
                .iter()
                .any(|m| m == "renamed in 1 buffer")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn always_asks_even_for_the_open_buffer() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        runtime
            .exec(r#"iota.settings.set("lsp.confirm_edits", "always")"#)
            .unwrap();
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[]).await;
        let question = answer_prompt(&runtime, &mut dispatcher, "y").await;
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(question, "Apply 1 edit in 1 file? (y/n) ");
        assert_eq!(text_of(&runtime, id), "fn new_name() {}\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn never_applies_a_two_file_rename_without_asking() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        runtime
            .exec(r#"iota.settings.set("lsp.confirm_edits", "never")"#)
            .unwrap();
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[&lib]).await;
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(text_of(&runtime, id), "fn new_name() {}\n");
        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
            "pub fn new_name() {}\n"
        );
        assert_eq!(results_text(&runtime), None, "no preview window");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_declined_preview_discards_the_staged_edit() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let main = root.join("src").join("main.rs");
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        let baseline = buffer_count(&runtime);
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[&lib]).await;
        answer_prompt(&runtime, &mut dispatcher, "n").await;
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(staged_counts(&runtime), (0, 0), "the staged edit is gone");
        assert_eq!(text_of(&runtime, id), "fn main() {}\n");
        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
            "pub fn old_name() {}\n"
        );
        assert_eq!(
            buffer_count(&runtime),
            baseline + 1,
            "only the results buffer"
        );
        assert_eq!(
            result_rows(&runtime),
            vec![
                format!("{lib}  not applied"),
                format!("{main}  not applied")
            ]
        );
        assert!(ui_texts(&runtime).iter().any(|m| m == "rename cancelled"));
    }

    /// The question waits on a person; another client typing into a target
    /// meanwhile trips the apply's version guard, an ordinary outcome.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_while_the_preview_waits_reports_stale_and_discards() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let main = root.join("src").join("main.rs");
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        let baseline = buffer_count(&runtime);
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[&lib]).await;
        let (cid, _) = next_prompt(&runtime, &mut dispatcher).await;
        runtime
            .exec("local b = v1:buffer(); b:sync(); b:insert(0, '// ')")
            .unwrap();
        dispatcher.resolve(cid, Some("y".to_owned()));
        dispatcher.pump(runtime.lua()).unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(text_of(&runtime, id), "// fn main() {}\n");
        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
            "pub fn old_name() {}\n"
        );
        assert_eq!(staged_counts(&runtime), (0, 0));
        assert_eq!(
            buffer_count(&runtime),
            baseline + 1,
            "the gather's buffer closed; only the results buffer stays"
        );
        assert_eq!(
            result_rows(&runtime),
            vec![
                format!("{lib}  not applied"),
                format!("{main}  not applied")
            ]
        );
        let texts = ui_texts(&runtime);
        assert!(
            texts
                .iter()
                .any(|m| *m == format!("lsp: {main} changed during the edit — rerun")),
            "{texts:?}"
        );
    }

    /// A file the edit would load, opened elsewhere while the question
    /// waited: loading it again would leave two buffers on one path.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_opened_while_the_preview_waits_refuses_the_edit() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[&lib]).await;
        let (cid, _) = next_prompt(&runtime, &mut dispatcher).await;
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            let opened = editor.create_buffer_from_text("pub fn old_name() {}\n");
            editor
                .buffer_mut(opened)
                .unwrap()
                .set_file_path(Some(lib.clone()));
        }
        dispatcher.resolve(cid, Some("y".to_owned()));
        dispatcher.pump(runtime.lua()).unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(text_of(&runtime, id), "fn main() {}\n");
        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
            "pub fn old_name() {}\n"
        );
        assert_eq!(staged_counts(&runtime), (0, 0));
        let on_lib = {
            let lua = runtime.lua();
            let editor = lua.app_data_ref::<Editor>().unwrap();
            editor
                .buffer_ids()
                .filter(|b| editor.buffer(*b).and_then(Buffer::file_path) == Some(lib.as_path()))
                .count()
        };
        assert_eq!(on_lib, 1, "no second buffer on the path");
        let texts = ui_texts(&runtime);
        assert!(
            texts
                .iter()
                .any(|m| *m == format!("lsp: {lib} was opened while the edit waited — rerun")),
            "{texts:?}"
        );
    }

    /// A rename across `main.rs` and `lib.rs` whose question waits while
    /// another program takes `lib.rs` from `before` to `after` (`None`: no
    /// file). The server's positions index the text it saw, so if the gather
    /// loads anything else, the whole edit is refused and the disk stays as
    /// the other program left it.
    async fn disk_change_while_the_preview_waits(before: Option<&str>, after: Option<&str>) {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        if let Some(text) = before {
            fs_err::write(lib.as_std_path(), text).unwrap();
        }
        open_view(&runtime, id, "v1");
        let baseline = buffer_count(&runtime);
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[&lib]).await;
        let (cid, _) = next_prompt(&runtime, &mut dispatcher).await;
        match after {
            Some(text) => fs_err::write(lib.as_std_path(), text).unwrap(),
            None => fs_err::remove_file(lib.as_std_path()).unwrap(),
        }
        dispatcher.resolve(cid, Some("y".to_owned()));
        dispatcher.pump(runtime.lua()).unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).ok().as_deref(),
            after,
            "the other program's disk stands"
        );
        assert_eq!(text_of(&runtime, id), "fn main() {}\n", "all or nothing");
        assert_eq!(staged_counts(&runtime), (0, 0));
        assert_eq!(
            buffer_count(&runtime),
            baseline + 1,
            "the gather's buffer closed; only the results buffer stays"
        );
        let texts = ui_texts(&runtime);
        assert!(
            texts
                .iter()
                .any(|m| *m == format!("lsp: {lib} changed on disk during the edit — rerun")),
            "{texts:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_rewritten_while_the_preview_waits_refuses_the_edit() {
        disk_change_while_the_preview_waits(
            Some("pub fn old_name() {}\n"),
            Some("// moved\npub fn old_name() {}\n"),
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_created_while_the_preview_waits_refuses_the_edit() {
        disk_change_while_the_preview_waits(None, Some("pub fn old_name() {}\n")).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_file_removed_while_the_preview_waits_refuses_the_edit() {
        disk_change_while_the_preview_waits(Some("pub fn old_name() {}\n"), None).await;
    }

    /// The same file opened during the wait under a symlinked directory's
    /// spelling is still a second buffer on it.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_symlinked_spelling_opened_while_the_preview_waits_refuses_the_edit() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        let alias = root.join("alias");
        fs_err::os::unix::fs::symlink(root.join("src").as_std_path(), alias.as_std_path()).unwrap();
        open_view(&runtime, id, "v1");
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[&lib]).await;
        let (cid, _) = next_prompt(&runtime, &mut dispatcher).await;
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            let opened = editor.create_buffer_from_text("pub fn old_name() {}\n");
            editor
                .buffer_mut(opened)
                .unwrap()
                .set_file_path(Some(alias.join("lib.rs")));
        }
        dispatcher.resolve(cid, Some("y".to_owned()));
        dispatcher.pump(runtime.lua()).unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
            "pub fn old_name() {}\n"
        );
        let texts = ui_texts(&runtime);
        assert!(
            texts
                .iter()
                .any(|m| *m == format!("lsp: {lib} was opened while the edit waited — rerun")),
            "{texts:?}"
        );
    }

    /// `lib.rs` is open through a symlinked directory and the server answers a
    /// rename with its real path. Returns the messages and rows shown, the
    /// buffer's text and the file's text.
    #[cfg(unix)]
    async fn rename_with_lib_open_through_a_link(
        unsaved: &str,
    ) -> (Vec<String>, Vec<String>, String, String) {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        let alias = root.join("alias");
        fs_err::os::unix::fs::symlink(root.join("src").as_std_path(), alias.as_std_path()).unwrap();
        let b2 = open_rust_buffer_with(
            &runtime,
            &alias.join("lib.rs"),
            "b2",
            "pub fn old_name() {}\n",
        );
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected didOpen for lib.rs");
        };
        assert_eq!(method, "textDocument/didOpen");
        if !unsaved.is_empty() {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            let buffer = editor.buffer_mut(b2).unwrap();
            let end = buffer.len_bytes();
            buffer.insert(end, unsaved).unwrap();
        }
        note_edits(runtime.lua());
        open_view(&runtime, id, "v1");
        start_rename(&runtime, &mut dispatcher);
        let main = root.join("src").join("main.rs");
        let (rid, method, _) = next_request(&mut peer, 2000).await.expect("a request");
        assert_eq!(method, "textDocument/rename");
        let edit = |start: u64, end: u64| {
            json!([{"range": {"start": {"line": 0, "character": start},
                              "end": {"line": 0, "character": end}},
                    "newText": "new_name"}])
        };
        respond(
            &mut peer,
            rid,
            json!({"changes": { file_uri(&main): edit(3, 7), file_uri(&lib): edit(7, 15) }}),
        )
        .await;
        ui_texts(&runtime);
        wake_for_a_while(&runtime, &mut dispatcher).await;
        let mut rows = Vec::new();
        if unsaved.is_empty() {
            answer_prompt(&runtime, &mut dispatcher, "y").await;
            resolve_parked(&runtime, &mut dispatcher).await;
            rows = result_rows(&runtime);
        }
        (
            ui_texts(&runtime),
            rows,
            text_of(&runtime, b2),
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
        )
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_edits_the_buffer_that_holds_the_file_through_a_symlink() {
        let (_, rows, buffer, disk) = rename_with_lib_open_through_a_link("").await;
        assert_eq!(buffer, "pub fn new_name() {}\n");
        assert_eq!(disk, "pub fn old_name() {}\n");
        assert!(
            rows.iter().any(|row| row.ends_with("lib.rs  edited")),
            "{rows:?}"
        );
    }

    /// The server computed the edit from the file on disk: it does not know
    /// that the document it was sent under the other path is the same file.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn rename_refuses_a_file_with_unsaved_changes_open_through_a_symlink() {
        let (messages, _, buffer, disk) = rename_with_lib_open_through_a_link("// unsaved\n").await;
        assert_eq!(buffer, "pub fn old_name() {}\n// unsaved\n");
        assert_eq!(disk, "pub fn old_name() {}\n");
        assert!(
            messages
                .iter()
                .any(|m| m.contains("lib.rs has unsaved changes — save first")),
            "{messages:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn multi_asks_for_two_open_buffers() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let main = root.join("src").join("main.rs");
        let lib = root.join("src").join("lib.rs");
        let b2 = open_rust_buffer_with(&runtime, &lib, "b2", "pub fn old_name() {}\n");
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected didOpen for lib.rs");
        };
        assert_eq!(method, "textDocument/didOpen");
        open_view(&runtime, id, "v1");
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[&lib]).await;
        let question = answer_prompt(&runtime, &mut dispatcher, "y").await;
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(question, "Apply 2 edits in 2 files? (y/n) ");
        assert_eq!(text_of(&runtime, b2), "pub fn new_name() {}\n");
        assert_eq!(
            result_rows(&runtime),
            vec![format!("{lib}  edited"), format!("{main}  edited")]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn multi_asks_for_one_file_not_open() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        start_rename(&runtime, &mut dispatcher);
        answer_rename(&mut peer, &[(&lib, 0, 7, 15)]).await;
        let question = answer_prompt(&runtime, &mut dispatcher, "y").await;
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(question, "Apply 1 edit in 1 file? (y/n) ");
        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
            "pub fn new_name() {}\n"
        );
    }

    /// If another command fills the results window while the question waits,
    /// the window is that command's from then on, and the outcome rows are
    /// not written over it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_results_refill_while_the_preview_waits_keeps_the_new_results() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[&lib]).await;
        let (cid, _) = next_prompt(&runtime, &mut dispatcher).await;
        runtime
            .exec(
                r#"local s = iota.project.results_session({ view = v1, buffer = v1:buffer(), client = 1 })
                   s.buffer:sync(); s.buffer:insert(0, "other\n")"#,
            )
            .unwrap();
        dispatcher.resolve(cid, Some("y".to_owned()));
        dispatcher.pump(runtime.lua()).unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(results_text(&runtime).as_deref(), Some("other\n"));
        assert_eq!(text_of(&runtime, id), "fn new_name() {}\n");
    }

    /// The rows are cosmetic: a results buffer killed while the question
    /// waits does not stop the apply or its report.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_killed_results_buffer_does_not_stop_the_apply() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[&lib]).await;
        let (cid, _) = next_prompt(&runtime, &mut dispatcher).await;
        runtime
            .exec(
                r#"for _, b in ipairs(iota.buffers()) do
                     if iota.buffer.is_transient(b) then b:close() end
                   end"#,
            )
            .unwrap();
        dispatcher.resolve(cid, Some("y".to_owned()));
        dispatcher.pump(runtime.lua()).unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(text_of(&runtime, id), "fn new_name() {}\n");
        assert!(
            ui_texts(&runtime)
                .iter()
                .any(|m| m == "renamed in 2 buffers (1 loaded, saved)")
        );
    }

    /// A user who moved to another window while the server worked is
    /// answered there, not in the window the rename ran from.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_answer_returns_focus_to_the_window_focused_when_asked() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let main = root.join("src").join("main.rs");
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        start_rename(&runtime, &mut dispatcher);
        let other: mlua::AnyUserData = runtime
            .lua()
            .load(
                r#"return iota.window.split({ client = 1, view = v1, buffer = v1:buffer() },
                                            "v", v1:buffer())"#,
            )
            .eval()
            .unwrap();
        let other = other.borrow::<crate::view::ViewHandle>().unwrap().view_id();
        answer_rename(&mut peer, &[(&main, 0, 3, 7), (&lib, 0, 7, 15)]).await;
        answer_prompt(&runtime, &mut dispatcher, "y").await;
        resolve_parked(&runtime, &mut dispatcher).await;

        let (_, layout) = drain_ui(&runtime);
        assert_eq!(layout.map(|(focused, _)| focused), Some(other));
    }

    /// Until the saves land, the gather's buffers are the ones bound to the
    /// rows' paths, and each closes once written: `<cr>` waits rather than
    /// switch a window onto one.
    #[tokio::test(flavor = "multi_thread")]
    async fn enter_on_a_row_waits_until_the_edit_settles() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[&lib]).await;
        // Not `answer_prompt`: its pump resumes whatever has finished, which
        // under load includes the save.
        let (cid, _) = next_prompt(&runtime, &mut dispatcher).await;
        dispatcher.resolve(cid, Some("y".to_owned()));
        pump_until_save_tail(&runtime, &mut dispatcher).await;

        let results = caret_on_row(&runtime, &lib);
        drain_ui(&runtime);
        let mut router = crate::keymap::InputRouter::new();
        router
            .feed_key(runtime.lua(), &mut dispatcher, 1, results, "<cr>", None)
            .unwrap();
        let (texts, layout) = drain_ui(&runtime);
        assert!(
            texts
                .iter()
                .any(|m| m == "the edit has not finished; its files open once it has"),
            "{texts:?}"
        );
        assert_eq!(layout, None, "no window switched");

        resolve_parked(&runtime, &mut dispatcher).await;
        assert!(
            buffer_for_path(&runtime, &lib).is_none(),
            "saved and closed"
        );
        router
            .feed_key(runtime.lua(), &mut dispatcher, 1, results, "<cr>", None)
            .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        let (_, layout) = drain_ui(&runtime);
        let (focused, _) = layout.expect("the open emits a layout");
        assert_eq!(path_in(&runtime, focused), Some(lib.clone()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn enter_on_a_preview_row_opens_its_file_in_the_origin_window() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        rename_through_the_command(&runtime, &mut dispatcher, &mut peer, &root, &[&lib]).await;
        answer_prompt(&runtime, &mut dispatcher, "y").await;
        resolve_parked(&runtime, &mut dispatcher).await;
        assert!(
            buffer_for_path(&runtime, &lib).is_none(),
            "saved and closed"
        );

        let results = caret_on_row(&runtime, &lib);
        drain_ui(&runtime);
        let mut router = crate::keymap::InputRouter::new();
        router
            .feed_key(runtime.lua(), &mut dispatcher, 1, results, "<cr>", None)
            .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        let (_, layout) = drain_ui(&runtime);
        let (focused, shown) = layout.expect("the open emits a layout");
        assert_eq!(path_in(&runtime, focused), Some(lib.clone()));
        assert!(
            shown.contains(&results),
            "opened in the origin window; the list stays on screen"
        );
        let shown = buffer_for_path(&runtime, &lib).expect("lib.rs is open again");
        assert_eq!(text_of(&runtime, shown), "pub fn new_name() {}\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_two_file_code_action_asks_and_a_no_discards_it() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let view = open_view(&runtime, id, "v1");
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        let main_uri = file_uri(&root.join("src").join("main.rs"));
        let lib_uri = file_uri(&lib);
        let actions = json!([{"title": "fix it", "edit": {"changes": {
            main_uri: [{"range": {"start": {"line": 0, "character": 3},
                                  "end": {"line": 0, "character": 7}},
                        "newText": "fixed"}],
            lib_uri: [{"range": {"start": {"line": 0, "character": 7},
                                 "end": {"line": 0, "character": 15}},
                       "newText": "fixed"}],
        }}}]);
        code_action_to_pick(&runtime, &mut dispatcher, &mut peer, view, actions).await;
        pick_key(&runtime, &mut dispatcher, view, "1");
        let question = answer_prompt(&runtime, &mut dispatcher, "n").await;
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(question, "Apply 2 edits in 2 files? (y/n) ");
        assert_eq!(text_of(&runtime, id), "fn main() {}\n");
        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
            "pub fn old_name() {}\n"
        );
        assert_eq!(staged_counts(&runtime), (0, 0));
        assert!(
            ui_texts(&runtime)
                .iter()
                .any(|m| m == "code action cancelled")
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_sweep_mid_gather_closes_adopted_buffers_and_staging() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        let baseline = buffer_count(&runtime);
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"
            local s = iota.lsp.rename(v1, "z")
            if s then iota.lsp.apply_edit(s) end
            got = "resumed"
            "#,
        );
        let Message::Request { id: rid, .. } = recv_msg(&mut peer).await else {
            panic!("expected the rename request");
        };
        let uri1 = file_uri(&root.join("src").join("main.rs"));
        let uri2 = file_uri(&lib);
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({"changes": {
                uri1: [{"range": {"start": {"line": 0, "character": 3},
                                  "end": {"line": 0, "character": 7}},
                        "newText": "z"}],
                uri2: [{"range": {"start": {"line": 0, "character": 7},
                                  "end": {"line": 0, "character": 15}},
                        "newText": "z"}],
            }})),
        })
        .await
        .unwrap();
        pump_until_gathering(&runtime, &mut dispatcher).await;
        assert!(buffer_count(&runtime) > baseline, "gather buffer exists");
        // The sweep's order: commands drop, io staging clears, the LSP part
        // evicts, including the staged edit and its adopted buffers.
        dispatcher.cancel_all();
        crate::io_effects::clear(runtime.lua());
        clear_requests(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 0);
        assert_eq!(staged_counts(&runtime), (0, 0));
        assert_eq!(buffer_count(&runtime), baseline, "adopted buffer closed");
        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
            "pub fn old_name() {}\n"
        );
        assert_eq!(text_of(&runtime, id), "fn main() {}\n");
    }

    /// A file loaded for an edit is a buffer like any other to an extension,
    /// which can decorate it before the edit is dropped.
    #[tokio::test]
    async fn the_buffer_of_a_dropped_edit_leaves_no_decorations() {
        let (runtime, _dispatcher, _spawns) = setup(Duration::ZERO);
        let lua = runtime.lua();
        // The first render makes this store, before any command can run.
        diagnostics::take_repaint(lua);
        let never_loaded = || StagedFileEdits {
            path: "/never-loaded".into(),
            edits: vec![],
            open: None,
            disk: None,
        };
        let drops: [(&str, &dyn Fn()); 3] = [
            ("the sweep", &|| clear_requests(lua)),
            ("a discard", &|| discard_edit(lua, 1)),
            ("a failed apply", &|| {
                assert!(apply_staged_edit(lua, 1).unwrap().len() > 1);
            }),
        ];
        for (what, drop_edit) in drops {
            let id = lua
                .app_data_mut::<Editor>()
                .unwrap()
                .create_buffer_from_text("text");
            let edit = StagedEdit {
                files: vec![never_loaded()],
                utf16: true,
                loaded: HashMap::new(),
            };
            lua.app_data_mut::<LspState>()
                .unwrap()
                .staged_edits
                .insert(1, edit);
            assert!(adopt_loaded(lua, 1, "/loaded".into(), id));
            lua.globals().set("loaded", BufferHandle::new(id)).unwrap();
            runtime
                .exec(r#"loaded:set_decorations("test", { { line = 0, sign = { "+", "search.match" } } })"#)
                .unwrap();
            assert_ne!(crate::decorations::epoch(lua, id), 0);
            drop_edit();
            assert_eq!(buffer_count(&runtime), 0, "{what}");
            assert_eq!(crate::decorations::epoch(lua, id), 0, "{what}");
        }
    }

    /// An accepted, bounded leak: C-g while the save tail is parked drops the
    /// command mid-loop. Nothing crashes, nothing closes twice, and the edit
    /// stays in the buffer that holds it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_sweep_in_the_save_tail_leaves_the_edit_in_its_buffer() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        // A target the write can never reach, so the disk assertion below
        // holds however far the uncancellable write job got.
        let unwritable = root.join("no-such-dir").join("gone.rs");
        open_view(&runtime, id, "v1");
        let baseline = buffer_count(&runtime);
        dispatch_body(&runtime, &mut dispatcher, RENAME_PROBE);
        answer_rename(
            &mut peer,
            &[
                (&root.join("src").join("main.rs"), 0, 3, 7),
                (&unwritable, 0, 0, 0),
            ],
        )
        .await;
        pump_until_gathering(&runtime, &mut dispatcher).await;
        pump_until_save_tail(&runtime, &mut dispatcher).await;

        dispatcher.cancel_all();
        crate::io_effects::clear(runtime.lua());
        clear_requests(runtime.lua());

        assert_eq!(dispatcher.parked_count(), 0);
        assert_eq!(staged_counts(&runtime), (0, 0));
        assert_eq!(
            buffer_count(&runtime),
            baseline + 1,
            "the tail never ran, so its buffer is still here"
        );
        let kept = buffer_for_path(&runtime, &unwritable).expect("the gather buffer survived");
        assert_eq!(text_of(&runtime, kept), "new_name");
        assert!(!unwritable.exists());
        // The editor keeps running: the next command dispatches normally.
        dispatch_body(&runtime, &mut dispatcher, r#"after = "ok""#);
        runtime
            .exec(r#"assert(after == "ok", tostring(after))"#)
            .unwrap();
    }

    /// The churn form of the sweep tests above: every kind of residue the
    /// request layer can hold mid-flight — a parked request, a staged edit with
    /// an adopted gather buffer, an unclaimed action stash — created and swept
    /// repeatedly, with the canceled round's response racing in late each
    /// cycle. Nothing may accumulate: no pending entries, no staging, no leaked
    /// buffers, no resumed commands.
    #[tokio::test(flavor = "multi_thread")]
    async fn repeated_sweeps_under_churn_leave_no_residue() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let lib = root.join("src").join("lib.rs");
        fs_err::write(lib.as_std_path(), "pub fn old_name() {}\n").unwrap();
        open_view(&runtime, id, "v1");
        let baseline = buffer_count(&runtime);
        let uri1 = file_uri(&root.join("src").join("main.rs"));
        let uri2 = file_uri(&lib);
        let rename_edit = json!({"changes": {
            uri1: [{"range": {"start": {"line": 0, "character": 3},
                              "end": {"line": 0, "character": 7}},
                    "newText": "z"}],
            uri2: [{"range": {"start": {"line": 0, "character": 7},
                              "end": {"line": 0, "character": 15}},
                    "newText": "z"}],
        }});

        for round in 0..6 {
            match round % 3 {
                // A parked request swept before its response; the late
                // response must land on a missing token and drop.
                0 => {
                    dispatch_body(
                        &runtime,
                        &mut dispatcher,
                        "iota.lsp.hover(v1) got = 'resumed'",
                    );
                    let Message::Request { id: rid, .. } = recv_msg(&mut peer).await else {
                        panic!("expected the hover request");
                    };
                    dispatcher.cancel_all();
                    crate::io_effects::clear(runtime.lua());
                    clear_requests(runtime.lua());
                    let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
                        panic!("expected $/cancelRequest");
                    };
                    assert_eq!(method, "$/cancelRequest");
                    peer.send(Message::Response {
                        id: rid,
                        result: Ok(json!({ "contents": "late" })),
                    })
                    .await
                    .unwrap();
                }
                // A staged edit mid-gather: the sweep must close the
                // adopted buffer and drop the staging, every time.
                1 => {
                    dispatch_body(
                        &runtime,
                        &mut dispatcher,
                        r#"
                        local s = iota.lsp.rename(v1, "z")
                        if s then iota.lsp.apply_edit(s) end
                        got = 'resumed'
                        "#,
                    );
                    let Message::Request { id: rid, .. } = recv_msg(&mut peer).await else {
                        panic!("expected the rename request");
                    };
                    peer.send(Message::Response {
                        id: rid,
                        result: Ok(rename_edit.clone()),
                    })
                    .await
                    .unwrap();
                    pump_until_gathering(&runtime, &mut dispatcher).await;
                    dispatcher.cancel_all();
                    crate::io_effects::clear(runtime.lua());
                    clear_requests(runtime.lua());
                    // The gather's file read ignores cancellation and always
                    // reports, so exactly one stale resumption is owed here;
                    // take it now, or under load it lands inside the settle
                    // below and reads as a resumed command.
                    assert!(
                        dispatcher
                            .pump_blocking(runtime.lua(), Duration::from_secs(5))
                            .unwrap(),
                        "round {round}: the cancelled gather's read still reports"
                    );
                }
                // An action stash nobody picked: the command finished and
                // only the staging remains, which the sweep must still find.
                _ => {
                    dispatch_body(&runtime, &mut dispatcher, "out = iota.lsp.code_actions(v1)");
                    let Message::Request { id: rid, .. } = recv_msg(&mut peer).await else {
                        panic!("expected the code-action request");
                    };
                    peer.send(Message::Response {
                        id: rid,
                        result: Ok(json!([
                            { "title": "do it", "edit": {"changes": {}} },
                        ])),
                    })
                    .await
                    .unwrap();
                    resolve_parked(&runtime, &mut dispatcher).await;
                    assert_eq!(staged_counts(&runtime).1, 1, "stash exists");
                    dispatcher.cancel_all();
                    crate::io_effects::clear(runtime.lua());
                    clear_requests(runtime.lua());
                }
            }
            assert_eq!(dispatcher.parked_count(), 0, "round {round}");
            assert_eq!(staged_counts(&runtime), (0, 0), "round {round}");
            assert_eq!(buffer_count(&runtime), baseline, "round {round}");
            let lua = runtime.lua();
            let state = lua.app_data_ref::<LspState>().unwrap();
            assert!(state.pending.is_empty(), "round {round}");
        }

        // Settle: the late responses must not have resumed anything, and
        // neither buffer nor disk carries any half-applied rename.
        for _ in 0..10 {
            drain(runtime.lua());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(50))
                .unwrap()
        );
        runtime.exec("assert(got == nil)").unwrap();
        assert_eq!(text_of(&runtime, id), "fn main() {}\n");
        assert_eq!(
            fs_err::read_to_string(lib.as_std_path()).unwrap(),
            "pub fn old_name() {}\n"
        );
    }

    #[test]
    fn workspace_edits_flatten_both_encodings_and_refuse_resource_ops() {
        // The `changes` map form.
        let changes = normalize_workspace_edit(&json!({"changes": {
            "file:///a.rs": [{"range": {"start": {"line": 0, "character": 1},
                                        "end": {"line": 0, "character": 2}},
                              "newText": "x"}],
            "file:///b.rs": [],
        }}))
        .unwrap();
        assert_eq!(changes.len(), 1, "empty file slots drop");
        // Resolved, since Windows adds the current drive.
        assert_eq!(changes[0].0, crate::io_effects::resolve_path("/a.rs"));
        assert_eq!(changes[0].1.len(), 1);

        // `documentChanges` wins when present; duplicate uris merge.
        let doc = normalize_workspace_edit(&json!({
            "changes": {"file:///ignored.rs": [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}}, "newText": "no"}]},
            "documentChanges": [
                {"textDocument": {"uri": "file:///a.rs", "version": 3},
                 "edits": [{"range": {"start": {"line": 1, "character": 0},
                                      "end": {"line": 1, "character": 1}},
                            "newText": "y"}]},
                {"textDocument": {"uri": "file:///a.rs", "version": 3},
                 "edits": [{"range": {"start": {"line": 2, "character": 0},
                                      "end": {"line": 2, "character": 0}},
                            "newText": "z"}]},
            ],
        }))
        .unwrap();
        assert_eq!(doc.len(), 1);
        assert_eq!(doc[0].1.len(), 2);

        // An edit with resource operations is refused whole.
        assert!(
            normalize_workspace_edit(&json!({"documentChanges": [
                {"kind": "rename", "oldUri": "file:///a.rs", "newUri": "file:///b.rs"},
            ]}))
            .is_err()
        );
    }

    #[test]
    fn normalize_text_edits_refuses_a_malformed_entry_but_admits_a_clean_batch() {
        let clean = json!([
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
             "newText": "a"},
            {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 1}},
             "newText": "b"},
        ]);
        assert_eq!(normalize_text_edits(&clean).unwrap().len(), 2);

        // One entry missing `newText` among otherwise valid ones gets the
        // whole batch refused; the readable half is not admitted.
        let mixed = json!([
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
             "newText": "a"},
            {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 1}}},
        ]);
        assert!(normalize_text_edits(&mixed).is_err());
    }

    #[test]
    fn normalize_text_edits_refuses_a_wrong_typed_container() {
        // Null and an absent key are the legitimate "no edits" cases; an
        // `edits` value that is present but not an array — here, an
        // object — is a distinct defect and must not be treated as empty.
        let err = normalize_workspace_edit(&json!({"documentChanges": [
            {"textDocument": {"uri": "file:///a.rs"}, "edits": {"not": "an array"}},
        ]}))
        .err()
        .unwrap();
        assert!(err.contains("is not an array"), "{err}");
    }

    #[test]
    fn normalize_text_edits_pins_the_missing_field_message() {
        let missing_new_text = json!([
            {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}},
        ]);
        assert_eq!(
            normalize_text_edits(&missing_new_text).err().unwrap(),
            "an edit is missing its range or newText, so the edit set was rejected"
        );
    }

    #[test]
    fn normalize_text_edits_pins_the_bad_number_message() {
        for line in [json!(-1), json!(1.5), json!("0")] {
            let edit = json!([
                {"range": {"start": {"line": line, "character": 0},
                           "end": {"line": 0, "character": 1}},
                 "newText": "a"},
            ]);
            assert_eq!(
                normalize_text_edits(&edit).err().unwrap(),
                "an edit's line or character is not a non-negative integer, \
                 so the edit set was rejected",
                "line = {line}"
            );
        }
    }

    #[test]
    fn workspace_edits_refuse_a_malformed_edit_in_either_encoding() {
        // No `end` in the range.
        let bad_edit = json!({"range": {"start": {"line": 0, "character": 0}}, "newText": "x"});
        assert!(
            normalize_workspace_edit(&json!({"changes": {"file:///a.rs": [bad_edit.clone()]}}))
                .is_err()
        );
        assert!(
            normalize_workspace_edit(&json!({"documentChanges": [
                {"textDocument": {"uri": "file:///a.rs"}, "edits": [bad_edit]},
            ]}))
            .is_err()
        );
    }

    #[test]
    fn converted_edits_validate_order_and_overlap() {
        let buffer = Buffer::from("hello world\n");
        let edit = |s: (u64, u64), e: (u64, u64), t: &str| WireEdit {
            start: s,
            end: e,
            text: t.to_owned(),
        };
        // Overlapping ranges are refused.
        assert!(
            convert_file_edits(
                &buffer,
                &[edit((0, 0), (0, 5), "a"), edit((0, 3), (0, 8), "b"),],
                false,
            )
            .is_err()
        );
        // An inverted range is refused.
        assert!(convert_file_edits(&buffer, &[edit((0, 5), (0, 2), "a")], false).is_err());
        // Touching ranges and same-position inserts pass, sorted ascending
        // with array order preserved on ties.
        let ok = convert_file_edits(
            &buffer,
            &[
                edit((0, 5), (0, 5), "B"),
                edit((0, 0), (0, 5), "A"),
                edit((0, 5), (0, 5), "C"),
            ],
            false,
        )
        .unwrap();
        assert_eq!(
            ok.iter()
                .map(|(s, e, t)| (*s, *e, t.as_str()))
                .collect::<Vec<_>>(),
            vec![(0, 5, "A"), (5, 5, "B"), (5, 5, "C")]
        );
    }

    // ── The measure_lsp harness ──────────────────────────────────────

    /// The main-thread cost of the LSP paths, as numbers (in the style of
    /// `measure_highlight_phases`/`measure_search`). The scripted peer answers
    /// instantly, so nothing here includes server think time. Gate (a)'s
    /// realistic composed form (full keystroke round trip, syntax +
    /// rust-analyzer attached) is the debug client's `:bench`; this pins the
    /// LSP increment in isolation. Run:
    /// `cargo test -p iota-lua --release measure_lsp -- --ignored --nocapture`
    #[allow(clippy::print_stdout)]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn measure_lsp() {
        let unit = r#"
/// Frobnicates the widget registry against the damage plan.
pub fn frobnicate(registry: &mut Registry, plan: &DamagePlan) -> Result<Vec<Span>, Error> {
    let mut spans = Vec::with_capacity(plan.len());
    for (line, entry) in plan.iter().enumerate() {
        match entry.kind {
            Kind::Insert { at, ref text } => {
                registry.apply(at, text)?;
                spans.push(Span { line, from: at, to: at + text.len() });
            }
            Kind::Delete { range } => registry.remove(range.clone()),
        }
    }
    Ok(spans)
}
"#;
        let mut source = String::new();
        while source.len() < 200 * 1024 {
            source.push_str(unit);
        }
        let total_lines = source.lines().count() as u64;

        let (runtime, mut dispatcher, spawns) = setup(Duration::from_secs(60));
        let (_dir, root) = project_dir();
        register_rust_analyzer(&runtime);
        let path = root.join("src").join("main.rs");
        let id = open_rust_buffer_with(&runtime, &path, "b1", &source);
        let mut spawn = spawns.try_recv().expect("ensure should spawn a server");
        answer_initialize_with(&mut spawn.peer, full_caps()).await;
        drain_until_ready(&runtime).await;
        let mut peer = spawn.peer;
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected initialized");
        };
        assert_eq!(method, "initialized");
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected didOpen");
        };
        assert_eq!(method, "textDocument/didOpen");
        open_view(&runtime, id, "v1");

        let p50 = |v: &mut Vec<u128>| {
            v.sort_unstable();
            v[v.len() / 2]
        };

        // Gate (a): the per-keystroke sync hot path. Each iteration edits,
        // then times the three main-thread costs a keystroke can incur:
        // the arming sweep (dirty flag + deadline + timer job), the
        // no-op sweep every later keystroke pays, and the flush
        // (clone_box snapshot + writer-queue send; serialization happens on
        // the writer task).
        let offset = source.len() / 2;
        let (mut arm_us, mut noop_us, mut flush_us) = (Vec::new(), Vec::new(), Vec::new());
        for i in 0..200u32 {
            {
                let lua = runtime.lua();
                let mut editor = lua.app_data_mut::<Editor>().unwrap();
                let buffer = editor.buffer_mut(id).unwrap();
                if i % 2 == 0 {
                    buffer.insert(offset, "x").unwrap();
                } else {
                    buffer.delete(offset, offset + 1).unwrap();
                }
            }
            let t = std::time::Instant::now();
            note_edits(runtime.lua());
            arm_us.push(t.elapsed().as_micros());
            let t = std::time::Instant::now();
            note_edits(runtime.lua());
            noop_us.push(t.elapsed().as_micros());
            let t = std::time::Instant::now();
            flush_before_request(runtime.lua(), id);
            flush_us.push(t.elapsed().as_micros());
            let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
                panic!("expected didChange");
            };
            assert_eq!(method, "textDocument/didChange");
        }
        println!(
            "gate (a) sync hot path, {} KiB buffer: arm p50={}us  noop-sweep p50={}us  flush p50={}us  [budget ≤1ms]",
            source.len() / 1024,
            p50(&mut arm_us),
            p50(&mut noop_us),
            p50(&mut flush_us),
        );

        // Gate (b): doorbell → painted diagnostics. `install` is the
        // drain that lands the publish (gate + parse + mark free/mint +
        // Lua style resolution + hook); `paint` is the 40-line viewport
        // through the line_spans → merge_spans render path. From the
        // second iteration on, each install also frees the previous
        // set's marks, which is the steady state a chatty server produces.
        let uri = file_uri(&path);
        let viewport: Vec<usize> = (0..40).collect();
        // 5000 is DIAGNOSTIC_CAP, the worst install the cap permits.
        for count in [100u64, 1000, 5000] {
            let diags: Vec<Value> = (0..count)
                .map(|i| {
                    json!({
                        "range": {
                            "start": { "line": i * total_lines / count, "character": 0 },
                            "end": { "line": i * total_lines / count, "character": 4 },
                        },
                        "severity": if i % 3 == 0 { 1 } else { 2 },
                        "message": format!("diagnostic {i}"),
                    })
                })
                .collect();
            let payload = Value::Array(diags);
            let version = version_i32(buffer_version(&runtime, id));
            let (mut install_us, mut paint_us) = (Vec::new(), Vec::new());
            let mut painted_lines = 0;
            for _ in 0..50 {
                peer.send(publish_msg(&uri, version, payload.clone()))
                    .await
                    .unwrap();
                loop {
                    let t = std::time::Instant::now();
                    let repainted = drain(runtime.lua());
                    if !repainted.is_empty() {
                        install_us.push(t.elapsed().as_micros());
                        break;
                    }
                    tokio::time::sleep(Duration::from_micros(200)).await;
                }
                let t = std::time::Instant::now();
                let spans = crate::highlight::line_spans(runtime.lua(), id, &viewport);
                let merged = {
                    let lua = runtime.lua();
                    let editor = lua.app_data_ref::<Editor>().unwrap();
                    let buffer = editor.buffer(id).unwrap();
                    diagnostics::merge_spans(lua, buffer, id, spans, &viewport)
                };
                paint_us.push(t.elapsed().as_micros());
                painted_lines = merged.map(|m| m.len()).unwrap_or(0);
            }
            println!(
                "gate (b) doorbell→painted, {count} diagnostics: install p50={}us  paint p50={}us ({painted_lines} viewport lines carry spans)  [budget ≤1 frame]",
                p50(&mut install_us),
                p50(&mut paint_us),
            );
        }

        // Gate (c): the request round trip's main-thread parts. `send`
        // is the dispatch segment (Lua entry, barrier no-op, position
        // encode on the large rope, params, writer-queue send, park);
        // `stage` is the drain that lands the response and fires the
        // waiter; `resume` is the resumed segment (take + normalize +
        // the command's tail). The gap between them is server time.
        runtime
            .exec(&format!(
                "v1:set_selections({{ {{ anchor = {mid}, head = {mid} }} }})\n\
                 iota.command.define('m-hover', function() got = {{ iota.lsp.hover(v1) }} end)",
                mid = offset
            ))
            .unwrap();
        let (mut send_us, mut stage_us, mut resume_us) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..100 {
            let t = std::time::Instant::now();
            dispatcher.dispatch(runtime.lua(), "m-hover").unwrap();
            send_us.push(t.elapsed().as_micros());
            let Message::Request {
                id: rid, method, ..
            } = recv_msg(&mut peer).await
            else {
                panic!("expected the hover request");
            };
            assert_eq!(method, "textDocument/hover");
            peer.send(Message::Response {
                id: rid,
                result: Ok(json!({ "contents": "measured" })),
            })
            .await
            .unwrap();
            loop {
                let t = std::time::Instant::now();
                drain(runtime.lua());
                let staged = {
                    let lua = runtime.lua();
                    let state = lua.app_data_ref::<LspState>().unwrap();
                    state.pending.values().any(|p| p.response.is_some())
                };
                if staged {
                    stage_us.push(t.elapsed().as_micros());
                    break;
                }
                tokio::time::sleep(Duration::from_micros(200)).await;
            }
            let t = std::time::Instant::now();
            dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(50))
                .unwrap();
            assert_eq!(dispatcher.parked_count(), 0);
            resume_us.push(t.elapsed().as_micros());
        }
        println!(
            "gate (c) hover round trip, main-thread halves: send p50={}us  stage p50={}us  resume p50={}us  [budget µs-class]",
            p50(&mut send_us),
            p50(&mut stage_us),
            p50(&mut resume_us),
        );
    }

    // ── The completion source (docs/completion.org) ──────────────────

    #[test]
    fn snippet_stripper_handles_the_cp8_grammar() {
        let strip = |s: &str| strip_snippet(s);
        assert_eq!(strip("plain"), ("plain".to_owned(), None));
        assert_eq!(strip("foo($1)$0"), ("foo()".to_owned(), Some(5)));
        assert_eq!(strip("foo($0)"), ("foo()".to_owned(), Some(4)));
        assert_eq!(strip("${1:body}"), ("body".to_owned(), None));
        assert_eq!(strip("${1:a${2:b}c}"), ("abc".to_owned(), None));
        assert_eq!(strip("${0}x"), ("x".to_owned(), Some(0)));
        assert_eq!(strip("${1|one,two|}"), ("one".to_owned(), None));
        assert_eq!(strip("\\$1"), ("$1".to_owned(), None));
        // Variables and malformed forms pass through literally: the
        // stripper is tolerant, never lossy beyond the tab-stop grammar.
        assert_eq!(strip("${VAR}"), ("${VAR}".to_owned(), None));
        assert_eq!(strip("$name"), ("$name".to_owned(), None));
        assert_eq!(strip("${1:unclosed"), ("${1:unclosed".to_owned(), None));
        assert_eq!(strip("a$0b$0"), ("ab".to_owned(), Some(1)));
    }

    fn view_id_of(runtime: &LuaRuntime, name: &str) -> iota_core::view::ViewId {
        let lua = runtime.lua();
        let handle = lua
            .globals()
            .get::<mlua::UserDataRef<crate::view::ViewHandle>>(name)
            .unwrap();
        handle.view_id()
    }

    fn panel_labels(runtime: &LuaRuntime, name: &str) -> Vec<String> {
        let view = view_id_of(runtime, name);
        crate::completion::panel(runtime.lua(), view)
            .map(|data| {
                data.rows
                    .iter()
                    .map(|row| row.iter().map(|(text, _)| text.as_str()).collect())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Put a "se" word prefix under the caret of a fresh view `v1`.
    fn seed_prefix(runtime: &LuaRuntime, id: BufferId) {
        seed_line(runtime, id, "se", 2);
    }

    /// Prepend `text` and open `v1` with its caret at byte `caret`. This is
    /// [`seed_prefix`] for a scripted line of the test's own.
    fn seed_line(runtime: &LuaRuntime, id: BufferId, text: &str, caret: usize) {
        edit_buffer(runtime, id, text);
        open_view(runtime, id, "v1");
        runtime
            .exec(&format!(
                "v1:set_selections({{ {{ anchor = {caret}, head = {caret} }} }})"
            ))
            .unwrap();
    }

    /// Narrow the session to the LSP source alone, so a scripted item is
    /// the only candidate and does not compete in ranking with buffer words
    /// the seed line happens to contain.
    fn lsp_only_sources(runtime: &LuaRuntime) {
        runtime
            .exec(
                r#"
                local only = {}
                for _, s in ipairs(iota.completion.__sources) do
                  if s.name == "lsp" then only[#only + 1] = s end
                end
                iota.completion.__sources = only
                "#,
            )
            .unwrap();
    }

    /// Trigger completion on `v1` and run the trigger sequence up to the wire:
    /// the trigger returns synchronously (sync sources opened the panel this
    /// segment), the spawn drain parks the gather trampoline on the
    /// already-sent request, and the peer sees the barrier's flush then the
    /// completion request. Returns the request id to answer.
    async fn completion_request(
        runtime: &LuaRuntime,
        dispatcher: &mut Dispatcher,
        peer: &mut ScriptedPeer,
    ) -> RequestId {
        dispatch_probe(runtime, dispatcher, "opened = iota.completion.trigger(v1)");
        runtime.exec("assert(opened == true)").unwrap();
        assert_eq!(
            dispatcher.parked_count(),
            0,
            "the trigger itself never parks"
        );
        dispatcher.drain_spawns(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 1, "the gather trampoline parked");
        let Message::Notification { method, .. } = recv_msg(peer).await else {
            panic!("expected the barrier didChange");
        };
        assert_eq!(method, "textDocument/didChange");
        let Message::Request { id, method, params } = recv_msg(peer).await else {
            panic!("expected the completion request");
        };
        assert_eq!(method, "textDocument/completion");
        assert_eq!(params["position"]["line"], 0);
        id
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn completion_batch_lands_against_the_moved_prefix() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_prefix(&runtime, id);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;

        // The user keeps typing while the request is in flight: "se" →
        // "sea".
        runtime.exec("v1:insert('a')").unwrap();
        crate::completion::sweep(runtime.lua(), None);
        runtime.exec("assert(iota.completion.active(v1))").unwrap();

        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{ "label": "seat" }, { "label": "zzz_unrelated" }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        // The mark-anchored design filters the batch against the
        // *current* prefix, not the one it was asked at.
        let labels = panel_labels(&runtime, "v1");
        assert!(labels.iter().any(|l| l.contains("seat")), "{labels:?}");
        assert!(
            !labels.iter().any(|l| l.contains("zzz_unrelated")),
            "{labels:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn is_incomplete_arms_a_requery_on_the_next_prefix_change() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_prefix(&runtime, id);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({ "isIncomplete": true, "items": [{ "label": "seed_one" }] })),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        assert!(
            panel_labels(&runtime, "v1")
                .iter()
                .any(|l| l.contains("seed_one"))
        );

        // Local re-filtering is not enough once the prefix has moved:
        // the sweep consults the source again, with no debounce.
        runtime.exec("v1:insert('e')").unwrap();
        crate::completion::sweep(runtime.lua(), None);
        dispatcher.drain_spawns(runtime.lua());
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected the requery's didChange");
        };
        assert_eq!(method, "textDocument/didChange");
        let Message::Request {
            id: rid2,
            method,
            params,
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the second completion request");
        };
        assert_eq!(method, "textDocument/completion");
        assert_eq!(params["position"]["character"], 3);
        peer.send(Message::Response {
            id: rid2,
            result: Ok(json!({ "isIncomplete": false, "items": [{ "label": "seen_two" }] })),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        // The re-query *replaced* the source's batch, so there are no stale
        // duplicates.
        let labels = panel_labels(&runtime, "v1");
        assert!(labels.iter().any(|l| l.contains("seen_two")), "{labels:?}");
        assert!(!labels.iter().any(|l| l.contains("seed_one")), "{labels:?}");

        // A complete batch disarms the consult: further typing re-filters
        // locally, with no request.
        runtime.exec("v1:insert('n')").unwrap();
        crate::completion::sweep(runtime.lua(), None);
        dispatcher.drain_spawns(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 0);
        expect_silence(&mut peer).await;
    }

    /// Narrow the session to the lsp source plus a synchronous priority-0
    /// source that serves `count` words built from `stem`. This reproduces the
    /// admission case: a cheap local source fills the store before the ranked
    /// source gathered alongside it returns.
    fn flood_and_lsp_sources(runtime: &LuaRuntime, stem: &str, count: usize) {
        lsp_only_sources(runtime);
        runtime
            .exec(&format!(
                r#"
                local flood = {{}}
                for i = 1, {count} do
                  flood[i] = string.format("{stem}%05d", i)
                end
                iota.completion.register{{
                  name = "flood",
                  complete = function() return flood end,
                }}
                "#
            ))
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_word_store_still_admits_the_lsp_batch() {
        use iota_core::completion::CANDIDATE_CAP;

        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_prefix(&runtime, id);
        flood_and_lsp_sources(&runtime, "sequence", CANDIDATE_CAP);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        let total: usize = runtime
            .lua()
            .load("return iota.completion.__total(v1)")
            .eval()
            .unwrap();
        assert_eq!(total, CANDIDATE_CAP, "the flood filled the store");

        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{ "label": "seated_completion" }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        // The store was full of priority-0 words when the priority-5 batch
        // landed: admission by arrival order alone would reject the one item
        // the user is waiting for.
        let total: usize = runtime
            .lua()
            .load("return iota.completion.__total(v1)")
            .eval()
            .unwrap();
        assert_eq!(total, CANDIDATE_CAP);
        // The word evicted to make room is gone, and the footer says so.
        let labels = panel_labels(&runtime, "v1");
        assert_eq!(
            labels.last().map(String::as_str),
            Some("(clipped)"),
            "{labels:?}"
        );

        // "se" matches both sources; "sea" matches only the served item.
        runtime.exec("v1:insert('a')").unwrap();
        crate::completion::sweep(runtime.lua(), None);
        let labels = panel_labels(&runtime, "v1");
        assert!(
            labels.iter().any(|l| l.contains("seated_completion")),
            "{labels:?}"
        );
    }

    /// The store's candidate count for `v1`'s session.
    fn store_total(runtime: &LuaRuntime) -> usize {
        runtime
            .lua()
            .load("return iota.completion.__total(v1)")
            .eval()
            .unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_oversized_completion_response_is_capped_before_conversion() {
        use iota_core::completion::CANDIDATE_CAP;

        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_prefix(&runtime, id);
        lsp_only_sources(&runtime);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        // A server under no obligation to bound its answer.
        let items: Vec<Value> = (0..CANDIDATE_CAP + 100)
            .map(|i| json!({ "label": format!("se{i:06}") }))
            .collect();
        peer.send(Message::Response {
            id: rid,
            result: Ok(Value::Array(items)),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        assert_eq!(store_total(&runtime), CANDIDATE_CAP);
        let labels = panel_labels(&runtime, "v1");
        assert_eq!(
            labels.last().map(String::as_str),
            Some("(clipped)"),
            "{labels:?}"
        );
        let lua = runtime.lua();
        let state = lua.app_data_ref::<LspState>().unwrap();
        let batch = state.completion_batches.values().next().unwrap();
        // The surplus never became rows, and the stash holds exactly the
        // vector the rows index into, which is a prefix of the response,
        // because `data_item` is a position in it.
        assert_eq!(batch.items.len(), CANDIDATE_CAP);
        assert_eq!(batch.items[0]["label"], "se000000");
        assert_eq!(
            batch.items[CANDIDATE_CAP - 1]["label"],
            format!("se{:06}", CANDIDATE_CAP - 1)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dead_session_never_converts_its_completion_response() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_prefix(&runtime, id);
        lsp_only_sources(&runtime);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        // The user gives up while the request is in flight.
        runtime.exec("iota.completion.dismiss(v1)").unwrap();
        // `completion_rows` mints a batch token from this counter before it
        // builds a single row, so the counter is how the test observes "the
        // response was normalized". The stash cannot show it: it is
        // discarded either way, one seam further along, and that wasted work
        // is what gets skipped.
        let mint_before = {
            let lua = runtime.lua();
            let state = lua.app_data_ref::<LspState>().unwrap();
            state.next_request
        };
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([
                { "label": "seated" }, { "label": "second" }, { "label": "select" }
            ])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        runtime
            .exec("assert(not iota.completion.active(v1))")
            .unwrap();
        assert!(panel_labels(&runtime, "v1").is_empty());
        // Nothing was normalized: no rows, no batch token, and therefore
        // no stash for an accept that will never happen.
        let lua = runtime.lua();
        let state = lua.app_data_ref::<LspState>().unwrap();
        assert_eq!(state.next_request, mint_before);
        assert!(state.completion_batches.is_empty());
        assert!(state.pending.is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_isincomplete_requery_does_not_starve_on_a_full_store() {
        use iota_core::completion::CANDIDATE_CAP;

        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_prefix(&runtime, id);
        // The flood words never match the prefix, so the panel shows the
        // served items alone while the store stays full underneath.
        flood_and_lsp_sources(&runtime, "sxxx", CANDIDATE_CAP);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        assert_eq!(store_total(&runtime), CANDIDATE_CAP);
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({ "isIncomplete": true, "items": [{ "label": "seed_one" }] })),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        let labels = panel_labels(&runtime, "v1");
        assert!(labels.iter().any(|l| l.contains("seed_one")), "{labels:?}");

        // The re-query serves more than the batch it replaces, so room for
        // the surplus has to come from evicting flood words.
        runtime.exec("v1:insert('e')").unwrap();
        crate::completion::sweep(runtime.lua(), None);
        dispatcher.drain_spawns(runtime.lua());
        let rid2 = loop {
            match recv_msg(&mut peer).await {
                Message::Notification { method, .. } => {
                    assert_eq!(method, "textDocument/didChange");
                }
                Message::Request { id, method, .. } => {
                    assert_eq!(method, "textDocument/completion");
                    break id;
                }
                other => panic!("unexpected {other:?}"),
            }
        };
        peer.send(Message::Response {
            id: rid2,
            result: Ok(json!({
                "isIncomplete": false,
                "items": [{ "label": "seen_two" }, { "label": "seen_three" }]
            })),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        let labels = panel_labels(&runtime, "v1");
        assert!(labels.iter().any(|l| l.contains("seen_two")), "{labels:?}");
        assert!(
            labels.iter().any(|l| l.contains("seen_three")),
            "{labels:?}"
        );
        assert!(!labels.iter().any(|l| l.contains("seed_one")), "{labels:?}");
        assert_eq!(store_total(&runtime), CANDIDATE_CAP);
    }

    /// One `additionalTextEdits` entry in wire shape.
    fn extra(from: (u64, u64), to: (u64, u64), text: &str) -> Value {
        json!({
            "range": { "start": { "line": from.0, "character": from.1 },
                       "end": { "line": to.0, "character": to.1 } },
            "newText": text,
        })
    }

    /// Capture `iota.message` so a refusal can be asserted on rather than
    /// inferred from the text not changing.
    fn capture_messages(runtime: &LuaRuntime) {
        runtime
            .exec("messages = {}; iota.message = function(m) messages[#messages + 1] = m end")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn accept_applies_eager_additional_text_edits_in_the_same_segment() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        // The seed's own line, and the extra lands *after* the completed
        // word: an extra at offset 0 is the one position where reading it
        // in the wrong coordinates happens to be harmless.
        seed_line(&runtime, id, "se xx\n", 2);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": "sequence",
                "additionalTextEdits": [extra((0, 3), (0, 5), "yy")],
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        // Eager extras need no round trip: the accept applies them in its
        // own segment and never parks.
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        assert_eq!(dispatcher.parked_count(), 0);
        runtime
            .exec(r#"assert(b1:text() == "sequence yy\nfn main() {}\n", b1:text())"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn eager_extras_land_right_of_the_prefix_in_request_coordinates() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        // "fo xx" with the caret after "fo". The extra names bytes 3..5 —
        // "xx" — in the text the server was asked about. Read against the
        // post-insert text instead, those same columns sit inside "format".
        seed_line(&runtime, id, "fo xx\n", 2);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": "format",
                "additionalTextEdits": [extra((0, 3), (0, 5), "yy")],
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
            .exec(r#"assert(b1:text() == "format yy\nfn main() {}\n", b1:text())"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn eager_extras_span_both_sides_of_the_prefix_and_undo_as_one_node() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        // "aa fo bb": one extra before the prefix, one after, and an
        // import-shaped insert that adds a line above them both.
        seed_line(&runtime, id, "aa fo bb\n", 5);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": "format",
                "additionalTextEdits": [
                    extra((0, 6), (0, 8), "BB"),
                    extra((0, 0), (0, 2), "AA"),
                    extra((0, 0), (0, 0), "use q;\n"),
                ],
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
            .exec(r#"assert(b1:text() == "use q;\nAA format BB\nfn main() {}\n", b1:text())"#)
            .unwrap();
        // The extras ran inside the accept's undo hold, so one undo reverts
        // all of it, not only the insert.
        runtime.exec("v1:undo()").unwrap();
        runtime
            .exec(r#"assert(b1:text() == "aa fo bb\nfn main() {}\n", b1:text())"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn eager_extras_remap_across_typed_ahead_and_refuse_anything_else() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_line(&runtime, id, "fo xx\n", 2);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        // The user types on while the request is in flight: "fo" → "foo".
        // That is an insertion at the caret, so the extra's "xx" moved one
        // byte right and the guard can tell that exactly.
        runtime.exec("v1:insert('o')").unwrap();
        crate::completion::sweep(runtime.lua(), None);
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": "foobar",
                "additionalTextEdits": [extra((0, 3), (0, 5), "yy")],
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
            .exec(r#"assert(b1:text() == "foobar yy\nfn main() {}\n", b1:text())"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_the_guard_cannot_explain_refuses_the_extras_not_the_accept() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_line(&runtime, id, "fo xx\n", 2);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": "format",
                "additionalTextEdits": [extra((0, 3), (0, 5), "yy")],
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        // An edit past the caret: the session survives it (the sweep only
        // watches the anchor..head span) but the extras' coordinates no
        // longer describe this buffer, and no delta explains the growth.
        capture_messages(&runtime);
        runtime.exec("b1:insert(5, 'Z')").unwrap();
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
            .exec(r#"assert(b1:text() == "format xxZ\nfn main() {}\n", b1:text())"#)
            .unwrap();
        runtime
            .exec(
                r#"
                assert(#messages == 1, tostring(#messages))
                assert(messages[1]:find("rerun", 1, true), messages[1])
                "#,
            )
            .unwrap();
    }

    /// Seed "foxx yy" with the caret after "fo" and answer with one eager
    /// extra over `columns`, then move the caret to the end of "foxx"
    /// without touching the text. The prefix, and with it the span the
    /// accept replaces, grows over "xx" while the buffer version stays the
    /// same, which is the one case the delta guard cannot see.
    async fn accept_after_the_caret_walked_over(columns: (u64, u64)) -> LuaRuntime {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        lsp_only_sources(&runtime);
        seed_line(&runtime, id, "foxx yy\n", 2);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": "foxxbar",
                "additionalTextEdits": [extra((0, columns.0), (0, columns.1), "ZZ")],
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        capture_messages(&runtime);
        runtime
            .exec("v1:set_selections({ { anchor = 4, head = 4 } })")
            .unwrap();
        crate::completion::sweep(runtime.lua(), None);
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_caret_that_walked_over_an_extra_refuses_the_set() {
        // The extra names "xx", which the accept is now about to replace
        // itself: applying both would write two edits into one span.
        let runtime = accept_after_the_caret_walked_over((2, 4)).await;
        runtime
            .exec(r#"assert(b1:text() == "foxxbar yy\nfn main() {}\n", b1:text())"#)
            .unwrap();
        runtime
            .exec(
                r#"
                assert(#messages == 1, tostring(#messages))
                assert(messages[1]:find("rerun", 1, true), messages[1])
                "#,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_caret_that_walked_clear_of_the_extras_still_applies_them() {
        // The same caret move with an extra over "yy": it is still clear of
        // the replaced span, so it passes the re-check and the auto-import
        // lands.
        let runtime = accept_after_the_caret_walked_over((5, 7)).await;
        runtime
            .exec(r#"assert(b1:text() == "foxxbar ZZ\nfn main() {}\n", b1:text())"#)
            .unwrap();
        runtime.exec("assert(#messages == 0, messages[1])").unwrap();
    }

    /// Answer the "fo xx" seed with one eager extra over `columns`, then
    /// type one byte on before accepting. The typed byte grows the prefix,
    /// and with it the span the accept replaces, to the right. The delta
    /// remap deliberately leaves an offset *at* the request head where it
    /// is.
    async fn accept_after_typing_one_byte_on(columns: (u64, u64), text: &str) -> LuaRuntime {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        lsp_only_sources(&runtime);
        seed_line(&runtime, id, "fo xx\n", 2);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": "format",
                "additionalTextEdits": [extra((0, columns.0), (0, columns.1), text)],
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        capture_messages(&runtime);
        runtime.exec("v1:insert('r')").unwrap();
        crate::completion::sweep(runtime.lua(), None);
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn typed_ahead_that_grows_the_span_over_an_extra_refuses_the_set() {
        // A zero-width insert exactly at the request head. The item has no
        // `textEdit`, so at response time the span ended at that head and
        // the edit sat just clear of it; the typed byte moves the head
        // right while the edit (at the head, so unshifted) stays put, and
        // it is now inside the bytes the accept is about to replace.
        let runtime = accept_after_typing_one_byte_on((2, 2), "!").await;
        runtime
            .exec(r#"assert(b1:text() == "format xx\nfn main() {}\n", b1:text())"#)
            .unwrap();
        runtime
            .exec(
                r#"
                assert(#messages == 1, tostring(#messages))
                assert(messages[1]:find("rerun", 1, true), messages[1])
                "#,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn typed_ahead_leaves_an_extra_past_the_span_alone() {
        // The same typed byte against an extra over the second "x", which
        // the grown span still does not reach: the re-check runs on the
        // remapped offsets, so shifting past the caret is not by itself a
        // collision and the auto-import lands.
        let runtime = accept_after_typing_one_byte_on((4, 5), "y").await;
        runtime
            .exec(r#"assert(b1:text() == "format xy\nfn main() {}\n", b1:text())"#)
            .unwrap();
        runtime.exec("assert(#messages == 0, messages[1])").unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unreadable_eager_edit_refuses_the_whole_set() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        lsp_only_sources(&runtime);
        seed_line(&runtime, id, "fo xx\n", 2);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        // One good edit and one with no range end. The readable edit alone
        // must not land, since that would leave half an auto-import.
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": "format",
                "data": { "id": 7 },
                "additionalTextEdits": [
                    extra((0, 3), (0, 5), "yy"),
                    { "range": { "start": { "line": 0, "character": 0 } },
                      "newText": "use q;\n" },
                ],
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        capture_messages(&runtime);
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
            .exec(r#"assert(b1:text() == "format xx\nfn main() {}\n", b1:text())"#)
            .unwrap();
        // A refused set is reported once, and does not lead to a resolve
        // round trip for edits already known bad, even though the item has
        // `data`.
        assert_eq!(dispatcher.parked_count(), 0);
        runtime
            .exec(
                r#"
                assert(#messages == 1, tostring(#messages))
                assert(messages[1]:find("^completion: "), messages[1])
                assert(messages[1]:find("rejected", 1, true), messages[1])
                assert(messages[1]:find("only the completion was inserted", 1, true), messages[1])
                "#,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn eager_extras_convert_utf16_columns_at_unicode_positions() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        // Spec-default UTF-16 (the `positions_encode_per_the_negotiated_
        // encoding` setup): "αβ" is two units for four bytes, so columns
        // 6..8 name "γδ" — bytes 8..12 — and nothing else.
        seed_line(&runtime, id, "αβ fo γδ\n", 7);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": "format",
                "additionalTextEdits": [extra((0, 6), (0, 8), "ΓΔ")],
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
            .exec(r#"assert(b1:text() == "αβ format ΓΔ\nfn main() {}\n", b1:text())"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resolve_applies_the_auto_import_when_the_buffer_held_still() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_line(&runtime, id, "se xx\n", 2);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{ "label": "sequence", "data": { "id": 7 } }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        // The accept applies its main edit synchronously, then the tail
        // parks on completionItem/resolve.
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        assert_eq!(dispatcher.parked_count(), 1);
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected the accept's didChange");
        };
        assert_eq!(method, "textDocument/didChange");
        let Message::Request {
            id: rid,
            method,
            params,
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the resolve request");
        };
        assert_eq!(method, "completionItem/resolve");
        assert_eq!(params["label"], "sequence");
        // The resolve went out *after* the main insert and re-flushed, so
        // its guard — and its coordinates — are the post-insert document:
        // columns 9..11 are the "xx" that the insert pushed right, and
        // would be past the end of the line the request was made against.
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({
                "label": "sequence",
                "additionalTextEdits": [
                    extra((0, 0), (0, 0), "use q;\n"),
                    extra((0, 9), (0, 11), "yy"),
                ],
            })),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime
            .exec(r#"assert(b1:text() == "use q;\nsequence yy\nfn main() {}\n", b1:text())"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_malformed_resolve_edit_keeps_the_main_edit_and_reports() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_line(&runtime, id, "se xx\n", 2);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{ "label": "sequence", "data": { "id": 7 } }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        capture_messages(&runtime);
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        assert_eq!(dispatcher.parked_count(), 1);
        let Message::Notification { .. } = recv_msg(&mut peer).await else {
            panic!("expected the accept's didChange");
        };
        let Message::Request {
            id: rid, method, ..
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the resolve request");
        };
        assert_eq!(method, "completionItem/resolve");
        // No `newText`: the resolved extras are refused whole, as an eager
        // set would be, and the main insertion, already applied, is the only
        // edit that stands.
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({
                "label": "sequence",
                "additionalTextEdits": [{
                    "range": { "start": { "line": 0, "character": 0 },
                               "end": { "line": 0, "character": 0 } },
                }],
            })),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime
            .exec(r#"assert(b1:text() == "sequence xx\nfn main() {}\n", b1:text())"#)
            .unwrap();
        runtime
            .exec(
                r#"
                assert(#messages == 1, tostring(#messages))
                assert(messages[1]:find("^lsp: "), messages[1])
                assert(messages[1]:find("rejected", 1, true), messages[1])
                "#,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stale_resolve_drops_the_extras_and_keeps_the_main_edit() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_prefix(&runtime, id);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{ "label": "sequence", "data": { "id": 7 } }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;

        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        assert_eq!(dispatcher.parked_count(), 1);
        let Message::Notification { .. } = recv_msg(&mut peer).await else {
            panic!("expected the accept's didChange");
        };
        let Message::Request {
            id: rid, method, ..
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the resolve request");
        };
        assert_eq!(method, "completionItem/resolve");

        // The buffer moves during the round trip: the single-buffer guard
        // drops the extras whole, so none is applied in part.
        edit_buffer(&runtime, id, "X");
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({
                "additionalTextEdits": [{
                    "range": { "start": { "line": 0, "character": 0 },
                               "end": { "line": 0, "character": 0 } },
                    "newText": "use q;\n",
                }],
            })),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        runtime
            .exec(r#"assert(b1:text() == "Xsequencefn main() {}\n", b1:text())"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_for_a_replaced_session_is_dropped_by_generation() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_prefix(&runtime, id);
        let rid1 = completion_request(&runtime, &mut dispatcher, &mut peer).await;

        // A re-trigger replaces the session while the first gather is still
        // parked: its eventual batch presents a dead generation.
        dispatch_probe(&runtime, &mut dispatcher, "iota.completion.trigger(v1)");
        dispatcher.drain_spawns(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 2);
        let Message::Request {
            id: rid2, method, ..
        } = recv_msg(&mut peer).await
        else {
            panic!("expected the second completion request");
        };
        assert_eq!(method, "textDocument/completion");

        peer.send(Message::Response {
            id: rid1,
            result: Ok(json!([{ "label": "seq_stale" }])),
        })
        .await
        .unwrap();
        for _ in 0..400 {
            drain(runtime.lua());
            let _ = dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(5))
                .unwrap();
            if dispatcher.parked_count() == 1 {
                break;
            }
        }
        assert_eq!(dispatcher.parked_count(), 1);
        let labels = panel_labels(&runtime, "v1");
        assert!(
            !labels.iter().any(|l| l.contains("seq_stale")),
            "{labels:?}"
        );

        peer.send(Message::Response {
            id: rid2,
            result: Ok(json!([{ "label": "seq_fresh" }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        let labels = panel_labels(&runtime, "v1");
        assert!(labels.iter().any(|l| l.contains("seq_fresh")), "{labels:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_mid_park_evicts_the_request_and_sends_cancel() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_prefix(&runtime, id);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;

        // The C-g sweep, in its order: parked commands die, then the
        // registries evict, and the in-flight id gets a best-effort cancel.
        dispatcher.cancel_all();
        Dispatcher::clear_spawns(runtime.lua());
        clear_requests(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 0);
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected $/cancelRequest");
        };
        assert_eq!(method, "$/cancelRequest");

        // A response racing past the sweep resolves nothing: the sync
        // batch (two buffer words) is all the store ever holds.
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{ "label": "seq_late" }])),
        })
        .await
        .unwrap();
        for _ in 0..20 {
            drain(runtime.lua());
            let _ = dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(2))
                .unwrap();
        }
        runtime
            .exec("assert(iota.completion.__total(v1) == 2, tostring(iota.completion.__total(v1)))")
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_text_edit_starting_before_the_anchor_extends_the_accept() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        // "x.se": the anchor sits after the "." (not a word char); the
        // server's textEdit replaces from the dot. Own line, so the seed
        // does not concatenate into a buffer word that outranks the item.
        edit_buffer(&runtime, id, "x.se\n");
        open_view(&runtime, id, "v1");
        runtime
            .exec("v1:set_selections({ { anchor = 4, head = 4 } })")
            .unwrap();
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": ".select",
                "textEdit": {
                    "range": { "start": { "line": 0, "character": 1 },
                               "end": { "line": 0, "character": 4 } },
                    "newText": ".select",
                },
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
            .exec(r#"assert(b1:text() == "x.select\nfn main() {}\n", b1:text())"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_text_edit_end_past_the_caret_replaces_the_word_tail() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        lsp_only_sources(&runtime);
        // "foobar" with the caret after "fo": the server's replace-mode
        // range covers the whole word, tail included. Reading only its
        // start would leave "obar" stranded after the insert.
        seed_line(&runtime, id, "foobar\n", 2);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": "format",
                "textEdit": {
                    "range": { "start": { "line": 0, "character": 0 },
                               "end": { "line": 0, "character": 6 } },
                    "newText": "format",
                },
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
            .exec(r#"assert(b1:text() == "format\nfn main() {}\n", b1:text())"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn text_edit_ranges_outside_the_completed_word_drop_their_candidates() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        lsp_only_sources(&runtime);
        seed_line(&runtime, id, "foobar\n", 2);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        // Anchor 0, head 2. Each of these ranges describes a replacement
        // the session cannot honor, and honoring it anyway would delete
        // text the user never asked about, so the candidate is dropped.
        let range = |sl, sc, el, ec| {
            json!({ "start": { "line": sl, "character": sc },
                    "end": { "line": el, "character": ec } })
        };
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([
                { "label": "fo_start",
                  "textEdit": { "range": range(0, 1, 0, 6), "newText": "fo_start" } },
                { "label": "fo_end",
                  "textEdit": { "range": range(0, 0, 0, 1), "newText": "fo_end" } },
                { "label": "fo_multiline",
                  "textEdit": { "range": range(0, 0, 1, 0), "newText": "fo_multiline" } },
                { "label": "fo_inverted",
                  "textEdit": { "range": range(0, 4, 0, 1), "newText": "fo_inverted" } },
                { "label": "format",
                  "textEdit": { "range": range(0, 0, 0, 6), "newText": "format" } },
            ])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        assert_eq!(panel_labels(&runtime, "v1"), ["format"]);
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
            .exec(r#"assert(b1:text() == "format\nfn main() {}\n", b1:text())"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_insert_replace_edit_takes_its_insert_half() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        lsp_only_sources(&runtime);
        seed_line(&runtime, id, "foobar\n", 2);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        // `insertReplaceSupport` is undeclared, so this should not arrive.
        // When it does, the insert half matches what the editor declared,
        // and the word tail that the replace half covers stays put.
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": "format",
                "textEdit": {
                    "insert": { "start": { "line": 0, "character": 0 },
                                "end": { "line": 0, "character": 2 } },
                    "replace": { "start": { "line": 0, "character": 0 },
                                 "end": { "line": 0, "character": 6 } },
                    "newText": "format",
                },
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
            .exec(r#"assert(b1:text() == "formatobar\nfn main() {}\n", b1:text())"#)
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn snippet_inserts_strip_and_place_the_caret() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_prefix(&runtime, id);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        // Defense in depth: snippetSupport is declared false, but a
        // non-conforming payload still collapses instead of leaking `$0`.
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!([{
                "label": "seq_fn",
                "insertText": "seq_fn($0)",
                "insertTextFormat": 2,
            }])),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "iota.completion.select(v1, 1); assert(iota.completion.accept(v1))",
        );
        runtime
            .exec(
                r#"
                assert(b1:text() == "seq_fn()fn main() {}\n", b1:text())
                local head = v1:cursors()[1].head
                assert(head == 7, tostring(head))
                "#,
            )
            .unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn completion_without_the_capability_skips_the_source_silently() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project_with(Duration::from_secs(60), json!({})).await;
        seed_prefix(&runtime, id);
        dispatch_probe(
            &runtime,
            &mut dispatcher,
            "opened = iota.completion.trigger(v1)",
        );
        runtime.exec("assert(opened == true)").unwrap();
        // No completionProvider: the lsp source skipped before staging
        // anything — no park, no flush, no wire traffic; buffer words
        // are the session's only source (DESIGN §9's environmental skip).
        dispatcher.drain_spawns(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 0);
        expect_silence(&mut peer).await;
        runtime.exec("assert(iota.completion.active(v1))").unwrap();
    }

    // ── The C-g sweep over sessions and parked sources ───────────────

    /// The server's `run_cancel_sweep`, subsystem half, in the same order.
    fn cg_sweep(runtime: &LuaRuntime, dispatcher: &mut Dispatcher) {
        dispatcher.cancel_all();
        Dispatcher::clear_spawns(runtime.lua());
        crate::io_effects::clear(runtime.lua());
        clear_requests(runtime.lua());
        crate::completion::clear(runtime.lua());
    }

    fn session_mark_count(runtime: &LuaRuntime, id: BufferId) -> usize {
        let lua = runtime.lua();
        let editor = lua.app_data_ref::<Editor>().unwrap();
        editor.buffer(id).unwrap().mark_count()
    }

    /// The churn form of the C-g sweep over completion: every kind of residue a
    /// session can hold when the sweep fires — a parked gather trampoline, a
    /// gather still in the spawn queue under an invisible `allow_empty`
    /// session, a dead session's late batch with no coroutine attached at
    /// all — created and swept repeatedly, with each canceled round's response
    /// racing in late. Nothing may accumulate: no sessions, no marks, no
    /// panels, no pending requests, no batch stashes, no resumed coroutines.
    #[tokio::test(flavor = "multi_thread")]
    async fn repeated_cg_sweeps_under_completion_churn_leave_no_residue() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_prefix(&runtime, id);
        let baseline = session_mark_count(&runtime, id);

        for round in 0..6 {
            match round % 3 {
                // A visible session whose gather trampoline is parked on
                // the request: the sweep kills the trampoline, and without
                // the completion part of the sweep the session would wait
                // for an install that is no longer coming.
                0 => {
                    runtime.exec("v1:insert('x')").unwrap();
                    let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
                    assert!(!panel_labels(&runtime, "v1").is_empty(), "round {round}");
                    cg_sweep(&runtime, &mut dispatcher);
                    let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
                        panic!("expected $/cancelRequest");
                    };
                    assert_eq!(method, "$/cancelRequest");
                    peer.send(Message::Response {
                        id: rid,
                        result: Ok(json!([{ "label": "seq_late" }])),
                    })
                    .await
                    .unwrap();
                }
                // The invisible session: only the lsp source runs, so the
                // open is `allow_empty` with no panel, and the sweep fires
                // while the gather still sits in the spawn queue. Only its
                // last returning gather could ever have closed it, and
                // `clear_spawns` just dropped that gather unrun.
                1 => {
                    runtime
                        .exec(
                            r#"
                            saved_sources = iota.completion.__sources
                            local only = {}
                            for _, s in ipairs(saved_sources) do
                              if s.name == "lsp" then only[#only + 1] = s end
                            end
                            iota.completion.__sources = only
                            v1:insert('x')
                            "#,
                        )
                        .unwrap();
                    dispatch_probe(
                        &runtime,
                        &mut dispatcher,
                        "opened = iota.completion.trigger(v1)",
                    );
                    runtime
                        .exec("assert(opened == true); assert(iota.completion.active(v1))")
                        .unwrap();
                    assert!(panel_labels(&runtime, "v1").is_empty(), "round {round}");
                    let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
                        panic!("expected the barrier didChange");
                    };
                    assert_eq!(method, "textDocument/didChange");
                    let Message::Request {
                        id: rid, method, ..
                    } = recv_msg(&mut peer).await
                    else {
                        panic!("expected the completion request");
                    };
                    assert_eq!(method, "textDocument/completion");
                    cg_sweep(&runtime, &mut dispatcher);
                    let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
                        panic!("expected $/cancelRequest");
                    };
                    assert_eq!(method, "$/cancelRequest");
                    peer.send(Message::Response {
                        id: rid,
                        result: Ok(json!([{ "label": "seq_late" }])),
                    })
                    .await
                    .unwrap();
                    runtime
                        .exec("iota.completion.__sources = saved_sources")
                        .unwrap();
                }
                // The third shape: no coroutine anywhere, only a session and,
                // after the sweep, a straggling batch presenting its
                // generation. The generation check must drop it, and it must
                // not bring a panel back.
                _ => {
                    runtime
                        .exec(
                            r#"
                            gen = iota.completion.__open(v1,
                              iota.completion.__prefix_start(v1) or 0, {},
                              { allow_empty = true })
                            assert(gen ~= nil)
                            "#,
                        )
                        .unwrap();
                    cg_sweep(&runtime, &mut dispatcher);
                    runtime
                        .exec(
                            r#"
                            assert(iota.completion.__install(v1, gen,
                              { "straggler" }, { source = "x", replace = true }) == nil)
                            "#,
                        )
                        .unwrap();
                }
            }
            assert_eq!(dispatcher.parked_count(), 0, "round {round}");
            runtime
                .exec("assert(not iota.completion.active(v1))")
                .unwrap();
            assert!(panel_labels(&runtime, "v1").is_empty(), "round {round}");
            assert_eq!(session_mark_count(&runtime, id), baseline, "round {round}");
            let lua = runtime.lua();
            let state = lua.app_data_ref::<LspState>().unwrap();
            assert!(state.pending.is_empty(), "round {round}");
            assert!(state.completion_batches.is_empty(), "round {round}");
        }

        // Settle: the late responses hit missing tokens and drop; nothing
        // resumes, no session reappears.
        for _ in 0..10 {
            drain(runtime.lua());
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(50))
                .unwrap()
        );
        runtime
            .exec("assert(not iota.completion.active(v1))")
            .unwrap();
        assert_eq!(session_mark_count(&runtime, id), baseline);
    }

    // ── The measure_completion harness ───────────────────────────────

    /// The completion latency gates, pinned as numbers (in the style of
    /// `measure_lsp`). Main-thread cost only, against the scripted peer, so
    /// these include no server think time; gate (a)'s realistic composed
    /// form (full keystroke, tree-sitter + rust-analyzer + session open)
    /// is the debug client's `:bench` against a live server. Gate (a)
    /// sweeps the store population to expose the per-candidate re-rank
    /// slope, which is what a larger `CANDIDATE_CAP` would cost each
    /// keystroke. Run:
    /// `cargo test -p iota-lua --release measure_completion -- --ignored --nocapture`
    #[allow(clippy::print_stdout)]
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn measure_completion() {
        use iota_core::completion::CANDIDATE_CAP;

        let unit = r#"
/// Frobnicates the widget registry against the damage plan.
pub fn frobnicate(registry: &mut Registry, plan: &DamagePlan) -> Result<Vec<Span>, Error> {
    let mut spans = Vec::with_capacity(plan.len());
    for (line, entry) in plan.iter().enumerate() {
        match entry.kind {
            Kind::Insert { at, ref text } => {
                registry.apply(at, text)?;
                spans.push(Span { line, from: at, to: at + text.len() });
            }
            Kind::Delete { range } => registry.remove(range.clone()),
        }
    }
    Ok(spans)
}
"#;
        let mut source = String::new();
        while source.len() < 200 * 1024 {
            source.push_str(unit);
        }
        source.push_str("wor");

        let (runtime, mut dispatcher, spawns) = setup(Duration::from_secs(60));
        let (_dir, root) = project_dir();
        register_rust_analyzer(&runtime);
        let path = root.join("src").join("main.rs");
        let id = open_rust_buffer_with(&runtime, &path, "b1", &source);
        let mut spawn = spawns.try_recv().expect("ensure should spawn a server");
        answer_initialize_with(&mut spawn.peer, full_caps()).await;
        drain_until_ready(&runtime).await;
        let mut peer = spawn.peer;
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected initialized");
        };
        assert_eq!(method, "initialized");
        let Message::Notification { method, .. } = recv_msg(&mut peer).await else {
            panic!("expected didOpen");
        };
        assert_eq!(method, "textDocument/didOpen");
        open_view(&runtime, id, "v1");
        let view = view_id_of(&runtime, "v1");
        runtime
            .exec(
                r#"
                v1:set_selections({ { anchor = b1:len_bytes(), head = b1:len_bytes() } })
                iota.completion.register{ name = "flood",
                  complete = function() return flood end }
                all_sources = iota.completion.__sources
                function only_source(name)
                  local out = {}
                  for _, s in ipairs(all_sources) do
                    if s.name == name then out[#out + 1] = s end
                  end
                  iota.completion.__sources = out
                end
                "#,
            )
            .unwrap();
        let _ = id;

        let p50 = |v: &mut Vec<u128>| {
            v.sort_unstable();
            v[v.len() / 2]
        };

        // Gate (a): the popup-open keystroke's completion increment. With a
        // session open at population P, every keystroke pays the engine
        // sweep (prefix re-read through the mark, set_query, full re-rank)
        // and the panel repaint (page build + match positions for the
        // visible rows). The prefix alternates "wor"/"word" so the query
        // changes every time and every candidate matches, which is the
        // full-sort worst case. The no-session sweep is the regression
        // control.
        let (mut noop_us, mut edits) = (Vec::new(), 0u32);
        for i in 0..200u32 {
            let op = if i % 2 == 0 {
                "v1:insert('d')"
            } else {
                "v1:delete_backward()"
            };
            runtime.exec(op).unwrap();
            edits += 1;
            let t = std::time::Instant::now();
            crate::completion::sweep(runtime.lua(), None);
            noop_us.push(t.elapsed().as_micros());
        }
        println!(
            "gate (a) control, no session: sweep p50={}us  [budget ~0]",
            p50(&mut noop_us)
        );

        runtime.exec("only_source('flood')").unwrap();
        let mut slope_points: Vec<(usize, u128)> = Vec::new();
        for population in [
            CANDIDATE_CAP / 8,
            CANDIDATE_CAP / 4,
            CANDIDATE_CAP / 2,
            CANDIDATE_CAP,
        ] {
            runtime
                .exec(&format!(
                    r#"
                    flood = {{}}
                    for i = 1, {population} do
                      flood[i] = string.format("word%05d", i)
                    end
                    assert(iota.completion.trigger(v1))
                    "#
                ))
                .unwrap();
            let (mut sweep_us, mut panel_us) = (Vec::new(), Vec::new());
            for i in 0..200u32 {
                let op = if i % 2 == 0 {
                    "v1:insert('d')"
                } else {
                    "v1:delete_backward()"
                };
                runtime.exec(op).unwrap();
                edits += 1;
                let t = std::time::Instant::now();
                crate::completion::sweep(runtime.lua(), None);
                sweep_us.push(t.elapsed().as_micros());
                let t = std::time::Instant::now();
                let data = crate::completion::panel(runtime.lua(), view);
                panel_us.push(t.elapsed().as_micros());
                assert!(data.is_some(), "session died at population {population}");
            }
            runtime.exec("assert(iota.completion.active(v1))").unwrap();
            let sweep = p50(&mut sweep_us);
            slope_points.push((population, sweep));
            println!(
                "gate (a) popup-open keystroke, {population} candidates: sweep+re-rank p50={sweep}us  panel p50={}us  [composed budget ≤1ms]",
                p50(&mut panel_us),
            );
        }
        let (p_lo, t_lo) = slope_points[0];
        let (p_hi, t_hi) = slope_points[slope_points.len() - 1];
        println!(
            "gate (a) re-rank slope: {:.1}ns/candidate over {p_lo}→{p_hi} (what a larger CANDIDATE_CAP would cost each keystroke)",
            (t_hi.saturating_sub(t_lo)) as f64 * 1000.0 / (p_hi - p_lo) as f64,
        );
        runtime.exec("iota.completion.dismiss(v1)").unwrap();

        // Gate (b), synchronous form: trigger → painted panel at the cap in
        // one segment — the Lua consult, the one-time boundary crossing of
        // CANDIDATE_CAP candidates, the rank, and the first paint.
        let (mut trigger_us, mut first_paint_us) = (Vec::new(), Vec::new());
        for _ in 0..20u32 {
            let t = std::time::Instant::now();
            runtime.exec("assert(iota.completion.trigger(v1))").unwrap();
            trigger_us.push(t.elapsed().as_micros());
            let t = std::time::Instant::now();
            let data = crate::completion::panel(runtime.lua(), view);
            first_paint_us.push(t.elapsed().as_micros());
            assert!(data.is_some());
        }
        println!(
            "gate (b) sync trigger→panel, {CANDIDATE_CAP} candidates: trigger p50={}us  paint p50={}us  [budget ≤1 frame]",
            p50(&mut trigger_us),
            p50(&mut first_paint_us),
        );
        runtime.exec("iota.completion.dismiss(v1)").unwrap();

        // Gate (b), LSP form: a batch install at the cap. `stage` is the
        // drain that lands the response and fires the waiter; `resume` is
        // the pump that runs the source's tail — item normalization, the
        // stash, the `__install` crossing, the re-rank. The wire and JSON
        // parse run on the reader task and are deliberately not measured.
        runtime.exec("only_source('lsp')").unwrap();
        let cap_items: Vec<Value> = (0..CANDIDATE_CAP)
            .map(|i| json!({ "label": format!("cand{i:05}"), "kind": 3, "detail": "usize" }))
            .collect();
        let cap_response = json!({ "isIncomplete": false, "items": Value::Array(cap_items) });
        let (mut stage_us, mut resume_us) = (Vec::new(), Vec::new());
        for _ in 0..10u32 {
            runtime.exec("v1:insert(' wor')").unwrap();
            dispatch_probe(
                &runtime,
                &mut dispatcher,
                "opened = iota.completion.trigger(v1)",
            );
            runtime.exec("assert(opened == true)").unwrap();
            dispatcher.drain_spawns(runtime.lua());
            let rid = loop {
                match recv_msg(&mut peer).await {
                    Message::Notification { method, .. } => {
                        assert_eq!(method, "textDocument/didChange");
                    }
                    Message::Request { id, method, .. } => {
                        assert_eq!(method, "textDocument/completion");
                        break id;
                    }
                    other => panic!("unexpected {other:?}"),
                }
            };
            peer.send(Message::Response {
                id: rid,
                result: Ok(cap_response.clone()),
            })
            .await
            .unwrap();
            loop {
                let t = std::time::Instant::now();
                drain(runtime.lua());
                let staged = {
                    let lua = runtime.lua();
                    let state = lua.app_data_ref::<LspState>().unwrap();
                    state.pending.values().any(|p| p.response.is_some())
                };
                if staged {
                    stage_us.push(t.elapsed().as_micros());
                    break;
                }
                tokio::time::sleep(Duration::from_micros(200)).await;
            }
            let t = std::time::Instant::now();
            dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(200))
                .unwrap();
            resume_us.push(t.elapsed().as_micros());
            assert_eq!(dispatcher.parked_count(), 0);
            let total: usize = runtime
                .lua()
                .load("return iota.completion.__total(v1)")
                .eval()
                .unwrap();
            assert_eq!(total, CANDIDATE_CAP);
            runtime.exec("iota.completion.dismiss(v1)").unwrap();
        }
        println!(
            "gate (b) lsp batch install, {CANDIDATE_CAP} items: stage p50={}us  resume+install p50={}us  [budget ≤1 frame]",
            p50(&mut stage_us),
            p50(&mut resume_us),
        );

        // Gate (c), plain accept: the no-yield segment — replaced-span
        // read-back through the mark, the reverse-positional edit batch,
        // one undo node, session close.
        runtime
            .exec(
                r#"
                only_source('flood')
                flood = {}
                for i = 1, 100 do flood[i] = string.format("word%05d", i) end
                iota.command.define('m-accept', function()
                  iota.completion.select(v1, 1)
                  assert(iota.completion.accept(v1))
                end)
                "#,
            )
            .unwrap();
        let mut accept_us = Vec::new();
        for _ in 0..50u32 {
            runtime
                .exec("v1:insert(' wor'); assert(iota.completion.trigger(v1))")
                .unwrap();
            let t = std::time::Instant::now();
            dispatcher.dispatch(runtime.lua(), "m-accept").unwrap();
            accept_us.push(t.elapsed().as_micros());
            assert_eq!(dispatcher.parked_count(), 0);
        }
        println!(
            "gate (c) plain accept: p50={}us  [budget µs-class]",
            p50(&mut accept_us)
        );

        // Gate (c), resolve tail: `send` is the accept segment that parks
        // on completionItem/resolve after committing the main edit;
        // `stage` lands the response; `resume` applies the extras through
        // the single-buffer guard. The gap between them is server time.
        runtime.exec("only_source('lsp')").unwrap();
        let (mut send_us, mut rstage_us, mut rresume_us) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..30u32 {
            runtime.exec("v1:insert(' se')").unwrap();
            dispatch_probe(
                &runtime,
                &mut dispatcher,
                "opened = iota.completion.trigger(v1)",
            );
            runtime.exec("assert(opened == true)").unwrap();
            dispatcher.drain_spawns(runtime.lua());
            let rid = loop {
                match recv_msg(&mut peer).await {
                    Message::Notification { method, .. } => {
                        assert_eq!(method, "textDocument/didChange");
                    }
                    Message::Request { id, method, .. } => {
                        assert_eq!(method, "textDocument/completion");
                        break id;
                    }
                    other => panic!("unexpected {other:?}"),
                }
            };
            peer.send(Message::Response {
                id: rid,
                result: Ok(json!([{ "label": "seq_item", "data": { "i": 1 } }])),
            })
            .await
            .unwrap();
            resolve_parked(&runtime, &mut dispatcher).await;

            let t = std::time::Instant::now();
            dispatcher.dispatch(runtime.lua(), "m-accept").unwrap();
            send_us.push(t.elapsed().as_micros());
            assert_eq!(dispatcher.parked_count(), 1, "the accept tail parked");
            let rid = loop {
                match recv_msg(&mut peer).await {
                    Message::Notification { method, .. } => {
                        assert_eq!(method, "textDocument/didChange");
                    }
                    Message::Request { id, method, .. } => {
                        assert_eq!(method, "completionItem/resolve");
                        break id;
                    }
                    other => panic!("unexpected {other:?}"),
                }
            };
            peer.send(Message::Response {
                id: rid,
                result: Ok(json!({
                    "label": "seq_item",
                    "additionalTextEdits": [{
                        "range": { "start": { "line": 0, "character": 0 },
                                   "end": { "line": 0, "character": 0 } },
                        "newText": "use q;\n",
                    }],
                })),
            })
            .await
            .unwrap();
            loop {
                let t = std::time::Instant::now();
                drain(runtime.lua());
                let staged = {
                    let lua = runtime.lua();
                    let state = lua.app_data_ref::<LspState>().unwrap();
                    state.pending.values().any(|p| p.response.is_some())
                };
                if staged {
                    rstage_us.push(t.elapsed().as_micros());
                    break;
                }
                tokio::time::sleep(Duration::from_micros(200)).await;
            }
            let t = std::time::Instant::now();
            dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(200))
                .unwrap();
            rresume_us.push(t.elapsed().as_micros());
            assert_eq!(dispatcher.parked_count(), 0);
        }
        println!(
            "gate (c) resolve tail, main-thread halves: send p50={}us  stage p50={}us  resume p50={}us  [budget µs-class]",
            p50(&mut send_us),
            p50(&mut rstage_us),
            p50(&mut rresume_us),
        );

        // Gate (d): the buffer-word source's two tiers (docs/completion.org).
        // The sync tier is measured against the frame budget, gate
        // (b)'s class for a trigger, because opening the panel is a one-off,
        // unlike the per-keystroke re-rank gate (a) bounds. Two buffer
        // shapes, because the scan stops at `WORD_CANDIDATE_LIMIT` distinct
        // words: dense text reaches the limit early and its cost is mostly
        // the crossing, while repetitive text never reaches it and costs a
        // pass over its whole length. The second is what
        // `COMPLETION_WORD_SYNC_MAX` is sized against.
        runtime.exec("only_source('buffer-word')").unwrap();
        let word_view = |text: &str| -> iota_core::view::ViewId {
            let lua = runtime.lua();
            let (buffer, view) = {
                let mut editor = lua.app_data_mut::<Editor>().unwrap();
                let buffer = editor.create_buffer_from_text(text);
                let view = editor.open_view(buffer).unwrap();
                (buffer, view)
            };
            lua.globals().set("wb", BufferHandle::new(buffer)).unwrap();
            lua.globals()
                .set("wv", crate::view::ViewHandle::new(view))
                .unwrap();
            runtime
                .exec("wv:set_selections({ { anchor = wb:len_bytes(), head = wb:len_bytes() } })")
                .unwrap();
            view
        };
        let dense = |count: usize| {
            let mut text = String::with_capacity(count * 11 + 4);
            for i in 0..count {
                text.push_str(&format!("word{i:06} "));
            }
            text.push_str("wor");
            text
        };
        let repetitive = |kib: usize| {
            let mut text = String::with_capacity(kib * 1024 + 4);
            while text.len() < kib * 1024 {
                text.push_str("alpha bravo charlie delta echo foxtrot golf hotel ");
            }
            text.push_str("alp");
            text
        };
        let sync_trigger_p50 = |text: &str| -> u128 {
            let _ = word_view(text);
            runtime
                .exec("iota.completion.__word_sync_max = math.maxinteger")
                .unwrap();
            let mut us = Vec::new();
            for _ in 0..20u32 {
                let t = std::time::Instant::now();
                runtime.exec("assert(iota.completion.trigger(wv))").unwrap();
                us.push(t.elapsed().as_micros());
                runtime.exec("iota.completion.dismiss(wv)").unwrap();
            }
            p50(&mut us)
        };
        // A trigger's budget is the frame gate (b) uses, not gate (a)'s
        // per-keystroke class: opening the panel is a one-off.
        let frame_budget_us: u128 = 16_700;
        let verdict = |us: u128| {
            if us <= frame_budget_us {
                "PASS"
            } else {
                "EXCEEDS"
            }
        };
        for count in [1_000usize, 10_000, 100_000] {
            let text = dense(count);
            let kib = text.len() / 1024;
            let us = sync_trigger_p50(&text);
            println!(
                "gate (d) sync word scan, {count} distinct words ({kib} KiB): trigger p50={us}us  [budget ≤1 frame]  {}",
                verdict(us),
            );
        }
        let mut repetitive_points: Vec<(usize, u128)> = Vec::new();
        for kib in [64usize, 256, 1_024] {
            let us = sync_trigger_p50(&repetitive(kib));
            repetitive_points.push((kib, us));
            println!(
                "gate (d) sync word scan, {kib} KiB of repeated words: trigger p50={us}us  [budget ≤1 frame]  {}",
                verdict(us),
            );
        }
        let (k_lo, t_lo) = repetitive_points[0];
        let (k_hi, t_hi) = repetitive_points[repetitive_points.len() - 1];
        println!(
            "gate (d) sync word scan slope: {:.2}us/KiB over {k_lo}→{k_hi} KiB (derives COMPLETION_WORD_SYNC_MAX)",
            (t_hi.saturating_sub(t_lo)) as f64 / (k_hi - k_lo) as f64,
        );

        // The parked tier's main-thread halves: the trigger segment that
        // snapshots and stages, and the resumed segment that takes the words
        // and installs them. The scan itself is off-thread and deliberately
        // not measured in either.
        let _ = word_view(&repetitive(1_024));
        runtime.exec("iota.completion.__word_sync_max = 0").unwrap();
        let (mut wstage_us, mut wresume_us) = (Vec::new(), Vec::new());
        for _ in 0..20u32 {
            let t = std::time::Instant::now();
            dispatch_probe(
                &runtime,
                &mut dispatcher,
                "opened = iota.completion.trigger(wv)",
            );
            wstage_us.push(t.elapsed().as_micros());
            runtime.exec("assert(opened == true)").unwrap();
            dispatcher.drain_spawns(runtime.lua());
            while crate::word_jobs::results_ready(runtime.lua()) == 0 {
                tokio::time::sleep(Duration::from_micros(200)).await;
            }
            let t = std::time::Instant::now();
            dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(500))
                .unwrap();
            wresume_us.push(t.elapsed().as_micros());
            assert_eq!(dispatcher.parked_count(), 0);
            runtime.exec("iota.completion.dismiss(wv)").unwrap();
        }
        println!(
            "gate (d) parked word scan, 1024 KiB: trigger+stage p50={}us  resume+install p50={}us  [budget ≤1ms]",
            p50(&mut wstage_us),
            p50(&mut wresume_us),
        );
        let _ = edits;
    }

    // ── Position conversion and file paths ───────────────────────────

    /// A conversion that walks the line's text, kept as the oracle for the
    /// clamping rules of the indexed one.
    fn walked_position_to_offset(
        text: &dyn TextStore,
        (line, character): (u64, u64),
        utf16: bool,
    ) -> usize {
        let line = line as usize;
        if line >= text.len_lines() {
            return text.len_bytes();
        }
        let line_text = text.line_text(line);
        let target = character as usize;
        let mut units = 0usize;
        let mut bytes = 0usize;
        for ch in line_text.trim_end_matches(['\n', '\r']).chars() {
            let step = if utf16 { ch.len_utf16() } else { ch.len_utf8() };
            if units + step > target {
                break;
            }
            units += step;
            bytes += ch.len_utf8();
            if units == target {
                break;
            }
        }
        text.line_to_byte(line) + bytes
    }

    fn walked_offset_to_position(buffer: &Buffer, offset: usize, utf16: bool) -> (u64, u64) {
        let offset = offset.min(buffer.len_bytes());
        let (line, byte_col) = buffer.byte_to_line_col(offset).unwrap();
        if !utf16 {
            return (line as u64, byte_col as u64);
        }
        let mut units = 0usize;
        let mut bytes = 0usize;
        for ch in buffer.line(line).unwrap().chars() {
            if bytes >= byte_col {
                break;
            }
            units += ch.len_utf16();
            bytes += ch.len_utf8();
        }
        (line as u64, units as u64)
    }

    #[test]
    fn position_conversion_matches_a_walk_of_the_line() {
        let pieces = [
            "a", "bc", "é", "漢", "😀", "e\u{301}", "\n", "\r\n", "\r", "\u{c}", "\u{2028}",
        ];
        let mut seed: u64 = 3;
        let mut step = |bound: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as usize % bound
        };
        for round in 0..400 {
            // Every few rounds, long enough to span many rope leaves.
            let count = if round % 8 == 0 { 4000 } else { step(40) };
            // Fewer line endings in the long texts, so their lines are long.
            let kinds = if round % 16 == 0 { 6 } else { pieces.len() };
            let text: String = (0..count).map(|_| pieces[step(kinds)]).collect();
            let buffer = Buffer::from(text.as_str());
            let widest = (0..buffer.len_lines())
                .map(|line| buffer.line(line).unwrap().len())
                .max()
                .unwrap();
            for _ in 0..60 {
                let utf16 = step(2) == 0;
                let position = (
                    step(buffer.len_lines() + 2) as u64,
                    if step(20) == 0 {
                        u64::MAX
                    } else {
                        step(widest + 4) as u64
                    },
                );
                assert_eq!(
                    position_to_offset(&buffer, position, utf16),
                    walked_position_to_offset(buffer.store(), position, utf16),
                    "{position:?} utf16={utf16} in {text:?}"
                );
                let offset = step(text.len() + 3);
                assert_eq!(
                    offset_to_position(&buffer, offset, utf16),
                    walked_offset_to_position(&buffer, offset, utf16),
                    "{offset} utf16={utf16} in {text:?}"
                );
            }
        }
    }

    /// Times the walking and the indexed conversion in one binary. Run:
    /// `cargo test -p iota-lua --release measure_position -- --ignored --nocapture`
    #[test]
    #[ignore = "measurement"]
    #[allow(clippy::print_stdout)]
    fn measure_position_conversion_on_a_long_line() {
        let unit = "function f(a,b){return a+b};";
        for kib in [1usize, 64, 256, 1024] {
            let buffer = Buffer::from(unit.repeat(kib * 1024 / unit.len()).as_str());
            let positions: Vec<(u64, u64)> = (0..2000u64)
                .map(|i| (0, i * buffer.len_bytes() as u64 / 2000))
                .collect();
            let time = |run: &dyn Fn(&(u64, u64)) -> usize| {
                let start = Instant::now();
                let sum: usize = positions.iter().map(run).sum();
                std::hint::black_box(sum);
                start.elapsed()
            };
            let to = time(&|&p| position_to_offset(&buffer, p, true));
            let to_walked = time(&|&p| walked_position_to_offset(buffer.store(), p, true));
            let from = time(&|&(_, c)| offset_to_position(&buffer, c as usize, true).1 as usize);
            let from_walked =
                time(&|&(_, c)| walked_offset_to_position(&buffer, c as usize, true).1 as usize);
            println!(
                "{kib:>5} KiB line, 2000 positions: to offset {to_walked:?} -> {to:?}, \
                 from offset {from_walked:?} -> {from:?}"
            );
        }
    }

    #[test]
    fn a_list_response_is_moved_out_not_copied() {
        for wrap in [false, true] {
            let items: Vec<Value> = (0..3).map(|i| json!({ "label": i })).collect();
            let at = items.as_ptr();
            let result = if wrap {
                let mut list = serde_json::Map::new();
                list.insert("items".to_owned(), Value::Array(items));
                Value::Object(list)
            } else {
                Value::Array(items)
            };
            let moved = into_items(result);
            assert_eq!(moved.len(), 3);
            assert_eq!(moved.as_ptr(), at);
        }
        assert!(into_items(Value::Null).is_empty());
        assert!(into_items(json!({ "isIncomplete": true })).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_edit_below_a_character_only_unicode_calls_a_break_lands_on_its_line() {
        for (sep, breaks) in [
            ("\u{b}", 0),
            ("\u{c}", 0),
            ("\u{85}", 0),
            ("\u{2028}", 0),
            ("\u{2029}", 0),
            ("\r", 1),
            ("\r\n", 1),
        ] {
            let (runtime, mut dispatcher, _dir, root, id, mut peer) =
                ready_project(Duration::from_secs(60)).await;
            edit_buffer(&runtime, id, &format!("// page{sep}two\nlet old = 1;\n"));
            open_view(&runtime, id, "v1");
            flush_before_request(runtime.lua(), id);
            let _ = recv_msg(&mut peer).await;
            dispatch_body(
                &runtime,
                &mut dispatcher,
                r#"
                local s, e = iota.lsp.rename(v1, "new_name")
                if e then got = e.code return end
                local r, ae = iota.lsp.apply_edit(s)
                got = r and r.applied or ae.code
                "#,
            );
            let main = root.join("src").join("main.rs");
            answer_rename(&mut peer, &[(&main, 1 + breaks, 4, 7)]).await;
            resolve_parked(&runtime, &mut dispatcher).await;
            assert_eq!(
                text_of(&runtime, id),
                format!("// page{sep}two\nlet new_name = 1;\nfn main() {{}}\n"),
                "{sep:?}"
            );
        }
    }

    /// `path` spelled relative to the test process's working directory, which
    /// is neither the project nor any workspace root.
    #[cfg(unix)]
    fn relative_spelling(path: &Utf8Path) -> Utf8PathBuf {
        let cwd = std::env::current_dir().unwrap();
        let up = "../".repeat(cwd.components().count() - 1);
        Utf8PathBuf::from(format!("{up}{}", path.as_str().trim_start_matches('/')))
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_relative_path_names_the_file_under_the_working_directory() {
        let (runtime, mut dispatcher, spawns) = setup(Duration::from_secs(60));
        let (_dir, root) = project_dir();
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            let workspace = editor.default_workspace();
            editor
                .workspace_mut(workspace)
                .unwrap()
                .set_root(Some(root.clone()));
        }
        register_rust_analyzer(&runtime);
        let main = root.join("src").join("main.rs");
        let id = open_rust_buffer(&runtime, &relative_spelling(&main), "b1");
        let mut spawn = spawns.try_recv().unwrap();
        assert_eq!(spawn.root, root);
        answer_initialize_with(&mut spawn.peer, full_caps()).await;
        drain_until_ready(&runtime).await;
        let _ = recv_msg(&mut spawn.peer).await;
        let Message::Notification { method, params } = recv_msg(&mut spawn.peer).await else {
            panic!("expected didOpen");
        };
        assert_eq!(method, "textDocument/didOpen");
        assert_eq!(params["textDocument"]["uri"], file_uri(&main));

        // The diagnostics list names the resolved file, not the path as it
        // was spelled: the display is relative to the workspace, which is not
        // the working directory.
        let version = version_i32(buffer_version(&runtime, id));
        spawn
            .peer
            .send(publish_msg(&file_uri(&main), version, one_diag(3, 7, "x")))
            .await
            .unwrap();
        assert_eq!(drain_until_repaint(&runtime).await, vec![id]);
        let row: String = runtime
            .eval("return iota.lsp.__diagnostics()[1].path")
            .unwrap();
        assert_eq!(row, main.as_str());

        // An edit of that file lands in this buffer, not in a second copy.
        open_view(&runtime, id, "v1");
        dispatch_body(
            &runtime,
            &mut dispatcher,
            r#"
            local s, e = iota.lsp.rename(v1, "new_name")
            if e then got = e.code return end
            local r, ae = iota.lsp.apply_edit(s)
            got = r and (r.applied .. " loaded " .. r.loaded) or ae.code
            "#,
        );
        answer_rename(&mut spawn.peer, &[(&main, 0, 3, 7)]).await;
        resolve_parked(&runtime, &mut dispatcher).await;
        let got: String = runtime.eval("return got").unwrap();
        assert_eq!(got, "1 loaded 0");
        assert_eq!(text_of(&runtime, id), "fn new_name() {}\n");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unattached_buffer_is_found_however_its_path_is_spelled() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        let util = root.join("src").join("util.rs");
        let spelled = Utf8PathBuf::from(format!("{root}/src/./../src/util.rs"));
        let b2 = {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            let b2 = editor.create_buffer_from_text("fn util() {}\n");
            editor.buffer_mut(b2).unwrap().set_file_path(Some(spelled));
            b2
        };
        open_view(&runtime, id, "v1");
        let rename = r#"
            local s, e = iota.lsp.rename(v1, "new_name")
            if e then got = e.code return end
            local r, ae = iota.lsp.apply_edit(s)
            got = r and (r.applied .. " loaded " .. r.loaded) or ae.code
        "#;
        dispatch_body(&runtime, &mut dispatcher, rename);
        answer_rename(&mut peer, &[(&util, 0, 3, 7)]).await;
        resolve_parked(&runtime, &mut dispatcher).await;
        assert_eq!(runtime.eval::<String>("return got").unwrap(), "1 loaded 0");
        assert_eq!(text_of(&runtime, b2), "fn new_name() {}\n");

        // That rename left it modified; the server still answers from disk.
        dispatch_body(&runtime, &mut dispatcher, rename);
        answer_rename(&mut peer, &[(&util, 0, 3, 7)]).await;
        resolve_parked(&runtime, &mut dispatcher).await;
        assert_eq!(runtime.eval::<String>("return got").unwrap(), "stale");
        assert_eq!(text_of(&runtime, b2), "fn new_name() {}\n");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn a_publish_finds_its_buffer_whatever_the_uri_escapes() {
        let (runtime, _d, spawns) = setup(Duration::from_secs(60));
        let (_dir, parent) = project_dir();
        let root = parent.join("c++@x");
        fs_err::create_dir_all(root.join("src").as_std_path()).unwrap();
        fs_err::write(root.join("Cargo.toml").as_std_path(), "[package]").unwrap();
        register_rust_analyzer(&runtime);
        let path = root.join("src").join("main.rs");
        let id = open_rust_buffer(&runtime, &path, "b1");
        let mut spawn = spawns.try_recv().unwrap();
        answer_initialize_with(&mut spawn.peer, full_caps()).await;
        drain_until_ready(&runtime).await;
        let version = version_i32(buffer_version(&runtime, id));
        for (n, uri) in [
            file_uri(&path),
            format!("file://{path}"),
            format!("file://localhost{parent}/c%2b%2B@x/src/./main.rs"),
        ]
        .into_iter()
        .enumerate()
        {
            let message = format!("boom {n}");
            spawn
                .peer
                .send(publish_msg(&uri, version, one_diag(3, 7, &message)))
                .await
                .unwrap();
            assert_eq!(drain_until_repaint(&runtime).await, vec![id], "{uri}");
            let got: String = runtime.eval("return b1:diagnostics()[1].message").unwrap();
            assert_eq!(got, message);
        }
    }

    fn set_path(runtime: &LuaRuntime, id: BufferId, path: &Utf8Path) {
        let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
        editor
            .buffer_mut(id)
            .unwrap()
            .set_file_path(Some(path.to_owned()));
    }

    /// The document notifications sent until traffic stops, as
    /// `(method, uri)`.
    async fn document_traffic(peer: &mut ScriptedPeer) -> Vec<(String, String)> {
        let mut out = Vec::new();
        while let Ok(Some(message)) =
            tokio::time::timeout(Duration::from_millis(100), peer.recv()).await
        {
            if let Message::Notification { method, params } = message
                && let Some(uri) = params["textDocument"]["uri"].as_str()
            {
                out.push((method, uri.to_owned()));
            }
        }
        out
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_save_as_moves_the_attachment_before_announcing_the_save() {
        let (runtime, _d, _dir, root, id, mut peer) = ready_project(Duration::from_secs(60)).await;
        let old = file_uri(&root.join("src").join("main.rs"));
        let new_path = root.join("src").join("copy.rs");
        let new = file_uri(&new_path);
        edit_buffer(&runtime, id, "y");
        set_path(&runtime, id, &new_path);
        let save = "iota.hook.run('buffer-save', { buffer = b1 })";
        runtime.exec(save).unwrap();
        let sent = |method: &str, uri: &str| (format!("textDocument/{method}"), uri.to_owned());
        assert_eq!(
            document_traffic(&mut peer).await,
            vec![
                sent("didChange", &old),
                sent("didClose", &old),
                sent("didOpen", &new),
                sent("didSave", &new),
            ]
        );
        // The next save is an ordinary one, and so is one that only
        // re-spells the path.
        set_path(
            &runtime,
            id,
            &Utf8PathBuf::from(format!("{root}/src/./copy.rs")),
        );
        runtime.exec(save).unwrap();
        assert_eq!(
            document_traffic(&mut peer).await,
            vec![sent("didSave", &new)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_scratch_buffer_attaches_when_its_first_save_names_it() {
        let (runtime, _d, _dir, root, _id, mut peer) = ready_project(Duration::from_secs(60)).await;
        runtime
            .exec(
                r#"
                scratch = iota.create_buffer("fn scratch() {}\n")
                scratch:set_language("rust")
                assert(iota.lsp.ensure(scratch) == nil, "no path to attach under")
                "#,
            )
            .unwrap();
        let id = {
            let handle: mlua::AnyUserData = runtime.lua().globals().get("scratch").unwrap();
            handle.borrow::<BufferHandle>().unwrap().id()
        };
        let path = root.join("src").join("scratch.rs");
        set_path(&runtime, id, &path);
        runtime
            .exec("iota.hook.run('buffer-save', { buffer = scratch })")
            .unwrap();
        assert_eq!(
            document_traffic(&mut peer).await,
            vec![
                ("textDocument/didOpen".to_owned(), file_uri(&path)),
                ("textDocument/didSave".to_owned(), file_uri(&path)),
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_server_that_cannot_start_is_retried_by_a_save_as_only() {
        let (runtime, _d, _spawns) =
            setup_with_factory(Duration::from_secs(60), Some("no such binary"));
        let (_dir, root) = project_dir();
        register_rust_analyzer(&runtime);
        let id = open_rust_buffer(&runtime, &root.join("src").join("main.rs"), "b1");
        let failures = || {
            ui_texts(&runtime)
                .iter()
                .filter(|text| text.contains("no such binary"))
                .count()
        };
        assert_eq!(failures(), 1, "the open reports it");
        let save = "iota.hook.run('buffer-save', { buffer = b1 })";
        runtime.exec(save).unwrap();
        assert_eq!(failures(), 0);
        set_path(&runtime, id, &root.join("src").join("other.rs"));
        runtime.exec(save).unwrap();
        assert_eq!(failures(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_superseded_requery_is_canceled() {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        seed_prefix(&runtime, id);
        lsp_only_sources(&runtime);
        let rid = completion_request(&runtime, &mut dispatcher, &mut peer).await;
        peer.send(Message::Response {
            id: rid,
            result: Ok(json!({ "isIncomplete": true, "items": [{ "label": "seed_one" }] })),
        })
        .await
        .unwrap();
        resolve_parked(&runtime, &mut dispatcher).await;
        for typed in ["e", "d", "_", "o", "n"] {
            runtime.exec(&format!("v1:insert('{typed}')")).unwrap();
            crate::completion::sweep(runtime.lua(), None);
            dispatcher.drain_spawns(runtime.lua());
            // The wake between keystrokes, which is when a canceled gather
            // resumes and ends.
            for _ in 0..5 {
                drain(runtime.lua());
                let _ = dispatcher
                    .pump_blocking(runtime.lua(), Duration::from_millis(5))
                    .unwrap();
            }
        }
        let mut asked = Vec::new();
        let mut canceled = Vec::new();
        while let Ok(Some(message)) =
            tokio::time::timeout(Duration::from_millis(100), peer.recv()).await
        {
            match message {
                Message::Request { id, method, .. } if method == "textDocument/completion" => {
                    asked.push(match id {
                        RequestId::Number(n) => json!(n),
                        RequestId::String(s) => json!(s),
                    });
                }
                Message::Notification { method, params } if method == "$/cancelRequest" => {
                    canceled.push(params["id"].clone());
                }
                _ => {}
            }
        }
        assert_eq!(asked.len(), 5);
        assert_eq!(canceled, asked[..4], "all but the newest");
    }

    fn close_as_the_server_does(runtime: &LuaRuntime, view: ViewId) {
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            editor.close_view(view).unwrap();
        }
        crate::completion::forget_view(runtime.lua(), view);
        crate::panel::forget_view(runtime.lua(), view);
        crate::view::notify_view_closed(runtime.lua(), view);
    }

    /// Run `command` in a second view of the buffer, close that view while the
    /// request is out, answer it, and expect no error.
    async fn answered_after_its_window_closed(command: &str, method: &str, result: Value) {
        let (runtime, mut dispatcher, _dir, _root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        let v2 = open_view(&runtime, id, "v2");
        run_in(&runtime, &mut dispatcher, v2, command);
        let (rid, seen, _) = next_request(&mut peer, 2000).await.expect("a request");
        assert_eq!(seen, method, "control");
        ui_texts(&runtime);
        close_as_the_server_does(&runtime, v2);
        respond(&mut peer, rid, result).await;
        wake_for_a_while(&runtime, &mut dispatcher).await;
        assert_eq!(dispatcher.parked_count(), 0, "control: the command resumed");
        let messages = ui_texts(&runtime);
        assert_eq!(
            messages,
            Vec::<String>::new(),
            "staged {:?}",
            staged_counts(&runtime)
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hover_answered_after_its_window_closed_is_quiet() {
        answered_after_its_window_closed(
            "lsp-hover",
            "textDocument/hover",
            json!({"contents": "docs"}),
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signature_help_answered_after_its_window_closed_is_quiet() {
        answered_after_its_window_closed(
            "lsp-signature",
            "textDocument/signatureHelp",
            json!({"signatures": [{"label": "f(a)"}]}),
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn code_actions_answered_after_their_window_closed_are_quiet() {
        answered_after_its_window_closed(
            "lsp-code-action",
            "textDocument/codeAction",
            json!([{"title": "run it", "command": "test.cmd"}]),
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_definition_answered_after_its_window_closed_is_quiet() {
        let (runtime, mut dispatcher, _dir, root, id, mut peer) =
            ready_project(Duration::from_secs(60)).await;
        open_view(&runtime, id, "v1");
        let v2 = open_view(&runtime, id, "v2");
        run_in(&runtime, &mut dispatcher, v2, "lsp-definition");
        let (rid, seen, _) = next_request(&mut peer, 2000).await.expect("a request");
        assert_eq!(seen, "textDocument/definition", "control");
        ui_texts(&runtime);
        close_as_the_server_does(&runtime, v2);
        let uri = file_uri(&root.join("src").join("main.rs"));
        let at = json!({"uri": uri, "range": {"start": {"line": 0, "character": 3},
                                              "end": {"line": 0, "character": 7}}});
        respond(&mut peer, rid, json!([at])).await;
        wake_for_a_while(&runtime, &mut dispatcher).await;
        assert_eq!(dispatcher.parked_count(), 0, "control: the command resumed");
        assert_eq!(ui_texts(&runtime), Vec::<String>::new());
    }
}
