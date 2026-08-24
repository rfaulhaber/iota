//! LSP server registry, activation, and document sync (`docs/lsp.org`
//! L-4/L-7, slice LS-2).
//!
//! The mechanism/policy split: `iota-lsp` owns the wire (framing, the
//! actor pair, lifecycle); this module owns *which* servers exist and
//! *when* buffers talk to them. [`LspState`] app-data holds the Lua-fed
//! registry, running instances keyed `(server name, root)`, and the
//! per-buffer sync ledger `{ uri, opened, dirty, deadline,
//! last_flushed_version }`.
//!
//! Sync is debounced full text (L-4): edits are noticed by a
//! post-segment sweep ([`note_edits`]) that compares buffer versions
//! against the ledger — the buffer's mutation path itself stays
//! untouched — and arms a deadline plus a scheduler timer that rings
//! the doorbell. The wake path ([`drain`]) pumps instance events and
//! flushes due buffers; a flush is a `clone_box` snapshot handed to the
//! writer task, which renders it to JSON off the interactive thread.
//! [`flush_before_request`] is the request barrier: send ordering
//! through the writer queue is the only synchronization.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use camino::{Utf8Path, Utf8PathBuf};
use iota_core::buffer::BufferId;
use iota_core::editor::Editor;
use iota_lsp::instance::{Event, Lifecycle, ServerInstance};
use iota_lsp::transport::{ChildTransport, Transport};
use iota_lsp::uri::file_uri;
use mlua::{IntoLuaMulti, Lua, LuaSerdeExt};
use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::buffer::BufferHandle;
use crate::diagnostics;
use crate::scheduler::Scheduler;
use crate::syntax;

/// Debounce between an edit and its `didChange` flush. Provisional per
/// L-4 — to be measured against rust-analyzer dogfooding before pinning
/// (servers debounce analysis internally, so finer granularity buys
/// nothing).
pub const LSP_SYNC_DEBOUNCE: Duration = Duration::from_millis(150);

/// The doorbell rung by the flush timer (the `syntax_jobs` waker shape).
type Waker = Arc<dyn Fn() + Send + Sync>;

/// How ensure turns a registered spec into a byte pipe. Production is
/// [`ChildTransport::spawn`]; tests substitute the in-memory scripted
/// peer — the L-1 trait's payoff.
pub type TransportFactory =
    Box<dyn Fn(&str, &[String], &Utf8Path) -> std::io::Result<Box<dyn Transport>> + Send>;

/// A server registration (`iota.lsp.register`): pure Lua-fed policy.
struct ServerSpec {
    name: String,
    cmd: String,
    args: Vec<String>,
    languages: Vec<String>,
    root_markers: Vec<String>,
    settings: Option<Value>,
}

/// One running server: the `(name, root)`-keyed instance (L-7) and the
/// buffers attached to it.
struct Instance {
    name: String,
    root: Utf8PathBuf,
    server: ServerInstance,
    buffers: Vec<BufferId>,
}

/// Per-buffer sync ledger (L-4/§5). `opened` stays false until the
/// instance reaches `Ready` — `didOpen` follows `initialized`, snapshot
/// taken at send time so nothing typed while the server booted is lost.
struct BufferSync {
    instance: u64,
    uri: String,
    language_id: String,
    opened: bool,
    dirty: bool,
    deadline: Option<Instant>,
    last_flushed_version: u64,
}

struct LspState {
    scheduler: Arc<Scheduler>,
    handle: tokio::runtime::Handle,
    waker: Mutex<Waker>,
    factory: TransportFactory,
    debounce: Duration,
    registry: Vec<ServerSpec>,
    instances: HashMap<u64, Instance>,
    next_instance: u64,
    sync: HashMap<BufferId, BufferSync>,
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

/// [`install`] with an explicit debounce and transport factory — tests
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
        registry: Vec::new(),
        instances: HashMap::new(),
        next_instance: 0,
        sync: HashMap::new(),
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

/// Drain inbound server traffic and flush due buffers. Called by the
/// server on each doorbell wake; never blocks. Returns the buffers whose
/// diagnostics changed — the server renders their windows (the
/// `syntax_jobs::install_ready` shape).
pub fn drain(lua: &Lua) -> Vec<BufferId> {
    pump_instances(lua);
    flush_due(lua);
    diagnostics::take_repaint(lua)
}

/// The post-segment sweep: derive `dirty` from a version mismatch and
/// arm the flush deadline (invariant #3's mutation path stays
/// untouched; a handful of u64 compares per segment is the entire
/// keystroke cost). One timer job covers each sweep's newly dirty
/// buffers — they share a deadline by construction.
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
        let waker = state.waker.lock().clone();
        let debounce = state.debounce;
        state.scheduler.spawn(move |_cancel| async move {
            tokio::time::sleep(debounce).await;
            waker();
            Ok(())
        });
    }
}

/// The request barrier (L-4): flush this buffer now if its text has
/// moved past the last flush — send ordering through the writer queue
/// makes the request see current text without locks. LS-4's request
/// shims call this before every send; `didSave` and detach use it too.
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
    // Publish installs mint marks (mutable editor) and cross into Lua for
    // style policy; both are incompatible with the borrows this loop holds,
    // so inbound diagnostics are collected here and installed after.
    let mut publishes: Vec<(BufferId, Value, bool)> = Vec::new();
    let mut cleared: Vec<BufferId> = Vec::new();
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
                    // The deferred didOpen wave: snapshot at send time,
                    // so edits made while the server booted are simply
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
                    // L-10 detach: attached buffers go server-less and
                    // inert, their diagnostics cleared below; no
                    // auto-restart — `:lsp-restart` re-ensures.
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
                Event::Response { token, .. } => {
                    // No request layer until LS-4.
                    log::debug!("lsp: dropping response for {token:?}");
                }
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
                            code: -32601,
                            message: format!("iota does not handle {method}"),
                            data: None,
                        }),
                    );
                }
            }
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
/// the buffer's *current* text (§6's stale-buffer drop): the target must be
/// an open attachment, the publish's version (when carried) must be the
/// last flushed one, and the buffer must not have typed ahead of that
/// flush. A dropped publish leaves the previous set painted — its marks
/// have remapped across the edits — and the next debounced flush provokes
/// a fresh publish, so staleness is bounded by the debounce plus server
/// think time.
fn gate_publish(
    editor: &Editor,
    sync: &HashMap<BufferId, BufferSync>,
    server: &ServerInstance,
    mut params: Value,
) -> Option<(BufferId, Value, bool)> {
    let uri = params["uri"].as_str()?;
    let (&id, entry) = sync.iter().find(|(_, entry)| entry.uri == uri)?;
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

/// The typed `diagnostics-updated` event (§3's wake handler): fired after
/// an installed publish so statuslines and extensions can react without
/// polling. Hook policy being absent (headless embeddings) is fine.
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
        detach_entry(state, &editor, id);
        // The buffer is gone, and its marks with it: forget the record
        // rather than clearing it (nothing shows it, nothing repaints).
        diagnostics::remove(lua, id);
    }
}

/// Flush one buffer if its text moved past the last flush. LSP version
/// = buffer version at flush (L-4's 1:1 mapping over flushed states).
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
/// after the last change), then `didClose`, then forget the ledger row.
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
}

// ── Ensure / activation ──────────────────────────────────────────────

pub(crate) enum EnsureOutcome {
    /// Attached (now or already) to this named server.
    Attached(String),
    /// Nothing applies — no language, no path, or no registered server;
    /// any previous attachment was closed.
    Detached,
    /// Environmental failure starting the server (§9: `nil, err`).
    Failed { code: &'static str, message: String },
}

/// Resolve `(registered server, root)` for this buffer and attach it,
/// starting or reusing the `(name, root)` instance (L-7). Idempotent:
/// re-ensuring an unchanged attachment is a no-op; a changed language,
/// path, or root closes the old attachment first. A buffer with no
/// language/path/matching spec detaches.
pub(crate) fn ensure_buffer(lua: &Lua, id: BufferId) -> EnsureOutcome {
    let language = syntax::language_of(lua, id);
    let (path, workspace_root) = {
        let Some(editor) = lua.app_data_ref::<Editor>() else {
            return EnsureOutcome::Detached;
        };
        let path = editor
            .buffer(id)
            .and_then(|b| b.file_path().map(|p| p.to_owned()));
        let root = editor
            .workspace(editor.default_workspace())
            .and_then(|w| w.root().map(|r| r.to_owned()));
        (path, root)
    };
    let Some(mut state) = lua.app_data_mut::<LspState>() else {
        return EnsureOutcome::Detached;
    };
    let state = &mut *state;

    let desired = language.as_ref().and_then(|language| {
        let path = path?;
        let spec_idx = state
            .registry
            .iter()
            .position(|s| s.languages.iter().any(|l| l == language))?;
        let path = absolutize(path, workspace_root.as_deref());
        let start = path
            .parent()
            .map(|p| p.to_owned())
            .unwrap_or_else(|| Utf8PathBuf::from("/"));
        let root = resolve_root(
            &start,
            &state.registry[spec_idx].root_markers,
            workspace_root.as_deref(),
        );
        Some((spec_idx, root, file_uri(&path), language.clone()))
    });

    let Some((spec_idx, root, uri, language)) = desired else {
        if state.sync.contains_key(&id)
            && let Some(mut editor) = lua.app_data_mut::<Editor>()
        {
            detach_entry(state, &editor, id);
            // A server-less buffer shows no squiggles (L-10); the waker
            // ring gets the cleared windows repainted on the next drain.
            if diagnostics::clear(lua, &mut editor, id) {
                (state.waker.lock().clone())();
            }
        }
        return EnsureOutcome::Detached;
    };
    let spec_name = state.registry[spec_idx].name.clone();

    if let Some(entry) = state.sync.get(&id) {
        let unchanged = entry.uri == uri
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
                },
            );
            iid
        }
    };

    state.sync.insert(
        id,
        BufferSync {
            instance: iid,
            uri,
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
pub(crate) fn did_save_for(lua: &Lua, id: BufferId) {
    flush_before_request(lua, id);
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

/// Drop this buffer's instance (killing a live server) and re-ensure
/// every buffer that was attached to it — the `:lsp-restart` verb
/// (L-10's manual recovery; there is no automatic one).
pub(crate) fn restart_for(lua: &Lua, id: BufferId) -> Option<String> {
    let (orphans, waker) = {
        let mut state = lua.app_data_mut::<LspState>()?;
        let iid = state.sync.get(&id)?.instance;
        let instance = state.instances.remove(&iid)?;
        for buffer in &instance.buffers {
            state.sync.remove(buffer);
        }
        log::info!("lsp: restarting {} ({})", instance.name, instance.root);
        (instance.buffers, state.waker.lock().clone())
        // `instance` drops here: tasks abort, the kill switch fires.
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
    for buffer in orphans {
        if let EnsureOutcome::Attached(attached) = ensure_buffer(lua, buffer) {
            name = Some(attached);
        }
    }
    name
}

// ── Helpers ──────────────────────────────────────────────────────────

fn version_i32(version: u64) -> i32 {
    i32::try_from(version).unwrap_or(i32::MAX)
}

fn absolutize(path: Utf8PathBuf, workspace_root: Option<&Utf8Path>) -> Utf8PathBuf {
    if path.is_absolute() {
        return path;
    }
    match workspace_root {
        Some(root) => root.join(path),
        None => path,
    }
}

/// Walk `root_markers` up from the file's directory; first hit wins.
/// No marker anywhere falls back to the workspace root (SR-6's cwd
/// rule), then to the file's own directory.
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

/// The negotiated capability set (§4): utf-8 offered first (L-5), sync
/// kind Full, `willSaveWaitUntil` declined on values (L-12), and the
/// Phase 9 feature set declared so LS-4/LS-5 need no renegotiation.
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
                "codeAction": {},
            },
            "workspace": { "symbol": {}, "workspaceFolders": true },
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
                let Some(path) = buffer.file_path().map(|p| p.to_string()) else {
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
                Some(name) => name.into_lua_multi(lua),
                None => lsp_failure(
                    lua,
                    "no_server",
                    "no language server attached to this buffer".to_owned(),
                ),
            }
        })?,
    )?;

    lsp.set(
        "__did_save",
        lua.create_function(|lua, buffer: mlua::AnyUserData| {
            let id = buffer.borrow::<BufferHandle>()?.id();
            did_save_for(lua, id);
            Ok(())
        })?,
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

    /// Quote `s` as a Lua string literal. Tempdir paths on Windows carry
    /// backslashes (and canonicalize's `\\?\` verbatim prefix), which a bare
    /// interpolation turns into invalid Lua escape sequences.
    fn lua_str(s: &str) -> String {
        format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
    }

    /// Create a buffer with `path`, expose it to Lua as global `name`,
    /// and fire `buffer-open` — the real activation path: mode detection
    /// attaches the rust grammar, then the lsp-ensure tail runs.
    fn open_rust_buffer(runtime: &LuaRuntime, path: &Utf8Path, name: &str) -> BufferId {
        let lua = runtime.lua();
        let id = {
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            let id = editor.create_buffer_from_text("fn main() {}\n");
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

    /// Answer `initialize`, returning its params for assertions.
    async fn answer_initialize(peer: &mut ScriptedPeer) -> Value {
        let Message::Request { id, method, params } = recv_msg(peer).await else {
            panic!("expected the initialize request");
        };
        assert_eq!(method, "initialize");
        peer.send(Message::Response {
            id,
            result: Ok(serde_json::json!({"capabilities": {}})),
        })
        .await
        .unwrap();
        params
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

    /// The full opening dance: register, open, handshake, drain — up to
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
        let (runtime, dispatcher, spawns) = setup(debounce);
        let (dir, root) = project_dir();
        register_rust_analyzer(&runtime);
        let id = open_rust_buffer(&runtime, &root.join("src/main.rs"), "b1");
        let mut spawn = spawns.try_recv().expect("ensure should spawn a server");
        assert_eq!(spawn.root, root);
        answer_initialize(&mut spawn.peer).await;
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
        let file = root.join("src/main.rs");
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
        // text, versioned at the buffer's version at flush time (L-4).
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
        // No sweep, no deadline — the barrier works off the version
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
        // The pending change precedes the save announcement (L-4's
        // flush-on-didSave ordering).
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
        let old_uri = file_uri(&root.join("src/main.rs"));
        let new_path = root.join("src/lib.rs");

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
        open_rust_buffer(&runtime, &root.join("src/main.rs"), "b1");
        let mut spawn = spawns.try_recv().unwrap();
        answer_initialize(&mut spawn.peer).await;
        drain_until_ready(&runtime).await;

        // Second buffer, same root: no new spawn, its didOpen rides the
        // existing instance.
        open_rust_buffer(&runtime, &root.join("src/other.rs"), "b2");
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
        open_rust_buffer(&runtime, &root2.join("src/main.rs"), "b3");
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
        open_rust_buffer(&runtime, &root.join("src/main.rs"), "b1");
        let spawn = spawns.try_recv().unwrap();
        assert_eq!(spawn.root, root, "SR-6's cwd rule is the fallback");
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
        // Editing a detached buffer flushes nothing and panics nothing.
        edit_buffer(&runtime, id, "z");
        note_edits(runtime.lua());
        drain(runtime.lua());

        // L-10: recovery is manual. Restart re-runs ensure for the
        // instance's buffers against a fresh spawn.
        let spawns = restart_spawns(&runtime);
        let name = restart_for(runtime.lua(), id);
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
        let id = open_rust_buffer(&runtime, &root.join("src/main.rs"), "b1");
        // The hook path swallowed the error into the message area; the
        // direct call classifies it (§9: environmental → nil, err).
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

    // ── LS-3: diagnostics ────────────────────────────────────────────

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

        let uri = file_uri(&root.join("src/main.rs"));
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
        let uri = file_uri(&root.join("src/main.rs"));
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
        // still drops, because its positions describe text the buffer has
        // already left behind. The next flush's publish lands.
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
        let uri = file_uri(&root.join("src/main.rs"));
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
        // L-10: a server-less buffer shows no squiggles, and the clear is
        // reported so its windows repaint clean.
        assert_eq!(repainted, vec![id]);
        runtime
            .exec("assert(#b1:diagnostics() == 0, 'exit must clear diagnostics')")
            .unwrap();
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        assert_eq!(editor.buffer(id).unwrap().mark_count(), 0, "marks freed");
    }
}
