//! The keymap / state layer: turn keys (or committed text, or a named command)
//! into dispatched commands, through Lua.
//!
//! It covers multi-token tries, per-view pending state, priority resolution
//! with `when`/fallthrough, count prefixes, and the ambiguity timeout
//! (docs/keymap-state-mode.org). The work is split between Rust and Lua:
//!
//! - **Rust holds the cross-keystroke state machine** ([`InputRouter`]): the
//!   per-view pending token sequence, the accumulated count, and the timeout
//!   deadline. These outlive a single key, so they are kept here beside the
//!   [`Dispatcher`], in the VM's app data ([`RouterState`]), where the
//!   read-only `iota.keymap.pending` accessor can see them
//!   (docs/keybinding_packages.org).
//! - **Lua does the trie walk** (`iota.keymap.walk`): given the candidate maps
//!   (the active state's keymap, then the base map) and the pending tokens, it
//!   reports *facts*, namely whether there is a complete binding here (`run`),
//!   whether there is a longer one (`more`), and what the state's fallback is.
//!   The router then decides to dispatch now, wait for more keys, or flush.
//!
//! The ambiguity timeout is a deadline, not a background timer: an armed
//! pending sequence records `Instant + timeout`, the server blocks with
//! `recv_deadline`, and on expiry the router re-walks the sequence and dispatches
//! the shorter complete binding (or flushes to the fallback). Re-walking from the
//! authoritative pending state removes the staleness problem a fire-and-forget
//! timer would have, because there are no stray signals to invalidate.
//!
//! Register selection (`"a`) is kept in the pending state like the count: a
//! state with `register = "prefix"` lets `"` await a single-character register
//! name, delivered to the next command as `ctx.register`.
//!
//! which-key (docs/help.org) is a second deadline on the same entry: armed
//! whenever the entry waits for a key, folded into the same `next_deadline`
//! minimum, and fired through `iota.keymap.__which_key`, which paints the
//! prefix's continuations on the panel. The panel closes wherever the entry
//! changes or ends, so the router is the only place that closes it. When the
//! hint is showing for a prefix with no binding of its own, that prefix's
//! ambiguity timeout is canceled. There is nothing left to disambiguate, so the
//! hint waits for its key and is not dropped while the user is reading it.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use iota_core::editor::Editor;
use iota_core::view::ViewId;
use mlua::{Function, Lua, Table, Value};

use crate::buffer::BufferHandle;
use crate::command::Dispatcher;
use crate::state::StateTransitions;
use crate::view::ViewHandle;

/// Default ambiguity-timeout window. Configurable per [`InputRouter`].
const DEFAULT_TIMEOUT_MS: u64 = 500;

/// Upper bound on state-hook drain rounds per command: a pair of hooks that
/// transition into each other cannot hang input; the excess is logged.
const MAX_HOOK_DRAIN: usize = 32;

/// Install the neutral keymap surface: the `iota.state`/`iota.keymap` registries
/// and trie walk, the operator/motion/text-object framework, and the minimal
/// modeless baseline. **No paradigm is imposed**: `normal` mode, operators,
/// etc. come from an opt-in package (see [`install_vim`]).
///
/// Requires `iota`, `iota.command` (from
/// [`Dispatcher::install`](crate::command::Dispatcher::install)), and
/// `iota.status` (from [`ui::install`](crate::ui::install)) to already exist.
pub fn install(lua: &Lua) -> mlua::Result<()> {
    // The state-transition queue backs `on_enter`/`on_exit` hooks; it must
    // exist before any `view:set_state` runs. It also installs the
    // `ModeChanges` mirror the router feeds below.
    crate::state::install(lua);
    // Server-initiated request queue + `iota.clipboard.write`.
    // `iota.clipboard.read`/`iota.prompt` come from command.lua (Dispatcher::install,
    // which the server and tests run before this); the install is order-safe.
    crate::client_request::install(lua)?;
    // The file-IO staging map backing `iota.io.save`/`iota.io.edit` (the `save`/
    // `edit` commands' async effect path, docs/async-loop.org). Installed with
    // the other per-runtime queues, so the server and tests get it from one
    // bootstrap.
    crate::io_effects::install(lua)?;
    // `iota.paths` (docs/workspaces_sessions.org): the key hash is always
    // there; the two directories arrive from the binary, if at all.
    crate::paths::install(lua)?;
    // `iota.syntax` (engine accessors) must exist before core/syntax.lua
    // layers its policy onto it.
    crate::syntax::install(lua)?;
    // The completion engine privates (`iota.completion.__*`, sessions +
    // panel data): before CORE_COMPLETION wraps them. Self-contained (no
    // scheduler, no transport), so it installs unconditionally.
    crate::completion::register_bindings(lua)?;
    // The generic panel store and its privates (`iota.panel.__*`,
    // docs/help.org): beside the completion engine it consults first, before
    // CORE_PANEL wraps them.
    crate::panel::install(lua)?;
    // The parked buffer-word scan's staging map, and the byte threshold the
    // source reads to pick its tier (docs/completion.org). Like the
    // engine bindings it needs no scheduler of its own, because the
    // dispatcher's `word_scan` arm runs the job, so it too installs
    // unconditionally.
    crate::word_jobs::install(lua)?;
    load_runtime_file(lua, "core/keymap.lua", CORE_KEYMAP)?;
    // The per-view pending map and its read-only Lua accessor: after
    // CORE_KEYMAP created `iota.keymap`, before anything can feed a key.
    install_router_state(lua)?;
    // The neutral word/line scanner: no dependency on anything above,
    // but every package (vim, cua) that follows needs `iota.text` in place.
    // Its Rust half (the grapheme split, docs/text-units.org) goes first
    // so the scanner file layers onto it.
    crate::text::install(lua)?;
    load_runtime_file(lua, "core/text.lua", CORE_TEXT)?;
    // The state-file codec: pure Lua over the standard library, no
    // dependency on anything above; the session module and anything else
    // that writes under `iota.paths.state` read through it.
    load_runtime_file(lua, "core/serialize.lua", CORE_SERIALIZE)?;
    // The hook bus is a neutral tool with no keymap dependency; it only needs
    // the `iota` global (and `iota.message` for error isolation, from
    // ui::install). Load it before BASE, whose `edit` command fires `buffer-open`.
    load_runtime_file(lua, "core/hook.lua", CORE_HOOK)?;
    // `iota.display.__touch` (docs/display.org), which the mode and
    // settings modules below call on every change.
    crate::display::install(lua)?;
    // The mode framework subscribes to `buffer-open` and fires `mode-enter`/
    // `mode-exit`, so it needs the hook bus loaded above; its bundled language
    // modes (BASE_MODES) load after BASE.
    load_runtime_file(lua, "core/mode.lua", CORE_MODE)?;
    // The settings hierarchy: resolution reads active modes (CORE_MODE), and
    // CORE_SYNTAX below defines the `indent_width` setting through it.
    load_runtime_file(lua, "core/settings.lua", CORE_SETTINGS)?;
    // The two settings a window's hints come from, over the registry above.
    load_runtime_file(lua, "core/display.lua", CORE_DISPLAY)?;
    // The input-history rings (docs/search.org): a dependency-free
    // primitive the command line and the search state both consume, so it
    // loads before either.
    load_runtime_file(lua, "core/history.lua", CORE_HISTORY)?;
    // After CORE_KEYMAP: the command-line state needs `iota.state`/`iota.keymap`
    // (loaded above) and `iota.command.run` (from Dispatcher::install, earlier).
    load_runtime_file(lua, "core/commandline.lua", CORE_COMMANDLINE)?;
    load_runtime_file(lua, "core/operator.lua", CORE_OPERATOR)?;
    load_runtime_file(lua, "core/cursors.lua", CORE_CURSORS)?;
    // The search toolbox (docs/search.org): the query builder plus the
    // incremental-search session/state and its commands. Needs `iota.state`/
    // `iota.command` (CORE_KEYMAP + dispatcher) and CORE_HISTORY above.
    load_runtime_file(lua, "core/search.lua", CORE_SEARCH)?;
    // The window/split module: after CORE_CURSORS, before BASE. It defines
    // the neutral `split`/`vsplit`/`close-window`/`focus-next` commands and emits
    // layouts through `iota.window.__emit` (installed by ui::install, run earlier).
    load_runtime_file(lua, "core/window.lua", CORE_WINDOW)?;
    // Project-wide search (docs/search.org): the streaming consumer command,
    // the results window, and the `search-results` mode. Needs the mode
    // framework (CORE_MODE), the search config (CORE_SEARCH), and the window
    // tree (CORE_WINDOW) above.
    load_runtime_file(lua, "core/project.lua", CORE_PROJECT)?;
    // Workspace policy (docs/workspaces_sessions.org): placement,
    // detection and the command family, over the settings registry, the
    // window tree and the results session loaded above.
    load_runtime_file(lua, "core/workspace.lua", CORE_WORKSPACE)?;
    // Sessions (docs/workspaces_sessions.org): the by-path position store,
    // save and restore, and their hooks, over the window tree and workspace
    // policy above, the history rings (CORE_HISTORY) and the state codec
    // (CORE_SERIALIZE).
    load_runtime_file(lua, "core/session.lua", CORE_SESSION)?;
    // External-change and crash-recovery policy (docs/workspaces_sessions.org):
    // the default `file-changed` handler, the `reload` family and the recovery
    // journal's offers and commands, over the window module's
    // `iota.buffer.reload` and the settings registry above.
    load_runtime_file(lua, "core/recovery.lua", CORE_RECOVERY)?;
    // Explainable keys and the registry browsers
    // (docs/keybinding_packages.org): over the results session (CORE_PROJECT),
    // the settings registry and the command registry, all loaded above.
    load_runtime_file(lua, "core/introspect.lua", CORE_INTROSPECT)?;
    // Help (docs/help.org): the index, apropos and the describe/list family
    // over every registry above and the results fill (CORE_PROJECT); after
    // CORE_INTROSPECT, whose `describe-key` its key rows open.
    load_runtime_file(lua, "core/help.lua", CORE_HELP)?;
    load_runtime_file(lua, "core/syntax.lua", CORE_SYNTAX)?;
    // The Lua layer of the generic panel: validation and the geometry settings
    // over the engine store installed above. Before CORE_COMPLETION and
    // CORE_LSP, whose producers display through it.
    load_runtime_file(lua, "core/panel.lua", CORE_PANEL)?;
    // Completion policy (docs/completion.org): the source registry, session
    // verbs, the completion-category keymap layer, and the buffer-word
    // source. Needs `iota.mode` (the category slot), `iota.command`, and the
    // engine privates installed above. Before CORE_LSP so the LSP source can
    // register against it at load time.
    load_runtime_file(lua, "core/completion.lua", CORE_COMPLETION)?;
    // LSP policy (docs/lsp.org): needs the hook bus (buffer-open /
    // buffer-save tails) and `iota.command`. Its engine layer
    // (`iota.lsp.__*`) is installed separately by the server via
    // `lsp::install`; without it these wrappers are inert and fail softly.
    load_runtime_file(lua, "core/lsp.lua", CORE_LSP)?;
    load_runtime_file(lua, "base/init.lua", BASE)?;
    // The bundled `rust`/`lua` language modes: after BASE (they call
    // `iota.mode.define` from CORE_MODE) and after CORE_SYNTAX (their `enter`
    // attaches a grammar). Highlighting and indent then use the existing
    // machinery.
    load_runtime_file(lua, "base/modes.lua", BASE_MODES)?;
    // The core is loaded: from here `iota.hook.add` on an undeclared event
    // logs. The sweep reports any core module that subscribed to an event no
    // module declared, so load order never has to put a declaration ahead of
    // its first subscriber.
    lua.load("iota.hook.__finish_bootstrap()")
        .set_name("=keymap::install")
        .exec()?;
    Ok(())
}

/// Run one embedded runtime file with `iota.__loading` set to `source`, the
/// label `iota.command.define` stamps on every command the chunk defines
/// (docs/help.org). The chunk is also named after it, so a load error reads
/// `core/keymap.lua:12:` rather than `[string "..."]`.
pub(crate) fn load_runtime_file(lua: &Lua, source: &str, code: &str) -> mlua::Result<()> {
    let iota: Table = lua.globals().get("iota")?;
    iota.set("__loading", source)?;
    let result = lua.load(code).set_name(format!("={source}")).exec();
    iota.set("__loading", Value::Nil)?;
    result
}

/// Load a keybinding package: each chunk with `iota.__loading` set to the
/// package name, so a command the package defines reports the package as its
/// source, and the name appended to `iota.__packages`, which is the load-order
/// record the help index reads for the active package.
fn load_package(lua: &Lua, package: &str, chunks: &[(&str, &str)]) -> mlua::Result<()> {
    let iota: Table = lua.globals().get("iota")?;
    iota.set("__loading", package)?;
    let mut result = Ok(());
    for (file, code) in chunks {
        result = lua.load(*code).set_name(format!("={file}")).exec();
        if result.is_err() {
            break;
        }
    }
    iota.set("__loading", Value::Nil)?;
    result?;
    let packages = match iota.get::<Option<Table>>("__packages")? {
        Some(packages) => packages,
        None => {
            let packages = lua.create_table()?;
            iota.set("__packages", packages.clone())?;
            packages
        }
    };
    packages.push(package)
}

/// Load the opt-in vim package: the `normal`/`operator-pending` states, WORD
/// motions, text objects, operators, and bindings, all over the neutral core.
/// Its siblings, the cua and emacs packages, load the same way.
pub fn install_vim(lua: &Lua) -> mlua::Result<()> {
    // The ex module after the states it serves (docs/keybinding_packages.org):
    // its parse is what the `:` binding hands the command line.
    load_package(lua, "vim", &[("vim/init.lua", VIM), ("vim/ex.lua", VIM_EX)])
}

/// Load the cua package: the modeless CUA/nano/vscode model, and the default
/// when no configuration loads. Like [`install_vim`] it redefines the `insert`
/// state, here as a selection-replacing one, and keeps a shift-arrow/clipboard
/// chord set entirely in that state's keymap. A sibling package, loaded the
/// same way.
pub fn install_cua(lua: &Lua) -> mlua::Result<()> {
    load_package(lua, "cua", &[("cua/init.lua", CUA)])
}

/// Load the opt-in emacs package (docs/keybinding_packages.org): a second
/// modeless package on the cua template, with one `insert` state whose
/// prefixes wait forever, the universal argument, the mark and kill ring, all
/// in that state's keymap. A sibling package, loaded the same way.
pub fn install_emacs(lua: &Lua) -> mlua::Result<()> {
    load_package(lua, "emacs", &[("emacs/init.lua", EMACS)])
}

/// Load the surround package (docs/releasing.org): the commands, text objects
/// and pair registry over whichever keybinding package is loaded. It binds
/// nothing, so it is not a keybinding package: it is kept out of
/// `iota.__packages`, whose last entry is the package the help index describes,
/// and loaded with `iota.__loading` set so its commands report it as their
/// source.
pub fn install_surround(lua: &Lua) -> mlua::Result<()> {
    let iota: Table = lua.globals().get("iota")?;
    iota.set("__loading", "surround")?;
    let result = lua.load(SURROUND).set_name("=surround/init.lua").exec();
    iota.set("__loading", Value::Nil)?;
    result
}

/// Register the compiled-in packages as `require`-able modules
/// (`package.preload`), so a user's `init.lua` chooses paradigms with
/// `require("vim")` and extensions with `require("surround")`. The
/// loader runs the same source `install_vim` does; `require` runs it once and
/// caches the result.
pub fn register_packages(lua: &Lua) -> mlua::Result<()> {
    let preload: Table = lua.globals().get::<Table>("package")?.get("preload")?;
    preload.set("vim", lua.create_function(|lua, ()| install_vim(lua))?)?;
    preload.set("cua", lua.create_function(|lua, ()| install_cua(lua))?)?;
    preload.set("emacs", lua.create_function(|lua, ()| install_emacs(lua))?)?;
    preload.set(
        "surround",
        lua.create_function(|lua, ()| install_surround(lua))?,
    )?;
    Ok(())
}

/// Per-view pending input: the token sequence built so far, its parallel
/// printable texts (for flushing to a self-insert fallback), an accumulated
/// count prefix, a register selection, and the ambiguity-timeout deadline once
/// armed.
#[derive(Debug, Default)]
struct Pending {
    tokens: Vec<String>,
    texts: Vec<Option<String>>,
    count: Option<u32>,
    /// A count accumulated *before* the register prefix (`3"a2dd`). vim
    /// multiplies the counts on either side of `"reg`; it is stashed here when
    /// the register name is delivered so later digits accumulate fresh in
    /// `count`, and the two multiply at dispatch.
    count_before_register: Option<u32>,
    register: Option<String>,
    /// Set between `"` and the register-name key that follows it.
    awaiting_register: bool,
    /// A binding that captured the next key as a literal argument: `m`,
    /// `` ` ``, `'`, … The next token is delivered to it as `ctx.arg`.
    awaiting_arg: Option<Function>,
    /// Set when the sequence is an incomplete prefix awaiting disambiguation.
    deadline: Option<Instant>,
    /// The which-key deadline (docs/help.org): armed beside `deadline` whenever
    /// the entry waits for a key — a prefix, a capture's argument, a register
    /// name — and taken when it fires, so it fires once. The panel it opens
    /// closes with the entry.
    which_key: Option<Instant>,
    /// The pending prefix has no complete binding of its own (`more` without
    /// `run`): the timeout could only drop it. Once which-key has painted
    /// such a prefix there is nothing to disambiguate, so the timeout is
    /// canceled and the hint waits for its key; an ambiguous node (`d`
    /// against `dd`) keeps its timeout and the hint closes when it fires.
    pure_prefix: bool,
    /// The connection that armed this sequence. Recorded alongside the deadline
    /// so a command dispatched by
    /// [`fire_next_due`](InputRouter::fire_next_due) on timeout carries the same
    /// `ctx.client` the live keystroke would have, and so the server can drain
    /// that firing's effects as this connection's segment.
    client: u64,
}

impl Pending {
    fn is_idle(&self) -> bool {
        self.tokens.is_empty()
            && self.count.is_none()
            && self.count_before_register.is_none()
            && self.register.is_none()
            && !self.awaiting_register
            && self.awaiting_arg.is_none()
    }
}

/// Every view's pending input, kept in the Lua VM's app data so the
/// read-only `iota.keymap.pending` accessor can see the same map the router
/// writes. The router borrows it only in short scopes that call no Lua (never
/// across the trie walk, a dispatch, or a state hook), because app data is a
/// per-type `RefCell`: a Lua function reading the map while the router held a
/// mutable borrow would panic. Every method below reads what it needs under
/// one borrow, drops it, then calls Lua.
#[derive(Default)]
pub struct RouterState {
    pending: HashMap<ViewId, Pending>,
    /// The keys each armed client has typed since `iota.keymap.record(ctx,
    /// true)` (docs/keybinding_packages.org): tokens only, appended by
    /// [`InputRouter::feed_key`] after the key has resolved, so the key that
    /// arms and the key that disarms are never part of the recording. Keyed by
    /// client, since a switch of buffer or window is a switch of view.
    recording: HashMap<u64, Vec<String>>,
    /// Tokens queued by `iota.keymap.inject`, each naming its view, in one
    /// FIFO so a replay is deterministic across views. The server drains it
    /// after the segment that queued it ([`InputRouter::drain_injection`]).
    injection: VecDeque<(ViewId, String)>,
}

/// The macro bound: both the most tokens the injection queue holds and
/// the most one drain feeds. A replay is synchronous input, so the budget is
/// what keeps a recursive macro (`@a` inside `a`) from hanging the loop: at
/// ~40µs a keystroke it is well under a second of blocking.
pub const MACRO_LIMIT: usize = 10_000;

/// The text a replayed token self-inserts: an unmodified printable key's
/// token is the character itself (the server's `key_token` /
/// `printable_text` pair agree on that), every other token — a named key, a
/// modified one — inserts nothing.
fn token_text(token: &str) -> Option<&str> {
    (token.chars().count() == 1).then_some(token)
}

fn router_state(lua: &Lua) -> mlua::Result<mlua::AppDataRefMut<'_, RouterState>> {
    lua.app_data_mut::<RouterState>()
        .ok_or_else(|| mlua::Error::external("router state not installed"))
}

/// The view whose pending sequence has the earliest deadline of those past at
/// `now`, and the connection that armed it.
fn next_due(lua: &Lua, now: Instant) -> mlua::Result<Option<(ViewId, u64)>> {
    let router = router_state(lua)?;
    let due = router
        .pending
        .iter()
        .filter(|(_, p)| p.deadline.is_some_and(|d| d <= now))
        .min_by_key(|(_, p)| p.deadline)
        .map(|(&view, p)| (view, p.client));
    Ok(due)
}

/// The panel producer which-key paints as.
const WHICH_KEY: &str = "which-key";

/// Close the which-key panel on `view`, if one shows. Idempotent and free
/// when nothing shows (no epoch bump), so every path that changes a pending
/// entry can call it unconditionally.
fn close_which_key(lua: &Lua, view: ViewId) {
    crate::panel::close(lua, view, WHICH_KEY);
}

/// Drop `view`'s pending entry and the which-key panel it may have opened. This
/// is the one close path for a sequence that ended: the panel lasts exactly as
/// long as the entry.
fn forget_pending(lua: &Lua, view: ViewId) -> mlua::Result<()> {
    router_state(lua)?.pending.remove(&view);
    close_which_key(lua, view);
    Ok(())
}

/// The largest count a prefix can express; digits past it change nothing. vim's
/// own limit: high enough to name any line of any file (`{count}G`), and low
/// enough that a package can multiply one by another, or by a window's
/// height, in Lua's integers. It does not bound what a command does with the
/// count. Each counted loop handles that itself: it stops at the first step
/// that moves nothing, so its cost depends on the text and not on the count.
const MAX_COUNT: u32 = 99_999_999;

/// Multiply the counts on either side of a register prefix. Absent
/// factors are 1, but if *both* are absent the result stays `None` so
/// "no count was given" remains distinguishable from an explicit `1`.
fn combine_counts(before: Option<u32>, after: Option<u32>) -> Option<u32> {
    match (before, after) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(1).saturating_mul(b.unwrap_or(1)).min(MAX_COUNT)),
    }
}

/// The cross-keystroke input state machine: drives resolution of each view's
/// pending sequence (in [`RouterState`]) through the Lua trie walk and the
/// [`Dispatcher`]. The router itself holds only policy (the timeout window).
pub struct InputRouter {
    timeout: Duration,
}

impl Default for InputRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl InputRouter {
    pub fn new() -> Self {
        Self::with_timeout_ms(DEFAULT_TIMEOUT_MS)
    }

    /// Build a router with a custom ambiguity-timeout window (tests use a short
    /// one).
    pub fn with_timeout_ms(ms: u64) -> Self {
        Self {
            timeout: Duration::from_millis(ms),
        }
    }

    /// Resolve and dispatch `token` (a canonical key token) in `view`'s
    /// context, accumulating into the pending sequence as needed.
    ///
    /// `text` is the printable string a self-inserting fallback should commit
    /// (the character for an unmodified `Char` key), or `None`.
    ///
    /// A client armed by `iota.keymap.record` gets the token appended to its
    /// recording once the key has been handled, whatever the key did (a raise
    /// included), but only when the client was also armed before the key. So the
    /// key that starts a recording and the key that stops it are left out, and
    /// packages need no trimming (docs/keybinding_packages.org).
    pub fn feed_key(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        client: u64,
        view: ViewId,
        token: &str,
        text: Option<&str>,
    ) -> mlua::Result<()> {
        let armed_before = router_state(lua)?.recording.contains_key(&client);
        let result = self.resolve_key(lua, dispatcher, client, view, token, text);
        if armed_before
            && let Ok(mut router) = router_state(lua)
            && let Some(recording) = router.recording.get_mut(&client)
        {
            recording.push(token.to_owned());
        }
        result
    }

    /// Replay the injection queue as ordinary input: each token goes
    /// through [`resolve_key`](Self::resolve_key) under `client`, with full
    /// demotion rights and no recording. A macro replayed while recording
    /// records the keys that invoked it, not its expansion. Feeds at most
    /// [`MACRO_LIMIT`] tokens, then drops the rest (a recursive macro ends
    /// here); a token whose command raises drops the rest too, as vim aborts
    /// a macro on the first error. A token that takes the client's focus to
    /// another view takes the rest of that view's tokens along, as typed keys
    /// follow the focus. Returns how many tokens were fed.
    pub fn drain_injection(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        client: u64,
    ) -> mlua::Result<usize> {
        let mut fed = 0;
        loop {
            let next = router_state(lua)?.injection.pop_front();
            let Some((view, token)) = next else {
                return Ok(fed);
            };
            if fed >= MACRO_LIMIT {
                log::warn!("macro replay stopped after {MACRO_LIMIT} keys — a recursive macro?");
                Self::clear_injection(lua);
                return Ok(fed);
            }
            fed += 1;
            // No render comes between these keys, and the ones that page need to
            // know where the last one left the windows.
            if let Some(mut editor) = lua.app_data_mut::<Editor>()
                && let Some((view, buffer)) = editor.view_and_buffer_mut(view)
                && let Err(err) = view.settle(buffer)
            {
                log::warn!("cannot tell where a window is after a replayed key: {err}");
            }
            let text = token_text(&token);
            let focused = focused_view(lua, client)?.is_none_or(|now| now == view);
            if let Err(err) = self.resolve_key(lua, dispatcher, client, view, &token, text) {
                log::warn!("macro replay aborted at key {fed} ({token}): {err}");
                Self::clear_injection(lua);
                return Ok(fed);
            }
            if focused
                && let Some(now) = focused_view(lua, client)?
                && now != view
            {
                for (target, _) in &mut router_state(lua)?.injection {
                    if *target == view {
                        *target = now;
                    }
                }
            }
        }
    }

    /// Drop every queued injected token. This is part of the C-g sweep, beside
    /// `Dispatcher::clear_spawns`: input that is queued but not yet fed counts
    /// as pending work.
    pub fn clear_injection(lua: &Lua) {
        Self::swap_injection(lua, VecDeque::new());
    }

    /// Replace the queued injected tokens, returning those that were there, for
    /// a caller that has to keep them apart from another segment's.
    pub fn swap_injection(
        lua: &Lua,
        tokens: VecDeque<(ViewId, String)>,
    ) -> VecDeque<(ViewId, String)> {
        match router_state(lua) {
            Ok(mut router) => std::mem::replace(&mut router.injection, tokens),
            Err(_) => VecDeque::new(),
        }
    }

    /// The resolution body of [`feed_key`](Self::feed_key), without the
    /// recording bookkeeping: what a replayed token runs through.
    fn resolve_key(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        client: u64,
        view: ViewId,
        token: &str,
        text: Option<&str>,
    ) -> mlua::Result<()> {
        let state = view_state(lua, view)?;

        // Literal argument capture: a binding (`m`, `` ` ``, `'`) asked
        // for the next key as an opaque argument. Deliver it as `ctx.arg` and
        // dispatch that binding, carrying any accumulated count (`3rx`). A
        // special multi-char token (`<esc>`, …) aborts. Checked first, so the
        // argument key is taken literally, even if it is `"` or a digit.
        let captured = {
            let mut router = router_state(lua)?;
            let taken = router.pending.get_mut(&view).and_then(|pending| {
                pending.awaiting_arg.take().map(|run| {
                    (
                        run,
                        combine_counts(pending.count_before_register, pending.count),
                        pending.register.clone(),
                    )
                })
            });
            if taken.is_some() {
                router.pending.remove(&view);
            }
            taken
        };
        if let Some((run, count, register)) = captured {
            close_which_key(lua, view);
            if token.chars().count() == 1 {
                let register = register.as_deref();
                let ctx =
                    build_context(lua, client, view, Some(token), text, count, register, &[])?;
                ctx.set("arg", token)?;
                self.dispatch_and_fire(lua, dispatcher, client, view, run, ctx)?;
            }
            return Ok(());
        }

        // Register prefix: with the state's register rule set, `"` awaits
        // a single-character register name, delivered to the next command as
        // `ctx.register`. Checked before count digits, because digits are legal
        // register names (`"2p`). A special key while awaiting aborts the whole
        // pending state (vim's `"<esc>`).
        if register_rule_is_prefix(lua, &state)? {
            let mut router = router_state(lua)?;
            let pending = router.pending.entry(view).or_default();
            if pending.awaiting_register {
                pending.awaiting_register = false;
                pending.which_key = None;
                if token.chars().count() == 1 {
                    pending.register = Some(token.to_owned());
                    // A count typed before `"reg` multiplies with one typed
                    // after it: stash it and let later digits start fresh.
                    pending.count_before_register = pending.count.take();
                    drop(router);
                    close_which_key(lua, view);
                } else {
                    drop(router);
                    forget_pending(lua, view)?;
                }
                return Ok(());
            }
            if pending.tokens.is_empty() && token == "\"" {
                pending.awaiting_register = true;
                pending.client = client;
                drop(router);
                self.arm_which_key(lua, view)?;
                return Ok(());
            }
        }

        // Count prefix: a digit at the start of a sequence accumulates rather
        // than resolving. `0` is a count digit only after a non-zero digit;
        // otherwise it is an ordinary key (e.g. line-start).
        if count_rule_is_prefix(lua, &state)? {
            let mut router = router_state(lua)?;
            let pending = router.pending.entry(view).or_default();
            if pending.tokens.is_empty()
                && let Some(digit) = count_digit(token)
                && (digit != 0 || pending.count.is_some())
            {
                let acc = pending.count.unwrap_or(0);
                pending.count = Some(acc.saturating_mul(10).saturating_add(digit).min(MAX_COUNT));
                return Ok(());
            }
        }

        let (tokens, count, register) = {
            let mut router = router_state(lua)?;
            let pending = router.pending.entry(view).or_default();
            pending.tokens.push(token.to_owned());
            pending.texts.push(text.map(str::to_owned));
            (
                pending.tokens.clone(),
                combine_counts(pending.count_before_register, pending.count),
                pending.register.clone(),
            )
        };

        let ctx = build_context(
            lua,
            client,
            view,
            Some(token),
            text,
            count,
            register.as_deref(),
            &[],
        )?;
        // A walk that raised (a `when` predicate erroring) must not leave the
        // sequence pending: every later key would re-walk and re-raise.
        let outcome = match walk(lua, &ctx, &tokens) {
            Ok(outcome) => outcome,
            Err(err) => {
                // The error is shown once, under the keys it happened for; the
                // full error goes to the log with the key.
                crate::ui::message(
                    lua,
                    format!(
                        "when raised at {}: {}",
                        tokens.join(" "),
                        crate::ui::brief_error(&err)
                    ),
                )?;
                forget_pending(lua, view)?;
                return Err(err);
            }
        };

        if outcome.more {
            // Incomplete prefix: keep waiting. Arm the timeout so a complete
            // binding at this node (or the fallback) fires if no key follows,
            // unless the active state opts out (`timeout = false`), which gives
            // the emacs-style "prefix keys wait forever" behavior. Stamp the
            // acting client so the timeout dispatch carries it. The which-key
            // panel for the shorter prefix, if it was showing, is stale now:
            // close it and arm afresh for this one.
            let deadline =
                state_timeout(lua, &state, self.timeout)?.map(|window| Instant::now() + window);
            {
                let mut router = router_state(lua)?;
                let pending = router.pending.entry(view).or_default();
                pending.deadline = deadline;
                pending.client = client;
                pending.pure_prefix = outcome.run.is_none();
            }
            close_which_key(lua, view);
            self.arm_which_key(lua, view)
        } else if let Some(run) = outcome.run {
            if outcome.capture {
                return self.await_argument(lua, client, view, run);
            }
            // The entry outlives the dispatch on purpose: a command may read
            // the sequence that invoked it through `iota.keymap.pending`. It is
            // dropped whether or not the dispatch raised.
            let result = self.dispatch_and_fire(lua, dispatcher, client, view, run, ctx);
            forget_pending(lua, view)?;
            result
        } else {
            // A binding that takes an argument may also begin longer ones. A key
            // that continues none of them is its argument.
            if let Some((_, before)) = tokens.split_last()
                && !before.is_empty()
            {
                let outcome = walk(lua, &ctx, before)?;
                if let Some(run) = outcome.run
                    && outcome.capture
                {
                    self.await_argument(lua, client, view, run)?;
                    return self.resolve_key(lua, dispatcher, client, view, token, text);
                }
            }
            let result =
                self.flush_to_fallback(lua, dispatcher, client, view, outcome.fallback.as_ref());
            forget_pending(lua, view)?;
            result
        }
    }

    /// Park `run`, whose binding wants one more key as its argument, and wait,
    /// keeping the count and register for it. The resolved tokens are consumed,
    /// so drop them (and any deadline). which-key shows the wait as its one
    /// `awaiting argument` row.
    fn await_argument(
        &mut self,
        lua: &Lua,
        client: u64,
        view: ViewId,
        run: Function,
    ) -> mlua::Result<()> {
        {
            let mut router = router_state(lua)?;
            if let Some(pending) = router.pending.get_mut(&view) {
                pending.tokens.clear();
                pending.texts.clear();
                pending.deadline = None;
                pending.pure_prefix = false;
                pending.awaiting_arg = Some(run);
                pending.client = client;
            }
        }
        close_which_key(lua, view);
        self.arm_which_key(lua, view)
    }

    /// Arm which-key for `view`'s pending entry: `which_key.delay`
    /// milliseconds out, at once when the delay is 0, never when it is
    /// `false`. A setting that cannot be read — a bad value, a runtime
    /// without the producer — is logged and leaves the key handled as if
    /// which-key were off; it must not turn a prefix key into an error.
    fn arm_which_key(&mut self, lua: &Lua, view: ViewId) -> mlua::Result<()> {
        let delay = match which_key_delay(lua, view) {
            Ok(delay) => delay,
            Err(err) => {
                log::warn!("which_key.delay: {err}");
                None
            }
        };
        let Some(delay) = delay else {
            return Ok(());
        };
        if delay.is_zero() {
            return self.paint_which_key(lua, view);
        }
        let mut router = router_state(lua)?;
        if let Some(pending) = router.pending.get_mut(&view) {
            pending.which_key = Some(Instant::now() + delay);
        }
        Ok(())
    }

    /// Paint which-key for `view` now and, when a hint is up for a pure
    /// prefix, cancel the ambiguity timeout, which could only have dropped
    /// the prefix while its hint was showing (`Pending::pure_prefix`).
    fn paint_which_key(&mut self, lua: &Lua, view: ViewId) -> mlua::Result<()> {
        if !self.show_which_key(lua, view)? {
            return Ok(());
        }
        let mut router = router_state(lua)?;
        if let Some(pending) = router.pending.get_mut(&view)
            && pending.pure_prefix
        {
            pending.deadline = None;
        }
        Ok(())
    }

    /// Paint which-key for `view` through `iota.keymap.__which_key`, with
    /// the context the ambiguity timeout would build for the same entry
    /// (the stamped client). Returns whether a hint shows; a gone
    /// entry, or a runtime without the producer, shows nothing.
    fn show_which_key(&mut self, lua: &Lua, view: ViewId) -> mlua::Result<bool> {
        let snapshot = {
            let router = router_state(lua)?;
            router.pending.get(&view).map(|pending| {
                (
                    pending.tokens.last().cloned(),
                    pending.texts.last().cloned().flatten(),
                    combine_counts(pending.count_before_register, pending.count),
                    pending.register.clone(),
                    pending.client,
                )
            })
        };
        let Some((last_token, last_text, count, register, client)) = snapshot else {
            return Ok(false);
        };
        let Some(show) = keymap_fn_opt(lua, "__which_key")? else {
            return Ok(false);
        };
        let ctx = build_context(
            lua,
            client,
            view,
            last_token.as_deref(),
            last_text.as_deref(),
            count,
            register.as_deref(),
            &[],
        )?;
        show.call::<bool>(Value::Table(ctx))
    }

    /// Fire every which-key deadline due as of `now`, each exactly once.
    /// Returns whether any fired, meaning a panel changed and the server should
    /// render. A view whose paint fails is logged and skipped; its deadline
    /// is already taken, so nothing re-fires.
    pub fn fire_which_key_due(&mut self, lua: &Lua, now: Instant) -> mlua::Result<bool> {
        let due: Vec<ViewId> = {
            let mut router = router_state(lua)?;
            router
                .pending
                .iter_mut()
                .filter(|(_, p)| p.which_key.is_some_and(|d| d <= now))
                .map(|(&view, p)| {
                    p.which_key = None;
                    view
                })
                .collect()
        };
        for &view in &due {
            if let Err(err) = self.paint_which_key(lua, view) {
                log::warn!("which-key failed: {err}");
            }
        }
        Ok(!due.is_empty())
    }

    /// The earliest armed ambiguity timeout alone, for tests that drive the
    /// timeout without first letting which-key paint.
    #[cfg(test)]
    pub(crate) fn next_timeout_deadline(&self, lua: &Lua) -> Option<Instant> {
        lua.app_data_ref::<RouterState>()
            .and_then(|router| router.pending.values().filter_map(|p| p.deadline).min())
    }

    /// Drop every router entry for a destroyed view (its pending input and its
    /// queued replay); called from the server's
    /// `forget_view_state`. A pending entry that outlived its view would keep
    /// an armed deadline the loop wakes for and the timeout can never resolve
    /// (the context build fails on a closed view), so this is what keeps the
    /// loop from spinning.
    pub fn forget_view(lua: &Lua, view: ViewId) {
        if let Ok(mut router) = router_state(lua) {
            router.pending.remove(&view);
            router.injection.retain(|(owner, _)| *owner != view);
        }
    }

    /// Drop a departed client's recording.
    pub fn forget_client(lua: &Lua, client: u64) {
        if let Ok(mut router) = router_state(lua) {
            router.recording.remove(&client);
        }
    }

    /// Commit `text` (paste / IME / a typed run) to `view`, bypassing key
    /// resolution and self-inserting as one batch. Abandons any pending
    /// prefix first.
    pub fn feed_text(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        client: u64,
        view: ViewId,
        text: &str,
    ) -> mlua::Result<()> {
        forget_pending(lua, view)?;
        let ctx = build_context(lua, client, view, None, Some(text), None, None, &[])?;
        let commit = keymap_fn(lua, "commit_text")?;
        self.dispatch_and_fire(lua, dispatcher, client, view, commit, ctx)?;
        Ok(())
    }

    /// Dispatch a named command in `view`'s context, passing `args` as
    /// `ctx.args`. Returns `Ok(false)` if no command by that name is registered.
    pub fn feed_command(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        client: u64,
        view: ViewId,
        name: &str,
        args: &[String],
    ) -> mlua::Result<bool> {
        let Some(function) = command_def(lua, name)? else {
            return Ok(false);
        };
        let ctx = build_context(lua, client, view, None, None, None, None, args)?;
        self.dispatch_and_fire(lua, dispatcher, client, view, function, ctx)?;
        Ok(true)
    }

    /// Dispatch `function` with `ctx`, then fire any state-entry/exit hooks the
    /// command's `set_state` calls triggered, then the resting state's
    /// `settle`. Every command reaches Lua through this function, so hooks fire
    /// in the same input cycle as their cause. A body that raises may have
    /// switched state first, so its error is returned after they have run.
    fn dispatch_and_fire(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        client: u64,
        view: ViewId,
        function: Function,
        ctx: Table,
    ) -> mlua::Result<()> {
        let outcome = dispatcher.dispatch_function(lua, function, Value::Table(ctx));
        self.fire_state_hooks(lua, dispatcher, client)?;
        self.settle(lua, dispatcher, client, view)?;
        outcome.map(|_| ())
    }

    /// Run the `settle` hook of the state `view` is in now that a command has
    /// finished: where a state keeps an invariant over the caret that
    /// every command, whatever package it came from, may have left broken. A
    /// view the command closed has nothing to settle.
    fn settle(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        client: u64,
        view: ViewId,
    ) -> mlua::Result<()> {
        let state = match lua.app_data_ref::<Editor>() {
            Some(editor) => match editor.view(view) {
                Some(view) => view.state().to_owned(),
                None => return Ok(()),
            },
            None => return Ok(()),
        };
        let Some(hook) = state_hook(lua, &state, "settle")? else {
            return Ok(());
        };
        let ctx = build_context(lua, client, view, None, None, None, None, &[])?;
        run_state_hook(lua, dispatcher, &state, "settle", hook, ctx);
        Ok(())
    }

    /// Drain the recorded state transitions and dispatch each state's `on_exit`
    /// then `on_enter` as its *own* coroutine, so a hook demotes on yield like
    /// any command (DESIGN §4.2) instead of running re-entrantly inside
    /// `set_state`.
    /// A hook may transition again, so this loops until the queue drains, bounded
    /// by [`MAX_HOOK_DRAIN`] so a ping-ponging pair of hooks cannot hang input.
    /// A hook that raises is reported, and the rest still run.
    fn fire_state_hooks(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        client: u64,
    ) -> mlua::Result<()> {
        for _ in 0..MAX_HOOK_DRAIN {
            let transitions = match lua.app_data_ref::<StateTransitions>() {
                Some(queue) => queue.drain(),
                None => return Ok(()),
            };
            if transitions.is_empty() {
                return Ok(());
            }
            for transition in transitions {
                // A transition recorded by a resumed segment may be drained by
                // a later dispatch, after the view it names has closed (a
                // window that switched buffers, then had that buffer killed).
                // A closed view has no state to enter or leave: skip it.
                let alive = lua
                    .app_data_ref::<Editor>()
                    .is_some_and(|editor| editor.view(transition.view).is_some());
                if !alive {
                    continue;
                }
                // Mirror the destination mode for the server: it relays
                // `ModeChanged` to every session focused on this view. Recorded
                // here, where hooks fire, so a chained hook transition emits one
                // entry each; the drain is bounded by MAX_HOOK_DRAIN like the
                // hooks themselves.
                crate::state::record_mode_change(lua, transition.view, transition.to.clone());
                if let Some(hook) = state_hook(lua, &transition.from, "on_exit")? {
                    let ctx =
                        build_context(lua, client, transition.view, None, None, None, None, &[])?;
                    run_state_hook(lua, dispatcher, &transition.from, "on_exit", hook, ctx);
                }
                // The destination's declared caret shape (`cursor = "bar" |
                // "block" | "underline"`, docs/keymap-state-mode.org) is
                // sent as a CursorStyle effect, so a package declares the shape
                // on the state instead of pushing it from every hook. Queued
                // before `on_enter`, so a hook that asks for another shape
                // overrides it; a state with no `cursor` leaves it as it was.
                if let Some(shape) = state_cursor(lua, &transition.to)? {
                    crate::ui::push(
                        lua,
                        crate::ui::UiEffect::CursorStyle {
                            view: transition.view,
                            shape,
                            blink: false,
                        },
                    )?;
                }
                if let Some(hook) = state_hook(lua, &transition.to, "on_enter")? {
                    let ctx =
                        build_context(lua, client, transition.view, None, None, None, None, &[])?;
                    run_state_hook(lua, dispatcher, &transition.to, "on_enter", hook, ctx);
                }
            }
        }
        log::warn!("state hook drain exceeded {MAX_HOOK_DRAIN} rounds; dropping the remainder");
        Ok(())
    }

    /// Fire the state hooks a *resumed* segment recorded: a demoted
    /// command that switches state on resume (an `edit` that swaps its
    /// window's view) queues its transitions like any command, but only a
    /// dispatch drains them. The server calls this after each resumed segment
    /// so the hooks run and the mode mirror is updated in that segment, not the
    /// next keystroke's. `client` is the segment's owner.
    pub fn fire_pending_hooks(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        client: u64,
    ) -> mlua::Result<()> {
        self.fire_state_hooks(lua, dispatcher, client)
    }

    /// The earliest armed deadline across all views, whether an ambiguity
    /// timeout or a which-key deadline, if any. The server passes this to
    /// `recv_deadline` so the loop wakes to service it, then fires whichever
    /// kind is due.
    pub fn next_deadline(&self, lua: &Lua) -> Option<Instant> {
        lua.app_data_ref::<RouterState>().and_then(|router| {
            router
                .pending
                .values()
                .flat_map(|p| [p.deadline, p.which_key])
                .flatten()
                .min()
        })
    }

    /// The connection [`Self::fire_next_due`] would fire for as of `now`, for a
    /// caller that has to prepare what the binding sees.
    pub fn next_due_client(&self, lua: &Lua, now: Instant) -> Option<u64> {
        next_due(lua, now).ok().flatten().map(|(_, client)| client)
    }

    /// Fire the single earliest-due pending sequence as of `now`, returning the
    /// connection that armed it. `None` when nothing is due. A binding that
    /// raises is reported to that connection here; `Err` is a sequence whose
    /// view closed under it, which nobody is waiting on. Firing exactly one
    /// per call lets the server drain that firing's effects as its own attributed
    /// segment before firing the next; the caller loops until it gets
    /// `None`, draining between calls.
    pub fn fire_next_due(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        now: Instant,
    ) -> mlua::Result<Option<u64>> {
        let Some((view, client)) = next_due(lua, now)? else {
            return Ok(None);
        };
        if let Err(err) = self.resolve_on_timeout(lua, dispatcher, view) {
            let alive = lua
                .app_data_ref::<Editor>()
                .is_some_and(|editor| editor.view(view).is_some());
            if !alive {
                return Err(err);
            }
            crate::ui::report_error(lua, "a key sequence", &err);
        }
        Ok(Some(client))
    }

    /// On timeout, re-walk the pending sequence as final: dispatch the complete
    /// binding at the current node if any, else flush to the fallback. The
    /// `more` fact is irrelevant here, because no further key is coming. A
    /// binding that takes an argument goes on waiting, for that alone.
    fn resolve_on_timeout(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        view: ViewId,
    ) -> mlua::Result<()> {
        let snapshot = {
            let router = router_state(lua)?;
            router.pending.get(&view).map(|pending| {
                (
                    pending.tokens.clone(),
                    combine_counts(pending.count_before_register, pending.count),
                    pending.register.clone(),
                    pending.client,
                    pending.texts.last().cloned().flatten(),
                )
            })
        };
        let Some((tokens, count, register, client, last_text)) = snapshot else {
            return Ok(());
        };
        let last_token = tokens.last().cloned();

        // Drop the entry however the context build, the re-walk and the
        // dispatch end: a raise here would otherwise leave a past-due
        // deadline armed, and the loop would wake to re-fire it until the
        // next C-g, or forever for a view that closed under the entry.
        let result = build_context(
            lua,
            client,
            view,
            last_token.as_deref(),
            last_text.as_deref(),
            count,
            register.as_deref(),
            &[],
        )
        .and_then(|ctx| {
            let outcome = walk(lua, &ctx, &tokens)?;
            if let Some(run) = outcome.run {
                if outcome.capture {
                    return self.await_argument(lua, client, view, run).map(|()| true);
                }
                self.dispatch_and_fire(lua, dispatcher, client, view, run, ctx)
            } else {
                self.flush_to_fallback(lua, dispatcher, client, view, outcome.fallback.as_ref())
            }
            .map(|()| false)
        });
        if !matches!(result, Ok(true)) {
            forget_pending(lua, view)?;
        }
        result.map(|_| ())
    }

    /// Replay each buffered token through the state fallback (self-insert in the
    /// `insert` state; a no-op in `normal`). For a single key this is the
    /// ordinary self-insert path.
    fn flush_to_fallback(
        &mut self,
        lua: &Lua,
        dispatcher: &mut Dispatcher,
        client: u64,
        view: ViewId,
        fallback: Option<&Function>,
    ) -> mlua::Result<()> {
        let Some(fallback) = fallback else {
            return Ok(());
        };
        let buffered: Vec<(String, Option<String>)> = {
            let router = router_state(lua)?;
            match router.pending.get(&view) {
                Some(pending) => pending
                    .tokens
                    .iter()
                    .cloned()
                    .zip(pending.texts.iter().cloned())
                    .collect(),
                None => return Ok(()),
            }
        };
        for (token, text) in buffered {
            let ctx = build_context(
                lua,
                client,
                view,
                Some(&token),
                text.as_deref(),
                None,
                None,
                &[],
            )?;
            self.dispatch_and_fire(lua, dispatcher, client, view, fallback.clone(), ctx)?;
        }
        Ok(())
    }
}

// ── Introspection ─────────────────────────────────────────────────

/// Whether `view` has a non-empty pending sequence, count, register, or
/// capture. A test hook, like its `word_jobs`/`search_jobs` counterparts.
#[cfg(test)]
pub(crate) fn has_pending(lua: &Lua, view: ViewId) -> bool {
    lua.app_data_ref::<RouterState>()
        .is_some_and(|router| router.pending.get(&view).is_some_and(|p| !p.is_idle()))
}

/// Install [`RouterState`] and the raw accessor behind `iota.keymap.pending`:
/// `nil` when the view is idle, else `{ tokens, count?, register?,
/// awaiting? }` with `awaiting` one of `"register"` / `"arg"`. Reads through
/// `try_app_data_ref`, so a call that somehow overlaps a router borrow yields
/// `nil` instead of a panic.
fn install_router_state(lua: &Lua) -> mlua::Result<()> {
    lua.set_app_data(RouterState::default());
    let keymap: Table = lua.globals().get::<Table>("iota")?.get("keymap")?;
    keymap.set(
        "__pending",
        lua.create_function(|lua, view: mlua::UserDataRef<ViewHandle>| {
            let Ok(Some(router)) = lua.try_app_data_ref::<RouterState>() else {
                return Ok(Value::Nil);
            };
            let Some(pending) = router.pending.get(&view.view_id()) else {
                return Ok(Value::Nil);
            };
            if pending.is_idle() {
                return Ok(Value::Nil);
            }
            let out = lua.create_table()?;
            let tokens = lua.create_table()?;
            for (i, token) in pending.tokens.iter().enumerate() {
                tokens.set(i + 1, token.as_str())?;
            }
            out.set("tokens", tokens)?;
            if let Some(count) = combine_counts(pending.count_before_register, pending.count) {
                out.set("count", count)?;
            }
            if let Some(register) = &pending.register {
                out.set("register", register.as_str())?;
            }
            if pending.awaiting_register {
                out.set("awaiting", "register")?;
            } else if pending.awaiting_arg.is_some() {
                out.set("awaiting", "arg")?;
            }
            Ok(Value::Table(out))
        })?,
    )?;
    // `iota.keymap.record(ctx, armed)`: arming starts a fresh recording for
    // the client; disarming returns the tokens captured, or nil when the
    // client was not recording. Called from inside a binding's
    // dispatch, so the borrow is short and calls no Lua.
    keymap.set(
        "__record",
        lua.create_function(
            |lua, (client, view, armed): (u64, mlua::UserDataRef<ViewHandle>, bool)| {
                let mut router = router_state(lua)?;
                let view = view.view_id();
                if armed {
                    router.recording.insert(client, Vec::new());
                    return Ok(Value::Nil);
                }
                let Some(mut tokens) = router.recording.remove(&client) else {
                    return Ok(Value::Nil);
                };
                // The sequence that invoked the disarming command is not part
                // of the macro. Its last key is never appended (the append
                // follows resolution, and the recording is gone by then), but
                // the keys before it — the `C-x` of emacs's `C-x )` — were fed
                // while armed and are the recording's tail: drop them. The
                // pending entry still holds the whole sequence at this point,
                // since it outlives the dispatch for exactly this kind of read.
                let prefix = router
                    .pending
                    .get(&view)
                    .map_or(0, |pending| pending.tokens.len().saturating_sub(1));
                tokens.truncate(tokens.len().saturating_sub(prefix));
                drop(router);
                let out = lua.create_table()?;
                for (i, token) in tokens.iter().enumerate() {
                    out.set(i + 1, token.as_str())?;
                }
                Ok(Value::Table(out))
            },
        )?,
    )?;
    // `iota.keymap.inject(view, tokens)`: queue `tokens` for the drain
    // that ends this segment. Refuses the whole batch — `nil, err` — when it
    // would push the queue past MACRO_LIMIT, so a `1000000@a` cannot use up
    // memory before the drain's budget cuts it off anyway.
    keymap.set(
        "__inject",
        lua.create_function(
            |lua, (view, tokens): (mlua::UserDataRef<ViewHandle>, Vec<String>)| {
                let mut router = router_state(lua)?;
                if router.injection.len() + tokens.len() > MACRO_LIMIT {
                    return Ok((Value::Nil, Some("injection queue full")));
                }
                let view = view.view_id();
                router
                    .injection
                    .extend(tokens.into_iter().map(|token| (view, token)));
                Ok((Value::Boolean(true), None))
            },
        )?,
    )?;
    Ok(())
}

/// The outcome of a Lua trie walk: the resolved complete binding at the current
/// sequence (after `when`/fallthrough), whether a longer binding exists, and the
/// active state's fallback.
struct Walk {
    run: Option<Function>,
    more: bool,
    /// The resolved binding wants the next key as a literal argument.
    capture: bool,
    fallback: Option<Function>,
}

fn walk(lua: &Lua, ctx: &Table, tokens: &[String]) -> mlua::Result<Walk> {
    let walk_fn = keymap_fn(lua, "walk")?;
    let token_table = lua.create_table()?;
    for (i, token) in tokens.iter().enumerate() {
        token_table.set(i + 1, token.as_str())?;
    }
    let result: Table = walk_fn.call((ctx.clone(), token_table))?;
    Ok(Walk {
        run: as_function(result.get("run")?),
        more: result.get::<Option<bool>>("more")?.unwrap_or(false),
        capture: result.get::<Option<bool>>("capture")?.unwrap_or(false),
        fallback: as_function(result.get("fallback")?),
    })
}

fn as_function(value: Value) -> Option<Function> {
    match value {
        Value::Function(function) => Some(function),
        _ => None,
    }
}

/// Build the dispatch context table (docs/keymap-state-mode.org):
/// `{ client, view, buffer, state, key?, text?, count?, register?, args? }`.
///
/// `client` is the acting connection id: per-client window trees key on
/// it, so window commands know which client acted.
#[allow(clippy::too_many_arguments)]
fn build_context(
    lua: &Lua,
    client: u64,
    view_id: ViewId,
    key: Option<&str>,
    text: Option<&str>,
    count: Option<u32>,
    register: Option<&str>,
    args: &[String],
) -> mlua::Result<Table> {
    let (state, buffer_id, workspace_id) = {
        let editor = lua
            .app_data_ref::<Editor>()
            .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
        let view = editor
            .view(view_id)
            .ok_or_else(|| mlua::Error::external("view closed"))?;
        let buffer_id = view.buffer_id();
        (
            view.state().to_owned(),
            buffer_id,
            editor.workspace_of(buffer_id),
        )
    };

    let ctx = lua.create_table()?;
    ctx.set("client", client)?;
    ctx.set("view", ViewHandle::new(view_id))?;
    ctx.set("buffer", BufferHandle::new(buffer_id))?;
    // The active workspace is the buffer's; absent only for a buffer
    // closed under the view, which the dispatch already refuses above.
    if let Some(workspace_id) = workspace_id {
        ctx.set(
            "workspace",
            crate::workspace::WorkspaceHandle::new(workspace_id),
        )?;
    }
    ctx.set("state", state)?;
    if let Some(key) = key {
        ctx.set("key", key)?;
    }
    if let Some(text) = text {
        ctx.set("text", text)?;
    }
    if let Some(count) = count {
        ctx.set("count", count)?;
    }
    if let Some(register) = register {
        ctx.set("register", register)?;
    }
    if !args.is_empty() {
        let table = lua.create_table()?;
        for (i, arg) in args.iter().enumerate() {
            table.set(i + 1, arg.as_str())?;
        }
        ctx.set("args", table)?;
    }
    Ok(ctx)
}

/// The view in `client`'s focused window; None when it has had no windows laid
/// out, or in a runtime without them.
fn focused_view(lua: &Lua, client: u64) -> mlua::Result<Option<ViewId>> {
    let iota: Table = lua.globals().get("iota")?;
    let Some(window) = iota.get::<Option<Table>>("window")? else {
        return Ok(None);
    };
    let focused: Option<mlua::UserDataRef<ViewHandle>> =
        window.get::<Function>("__focus_of")?.call(client)?;
    Ok(focused.map(|view| view.view_id()))
}

/// The active state name on a view.
fn view_state(lua: &Lua, view: ViewId) -> mlua::Result<String> {
    let editor = lua
        .app_data_ref::<Editor>()
        .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
    let view = editor
        .view(view)
        .ok_or_else(|| mlua::Error::external("view closed"))?;
    Ok(view.state().to_owned())
}

/// Whether a state opts into count prefixes (`count = "prefix"`).
fn count_rule_is_prefix(lua: &Lua, state: &str) -> mlua::Result<bool> {
    state_rule_is_prefix(lua, state, "count")
}

/// Whether a state opts into register prefixes (`register = "prefix"`).
fn register_rule_is_prefix(lua: &Lua, state: &str) -> mlua::Result<bool> {
    state_rule_is_prefix(lua, state, "register")
}

fn state_rule_is_prefix(lua: &Lua, state: &str, rule: &str) -> mlua::Result<bool> {
    let iota: Table = lua.globals().get("iota")?;
    let states: Table = iota.get::<Table>("state")?.get("__defs")?;
    match states.get::<Value>(state)? {
        Value::Table(def) => Ok(def.get::<Option<String>>(rule)?.as_deref() == Some("prefix")),
        _ => Ok(false),
    }
}

/// The ambiguity-timeout window for a state: `Some(window)` to arm, or `None`
/// if the state set `timeout = false` (emacs-style prefixes that never expire).
/// A `timeout = <ms>` field overrides the router default.
fn state_timeout(lua: &Lua, state: &str, default: Duration) -> mlua::Result<Option<Duration>> {
    let iota: Table = lua.globals().get("iota")?;
    let states: Table = iota.get::<Table>("state")?.get("__defs")?;
    let Value::Table(def) = states.get::<Value>(state)? else {
        return Ok(Some(default));
    };
    match def.get::<Value>("timeout")? {
        Value::Boolean(false) => Ok(None),
        Value::Integer(ms) if ms >= 0 => Ok(Some(Duration::from_millis(ms as u64))),
        Value::Number(ms) if ms >= 0.0 => Ok(Some(Duration::from_millis(ms as u64))),
        // nil, `true`, or anything else → the router default.
        _ => Ok(Some(default)),
    }
}

/// The `on_enter` / `on_exit` hook of state `name`, if defined as a function.
/// An absent state or a nil / non-function field yields `None`.
fn state_hook(lua: &Lua, name: &str, hook: &str) -> mlua::Result<Option<Function>> {
    let iota: Table = lua.globals().get("iota")?;
    let states: Table = iota.get::<Table>("state")?.get("__defs")?;
    let Value::Table(def) = states.get::<Value>(name)? else {
        return Ok(None);
    };
    match def.get::<Value>(hook)? {
        Value::Function(hook) => Ok(Some(hook)),
        _ => Ok(None),
    }
}

/// Run a state's `which` hook in a coroutine of its own, reporting an error it
/// raises. The command that led here has run, and so must the hooks after this
/// one, which other packages may own. An error of the command's own is reported
/// after this and is the message left showing.
fn run_state_hook(
    lua: &Lua,
    dispatcher: &mut Dispatcher,
    state: &str,
    which: &str,
    hook: Function,
    ctx: Table,
) {
    if let Err(err) = dispatcher.dispatch_function(lua, hook, Value::Table(ctx)) {
        crate::ui::report_error(lua, &format!("the {which} hook of state {state:?}"), &err);
    }
}

/// A state's declared caret shape, when its definition names one.
fn state_cursor(lua: &Lua, name: &str) -> mlua::Result<Option<String>> {
    let iota: Table = lua.globals().get("iota")?;
    let states: Table = iota.get::<Table>("state")?.get("__defs")?;
    let Value::Table(def) = states.get::<Value>(name)? else {
        return Ok(None);
    };
    match def.get::<Value>("cursor")? {
        Value::String(shape) => Ok(Some(shape.to_str()?.to_owned())),
        _ => Ok(None),
    }
}

/// A token that is exactly one ASCII digit, as its value.
fn count_digit(token: &str) -> Option<u32> {
    let mut chars = token.chars();
    let c = chars.next()?;
    if chars.next().is_none() && c.is_ascii_digit() {
        c.to_digit(10)
    } else {
        None
    }
}

fn keymap_fn(lua: &Lua, name: &str) -> mlua::Result<Function> {
    let iota: Table = lua.globals().get("iota")?;
    let keymap: Table = iota.get("keymap")?;
    keymap.get(name)
}

/// A `iota.keymap` function that a runtime may legitimately lack (a fixture
/// that loads the core keymap without the which-key producer).
fn keymap_fn_opt(lua: &Lua, name: &str) -> mlua::Result<Option<Function>> {
    let iota: Table = lua.globals().get("iota")?;
    let keymap: Table = iota.get("keymap")?;
    keymap.get(name)
}

/// The which-key delay for `view`: `which_key.delay` resolved at
/// the view's buffer — `Some(ms)` to arm (zero paints at once), `None` for
/// `false`, the setting's own default for `true`. A runtime without the
/// setting (the producer not loaded) is `None`; a value of any other shape
/// is an error the caller logs.
fn which_key_delay(lua: &Lua, view: ViewId) -> mlua::Result<Option<Duration>> {
    let buffer_id = {
        let editor = lua
            .app_data_ref::<Editor>()
            .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
        editor
            .view(view)
            .ok_or_else(|| mlua::Error::external("view closed"))?
            .buffer_id()
    };
    let iota: Table = lua.globals().get("iota")?;
    let settings: Table = iota.get("settings")?;
    let defs: Table = settings.get("__defs")?;
    let Some(def) = defs.get::<Option<Table>>("which_key.delay")? else {
        return Ok(None);
    };
    let get: Function = settings.get("get")?;
    let scope = lua.create_table()?;
    scope.set("buffer", BufferHandle::new(buffer_id))?;
    let millis = |value: Value| -> mlua::Result<Option<u64>> {
        match value {
            Value::Boolean(false) => Ok(None),
            Value::Integer(ms) if ms >= 0 => Ok(Some(ms as u64)),
            Value::Number(ms) if ms >= 0.0 => Ok(Some(ms as u64)),
            other => Err(mlua::Error::external(format!(
                "which_key.delay must be a non-negative integer or false, got {}",
                other.type_name()
            ))),
        }
    };
    let value = get.call::<Value>(("which_key.delay", scope))?;
    let ms = match value {
        Value::Boolean(true) | Value::Nil => millis(def.get::<Value>("default")?)?,
        other => millis(other)?,
    };
    Ok(ms.map(Duration::from_millis))
}

fn command_def(lua: &Lua, name: &str) -> mlua::Result<Option<Function>> {
    let iota: Table = lua.globals().get("iota")?;
    let command: Table = iota.get("command")?;
    let defs: Table = command.get("__defs")?;
    Ok(as_function(defs.get(name)?))
}

// The standard Lua, authored as real `.lua` files under `runtime/` and embedded
// at compile time (docs/keymap-state-mode.org): `core` is the neutral toolbox,
// `base` the minimal modeless default, `vim` an opt-in paradigm package.
const CORE_KEYMAP: &str = include_str!("../../runtime/core/keymap.lua");
const CORE_TEXT: &str = include_str!("../../runtime/core/text.lua");
const CORE_SERIALIZE: &str = include_str!("../../runtime/core/serialize.lua");
const CORE_HOOK: &str = include_str!("../../runtime/core/hook.lua");
const CORE_MODE: &str = include_str!("../../runtime/core/mode.lua");
const CORE_SETTINGS: &str = include_str!("../../runtime/core/settings.lua");
const CORE_DISPLAY: &str = include_str!("../../runtime/core/display.lua");
const CORE_COMMANDLINE: &str = include_str!("../../runtime/core/commandline.lua");
const CORE_OPERATOR: &str = include_str!("../../runtime/core/operator.lua");
const CORE_CURSORS: &str = include_str!("../../runtime/core/cursors.lua");
const CORE_HISTORY: &str = include_str!("../../runtime/core/history.lua");
const CORE_SEARCH: &str = include_str!("../../runtime/core/search.lua");
const CORE_WINDOW: &str = include_str!("../../runtime/core/window.lua");
const CORE_PROJECT: &str = include_str!("../../runtime/core/project.lua");
const CORE_WORKSPACE: &str = include_str!("../../runtime/core/workspace.lua");
const CORE_SESSION: &str = include_str!("../../runtime/core/session.lua");
const CORE_RECOVERY: &str = include_str!("../../runtime/core/recovery.lua");
const CORE_INTROSPECT: &str = include_str!("../../runtime/core/introspect.lua");
const CORE_HELP: &str = include_str!("../../runtime/core/help.lua");
const CORE_SYNTAX: &str = include_str!("../../runtime/core/syntax.lua");
const CORE_PANEL: &str = include_str!("../../runtime/core/panel.lua");
const CORE_COMPLETION: &str = include_str!("../../runtime/core/completion.lua");
const CORE_LSP: &str = include_str!("../../runtime/core/lsp.lua");
const BASE: &str = include_str!("../../runtime/base/init.lua");
const BASE_MODES: &str = include_str!("../../runtime/base/modes.lua");
const VIM: &str = include_str!("../../runtime/vim/init.lua");
const VIM_EX: &str = include_str!("../../runtime/vim/ex.lua");
const CUA: &str = include_str!("../../runtime/cua/init.lua");
const EMACS: &str = include_str!("../../runtime/emacs/init.lua");
const SURROUND: &str = include_str!("../../runtime/surround/init.lua");

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use iota_core::editor::Editor;
    use tokio::runtime::Handle;

    use super::*;
    use crate::runtime::LuaRuntime;
    use crate::scheduler::Scheduler;
    use crate::test_support::*;
    use crate::ui;

    #[tokio::test]
    async fn baseline_default_is_neutral() {
        // The library default (install, no package) imposes no paradigm: a
        // modeless `insert` state exists, but `normal`/operators do not.
        let runtime = LuaRuntime::new(Editor::new()).unwrap();
        ui::install(runtime.lua()).unwrap();
        let dispatcher = Dispatcher::new(Arc::new(Scheduler::new(Handle::current())));
        dispatcher.install(runtime.lua()).unwrap();
        install(runtime.lua()).unwrap();

        assert!(
            runtime
                .eval::<bool>(r#"return iota.state.__defs.insert ~= nil"#)
                .unwrap(),
            "baseline should define the modeless insert state"
        );
        assert!(
            runtime
                .eval::<bool>(r#"return iota.state.__defs.normal == nil"#)
                .unwrap(),
            "baseline must NOT define a normal mode (that is the vim package)"
        );
        assert!(
            runtime
                .eval::<bool>(r#"return iota.operator.__defs.delete == nil"#)
                .unwrap(),
            "baseline must NOT define operators (that is the vim package)"
        );
    }

    #[tokio::test]
    async fn state_set_default_raises_on_undefined_state() {
        let runtime = LuaRuntime::new(Editor::new()).unwrap();
        ui::install(runtime.lua()).unwrap();
        let dispatcher = Dispatcher::new(Arc::new(Scheduler::new(Handle::current())));
        dispatcher.install(runtime.lua()).unwrap();
        install(runtime.lua()).unwrap();

        let err = runtime
            .exec(r#"iota.state.set_default("no-such-state")"#)
            .unwrap_err();
        assert!(
            err.to_string().contains("unknown state"),
            "unexpected error: {err}"
        );
    }

    /// vim sets the engine's default view state after defining its own states,
    /// so a session's *first* view starts in `normal`, not the core `insert`
    /// baseline. That view has no other view to inherit a state from: a split
    /// only copies state between an existing view and its new sibling. The view
    /// opens only after the runtime (incl. vim) is fully installed, mirroring
    /// the real startup order: config loads before any client's `Hello` opens a
    /// view.
    #[tokio::test]
    async fn vim_runtime_makes_normal_the_default_view_state() {
        let mut editor = Editor::new();
        let buffer = editor.create_buffer_from_text("");

        let runtime = LuaRuntime::new(editor).unwrap();
        ui::install(runtime.lua()).unwrap();
        crate::register::install(runtime.lua()).unwrap();
        let dispatcher = Dispatcher::new(Arc::new(Scheduler::new(Handle::current())));
        dispatcher.install(runtime.lua()).unwrap();
        install(runtime.lua()).unwrap();
        install_vim(runtime.lua()).unwrap();

        let view = {
            let mut ed = runtime.lua().app_data_mut::<Editor>().unwrap();
            ed.open_view(buffer).unwrap()
        };
        let ed = runtime.lua().app_data_ref::<Editor>().unwrap();
        assert_eq!(ed.view(view).unwrap().state(), "normal");
    }

    #[tokio::test]
    async fn printable_key_self_inserts() {
        let (rt, mut d, mut r, v) = setup();
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "b");
        assert_eq!(view_text(&rt, v), "ab");
        assert!(!has_pending(rt.lua(), v));
    }

    #[tokio::test]
    async fn committed_text_self_inserts_as_a_batch() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello world")
            .unwrap();
        assert_eq!(view_text(&rt, v), "hello world");
    }

    #[tokio::test]
    async fn d_enters_operator_pending_then_dd_deletes_a_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo\nthree")
            .unwrap();
        set_state(&rt, v, "normal");
        // Move to the top so `dd` removes "one".
        key(&mut r, &rt, &mut d, v, "k");
        key(&mut r, &rt, &mut d, v, "k");

        // `d` enters operator-pending (a state change, not an InputRouter prefix).
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "operator-pending");
        assert_eq!(view_text(&rt, v), "one\ntwo\nthree");

        // The doubled `d` is linewise delete.
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        assert_eq!(view_text(&rt, v), "two\nthree");
    }

    #[tokio::test]
    async fn dw_deletes_a_word_and_d_dollar_to_end_of_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta gamma")
            .unwrap();
        set_state(&rt, v, "normal");
        // Caret is at end after typing; go to line start.
        key(&mut r, &rt, &mut d, v, "0");
        // dw removes "alpha " (word + trailing space, WORD motion).
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "beta gamma");
        // d$ removes to end of line from the start.
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "$");
        assert_eq!(view_text(&rt, v), "");
    }

    #[tokio::test]
    async fn count_composes_across_operator_and_motion() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a b c d e f g")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        // 3dw → delete 3 WORDs ("a b c " → leaves "d e f g").
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "d e f g");
    }

    #[tokio::test]
    async fn diw_deletes_inner_word() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo bar baz")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "w"); // caret at "bar"
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "foo  baz"); // inner word gone, spaces kept
    }

    #[tokio::test]
    async fn change_deletes_then_enters_insert() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo bar")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "c");
        key(&mut r, &rt, &mut d, v, "w"); // change first WORD
        assert_eq!(view_state(rt.lua(), v).unwrap(), "insert");
        key(&mut r, &rt, &mut d, v, "X"); // typed in insert
        assert_eq!(view_text(&rt, v), "Xbar");
    }

    #[tokio::test]
    async fn yank_word_then_paste() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "y"); // yank
        key(&mut r, &rt, &mut d, v, "w"); // ... a word → register has "alpha "
        // Caret back at start; paste-after inserts after the first char.
        key(&mut r, &rt, &mut d, v, "p");
        assert_eq!(view_text(&rt, v), "aalpha lpha beta");
    }

    #[tokio::test]
    async fn delete_is_a_cut_then_paste_restores() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "w"); // cut "alpha " → "beta"
        assert_eq!(view_text(&rt, v), "beta");
        key(&mut r, &rt, &mut d, v, "P"); // paste-before at caret
        assert_eq!(view_text(&rt, v), "alpha beta");
    }

    #[tokio::test]
    async fn linewise_yank_and_paste_opens_a_line_below() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "k"); // to line 0 ("one")
        key(&mut r, &rt, &mut d, v, "y");
        key(&mut r, &rt, &mut d, v, "y"); // yy → register linewise "one"
        key(&mut r, &rt, &mut d, v, "p"); // open "one" below line 0
        assert_eq!(view_text(&rt, v), "one\none\ntwo");
    }

    #[tokio::test]
    async fn dd_then_paste_round_trips_a_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo\nthree")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "k");
        key(&mut r, &rt, &mut d, v, "k"); // line 0
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "d"); // cut "one" → "two\nthree"
        assert_eq!(view_text(&rt, v), "two\nthree");
        key(&mut r, &rt, &mut d, v, "P"); // paste the cut line above
        assert_eq!(view_text(&rt, v), "one\ntwo\nthree");
    }

    #[tokio::test]
    async fn operator_is_one_undo_node() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta gamma")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "beta gamma");
        // One undo restores the whole word-delete.
        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            assert!(editor.undo(v).unwrap());
        }
        assert_eq!(view_text(&rt, v), "alpha beta gamma");
    }

    // ── Undo boundary policy (DESIGN §7) ─────────────────────────────

    #[tokio::test]
    async fn typing_burst_is_one_undo_node() {
        let (rt, mut d, mut r, v) = setup();
        for t in ["a", "b", "c"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "abc");
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "");
        assert!(!undo(&rt, v));
    }

    #[tokio::test]
    async fn motion_splits_a_typing_burst() {
        let (rt, mut d, mut r, v) = setup();
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "b");
        key(&mut r, &rt, &mut d, v, "<left>");
        key(&mut r, &rt, &mut d, v, "c");
        assert_eq!(view_text(&rt, v), "acb");
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "ab");
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "");
    }

    #[tokio::test]
    async fn vim_insert_session_is_one_undo_node() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "i");
        for t in ["h", "i", "<bs>", "e", "y"] {
            key(&mut r, &rt, &mut d, v, t); // backspace stays in the session
        }
        key(&mut r, &rt, &mut d, v, "<esc>");
        assert_eq!(view_text(&rt, v), "hey");
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "");
        assert!(!undo(&rt, v));
    }

    #[tokio::test]
    async fn arrow_in_insert_session_starts_a_new_undo_point() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "b");
        key(&mut r, &rt, &mut d, v, "<left>");
        key(&mut r, &rt, &mut d, v, "c");
        key(&mut r, &rt, &mut d, v, "<esc>");
        assert_eq!(view_text(&rt, v), "acb");
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "ab");
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "");
    }

    #[tokio::test]
    async fn change_operator_and_inserted_text_are_one_undo_node() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "c");
        key(&mut r, &rt, &mut d, v, "w");
        key(&mut r, &rt, &mut d, v, "X");
        key(&mut r, &rt, &mut d, v, "<esc>");
        assert_eq!(view_text(&rt, v), "Xbeta");
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "alpha beta");
    }

    #[tokio::test]
    async fn counted_x_is_one_undo_node() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdef")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "x");
        assert_eq!(view_text(&rt, v), "def");
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "abcdef");
    }

    #[tokio::test]
    async fn dot_repeat_replays_as_one_undo_node() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aaaa")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "x");
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "aa");
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "aaa"); // only the repeat undone
    }

    #[tokio::test]
    async fn vim_u_and_ctrl_r_navigate_history() {
        let (rt, mut d, mut r, v) = setup();
        for t in ["a", "b", "c"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        key(&mut r, &rt, &mut d, v, "<esc>");
        key(&mut r, &rt, &mut d, v, "u");
        assert_eq!(view_text(&rt, v), "");
        key(&mut r, &rt, &mut d, v, "C-r");
        assert_eq!(view_text(&rt, v), "abc");
    }

    #[tokio::test]
    async fn base_ctrl_z_undoes_a_typing_burst() {
        let (rt, mut d, mut r, v) = setup();
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "b");
        key(&mut r, &rt, &mut d, v, "C-z");
        assert_eq!(view_text(&rt, v), "");
        key(&mut r, &rt, &mut d, v, "C-y");
        assert_eq!(view_text(&rt, v), "ab");
    }

    #[tokio::test]
    async fn invalid_coalesce_option_raises() {
        let (rt, _d, _r, v) = setup();
        rt.lua()
            .globals()
            .set("TEST_VIEW", crate::view::ViewHandle::new(v))
            .unwrap();
        let err = rt
            .exec(r#"TEST_VIEW:insert("x", { coalesce = "soon" })"#)
            .unwrap_err();
        assert!(
            err.to_string().contains("invalid coalesce option"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn lua_undo_reports_whether_anything_happened() {
        let (rt, _d, _r, v) = setup();
        rt.lua()
            .globals()
            .set("TEST_VIEW", crate::view::ViewHandle::new(v))
            .unwrap();
        assert!(!rt.eval::<bool>("return TEST_VIEW:undo()").unwrap());
        rt.exec(r#"TEST_VIEW:insert("hi")"#).unwrap();
        assert!(rt.eval::<bool>("return TEST_VIEW:undo()").unwrap());
        assert!(rt.eval::<bool>("return TEST_VIEW:redo()").unwrap());
        assert!(!rt.eval::<bool>("return TEST_VIEW:redo()").unwrap());
    }

    #[tokio::test]
    async fn operator_applies_to_every_cursor_in_one_batch() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo bar")
            .unwrap();
        set_state(&rt, v, "normal");
        // Two cursors: one at the start of each word.
        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            let (view, buffer) = editor.view_and_buffer_mut(v).unwrap();
            view.primary().move_to(buffer, 0).unwrap();
            view.add_cursor(buffer, 4).unwrap();
        }
        // `dl` deletes one char at each cursor, as a single batch / undo node.
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "l");
        assert_eq!(view_text(&rt, v), "oo ar");
        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            assert!(editor.undo(v).unwrap());
        }
        assert_eq!(view_text(&rt, v), "foo bar");
    }

    #[tokio::test]
    async fn count_prefix_repeats_a_motion() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdef")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0"); // line start (0 is not a count here)
        // 3l → right three times.
        key(&mut r, &rt, &mut d, v, "3");
        assert!(has_pending(rt.lua(), v)); // count accumulating
        key(&mut r, &rt, &mut d, v, "l");
        assert!(!has_pending(rt.lua(), v));

        // Verify the caret landed at column 3 by inserting a marker there.
        set_state(&rt, v, "insert");
        key(&mut r, &rt, &mut d, v, "|");
        assert_eq!(view_text(&rt, v), "abc|def");
    }

    #[tokio::test]
    async fn multi_digit_count() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.state.__defs.normal.keymaps["w"] =
                 { run = function(ctx) SEEN_COUNT = ctx.count end }"#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "1");
        key(&mut r, &rt, &mut d, v, "2");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(rt.eval::<u32>("SEEN_COUNT").unwrap(), 12);
    }

    #[tokio::test]
    async fn timeout_flushes_pending_prefix() {
        let (rt, mut d, mut r, v) = setup();
        // A state where `g` is *only* a prefix of `gg`; `g` alone has no run.
        runtime_define(
            &rt,
            r#"iota.state.define("nav", {
                 fallback = function(_ctx) end,
                 keymaps = { ["g"] = { ["g"] = { run = function() FIRED = "gg" end } } },
               })"#,
        );
        set_state(&rt, v, "nav");
        key(&mut r, &rt, &mut d, v, "g");
        assert!(has_pending(rt.lua(), v));
        let deadline = r.next_timeout_deadline(rt.lua()).unwrap();

        // Fire the timeout: `g` alone resolves to nothing (flush to no-op).
        let fired = r
            .fire_next_due(rt.lua(), &mut d, deadline + Duration::from_millis(1))
            .unwrap();
        assert!(fired.is_some());
        assert!(!has_pending(rt.lua(), v));
        assert!(rt.eval::<Option<String>>("FIRED").unwrap().is_none());
    }

    #[tokio::test]
    async fn state_can_disable_the_timeout() {
        let (rt, mut d, mut r, v) = setup();
        // An emacs-style state: prefix keys wait forever.
        runtime_define(
            &rt,
            r#"iota.state.define("emacsish", {
                 timeout = false,
                 fallback = function(_ctx) end,
                 keymaps = { ["C-x"] = { ["C-s"] = { run = function() SAVED = true end } } },
               })"#,
        );
        set_state(&rt, v, "emacsish");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "C-x", None)
            .unwrap();
        assert!(has_pending(rt.lua(), v));
        assert!(
            r.next_timeout_deadline(rt.lua()).is_none(),
            "disabled timeout should not arm"
        );
        // The sequence still completes on the next key.
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "C-s", None)
            .unwrap();
        assert!(rt.eval::<bool>("SAVED").unwrap());
        assert!(!has_pending(rt.lua(), v));
    }

    #[tokio::test]
    async fn timeout_dispatches_shorter_binding() {
        let (rt, mut d, mut r, v) = setup();
        // `d` is both complete (delete-forward) and a prefix of `dd`.
        runtime_define(
            &rt,
            r#"iota.state.define("op", {
                 fallback = function(_ctx) end,
                 keymaps = {
                   ["d"] = {
                     run = function() FIRED = "d" end,
                     ["d"] = { run = function() FIRED = "dd" end },
                   },
                 },
               })"#,
        );
        set_state(&rt, v, "op");
        key(&mut r, &rt, &mut d, v, "d");
        let deadline = r.next_timeout_deadline(rt.lua()).unwrap();
        r.fire_next_due(rt.lua(), &mut d, deadline + Duration::from_millis(1))
            .unwrap();
        assert_eq!(rt.eval::<String>("FIRED").unwrap(), "d");
        assert!(!has_pending(rt.lua(), v));
    }

    #[tokio::test]
    async fn false_when_falls_through_to_base_map() {
        let (rt, mut d, mut r, v) = setup();
        // State binds `q` with a predicate that fails; base binds `q` plainly.
        runtime_define(
            &rt,
            r#"
            iota.state.define("guarded", {
              fallback = function(_ctx) end,
              keymaps = { ["q"] = { run = function() FIRED = "state" end, when = function() return false end } },
            })
            iota.keymap.base["q"] = { run = function() FIRED = "base" end }
            "#,
        );
        set_state(&rt, v, "guarded");
        key(&mut r, &rt, &mut d, v, "q");
        assert_eq!(rt.eval::<String>("FIRED").unwrap(), "base");
    }

    #[tokio::test]
    async fn two_views_have_independent_pending() {
        let (rt, mut d, mut r, v1) = setup();
        let v2 = {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            let buffer = editor.view(v1).unwrap().buffer_id();
            editor.open_view(buffer).unwrap()
        };
        // A state with a multi-token trie prefix (`g` → `gg`).
        runtime_define(
            &rt,
            r#"iota.state.define("nav", {
                 fallback = function(_ctx) end,
                 keymaps = { ["g"] = { ["g"] = { run = function() end } } },
               })"#,
        );
        set_state(&rt, v1, "nav");
        set_state(&rt, v2, "nav");

        // v1 starts a `g` prefix (InputRouter pending); v2 is untouched.
        key(&mut r, &rt, &mut d, v1, "g");
        assert!(has_pending(rt.lua(), v1));
        assert!(!has_pending(rt.lua(), v2));
    }

    #[tokio::test]
    async fn lua_can_rebind_a_key() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"
            iota.command.define("bang", function(ctx) ctx.view:insert("!") end)
            iota.keymap.base["a"] = { run = "bang" }
            "#,
        );
        key(&mut r, &rt, &mut d, v, "a");
        assert_eq!(view_text(&rt, v), "!");
    }

    #[tokio::test]
    async fn unknown_command_reports_not_found() {
        let (rt, mut d, mut r, v) = setup();
        assert!(
            !r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "nope", &[])
                .unwrap()
        );
    }

    // ── Selections + multi-cursor creation ─────────────────────────────

    #[tokio::test]
    async fn visual_delete_removes_the_selection() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdef")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "v"); // select "a" (head grows +1)
        key(&mut r, &rt, &mut d, v, "l"); // extend over "b"
        key(&mut r, &rt, &mut d, v, "l"); // extend over "c"
        key(&mut r, &rt, &mut d, v, "d"); // delete [0,3) = "abc"
        assert_eq!(view_text(&rt, v), "def");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    #[tokio::test]
    async fn visual_yank_then_paste_before() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "v"); // select "a"
        key(&mut r, &rt, &mut d, v, "l"); // extend over "b" → "ab"
        key(&mut r, &rt, &mut d, v, "y"); // yank "ab", collapse to start
        key(&mut r, &rt, &mut d, v, "P"); // paste-before at caret 0
        assert_eq!(view_text(&rt, v), "ababc");
    }

    #[tokio::test]
    async fn selection_first_delete_via_public_api() {
        // Object→verb (kakoune/helix) is buildable with only core primitives:
        // set a selection, then a verb consumes it, with no vim package and no
        // Rust patch.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foobar")
            .unwrap();
        runtime_define(
            &rt,
            r#"
            iota.operator.define("sel_del", { after = "normal", apply = function(region)
              if region.from >= region.to then return {} end
              return { { op = "delete", start = region.from, ["end"] = region.to } }
            end })
            iota.command.define("sel_first", function(ctx)
              ctx.view:set_selections({ { anchor = 0, head = 3 } })  -- "foo"
              iota.op.apply_selection(ctx, "sel_del")
            end)
            "#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "sel_first", &[])
                .unwrap()
        );
        assert_eq!(view_text(&rt, v), "bar");
    }

    #[tokio::test]
    async fn set_selections_round_trips_through_cursors() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello world")
            .unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("probe", function(ctx)
                 ctx.view:set_selections({ { anchor = 1, head = 4 }, { anchor = 6, head = 6 } }, 2)
                 local cs = ctx.view:cursors()
                 PROBE_N = #cs
                 PROBE_A1, PROBE_H1 = cs[1].anchor, cs[1].head
                 PROBE_PRIMARY = cs[2].primary
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert_eq!(rt.eval::<usize>("PROBE_N").unwrap(), 2);
        assert_eq!(rt.eval::<usize>("PROBE_A1").unwrap(), 1);
        assert_eq!(rt.eval::<usize>("PROBE_H1").unwrap(), 4);
        assert!(rt.eval::<bool>("PROBE_PRIMARY").unwrap());
    }

    #[tokio::test]
    async fn add_cursor_below_then_self_insert_hits_every_cursor() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "k"); // up to line 0
        key(&mut r, &rt, &mut d, v, "0"); // col 0
        runtime_define(
            &rt,
            r#"iota.command.define("add_below", function(ctx) iota.cursors.add_below(ctx) end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "add_below", &[])
                .unwrap()
        );
        set_state(&rt, v, "insert");
        key(&mut r, &rt, &mut d, v, "X"); // self-insert at both carets
        assert_eq!(view_text(&rt, v), "Xab\nXcd");
    }

    #[tokio::test]
    async fn select_all_matches_then_delete_clears_every_occurrence() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "x.x.x")
            .unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("zap", function(ctx)
                 iota.cursors.select_all_matches(ctx, "x")
                 iota.op.apply_selection(ctx, "delete")
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "zap", &[])
                .unwrap()
        );
        assert_eq!(view_text(&rt, v), "..");
    }

    // ── The search surface (docs/search.org) ─────────────────────────────

    #[tokio::test]
    async fn find_all_returns_bulk_matches_with_byte_ranges() {
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            local buf = iota.create_buffer("Cat cat concat")
            local m = buf:find_all({ pattern = "cat" })
            assert(#m == 2, "expected 2 literal matches, got " .. #m)
            assert(m[1].from == 4 and m[1].to == 7)
            assert(m[2].from == 11 and m[2].to == 14)
            assert(m.clipped == false)
        "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn query_builder_composes_flags_onto_the_spec() {
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            local buf = iota.create_buffer("Cat cat concat")
            local q = iota.query():literal("cat"):case_insensitive():whole_word()
            local m = buf:find_all(q)
            assert(#m == 2, "expected the two word-bounded matches, got " .. #m)
            assert(m[1].from == 0, "case-insensitive should catch 'Cat'")
            local scoped = buf:find_all(iota.query():literal("cat"):in_range(4, 14))
            assert(#scoped == 2 and scoped[1].from == 4)
        "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn bad_pattern_returns_nil_and_a_coded_error() {
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            local buf = iota.create_buffer("text")
            local m, err = buf:find_all({ pattern = "(", regex = true })
            assert(m == nil)
            assert(err.code == "bad_pattern", "got code " .. tostring(err.code))
            assert(type(err.message) == "string")
        "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn find_searches_forward_from_an_offset() {
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            local buf = iota.create_buffer("cat dog cat")
            local m = buf:find({ pattern = "cat" }, 1)
            assert(m.from == 8 and m.to == 11)
            assert(buf:find({ pattern = "fox" }, 0) == nil)
        "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn replace_all_expands_captures_and_returns_the_count() {
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            local buf = iota.create_buffer("a@b c@d")
            local n = buf:replace_all({ pattern = "(\\w)@(\\w)", regex = true }, "$2@$1")
            assert(n == 2, "expected 2 replacements, got " .. tostring(n))
            assert(buf:text() == "b@a d@c", "got " .. buf:text())
        "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn reserved_in_syntax_node_raises_loudly() {
        let (rt, _d, _r, _v) = setup();
        let err = rt
            .exec(
                r#"
                local buf = iota.create_buffer("text")
                buf:find_all({ pattern = "x", in_syntax_node = "fn" })
            "#,
            )
            .unwrap_err();
        assert!(err.to_string().contains("not implemented"));
    }

    #[tokio::test]
    async fn set_overlay_validates_and_stores_via_the_view() {
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            local buf = iota.create_buffer("cat dog cat")
            local view = iota.open_view(buf)
            view:set_overlay("search", {
              { from = 0, to = 3, group = "search.match" },
              { from = 8, to = 11, group = "search.current" },
            })
            view:clear_overlay("search")
        "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn set_overlay_rejects_bad_offsets() {
        let (rt, _d, _r, _v) = setup();
        let err = rt
            .exec(
                r#"
                local buf = iota.create_buffer("abc")
                local view = iota.open_view(buf)
                view:set_overlay("search", { { from = 0, to = 99, group = "search.match" } })
            "#,
            )
            .unwrap_err();
        assert!(err.to_string().contains("invalid"));
    }

    #[tokio::test]
    async fn set_overlay_skips_unknown_groups() {
        let (rt, _d, _r, _v) = setup();
        // An unthemed group is left unpainted (like an unmapped capture): the
        // call succeeds and stores nothing for that span.
        rt.exec(
            r#"
            local buf = iota.create_buffer("abc")
            local view = iota.open_view(buf)
            view:set_overlay("search", { { from = 0, to = 3, group = "no.such.group" } })
        "#,
        )
        .unwrap();
    }

    // ── Incremental search (docs/search.org) ─────────────────────────────

    fn state_of(rt: &LuaRuntime, v: ViewId) -> String {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        editor.view(v).unwrap().state().to_owned()
    }

    fn primary_span(rt: &LuaRuntime, v: ViewId) -> (usize, usize) {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(v).unwrap();
        let buffer = editor.buffer(view.buffer_id()).unwrap();
        let cursor = view.primary().resolve(buffer).unwrap();
        (cursor.anchor, cursor.head)
    }

    fn search_overlay_active(rt: &LuaRuntime, v: ViewId) -> bool {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        editor.view(v).unwrap().overlays().contains_key("search")
    }

    #[tokio::test]
    async fn incremental_search_jumps_live_and_accepts() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog cat")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "/");
        assert_eq!(state_of(&rt, v), "search");
        for token in ["d", "o", "g"] {
            key(&mut r, &rt, &mut d, v, token);
        }
        // Live jump, vim's bare-caret policy (select = false).
        assert_eq!(primary_span(&rt, v), (4, 4));
        assert!(search_overlay_active(&rt, v));
        key(&mut r, &rt, &mut d, v, "<cr>");
        assert_eq!(state_of(&rt, v), "normal");
        assert_eq!(primary_span(&rt, v), (4, 4));
        // vim keeps the highlight after accept (hlsearch).
        assert!(search_overlay_active(&rt, v));
    }

    #[tokio::test]
    async fn search_cancel_restores_the_origin() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "/");
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(primary_span(&rt, v), (4, 4));
        key(&mut r, &rt, &mut d, v, "<esc>");
        assert_eq!(state_of(&rt, v), "normal");
        assert_eq!(primary_span(&rt, v), (0, 0));
        assert!(!search_overlay_active(&rt, v));
    }

    #[tokio::test]
    async fn search_next_repeats_and_wraps() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog cat")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for token in ["/", "c", "a", "t", "<cr>"] {
            key(&mut r, &rt, &mut d, v, token);
        }
        // vim's `/` never lands on the match under the caret: the first `cat`
        // is stepped past to the second.
        assert_eq!(primary_span(&rt, v), (8, 8));
        key(&mut r, &rt, &mut d, v, "n"); // past the last match → wraps
        assert_eq!(primary_span(&rt, v), (0, 0));
        key(&mut r, &rt, &mut d, v, "n");
        assert_eq!(primary_span(&rt, v), (8, 8));
        key(&mut r, &rt, &mut d, v, "N"); // reverse
        assert_eq!(primary_span(&rt, v), (0, 0));
    }

    #[tokio::test]
    async fn search_history_recalls_on_up() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for token in ["/", "d", "o", "g", "<cr>"] {
            key(&mut r, &rt, &mut d, v, token);
        }
        key(&mut r, &rt, &mut d, v, "0");
        assert_eq!(primary_span(&rt, v), (0, 0));
        for token in ["/", "<up>", "<cr>"] {
            key(&mut r, &rt, &mut d, v, token);
        }
        assert_eq!(primary_span(&rt, v), (4, 4));
    }

    #[tokio::test]
    async fn search_select_all_builds_the_cursor_set() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "x.x.x")
            .unwrap();
        set_state(&rt, v, "normal");
        for token in ["/", "x", "<cr>"] {
            key(&mut r, &rt, &mut d, v, token);
        }
        runtime_define(
            &rt,
            r#"iota.command.define("zap-selected", function(ctx)
                 iota.op.apply_selection(ctx, "delete")
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "search-select-all", &[])
                .unwrap()
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "zap-selected", &[])
                .unwrap()
        );
        assert_eq!(view_text(&rt, v), "..");
    }

    #[tokio::test]
    async fn word_search_star_seeds_and_jumps() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat concat cat")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "*");
        // Whole-word: skips the 'cat' inside "concat", lands on the last.
        assert_eq!(primary_span(&rt, v), (11, 11));
    }

    // ── Background scope (docs/search.org) ────────────────────────────────

    /// Make every fixture "over threshold": the session searches an
    /// 8-byte window around the anchor synchronously and backgrounds the
    /// whole-buffer scan.
    fn install_tiny_scan_threshold(rt: &LuaRuntime) {
        crate::search_jobs::install_with_threshold(
            rt.lua(),
            Arc::new(Scheduler::new(Handle::current())),
            8,
        )
        .unwrap();
    }

    async fn drain_until_scan_installs(rt: &LuaRuntime) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while crate::search_jobs::install_next(rt.lua()).is_none() {
            assert!(std::time::Instant::now() < deadline, "scan never installed");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }

    fn overlay_span_count(rt: &LuaRuntime, v: ViewId) -> usize {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        editor
            .view(v)
            .unwrap()
            .overlays()
            .get("search")
            .map_or(0, |overlay| overlay.spans.len())
    }

    fn last_status(rt: &LuaRuntime) -> Option<String> {
        let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        effects.into_iter().rev().find_map(|effect| match effect {
            ui::UiEffect::Status(text) => Some(text),
            _ => None,
        })
    }

    #[tokio::test]
    async fn over_threshold_count_arrives_async_and_typing_supersedes() {
        let (rt, mut d, mut r, v) = setup();
        install_tiny_scan_threshold(&rt);
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog cat")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for token in ["/", "c", "a", "t"] {
            key(&mut r, &rt, &mut d, v, token);
        }
        // The anchor window covers only the first 'cat': one match painted
        // (match + current spans), and the echoed count covers only the window.
        assert_eq!(overlay_span_count(&rt, v), 2);
        assert_eq!(last_status(&rt).as_deref(), Some("/cat  1/1+?"));

        // Each keystroke superseded the previous scan, so exactly one result,
        // that of the "cat" scan, passes the generation gate and is installed.
        drain_until_scan_installs(&rt).await;
        assert_eq!(overlay_span_count(&rt, v), 3, "both matches painted");
        // The current match is the second: vim's `/` steps past the one
        // under the caret once the whole buffer's matches are known.
        assert_eq!(last_status(&rt).as_deref(), Some("/cat  2/2"));
        assert!(crate::search_jobs::install_next(rt.lua()).is_none());
    }

    #[tokio::test]
    async fn install_navigates_past_the_sync_window() {
        let (rt, mut d, mut r, v) = setup();
        install_tiny_scan_threshold(&rt);
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "xxxxxxxxxx dog")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for token in ["/", "d", "o", "g"] {
            key(&mut r, &rt, &mut d, v, token);
        }
        // The only match sits beyond the window: nothing to jump to yet, the
        // cursor rests at the origin.
        assert_eq!(primary_span(&rt, v), (0, 0));
        assert_eq!(last_status(&rt).as_deref(), Some("/dog  0/0+?"));

        // The whole-buffer result lands and the live jump crosses the window.
        drain_until_scan_installs(&rt).await;
        assert_eq!(primary_span(&rt, v), (11, 11));
        assert_eq!(last_status(&rt).as_deref(), Some("/dog  1/1"));
    }

    #[tokio::test]
    async fn leaving_the_session_cancels_the_scan() {
        let (rt, mut d, mut r, v) = setup();
        install_tiny_scan_threshold(&rt);
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog cat")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "/");
        key(&mut r, &rt, &mut d, v, "c");
        assert!(crate::search_jobs::has_pending(rt.lua(), v));
        key(&mut r, &rt, &mut d, v, "<esc>");
        assert!(!crate::search_jobs::has_pending(rt.lua(), v));
        assert_eq!(state_of(&rt, v), "normal");
        // The orphaned result never lands, even if the job outran the cancel.
        for _ in 0..50 {
            assert!(crate::search_jobs::install_next(rt.lua()).is_none());
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(!search_overlay_active(&rt, v));
        assert_eq!(primary_span(&rt, v), (0, 0));
    }

    // ── Project search (docs/search.org) ─────────────────────────────────

    /// The canonicalized tempdir as a fixture root, with Windows' `\\?\`
    /// verbatim prefix removed: Win32 performs no separator normalization on
    /// verbatim paths, so the jump's Lua-side `root .. "/" .. rel` join
    /// would produce an unopenable path.
    fn fixture_root(dir: &tempfile::TempDir) -> camino::Utf8PathBuf {
        let canonical =
            camino::Utf8PathBuf::from_path_buf(fs_err::canonicalize(dir.path()).unwrap()).unwrap();
        match canonical.as_str().strip_prefix(r"\\?\") {
            Some(stripped) => camino::Utf8PathBuf::from(stripped),
            None => canonical,
        }
    }

    /// Install the Rust-side project-search machinery (`iota.project`'s Lua
    /// half is already loaded by `install`/`setup`) and point the default
    /// workspace at `root`. `setup()` does neither of these.
    fn install_project_search(rt: &LuaRuntime, v: ViewId, root: &camino::Utf8Path) {
        crate::project_search::install(rt.lua(), Arc::new(Scheduler::new(Handle::current())));
        // Quote the root as a Lua literal: on Windows the canonicalized
        // tempdir carries `\\?\C:\...`, whose backslashes a bare
        // interpolation turns into invalid Lua escape sequences.
        let root_lit = format!(
            "\"{}\"",
            root.as_str().replace('\\', "\\\\").replace('"', "\\\"")
        );
        rt.exec(&format!("iota.workspace.current():set_root({root_lit})"))
            .unwrap();
        // `<cr>`/`q` on the results view fall through the active *state*'s
        // keymap before the `search-results` *mode* is consulted (state > mode
        // priority, DESIGN §8.1): the results view inherits whatever state the
        // splitting view was in. `insert` binds `<cr>` itself (vim's dot-repeat
        // wrapper), which would shadow the mode's jump binding, so pin the
        // origin view to `normal` before splitting off it.
        set_state(rt, v, "normal");
    }

    #[tokio::test]
    async fn project_search_streams_results_into_a_split_buffer() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        fs_err::write(root.join("a.txt"), "no match\ncat food").unwrap();
        fs_err::write(root.join("b.txt"), "another cat").unwrap();
        install_project_search(&rt, v, &root);

        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "project-search",
                &["cat".to_string()]
            )
            .unwrap()
        );
        drive_io(&rt, &mut d).await; // parked on search_wait until the walk finishes

        let (_client, results_view, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 2, "the command split a results window");

        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let results_buffer = editor.view(results_view).unwrap().buffer_id();
        let text = editor.buffer(results_buffer).unwrap().text();
        drop(editor);

        assert!(text.contains("a.txt:2:1: cat food"), "got: {text}");
        assert!(text.contains("b.txt:1:9: another cat"), "got: {text}");
    }

    /// `workspace-open` a project by `root_name`, type unsaved text into one
    /// of its files and search for it. Returns the results buffer's text.
    #[cfg(unix)]
    async fn search_for_typed_text(root_name: &str) -> String {
        let (rt, mut d, mut r, v) = setup_cua();
        crate::project_search::install(rt.lua(), Arc::new(Scheduler::new(Handle::current())));
        let dir = tempfile::tempdir().unwrap();
        let base = fixture_root(&dir);
        fs_err::create_dir_all(base.join("real/.git")).unwrap();
        fs_err::os::unix::fs::symlink(
            base.join("real").as_std_path(),
            base.join("link").as_std_path(),
        )
        .unwrap();
        let root = base.join(root_name);
        cmd(&mut r, &rt, &mut d, v, "workspace-open", &[root.as_str()]);
        let (_c, scratch, _w) = last_layout(&rt);
        let file = root.join("a.txt");
        // The untouched scratch loads the file in place, so the view stands.
        edit(&mut r, &rt, &mut d, scratch, file.as_str(), "stale\n").await;
        let on_a = scratch;
        // Type `needle` in the buffer only.
        for token in ["n", "e", "e", "d", "l", "e"] {
            key(&mut r, &rt, &mut d, on_a, token);
        }
        assert_eq!(
            view_text(&rt, on_a),
            "needlestale\n",
            "control: typed, unsaved"
        );
        cmd(&mut r, &rt, &mut d, on_a, "project-search", &["needle"]);
        drive_io(&rt, &mut d).await;
        rt.eval(
            r#"for _, b in ipairs(iota.buffers()) do
                 if iota.buffer.is_transient(b) then return b:text() end
               end
               return "(no results buffer)""#,
        )
        .unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn project_search_reads_open_buffers_under_a_symlinked_root() {
        let link = search_for_typed_text("link").await;
        assert!(link.contains("a.txt:1:1: needlestale"), "{link}");
    }

    /// A search whose results buffer becomes a file's before the walk is done
    /// stops there, whether through a save or a script binding the path: what
    /// it finds later does not go into the file's buffer.
    #[tokio::test]
    async fn a_late_walk_batch_leaves_results_that_became_a_file_alone() {
        for saved in [true, false] {
            let (rt, mut d, mut r, v) = setup();
            let dir = tempfile::tempdir().unwrap();
            let root = fixture_root(&dir);
            fs_err::write(root.join("a.txt"), "cat").unwrap();
            install_project_search(&rt, v, &root);
            cmd(&mut r, &rt, &mut d, v, "project-search", &["cat"]);
            assert_eq!(d.parked_count(), 1, "the walk has not reported yet");
            let (client, results_view, _) = last_layout(&rt);
            rt.exec(&format!(
                r#"local b = iota.buffers()[#iota.buffers()]
                   assert(iota.buffer.is_transient(b))
                   b:sync(); b:insert(0, "mine now"); b:set_file_path({:?})
                   if {saved} then
                     iota.hook.run("buffer-save", {{ buffer = b, path = b:file_path() }})
                   end"#,
                root.join("out.txt").as_str()
            ))
            .unwrap();
            let live: bool = rt
                .eval(&format!("return iota.project.__has_session({client})"))
                .unwrap();
            assert_eq!(live, !saved, "a save ends the session");

            drive_io(&rt, &mut d).await;

            assert_eq!(view_text(&rt, results_view), "mine now");
        }
    }

    /// The decorated text of `view`'s buffer, in order: `(line, text, style)`.
    fn decorated(rt: &LuaRuntime, view: ViewId) -> Vec<(usize, String, u32)> {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let id = editor.view(view).unwrap().buffer_id();
        let buffer = editor.buffer(id).unwrap();
        let lines: Vec<usize> = (0..buffer.len_lines()).collect();
        let spans =
            crate::decorations::merge_spans(rt.lua(), buffer, id, None, &lines).unwrap_or_default();
        let mut out = Vec::new();
        for line in lines {
            let text = buffer.line(line).unwrap();
            for span in spans.get(&line).into_iter().flatten() {
                out.push((line, text[span.start..span.end].to_owned(), span.style));
            }
        }
        out
    }

    /// What [`decorated`] gives for results of which the rows from `first` on
    /// are at `places`, each `(path, line:col)`.
    fn styled_places(
        rt: &LuaRuntime,
        first: usize,
        places: &[(&str, &str)],
    ) -> Vec<(usize, String, u32)> {
        let style = |group| {
            crate::highlight::style_for_group(rt.lua(), group)
                .unwrap()
                .unwrap()
        };
        let (path_style, place_style) = (style("function"), style("number"));
        places
            .iter()
            .enumerate()
            .flat_map(|(row, (path, place))| {
                [
                    (first + row, (*path).to_owned(), path_style),
                    (first + row, (*place).to_owned(), place_style),
                ]
            })
            .collect()
    }

    /// What `view`'s buffer is called, and whether it shows line numbers.
    fn name_and_numbers(rt: &LuaRuntime, view: ViewId) -> (Option<String>, bool) {
        let (id, name) = {
            let editor = rt.lua().app_data_ref::<Editor>().unwrap();
            let id = editor.view(view).unwrap().buffer_id();
            let name = editor.buffer(id).unwrap().display_name();
            (id, name.map(str::to_owned))
        };
        (name, crate::display::hints(rt.lua(), id).line_numbers)
    }

    #[tokio::test]
    async fn results_are_styled_and_a_reused_window_starts_clean() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        fs_err::write(root.join("a.txt"), "no match\ncat food\ncat 7:8: cat").unwrap();
        fs_err::write(root.join("béta.txt"), "another cat\none dog").unwrap();
        install_project_search(&rt, v, &root);

        cmd(&mut r, &rt, &mut d, v, "project-search", &["cat"]);
        drive_io(&rt, &mut d).await;
        let (_, results, _) = last_layout(&rt);
        let named = (Some("Search results".to_owned()), false);
        assert_eq!(name_and_numbers(&rt, results), named);
        let mut rows = decorated(&rt, results);
        // The walk visits the files in no fixed order.
        if view_text(&rt, results).starts_with('b') {
            rows = rows
                .into_iter()
                .map(|(row, text, style)| ((row + 2) % 3, text, style))
                .collect();
            rows.sort_by_key(|&(row, ..)| row);
        }
        assert_eq!(
            rows,
            styled_places(
                &rt,
                0,
                &[("a.txt", "2:1"), ("a.txt", "3:1"), ("béta.txt", "1:9")]
            )
        );

        cmd(&mut r, &rt, &mut d, v, "project-search", &["dog"]);
        drive_io(&rt, &mut d).await;
        assert_eq!(view_text(&rt, results), "béta.txt:2:5: one dog\n");
        assert_eq!(name_and_numbers(&rt, results), named);
        assert_eq!(
            decorated(&rt, results),
            styled_places(&rt, 0, &[("béta.txt", "2:5")])
        );

        cmd(&mut r, &rt, &mut d, v, "project-search", &["no such text"]);
        drive_io(&rt, &mut d).await;
        assert_eq!(decorated(&rt, results), []);
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let id = editor.view(results).unwrap().buffer_id();
        let held = editor.buffer(id).unwrap().mark_count();
        assert_eq!(held, 3, "the view holds the only marks left");
    }

    /// A batch is styled where it lands, below what the window holds already.
    #[tokio::test]
    async fn a_later_batch_of_results_is_styled_where_it_lands() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        fs_err::write(root.join("a.txt"), "cat").unwrap();
        install_project_search(&rt, v, &root);
        cmd(&mut r, &rt, &mut d, v, "project-search", &["cat"]);
        assert_eq!(d.parked_count(), 1, "the walk has not reported yet");
        let (_, results, _) = last_layout(&rt);
        rt.exec("local b = iota.buffers()[#iota.buffers()]; b:sync(); b:insert(0, 'a note\\n')")
            .unwrap();

        drive_io(&rt, &mut d).await;

        assert_eq!(view_text(&rt, results), "a note\na.txt:1:1: cat\n");
        assert_eq!(
            decorated(&rt, results),
            styled_places(&rt, 1, &[("a.txt", "1:1")])
        );
    }

    /// The window is called after what fills it, and one fill leaves nothing
    /// of its look to the next: rows that are no locations are plain.
    #[tokio::test]
    async fn each_fill_of_the_results_window_has_its_own_name_and_look() {
        let (rt, mut d, mut r, v) = setup();
        let ctx = format!(
            "local v = iota.buffers()[1]:views()[1]
             local ctx = {{ view = v, buffer = v:buffer(), client = {TEST_CLIENT} }}"
        );
        rt.exec(&format!(
            "{ctx} iota.project.results_fill(ctx,
               {{ 'a b.rs:3:14: error: x\\nsecond line', '1:2: no path', 'c.rs:5:6: y' }},
               {{ name = 'Diagnostics' }})"
        ))
        .unwrap();
        let (_, results, _) = last_layout(&rt);
        assert_eq!(
            name_and_numbers(&rt, results),
            (Some("Diagnostics".to_owned()), false)
        );
        let mut places = styled_places(&rt, 0, &[("a b.rs", "3:14")]);
        places.extend(styled_places(&rt, 3, &[("c.rs", "5:6")]));
        assert_eq!(decorated(&rt, results), places);

        for (command, args, name) in [
            ("list-commands", vec![], "Commands"),
            ("list-settings", vec![], "Settings"),
            ("describe-key", vec!["i"], "Key: i"),
            ("help", vec![], "Help"),
            ("help", vec!["window"], "Help: window"),
            ("describe-command", vec!["split"], "Command: split"),
            (
                "describe-mode",
                vec!["search-results"],
                "Mode: search-results",
            ),
            ("list-modes", vec![], "Modes"),
            ("list-hooks", vec![], "Hooks"),
            ("list-bindings", vec![], "Bindings"),
            ("list-buffers", vec![], "Buffers"),
            ("workspace-list", vec![], "Workspaces"),
        ] {
            cmd(&mut r, &rt, &mut d, v, command, &args);
            assert_eq!(
                name_and_numbers(&rt, results),
                (Some(name.to_owned()), false),
                "{command}"
            );
            assert_eq!(decorated(&rt, results), [], "{command}");
        }

        // A fill that gives no name does not keep the one before it.
        rt.exec(&format!("{ctx} iota.project.results_fill(ctx, {{ 'x' }})"))
            .unwrap();
        assert_eq!(
            name_and_numbers(&rt, results),
            (Some("Results".to_owned()), false)
        );
    }

    /// The rows a language server fills in are locations, styled like a
    /// search's, under the name of what was asked for.
    #[tokio::test]
    async fn the_lists_of_a_language_server_are_named_and_styled() {
        let (rt, mut d, mut r, v) = setup();
        rt.exec(
            "local place = { path = 'a.rs', line = 1, col = 2, text = 'x' }
             local found = function() return { locations = { place, place } } end
             iota.lsp.definition, iota.lsp.references, iota.lsp.symbols = found, found, found
             iota.lsp.__diagnostics = function()
               local row = { path = 'a.rs', line = 1, col = 2, severity = 'error', message = 'x' }
               return { row, row }
             end",
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "lsp-definition", &[]);
        let (_, results, _) = last_layout(&rt);
        for (command, args, name) in [
            ("lsp-definition", vec![], "Definitions"),
            ("lsp-references", vec![], "References"),
            ("lsp-symbols", vec!["x"], "Symbols"),
            ("lsp-diagnostics", vec![], "Diagnostics"),
        ] {
            cmd(&mut r, &rt, &mut d, v, command, &args);
            assert_eq!(
                name_and_numbers(&rt, results),
                (Some(name.to_owned()), false),
                "{command}"
            );
            assert_eq!(
                decorated(&rt, results),
                styled_places(&rt, 0, &[("a.rs", "1:2"), ("a.rs", "1:2")]),
                "{command}"
            );
        }
    }

    /// Results saved to a file look like that file from then on, and line
    /// numbers a user turned on in the window outlast the next fill.
    #[tokio::test]
    async fn results_that_became_a_file_lose_the_look_of_results() {
        let (rt, _d, _r, _v) = setup();
        let fill = "local v = iota.buffers()[1]:views()[1]
                    iota.project.results_fill({ view = v, buffer = v:buffer(), client = 1 },
                      { 'a.rs:1:2: x' }, { name = 'Definitions' })";
        rt.exec(fill).unwrap();
        let (_, results, _) = last_layout(&rt);
        rt.exec(
            "B = iota.buffers()[#iota.buffers()]
             iota.settings.set('display.line_numbers', true, { buffer = B })",
        )
        .unwrap();
        rt.exec(fill).unwrap();
        assert_eq!(
            name_and_numbers(&rt, results),
            (Some("Definitions".to_owned()), true)
        );

        rt.exec(
            "iota.settings.set('display.line_numbers', false, { buffer = B })
             B:set_file_path('/tmp/kept.txt')
             iota.hook.run('buffer-save', { buffer = B, path = B:file_path() })",
        )
        .unwrap();
        assert_eq!(name_and_numbers(&rt, results), (None, true));
        assert_eq!(decorated(&rt, results), []);
        assert_eq!(view_text(&rt, results), "a.rs:1:2: x\n");
    }

    #[tokio::test]
    async fn results_buffer_enter_jumps_to_the_match() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        fs_err::write(root.join("note.txt"), "hello cat world").unwrap();
        install_project_search(&rt, v, &root);

        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "project-search",
                &["cat".to_string()]
            )
            .unwrap()
        );
        drive_io(&rt, &mut d).await;
        let (_client, results_view, _windows) = last_layout(&rt);

        key(&mut r, &rt, &mut d, results_view, "<cr>");
        drive_io(&rt, &mut d).await; // the jump's `iota.io.edit` resumes the load

        // The origin view now shows the fixture file, cursor at the match
        // ("hello " is 6 bytes; "cat" starts at byte/col 6).
        assert_eq!(view_text(&rt, v), "hello cat world");
        assert_eq!(head(&rt, v), 6);
    }

    #[tokio::test]
    async fn results_buffer_q_cancels_and_closes_the_window() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        fs_err::write(root.join("a.txt"), "cat").unwrap();
        install_project_search(&rt, v, &root);

        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "project-search",
                &["cat".to_string()]
            )
            .unwrap()
        );
        drive_io(&rt, &mut d).await;
        let (_client, results_view, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 2);

        key(&mut r, &rt, &mut d, results_view, "q");
        d.pump(rt.lua()).unwrap();
        assert_eq!(d.parked_count(), 0, "cancel + close run synchronously");

        let (_client2, _focused2, windows2) = last_layout(&rt);
        assert_eq!(windows2.len(), 1, "the results window closed");

        // The session slot is gone, not stuck: a follow-up search opens a
        // fresh results window rather than silently doing nothing.
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "project-search",
                &["cat".to_string()]
            )
            .unwrap()
        );
        drive_io(&rt, &mut d).await;
        let (_client3, _focused3, windows3) = last_layout(&rt);
        assert_eq!(
            windows3.len(),
            2,
            "a fresh search opens a new results window"
        );
    }

    #[tokio::test]
    async fn a_closed_results_view_retires_the_session() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        fs_err::write(root.join("a.txt"), "cat").unwrap();
        install_project_search(&rt, v, &root);

        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "project-search",
                &["cat".to_string()]
            )
            .unwrap()
        );
        drive_io(&rt, &mut d).await;
        let (client, results_view, _windows) = last_layout(&rt);
        assert!(
            rt.eval::<bool>(&format!("return iota.project.__has_session({client})"))
                .unwrap()
        );

        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            editor.close_view(results_view).unwrap();
        }
        crate::view::notify_view_closed(rt.lua(), results_view);

        assert!(
            !rt.eval::<bool>(&format!("return iota.project.__has_session({client})"))
                .unwrap(),
            "the results view teardown retires the session"
        );
    }

    #[tokio::test]
    async fn a_results_view_closed_mid_walk_wakes_the_parked_consumer() {
        // No `drive_io` runs before the close, so the consumer is still
        // parked on `search_wait` when the results view goes: the cancel
        // must reach a live handle, not one `done` has already retired.
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        for i in 0..40 {
            fs_err::write(root.join(format!("f{i}.txt")), "cat\ncat\ncat").unwrap();
        }
        install_project_search(&rt, v, &root);

        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "project-search",
                &["cat".to_string()]
            )
            .unwrap()
        );
        assert!(d.parked_count() > 0, "expected a parked consumer");
        let (client, results_view, _windows) = last_layout(&rt);

        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            editor.close_view(results_view).unwrap();
        }
        crate::view::notify_view_closed(rt.lua(), results_view);

        assert!(
            !rt.eval::<bool>(&format!("return iota.project.__has_session({client})"))
                .unwrap(),
            "session retired"
        );
        // The cancel must wake the parked consumer, which must exit without
        // touching the destroyed view.
        drive_io(&rt, &mut d).await;
        assert_eq!(d.parked_count(), 0, "consumer never woke");
    }

    #[tokio::test]
    async fn a_closed_origin_view_leaves_jump_landing_in_the_results_window() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        fs_err::write(root.join("note.txt"), "hello cat world").unwrap();
        install_project_search(&rt, v, &root);

        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "project-search",
                &["cat".to_string()]
            )
            .unwrap()
        );
        drive_io(&rt, &mut d).await;
        let (_client, results_view, _windows) = last_layout(&rt);

        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            editor.close_view(v).unwrap();
        }
        crate::view::notify_view_closed(rt.lua(), v);

        key(&mut r, &rt, &mut d, results_view, "<cr>");
        drive_io(&rt, &mut d).await; // the jump's `iota.buffer.open` resumes the load

        // No origin left to focus: the match opens in the results window
        // itself (its leaf swaps to the file's buffer) rather than erroring
        // on the gone view.
        let (_client, landed, _windows) = last_layout(&rt);
        assert_eq!(view_text(&rt, landed), "hello cat world");
        assert_eq!(head(&rt, landed), 6);
    }

    #[tokio::test]
    async fn an_origin_view_closed_mid_walk_leaves_the_session_running() {
        // Closes the origin view while the walker is still parked, before
        // `drive_io` runs: the session survives an origin close mid-walk,
        // and the walk keeps streaming results into the results view.
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        for i in 0..40 {
            fs_err::write(root.join(format!("f{i}.txt")), "hello cat world").unwrap();
        }
        install_project_search(&rt, v, &root);

        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "project-search",
                &["cat".to_string()]
            )
            .unwrap()
        );
        assert!(d.parked_count() > 0, "expected a parked consumer");
        let (client, results_view, _windows) = last_layout(&rt);

        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            editor.close_view(v).unwrap();
        }
        crate::view::notify_view_closed(rt.lua(), v);

        drive_io(&rt, &mut d).await;
        assert!(
            rt.eval::<bool>(&format!("return iota.project.__has_session({client})"))
                .unwrap(),
            "only the origin went; the session lives"
        );
        let text = view_text(&rt, results_view);
        assert!(text.contains("f0.txt"), "results still streamed in: {text}");
    }

    // ── Replace (docs/search.org) ────────────────────────────────────────

    #[tokio::test]
    async fn replace_command_replaces_all_and_reports() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog cat")
            .unwrap();
        set_state(&rt, v, "normal");
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "replace",
                &["cat".to_string(), "bird".to_string()]
            )
            .unwrap()
        );
        assert_eq!(view_text(&rt, v), "bird dog bird");
    }

    #[tokio::test]
    async fn interactive_replace_walks_y_n_q() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat cat cat cat")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "replace-interactive",
                &["cat".to_string(), "dog".to_string()]
            )
            .unwrap()
        );
        assert_eq!(state_of(&rt, v), "replace-pending");
        key(&mut r, &rt, &mut d, v, "y"); // first → dog
        key(&mut r, &rt, &mut d, v, "n"); // second stays
        key(&mut r, &rt, &mut d, v, "y"); // third → dog
        key(&mut r, &rt, &mut d, v, "q"); // fourth stays
        assert_eq!(view_text(&rt, v), "dog cat dog cat");
        assert_eq!(state_of(&rt, v), "normal");
        assert!(!search_overlay_active(&rt, v));
    }

    #[tokio::test]
    async fn interactive_replace_bang_takes_the_rest() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat cat cat")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "replace-interactive",
                &["cat".to_string(), "dog".to_string()]
            )
            .unwrap()
        );
        key(&mut r, &rt, &mut d, v, "n");
        key(&mut r, &rt, &mut d, v, "!");
        assert_eq!(view_text(&rt, v), "cat dog dog");
        assert_eq!(state_of(&rt, v), "normal");
    }

    #[tokio::test]
    async fn interactive_replace_accepts_are_separate_undo_nodes() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat cat")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "replace-interactive",
                &["cat".to_string(), "dog".to_string()]
            )
            .unwrap()
        );
        key(&mut r, &rt, &mut d, v, "y");
        key(&mut r, &rt, &mut d, v, "y");
        assert_eq!(view_text(&rt, v), "dog dog");
        key(&mut r, &rt, &mut d, v, "u"); // vim undo: the last accept only
        assert_eq!(view_text(&rt, v), "dog cat");
        key(&mut r, &rt, &mut d, v, "u");
        assert_eq!(view_text(&rt, v), "cat cat");
    }

    #[tokio::test]
    async fn a_closed_view_clears_its_search_and_replace_sessions() {
        let (rt, mut d, mut r, v1) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v1, "cat cat")
            .unwrap();
        let v2 = {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            let buffer = editor.view(v1).unwrap().buffer_id();
            editor.open_view(buffer).unwrap()
        };
        rt.lua()
            .globals()
            .set("TEST_VIEW", crate::view::ViewHandle::new(v2))
            .unwrap();
        set_state(&rt, v2, "normal");
        key(&mut r, &rt, &mut d, v2, "0");
        key(&mut r, &rt, &mut d, v2, "/");
        key(&mut r, &rt, &mut d, v2, "c"); // still open, never accepted
        assert!(
            rt.eval::<bool>("return iota.search.__has_session(TEST_VIEW:id())")
                .unwrap()
        );
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v2,
                "replace-interactive",
                &["cat".to_string(), "dog".to_string()]
            )
            .unwrap()
        );
        assert_eq!(state_of(&rt, v2), "replace-pending");
        assert!(
            rt.eval::<bool>("return iota.search.__has_rsession(TEST_VIEW:id())")
                .unwrap()
        );

        // The server's teardown order: the core view is removed under the
        // editor borrow, and the state attached to it is removed once the
        // borrow has dropped.
        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            editor.close_view(v2).unwrap();
        }
        crate::view::notify_view_closed(rt.lua(), v2);

        assert!(
            !rt.eval::<bool>("return iota.search.__has_session(TEST_VIEW:id())")
                .unwrap()
        );
        assert!(
            !rt.eval::<bool>("return iota.search.__has_rsession(TEST_VIEW:id())")
                .unwrap()
        );
    }

    #[tokio::test]
    async fn an_unrelated_views_close_leaves_a_search_session_alone() {
        let (rt, mut d, mut r, v1) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v1, "cat cat")
            .unwrap();
        let v2 = {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            let buffer = editor.view(v1).unwrap().buffer_id();
            editor.open_view(buffer).unwrap()
        };
        rt.lua()
            .globals()
            .set("V1", crate::view::ViewHandle::new(v1))
            .unwrap();
        set_state(&rt, v1, "normal");
        key(&mut r, &rt, &mut d, v1, "0");
        key(&mut r, &rt, &mut d, v1, "/");
        key(&mut r, &rt, &mut d, v1, "c");
        assert!(
            rt.eval::<bool>("return iota.search.__has_session(V1:id())")
                .unwrap()
        );

        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            editor.close_view(v2).unwrap();
        }
        crate::view::notify_view_closed(rt.lua(), v2);

        assert!(
            rt.eval::<bool>("return iota.search.__has_session(V1:id())")
                .unwrap(),
            "an unrelated close must not drop another view's session"
        );
    }

    // ── Async replace-all (docs/search.org) ──────────────────────────────

    fn last_message(rt: &LuaRuntime) -> Option<String> {
        let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        effects.into_iter().rev().find_map(|effect| match effect {
            ui::UiEffect::Message(text) => Some(text),
            _ => None,
        })
    }

    #[tokio::test]
    async fn over_threshold_replace_gathers_in_background_and_applies() {
        let (rt, mut d, mut r, v) = setup();
        install_tiny_scan_threshold(&rt);
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog cat")
            .unwrap();
        set_state(&rt, v, "normal");
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "replace",
                &["cat".to_string(), "bird".to_string()]
            )
            .unwrap()
        );
        // Staged and parked on the gather effect: nothing applied yet.
        assert_eq!(d.parked_count(), 1);
        assert_eq!(view_text(&rt, v), "cat dog cat");

        drive_io(&rt, &mut d).await;
        assert_eq!(view_text(&rt, v), "bird dog bird");
        assert_eq!(last_status(&rt).as_deref(), Some("2 replacements"));

        // The batch is one undo node of its own (`transact_buffer`): the
        // first "u" reverts exactly the replace — even though the fixture's
        // insert burst was still an open coalescing group when the command
        // ran — and the second reverts that burst.
        key(&mut r, &rt, &mut d, v, "u");
        assert_eq!(view_text(&rt, v), "cat dog cat");
        key(&mut r, &rt, &mut d, v, "u");
        assert_eq!(view_text(&rt, v), "");
    }

    #[tokio::test]
    async fn under_threshold_replace_never_demotes() {
        let (rt, mut d, mut r, v) = setup();
        crate::search_jobs::install_with_threshold(
            rt.lua(),
            Arc::new(Scheduler::new(Handle::current())),
            1 << 20,
        )
        .unwrap();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog cat")
            .unwrap();
        set_state(&rt, v, "normal");
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "replace",
                &["cat".to_string(), "bird".to_string()]
            )
            .unwrap()
        );
        assert_eq!(d.parked_count(), 0);
        assert_eq!(view_text(&rt, v), "bird dog bird");
    }

    #[tokio::test]
    async fn over_threshold_replace_regathers_on_a_version_race() {
        let (rt, mut d, mut r, v) = setup();
        install_tiny_scan_threshold(&rt);
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog cat")
            .unwrap();
        set_state(&rt, v, "normal");
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "replace",
                &["cat".to_string(), "bird".to_string()]
            )
            .unwrap()
        );
        assert_eq!(d.parked_count(), 1);

        // Mutate the buffer while the command is parked: its staged snapshot is
        // now behind the buffer's live version, so the first commit is stale
        // and the loop re-gathers from the post-edit text.
        {
            let mut ed = rt.lua().app_data_mut::<Editor>().unwrap();
            let id = ed.view(v).unwrap().buffer_id();
            ed.buffer_mut(id).unwrap().insert(0, "cat ").unwrap();
        }

        drive_io(&rt, &mut d).await;
        assert_eq!(view_text(&rt, v), "bird bird dog bird");
        assert_eq!(last_status(&rt).as_deref(), Some("3 replacements"));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn over_threshold_replace_gives_up_under_sustained_editing() {
        let (rt, mut d, mut r, v) = setup();
        install_tiny_scan_threshold(&rt);
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog cat")
            .unwrap();
        set_state(&rt, v, "normal");
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "replace",
                &["cat".to_string(), "bird".to_string()]
            )
            .unwrap()
        );
        assert_eq!(d.parked_count(), 1);

        // Edit again between every resumption: each of the 3 rounds the loop
        // allows goes stale in turn, so it never gets a clean commit.
        // `pump_blocking` resumes exactly one segment per call. A plain
        // `drive_io` would run the whole retry loop to completion in one
        // shot, defeating the one-round-per-edit interleaving this test
        // needs (hence the multi-thread runtime: the blocking recv needs a
        // second worker to drive the gather job forward).
        for _ in 0..3 {
            {
                let mut ed = rt.lua().app_data_mut::<Editor>().unwrap();
                let id = ed.view(v).unwrap().buffer_id();
                ed.buffer_mut(id).unwrap().insert(0, "x ").unwrap();
            }
            assert!(d.pump_blocking(rt.lua(), Duration::from_secs(5)).unwrap());
        }

        assert_eq!(d.parked_count(), 0, "gives up after 3 stale rounds");
        let text = view_text(&rt, v);
        assert!(text.contains("cat"), "never applied: {text}");
        assert_eq!(
            last_message(&rt).as_deref(),
            Some("replace: buffer kept changing during replace")
        );
    }

    #[tokio::test]
    async fn over_threshold_replace_refuses_a_capped_match_set() {
        let (rt, mut d, mut r, v) = setup();
        install_tiny_scan_threshold(&rt);
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &"a".repeat(10_001))
            .unwrap();
        set_state(&rt, v, "normal");
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "replace",
                &["a".to_string(), "b".to_string()]
            )
            .unwrap()
        );
        drive_io(&rt, &mut d).await;

        let text = view_text(&rt, v);
        assert_eq!(text.len(), 10_001, "refused, not partially applied");
        assert!(text.starts_with('a'));
        let msg = last_message(&rt).unwrap();
        assert!(msg.contains("too many results"), "got: {msg}");
    }

    #[tokio::test]
    async fn bad_pattern_reports_without_parking() {
        let (rt, mut d, mut r, v) = setup();
        install_tiny_scan_threshold(&rt);
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog cat")
            .unwrap();
        set_state(&rt, v, "normal");
        runtime_define(
            &rt,
            r#"iota.command.define("bad-replace", function(ctx)
                 local count, err = iota.search.replace_all(ctx.buffer, { pattern = "(", regex = true }, "x")
                 BAD = err and err.code or "none"
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "bad-replace", &[])
                .unwrap()
        );
        // The pattern is compiled inside `stage_replace`, on the main
        // thread, before the first yield, so a mistyped pattern is reported
        // without ever parking.
        assert_eq!(d.parked_count(), 0);
        assert_eq!(rt.eval::<String>("return BAD").unwrap(), "bad_pattern");
    }

    #[tokio::test]
    async fn commit_blesses_the_stale_guard_for_the_rest_of_the_segment() {
        let (rt, mut d, mut r, v) = setup();
        install_tiny_scan_threshold(&rt);
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat dog cat")
            .unwrap();
        set_state(&rt, v, "normal");
        runtime_define(
            &rt,
            r#"iota.command.define("replace-then-read", function(ctx)
                 local count = iota.search.replace_all(ctx.buffer, { pattern = "cat" }, "bird")
                 local m = ctx.buffer:find_all({ pattern = "bird" })
                 FOUND = #m
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "replace-then-read", &[])
                .unwrap()
        );
        drive_io(&rt, &mut d).await;
        // A positional `find_all` call after the resumed apply must not
        // raise E_STALE: `commit_replace` blessed the guard at the version
        // it just applied.
        assert_eq!(rt.eval::<i64>("return FOUND").unwrap(), 2);
    }

    #[tokio::test]
    async fn range_scoped_replace_stays_synchronous() {
        let (rt, mut d, mut r, v) = setup();
        install_tiny_scan_threshold(&rt);
        // 11 bytes, over the 8-byte threshold, so without `in_range` this
        // would demote; the range scope must force the sync branch anyway.
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat cat cat")
            .unwrap();
        set_state(&rt, v, "normal");
        runtime_define(
            &rt,
            r#"iota.command.define("range-replace", function(ctx)
                 local count = iota.search.replace_all(
                   ctx.buffer,
                   { pattern = "cat", in_range = { from = 0, to = 3 } },
                   "dog"
                 )
                 RANGE_COUNT = count
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "range-replace", &[])
                .unwrap()
        );
        assert_eq!(d.parked_count(), 0);
        assert_eq!(view_text(&rt, v), "dog cat cat");
        assert_eq!(rt.eval::<i64>("return RANGE_COUNT").unwrap(), 1);
    }

    #[tokio::test]
    async fn commandline_history_recalls_on_up() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"PINGS = 0
               iota.command.define("ping", function() PINGS = PINGS + 1 end)"#,
        );
        set_state(&rt, v, "normal");
        for token in [":", "p", "i", "n", "g", "<cr>"] {
            key(&mut r, &rt, &mut d, v, token);
        }
        assert_eq!(rt.eval::<i64>("return PINGS").unwrap(), 1);
        for token in [":", "<up>", "<cr>"] {
            key(&mut r, &rt, &mut d, v, token);
        }
        assert_eq!(rt.eval::<i64>("return PINGS").unwrap(), 2);
    }

    /// Every core command is reachable from the ex line by name
    /// (docs/keybinding_packages.org), hyphens included (`:set-option`,
    /// `:lsp-rename`, `:workspace-close!`). Digits still end the name, so
    /// `:b2` is `:b 2`, and `:s` with `-` as its delimiter is still a
    /// substitute.
    #[tokio::test]
    async fn ex_line_reaches_hyphenated_command_names() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"PONGS = {}
               iota.command.define("ping-pong", function(ctx)
                 PONGS[#PONGS + 1] = table.concat(ctx.args, ",")
               end)"#,
        );
        set_state(&rt, v, "normal");
        for token in [
            ":", "p", "i", "n", "g", "-", "p", "o", "n", "g", " ", "x", "<cr>",
        ] {
            key(&mut r, &rt, &mut d, v, token);
        }
        assert_eq!(
            rt.eval::<String>("return table.concat(PONGS, ';')")
                .unwrap(),
            "x"
        );
        rt.exec(
            r#"
            local function parsed(line)
              local name, args = iota.vim.ex.parse(line)
              return name, args
            end
            local name, args = parsed("workspace-close! proj")
            assert(name == "workspace-close!" and args[1] == "proj", name)
            name, args = parsed("b2")
            assert(name == "b" and args[1] == "2", name)
            name, args = parsed("s-a-b-")
            assert(name == "s" and args.body == "-a-b-", tostring(name) .. " " .. tostring(args.body))
            name, args = parsed("3,5s/x/y/")
            assert(name == "s" and args.range and args.body == "/x/y/", name)
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn select_all_matches_accepts_spec_flags() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ax axx a")
            .unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("zap_regex", function(ctx)
                 iota.cursors.select_all_matches(ctx, "ax+", { regex = true })
                 iota.op.apply_selection(ctx, "delete")
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "zap_regex", &[])
                .unwrap()
        );
        assert_eq!(view_text(&rt, v), "  a");
    }

    #[tokio::test]
    async fn visual_extend_with_inclusive_motion_covers_the_word() {
        // `e` is inclusive; visual extend must grow the head past its last char
        // so the selection covers it. Parentheses around the motion call in Lua
        // would drop its `inclusive` result.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo bar")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "v"); // select "f"
        key(&mut r, &rt, &mut d, v, "e"); // extend to end of "foo" (inclusive)
        key(&mut r, &rt, &mut d, v, "d"); // delete "foo"
        assert_eq!(view_text(&rt, v), " bar");
    }

    #[tokio::test]
    async fn set_selections_rejects_a_bad_offset_without_corrupting_the_view() {
        // An out-of-bounds offset from Lua must raise and leave the view intact
        // (atomic restore), not empty it and panic the next op.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hi").unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("bad_sel", function(ctx)
                 BAD_RAISED = not pcall(function()
                   ctx.view:set_selections({ { anchor = 0, head = 9999 } })
                 end)
                 AFTER_COUNT = ctx.view:cursor_count()
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "bad_sel", &[])
                .unwrap()
        );
        assert!(rt.eval::<bool>("BAD_RAISED").unwrap());
        assert_eq!(rt.eval::<usize>("AFTER_COUNT").unwrap(), 1);
        // The view still works (would panic if the cursor set were emptied).
        key(&mut r, &rt, &mut d, v, "Z");
        assert_eq!(view_text(&rt, v), "hiZ");
    }

    #[tokio::test]
    async fn apply_selection_without_after_leaves_the_state_unchanged() {
        // Neutrality: the core verb path must not impose a resting state. An
        // operator with no `after` leaves the view's state as-is.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foobar")
            .unwrap();
        set_state(&rt, v, "custom");
        runtime_define(
            &rt,
            r#"
            iota.operator.define("mark_del", { apply = function(region)
              if region.from >= region.to then return {} end
              return { { op = "delete", start = region.from, ["end"] = region.to } }
            end })
            iota.command.define("del_keep", function(ctx)
              ctx.view:set_selections({ { anchor = 0, head = 3 } })
              iota.op.apply_selection(ctx, "mark_del")
            end)
            "#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "del_keep", &[])
                .unwrap()
        );
        assert_eq!(view_text(&rt, v), "bar");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "custom");
    }

    #[tokio::test]
    async fn add_below_over_a_multibyte_line_snaps_to_a_boundary() {
        // The target column may land mid-codepoint; add_vertical must snap to a
        // boundary rather than raise NotCharBoundary.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "xa\né")
            .unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("mb_add", function(ctx)
                 ctx.view:set_selections({ { anchor = 1, head = 1 } }) -- line 0, col 1
                 iota.cursors.add_below(ctx)
                 MB_N = ctx.view:cursor_count()
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "mb_add", &[])
                .unwrap()
        );
        assert_eq!(rt.eval::<usize>("MB_N").unwrap(), 2);
    }

    #[tokio::test]
    async fn multi_cursor_delete_is_one_undo_node() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcd")
            .unwrap();
        set_state(&rt, v, "normal");
        // Two cursors at columns 0 and 2.
        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            let (view, buffer) = editor.view_and_buffer_mut(v).unwrap();
            view.primary().move_to(buffer, 0).unwrap();
            view.add_cursor(buffer, 2).unwrap();
        }
        key(&mut r, &rt, &mut d, v, "x"); // delete forward at both → "bd"
        assert_eq!(view_text(&rt, v), "bd");
        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            assert!(editor.undo(v).unwrap());
        }
        assert_eq!(view_text(&rt, v), "abcd");
    }

    // ── `.`-repeat ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn dot_repeats_a_word_delete() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta gamma")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "w"); // delete "alpha " → "beta gamma"
        assert_eq!(view_text(&rt, v), "beta gamma");
        key(&mut r, &rt, &mut d, v, "."); // repeat → delete "beta "
        assert_eq!(view_text(&rt, v), "gamma");
    }

    #[tokio::test]
    async fn dot_repeats_again() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a b c d")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "w"); // "b c d"
        key(&mut r, &rt, &mut d, v, "."); // "c d"
        key(&mut r, &rt, &mut d, v, "."); // "d"
        assert_eq!(view_text(&rt, v), "d");
    }

    #[tokio::test]
    async fn dot_repeats_x() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdef")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "x"); // "bcdef"
        key(&mut r, &rt, &mut d, v, "."); // "cdef"
        assert_eq!(view_text(&rt, v), "cdef");
    }

    #[tokio::test]
    async fn dot_repeats_an_insert_session() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab").unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "i"); // insert at 0
        key(&mut r, &rt, &mut d, v, "X"); // "Xab", caret 1
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap(); // record "X"
        key(&mut r, &rt, &mut d, v, "."); // insert "X" at caret → "XXab"
        assert_eq!(view_text(&rt, v), "XXab");
    }

    #[tokio::test]
    async fn dot_repeats_a_change_with_its_inserted_text() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo bar")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "c");
        key(&mut r, &rt, &mut d, v, "w"); // change "foo " → insert
        key(&mut r, &rt, &mut d, v, "X"); // "Xbar"
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "Xbar");
        // vim's `<esc>` steps the caret back onto "X", so `.` sees the word
        // "Xbar" and changes the whole thing, not just "bar".
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "X");
    }

    #[tokio::test]
    async fn yank_does_not_become_the_dot_record() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aa bb cc dd")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "w"); // delete "aa " → "bb cc dd"
        key(&mut r, &rt, &mut d, v, "y");
        key(&mut r, &rt, &mut d, v, "w"); // yank (not a change)
        key(&mut r, &rt, &mut d, v, "."); // still repeats the delete → "cc dd"
        assert_eq!(view_text(&rt, v), "cc dd");
    }

    #[tokio::test]
    async fn dot_repeat_fans_out_to_every_cursor() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcd")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "x"); // record `x`; "bcd"
        // Add a second cursor; the recorded change replays at *current* cursors.
        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            let (view, buffer) = editor.view_and_buffer_mut(v).unwrap();
            view.add_cursor(buffer, 2).unwrap();
        }
        key(&mut r, &rt, &mut d, v, "."); // delete-forward at offsets 0 and 2 → "c"
        assert_eq!(view_text(&rt, v), "c");
    }

    #[tokio::test]
    async fn dot_repeat_ignores_caret_motion_during_insert() {
        // `i <right> <esc>` typed nothing; `.` must not re-insert pre-existing
        // buffer text, as a record sliced out of the buffer would.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "i"); // open insert session
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<right>", None)
            .unwrap(); // motion → dirty
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        key(&mut r, &rt, &mut d, v, "."); // nothing to repeat
        assert_eq!(view_text(&rt, v), "hello");
    }

    #[tokio::test]
    async fn dot_repeat_captures_backspace_corrected_insert() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "Z").unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "b");
        key(&mut r, &rt, &mut d, v, "c");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<bs>", None)
            .unwrap(); // drop 'c'
        key(&mut r, &rt, &mut d, v, "d"); // typed run is "abd"
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "abdZ");
        // vim's `<esc>` steps the caret back one, onto "d" rather than "Z", so
        // `.` re-inserts "abd" there instead of just before "Z".
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "ababddZ");
    }

    #[tokio::test]
    async fn dot_repeat_insert_text_is_position_independent() {
        // A sibling cursor before the primary shifts the primary's content; the
        // record must capture the *typed* text, not a buffer slice.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab").unwrap();
        set_state(&rt, v, "normal");
        runtime_define(
            &rt,
            r#"iota.command.define("twocur", function(ctx)
                 ctx.view:set_selections({ { anchor = 0, head = 0 }, { anchor = 1, head = 1 } }, 2)
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "twocur", &[])
                .unwrap()
        );
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "X"); // insert at both carets
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        key(&mut r, &rt, &mut d, v, "."); // re-insert the typed text
        let text = view_text(&rt, v);
        assert_eq!(text.replace('X', ""), "ab", "stale capture: {text}");
    }

    fn runtime_define(runtime: &LuaRuntime, code: &str) {
        runtime.exec(code).unwrap();
    }

    // ── Named registers (`"x`) + visual-op `.`-repeat ─────────────────

    #[tokio::test]
    async fn named_register_survives_a_later_unnamed_yank() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for t in ["\"", "a", "y", "w"] {
            key(&mut r, &rt, &mut d, v, t); // "ayw → register a holds "alpha "
        }
        key(&mut r, &rt, &mut d, v, "w"); // caret to "beta"
        key(&mut r, &rt, &mut d, v, "y");
        key(&mut r, &rt, &mut d, v, "w"); // unnamed yank of "beta"
        key(&mut r, &rt, &mut d, v, "0");
        for t in ["\"", "a", "P"] {
            key(&mut r, &rt, &mut d, v, t); // "aP → the named grab, not "beta"
        }
        assert_eq!(view_text(&rt, v), "alpha alpha beta");
    }

    #[tokio::test]
    async fn named_yank_mirrors_into_the_unnamed_register() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for t in ["\"", "a", "y", "w"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        key(&mut r, &rt, &mut d, v, "P"); // plain paste reads the mirror
        assert_eq!(view_text(&rt, v), "alpha alpha beta");
    }

    #[tokio::test]
    async fn named_delete_cuts_into_the_register_across_operator_pending() {
        // `"adw`: the register arrives with `d`, the region with `w`, so the
        // pending-operator record must keep the selection until then.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for t in ["\"", "a", "d", "w"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "beta");
        for t in ["\"", "a", "P"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "alpha beta");
    }

    #[tokio::test]
    async fn count_survives_the_register_prefix() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a b c d e f g")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for t in ["2", "\"", "a", "d", "w"] {
            key(&mut r, &rt, &mut d, v, t); // 2"adw → two WORDs
        }
        assert_eq!(view_text(&rt, v), "c d e f g");
    }

    #[tokio::test]
    async fn digit_register_names_are_registers_not_counts() {
        // The awaiting-register check runs before count accumulation, so `"2`
        // selects register "2" rather than starting a count.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for t in ["\"", "2", "y", "w", "\"", "2", "P"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "alpha alpha beta");
    }

    #[tokio::test]
    async fn escape_aborts_the_register_prefix_and_its_count() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcd")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "\"");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        // The abort cleared the whole pending state, so this is a bare `x`, not
        // `3x`.
        key(&mut r, &rt, &mut d, v, "x");
        assert_eq!(view_text(&rt, v), "bcd");
    }

    #[tokio::test]
    async fn register_prefix_works_in_visual_mode() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "v");
        key(&mut r, &rt, &mut d, v, "e"); // selection covers "alpha"
        for t in ["\"", "a", "y", "\"", "a", "P"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "alphaalpha beta");
    }

    #[tokio::test]
    async fn dot_repeat_uses_the_recorded_register() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aa bb cc")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for t in ["\"", "a", "d", "w"] {
            key(&mut r, &rt, &mut d, v, t); // register a = "aa "
        }
        key(&mut r, &rt, &mut d, v, "."); // replays "adw → register a = "bb "
        assert_eq!(view_text(&rt, v), "cc");
        for t in ["\"", "a", "P"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "bb cc");
    }

    #[tokio::test]
    async fn visual_delete_dot_repeats_the_extent() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdef")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "v");
        key(&mut r, &rt, &mut d, v, "l");
        key(&mut r, &rt, &mut d, v, "l"); // selection "abc"
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_text(&rt, v), "def");
        key(&mut r, &rt, &mut d, v, "."); // same amount of text from the caret
        assert_eq!(view_text(&rt, v), "");
    }

    #[tokio::test]
    async fn visual_change_dot_repeats_with_its_inserted_text() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aaa bbb")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "v");
        key(&mut r, &rt, &mut d, v, "l");
        key(&mut r, &rt, &mut d, v, "l"); // selection "aaa"
        key(&mut r, &rt, &mut d, v, "c"); // change → insert
        key(&mut r, &rt, &mut d, v, "X");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "X bbb");
        key(&mut r, &rt, &mut d, v, "w"); // caret to "bbb"
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "X X");
    }

    #[tokio::test]
    async fn visual_yank_still_does_not_record_for_dot() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aa bb")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "x"); // the dot record → "a bb"
        key(&mut r, &rt, &mut d, v, "v");
        key(&mut r, &rt, &mut d, v, "y"); // visual yank must not replace it
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), " bb");
    }

    #[tokio::test]
    async fn quote_self_inserts_in_the_neutral_insert_state() {
        // Only states opting into `register = "prefix"` intercept `"`.
        let (rt, mut d, mut r, v) = setup();
        key(&mut r, &rt, &mut d, v, "\"");
        assert_eq!(view_text(&rt, v), "\"");
    }

    // ── Blockwise (visual-block) editing ─────────────────────────────────

    fn cursor_count(runtime: &LuaRuntime, view: ViewId) -> usize {
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        editor.view(view).unwrap().cursor_count()
    }

    #[tokio::test]
    async fn block_delete_removes_the_rectangle() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcd\nefgh\nijkl")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "k", "0", "C-v", "l", "j", "j"] {
            key(&mut r, &rt, &mut d, v, t); // cols 0-1 × rows 0-2
        }
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_text(&rt, v), "cd\ngh\nkl");
        // The set collapses to a single caret at the block's top-left.
        assert_eq!(cursor_count(&rt, v), 1);
        // The whole rectangle is one undo node.
        key(&mut r, &rt, &mut d, v, "u");
        assert_eq!(view_text(&rt, v), "abcd\nefgh\nijkl");
    }

    #[tokio::test]
    async fn block_yank_then_paste_rebuilds_the_rectangle() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcd\nefgh")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "0", "C-v", "l", "j", "y"] {
            key(&mut r, &rt, &mut d, v, t); // yank block "ab" / "ef"
        }
        key(&mut r, &rt, &mut d, v, "l");
        key(&mut r, &rt, &mut d, v, "l");
        key(&mut r, &rt, &mut d, v, "P"); // slot j at (line + j, same column)
        assert_eq!(view_text(&rt, v), "ababcd\nefefgh");
    }

    #[tokio::test]
    async fn block_change_live_inserts_on_every_row_and_collapses_on_escape() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc\ndef")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "0", "C-v", "j", "c"] {
            key(&mut r, &rt, &mut d, v, t); // change col 0 on both rows
        }
        key(&mut r, &rt, &mut d, v, "X");
        // Live multi-row insert: every row already shows the typed text.
        assert_eq!(view_text(&rt, v), "Xbc\nXef");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(cursor_count(&rt, v), 1);
    }

    #[tokio::test]
    async fn block_short_rows_contribute_a_zero_width_caret() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcd\nx\nijkl")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "k", "0", "l", "l", "C-v", "l", "j", "j"] {
            key(&mut r, &rt, &mut d, v, t); // cols 2-3; row "x" is shorter
        }
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_text(&rt, v), "ab\nx\nij");
    }

    #[tokio::test]
    async fn block_paste_slots_stay_row_aligned_over_short_rows() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcd\nx\nijkl")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "k", "0", "l", "l", "C-v", "l", "j", "j", "y"] {
            key(&mut r, &rt, &mut d, v, t); // slots "cd" / "" / "kl"
        }
        key(&mut r, &rt, &mut d, v, "P");
        // The empty middle slot keeps row 2's slot on row 2.
        assert_eq!(view_text(&rt, v), "abcdcd\nx\nijklkl");
    }

    #[tokio::test]
    async fn block_paste_appends_rows_past_end_of_buffer() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "0", "C-v", "l", "j", "y"] {
            key(&mut r, &rt, &mut d, v, t); // yank block "ab" / "cd"
        }
        key(&mut r, &rt, &mut d, v, "j"); // caret to the last row
        key(&mut r, &rt, &mut d, v, "P");
        assert_eq!(view_text(&rt, v), "ab\nabcd\ncd");
    }

    #[tokio::test]
    async fn block_delete_dot_repeats_at_the_caret() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcd\nefgh\nijkl\nmnop")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "k", "k", "0", "C-v", "l", "j", "d"] {
            key(&mut r, &rt, &mut d, v, t); // delete cols 0-1 × rows 0-1
        }
        assert_eq!(view_text(&rt, v), "cd\ngh\nijkl\nmnop");
        key(&mut r, &rt, &mut d, v, "j");
        key(&mut r, &rt, &mut d, v, "j");
        key(&mut r, &rt, &mut d, v, "."); // same-size block at the caret
        assert_eq!(view_text(&rt, v), "cd\ngh\nkl\nop");
    }

    #[tokio::test]
    async fn block_change_dot_repeats_the_block_insert() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd\nef\ngh")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "k", "k", "0", "C-v", "j", "c"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        key(&mut r, &rt, &mut d, v, "X");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "Xb\nXd\nef\ngh");
        for t in ["j", "j", "0"] {
            key(&mut r, &rt, &mut d, v, t); // caret to row 2, col 0
        }
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "Xb\nXd\nXf\nXh");
    }

    #[tokio::test]
    async fn block_dollar_extends_to_the_head_rows_end() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdef\nabc\nabcdef")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "k", "0", "l", "C-v", "j", "j", "$"] {
            key(&mut r, &rt, &mut d, v, t); // col 1 → head row's end
        }
        key(&mut r, &rt, &mut d, v, "d");
        // Rows shorter than the block are ragged (clamped at their own end).
        assert_eq!(view_text(&rt, v), "a\na\na");
    }

    #[tokio::test]
    async fn block_register_prefix_selects_a_named_register() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "0", "C-v", "j", "\"", "a", "y"] {
            key(&mut r, &rt, &mut d, v, t); // register a = block "a" / "c"
        }
        key(&mut r, &rt, &mut d, v, "l");
        for t in ["\"", "a", "P"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "aab\nccd");
    }

    #[tokio::test]
    async fn block_escape_collapses_to_one_cursor() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "0", "C-v", "j", "l"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(cursor_count(&rt, v), 2);
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(cursor_count(&rt, v), 1);
        // Normal mode works after exit (caret rests on the head row).
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "x");
        assert_eq!(view_text(&rt, v), "ab\nd");
    }

    #[tokio::test]
    async fn block_x_deletes_the_rectangle_like_d() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcd\nefgh")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "0", "C-v", "l", "j", "x"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "cd\ngh");
        assert_eq!(cursor_count(&rt, v), 1);
    }

    #[tokio::test]
    async fn block_capital_i_inserts_at_the_left_edge_and_skips_short_rows() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcd\n\nefgh")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "k", "0", "l", "C-v", "l", "j", "j", "I"] {
            key(&mut r, &rt, &mut d, v, t); // cols 1-2 × rows 0-2; row 1 is empty
        }
        assert_eq!(state_of(&rt, v), "insert");
        key(&mut r, &rt, &mut d, v, "X");
        // vim: a row that ends before the block's left edge stays unmodified.
        assert_eq!(view_text(&rt, v), "aXbcd\n\neXfgh");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(cursor_count(&rt, v), 1);
        assert_eq!(state_of(&rt, v), "normal");
    }

    #[tokio::test]
    async fn block_capital_a_appends_after_the_right_edge_padding_short_rows() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcd\nab\nabcd")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "k", "0", "l", "C-v", "l", "j", "j", "A"] {
            key(&mut r, &rt, &mut d, v, t); // cols 1-2; the middle row stops at col 1
        }
        key(&mut r, &rt, &mut d, v, "X");
        // vim: the short row is padded out to the block's edge first.
        assert_eq!(view_text(&rt, v), "abcXd\nab X\nabcXd");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(cursor_count(&rt, v), 1);
        // Pads and typed text are one undo node.
        key(&mut r, &rt, &mut d, v, "u");
        assert_eq!(view_text(&rt, v), "abcd\nab\nabcd");
    }

    #[tokio::test]
    async fn block_dollar_then_a_appends_at_every_rows_own_end() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\nabcd\na")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "k", "0", "C-v", "j", "j", "$", "A", ";"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        // No padding after `$`: each row gets the text at its own end.
        assert_eq!(view_text(&rt, v), "ab;\nabcd;\na;");
    }

    #[tokio::test]
    async fn block_dollar_is_ragged_on_rows_longer_than_the_head_row() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdef\nabc")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "0", "l", "C-v", "j", "$", "d"] {
            key(&mut r, &rt, &mut d, v, t); // the head row is the short one
        }
        // Every row runs to its own end, not to the head row's column.
        assert_eq!(view_text(&rt, v), "a\na");
    }

    #[tokio::test]
    async fn block_capital_i_dot_repeats_the_block_insert() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd\nef\ngh")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "k", "k", "0", "C-v", "j", "I", "X"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "Xab\nXcd\nef\ngh");
        for t in ["j", "j", "0", "."] {
            key(&mut r, &rt, &mut d, v, t); // a same-height block at the caret
        }
        assert_eq!(view_text(&rt, v), "Xab\nXcd\nXef\nXgh");
    }

    #[tokio::test]
    async fn block_selections_never_split_multibyte_chars() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "αβ\nγδ")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["k", "0", "C-v", "l", "j"] {
            key(&mut r, &rt, &mut d, v, t); // both 2-byte cols on both rows
        }
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_text(&rt, v), "\n");
    }

    // ── Tree-sitter foundation (docs/treesitter.org) ─────────────────────

    #[tokio::test]
    async fn syntax_node_at_reports_structure_through_lua() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() { let x = 1; }")
            .unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("probe", function(ctx)
                 ctx.buffer:set_language("rust")
                 PROBE_LANG = ctx.buffer:language()
                 PROBE_KIND = ctx.buffer:syntax_node_at(16, 17).kind
                 local chain = ctx.buffer:syntax_node_at(16, 17, { ancestors = true })
                 PROBE_ROOT = chain[#chain].kind
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert_eq!(rt.eval::<String>("PROBE_LANG").unwrap(), "rust");
        assert_eq!(rt.eval::<String>("PROBE_KIND").unwrap(), "identifier");
        assert_eq!(rt.eval::<String>("PROBE_ROOT").unwrap(), "source_file");
    }

    #[tokio::test]
    async fn syntax_tree_follows_edits_through_the_editing_pipeline() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() {  }")
            .unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("attach", function(ctx) ctx.buffer:set_language("rust") end)
               iota.command.define("probe", function(ctx)
                 local n = ctx.buffer:syntax_node_at(12, 13)
                 PROBE_KIND = n and n.kind or "?"
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "attach", &[])
                .unwrap()
        );

        // Type a let-binding into the braces via the normal editing pipeline,
        // then undo it; the tree must track both directions incrementally.
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "1");
        key(&mut r, &rt, &mut d, v, "2");
        key(&mut r, &rt, &mut d, v, "l"); // 12l: caret between the braces' spaces
        key(&mut r, &rt, &mut d, v, "i");
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "let y = 2;")
            .unwrap();
        assert_eq!(view_text(&rt, v), "fn main() { let y = 2; }");
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert_eq!(rt.eval::<String>("PROBE_KIND").unwrap(), "let_declaration");

        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        key(&mut r, &rt, &mut d, v, "u");
        assert_eq!(view_text(&rt, v), "fn main() {  }");
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert_ne!(rt.eval::<String>("PROBE_KIND").unwrap(), "let_declaration");
    }

    #[tokio::test]
    async fn syntax_detach_and_no_language_return_nil() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() {}")
            .unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("probe", function(ctx)
                 NO_LANG = ctx.buffer:syntax_node_at(0) == nil
                 ctx.buffer:set_language("rust")
                 ATTACHED = ctx.buffer:syntax_node_at(0) ~= nil
                 ctx.buffer:set_language(nil)
                 DETACHED = ctx.buffer:language() == nil
                     and ctx.buffer:syntax_node_at(0) == nil
                 UNKNOWN_RAISES = not pcall(function()
                   ctx.buffer:set_language("cobol")
                 end)
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert!(rt.eval::<bool>("NO_LANG").unwrap());
        assert!(rt.eval::<bool>("ATTACHED").unwrap());
        assert!(rt.eval::<bool>("DETACHED").unwrap());
        assert!(rt.eval::<bool>("UNKNOWN_RAISES").unwrap());
    }

    #[tokio::test]
    async fn describe_node_reports_the_chain_on_the_status_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() { let x = 1; }")
            .unwrap();
        set_state(&rt, v, "normal");
        // Caret to `x` (offset 16): line start, then 16 rights.
        key(&mut r, &rt, &mut d, v, "0");
        for _ in 0..16 {
            key(&mut r, &rt, &mut d, v, "l");
        }
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "set-language",
                &["rust".into()]
            )
            .unwrap()
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "describe-node", &[])
                .unwrap()
        );
        let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        let status = effects
            .iter()
            .rev()
            .find_map(|e| match e {
                ui::UiEffect::Status(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap();
        assert!(status.starts_with("identifier"), "got: {status}");
        assert!(status.ends_with("source_file"), "got: {status}");
    }

    // ── Queries, bulk captures, capture→group policy ─────────────────────

    #[tokio::test]
    async fn syntax_captures_returns_bulk_spans_with_known_offsets() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() { let x = 1; }")
            .unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("probe", function(ctx)
                 ctx.buffer:set_language("rust")
                 local q = iota.syntax.highlights_query("rust")
                 local caps = ctx.buffer:syntax_captures(q)
                 TOTAL = #caps
                 FN_KEYWORD, MAIN_FN, ORDERED = false, false, true
                 local last = 0
                 for _, c in ipairs(caps) do
                   if c.capture == "keyword" and c.from == 0 and c.to == 2 then
                     FN_KEYWORD = true
                   end
                   if c.capture == "function" and c.from == 3 and c.to == 7
                       and c.kind == "identifier" then
                     MAIN_FN = true
                   end
                   if c.from < last then ORDERED = false end
                   last = c.from
                 end
                 -- Range restriction: only captures intersecting `fn`.
                 local narrow = ctx.buffer:syntax_captures(q, { from = 0, to = 2 })
                 NARROW_OK = #narrow >= 1 and #narrow < TOTAL
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert!(rt.eval::<usize>("TOTAL").unwrap() >= 5);
        assert!(rt.eval::<bool>("FN_KEYWORD").unwrap());
        assert!(rt.eval::<bool>("MAIN_FN").unwrap());
        assert!(rt.eval::<bool>("ORDERED").unwrap());
        assert!(rt.eval::<bool>("NARROW_OK").unwrap());
    }

    #[tokio::test]
    async fn syntax_captures_without_language_is_nil_and_bad_query_raises() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() {}")
            .unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("probe", function(ctx)
                 NO_LANG = ctx.buffer:syntax_captures("(identifier) @id") == nil
                 ctx.buffer:set_language("rust")
                 BAD_RAISES = not pcall(function()
                   ctx.buffer:syntax_captures("(no_such_node) @x")
                 end)
                 GOOD_AFTER_BAD = #ctx.buffer:syntax_captures("(identifier) @id") > 0
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert!(rt.eval::<bool>("NO_LANG").unwrap());
        assert!(rt.eval::<bool>("BAD_RAISES").unwrap());
        // The failed compile must not have dropped the syntax state.
        assert!(rt.eval::<bool>("GOOD_AFTER_BAD").unwrap());
    }

    #[tokio::test]
    async fn capture_groups_resolve_with_dotted_fallback() {
        let (rt, _d, _r, _v) = setup();
        // Exact, single-step fallback, multi-step fallback, alias families
        // from both grammars' vocabularies, and an unmapped name.
        for (capture, group) in [
            ("keyword", "keyword"),
            ("function.macro", "function"),
            ("keyword.return", "keyword"),
            ("method.call", "function"),
            ("punctuation.bracket", "punctuation"),
            ("repeat", "keyword"),
            ("string.escape", "string"),
        ] {
            let got: String = rt
                .eval(&format!("iota.syntax.group_for({capture:?})"))
                .unwrap();
            assert_eq!(got, group, "capture {capture}");
        }
        let unmapped: Option<String> = rt
            .eval(r#"iota.syntax.group_for("zebra.stripes")"#)
            .unwrap();
        assert_eq!(unmapped, None);
        // The table is policy: user overrides win.
        let overridden: String = rt
            .eval(
                r#"(function() iota.syntax.capture_groups.zebra = "animal"
                      return iota.syntax.group_for("zebra.stripes") end)()"#,
            )
            .unwrap();
        assert_eq!(overridden, "animal");
    }

    // ── Retained node handles + structural motions ───────────────────────

    #[tokio::test]
    async fn syntax_node_handles_navigate_structure() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() { let x = 1; }")
            .unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("probe", function(ctx)
                 ctx.buffer:set_language("rust")
                 local node = ctx.buffer:syntax_node(16, 17) -- inside `x`
                 KIND = node:kind()
                 local from, to = node:range()
                 RANGE_OK = from == 16 and to == 17
                 local decl = node:parent()
                 while decl and decl:kind() ~= "let_declaration" do decl = decl:parent() end
                 FOUND_LET = decl ~= nil
                 local root = ctx.buffer:syntax_root()
                 ROOT_KIND = root:kind()
                 local fn_node = root:child(1)
                 FN_KIND = fn_node:kind()
                 COUNT_OK = root:child_count() == 1 and #root:children() == 1
                     and root:child(2) == nil
                 NAME = ctx.buffer:slice(fn_node:field("name"):range())
                 NO_FIELD = fn_node:field("no_such_field") == nil
                 LONELY = fn_node:next_sibling() == nil and fn_node:prev_sibling() == nil
                 -- Neutral structural toolbox over the same tree.
                 NEXT_NIL = iota.syntax.next_object(ctx.buffer, 0, "function") == nil
                 local inner = iota.syntax.object_region(ctx.buffer, 16, "function", true)
                 INNER_OK = inner.from == 12 and inner.to == 22
                 local around = iota.syntax.object_region(ctx.buffer, 16, "function", false)
                 AROUND_OK = around.from == 0 and around.to == 24
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert_eq!(rt.eval::<String>("KIND").unwrap(), "identifier");
        assert!(rt.eval::<bool>("RANGE_OK").unwrap());
        assert!(rt.eval::<bool>("FOUND_LET").unwrap());
        assert_eq!(rt.eval::<String>("ROOT_KIND").unwrap(), "source_file");
        assert_eq!(rt.eval::<String>("FN_KIND").unwrap(), "function_item");
        assert!(rt.eval::<bool>("COUNT_OK").unwrap());
        assert_eq!(rt.eval::<String>("NAME").unwrap(), "main");
        assert!(rt.eval::<bool>("NO_FIELD").unwrap());
        assert!(rt.eval::<bool>("LONELY").unwrap());
        assert!(rt.eval::<bool>("NEXT_NIL").unwrap());
        assert!(rt.eval::<bool>("INNER_OK").unwrap());
        assert!(rt.eval::<bool>("AROUND_OK").unwrap());
    }

    #[tokio::test]
    async fn stale_node_handles_raise_e_stale() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() {}")
            .unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("mk", function(ctx)
                 NO_LANG = ctx.buffer:syntax_node(0) == nil
                 ctx.buffer:set_language("rust")
                 NODE = ctx.buffer:syntax_node(3) -- `main`
                 LIVE_KIND = NODE:kind()
               end)
               iota.command.define("edit_then_use", function(ctx)
                 ctx.buffer:insert(0, "// c\n")
                 local ok, err = pcall(function() return NODE:kind() end)
                 EDIT_STALE = not ok and tostring(err):find("E_STALE") ~= nil
                 REFRESH_KIND = ctx.buffer:syntax_node(8):kind()
               end)
               iota.command.define("reattach_then_use", function(ctx)
                 NODE = ctx.buffer:syntax_node(8)
                 ctx.buffer:set_language(nil)
                 local ok1, err1 = pcall(function() return NODE:kind() end)
                 DETACH_STALE = not ok1 and tostring(err1):find("E_STALE") ~= nil
                 -- Re-attach leaves the buffer version untouched; only the
                 -- epoch tells the old handle its tree is gone.
                 ctx.buffer:set_language("rust")
                 local ok2, err2 = pcall(function() return NODE:kind() end)
                 EPOCH_STALE = not ok2 and tostring(err2):find("E_STALE") ~= nil
               end)"#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "mk", &[])
                .unwrap()
        );
        assert!(rt.eval::<bool>("NO_LANG").unwrap());
        assert_eq!(rt.eval::<String>("LIVE_KIND").unwrap(), "identifier");
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "edit_then_use", &[])
                .unwrap()
        );
        assert!(rt.eval::<bool>("EDIT_STALE").unwrap());
        assert_eq!(rt.eval::<String>("REFRESH_KIND").unwrap(), "identifier");
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "reattach_then_use", &[])
                .unwrap()
        );
        assert!(rt.eval::<bool>("DETACH_STALE").unwrap());
        assert!(rt.eval::<bool>("EPOCH_STALE").unwrap());
    }

    #[tokio::test]
    async fn bracket_f_jumps_between_functions() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "fn a() {}\nfn b() {}\nfn c() {}",
        )
        .unwrap();
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "set-language",
                &["rust".into()]
            )
            .unwrap()
        );
        set_state(&rt, v, "normal");
        for t in ["k", "k", "0"] {
            key(&mut r, &rt, &mut d, v, t);
        }

        // `]f` lands on `fn b` (offset 10); `x` proves where the caret is.
        key(&mut r, &rt, &mut d, v, "]");
        key(&mut r, &rt, &mut d, v, "f");
        key(&mut r, &rt, &mut d, v, "x");
        assert_eq!(view_text(&rt, v), "fn a() {}\nn b() {}\nfn c() {}");

        // Undo puts the caret back at 10; a counted `2]f` saturates at the
        // last function (`fn c`, offset 20).
        key(&mut r, &rt, &mut d, v, "u");
        for t in ["2", "]", "f", "x"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "fn a() {}\nfn b() {}\nn c() {}");

        // `[f` from inside `fn c` jumps back to `fn b`'s start.
        key(&mut r, &rt, &mut d, v, "u");
        for t in ["[", "f", "x"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "fn a() {}\nn b() {}\nfn c() {}");
    }

    #[tokio::test]
    async fn function_text_objects_drive_operators() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() { let x = 1; }")
            .unwrap();
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "set-language",
                &["rust".into()]
            )
            .unwrap()
        );
        set_state(&rt, v, "normal");
        // Caret onto `x` (offset 16).
        key(&mut r, &rt, &mut d, v, "0");
        for _ in 0..16 {
            key(&mut r, &rt, &mut d, v, "l");
        }

        // `dif` deletes the body's contents, keeping the braces.
        for t in ["d", "i", "f"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "fn main() {  }");

        // `daf` takes the whole function.
        key(&mut r, &rt, &mut d, v, "u");
        for t in ["0", "d", "a", "f"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "");
    }

    #[tokio::test]
    async fn visual_bracket_f_extends_the_selection() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn a() {}\nfn b() {}")
            .unwrap();
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "set-language",
                &["rust".into()]
            )
            .unwrap()
        );
        set_state(&rt, v, "normal");
        for t in ["k", "0", "v", "]", "f", "d"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(
            view_text(&rt, v),
            "n b() {}",
            "inclusive of the character the motion lands on"
        );
    }

    #[tokio::test]
    async fn describe_captures_reports_groups_on_the_status_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() { let x = 1; }")
            .unwrap();
        set_state(&rt, v, "normal");
        // Caret to offset 0 (`fn`, a keyword capture).
        key(&mut r, &rt, &mut d, v, "0");
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "set-language",
                &["rust".into()]
            )
            .unwrap()
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "describe-captures", &[])
                .unwrap()
        );
        let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        let status = effects
            .iter()
            .rev()
            .find_map(|e| match e {
                ui::UiEffect::Status(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap();
        assert!(status.contains("@keyword → keyword"), "got: {status}");
    }

    // ── Indentation (docs/treesitter.org) ────────────────────────────────

    /// Attach `lang`, record `indent_at` for every line (`-1` = no opinion),
    /// then reindent every line in place.
    fn probe_and_reindent(rt: &LuaRuntime, lang: &str) {
        runtime_define(
            rt,
            &format!(
                r#"iota.command.define("probe", function(ctx)
                     ctx.buffer:set_language("{lang}")
                     LEVELS = {{}}
                     for i = 0, ctx.buffer:len_lines() - 1 do
                       LEVELS[i + 1] = iota.syntax.indent_at(ctx.buffer, i) or -1
                     end
                     for i = 0, ctx.buffer:len_lines() - 1 do
                       iota.syntax.reindent_line(ctx.buffer, i)
                     end
                   end)"#
            ),
        );
    }

    #[tokio::test]
    async fn rust_indent_levels_ignore_existing_whitespace() {
        let (rt, mut d, mut r, v) = setup();
        // Deliberately unindented: levels are counted from tree containment
        // so they must not depend on the whitespace already present.
        r.feed_text(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "fn main() {\nif x {\na();\n} else {\nb();\n}\n}",
        )
        .unwrap();
        probe_and_reindent(&rt, "rust");
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert_eq!(
            rt.eval::<Vec<i64>>("LEVELS").unwrap(),
            vec![0, 1, 2, 1, 2, 1, 0],
        );
        assert_eq!(
            view_text(&rt, v),
            "fn main() {\n    if x {\n        a();\n    } else {\n        b();\n    }\n}",
        );
    }

    #[tokio::test]
    async fn lua_indent_levels_handle_keyword_blocks() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "local function f()\nif x then\na()\nelse\nb()\nend\nend",
        )
        .unwrap();
        probe_and_reindent(&rt, "lua");
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert_eq!(
            rt.eval::<Vec<i64>>("LEVELS").unwrap(),
            vec![0, 1, 2, 1, 2, 1, 0],
        );
        // The lua indent unit is two spaces (iota.syntax.indent_units).
        assert_eq!(
            view_text(&rt, v),
            "local function f()\n  if x then\n    a()\n  else\n    b()\n  end\nend",
        );
    }

    #[tokio::test]
    async fn indent_inside_a_string_has_no_opinion() {
        let (rt, mut d, mut r, v) = setup();
        // Line 2 sits inside a multi-line string literal: reindenting it
        // would change the string's contents, so indent_at must return nil
        // and reindent must leave it untouched.
        r.feed_text(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "fn main() {\nlet s = \"a\nb\";\n}",
        )
        .unwrap();
        probe_and_reindent(&rt, "rust");
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert_eq!(rt.eval::<Vec<i64>>("LEVELS").unwrap(), vec![0, 1, -1, 0]);
        assert_eq!(view_text(&rt, v), "fn main() {\n    let s = \"a\nb\";\n}");
    }

    #[tokio::test]
    async fn cr_auto_indents_the_new_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() {\n}")
            .unwrap();
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "set-language",
                &["rust".into()]
            )
            .unwrap()
        );
        // Caret to the end of line 0 (after `{`), then open a line and type.
        key(&mut r, &rt, &mut d, v, "<up>");
        key(&mut r, &rt, &mut d, v, "<end>");
        key(&mut r, &rt, &mut d, v, "<cr>");
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "let x = 1;")
            .unwrap();
        assert_eq!(view_text(&rt, v), "fn main() {\n    let x = 1;\n}");
    }

    #[tokio::test]
    async fn cr_between_braces_leaves_the_closer_dedented() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() {}")
            .unwrap();
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "set-language",
                &["rust".into()]
            )
            .unwrap()
        );
        // Caret between the braces; the `}` becomes the new line's first
        // token, so the branch rule keeps it at level 0.
        key(&mut r, &rt, &mut d, v, "<left>");
        key(&mut r, &rt, &mut d, v, "<cr>");
        assert_eq!(view_text(&rt, v), "fn main() {\n}");
    }

    #[tokio::test]
    async fn cr_after_an_unclosed_brace_indents_while_typing() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "fn main() {")
            .unwrap();
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "set-language",
                &["rust".into()]
            )
            .unwrap()
        );
        // The unclosed `{` parses as a flat ERROR that ends before the fresh
        // blank line, so this exercises both recoveries: the blank-line probe
        // at the `{` line's end, then the ERROR begin while typing.
        key(&mut r, &rt, &mut d, v, "<cr>");
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "let x = 1;")
            .unwrap();
        assert_eq!(view_text(&rt, v), "fn main() {\n    let x = 1;");
        key(&mut r, &rt, &mut d, v, "<cr>");
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "}").unwrap();
        assert_eq!(view_text(&rt, v), "fn main() {\n    let x = 1;\n    }");
        // Balanced now: the branch rule snaps the closer back to level 0.
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "indent-line", &[])
                .unwrap()
        );
        assert_eq!(view_text(&rt, v), "fn main() {\n    let x = 1;\n}");
    }

    #[tokio::test]
    async fn cr_without_language_is_a_plain_newline() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "<cr>");
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "world")
            .unwrap();
        assert_eq!(view_text(&rt, v), "hello\nworld");
    }

    #[tokio::test]
    async fn indent_line_command_fixes_the_caret_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "fn main() {\n        let x = 1;\n}",
        )
        .unwrap();
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "set-language",
                &["rust".into()]
            )
            .unwrap()
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "k"); // caret onto the over-indented line
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "indent-line", &[])
                .unwrap()
        );
        assert_eq!(view_text(&rt, v), "fn main() {\n    let x = 1;\n}");
    }

    #[tokio::test]
    async fn describe_indent_reports_the_level_on_the_status_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "fn main() {\nlet x = 1;\n}",
        )
        .unwrap();
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "set-language",
                &["rust".into()]
            )
            .unwrap()
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "k"); // caret onto the body line
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "describe-indent", &[])
                .unwrap()
        );
        let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        let status = effects
            .iter()
            .rev()
            .find_map(|e| match e {
                ui::UiEffect::Status(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap();
        assert!(status.contains("level 1"), "got: {status}");
    }

    // ── Tabs on the server side (docs/display.org) ──────────────────────

    /// A rust buffer indented with the wrong tabs, reindented under
    /// `indent.use_tabs` off and on through `probe` (which attaches the
    /// language, sets the option, and reindents every line).
    fn probe_use_tabs(rt: &LuaRuntime, use_tabs: bool) {
        runtime_define(
            rt,
            &format!(
                r#"iota.command.define("probe", function(ctx)
                     ctx.buffer:set_language("rust")
                     iota.settings.set("indent.use_tabs", {use_tabs}, {{ buffer = ctx.buffer }})
                     for i = 0, ctx.buffer:len_lines() - 1 do
                       iota.syntax.reindent_line(ctx.buffer, i)
                     end
                     UNIT = iota.syntax.indent_unit(ctx.buffer)
                   end)"#
            ),
        );
    }

    #[tokio::test]
    async fn reindent_line_replaces_tabs_with_spaces_when_use_tabs_is_off() {
        let (rt, mut d, mut r, v) = setup();
        // Tab-indented at the wrong depths, with one mixed run: the whole
        // leading run is replaced from the tree's level, so the existing
        // indentation has no effect.
        r.feed_text(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "fn main() {\n\t\tif x {\n \ta();\n\t}\n}",
        )
        .unwrap();
        probe_use_tabs(&rt, false);
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert_eq!(rt.eval::<String>("UNIT").unwrap(), "    ");
        assert_eq!(
            view_text(&rt, v),
            "fn main() {\n    if x {\n        a();\n    }\n}",
        );
    }

    #[tokio::test]
    async fn reindent_line_writes_one_tab_per_level_when_use_tabs_is_on() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "fn main() {\n    if x {\n\t  a();\n    }\n}",
        )
        .unwrap();
        probe_use_tabs(&rt, true);
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
                .unwrap()
        );
        assert_eq!(rt.eval::<String>("UNIT").unwrap(), "\t");
        assert_eq!(view_text(&rt, v), "fn main() {\n\tif x {\n\t\ta();\n\t}\n}");
    }

    #[tokio::test]
    async fn describe_indent_reports_the_unit() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "fn main() {\nlet x = 1;\n}",
        )
        .unwrap();
        runtime_define(
            &rt,
            r#"iota.command.define("tabs", function(ctx)
                 ctx.buffer:set_language("rust")
                 iota.settings.set("indent.use_tabs", ctx.args[1] == "on", { buffer = ctx.buffer })
               end)"#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "k"); // caret onto the body line
        let status_after = |r: &mut InputRouter, d: &mut Dispatcher, on: &str| {
            r.feed_command(rt.lua(), d, TEST_CLIENT, v, "tabs", &[on.into()])
                .unwrap();
            r.feed_command(rt.lua(), d, TEST_CLIENT, v, "describe-indent", &[])
                .unwrap();
            let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
            effects
                .iter()
                .rev()
                .find_map(|e| match e {
                    ui::UiEffect::Status(s) => Some(s.clone()),
                    _ => None,
                })
                .unwrap()
        };
        // Spaces: the language default of four. Tabs: one per level, with
        // the buffer's `tab_width` so the reader knows what the author
        // assumed.
        let spaces = status_after(&mut r, &mut d, "off");
        assert_eq!(spaces, "indent: level 1, unit 4 spaces");
        let tabs = status_after(&mut r, &mut d, "on");
        assert_eq!(tabs, "indent: level 1, unit tab (8 columns)");
    }

    #[tokio::test]
    async fn tab_width_is_a_buffer_setting_with_a_default_of_eight() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("probe", function(ctx)
                 DEFAULT = iota.settings.get("tab_width", { buffer = ctx.buffer })
                 USE_TABS = iota.settings.get("indent.use_tabs", { buffer = ctx.buffer })
                 iota.settings.set("tab_width", 4, { buffer = ctx.buffer })
                 SET = iota.settings.get("tab_width", { buffer = ctx.buffer })
                 SCOPE = iota.settings.describe("tab_width").scope
               end)"#,
        );
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe", &[])
            .unwrap();
        assert_eq!(rt.eval::<i64>("DEFAULT").unwrap(), 8);
        assert!(!rt.eval::<bool>("USE_TABS").unwrap());
        assert_eq!(rt.eval::<i64>("SET").unwrap(), 4);
        assert_eq!(rt.eval::<String>("SCOPE").unwrap(), "buffer");
    }

    // ── Register model (docs/keybinding_packages.org) ───────────────────

    /// First slot of a register, or "" if empty/absent.
    fn reg(rt: &LuaRuntime, name: &str) -> String {
        rt.eval::<String>(&format!(
            "local s = iota.register.get({name:?}); return (s and s[1]) or \"\""
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn count_multiplies_around_the_register_prefix() {
        // `3"a2dd` = 6 lines into register a (vim multiplies the counts on
        // either side of the prefix). The router implements this.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a\nb\nc\nd\ne\nf\ng")
            .unwrap();
        set_state(&rt, v, "normal");
        for _ in 0..6 {
            key(&mut r, &rt, &mut d, v, "k"); // caret to the first line
        }
        for t in ["3", "\"", "a", "2", "d", "d"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "g"); // six of seven lines gone
        for t in ["\"", "a", "p"] {
            key(&mut r, &rt, &mut d, v, t); // register a holds the six lines
        }
        assert_eq!(view_text(&rt, v), "g\na\nb\nc\nd\ne\nf");
    }

    #[tokio::test]
    async fn black_hole_register_discards_and_preserves_the_unnamed() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "y");
        key(&mut r, &rt, &mut d, v, "w"); // unnamed holds "alpha "
        for t in ["\"", "_", "d", "w"] {
            key(&mut r, &rt, &mut d, v, t); // delete into the black hole
        }
        assert_eq!(view_text(&rt, v), "beta");
        key(&mut r, &rt, &mut d, v, "p"); // unnamed is still "alpha ", not "alpha "
        assert_eq!(view_text(&rt, v), "balpha eta");
        assert_eq!(reg(&rt, "_"), ""); // the black hole never holds anything
    }

    #[tokio::test]
    async fn deletes_shift_the_numbered_ring() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo\nthree")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "k");
        key(&mut r, &rt, &mut d, v, "k"); // caret to line 0
        for _ in 0..3 {
            key(&mut r, &rt, &mut d, v, "d");
            key(&mut r, &rt, &mut d, v, "d"); // dd three times: one, two, three
        }
        assert_eq!(reg(&rt, "1"), "three"); // newest delete
        assert_eq!(reg(&rt, "2"), "two");
        assert_eq!(reg(&rt, "3"), "one"); // oldest, shifted up the ring
    }

    #[tokio::test]
    async fn small_delete_uses_the_dash_register_not_the_ring() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello world")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "w"); // charwise, single line → small delete
        assert_eq!(reg(&rt, "-"), "hello ");
        assert_eq!(reg(&rt, "1"), ""); // the ring stays untouched
        assert_eq!(reg(&rt, "\""), "hello "); // unnamed still mirrors
    }

    #[tokio::test]
    async fn yank_fills_register_zero_and_survives_a_later_delete() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "y");
        key(&mut r, &rt, &mut d, v, "w"); // "0 = "alpha "
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "w"); // a delete does not touch "0
        assert_eq!(reg(&rt, "0"), "alpha ");
        assert_eq!(reg(&rt, "\""), "alpha "); // unnamed followed the delete's text
    }

    #[tokio::test]
    async fn uppercase_register_appends() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha beta gamma")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for t in ["\"", "a", "y", "w"] {
            key(&mut r, &rt, &mut d, v, t); // "a = "alpha "
        }
        key(&mut r, &rt, &mut d, v, "w"); // caret to "beta"
        for t in ["\"", "A", "y", "w"] {
            key(&mut r, &rt, &mut d, v, t); // "A appends "beta "
        }
        assert_eq!(reg(&rt, "a"), "alpha beta ");
    }

    #[tokio::test]
    async fn x_fills_the_register_so_xp_transposes() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "x"); // delete 'a' into the register
        assert_eq!(view_text(&rt, v), "bc");
        key(&mut r, &rt, &mut d, v, "p"); // paste it after 'b'
        assert_eq!(view_text(&rt, v), "bac");
        assert_eq!(reg(&rt, "-"), "a"); // x is a small delete
    }

    #[tokio::test]
    async fn last_insert_register_holds_the_typed_text() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "i"); // open an insert session
        key(&mut r, &rt, &mut d, v, "h");
        key(&mut r, &rt, &mut d, v, "i");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(reg(&rt, "."), "hi");
    }

    #[tokio::test]
    async fn filename_register_pastes_the_buffer_path() {
        let (rt, mut d, mut r, v) = setup();
        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            let bid = editor.view(v).unwrap().buffer_id();
            editor
                .buffer_mut(bid)
                .unwrap()
                .set_file_path(Some("/tmp/foo.rs".into()));
        }
        set_state(&rt, v, "normal");
        for t in ["\"", "%", "p"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        assert_eq!(view_text(&rt, v), "/tmp/foo.rs");
    }

    // ── Named marks (docs/keybinding_packages.org) ──────────────────────

    /// The primary cursor's head offset.
    fn head(rt: &LuaRuntime, view: ViewId) -> usize {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(view).unwrap();
        let buffer = editor.buffer(view.buffer_id()).unwrap();
        let cursors = view.resolved_cursors(buffer);
        cursors[view.primary_index()].head
    }

    #[tokio::test]
    async fn mark_set_then_jump_returns_to_it() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo\nthree")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "k");
        key(&mut r, &rt, &mut d, v, "k");
        key(&mut r, &rt, &mut d, v, "0"); // caret at byte 0
        key(&mut r, &rt, &mut d, v, "m");
        key(&mut r, &rt, &mut d, v, "a"); // mark a = 0
        key(&mut r, &rt, &mut d, v, "$"); // move away
        assert_ne!(head(&rt, v), 0);
        key(&mut r, &rt, &mut d, v, "`");
        key(&mut r, &rt, &mut d, v, "a"); // `a jumps back
        assert_eq!(head(&rt, v), 0);
    }

    #[tokio::test]
    async fn line_mark_jumps_to_first_non_blank() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\n    indented")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0"); // on the indented line, at its start (byte 4)
        key(&mut r, &rt, &mut d, v, "m");
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "k"); // move to another line
        key(&mut r, &rt, &mut d, v, "'");
        key(&mut r, &rt, &mut d, v, "a"); // 'a → first non-blank of the mark's line
        assert_eq!(head(&rt, v), 8); // "one\n" (4) + four spaces
    }

    #[tokio::test]
    async fn double_backtick_toggles_between_two_positions() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdefgh")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for _ in 0..3 {
            key(&mut r, &rt, &mut d, v, "l"); // caret at byte 3
        }
        key(&mut r, &rt, &mut d, v, "m");
        key(&mut r, &rt, &mut d, v, "b"); // mark b = 3
        key(&mut r, &rt, &mut d, v, "0"); // pre-jump position = 0
        key(&mut r, &rt, &mut d, v, "`");
        key(&mut r, &rt, &mut d, v, "b"); // jump to 3; context becomes 0
        assert_eq!(head(&rt, v), 3);
        key(&mut r, &rt, &mut d, v, "`");
        key(&mut r, &rt, &mut d, v, "`"); // `` back to 0; context becomes 3
        assert_eq!(head(&rt, v), 0);
        key(&mut r, &rt, &mut d, v, "`");
        key(&mut r, &rt, &mut d, v, "`"); // `` toggles back to 3
        assert_eq!(head(&rt, v), 3);
    }

    #[tokio::test]
    async fn marks_remap_across_edits() {
        // This is why marks are built on the core MarkStore: an edit before a
        // mark shifts it, and the jump still lands on the same text.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for _ in 0..4 {
            key(&mut r, &rt, &mut d, v, "l"); // caret on 'o' (byte 4)
        }
        key(&mut r, &rt, &mut d, v, "m");
        key(&mut r, &rt, &mut d, v, "a"); // mark a on 'o'
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "i"); // insert "XYZ" before everything
        for t in ["X", "Y", "Z"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "XYZhello");
        key(&mut r, &rt, &mut d, v, "`");
        key(&mut r, &rt, &mut d, v, "a"); // still lands on 'o', now at byte 7
        assert_eq!(head(&rt, v), 7);
    }

    #[tokio::test]
    async fn resetting_a_mark_moves_where_it_points() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdef")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "m");
        key(&mut r, &rt, &mut d, v, "a"); // a = 0
        for _ in 0..3 {
            key(&mut r, &rt, &mut d, v, "l");
        }
        key(&mut r, &rt, &mut d, v, "m");
        key(&mut r, &rt, &mut d, v, "a"); // reset a = 3 (old handle freed)
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "`");
        key(&mut r, &rt, &mut d, v, "a");
        assert_eq!(head(&rt, v), 3);
    }

    #[tokio::test]
    async fn escape_aborts_a_pending_mark_key() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "m"); // await the mark name
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap(); // abort
        assert!(!has_pending(rt.lua(), v));
        key(&mut r, &rt, &mut d, v, "x"); // a plain command, not consumed by `m`
        assert_eq!(view_text(&rt, v), "bc");
    }

    // ── Find-char motions (docs/keymap-state-mode.org) ──────────────────

    /// Feed a find command: the operator (if any), the `f`/`t`/`F`/`T` key, then
    /// the target char (captured as `ctx.arg`).
    fn to_start(rt: &LuaRuntime, d: &mut Dispatcher, r: &mut InputRouter, v: ViewId, text: &str) {
        r.feed_text(rt.lua(), d, TEST_CLIENT, v, text).unwrap();
        set_state(rt, v, "normal");
        key(r, rt, d, v, "0");
    }

    #[tokio::test]
    async fn f_moves_onto_the_char() {
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "abcabc");
        key(&mut r, &rt, &mut d, v, "f");
        key(&mut r, &rt, &mut d, v, "c"); // first 'c'
        assert_eq!(head(&rt, v), 2);
    }

    #[tokio::test]
    async fn t_stops_before_the_char() {
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "abcabc");
        key(&mut r, &rt, &mut d, v, "t");
        key(&mut r, &rt, &mut d, v, "c"); // just before the first 'c'
        assert_eq!(head(&rt, v), 1);
    }

    #[tokio::test]
    async fn capital_f_searches_backward() {
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "abcabc");
        for _ in 0..5 {
            key(&mut r, &rt, &mut d, v, "l"); // caret at byte 5 ('c')
        }
        key(&mut r, &rt, &mut d, v, "F");
        key(&mut r, &rt, &mut d, v, "a"); // the prior 'a', at byte 3
        assert_eq!(head(&rt, v), 3);
    }

    #[tokio::test]
    async fn capital_t_stops_after_the_char_backward() {
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "abcabc");
        for _ in 0..5 {
            key(&mut r, &rt, &mut d, v, "l"); // caret at byte 5
        }
        key(&mut r, &rt, &mut d, v, "T");
        key(&mut r, &rt, &mut d, v, "a"); // one past the prior 'a' (byte 3) → byte 4
        assert_eq!(head(&rt, v), 4);
    }

    #[tokio::test]
    async fn find_targets_an_uppercase_char() {
        // A shifted target tokenizes to a bare "X" (no `S-`), so the capture rule
        // delivers it as `ctx.arg` unchanged.
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "aXbXc");
        key(&mut r, &rt, &mut d, v, "f");
        key(&mut r, &rt, &mut d, v, "X");
        assert_eq!(head(&rt, v), 1);
    }

    #[tokio::test]
    async fn count_finds_the_nth_char() {
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "abcabc");
        key(&mut r, &rt, &mut d, v, "2");
        key(&mut r, &rt, &mut d, v, "f");
        key(&mut r, &rt, &mut d, v, "c"); // the 2nd 'c', at byte 5
        assert_eq!(head(&rt, v), 5);
    }

    #[tokio::test]
    async fn find_is_line_bounded() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "k"); // up to line 0 (feed_text leaves the caret on line 1)
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "f");
        key(&mut r, &rt, &mut d, v, "c"); // 'c' is on the next line → no move
        assert_eq!(head(&rt, v), 0);
    }

    #[tokio::test]
    async fn delete_find_is_inclusive() {
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "abcabc");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "f");
        key(&mut r, &rt, &mut d, v, "c"); // dfc removes "abc"
        assert_eq!(view_text(&rt, v), "abc");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    #[tokio::test]
    async fn delete_till_excludes_the_char() {
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "abcabc");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "t");
        key(&mut r, &rt, &mut d, v, "c"); // dtc removes "ab", leaving the 'c'
        assert_eq!(view_text(&rt, v), "cabc");
    }

    #[tokio::test]
    async fn change_find_deletes_then_inserts() {
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "abcabc");
        key(&mut r, &rt, &mut d, v, "c");
        key(&mut r, &rt, &mut d, v, "f");
        key(&mut r, &rt, &mut d, v, "c"); // cfc removes "abc" and enters insert
        assert_eq!(view_state(rt.lua(), v).unwrap(), "insert");
        key(&mut r, &rt, &mut d, v, "X");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "Xabc");
    }

    #[tokio::test]
    async fn change_find_failure_stays_in_normal() {
        // vim: `cfz` with no `z` does nothing. In particular, it must not enter
        // insert on the empty region a miss would otherwise produce.
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "abcabc");
        key(&mut r, &rt, &mut d, v, "c");
        key(&mut r, &rt, &mut d, v, "f");
        key(&mut r, &rt, &mut d, v, "z"); // no 'z' on the line
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        assert_eq!(view_text(&rt, v), "abcabc");
    }

    #[tokio::test]
    async fn semicolon_repeats_and_comma_reverses() {
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "abcabc");
        key(&mut r, &rt, &mut d, v, "f");
        key(&mut r, &rt, &mut d, v, "c"); // first 'c' at 2
        assert_eq!(head(&rt, v), 2);
        key(&mut r, &rt, &mut d, v, ";"); // next 'c' at 5
        assert_eq!(head(&rt, v), 5);
        key(&mut r, &rt, &mut d, v, ","); // back to the 'c' at 2 (opposite direction)
        assert_eq!(head(&rt, v), 2);
    }

    #[tokio::test]
    async fn semicolon_after_t_advances_past_the_resting_match() {
        // As in vim, `;` after `t{c}` must get past the match it already sits
        // next to and not stall on it.
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "a-b-c");
        key(&mut r, &rt, &mut d, v, "t");
        key(&mut r, &rt, &mut d, v, "-"); // just before the first '-' → byte 0 (no move)
        assert_eq!(head(&rt, v), 0);
        key(&mut r, &rt, &mut d, v, ";"); // advance to just before the second '-' → byte 2
        assert_eq!(head(&rt, v), 2);
    }

    #[tokio::test]
    async fn find_failure_aborts_the_operator() {
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "abcabc");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "f");
        key(&mut r, &rt, &mut d, v, "z"); // no 'z' → nothing deleted, back to normal
        assert_eq!(view_text(&rt, v), "abcabc");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    #[tokio::test]
    async fn visual_find_extends_onto_an_adjacent_match() {
        // The visual caret is grown one boundary for inclusivity; a naive search
        // from the grown boundary would skip the adjacent 'x' and jump to the far
        // one. `vfx` here must select just "ax", not "axbx".
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "axbx");
        key(&mut r, &rt, &mut d, v, "v");
        key(&mut r, &rt, &mut d, v, "f");
        key(&mut r, &rt, &mut d, v, "x");
        key(&mut r, &rt, &mut d, v, "d"); // delete the selection
        assert_eq!(view_text(&rt, v), "bx");
    }

    #[tokio::test]
    async fn dot_repeats_a_find_delete_with_its_char() {
        let (rt, mut d, mut r, v) = setup();
        to_start(&rt, &mut d, &mut r, v, "abcabc");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "f");
        key(&mut r, &rt, &mut d, v, "c"); // removes the first "abc"
        assert_eq!(view_text(&rt, v), "abc");
        key(&mut r, &rt, &mut d, v, "."); // repeats dfc → removes the rest
        assert_eq!(view_text(&rt, v), "");
    }

    // ── Command prompt (docs/keymap-state-mode.org) ─────────────────────
    // The server tokenizes Enter as `<cr>`, so the submit path uses that.

    #[tokio::test]
    async fn colon_enters_the_command_line() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
    }

    #[tokio::test]
    async fn command_line_dispatches_a_registered_command() {
        let (rt, mut d, mut r, v) = setup();
        // A throwaway command that marks the buffer when it runs.
        runtime_define(
            &rt,
            r#"iota.command.define("flagcmd", function(ctx) ctx.view:insert("Z") end)"#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        for ch in ["f", "l", "a", "g", "c", "m", "d"] {
            key(&mut r, &rt, &mut d, v, ch);
        }
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "Z");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    #[tokio::test]
    async fn command_line_passes_args() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("rec", function(ctx) RARGS = table.concat(ctx.args, ",") end)"#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        // `rec a b`: space keys separate the args.
        for ch in ["r", "e", "c", " ", "a", " ", "b"] {
            key(&mut r, &rt, &mut d, v, ch);
        }
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
        assert_eq!(rt.eval::<String>("RARGS").unwrap(), "a,b");
    }

    #[tokio::test]
    async fn command_line_escape_cancels() {
        let (rt, mut d, mut r, v) = setup();
        // A command that would mutate the buffer if it ever ran.
        runtime_define(
            &rt,
            r#"iota.command.define("boom", function(ctx) ctx.view:insert("!") end)"#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        for ch in ["b", "o", "o", "m"] {
            key(&mut r, &rt, &mut d, v, ch);
        }
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        assert_eq!(view_text(&rt, v), ""); // command never ran
    }

    #[tokio::test]
    async fn command_line_backspace_edits_the_line() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("go", function(ctx) ctx.view:insert("Z") end)"#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        for ch in ["g", "o", "x"] {
            key(&mut r, &rt, &mut d, v, ch);
        }
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<bs>", None)
            .unwrap(); // drop the typo 'x'
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
        // Without the correction the line would be "gox" (unknown) and nothing runs.
        assert_eq!(view_text(&rt, v), "Z");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    #[tokio::test]
    async fn backspace_on_empty_command_line_cancels() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<bs>", None)
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    #[tokio::test]
    async fn unknown_command_reports_a_message() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        for ch in ["n", "o", "p", "e"] {
            key(&mut r, &rt, &mut d, v, ch);
        }
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
            .unwrap(); // no panic, no raise
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        let msg = effects
            .iter()
            .rev()
            .find_map(|e| match e {
                ui::UiEffect::Message(m) => Some(m.clone()),
                _ => None,
            })
            .unwrap();
        assert!(msg.contains("unknown command"), "got: {msg}");
        assert!(msg.contains("nope"), "got: {msg}");
    }

    #[tokio::test]
    async fn committed_text_appends_to_the_command_line() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("cap", function(ctx) CAPARGS = table.concat(ctx.args, ",") end)"#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        // A committed batch (with a space) accumulates into the line, not the buffer.
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cap one two")
            .unwrap();
        assert_eq!(view_text(&rt, v), "");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
        assert_eq!(rt.eval::<String>("CAPARGS").unwrap(), "one,two");
    }

    // ── State entry/exit hooks (docs/keymap-state-mode.org) ─────────────

    #[tokio::test]
    async fn on_enter_hook_fires_on_a_transition() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"
            HOOK_LOG = {}
            iota.state.define("probe", {
                on_enter = function() HOOK_LOG[#HOOK_LOG + 1] = "enter" end,
                on_exit  = function() HOOK_LOG[#HOOK_LOG + 1] = "exit" end,
            })
            iota.command.define("to-probe", function(ctx) ctx.view:set_state("probe") end)
        "#,
        );
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "to-probe", &[])
            .unwrap();
        assert_eq!(
            rt.eval::<String>("table.concat(HOOK_LOG, ',')").unwrap(),
            "enter"
        );
        assert_eq!(view_state(rt.lua(), v).unwrap(), "probe");
    }

    #[tokio::test]
    async fn on_exit_hook_fires_when_leaving_a_state() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"
            HOOK_LOG = {}
            iota.state.define("probe", { on_exit = function() HOOK_LOG[#HOOK_LOG + 1] = "exit" end })
            iota.command.define("to-probe", function(ctx) ctx.view:set_state("probe") end)
            iota.command.define("leave", function(ctx) ctx.view:set_state("normal") end)
        "#,
        );
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "to-probe", &[])
            .unwrap();
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "leave", &[])
            .unwrap();
        assert_eq!(
            rt.eval::<String>("table.concat(HOOK_LOG, ',')").unwrap(),
            "exit"
        );
    }

    #[tokio::test]
    async fn exit_of_the_old_state_fires_before_enter_of_the_new() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"
            HOOK_LOG = {}
            iota.state.define("a", { on_exit  = function() HOOK_LOG[#HOOK_LOG + 1] = "exit-a" end })
            iota.state.define("b", { on_enter = function() HOOK_LOG[#HOOK_LOG + 1] = "enter-b" end })
            iota.command.define("to-a", function(ctx) ctx.view:set_state("a") end)
            iota.command.define("to-b", function(ctx) ctx.view:set_state("b") end)
        "#,
        );
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "to-a", &[])
            .unwrap();
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "to-b", &[])
            .unwrap();
        assert_eq!(
            rt.eval::<String>("table.concat(HOOK_LOG, ',')").unwrap(),
            "exit-a,enter-b"
        );
    }

    #[tokio::test]
    async fn an_unchanged_state_fires_no_hook() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"
            HOOK_COUNT = 0
            iota.state.define("probe", { on_enter = function() HOOK_COUNT = HOOK_COUNT + 1 end })
            iota.command.define("to-probe", function(ctx) ctx.view:set_state("probe") end)
        "#,
        );
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "to-probe", &[])
            .unwrap();
        // Already in `probe`: `set_state("probe")` records no transition.
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "to-probe", &[])
            .unwrap();
        assert_eq!(rt.eval::<i64>("HOOK_COUNT").unwrap(), 1);
    }

    #[tokio::test]
    async fn a_hook_that_transitions_again_chains() {
        // A hook is a real dispatched command, so it may itself `set_state`; the
        // router's drain loop picks up the follow-on transition.
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"
            HOOK_LOG = {}
            iota.state.define("mid", { on_enter = function(ctx)
                HOOK_LOG[#HOOK_LOG + 1] = "mid"; ctx.view:set_state("final")
            end })
            iota.state.define("final", { on_enter = function() HOOK_LOG[#HOOK_LOG + 1] = "final" end })
            iota.command.define("go", function(ctx) ctx.view:set_state("mid") end)
        "#,
        );
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "go", &[])
            .unwrap();
        assert_eq!(
            rt.eval::<String>("table.concat(HOOK_LOG, ',')").unwrap(),
            "mid,final"
        );
        assert_eq!(view_state(rt.lua(), v).unwrap(), "final");
    }

    #[tokio::test]
    async fn vim_insert_mode_indicator_shows_and_clears() {
        // Entering insert shows `-- INSERT --` and exiting clears it, through
        // the insert state's on_enter/on_exit.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "x").unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "i");
        let shown = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        assert!(
            shown
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Status(s) if s == "-- INSERT --")),
            "entering insert should show the indicator: {shown:?}"
        );
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        let cleared = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        assert!(
            cleared
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Status(s) if s.is_empty())),
            "leaving insert should clear the indicator: {cleared:?}"
        );
    }

    // ── File open: `edit` command / `:e` / `iota <file>` ───────────────

    #[tokio::test]
    async fn edit_command_loads_a_file() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/open_me.txt", dir.path().display());
        fs_err::write(&path, "line one\nline two").unwrap();

        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "edit", &[path])
            .unwrap();
        drive_io(&rt, &mut d).await; // the read effect resumes the command
        assert_eq!(view_text(&rt, v), "line one\nline two");
        assert_eq!(head(&rt, v), 0); // the caret returns to the top
    }

    #[tokio::test]
    async fn colon_e_loads_a_file_through_the_command_line() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/via_cmdline.txt", dir.path().display());
        fs_err::write(&path, "from :e").unwrap();

        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        // The path (with its space after `e`) accumulates into the command line.
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &format!("e {path}"))
            .unwrap();
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
        drive_io(&rt, &mut d).await; // `:e` runs the demoting edit command
        assert_eq!(view_text(&rt, v), "from :e");
    }

    #[tokio::test]
    async fn editing_a_file_adopts_it_as_the_save_target() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/roundtrip.txt", dir.path().display());
        fs_err::write(&path, "original").unwrap();

        r.feed_command(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "edit",
            std::slice::from_ref(&path),
        )
        .unwrap();
        drive_io(&rt, &mut d).await; // finish loading before we edit + save
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "i"); // insert at the top
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap();
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        // `:w` with no path writes back to the opened file.
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "save", &[])
            .unwrap();
        drive_io(&rt, &mut d).await; // the write effect resumes commit_save

        assert_eq!(fs_err::read_to_string(&path).unwrap(), "Xoriginal");
    }

    /// `save` on a buffer that never had a path (C-s in the startup scratch
    /// buffer) prompts for a target instead of stopping at the `no_path`
    /// refusal. The refusal precedes any yield, so the command parks exactly
    /// once at the prompt, then again on the write it stages with the answer.
    #[tokio::test]
    async fn save_on_a_pathless_buffer_prompts_for_a_path() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/unnamed.txt", dir.path().display());
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello")
            .unwrap();

        // The `path` parameter is read in the command line (docs/commands.org),
        // so there is no client modal and the prompt is the state's echo.
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "save", &[])
            .unwrap();
        assert!(client_requests(&rt).is_empty(), "no modal prompt");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(statuses(&rt).iter().any(|s| s == "Save as: "));
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &path)
            .unwrap();
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
        drive_io(&rt, &mut d).await; // the body stages the write; commit resumes

        assert_eq!(fs_err::read_to_string(&path).unwrap(), "hello");
        // The answered path was adopted, so the next `save` needs no prompt.
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let bid = editor.view(v).unwrap().buffer_id();
        assert_eq!(
            editor.buffer(bid).unwrap().file_path().map(|p| p.as_str()),
            Some(path.as_str())
        );
    }

    /// Canceling the save-as read aborts cleanly and silently:
    /// nothing is written, nothing parks, the buffer stays pathless, the
    /// view is back in its resting state.
    #[tokio::test]
    async fn cancelling_the_save_prompt_saves_nothing() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello")
            .unwrap();

        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "save", &[])
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        assert_eq!(d.parked_count(), 0);
        assert!(client_requests(&rt).is_empty());
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let bid = editor.view(v).unwrap().buffer_id();
        assert!(editor.buffer(bid).unwrap().file_path().is_none());
    }

    // ── The save command over a file that changed on disk ────────────
    // (docs/async-loop.org)

    /// Pump until the demoted command parks on a prompt, returning it, or
    /// completes without one.
    async fn drive_to_prompt(
        rt: &LuaRuntime,
        d: &mut Dispatcher,
    ) -> Option<(crate::command::CommandId, String)> {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            d.pump(rt.lua()).unwrap();
            let prompt = client_requests(rt).into_iter().find_map(|e| match e {
                crate::client_request::ClientRequestEffect::Prompt {
                    message, command, ..
                } => Some((command, message)),
                _ => None,
            });
            if prompt.is_some() || d.parked_count() == 0 {
                return prompt;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(
                std::time::Instant::now() < deadline,
                "the command neither prompted nor completed"
            );
        }
    }

    /// Open `path` into the untouched scratch view (loaded in place) so the
    /// buffer records the file's identity, then let another program rewrite
    /// the file with a different length.
    async fn open_then_change_on_disk(
        rt: &LuaRuntime,
        d: &mut Dispatcher,
        r: &mut InputRouter,
        v: ViewId,
        path: &str,
    ) {
        fs_err::write(path, "original").unwrap();
        r.feed_command(rt.lua(), d, TEST_CLIENT, v, "edit", &[path.to_owned()])
            .unwrap();
        drive_io(rt, d).await;
        fs_err::write(path, "rewritten by someone else").unwrap();
    }

    /// `save` on a file another program rewrote asks before overwriting; `y`
    /// retries forced and the buffer's content is written.
    #[tokio::test]
    async fn save_prompts_to_overwrite_a_file_changed_on_disk_and_forces_on_yes() {
        let (rt, mut d, mut r, v) = setup_cua();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/shared.txt", dir.path().display());
        open_then_change_on_disk(&rt, &mut d, &mut r, v, &path).await;
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap();

        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "save", &[])
            .unwrap();
        let prompt = drive_to_prompt(&rt, &mut d).await;
        assert!(prompt.is_some(), "the conflict must prompt");
        let (id, message) = prompt.unwrap();
        assert!(message.contains("changed on disk"), "got: {message}");
        assert!(message.contains("overwrite"), "got: {message}");
        assert_eq!(
            fs_err::read_to_string(&path).unwrap(),
            "rewritten by someone else",
            "nothing is written before the answer"
        );

        d.resolve(id, Some("y".to_owned()));
        drive_io(&rt, &mut d).await;

        assert_eq!(fs_err::read_to_string(&path).unwrap(), "Xoriginal");
        let effects = ui_effects(&rt);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Status(s) if s.starts_with("wrote "))),
            "expected the wrote status, got {effects:?}"
        );
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let bid = editor.view(v).unwrap().buffer_id();
        assert!(!editor.buffer(bid).unwrap().is_modified());
    }

    /// A yes applies to the file as it was when the question was asked. A file
    /// that changed again while the question was open is asked about again, and
    /// only the version the last yes saw is replaced.
    #[tokio::test]
    async fn a_file_that_changes_while_the_overwrite_prompt_is_open_is_asked_about_again() {
        let (rt, mut d, mut r, v) = setup_cua();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/shared.txt", dir.path().display());
        open_then_change_on_disk(&rt, &mut d, &mut r, v, &path).await;
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap();

        cmd(&mut r, &rt, &mut d, v, "save", &[]);
        let (id, _) = drive_to_prompt(&rt, &mut d).await.unwrap();
        fs_err::write(&path, "and rewritten once more, meanwhile").unwrap();
        d.resolve(id, Some("y".to_owned()));
        let again = drive_to_prompt(&rt, &mut d).await;
        assert_eq!(
            fs_err::read_to_string(&path).unwrap(),
            "and rewritten once more, meanwhile"
        );
        let (id, message) = again.unwrap();
        assert!(message.contains("changed on disk"), "got: {message}");

        d.resolve(id, Some("y".to_owned()));
        drive_io(&rt, &mut d).await;
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "Xoriginal");
    }

    /// Agreeing to replace a read-only file does not cover a change to it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_read_only_file_that_changes_while_asked_is_asked_about_again() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (rt, mut d, mut r, v) = setup_cua();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/ro.txt", dir.path().display());
        edit(&mut r, &rt, &mut d, v, &path, "original").await;
        if fs_err::metadata(&path).unwrap().uid() == 0 {
            return;
        }
        let mode = |mode| {
            fs_err::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        mode(0o444);
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap();

        cmd(&mut r, &rt, &mut d, v, "save", &[]);
        let (id, message) = drive_to_prompt(&rt, &mut d).await.unwrap();
        assert!(message.contains("read-only"), "got: {message}");
        mode(0o644);
        fs_err::write(&path, "theirs, meanwhile").unwrap();
        mode(0o444);
        d.resolve(id, Some("y".to_owned()));
        let (id, message) = drive_to_prompt(&rt, &mut d).await.unwrap();
        assert!(message.contains("changed on disk"), "got: {message}");
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "theirs, meanwhile");

        d.resolve(id, Some("y".to_owned()));
        drive_io(&rt, &mut d).await;
        assert_eq!(
            fs_err::read_to_string(&path).unwrap(),
            "Xoriginal",
            "one yes covers the change and the mode"
        );
    }

    /// `..` after a symlinked directory leaves the directory it points to,
    /// as it does for every other program. A save there is therefore a save to
    /// another file, which is asked about, and the buffer's own file stays as
    /// it is.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_save_through_a_symlinked_directorys_parent_names_the_other_file() {
        let (rt, mut d, mut r, v) = setup_cua();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        fs_err::create_dir_all(root.join("elsewhere/dir")).unwrap();
        fs_err::write(root.join("elsewhere/x.txt"), "other").unwrap();
        fs_err::os::unix::fs::symlink(root.join("elsewhere/dir"), root.join("link")).unwrap();
        let own = root.join("x.txt");
        edit(&mut r, &rt, &mut d, v, own.as_str(), "own").await;
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap();

        let target = root.join("link/../x.txt");
        cmd(&mut r, &rt, &mut d, v, "save", &[target.as_str()]);
        let (id, message) = drive_to_prompt(&rt, &mut d).await.unwrap();
        assert!(message.contains("exists on disk"), "got: {message}");
        d.resolve(id, Some("y".to_owned()));
        drive_io(&rt, &mut d).await;

        assert_eq!(fs_err::read_to_string(&own).unwrap(), "own");
        assert_eq!(
            fs_err::read_to_string(root.join("elsewhere/x.txt")).unwrap(),
            "Xown"
        );
    }

    /// The buffer's own file by a path through a symlinked directory is still
    /// its own file: saved without a question. A symlink to the file is not:
    /// it is a name of its own.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_save_to_the_own_file_through_a_symlinked_directory_does_not_ask() {
        let (rt, mut d, mut r, v) = setup_cua();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        fs_err::create_dir(root.join("real")).unwrap();
        fs_err::os::unix::fs::symlink("real", root.join("alias")).unwrap();
        fs_err::os::unix::fs::symlink("x.txt", root.join("real/ln.txt")).unwrap();
        let own = root.join("real/x.txt");
        edit(&mut r, &rt, &mut d, v, own.as_str(), "own").await;
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap();

        let alias = root.join("alias/x.txt");
        cmd(&mut r, &rt, &mut d, v, "save", &[alias.as_str()]);
        let prompt = drive_to_prompt(&rt, &mut d).await;
        assert!(prompt.is_none(), "{prompt:?}");
        assert_eq!(fs_err::read_to_string(&own).unwrap(), "Xown");

        let link = root.join("real/ln.txt");
        cmd(&mut r, &rt, &mut d, v, "save", &[link.as_str()]);
        let (_, message) = drive_to_prompt(&rt, &mut d).await.unwrap();
        assert!(message.contains("exists on disk"), "got: {message}");
    }

    /// Any answer but yes leaves the disk and the buffer alone.
    #[tokio::test]
    async fn declining_the_overwrite_prompt_saves_nothing() {
        let (rt, mut d, mut r, v) = setup_cua();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/shared.txt", dir.path().display());
        open_then_change_on_disk(&rt, &mut d, &mut r, v, &path).await;
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap();

        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "save", &[])
            .unwrap();
        let (id, _) = drive_to_prompt(&rt, &mut d).await.unwrap();
        d.resolve(id, Some("n".to_owned()));
        d.pump(rt.lua()).unwrap();

        assert_eq!(d.parked_count(), 0);
        assert_eq!(
            fs_err::read_to_string(&path).unwrap(),
            "rewritten by someone else"
        );
        let effects = ui_effects(&rt);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Message(m) if m == "save: cancelled")),
            "expected a cancel message, got {effects:?}"
        );
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let bid = editor.view(v).unwrap().buffer_id();
        assert!(editor.buffer(bid).unwrap().is_modified());
    }

    /// A read-only file is asked about the same way: declining leaves it,
    /// yes replaces it.
    #[cfg(unix)]
    #[tokio::test]
    async fn save_prompts_to_overwrite_a_read_only_file() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let (rt, mut d, mut r, v) = setup_cua();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/ro.txt", dir.path().display());
        edit(&mut r, &rt, &mut d, v, &path, "original").await;
        fs_err::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
        if fs_err::metadata(&path).unwrap().uid() == 0 {
            return;
        }
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap();

        for (answer, on_disk) in [("n", "original"), ("y", "Xoriginal")] {
            cmd(&mut r, &rt, &mut d, v, "save", &[]);
            let (id, message) = drive_to_prompt(&rt, &mut d).await.unwrap();
            assert_eq!(message, format!("{path} is read-only; overwrite? (y/n) "));
            d.resolve(id, Some(answer.to_owned()));
            drive_io(&rt, &mut d).await;
            assert_eq!(fs_err::read_to_string(&path).unwrap(), on_disk);
        }
        assert_eq!(
            fs_err::metadata(&path).unwrap().mode() & 0o777,
            0o444,
            "the mode is the file's own"
        );
    }

    /// vim's `:w!` gives the answer as part of the command: no prompt, the file
    /// is overwritten.
    #[tokio::test]
    async fn vim_w_bang_overwrites_a_changed_file_without_asking() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/shared.txt", dir.path().display());
        open_then_change_on_disk(&rt, &mut d, &mut r, v, &path).await;
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "i");
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "X").unwrap();
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();

        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "w!", &[])
            .unwrap();
        let prompt = drive_to_prompt(&rt, &mut d).await;

        assert!(prompt.is_none(), "`:w!` must not ask: {prompt:?}");
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "Xoriginal");
    }

    /// emacs's `C-x C-w` onto a file that already exists asks the same
    /// question, through the shared `save` command.
    #[tokio::test]
    async fn emacs_write_file_onto_an_existing_file_prompts_then_overwrites() {
        let (rt, mut d, mut r, v) = setup_emacs();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/taken.txt", dir.path().display());
        fs_err::write(&path, "taken").unwrap();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello")
            .unwrap();

        key(&mut r, &rt, &mut d, v, "C-x");
        key(&mut r, &rt, &mut d, v, "C-w");
        // A pathless buffer offers no default: `write-file` reads the path
        // in the command line (docs/commands.org); the overwrite question is
        // found mid-command, so it is a client prompt.
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(statuses(&rt).iter().any(|s| s == "Write file: "));
        type_line(&mut r, &rt, &mut d, v, &path);
        let prompt = drive_to_prompt(&rt, &mut d).await;
        assert!(prompt.is_some(), "the existing file must prompt");
        let (id, message) = prompt.unwrap();
        assert!(message.contains("exists on disk"), "got: {message}");
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "taken");

        d.resolve(id, Some("yes".to_owned()));
        drive_io(&rt, &mut d).await;

        assert_eq!(fs_err::read_to_string(&path).unwrap(), "hello");
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let bid = editor.view(v).unwrap().buffer_id();
        assert_eq!(
            editor.buffer(bid).unwrap().file_path().map(|p| p.as_str()),
            Some(path.as_str())
        );
    }

    /// `:e` on a path with nothing there yet opens an empty buffer bound
    /// to the path, as `:e newfile` does in vim and emacs, instead of erroring.
    #[tokio::test]
    async fn edit_missing_path_opens_a_new_empty_buffer() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/does_not_exist.txt", dir.path().display());
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "stale content")
            .unwrap();

        r.feed_command(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "edit",
            std::slice::from_ref(&path),
        )
        .unwrap();
        drive_io(&rt, &mut d).await; // the read effect resumes the new-file open

        // "stale content" is not an untouched scratch, so the new file opens
        // in a buffer of its own and the old one stays.
        let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        let landed = effects
            .iter()
            .rev()
            .find_map(|e| match e {
                ui::UiEffect::Layout { focused, .. } => Some(*focused),
                _ => None,
            })
            .unwrap();
        assert_eq!(view_text(&rt, landed), "");
        assert_eq!(view_text(&rt, v), "stale content");
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let bid = editor.view(landed).unwrap().buffer_id();
        assert_eq!(
            editor.buffer(bid).unwrap().file_path().map(|p| p.as_str()),
            Some(path.as_str())
        );
        drop(editor);
        let status = effects
            .iter()
            .rev()
            .find_map(|e| match e {
                ui::UiEffect::Status(s) => Some(s.clone()),
                _ => None,
            })
            .unwrap();
        assert!(status.contains("[new file]"), "got: {status}");
        assert!(status.contains(&path), "got: {status}");
    }

    /// A directory is a real I/O failure, not a missing-file new-buffer case:
    /// it must keep erroring and leave the buffer untouched.
    #[tokio::test]
    async fn edit_a_directory_still_errors() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "keep me")
            .unwrap();
        set_state(&rt, v, "normal");

        r.feed_command(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "edit",
            &[dir.path().display().to_string()],
        )
        .unwrap();
        drive_io(&rt, &mut d).await; // the read effect resumes and reports failure
        assert_eq!(view_text(&rt, v), "keep me"); // buffer untouched
        let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Message(m) if m.contains("open failed"))),
            "a directory open should report to the message area: {effects:?}"
        );
    }

    // ── Typed hook system ────────────────────────────────────────────

    #[tokio::test]
    async fn hooks_fire_in_registration_order() {
        let (rt, _d, _r, _v) = setup();
        runtime_define(
            &rt,
            r#"
            HOOK_LOG = {}
            iota.hook.add("evt", function() HOOK_LOG[#HOOK_LOG + 1] = "a" end)
            iota.hook.add("evt", function() HOOK_LOG[#HOOK_LOG + 1] = "b" end)
            iota.hook.add("evt", function() HOOK_LOG[#HOOK_LOG + 1] = "c" end)
            iota.hook.run("evt")
        "#,
        );
        assert_eq!(
            rt.eval::<String>("table.concat(HOOK_LOG, ',')").unwrap(),
            "a,b,c"
        );
    }

    #[tokio::test]
    async fn an_erroring_handler_is_isolated() {
        let (rt, _d, _r, _v) = setup();
        runtime_define(
            &rt,
            r#"
            HOOK_LOG = {}
            iota.hook.add("evt", function() HOOK_LOG[#HOOK_LOG + 1] = "before" end)
            iota.hook.add("evt", function() error("boom") end)
            iota.hook.add("evt", function() HOOK_LOG[#HOOK_LOG + 1] = "after" end)
            iota.hook.run("evt")
        "#,
        );
        // The throwing handler neither aborts its siblings nor raises.
        assert_eq!(
            rt.eval::<String>("table.concat(HOOK_LOG, ',')").unwrap(),
            "before,after"
        );
        let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Message(m) if m.contains("boom"))),
            "the failure should be reported: {effects:?}"
        );
    }

    #[tokio::test]
    async fn after_dependency_orders_handlers() {
        let (rt, _d, _r, _v) = setup();
        // `b` registered first but ordered after `a`.
        runtime_define(
            &rt,
            r#"
            HOOK_LOG = {}
            iota.hook.add("evt", function() HOOK_LOG[#HOOK_LOG + 1] = "b" end, { id = "b", after = "a" })
            iota.hook.add("evt", function() HOOK_LOG[#HOOK_LOG + 1] = "a" end, { id = "a" })
            iota.hook.run("evt")
        "#,
        );
        assert_eq!(
            rt.eval::<String>("table.concat(HOOK_LOG, ',')").unwrap(),
            "a,b"
        );
        assert_eq!(
            rt.eval::<String>("table.concat(iota.hook.handlers('evt'), ',')")
                .unwrap(),
            "a,b"
        );
    }

    #[tokio::test]
    async fn remove_unregisters_a_handler() {
        let (rt, _d, _r, _v) = setup();
        runtime_define(
            &rt,
            r#"
            HOOK_LOG = {}
            iota.hook.add("evt", function() HOOK_LOG[#HOOK_LOG + 1] = "keep" end, { id = "keep" })
            local gone = iota.hook.add("evt", function() HOOK_LOG[#HOOK_LOG + 1] = "gone" end)
            iota.hook.remove("evt", gone)
            iota.hook.run("evt")
        "#,
        );
        assert_eq!(
            rt.eval::<String>("table.concat(HOOK_LOG, ',')").unwrap(),
            "keep"
        );
    }

    #[tokio::test]
    async fn a_dependency_cycle_degrades_gracefully() {
        let (rt, _d, _r, _v) = setup();
        // `a after b` and `b after a`: still fires both in registration order.
        runtime_define(
            &rt,
            r#"
            HOOK_LOG = {}
            iota.hook.add("evt", function() HOOK_LOG[#HOOK_LOG + 1] = "a" end, { id = "a", after = "b" })
            iota.hook.add("evt", function() HOOK_LOG[#HOOK_LOG + 1] = "b" end, { id = "b", after = "a" })
            iota.hook.run("evt")
        "#,
        );
        assert_eq!(
            rt.eval::<String>("table.concat(HOOK_LOG, ',')").unwrap(),
            "a,b"
        );
    }

    #[tokio::test]
    async fn edit_fires_buffer_open_with_the_path() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/hooked.txt", dir.path().display());
        fs_err::write(&path, "content").unwrap();

        runtime_define(
            &rt,
            r#"
            OPENED_PATH = nil
            iota.hook.add("buffer-open", function(p) OPENED_PATH = p.path end)
        "#,
        );
        r.feed_command(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "edit",
            std::slice::from_ref(&path),
        )
        .unwrap();
        drive_io(&rt, &mut d).await; // buffer-open fires from the resumed command
        assert_eq!(rt.eval::<String>("OPENED_PATH").unwrap(), path);
    }

    // ── Modes ─────────────────────────────────────────────────────────────

    // A command that captures the current buffer's language and active modes
    // into globals, so a test can read them after an `edit`.
    const PROBE_MODE: &str = r#"
        iota.command.define("probe_mode", function(ctx)
          LANG = ctx.buffer:language()
          ACTIVE = table.concat(iota.mode.active(ctx.buffer), ",")
        end)
    "#;

    /// Drive any command demoted on a file-IO effect to completion.
    /// `save`/`edit` run background jobs, so the loop lets the runtime make
    /// progress between pumps. This works on the default current-thread test
    /// runtime, where `pump_blocking` would deadlock.
    async fn drive_io(rt: &LuaRuntime, d: &mut Dispatcher) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while d.parked_count() > 0 {
            d.pump(rt.lua()).unwrap();
            if d.parked_count() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(
                std::time::Instant::now() < deadline,
                "io command never completed"
            );
        }
    }

    async fn edit(
        r: &mut InputRouter,
        rt: &LuaRuntime,
        d: &mut Dispatcher,
        v: ViewId,
        path: &str,
        text: &str,
    ) {
        fs_err::write(path, text).unwrap();
        r.feed_command(
            rt.lua(),
            d,
            TEST_CLIENT,
            v,
            "edit",
            std::slice::from_ref(&path.to_string()),
        )
        .unwrap();
        drive_io(rt, d).await;
    }

    /// `reload <path>`: the in-place load, for what a buffer's content change
    /// does to the modes attached to it (`edit` would open the file beside it
    /// and leave the old buffer's mode alone).
    async fn reload(
        r: &mut InputRouter,
        rt: &LuaRuntime,
        d: &mut Dispatcher,
        v: ViewId,
        path: &str,
        text: &str,
    ) {
        fs_err::write(path, text).unwrap();
        r.feed_command(
            rt.lua(),
            d,
            TEST_CLIENT,
            v,
            "reload",
            std::slice::from_ref(&path.to_string()),
        )
        .unwrap();
        drive_io(rt, d).await;
    }

    #[tokio::test]
    async fn opening_a_rust_file_attaches_the_grammar() {
        // Opening a `.rs` file selects rust mode, which attaches tree-sitter,
        // with no `:set-language`.
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/main.rs", dir.path().display());
        runtime_define(&rt, PROBE_MODE);
        edit(&mut r, &rt, &mut d, v, &path, "fn main() {}\n").await;
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe_mode", &[])
            .unwrap();
        assert_eq!(rt.eval::<String>("LANG").unwrap(), "rust");
        assert_eq!(rt.eval::<String>("ACTIVE").unwrap(), "rust");
    }

    #[tokio::test]
    async fn a_shebang_activates_a_mode_without_an_extension() {
        // No recognized extension, but `#!...lua` on the first line detects lua.
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/script", dir.path().display());
        runtime_define(&rt, PROBE_MODE);
        edit(
            &mut r,
            &rt,
            &mut d,
            v,
            &path,
            "#!/usr/bin/env lua\nprint(1)\n",
        )
        .await;
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe_mode", &[])
            .unwrap();
        assert_eq!(rt.eval::<String>("LANG").unwrap(), "lua");
        assert_eq!(rt.eval::<String>("ACTIVE").unwrap(), "lua");
    }

    #[tokio::test]
    async fn switching_file_type_swaps_modes() {
        // Reloading a different type in place exits the old mode (detaching
        // its grammar) and enters the new one (the activation diff).
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let rs = format!("{}/a.rs", dir.path().display());
        let lua = format!("{}/b.lua", dir.path().display());
        runtime_define(&rt, PROBE_MODE);
        edit(&mut r, &rt, &mut d, v, &rs, "fn f() {}\n").await;
        reload(&mut r, &rt, &mut d, v, &lua, "print(1)\n").await;
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe_mode", &[])
            .unwrap();
        assert_eq!(rt.eval::<String>("LANG").unwrap(), "lua");
        assert_eq!(rt.eval::<String>("ACTIVE").unwrap(), "lua");
    }

    /// A save under a new name gives the buffer that name's modes and drops the
    /// old name's, but not a mode something else made active.
    #[tokio::test]
    async fn saving_under_a_new_name_swaps_the_detected_modes() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| format!("{}/{name}", dir.path().display());
        runtime_define(&rt, PROBE_MODE);
        runtime_define(
            &rt,
            r#"
            ENTERS = 0
            iota.hook.add("mode-enter", function() ENTERS = ENTERS + 1 end)
            iota.mode.define("by-hand", { category = "ui" })
            iota.command.define("hand", function(ctx)
              iota.mode.__set_active(ctx.buffer:id(), { "by-hand" })
            end)
            iota.command.define("type", function(ctx) ctx.view:insert("x") end)
        "#,
        );
        cmd(&mut r, &rt, &mut d, v, "hand", &[]);
        for (name, active, lang, enters) in [
            ("new.rs", "by-hand,rust", "rust", 1),
            ("new.rs", "by-hand,rust", "rust", 1),
            ("new.md", "by-hand,markdown", "markdown", 2),
            ("new.txt", "by-hand", "nil", 2),
        ] {
            cmd(&mut r, &rt, &mut d, v, "type", &[]);
            ui_effects(&rt);
            cmd(&mut r, &rt, &mut d, v, "save", &[&at(name)]);
            drive_io(&rt, &mut d).await;
            let status = ui_effects(&rt).into_iter().rev().find_map(|e| match e {
                ui::UiEffect::Status(text) => Some(text),
                _ => None,
            });
            assert!(status.is_some_and(|s| s.contains(name)), "{name}");
            cmd(&mut r, &rt, &mut d, v, "probe_mode", &[]);
            assert_eq!(rt.eval::<String>("return tostring(LANG)").unwrap(), lang);
            assert_eq!(rt.eval::<String>("return ACTIVE").unwrap(), active);
            assert_eq!(rt.eval::<i64>("return ENTERS").unwrap(), enters, "{name}");
        }
    }

    #[tokio::test]
    async fn a_mode_keybinding_reaches_the_walk() {
        // An active mode's `keybindings` become a candidate map, so a key
        // unbound in the state/base resolves to the mode's binding.
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/x.probe", dir.path().display());
        runtime_define(
            &rt,
            r#"
            PROBE_RAN = false
            iota.mode.define("probetest", {
              activate = { extensions = { "probe" } },
              keybindings = { ["Q"] = { run = function() PROBE_RAN = true end } },
            })
        "#,
        );
        edit(&mut r, &rt, &mut d, v, &path, "hello\n").await;
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "Q");
        assert!(rt.eval::<bool>("PROBE_RAN").unwrap());
    }

    #[tokio::test]
    async fn higher_category_mode_wins_the_key() {
        // Two modes claim the file; the higher-priority category's binding wins
        // (active modes are ordered by category, and their maps are searched in
        // that order).
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/x.probe", dir.path().display());
        runtime_define(
            &rt,
            r#"
            WON = nil
            iota.mode.define("lang_probe", {
              category = "language",
              activate = { extensions = { "probe" } },
              keybindings = { ["Q"] = { run = function() WON = "language" end } },
            })
            iota.mode.define("ui_probe", {
              category = "ui",
              activate = { extensions = { "probe" } },
              keybindings = { ["Q"] = { run = function() WON = "ui" end } },
            })
        "#,
        );
        edit(&mut r, &rt, &mut d, v, &path, "hello\n").await;
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "Q");
        assert_eq!(rt.eval::<String>("WON").unwrap(), "ui");
    }

    #[tokio::test]
    async fn mode_enter_and_exit_events_fire() {
        // The typed `mode-enter`/`mode-exit` events bracket a mode's lifetime:
        // enter on open, exit when an in-place reload no longer matches.
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let rs = format!("{}/a.rs", dir.path().display());
        let txt = format!("{}/b.txt", dir.path().display());
        runtime_define(
            &rt,
            r#"
            EVENTS = {}
            iota.hook.add("mode-enter", function(p) EVENTS[#EVENTS+1] = "enter:" .. p.mode end)
            iota.hook.add("mode-exit",  function(p) EVENTS[#EVENTS+1] = "exit:"  .. p.mode end)
        "#,
        );
        edit(&mut r, &rt, &mut d, v, &rs, "fn f() {}\n").await;
        reload(&mut r, &rt, &mut d, v, &txt, "plain text\n").await;
        assert_eq!(
            rt.eval::<String>("table.concat(EVENTS, ',')").unwrap(),
            "enter:rust,exit:rust"
        );
    }

    #[tokio::test]
    async fn a_broken_mode_hook_is_isolated() {
        // One mode's enter hook raising must not stop a sibling mode on the same
        // file from activating (framework-level pcall, mirroring the hook bus).
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/x.boom", dir.path().display());
        runtime_define(
            &rt,
            r#"
            GOOD_RAN = false
            iota.mode.define("boom", {
              activate = { extensions = { "boom" } },
              hooks = { enter = function() error("kaboom") end },
            })
            iota.mode.define("good", {
              activate = { extensions = { "boom" } },
              hooks = { enter = function() GOOD_RAN = true end },
            })
        "#,
        );
        edit(&mut r, &rt, &mut d, v, &path, "data\n").await;
        assert!(rt.eval::<bool>("GOOD_RAN").unwrap());
    }

    // ── Settings ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn resolution_precedence_default_global_workspace() {
        // Without a buffer: default → global → workspace, each overriding the
        // one before.
        let (rt, _d, _r, _v) = setup();
        runtime_define(
            &rt,
            r#"iota.settings.define{ name = "probe_num", type = "integer", default = 1 }"#,
        );
        assert_eq!(rt.eval::<i64>("iota.settings.get('probe_num')").unwrap(), 1);
        rt.exec("iota.settings.set('probe_num', 5)").unwrap();
        assert_eq!(rt.eval::<i64>("iota.settings.get('probe_num')").unwrap(), 5);
        rt.exec("iota.settings.set('probe_num', 7, { scope = 'workspace' })")
            .unwrap();
        assert_eq!(rt.eval::<i64>("iota.settings.get('probe_num')").unwrap(), 7);
    }

    #[tokio::test]
    async fn type_mismatch_and_unknown_name_raise() {
        // A wrong-typed value and an undefined name are programmer errors
        // (DESIGN §9).
        let (rt, _d, _r, _v) = setup();
        runtime_define(
            &rt,
            r#"iota.settings.define{ name = "flagx", type = "boolean", default = false }"#,
        );
        assert!(
            !rt.eval::<bool>("return (pcall(iota.settings.set, 'flagx', 'nope'))")
                .unwrap()
        );
        // The rejected set left the default intact.
        assert!(!rt.eval::<bool>("iota.settings.get('flagx')").unwrap());
        assert!(
            !rt.eval::<bool>("return (pcall(iota.settings.get, 'undefined_setting'))")
                .unwrap()
        );
    }

    #[tokio::test]
    async fn buffer_local_beats_mode_beats_default() {
        // The per-buffer layers: an active mode's `settings` override the
        // default, and a buffer-local `set` overrides the mode.
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/x.pm", dir.path().display());
        runtime_define(
            &rt,
            r#"
            iota.settings.define{ name = "probe_w", type = "integer", default = 4 }
            iota.mode.define("probemode", {
              activate = { extensions = { "pm" } },
              settings = { probe_w = 9 },
            })
            iota.command.define("probe_pw", function(ctx)
              RESOLVED = iota.settings.get("probe_w", { buffer = ctx.buffer })
            end)
            iota.command.define("set_pw3", function(ctx)
              iota.settings.set("probe_w", 3, { buffer = ctx.buffer })
            end)
        "#,
        );
        edit(&mut r, &rt, &mut d, v, &path, "hi\n").await;
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe_pw", &[])
            .unwrap();
        assert_eq!(rt.eval::<i64>("RESOLVED").unwrap(), 9);
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "set_pw3", &[])
            .unwrap();
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe_pw", &[])
            .unwrap();
        assert_eq!(rt.eval::<i64>("RESOLVED").unwrap(), 3);
    }

    #[tokio::test]
    async fn set_option_overrides_the_language_indent_width() {
        // Checked on a real language: a rust buffer indents 4 spaces by
        // default, and `set-option indent_width 2` (buffer-local, coerced to
        // an integer) drops it to 2 through `iota.syntax.indent_unit`.
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/a.rs", dir.path().display());
        runtime_define(
            &rt,
            r#"
            iota.command.define("probe_unit", function(ctx)
              UNIT = iota.syntax.indent_unit(ctx.buffer)
              WIDTH = iota.settings.get("indent_width", { buffer = ctx.buffer })
            end)
        "#,
        );
        edit(&mut r, &rt, &mut d, v, &path, "fn f() {}\n").await;
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe_unit", &[])
            .unwrap();
        assert_eq!(rt.eval::<String>("UNIT").unwrap(), "    ");
        r.feed_command(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "set-option",
            &["indent_width".into(), "2".into()],
        )
        .unwrap();
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe_unit", &[])
            .unwrap();
        assert_eq!(rt.eval::<String>("UNIT").unwrap(), "  ");
        assert_eq!(rt.eval::<i64>("WIDTH").unwrap(), 2);
    }

    #[tokio::test]
    async fn markdown_mode_carries_settings_and_a_keybinding() {
        // The markdown mode activates on `.md`, contributes a buffer-local
        // setting, and binds `<tab>` to a soft-tab that reads that setting. It
        // also attaches the markdown grammar, so the test covers several
        // features of one mode.
        let (rt, mut d, mut r, v) = setup_cua();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/notes.md", dir.path().display());
        runtime_define(
            &rt,
            r#"
            iota.command.define("probe_md", function(ctx)
              ACTIVE = table.concat(iota.mode.active(ctx.buffer), ",")
              WIDTH = iota.settings.get("indent_width", { buffer = ctx.buffer })
            end)
        "#,
        );
        edit(&mut r, &rt, &mut d, v, &path, "# title\n").await;
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "probe_md", &[])
            .unwrap();
        assert_eq!(rt.eval::<String>("ACTIVE").unwrap(), "markdown");
        assert_eq!(rt.eval::<i64>("WIDTH").unwrap(), 2);
        // The mode's `<tab>` is reached and inserts its `indent_width` in spaces.
        key(&mut r, &rt, &mut d, v, "<tab>");
        assert_eq!(view_text(&rt, v), "  # title\n");
    }

    /// Every package gives way to a mode's `<tab>`, and only to that.
    #[tokio::test]
    async fn a_modes_soft_tab_works_under_every_package() {
        let dir = tempfile::tempdir().unwrap();
        for package in [Package::Cua, Package::Vim, Package::Emacs] {
            let (rt, mut d, mut r, v) = setup_package(package, None);
            let path = format!("{}/{}.md", dir.path().display(), package.name());
            edit(&mut r, &rt, &mut d, v, &path, "- a\nb\n").await;
            let v = focused(&rt, v);
            if package == Package::Vim {
                set_state(&rt, v, "normal");
                key(&mut r, &rt, &mut d, v, "i");
            }
            place_carets(&rt, v, &[4]);
            key(&mut r, &rt, &mut d, v, "<tab>");
            assert_eq!(view_text(&rt, v), "- a\n  b\n", "{}", package.name());
            if package == Package::Vim {
                press(&mut r, &rt, &mut d, v, &["x", "<esc>", "k", "0", "."]);
                assert_eq!(view_text(&rt, v), "  x- a\n  xb\n", "repeated");
            }
        }
    }

    // ── Mode/cursor mirror + clipboard registers + prompt ───────────────

    #[tokio::test]
    async fn mode_change_mirrors_a_hook_transition() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        // `i` transitions normal → insert; the hook drain both fires on_enter
        // and records the change into the server-visible ModeChanges mirror.
        key(&mut r, &rt, &mut d, v, "i");
        let changes = rt
            .lua()
            .app_data_ref::<crate::state::ModeChanges>()
            .unwrap()
            .drain();
        assert!(
            changes
                .iter()
                .any(|(view, mode)| *view == v && mode.as_str() == "insert"),
            "expected an (view, insert) mode change, got {changes:?}"
        );
    }

    #[tokio::test]
    async fn vim_insert_enter_pushes_cursor_style_bar() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "i");
        let effects = ui_effects(&rt);
        let has_bar = effects.iter().any(|e| match e {
            crate::ui::UiEffect::CursorStyle { view, shape, blink } => {
                *view == v && shape.as_str() == "bar" && !*blink
            }
            _ => false,
        });
        assert!(
            has_bar,
            "expected a CursorStyle bar effect, got {effects:?}"
        );
    }

    /// The shape is the state's declaration, not a hook's call: operator-
    /// pending declares `underline` and has no hooks at all.
    #[tokio::test]
    async fn a_states_declared_cursor_shape_is_pushed_on_entry() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        let _ = ui_effects(&rt);
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "operator-pending");
        let shapes = |effects: Vec<crate::ui::UiEffect>| -> Vec<String> {
            effects
                .into_iter()
                .filter_map(|e| match e {
                    crate::ui::UiEffect::CursorStyle { view, shape, .. } if view == v => {
                        Some(shape)
                    }
                    _ => None,
                })
                .collect()
        };
        assert_eq!(shapes(ui_effects(&rt)), ["underline"]);
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        assert_eq!(shapes(ui_effects(&rt)), ["block"]);
    }

    #[tokio::test]
    async fn vim_clipboard_paste_reads_then_pastes_linewise() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for t in ["\"", "+", "p"] {
            key(&mut r, &rt, &mut d, v, t); // "+p reads the system clipboard
        }
        // The paste demoted at clipboard.read; the request is enqueued.
        assert_eq!(d.parked_count(), 1);
        let id = match client_requests(&rt).as_slice() {
            [crate::client_request::ClientRequestEffect::ClipboardRead { register, command }] => {
                assert_eq!(register.as_deref(), Some("+"));
                *command
            }
            other => unreachable!("expected one ClipboardRead, got {other:?}"),
        };
        // Trailing "\n" ⇒ linewise: opens a new line below.
        d.resolve(id, Some("clip\n".to_owned()));
        d.pump(rt.lua()).unwrap();
        assert_eq!(d.parked_count(), 0);
        assert_eq!(view_text(&rt, v), "abc\nclip");
    }

    #[tokio::test]
    async fn vim_clipboard_paste_declined_leaves_buffer_and_messages() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for t in ["\"", "+", "p"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        let id = match client_requests(&rt).as_slice() {
            [crate::client_request::ClientRequestEffect::ClipboardRead { command, .. }] => *command,
            other => unreachable!("expected one ClipboardRead, got {other:?}"),
        };
        // A declined read (nil) aborts the operator: no edit, a message.
        d.resolve(id, None);
        d.pump(rt.lua()).unwrap();
        assert_eq!(view_text(&rt, v), "abc");
        let effects = ui_effects(&rt);
        let messaged = effects.iter().any(|e| match e {
            crate::ui::UiEffect::Message(m) => m.as_str() == "clipboard unavailable",
            _ => false,
        });
        assert!(
            messaged,
            "expected a clipboard-unavailable message, got {effects:?}"
        );
    }

    #[tokio::test]
    async fn vim_clipboard_yank_writes_without_parking() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        for t in ["\"", "+", "y", "y"] {
            key(&mut r, &rt, &mut d, v, t); // "+yy: linewise yank to the clipboard
        }
        // Fire-and-forget: the yank did not demote.
        assert_eq!(d.parked_count(), 0);
        assert_eq!(
            client_requests(&rt),
            vec![crate::client_request::ClientRequestEffect::ClipboardWrite {
                register: Some("+".to_owned()),
                text: "abc\n".to_owned(),
            }]
        );
        // The unnamed-register mirror was still written: a plain `p` pastes
        // locally.
        key(&mut r, &rt, &mut d, v, "p");
        assert_eq!(d.parked_count(), 0);
        assert_eq!(view_text(&rt, v), "abc\nabc");
    }

    #[tokio::test]
    async fn edit_without_path_prompts() {
        let (rt, mut d, mut r, v) = setup();
        // Bare `:e` (no args) asks for the path.
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "edit", &[])
                .unwrap()
        );
        // Nothing parks: the path is read in the command line first
        // (docs/commands.org), and the body runs on the final submit.
        assert_eq!(d.parked_count(), 0);
        assert!(client_requests(&rt).is_empty());
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(statuses(&rt).iter().any(|s| s == "File: "));
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/read.txt", dir.path().display());
        fs_err::write(&path, "read through the prompt").unwrap();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &path)
            .unwrap();
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
        drive_io(&rt, &mut d).await;
        assert_eq!(view_text(&rt, v), "read through the prompt");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    // ── Viewport & scrolling ──────────────────────────────────────────

    /// "l1\nl2\n...\nl100": 100 lines, no trailing newline.
    fn hundred_lines() -> String {
        (1..=100)
            .map(|n| format!("l{n}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Collapse the primary (only) cursor to byte offset 0, bypassing the
    /// keymap so tests start from a known caret position without depending
    /// on a `gg`-equivalent motion.
    fn move_to_start(rt: &LuaRuntime, v: ViewId) {
        let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
        let (view, buffer) = editor.view_and_buffer_mut(v).unwrap();
        view.primary().move_to(buffer, 0).unwrap();
    }

    #[tokio::test]
    async fn view_viewport_reports_top_line_and_height_on_a_fresh_view() {
        let (rt, _d, _r, v) = setup();
        rt.lua()
            .globals()
            .set("TEST_VIEW", crate::view::ViewHandle::new(v))
            .unwrap();
        let (top_line, height) = rt
            .eval::<(u64, u64)>("local vp = TEST_VIEW:viewport(); return vp.top_line, vp.height")
            .unwrap();
        assert_eq!((top_line, height), (0, 24));
    }

    #[tokio::test]
    async fn vim_ctrl_f_pages_the_caret_down_by_the_viewport_height() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &hundred_lines())
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "C-f");
        assert_eq!(caret_line(&rt, v), 24);
    }

    #[tokio::test]
    async fn vim_counted_ctrl_f_pages_by_multiple_heights() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &hundred_lines())
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        // 3 C-f: count = pages, so three page-heights down.
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "C-f");
        assert_eq!(caret_line(&rt, v), 72);
    }

    #[tokio::test]
    async fn vim_ctrl_d_pages_the_caret_by_half_the_viewport_height() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &hundred_lines())
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "C-d");
        assert_eq!(caret_line(&rt, v), 12);
    }

    #[tokio::test]
    async fn vim_ctrl_b_and_ctrl_u_page_the_caret_back_up() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &hundred_lines())
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "C-f"); // line 24
        key(&mut r, &rt, &mut d, v, "C-b"); // full page back up
        assert_eq!(caret_line(&rt, v), 0);
        key(&mut r, &rt, &mut d, v, "C-d"); // line 12
        key(&mut r, &rt, &mut d, v, "C-u"); // half page back up
        assert_eq!(caret_line(&rt, v), 0);
    }

    #[tokio::test]
    async fn vim_d_ctrl_f_deletes_a_full_pages_span() {
        // Page motions are plain motion closures over the view, so an operator
        // composes with them through the existing operator-pending path, with
        // nothing page-specific.
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &hundred_lines())
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "C-f");
        let expected = (25..=100)
            .map(|n| format!("l{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(view_text(&rt, v), expected);
    }

    #[tokio::test]
    async fn base_pagedown_and_pageup_move_the_caret_by_the_viewport_height() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &hundred_lines())
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "<pagedown>");
        assert_eq!(caret_line(&rt, v), 24);
        key(&mut r, &rt, &mut d, v, "<pageup>");
        assert_eq!(caret_line(&rt, v), 0);
    }

    /// A view of a hundred lines, `row 0` to `row 99`, in a window that shows
    /// `height` of them from line `top` on.
    struct Paged {
        rt: LuaRuntime,
        dispatcher: Dispatcher,
        router: InputRouter,
        view: ViewId,
    }

    impl Paged {
        fn new(package: &str, top: usize, height: usize) -> Self {
            let (rt, dispatcher, router, view) = match package {
                "emacs" => setup_emacs(),
                "cua" => setup_cua(),
                _ => setup(),
            };
            if package == "vim" {
                set_state(&rt, view, "normal");
            }
            rt.exec(r#"iota.settings.set("display.wrap", true)"#)
                .unwrap();
            let text: Vec<String> = (0..100).map(|line| format!("row {line}")).collect();
            {
                let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
                let (view, buffer) = editor.view_and_buffer_mut(view).unwrap();
                buffer.insert(0, &text.join("\n")).unwrap();
                let top = buffer.line_to_byte(top).unwrap();
                view.set_visible(buffer, top, height, false);
            }
            Self {
                rt,
                dispatcher,
                router,
                view,
            }
        }

        fn press(&mut self, keys: &str) {
            for token in keys.split(' ') {
                let (router, rt) = (&mut self.router, &self.rt);
                key(router, rt, &mut self.dispatcher, self.view, token);
            }
        }

        /// Put a caret at each `(line, column)`, the first one primary.
        fn put(&mut self, carets: &[(usize, usize)]) {
            let mut editor = self.rt.lua().app_data_mut::<Editor>().unwrap();
            let (view, buffer) = editor.view_and_buffer_mut(self.view).unwrap();
            for (i, &(line, column)) in carets.iter().enumerate() {
                let at = buffer.line_col_to_byte(line, column).unwrap();
                match i {
                    0 => view.primary().move_to(buffer, at).unwrap(),
                    _ => view.add_cursor(buffer, at).unwrap(),
                }
            }
            let (top, height) = (view.scroll_top(buffer), view.viewport_height());
            view.set_visible(buffer, top, height, false);
        }

        fn carets(&self) -> Vec<(usize, usize)> {
            let editor = self.rt.lua().app_data_ref::<Editor>().unwrap();
            let view = editor.view(self.view).unwrap();
            let buffer = editor.buffer(view.buffer_id()).unwrap();
            let at = |head| buffer.byte_to_line_col(head).unwrap();
            let heads = view.cursors().iter();
            heads.map(|c| at(c.head_offset(buffer).unwrap())).collect()
        }

        fn at(&self, offset: usize) -> (usize, usize) {
            let editor = self.rt.lua().app_data_ref::<Editor>().unwrap();
            let view = editor.view(self.view).unwrap();
            let buffer = editor.buffer(view.buffer_id()).unwrap();
            buffer.byte_to_line_col(offset).unwrap()
        }

        fn lines<const N: usize>(&self, lines: [usize; N]) -> [String; N] {
            let text = view_text(&self.rt, self.view);
            lines.map(|line| text.lines().nth(line).unwrap().to_owned())
        }

        fn requests(&self) -> u64 {
            let editor = self.rt.lua().app_data_ref::<Editor>().unwrap();
            let view = editor.view(self.view).unwrap();
            let buffer = editor.buffer(view.buffer_id()).unwrap();
            view.scroll_request(buffer).map_or(0, |last| last.number)
        }

        /// The line the windows were asked to begin at.
        fn asked(&self) -> Option<usize> {
            let editor = self.rt.lua().app_data_ref::<Editor>().unwrap();
            let view = editor.view(self.view).unwrap();
            let buffer = editor.buffer(view.buffer_id()).unwrap();
            let request = view.scroll_request(buffer)?;
            Some(buffer.byte_to_line(request.top).unwrap())
        }
    }

    /// Down, the last line shown comes first. Up, the first one comes last: the
    /// caret goes to its end, and from line 0 a window goes just far enough down
    /// to show that.
    #[tokio::test]
    async fn a_page_in_a_wrapped_view_begins_with_a_line_that_was_shown() {
        // The package and keys, the first line and how many are shown, and the
        // caret. Then where that is after and the line asked for.
        type Case = (
            &'static str,
            &'static str,
            (usize, usize),
            (usize, usize),
            (usize, usize),
            usize,
        );
        let cases: &[Case] = &[
            ("", "<pagedown>", (10, 5), (12, 3), (14, 0), 14),
            ("vim", "C-f", (10, 5), (12, 3), (14, 0), 14),
            ("emacs", "C-v", (10, 5), (12, 3), (14, 0), 14),
            ("cua", "<pagedown>", (10, 5), (12, 3), (14, 0), 14),
            // One line that fills the window, and a caret out of sight.
            ("vim", "C-f", (10, 1), (10, 3), (11, 0), 11),
            ("vim", "C-f", (50, 5), (12, 3), (54, 0), 54),
            // The last line is shown, whole or not.
            ("", "<pagedown>", (96, 4), (97, 3), (99, 6), 96),
            ("vim", "C-f", (96, 4), (97, 3), (99, 5), 96),
            ("vim", "3 C-f", (10, 5), (12, 3), (22, 0), 22),
            ("vim", "9 C-f", (90, 5), (92, 3), (99, 5), 98),
            ("emacs", "C-u 3 C-v", (10, 5), (12, 3), (22, 0), 22),
            ("", "<pageup>", (10, 5), (12, 3), (10, 6), 0),
            ("vim", "C-b", (10, 5), (12, 3), (10, 5), 0),
            ("emacs", "M-v", (10, 5), (12, 3), (10, 6), 0),
            ("cua", "<pageup>", (10, 5), (12, 3), (10, 6), 0),
            ("vim", "C-b", (10, 1), (10, 3), (9, 4), 0),
            ("vim", "C-b", (50, 5), (12, 3), (50, 5), 0),
            ("vim", "C-b", (0, 5), (3, 3), (0, 0), 0),
            ("vim", "3 C-b", (10, 5), (12, 3), (2, 4), 0),
            // Half of the six lines shown.
            ("vim", "C-d", (10, 6), (11, 3), (14, 3), 13),
            ("vim", "C-d", (10, 6), (10, 3), (13, 0), 13),
            ("vim", "C-d", (10, 6), (15, 3), (15, 3), 13),
            ("vim", "2 0 C-d", (10, 6), (11, 3), (15, 0), 15),
            ("vim", "C-d", (94, 6), (95, 3), (98, 3), 94),
            ("vim", "C-u", (10, 6), (14, 3), (11, 3), 7),
            ("vim", "C-u", (10, 6), (12, 3), (10, 5), 7),
            ("vim", "2 0 C-u", (30, 6), (32, 3), (30, 5), 10),
            ("vim", "C-u", (0, 6), (5, 3), (2, 3), 0),
        ];
        for &(package, keys, (top, height), caret, to, from) in cases {
            let mut paged = Paged::new(package, top, height);
            paged.put(&[caret]);
            paged.press(keys);
            let name = format!("{package} {keys} at {caret:?} in {height} from {top}");
            assert_eq!(paged.carets(), [to], "{name}");
            assert_eq!(paged.asked(), Some(from), "{name}");
        }
    }

    /// An operator takes the text up to where the caret would go. The caret is
    /// not on that page, so the window is not asked to turn it.
    #[tokio::test]
    async fn a_page_as_an_operators_motion_scrolls_no_wrapped_window() {
        let mut paged = Paged::new("vim", 10, 5);
        paged.put(&[(12, 0)]);
        paged.press("y C-f");
        assert_eq!((paged.carets(), paged.asked()), (vec![(12, 0)], None));
        paged.press("d C-f");
        assert_eq!((paged.carets(), paged.asked()), (vec![(12, 0)], None));
        let text = view_text(&paged.rt, paged.view);
        assert!(text.contains("row 11\nrow 14\n"), "{text}");
        // Up, to the start of the first line shown, and to the end of the text.
        for (keys, caret, left) in [
            ("d C-b", (12, 0), "row 9\nrow 12\n"),
            ("d C-b", (12, 4), "row 9\n12\n"),
            // The caret is where that would go, so the line above is taken.
            ("d C-b", (10, 0), "row 8\nrow 10\n"),
            ("d C-u", (10, 0), "row 8\nrow 10\n"),
            ("c C-b", (10, 0), "row 8\n\nrow 10\n"),
            ("d C-u", (12, 4), "row 9\n12\n"),
            ("c C-b", (12, 4), "row 9\n12\n"),
            ("d 2 C-b", (12, 4), "row 5\n12\n"),
            ("d C-f", (97, 0), "row 96"),
        ] {
            let mut paged = Paged::new("vim", if caret.0 > 90 { 95 } else { 10 }, 5);
            paged.put(&[caret]);
            paged.press(keys);
            assert_eq!(paged.asked(), None, "{keys}");
            let text = view_text(&paged.rt, paged.view);
            let whole = text.contains(left) && (caret.0 < 90 || text.ends_with(left));
            assert!(whole, "{keys} at {caret:?}: {text}");
        }
    }

    #[tokio::test]
    async fn a_page_extends_a_selection_in_a_wrapped_view() {
        for (package, keys) in [("vim", "v C-f"), ("emacs", "C-@ C-v")] {
            let mut paged = Paged::new(package, 10, 5);
            paged.put(&[(12, 3)]);
            paged.press(keys);
            let (anchor, head) = primary_selection(&paged.rt, paged.view);
            let text = view_text(&paged.rt, paged.view);
            assert!(text[anchor..].starts_with(" 12\n"), "{package}");
            // Vim's selection holds the character its caret is on.
            let head = if package == "vim" { head - 1 } else { head };
            assert!(text[head..].starts_with("row 14\n"), "{package}");
            assert_eq!(paged.asked(), Some(14), "{package}");
        }
    }

    /// The head of a selection of whole lines is on the line before its caret,
    /// which is all else there is on screen here.
    #[tokio::test]
    async fn a_page_up_with_whole_lines_selected_goes_past_a_line_that_fills_the_window() {
        let mut paged = Paged::new("vim", 20, 2);
        paged.put(&[(15, 0)]);
        paged.press("V 5 j");
        assert_eq!(paged.carets(), [(21, 0)]);
        paged.press("C-b");
        assert_eq!((paged.carets(), paged.asked()), (vec![(20, 0)], Some(0)));
        // The caret's line can fill the window as well.
        let mut paged = Paged::new("vim", 21, 1);
        paged.put(&[(15, 0)]);
        paged.press("V 5 j");
        paged.press("C-b");
        assert_eq!((paged.carets(), paged.asked()), (vec![(20, 0)], Some(0)));
    }

    #[tokio::test]
    async fn every_caret_moves_as_far_as_the_one_that_turns_a_wrapped_page() {
        let mut paged = Paged::new("vim", 10, 5);
        paged.put(&[(12, 3), (20, 5), (98, 1)]);
        paged.press("C-f");
        assert_eq!(paged.carets(), [(14, 0), (22, 5), (99, 1)]);
        assert_eq!(paged.asked(), Some(14));
    }

    /// Vim gives a motion the character the caret is on, which in visual is not
    /// where the selection ends.
    #[tokio::test]
    async fn the_primary_caret_turns_a_wrapped_page_among_others_in_visual() {
        for (keys, to) in [("v C-f", (14, 0)), ("v C-b", (10, 5)), ("v 9 C-d", (14, 0))] {
            for others in [&[][..], &[(20, 1)], &[(5, 1), (20, 1)]] {
                let mut paged = Paged::new("vim", 10, 5);
                paged.put(&[&[(12, 3)], others].concat());
                paged.press(keys);
                let (anchor, head) = primary_selection(&paged.rt, paged.view);
                // Forward, the selection holds the character its caret is on.
                let caret = if head > anchor { head - 1 } else { head };
                assert_eq!(paged.at(caret), to, "{keys} beside {others:?}");
            }
        }
    }

    /// One request for all of them. The next press is another one, also when it
    /// runs the same motion again.
    #[tokio::test]
    async fn a_wrapped_page_is_turned_once_for_all_carets() {
        let mut paged = Paged::new("", 10, 5);
        paged
            .rt
            .exec(
                r#"iota.keymap.base["<f9>"] = function(ctx)
                     local page = iota.op.page_motion(ctx, true)
                     iota.op.move(ctx, page)
                     iota.op.move(ctx, page)
                   end"#,
            )
            .unwrap();
        paged.put(&[(12, 3), (20, 5), (30, 1)]);
        paged.press("<pagedown>");
        assert_eq!(paged.carets(), [(14, 0), (22, 5), (32, 1)]);
        assert_eq!(paged.requests(), 1);
        paged.press("<f9>");
        assert_eq!(paged.carets(), [(22, 0), (30, 5), (40, 1)]);
        assert_eq!(paged.requests(), 3);
    }

    #[tokio::test]
    async fn dot_takes_a_page_from_where_each_caret_is_in_a_wrapped_view() {
        let mut paged = Paged::new("vim", 10, 5);
        paged.put(&[(12, 0), (30, 0), (50, 0)]);
        paged.press("d C-f");
        // Two lines each, from the caret to the last line shown.
        assert_eq!(paged.lines([12, 28, 46]), ["row 14", "row 32", "row 52"]);
        paged.press("j");
        paged.press(".");
        // One each: the last line shown is the next one.
        let after = paged.lines([12, 13, 27, 28, 44, 45]);
        let rows = [14, 16, 32, 34, 52, 54].map(|row| format!("row {row}"));
        assert_eq!(after, rows);
    }

    #[tokio::test]
    async fn show_from_takes_any_number_for_a_line() {
        let paged = Paged::new("vim", 10, 5);
        for (line, asked) in [(-3, 0), (0, 0), (42, 42), (99, 99), (1_000, 99)] {
            paged
                .rt
                .exec(&format!("iota.buffers()[1]:views()[1]:show_from({line})"))
                .unwrap();
            assert_eq!(paged.asked(), Some(asked));
        }
    }

    #[tokio::test]
    async fn viewport_says_whether_lines_wrap() {
        let paged = Paged::new("vim", 10, 5);
        let wraps = || -> bool {
            let ask = "return iota.buffers()[1]:views()[1]:viewport().wraps";
            paged.rt.eval(ask).unwrap()
        };
        assert!(wraps());
        paged
            .rt
            .exec("iota.buffers()[1]:set_cell_grid(true)")
            .unwrap();
        assert!(!wraps(), "a cell grid does not");
    }

    // ── The cua package ───────────────────────────────────────────────

    /// The primary cursor's `(anchor, head)` byte offsets, read from the editor
    /// directly so the assertion doesn't route through the code under test.
    fn primary_selection(rt: &LuaRuntime, v: ViewId) -> (usize, usize) {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(v).unwrap();
        let buffer = editor.buffer(view.buffer_id()).unwrap();
        let cur = view.primary();
        (
            cur.anchor_offset(buffer).unwrap(),
            cur.head_offset(buffer).unwrap(),
        )
    }

    fn primary_head(rt: &LuaRuntime, v: ViewId) -> usize {
        primary_selection(rt, v).1
    }

    #[tokio::test]
    async fn cua_shift_arrows_grow_a_selection_and_typing_replaces_in_one_undo() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        move_to_start(&rt, v);
        // S-<right> twice anchors at the caret and grows the selection to "ab".
        key(&mut r, &rt, &mut d, v, "S-<right>");
        key(&mut r, &rt, &mut d, v, "S-<right>");
        assert_eq!(primary_selection(&rt, v), (0, 2));

        // Typing over the selection replaces it in ONE undo node.
        key(&mut r, &rt, &mut d, v, "X");
        assert_eq!(view_text(&rt, v), "Xc");
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "abc"); // restores the replaced "ab"
    }

    #[tokio::test]
    async fn cua_backspace_deletes_a_selection() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "S-<right>");
        key(&mut r, &rt, &mut d, v, "S-<right>");
        key(&mut r, &rt, &mut d, v, "<bs>");
        assert_eq!(view_text(&rt, v), "c");
    }

    #[tokio::test]
    async fn cua_plain_arrow_collapses_the_selection() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "S-<right>");
        key(&mut r, &rt, &mut d, v, "S-<right>");
        assert_eq!(primary_selection(&rt, v), (0, 2));
        // A plain arrow collapses then moves one unit: [0,2] → [3,3].
        key(&mut r, &rt, &mut d, v, "<right>");
        assert_eq!(primary_selection(&rt, v), (3, 3));
    }

    #[tokio::test]
    async fn cua_ctrl_a_selects_the_whole_buffer() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "C-a");
        assert_eq!(primary_selection(&rt, v), (0, 3)); // anchor 0, head len
    }

    #[tokio::test]
    async fn cua_ctrl_right_hops_by_a_word() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo bar")
            .unwrap();
        move_to_start(&rt, v);
        // Word-forward skips "foo" then the space, landing at the start of "bar".
        key(&mut r, &rt, &mut d, v, "C-<right>");
        assert_eq!(primary_head(&rt, v), 4);
    }

    #[tokio::test]
    async fn cua_copy_paste_round_trips_through_the_clipboard_queue() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        move_to_start(&rt, v);
        // Select "a", then C-c: writes the system clipboard (fire-and-forget)
        // and the unnamed register.
        key(&mut r, &rt, &mut d, v, "S-<right>");
        key(&mut r, &rt, &mut d, v, "C-c");
        assert_eq!(
            client_requests(&rt),
            vec![crate::client_request::ClientRequestEffect::ClipboardWrite {
                register: None,
                text: "a".to_owned(),
            }]
        );

        // Move to the buffer end, then C-v: the read yields, so the paste
        // demotes and parks awaiting the client's clipboard.
        key(&mut r, &rt, &mut d, v, "C-<end>");
        key(&mut r, &rt, &mut d, v, "C-v");
        assert_eq!(d.parked_count(), 1);
        let id = match client_requests(&rt).as_slice() {
            [crate::client_request::ClientRequestEffect::ClipboardRead { register, command }] => {
                assert_eq!(register.as_deref(), None);
                *command
            }
            other => unreachable!("expected one ClipboardRead, got {other:?}"),
        };
        d.resolve(id, Some("a".to_owned()));
        d.pump(rt.lua()).unwrap();
        assert_eq!(d.parked_count(), 0);
        assert_eq!(view_text(&rt, v), "abca");
    }

    #[tokio::test]
    async fn cua_declined_paste_falls_back_to_the_internal_register() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        move_to_start(&rt, v);
        // C-c fills the unnamed register with "a".
        key(&mut r, &rt, &mut d, v, "S-<right>");
        key(&mut r, &rt, &mut d, v, "C-c");
        let _ = client_requests(&rt); // drain the ClipboardWrite

        key(&mut r, &rt, &mut d, v, "C-<end>");
        key(&mut r, &rt, &mut d, v, "C-v");
        let id = match client_requests(&rt).as_slice() {
            [crate::client_request::ClientRequestEffect::ClipboardRead { command, .. }] => *command,
            other => unreachable!("expected one ClipboardRead, got {other:?}"),
        };
        // The client declines (nil); the paste falls back to the register the
        // earlier C-c wrote, so copy→paste still round-trips.
        d.resolve(id, None);
        d.pump(rt.lua()).unwrap();
        assert_eq!(view_text(&rt, v), "abca");
    }

    #[tokio::test]
    async fn cua_cut_removes_the_selection_and_writes_it_out() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "S-<right>"); // select "a"
        key(&mut r, &rt, &mut d, v, "C-x");
        assert_eq!(view_text(&rt, v), "bc"); // text gone
        assert_eq!(
            client_requests(&rt),
            vec![crate::client_request::ClientRequestEffect::ClipboardWrite {
                register: None,
                text: "a".to_owned(),
            }]
        );
        // The unnamed register also holds it: a fallback paste round-trips.
        assert_eq!(
            rt.eval::<String>(r#"local s = iota.register.get('"'); return s[1]"#)
                .unwrap(),
            "a"
        );
        assert!(undo(&rt, v)); // cut is one undo node
        assert_eq!(view_text(&rt, v), "abc");
    }

    #[tokio::test]
    async fn cua_copy_with_no_selection_takes_the_line_linewise() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc\ndef")
            .unwrap();
        move_to_start(&rt, v); // caret on line 0, no selection
        key(&mut r, &rt, &mut d, v, "C-c");
        // The whole line, linewise: the clipboard text gets the trailing-"\n"
        // sentinel (vscode's "copy line" affordance).
        assert_eq!(
            client_requests(&rt),
            vec![crate::client_request::ClientRequestEffect::ClipboardWrite {
                register: None,
                text: "abc\n".to_owned(),
            }]
        );
        let linewise = rt
            .eval::<bool>(r#"local _, lw = iota.register.get('"'); return lw"#)
            .unwrap();
        assert!(linewise, "no-selection copy is linewise");
    }

    /// Set the view's selections from a Lua array literal.
    fn select(rt: &LuaRuntime, v: ViewId, selections: &str) {
        rt.lua()
            .globals()
            .set("TEST_VIEW", crate::view::ViewHandle::new(v))
            .unwrap();
        rt.exec(&format!("TEST_VIEW:set_selections({selections})"))
            .unwrap();
    }

    #[tokio::test]
    async fn cua_tab_replaces_every_selection_in_one_undo() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc\ndef")
            .unwrap();
        // One selection runs backwards.
        select(
            &rt,
            v,
            "{ { anchor = 1, head = 2 }, { anchor = 6, head = 5 } }",
        );
        key(&mut r, &rt, &mut d, v, "<tab>");
        assert_eq!(view_text(&rt, v), "a\tc\nd\tf");
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "abc\ndef");
    }

    #[tokio::test]
    async fn cua_enter_replaces_every_selection_and_indents_in_one_undo() {
        let (rt, mut d, mut r, v) = setup_cua();
        runtime_define(
            &rt,
            r#"iota.command.define("attach", function(ctx) ctx.buffer:set_language("rust") end)"#,
        );
        cmd(&mut r, &rt, &mut d, v, "attach", &[]);
        let text = "fn f() {\n    a();XXb();\n    c();XXd();\n}\n";
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, text).unwrap();
        let first = text.find("XX").unwrap();
        let second = text.rfind("XX").unwrap();
        select(
            &rt,
            v,
            &format!(
                "{{ {{ anchor = {first}, head = {} }}, {{ anchor = {second}, head = {} }} }}",
                first + 2,
                second + 2
            ),
        );
        key(&mut r, &rt, &mut d, v, "<cr>");
        assert_eq!(
            view_text(&rt, v),
            "fn f() {\n    a();\n    b();\n    c();\n    d();\n}\n"
        );
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), text);
    }

    /// The key over a selection does what it does without one, so a mode's
    /// soft tab replaces the selection too.
    #[tokio::test]
    async fn cua_tab_over_a_selection_takes_the_modes_tab() {
        let (rt, mut d, mut r, v) = setup_cua();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/notes.md", dir.path().display());
        edit(&mut r, &rt, &mut d, v, &path, "abc\n").await;
        runtime_define(
            &rt,
            r#"iota.command.define("explain_tab", function(ctx)
                 local t = iota.keymap.explain(ctx, { "<tab>" })
                 WINNER = t.candidates[t.winner].origin
               end)"#,
        );
        cmd(&mut r, &rt, &mut d, v, "explain_tab", &[]);
        assert_eq!(
            rt.eval::<String>("WINNER").unwrap(),
            "mode:markdown (language)"
        );
        select(&rt, v, "{ { anchor = 1, head = 2 } }");
        cmd(&mut r, &rt, &mut d, v, "explain_tab", &[]);
        assert_eq!(rt.eval::<String>("WINNER").unwrap(), "state:insert");
        key(&mut r, &rt, &mut d, v, "<tab>");
        assert_eq!(view_text(&rt, v), "a  c\n");
    }

    /// With nothing selected the keys resolve to whatever is below the state's
    /// map: the open completion menu's accept, else base.
    #[tokio::test]
    async fn cua_enter_and_tab_without_a_selection_reach_modes_and_base() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foobar foo")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "C-n");
        key(&mut r, &rt, &mut d, v, "C-n");
        key(&mut r, &rt, &mut d, v, "<cr>");
        assert_eq!(view_text(&rt, v), "foobar foobar");
        key(&mut r, &rt, &mut d, v, "<cr>");
        key(&mut r, &rt, &mut d, v, "<tab>");
        assert_eq!(view_text(&rt, v), "foobar foobar\n\t");
    }

    // ── Splits & windows ────────────────────────────────────────────────

    /// Drain the effect queue, keeping only the `Layout` effects as
    /// `(client, focused, windows)`.
    fn drain_layouts(rt: &LuaRuntime) -> Vec<(u64, ViewId, Vec<ui::LayoutWindow>)> {
        rt.lua()
            .app_data_ref::<ui::UiEffects>()
            .unwrap()
            .drain()
            .into_iter()
            .filter_map(|effect| match effect {
                ui::UiEffect::Layout {
                    client,
                    focused,
                    windows,
                } => Some((client, focused, windows)),
                _ => None,
            })
            .collect()
    }

    /// The most recent layout effect, panicking if none was emitted.
    fn last_layout(rt: &LuaRuntime) -> (u64, ViewId, Vec<ui::LayoutWindow>) {
        drain_layouts(rt).pop().unwrap()
    }

    fn same_buffer(rt: &LuaRuntime, a: ViewId, b: ViewId) -> bool {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        editor.view(a).unwrap().buffer_id() == editor.view(b).unwrap().buffer_id()
    }

    #[tokio::test]
    async fn split_yields_two_windows_on_the_same_buffer() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello")
            .unwrap();
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "split", &[])
                .unwrap()
        );
        let (client, focused, windows) = last_layout(&rt);
        assert_eq!(client, TEST_CLIENT);
        assert_eq!(windows.len(), 2);
        // The new focused window is a fresh view on the original's buffer.
        assert_ne!(focused, v);
        assert!(same_buffer(&rt, focused, v));
        // Two full-width halves that tile the whole area.
        let area: f64 = windows.iter().map(|w| w.fw * w.fh).sum();
        assert!(
            (area - 1.0).abs() < 1e-9,
            "areas must tile the area: {area}"
        );
        for w in &windows {
            assert!(
                (w.fw - 1.0).abs() < 1e-9,
                "a stacked split keeps full width"
            );
            assert!((w.fh - 0.5).abs() < 1e-9, "a stacked split halves height");
        }
        let views: Vec<ViewId> = windows.iter().map(|w| w.view).collect();
        assert!(views.contains(&v) && views.contains(&focused));
    }

    /// A vim split from `normal` must not open an insert-state window: the
    /// fresh view inherits the splitting view's state, not the core default
    /// (paradigm-neutral: cua splits stay `insert` by the same rule).
    #[tokio::test]
    async fn split_inherits_the_splitting_views_state() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "windowtest");
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "split", &[])
                .unwrap()
        );
        let (_client, focused, _windows) = last_layout(&rt);
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        assert_eq!(editor.view(focused).unwrap().state(), "windowtest");
    }

    #[tokio::test]
    async fn vsplit_halves_the_width() {
        let (rt, mut d, mut r, v) = setup();
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "vsplit", &[])
                .unwrap()
        );
        let (_client, _focused, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 2);
        for w in &windows {
            assert!(
                (w.fw - 0.5).abs() < 1e-9,
                "a side-by-side split halves width"
            );
            assert!(
                (w.fh - 1.0).abs() < 1e-9,
                "a side-by-side split keeps height"
            );
        }
    }

    #[tokio::test]
    async fn focus_next_cycles_the_windows() {
        let (rt, mut d, mut r, v) = setup();
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "split", &[])
                .unwrap()
        );
        let (_c, first, _w) = last_layout(&rt); // a split focuses the new window
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "focus-next", &[])
                .unwrap()
        );
        let (_c, second, _w) = last_layout(&rt);
        assert_ne!(second, first);
        assert_eq!(second, v, "the other window is the original view");
        // Cycling again wraps back to where it started.
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "focus-next", &[])
                .unwrap()
        );
        let (_c, third, _w) = last_layout(&rt);
        assert_eq!(third, first);
    }

    #[tokio::test]
    async fn close_window_drops_back_to_one_window() {
        let (rt, mut d, mut r, v) = setup();
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "split", &[])
                .unwrap()
        );
        let (_c, new_view, _w) = last_layout(&rt); // focus = the new window
        assert_ne!(new_view, v);
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "close-window", &[])
                .unwrap()
        );
        let (_c, focused, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 1);
        // The closed (focused) view is gone from the layout; the neighbor
        // remains and is focused. View *closing* is the server's job, so assert
        // only the layout.
        assert_eq!(windows[0].view, v);
        assert_eq!(focused, v);
        assert!(!windows.iter().any(|w| w.view == new_view));
        // Closing a lone window is a no-op that emits no layout.
        rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "close-window", &[])
                .unwrap()
        );
        assert!(
            drain_layouts(&rt).is_empty(),
            "closing the last window emits no layout"
        );
    }

    #[tokio::test]
    async fn nested_split_produces_sane_fractions() {
        let (rt, mut d, mut r, v) = setup();
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "split", &[])
                .unwrap()
        ); // two stacked windows
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "vsplit", &[])
                .unwrap()
        ); // split the focused pane the other way
        let (_c, _f, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 3);
        let area: f64 = windows.iter().map(|w| w.fw * w.fh).sum();
        assert!((area - 1.0).abs() < 1e-9, "nested areas still tile: {area}");
        for w in &windows {
            assert!((0.0..=1.0).contains(&w.fx) && (0.0..=1.0).contains(&w.fy));
            assert!(w.fw > 0.0 && w.fw <= 1.0 && w.fh > 0.0 && w.fh <= 1.0);
            assert!(w.fx + w.fw <= 1.0 + 1e-9 && w.fy + w.fh <= 1.0 + 1e-9);
        }
    }

    #[tokio::test]
    async fn window_trees_are_per_client() {
        let (rt, mut d, mut r, v) = setup();
        // Client 0 builds a three-window tree.
        assert!(
            r.feed_command(rt.lua(), &mut d, 0, v, "split", &[])
                .unwrap()
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, 0, v, "split", &[])
                .unwrap()
        );
        let (_c, _f, c0) = last_layout(&rt);
        assert_eq!(c0.len(), 3);
        // Client 7 has no tree: its first split starts a new two-window tree
        // from ctx.view, independent of client 0.
        assert!(
            r.feed_command(rt.lua(), &mut d, 7, v, "split", &[])
                .unwrap()
        );
        let (client, _f, c7) = last_layout(&rt);
        assert_eq!(client, 7);
        assert_eq!(c7.len(), 2);
        // Client 0's tree is untouched: another split grows it to four.
        assert!(
            r.feed_command(rt.lua(), &mut d, 0, v, "split", &[])
                .unwrap()
        );
        let (client, _f, c0b) = last_layout(&rt);
        assert_eq!(client, 0);
        assert_eq!(c0b.len(), 4);
    }

    #[tokio::test]
    async fn vim_ctrl_w_s_chord_splits() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        // The multi-token `C-w s` chord fires the split.
        key(&mut r, &rt, &mut d, v, "C-w");
        key(&mut r, &rt, &mut d, v, "s");
        let (client, focused, windows) = last_layout(&rt);
        assert_eq!(client, TEST_CLIENT);
        assert_eq!(windows.len(), 2);
        assert_ne!(focused, v);
        assert!(same_buffer(&rt, focused, v));
    }

    // ── Window scripting tools (docs/tui.org) ────────────────────────────

    fn buffer_path(rt: &LuaRuntime, view: ViewId) -> Option<String> {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let buffer = editor.view(view).unwrap().buffer_id();
        editor
            .buffer(buffer)
            .unwrap()
            .file_path()
            .map(|p| p.to_string())
    }

    #[tokio::test]
    async fn resize_shifts_the_split_shares() {
        let (rt, mut d, mut r, v) = setup();
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        drain_layouts(&rt);
        cmd(&mut r, &rt, &mut d, v, "resize-window", &["height", "0.1"]);
        let (_c, focused, windows) = last_layout(&rt);
        for w in &windows {
            let expect = if w.view == focused { 0.6 } else { 0.4 };
            assert!(
                (w.fh - expect).abs() < 1e-9,
                "share for {:?}: {} (want {expect})",
                w.view,
                w.fh
            );
        }
    }

    #[tokio::test]
    async fn resize_without_a_dividing_split_is_a_noop() {
        let (rt, mut d, mut r, v) = setup();
        // Sole window: nothing divides either axis.
        cmd(&mut r, &rt, &mut d, v, "resize-window", &["height", "0.1"]);
        assert!(drain_layouts(&rt).is_empty(), "a no-op must not emit");
        // A stacked split divides height only; a width resize is still a no-op.
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        drain_layouts(&rt);
        cmd(&mut r, &rt, &mut d, v, "resize-window", &["width", "0.1"]);
        assert!(drain_layouts(&rt).is_empty());
    }

    #[tokio::test]
    async fn resize_clamps_at_the_floor_share() {
        let (rt, mut d, mut r, v) = setup();
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        drain_layouts(&rt);
        cmd(&mut r, &rt, &mut d, v, "resize-window", &["height", "-1"]);
        let (_c, focused, windows) = last_layout(&rt);
        let focused_share = windows.iter().find(|w| w.view == focused).unwrap().fh;
        assert!(
            (focused_share - 0.05).abs() < 1e-9,
            "shrink clamps at the floor: {focused_share}"
        );
        // Already at the floor: a further shrink changes nothing and emits
        // nothing; growth from the floor still works.
        cmd(&mut r, &rt, &mut d, v, "resize-window", &["height", "-1"]);
        assert!(drain_layouts(&rt).is_empty());
        cmd(&mut r, &rt, &mut d, v, "resize-window", &["height", "0.15"]);
        let (_c, focused, windows) = last_layout(&rt);
        let focused_share = windows.iter().find(|w| w.view == focused).unwrap().fh;
        assert!((focused_share - 0.2).abs() < 1e-9);
    }

    #[tokio::test]
    async fn split_halves_only_the_focused_share() {
        let (rt, mut d, mut r, v) = setup();
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        // Splitting the focused half twice: the untouched sibling keeps its
        // 0.5 while the focused share halves into 0.25 + 0.25.
        let (_c, _f, windows) = last_layout(&rt);
        let mut shares: Vec<f64> = windows.iter().map(|w| w.fh).collect();
        shares.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let expect = [0.25, 0.25, 0.5];
        for (got, want) in shares.iter().zip(expect) {
            assert!((got - want).abs() < 1e-9, "shares {shares:?}");
        }
    }

    #[tokio::test]
    async fn resize_climbs_to_the_dimension_ancestor() {
        let (rt, mut d, mut r, v) = setup();
        // Stacked split, then a side-by-side split nested in the top half:
        // a height resize from the nested window must move the *outer*
        // stacked split's slot, so the whole subtree grows.
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        cmd(&mut r, &rt, &mut d, v, "vsplit", &[]);
        drain_layouts(&rt);
        cmd(&mut r, &rt, &mut d, v, "resize-window", &["height", "0.1"]);
        let (_c, _f, windows) = last_layout(&rt);
        for w in &windows {
            if (w.fw - 1.0).abs() < 1e-9 {
                assert!((w.fh - 0.4).abs() < 1e-9, "outer sibling shrinks: {}", w.fh);
            } else {
                assert!((w.fh - 0.6).abs() < 1e-9, "nested pair grows: {}", w.fh);
                assert!((w.fw - 0.5).abs() < 1e-9, "nested widths untouched");
            }
        }
    }

    #[tokio::test]
    async fn close_gives_space_back_proportionally() {
        let (rt, mut d, mut r, v) = setup();
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        drain_layouts(&rt);
        // Closing the focused 0.25 window: the 0.25/0.5 survivors renormalize
        // to 1/3 and 2/3: closing gives space back in proportion.
        cmd(&mut r, &rt, &mut d, v, "close-window", &[]);
        let (_c, _f, windows) = last_layout(&rt);
        let mut shares: Vec<f64> = windows.iter().map(|w| w.fh).collect();
        shares.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert!((shares[0] - 1.0 / 3.0).abs() < 1e-9, "shares {shares:?}");
        assert!((shares[1] - 2.0 / 3.0).abs() < 1e-9, "shares {shares:?}");
    }

    #[tokio::test]
    async fn layout_save_returns_a_plain_table() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("layout_prep", function(ctx)
                 ctx.buffer:set_file_path("/w1/a.txt")
               end)
               iota.command.define("layout_save", function(ctx)
                 SAVED = iota.window.save(ctx)
               end)"#,
        );
        cmd(&mut r, &rt, &mut d, v, "layout_prep", &[]);
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        cmd(&mut r, &rt, &mut d, v, "layout_save", &[]);
        assert_eq!(rt.eval::<String>("return SAVED.dir").unwrap(), "h");
        assert_eq!(rt.eval::<usize>("return #SAVED.children").unwrap(), 2);
        // Both leaves record the path, the focused (new, first) one also has
        // the flag, and no userdata leaks into the snapshot.
        assert_eq!(
            rt.eval::<String>("return SAVED.children[1].path").unwrap(),
            "/w1/a.txt"
        );
        assert!(
            rt.eval::<bool>("return SAVED.children[1].focused == true")
                .unwrap()
        );
        assert!(
            rt.eval::<bool>("return SAVED.children[2].focused == nil")
                .unwrap()
        );
        assert!(
            rt.eval::<bool>("return SAVED.children[1].view == nil")
                .unwrap(),
            "snapshots must not carry view handles"
        );
        assert!(
            rt.eval::<bool>("return SAVED.weights[1] == SAVED.weights[2]")
                .unwrap()
        );
    }

    #[tokio::test]
    async fn layout_restore_round_trips_shares_and_buffers() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("layout_prep", function(ctx)
                 ctx.buffer:set_file_path("/w1/a.txt")
               end)
               iota.command.define("layout_save", function(ctx)
                 SAVED = iota.window.save(ctx)
               end)
               iota.command.define("layout_restore", function(ctx)
                 UNRESOLVED = iota.window.restore(ctx, SAVED)
               end)"#,
        );
        cmd(&mut r, &rt, &mut d, v, "layout_prep", &[]);
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        cmd(&mut r, &rt, &mut d, v, "resize-window", &["height", "0.1"]);
        cmd(&mut r, &rt, &mut d, v, "layout_save", &[]);
        cmd(&mut r, &rt, &mut d, v, "close-window", &[]);
        drain_layouts(&rt);

        cmd(&mut r, &rt, &mut d, v, "layout_restore", &[]);
        let (_c, focused, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 2);
        assert_eq!(rt.eval::<usize>("return #UNRESOLVED").unwrap(), 0);
        // Shares survive the round trip; every window resolved to the pathed
        // buffer; focus is on the flagged (0.6) leaf.
        for w in &windows {
            let expect = if w.view == focused { 0.6 } else { 0.4 };
            assert!((w.fh - expect).abs() < 1e-9, "share {}", w.fh);
            assert_eq!(buffer_path(&rt, w.view).as_deref(), Some("/w1/a.txt"));
        }
    }

    #[tokio::test]
    async fn layout_restore_gives_unknown_paths_a_scratch() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("layout_restore", function(ctx)
                 UNRESOLVED = iota.window.restore(ctx, {
                   dir = "v",
                   weights = { 1, 3 },
                   children = {
                     { path = "/nope/missing.txt" },
                     { focused = true },
                   },
                 })
               end)"#,
        );
        cmd(&mut r, &rt, &mut d, v, "layout_restore", &[]);
        let (_c, focused, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 2);
        assert_eq!(
            rt.eval::<Vec<String>>("return UNRESOLVED").unwrap(),
            vec!["/nope/missing.txt".to_owned()]
        );
        for w in &windows {
            // The unresolved leaf's placeholder is a pathless scratch, with no
            // stamped path that a first save would truncate onto disk.
            assert_eq!(buffer_path(&rt, w.view), None);
            let expect = if w.view == focused { 0.75 } else { 0.25 };
            assert!((w.fw - expect).abs() < 1e-9, "share {}", w.fw);
        }
    }

    // ── Sessions (docs/workspaces_sessions.org) ──────────────────────────

    /// A temp directory holding a workspace root and a state directory, wired
    /// into the runtime the way the binary wires them: `iota.paths.state` set
    /// and the default workspace rooted at the returned `root`.
    fn session_fixture(rt: &LuaRuntime) -> (tempfile::TempDir, camino::Utf8PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let root = wire_session_dirs(rt, &base);
        (dir, root)
    }

    /// Point `rt` at the state directory and workspace root under `base`, so a
    /// second runtime over the same `base` is a restart of the first.
    fn wire_session_dirs(rt: &LuaRuntime, base: &camino::Utf8Path) -> camino::Utf8PathBuf {
        let root = base.join("proj");
        fs_err::create_dir_all(&root).unwrap();
        let globals = rt.lua().globals();
        globals.set("STATE", base.join("state").as_str()).unwrap();
        globals.set("ROOT", root.as_str()).unwrap();
        rt.exec("iota.paths.state = STATE; iota.workspace.current():set_root(ROOT)")
            .unwrap();
        root
    }

    fn session_file(rt: &LuaRuntime) -> camino::Utf8PathBuf {
        let file: String = rt
            .eval("return iota.session.file(iota.workspace.current())")
            .unwrap();
        camino::Utf8PathBuf::from(file)
    }

    /// Write a session file whose table is the Lua expression `table`
    /// (evaluated with the test's globals in scope), returning its path.
    fn write_session(rt: &LuaRuntime, table: &str) -> camino::Utf8PathBuf {
        let text: String = rt.eval(&format!("return iota.serialize({table})")).unwrap();
        let file = session_file(rt);
        fs_err::create_dir_all(file.parent().unwrap()).unwrap();
        fs_err::write(&file, text).unwrap();
        file
    }

    /// The saved session, decoded into the global `SESSION`.
    fn load_session(rt: &LuaRuntime, file: &camino::Utf8Path) {
        rt.lua()
            .globals()
            .set("SESSION_TEXT", fs_err::read_to_string(file).unwrap())
            .unwrap();
        rt.exec("SESSION = assert(iota.deserialize(SESSION_TEXT))")
            .unwrap();
    }

    /// A view's cursors as `(anchor, head)` pairs in display order, and the
    /// primary's index.
    fn cursor_set(rt: &LuaRuntime, view: ViewId) -> (Vec<(usize, usize)>, usize) {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(view).unwrap();
        let buffer = editor.buffer(view.buffer_id()).unwrap();
        let snapshot = view.snapshot(buffer);
        (
            snapshot
                .cursors
                .iter()
                .map(|c| (c.anchor, c.head))
                .collect(),
            snapshot.primary,
        )
    }

    fn pathed_buffers(rt: &LuaRuntime) -> Vec<String> {
        rt.eval(
            r#"local out = {}
               for _, b in ipairs(iota.buffers()) do
                 if b:file_path() then out[#out + 1] = b:file_path() end
               end
               return out"#,
        )
        .unwrap()
    }

    fn buffer_count(rt: &LuaRuntime) -> usize {
        rt.eval("return #iota.buffers()").unwrap()
    }

    fn view_count(rt: &LuaRuntime) -> usize {
        rt.lua()
            .app_data_ref::<Editor>()
            .unwrap()
            .view_ids()
            .count()
    }

    /// Resume parked commands one segment at a time until `done` holds,
    /// checking after each, so a test can stop a command between two of its
    /// segments.
    async fn pump_until(rt: &LuaRuntime, d: &mut Dispatcher, done: impl Fn(&LuaRuntime) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let pumped = d.pump_one(rt.lua()).unwrap();
            if let Some(pumped) = &pumped {
                assert!(pumped.error.is_none(), "{:?}", pumped.error);
            }
            if done(rt) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the condition never held"
            );
            if pumped.is_none() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    }

    const CARET_AT: &str = r#"iota.command.define("caret_at", function(ctx)
         local at = tonumber(ctx.args[1])
         ctx.view:set_selections({ { anchor = at, head = at } })
       end)"#;

    const QUIT_HOOK: &str = r#"iota.command.define("quit_hook", function(ctx)
         iota.hook.run("before-quit", { kind = "quit", client = ctx.client })
       end)"#;

    #[tokio::test]
    async fn session_save_and_restore_round_trips_two_windows_and_multicursor_sets() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        runtime_define(
            &rt,
            r#"iota.command.define("two_cursors", function(ctx)
                 ctx.view:set_selections({ { anchor = 0, head = 0 }, { anchor = 6, head = 10 } }, 2)
               end)
               iota.command.define("one_cursor", function(ctx)
                 ctx.view:set_selections({ { anchor = 17, head = 17 } })
               end)"#,
        );
        let file = root.join("a.txt");
        edit(
            &mut r,
            &rt,
            &mut d,
            v,
            file.as_str(),
            "alpha beta gamma\nsecond line\n",
        )
        .await;
        cmd(&mut r, &rt, &mut d, v, "one_cursor", &[]);
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        let (_c, split, _w) = last_layout(&rt);
        cmd(&mut r, &rt, &mut d, split, "two_cursors", &[]);
        cmd(&mut r, &rt, &mut d, split, "session-save", &[]);
        drive_io(&rt, &mut d).await;

        let saved = session_file(&rt);
        let key: String = rt
            .eval("return iota.paths.key(iota.io.canonical(ROOT) or ROOT)")
            .unwrap();
        assert_eq!(saved.file_name().unwrap(), format!("proj-{key}.lua"));
        assert_eq!(saved.parent().unwrap().file_name(), Some("sessions"));
        rt.lua().globals().set("FILE", file.as_str()).unwrap();
        load_session(&rt, &saved);
        rt.exec(
            r#"
            assert(SESSION.version == 1)
            assert(math.type(SESSION.saved) == "integer")
            assert(SESSION.root == ROOT)
            assert(#SESSION.buffers == 1 and SESSION.buffers[1].path == FILE)
            local layout = SESSION.layout
            assert(layout.dir == "h" and #layout.children == 2)
            assert(layout.children[1].focused == true and layout.children[1].path == FILE)
            assert(#layout.children[1].cursors == 2 and layout.children[1].cursors[2].primary == true)
            assert(layout.children[2].cursors[1].head == 17)
            "#,
        )
        .unwrap();

        // Start over: no file open, the windows fallen back to a scratch.
        cmd(&mut r, &rt, &mut d, split, "kill-buffer", &["!"]);
        assert!(pathed_buffers(&rt).is_empty());
        let (_c, now, _w) = last_layout(&rt);
        cmd(&mut r, &rt, &mut d, now, "session-restore", &[]);
        drive_io(&rt, &mut d).await;

        let (seen, layout) = statuses_and_layout(&rt);
        let (_c, focused, windows) = layout.unwrap();
        assert!(
            seen.iter().any(|s| s == "restored 1 buffers (0 missing)"),
            "{seen:?}"
        );
        assert_eq!(windows.len(), 2);
        assert_eq!(focused, windows[0].view);
        assert_eq!(cursor_set(&rt, windows[0].view), (vec![(0, 0), (6, 10)], 1));
        assert_eq!(cursor_set(&rt, windows[1].view), (vec![(17, 17)], 0));
        for w in &windows {
            assert_eq!(buffer_path(&rt, w.view).as_deref(), Some(file.as_str()));
        }
        assert_eq!(pathed_buffers(&rt), vec![file.to_string()]);
    }

    #[tokio::test]
    async fn session_restore_skips_when_a_pathed_buffer_is_already_open() {
        // A live daemon or a second client: the workspace has a file open, so
        // the saved layout is not applied over it and only the argument opens.
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        let open = root.join("open.txt");
        let other = root.join("other.txt");
        let wanted = root.join("wanted.txt");
        fs_err::write(&other, "other\n").unwrap();
        fs_err::write(&wanted, "wanted\n").unwrap();
        edit(&mut r, &rt, &mut d, v, open.as_str(), "open\n").await;
        rt.lua().globals().set("OTHER", other.as_str()).unwrap();
        write_session(
            &rt,
            r#"{ version = 1, root = ROOT, buffers = { { path = OTHER } },
                 layout = { dir = "v", weights = { 1, 1 },
                            children = { { path = OTHER, focused = true }, { path = OTHER } } } }"#,
        );
        drain_layouts(&rt);

        cmd(
            &mut r,
            &rt,
            &mut d,
            v,
            "session-restore",
            &[wanted.as_str()],
        );
        drive_io(&rt, &mut d).await;

        let paths = pathed_buffers(&rt);
        assert_eq!(paths, vec![open.to_string(), wanted.to_string()]);
        let (_c, _focused, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 1, "the saved split was not applied");
    }

    #[tokio::test]
    async fn session_restore_without_a_session_file_falls_through_to_edit() {
        // The first run: no session file yet. The command still opens the
        // file, and a missing session produces no message.
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        let file = root.join("first.txt");
        fs_err::write(&file, "first\n").unwrap();
        ui_effects(&rt);

        cmd(&mut r, &rt, &mut d, v, "session-restore", &[file.as_str()]);
        drive_io(&rt, &mut d).await;

        assert_eq!(buffer_path(&rt, v).as_deref(), Some(file.as_str()));
        let effects = ui_effects(&rt);
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Message(_))),
            "{effects:?}"
        );
    }

    #[tokio::test]
    async fn session_restore_without_a_state_directory_only_opens_the_file() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("plain.txt").to_str().unwrap().to_owned();
        fs_err::write(&file, "plain\n").unwrap();
        rt.exec("assert(iota.paths.state == nil)").unwrap();

        cmd(&mut r, &rt, &mut d, v, "session-restore", &[file.as_str()]);
        drive_io(&rt, &mut d).await;

        assert_eq!(buffer_path(&rt, v).as_deref(), Some(file.as_str()));
        rt.exec(
            r#"
            local text, err = iota.session.save(nil)
            assert(text == nil and err.code == "unavailable")
            assert(iota.session.file(iota.workspace.current()) == nil)
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn session_restore_reports_missing_paths() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        let kept = root.join("kept.txt");
        let gone = root.join("gone.txt");
        fs_err::write(&kept, "kept\n").unwrap();
        rt.lua().globals().set("KEPT", kept.as_str()).unwrap();
        rt.lua().globals().set("GONE", gone.as_str()).unwrap();
        let file = write_session(
            &rt,
            r#"{ version = 1, root = ROOT,
                 buffers = { { path = KEPT }, { path = GONE } },
                 layout = { dir = "v", weights = { 1, 1 },
                            children = { { path = KEPT, focused = true }, { path = GONE } } } }"#,
        );
        let before = fs_err::read(&file).unwrap();
        drain_layouts(&rt);

        cmd(&mut r, &rt, &mut d, v, "session-restore", &[]);
        drive_io(&rt, &mut d).await;

        let (seen, layout) = statuses_and_layout(&rt);
        assert!(
            seen.iter().any(|s| s == "restored 1 buffers (1 missing)"),
            "{seen:?}"
        );
        let (_c, _focused, windows) = layout.unwrap();
        assert_eq!(windows.len(), 1, "the layout collapses to what resolved");
        assert_eq!(
            buffer_path(&rt, windows[0].view).as_deref(),
            Some(kept.as_str())
        );
        assert_eq!(pathed_buffers(&rt), vec![kept.to_string()]);
        assert!(!gone.exists(), "a missing file is skipped, not created");
        assert_eq!(
            fs_err::read(&file).unwrap(),
            before,
            "the file is left as it was"
        );
    }

    /// A session with nothing left to open still loads its positions and
    /// history, so the next save does not drop them.
    #[tokio::test]
    async fn a_restore_with_every_file_missing_keeps_positions_and_history() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        let gone = root.join("gone.txt");
        let elsewhere = root.join("elsewhere.txt");
        rt.lua().globals().set("GONE", gone.as_str()).unwrap();
        rt.lua()
            .globals()
            .set("ELSEWHERE", elsewhere.as_str())
            .unwrap();
        write_session(
            &rt,
            r#"{ version = 1, root = ROOT,
                 buffers = { { path = GONE } },
                 layout = { path = GONE, focused = true },
                 positions = { { path = ELSEWHERE, at = 1,
                                 cursors = { { anchor = 7, head = 7, primary = true } } } },
                 history = { command = { "w" }, search = { "needle" } } }"#,
        );
        ui_effects(&rt);

        cmd(&mut r, &rt, &mut d, v, "session-restore", &[]);
        drive_io(&rt, &mut d).await;

        assert!(
            rt.eval::<bool>(
                r#"local rows = iota.session.positions.lookup(ELSEWHERE)
                   return rows ~= nil and rows[1].head == 7"#
            )
            .unwrap(),
            "the position of a file closed before the save survives"
        );
        assert_eq!(
            rt.eval::<Vec<String>>(r#"return iota.history.entries("search")"#)
                .unwrap(),
            vec!["needle".to_owned()]
        );
        assert_eq!(
            rt.eval::<Vec<String>>(r#"return iota.history.entries("command")"#)
                .unwrap(),
            vec!["w".to_owned()]
        );
    }

    #[tokio::test]
    async fn session_restore_reports_an_unreadable_or_newer_file_and_leaves_it() {
        for (text, fragment) in [
            ("this is not lua (", "unreadable"),
            ("return { version = 2 }\n", "newer iota"),
        ] {
            let (rt, mut d, mut r, v) = setup();
            let (_dir, root) = session_fixture(&rt);
            let file = root.join("f.txt");
            fs_err::write(&file, "f\n").unwrap();
            let session = session_file(&rt);
            fs_err::create_dir_all(session.parent().unwrap()).unwrap();
            fs_err::write(&session, text).unwrap();
            ui_effects(&rt);

            cmd(&mut r, &rt, &mut d, v, "session-restore", &[file.as_str()]);
            drive_io(&rt, &mut d).await;

            let messages: Vec<String> = ui_effects(&rt)
                .into_iter()
                .filter_map(|e| match e {
                    ui::UiEffect::Message(text) => Some(text),
                    _ => None,
                })
                .collect();
            assert_eq!(messages.len(), 1, "{messages:?}");
            assert!(messages[0].contains(fragment), "{messages:?}");
            assert_eq!(fs_err::read_to_string(&session).unwrap(), text);
            assert_eq!(buffer_path(&rt, v).as_deref(), Some(file.as_str()));
        }
    }

    #[tokio::test]
    async fn session_restore_prompt_setting_asks_before_restoring() {
        for (answer, restored) in [("n", false), ("y", true)] {
            let (rt, mut d, mut r, v) = setup();
            let (_dir, root) = session_fixture(&rt);
            let kept = root.join("kept.txt");
            fs_err::write(&kept, "kept\n").unwrap();
            rt.lua().globals().set("KEPT", kept.as_str()).unwrap();
            write_session(
                &rt,
                r#"{ version = 1, root = ROOT, buffers = { { path = KEPT } },
                     layout = { path = KEPT, focused = true } }"#,
            );
            rt.exec(r#"iota.settings.set("session.restore", "prompt")"#)
                .unwrap();

            cmd(&mut r, &rt, &mut d, v, "session-restore", &[]);
            // The read parks first; the prompt follows on the resumed segment.
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let id = loop {
                d.pump(rt.lua()).unwrap();
                let asked = client_requests(&rt).into_iter().find_map(|e| match e {
                    crate::client_request::ClientRequestEffect::Prompt {
                        message, command, ..
                    } if message == "Restore session? (y/n) " => Some(command),
                    _ => None,
                });
                if let Some(id) = asked {
                    break id;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "the prompt never came"
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
            };
            d.resolve(id, Some(answer.to_owned()));
            drive_io(&rt, &mut d).await;

            assert_eq!(pathed_buffers(&rt).is_empty(), !restored, "answer {answer}");
        }
    }

    #[tokio::test]
    async fn session_restore_opens_the_file_argument_after_restoring() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        fs_err::write(&a, "a\n").unwrap();
        fs_err::write(&b, "b\n").unwrap();
        rt.lua().globals().set("A", a.as_str()).unwrap();
        write_session(
            &rt,
            r#"{ version = 1, root = ROOT, buffers = { { path = A } },
                 layout = { path = A, focused = true } }"#,
        );
        drain_layouts(&rt);

        cmd(&mut r, &rt, &mut d, v, "session-restore", &[b.as_str()]);
        drive_io(&rt, &mut d).await;

        let (_c, focused, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 1);
        assert_eq!(buffer_path(&rt, focused).as_deref(), Some(b.as_str()));
        assert_eq!(pathed_buffers(&rt), vec![a.to_string(), b.to_string()]);
    }

    #[tokio::test]
    async fn session_keeps_the_cursors_of_a_buffer_no_window_shows() {
        let (rt, mut d, mut r, v) = setup();
        let (dir, root) = session_fixture(&rt);
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        runtime_define(
            &rt,
            r#"iota.command.define("two_cursors", function(ctx)
                 ctx.view:set_selections({ { anchor = 2, head = 2 }, { anchor = 5, head = 7 } }, 2)
               end)"#,
        );
        edit(&mut r, &rt, &mut d, v, a.as_str(), "alpha beta gamma\n").await;
        cmd(&mut r, &rt, &mut d, v, "two_cursors", &[]);
        edit(&mut r, &rt, &mut d, v, b.as_str(), "bravo\n").await;
        let (_c, on_b, _w) = last_layout(&rt);
        cmd(&mut r, &rt, &mut d, on_b, "session-save", &[]);
        drive_io(&rt, &mut d).await;
        load_session(&rt, &session_file(&rt));
        rt.exec(
            r#"
            assert(#SESSION.buffers == 2)
            local cursors = SESSION.buffers[1].cursors
            assert(#cursors == 2 and cursors[2].head == 7 and cursors[2].primary == true)
            assert(SESSION.layout.path == SESSION.buffers[2].path, "only the second is shown")
            "#,
        )
        .unwrap();

        // A restart: a new runtime over the same directories.
        let (rt2, mut d2, mut r2, v2) = setup();
        let base = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        wire_session_dirs(&rt2, &base);
        cmd(&mut r2, &rt2, &mut d2, v2, "session-restore", &[]);
        drive_io(&rt2, &mut d2).await;
        let (_c, restored_b, _w) = last_layout(&rt2);
        assert_eq!(buffer_path(&rt2, restored_b).as_deref(), Some(b.as_str()));

        cmd(&mut r2, &rt2, &mut d2, restored_b, "buffer", &[a.as_str()]);
        let (_c, restored_a, _w) = last_layout(&rt2);
        assert_eq!(buffer_path(&rt2, restored_a).as_deref(), Some(a.as_str()));
        assert_eq!(cursor_set(&rt2, restored_a), (vec![(2, 2), (5, 7)], 1));
    }

    #[tokio::test]
    async fn positions_restore_on_buffer_switch_and_on_reopen() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt").to_str().unwrap().to_owned();
        let b = dir.path().join("b.txt").to_str().unwrap().to_owned();
        runtime_define(
            &rt,
            r#"iota.command.define("two_cursors", function(ctx)
                 ctx.view:set_selections({ { anchor = 2, head = 2 }, { anchor = 5, head = 7 } }, 2)
               end)"#,
        );
        edit(&mut r, &rt, &mut d, v, &a, "alpha beta gamma\n").await;
        cmd(&mut r, &rt, &mut d, v, "two_cursors", &[]);
        edit(&mut r, &rt, &mut d, v, &b, "bravo\n").await;
        let (_c, on_b, _w) = last_layout(&rt);
        assert_eq!(buffer_path(&rt, on_b).as_deref(), Some(b.as_str()));
        assert_eq!(cursor_set(&rt, on_b), (vec![(0, 0)], 0));

        // Switching back restores the whole set the window left.
        cmd(&mut r, &rt, &mut d, on_b, "buffer", &["1"]);
        let (_c, on_a, _w) = last_layout(&rt);
        assert_eq!(buffer_path(&rt, on_a).as_deref(), Some(a.as_str()));
        assert_eq!(cursor_set(&rt, on_a), (vec![(2, 2), (5, 7)], 1));

        // Closing the buffer keeps its cursors by path; opening the file again
        // starts from them, though `edit` puts a fresh load's caret at the top.
        cmd(&mut r, &rt, &mut d, on_a, "kill-buffer", &[]);
        let (_c, after_kill, _w) = last_layout(&rt);
        assert_eq!(buffer_path(&rt, after_kill).as_deref(), Some(b.as_str()));
        rt.lua().globals().set("A", a.as_str()).unwrap();
        rt.exec("assert(iota.session.positions.lookup(A) ~= nil)")
            .unwrap();
        edit(&mut r, &rt, &mut d, after_kill, &a, "alpha beta gamma\n").await;
        let (_c, reopened, _w) = last_layout(&rt);
        assert_eq!(buffer_path(&rt, reopened).as_deref(), Some(a.as_str()));
        assert_eq!(cursor_set(&rt, reopened), (vec![(2, 2), (5, 7)], 1));
    }

    #[tokio::test]
    async fn history_rings_round_trip_through_the_session() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        let file = root.join("a.txt");
        edit(&mut r, &rt, &mut d, v, file.as_str(), "a\n").await;
        rt.exec(
            r#"
            iota.history.ring("command"):push("w")
            iota.history.ring("command"):push("e a.txt")
            iota.history.ring("search"):push("gamma")
            local copy = iota.history.entries("command")
            copy[1] = "clobbered"
            assert(iota.history.entries("command")[1] == "w", "entries is a copy")
            "#,
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "session-save", &[]);
        drive_io(&rt, &mut d).await;

        // `replace` keeps only non-empty strings.
        rt.exec(
            r#"
            iota.history.replace("command", {})
            iota.history.replace("search", { 7, "" })
            assert(#iota.history.entries("command") == 0 and #iota.history.entries("search") == 0)
            "#,
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "kill-buffer", &["!"]);
        let (_c, now, _w) = last_layout(&rt);
        cmd(&mut r, &rt, &mut d, now, "session-restore", &[]);
        drive_io(&rt, &mut d).await;

        rt.exec(
            r#"
            local command = iota.history.entries("command")
            assert(#command == 2 and command[1] == "w" and command[2] == "e a.txt")
            local search = iota.history.entries("search")
            assert(#search == 1 and search[1] == "gamma")
            assert(iota.history.ring("command"):prev() == "e a.txt")
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn layout_save_with_cursors_clamps_and_snaps_stale_offsets() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt").to_str().unwrap().to_owned();
        runtime_define(
            &rt,
            r#"iota.command.define("layout_prep", function(ctx)
                 ctx.view:set_selections({ { anchor = 2, head = 2 }, { anchor = 11, head = 11 } }, 2)
               end)
               iota.command.define("layout_save", function(ctx)
                 PLAIN = iota.window.save(ctx)
                 SAVED = iota.window.save(ctx, { cursors = true })
               end)
               iota.command.define("layout_restore", function(ctx)
                 iota.window.restore(ctx, SAVED)
               end)"#,
        );
        edit(&mut r, &rt, &mut d, v, &file, "hello world\n").await;
        cmd(&mut r, &rt, &mut d, v, "layout_prep", &[]);
        cmd(&mut r, &rt, &mut d, v, "layout_save", &[]);
        rt.exec(
            r#"
            assert(PLAIN.cursors == nil, "the plain shape is unchanged")
            assert(#SAVED.cursors == 2)
            assert(SAVED.cursors[1].anchor == 2 and SAVED.cursors[1].primary == nil)
            assert(SAVED.cursors[2].head == 11 and SAVED.cursors[2].primary == true)
            "#,
        )
        .unwrap();

        // The file changes underneath: shorter, and with a two-byte character
        // across offset 2. Neither stale offset may raise.
        reload(&mut r, &rt, &mut d, v, &file, "h\u{e9}!\n").await;
        cmd(&mut r, &rt, &mut d, v, "layout_restore", &[]);
        let (_c, focused, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 1);
        assert_eq!(cursor_set(&rt, focused), (vec![(1, 1), (5, 5)], 1));
    }

    #[tokio::test]
    async fn client_detach_prunes_the_tree_and_writes_the_session() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        let file = root.join("a.txt");
        edit(&mut r, &rt, &mut d, v, file.as_str(), "a\n").await;
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        let (_c, split, _w) = last_layout(&rt);
        runtime_define(
            &rt,
            r#"iota.command.define("detach", function(ctx)
                 iota.hook.run("client-detach", { client = ctx.client })
               end)"#,
        );
        assert!(!session_file(&rt).exists());

        cmd(&mut r, &rt, &mut d, split, "detach", &[]);
        d.drain_spawns(rt.lua());
        drive_io(&rt, &mut d).await;

        let saved = session_file(&rt);
        assert!(saved.exists());
        load_session(&rt, &saved);
        rt.exec(
            r#"
            assert(SESSION.layout.dir == "h" and #SESSION.layout.children == 2,
              "the tree is read before it is dropped")
            assert(iota.window.layout_client(nil) == nil, "and dropped")
            assert(not iota.session.is_dirty())
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn a_parked_session_write_does_not_hold_later_client_detach_handlers() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        let file = root.join("a.txt");
        edit(&mut r, &rt, &mut d, v, file.as_str(), "a\n").await;
        runtime_define(
            &rt,
            r#"iota.hook.add("client-detach", function() LATER_RAN = true end,
                 { id = "test.later-detach", after = { "session.client-detach" } })
               iota.command.define("detach", function(ctx)
                 iota.hook.run("client-detach", { client = ctx.client })
               end)"#,
        );

        cmd(&mut r, &rt, &mut d, v, "detach", &[]);

        assert!(
            rt.eval::<bool>("return LATER_RAN == true").unwrap(),
            "the later handler ran in the detaching segment"
        );
        assert_eq!(d.parked_count(), 0, "the write is queued, not awaited");
        d.drain_spawns(rt.lua());
        assert_eq!(d.parked_count(), 1, "and in flight once the queue drains");
        drive_io(&rt, &mut d).await;
        assert!(session_file(&rt).exists());
    }

    #[tokio::test]
    async fn a_departed_clients_commands_cannot_rebuild_its_tree() {
        let (rt, mut d, mut r, v) = setup();
        cmd(&mut r, &rt, &mut d, v, "split", &[]);
        assert!(
            r.feed_command(rt.lua(), &mut d, 7, v, "split", &[])
                .unwrap()
        );
        drain_layouts(&rt);
        rt.exec("iota.window.__forget_client(0)").unwrap();
        rt.exec(
            r#"
            assert(iota.window.is_departed(0) and not iota.window.is_departed(7))
            assert(iota.window.layout_client(nil) == 7)
            "#,
        )
        .unwrap();

        let views = view_count(&rt);
        let err = r
            .feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "split", &[])
            .unwrap_err();

        assert!(err.to_string().contains("client 0 has departed"), "{err}");
        assert_eq!(view_count(&rt), views, "no view was opened");
        assert!(drain_layouts(&rt).is_empty());
        rt.exec("assert(iota.window.layout_client(nil) == 7, 'the tree did not come back')")
            .unwrap();
    }

    #[tokio::test]
    async fn a_restore_parked_across_its_clients_departure_applies_nothing() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        let file = root.join("a.txt");
        fs_err::write(&file, "a\n").unwrap();
        rt.lua().globals().set("FILE", file.as_str()).unwrap();
        write_session(
            &rt,
            r#"{ version = 1, root = ROOT, buffers = { { path = FILE } },
                 layout = { path = FILE, focused = true } }"#,
        );
        drain_layouts(&rt);
        let (buffers, views) = (buffer_count(&rt), view_count(&rt));

        cmd(&mut r, &rt, &mut d, v, "session-restore", &[]);
        pump_until(&rt, &mut d, |rt| buffer_count(rt) == buffers + 1).await;
        rt.exec("iota.window.__forget_client(0)").unwrap();
        drive_io(&rt, &mut d).await;

        assert!(pathed_buffers(&rt).is_empty(), "what it loaded is closed");
        assert_eq!(buffer_count(&rt), buffers);
        assert_eq!(view_count(&rt), views, "and it opened no view");
        assert!(drain_layouts(&rt).is_empty(), "no layout was applied");
    }

    #[tokio::test]
    async fn before_quit_saves_the_session() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        runtime_define(
            &rt,
            r#"iota.command.define("quit_hook", function(ctx)
                 iota.hook.run("before-quit", { kind = "quit", client = ctx.client })
               end)"#,
        );

        // A session nothing has touched does not overwrite the saved one.
        rt.exec("assert(not iota.session.is_dirty())").unwrap();
        cmd(&mut r, &rt, &mut d, v, "quit_hook", &[]);
        drive_io(&rt, &mut d).await;
        assert!(!session_file(&rt).exists());

        let file = root.join("a.txt");
        edit(&mut r, &rt, &mut d, v, file.as_str(), "a\n").await;
        cmd(&mut r, &rt, &mut d, v, "quit_hook", &[]);
        drive_io(&rt, &mut d).await;

        let saved = session_file(&rt);
        assert!(saved.exists());
        load_session(&rt, &saved);
        rt.exec(
            r#"
            assert(SESSION.root == ROOT and #SESSION.buffers == 1)
            assert(not iota.session.is_dirty())
            "#,
        )
        .unwrap();
    }

    /// Type `name` at cua's command line and submit it.
    async fn mx(r: &mut InputRouter, rt: &LuaRuntime, d: &mut Dispatcher, v: ViewId, name: &str) {
        key(r, rt, d, v, "M-x");
        for c in name.chars() {
            key(r, rt, d, v, &c.to_string());
        }
        key(r, rt, d, v, "<cr>");
        drive_io(rt, d).await;
    }

    /// Open a file in the default workspace, switch to another project, save
    /// that one's session if `save_other`, let the journal timer fire if
    /// `tick`, and quit with C-q. Returns whether the default workspace's
    /// session file was written at all.
    async fn quit_after_visiting_another_workspace(save_other: bool, tick: bool) -> bool {
        let (rt, mut d, mut r, v) = setup_cua();
        let (dir, root) = session_fixture(&rt);
        let base = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let other = base.join("other");
        fs_err::create_dir_all(other.join(".git")).unwrap();
        let file = root.join("a.txt");
        edit(&mut r, &rt, &mut d, v, file.as_str(), "a\n").await;
        drain_layouts(&rt);
        cmd(&mut r, &rt, &mut d, v, "workspace-open", &[other.as_str()]);
        drive_io(&rt, &mut d).await;
        let (_c, on_other, _w) = last_layout(&rt);
        if save_other {
            mx(&mut r, &rt, &mut d, on_other, "session-save").await;
            // Positive control: the other workspace's file was written.
            let other_file: String = rt
                .eval("return iota.session.file(iota.workspace.list()[2])")
                .unwrap();
            assert!(camino::Utf8Path::new(&other_file).exists(), "{other_file}");
        }
        assert!(!session_file(&rt).exists(), "nothing saved the default yet");
        if tick {
            rt.exec(r#"iota.hook.run("journal-tick", {})"#).unwrap();
            d.drain_spawns(rt.lua());
            drive_io(&rt, &mut d).await;
        }
        key(&mut r, &rt, &mut d, on_other, "C-q");
        drive_io(&rt, &mut d).await;
        assert!(
            ui_effects(&rt)
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Quit)),
            "C-q did quit"
        );
        session_file(&rt).exists()
    }

    #[tokio::test]
    async fn quit_saves_the_default_session_after_another_was_saved() {
        assert!(
            quit_after_visiting_another_workspace(false, false).await,
            "control: without the other save, quit writes the default session"
        );
        assert!(
            quit_after_visiting_another_workspace(true, false).await,
            "quit after session-save in another workspace wrote no default session"
        );
    }

    /// The journal timer firing after the other save does not rescue it.
    #[tokio::test]
    async fn the_timer_saves_the_default_session_after_another_was_saved() {
        assert!(
            quit_after_visiting_another_workspace(false, true).await,
            "control: the tick writes the default session"
        );
        assert!(
            quit_after_visiting_another_workspace(true, true).await,
            "neither the tick nor quit wrote the default session"
        );
    }

    /// With `other`'s session saved by an earlier run, open its file from the
    /// default workspace (by a relative path if `relative`) and `workspace-open`
    /// it. Returns the text of the focused window.
    async fn restore_beside_an_open_file(relative: bool) -> String {
        let (rt, mut d, mut r, v) = setup_cua();
        let (dir, _root) = session_fixture(&rt);
        let base =
            camino::Utf8PathBuf::from_path_buf(fs_err::canonicalize(dir.path()).unwrap()).unwrap();
        let other = base.join("other");
        fs_err::create_dir_all(other.join(".git")).unwrap();
        let file = other.join("f.txt");
        cmd(&mut r, &rt, &mut d, v, "workspace-open", &[other.as_str()]);
        drive_io(&rt, &mut d).await;
        let (_c, on_other, _w) = last_layout(&rt);
        edit(&mut r, &rt, &mut d, on_other, file.as_str(), "the file\n").await;
        cmd(&mut r, &rt, &mut d, on_other, "session-save", &[]);
        drive_io(&rt, &mut d).await;

        let (rt, mut d, mut r, v) = setup_cua();
        wire_session_dirs(&rt, &base);
        let spelled = if relative {
            let cwd = std::env::current_dir().unwrap();
            let up = "../".repeat(cwd.components().count() - 1);
            format!("{up}{}", file.as_str().trim_start_matches('/'))
        } else {
            file.to_string()
        };
        cmd(&mut r, &rt, &mut d, v, "edit", &[&spelled]);
        drive_io(&rt, &mut d).await;
        assert_eq!(view_text(&rt, v), "the file\n", "control: opened");
        drain_layouts(&rt);
        cmd(&mut r, &rt, &mut d, v, "workspace-open", &[other.as_str()]);
        drive_io(&rt, &mut d).await;
        let (seen, layout) = statuses_and_layout(&rt);
        let opened = format!("opened other: {other} (1 buffer)");
        assert!(seen.contains(&opened), "control: {seen:?}");
        view_text(&rt, layout.unwrap().1)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_restore_finds_a_buffer_open_under_a_relative_path() {
        assert_eq!(restore_beside_an_open_file(true).await, "the file\n");
    }

    /// The window is on another project when iota quits, so the default
    /// workspace's session records what it last showed.
    #[tokio::test]
    async fn quitting_from_another_workspace_keeps_the_defaults_own_layout() {
        let (rt, mut d, mut r, v) = setup_cua();
        let (dir, root) = session_fixture(&rt);
        let base = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let other = base.join("other");
        fs_err::create_dir_all(other.join(".git")).unwrap();
        let file = root.join("a.txt");
        edit(&mut r, &rt, &mut d, v, file.as_str(), "a\n").await;
        drain_layouts(&rt);
        cmd(&mut r, &rt, &mut d, v, "workspace-open", &[other.as_str()]);
        drive_io(&rt, &mut d).await;
        let (_c, on_other, _w) = last_layout(&rt);
        key(&mut r, &rt, &mut d, on_other, "C-q");
        drive_io(&rt, &mut d).await;
        assert!(session_file(&rt).exists(), "control: quit saved");

        let (rt, mut d, mut r, v) = setup_cua();
        wire_session_dirs(&rt, &base);
        cmd(&mut r, &rt, &mut d, v, "session-restore", &[]);
        drive_io(&rt, &mut d).await;
        let (seen, layout) = statuses_and_layout(&rt);
        assert!(
            seen.iter().any(|s| s == "restored 1 buffers (0 missing)"),
            "control: {seen:?}"
        );
        assert_eq!(view_text(&rt, layout.unwrap().1), "a\n");
    }

    /// `edit` by another path of an open file, through a symlinked directory or
    /// a symlink to the file, shows the buffer that has it.
    #[cfg(unix)]
    #[tokio::test]
    async fn edit_through_a_symlink_switches_to_the_open_buffer() {
        let (rt, mut d, mut r, v) = setup_cua();
        crate::io_effects::install(rt.lua()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        fs_err::create_dir(root.join("real")).unwrap();
        fs_err::os::unix::fs::symlink("real", root.join("alias")).unwrap();
        fs_err::os::unix::fs::symlink("x.txt", root.join("real/ln.txt")).unwrap();
        fs_err::write(root.join("real/y.txt"), "y\n").unwrap();
        edit(
            &mut r,
            &rt,
            &mut d,
            v,
            root.join("real/x.txt").as_str(),
            "x\n",
        )
        .await;
        let count = "return #iota.buffers()";
        let before: usize = rt.eval(count).unwrap();
        for path in ["alias/x.txt", "real/ln.txt"] {
            cmd(&mut r, &rt, &mut d, v, "edit", &[root.join(path).as_str()]);
            drive_io(&rt, &mut d).await;
            assert_eq!(rt.eval::<usize>(count).unwrap(), before, "{path}");
        }
        cmd(
            &mut r,
            &rt,
            &mut d,
            v,
            "edit",
            &[root.join("alias/y.txt").as_str()],
        );
        drive_io(&rt, &mut d).await;
        assert_eq!(rt.eval::<usize>(count).unwrap(), before + 1, "another file");
    }

    #[tokio::test]
    async fn session_end_save_writes_a_caret_only_change() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        runtime_define(&rt, CARET_AT);
        runtime_define(&rt, QUIT_HOOK);
        let file = root.join("a.txt");
        edit(&mut r, &rt, &mut d, v, file.as_str(), &"x".repeat(200)).await;
        cmd(&mut r, &rt, &mut d, v, "caret_at", &["30"]);
        cmd(&mut r, &rt, &mut d, v, "session-save", &[]);
        drive_io(&rt, &mut d).await;

        cmd(&mut r, &rt, &mut d, v, "caret_at", &["100"]);
        rt.exec(
            "assert(not iota.session.is_dirty(), 'a caret move does not mark the session dirty')",
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "quit_hook", &[]);
        drive_io(&rt, &mut d).await;

        load_session(&rt, &session_file(&rt));
        rt.exec(
            r#"
            assert(SESSION.layout.cursors[1].head == 100, SESSION.layout.cursors[1].head)
            assert(SESSION.buffers[1].cursors[1].head == 100)
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn session_end_save_skips_an_unchanged_state() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        runtime_define(&rt, CARET_AT);
        runtime_define(&rt, QUIT_HOOK);
        let file = root.join("a.txt");
        edit(&mut r, &rt, &mut d, v, file.as_str(), &"x".repeat(200)).await;
        rt.exec(
            r#"WRITES = 0
               local write = iota.fs.write
               iota.fs.write = function(...)
                 WRITES = WRITES + 1
                 return write(...)
               end"#,
        )
        .unwrap();

        for _ in 0..2 {
            cmd(&mut r, &rt, &mut d, v, "quit_hook", &[]);
            drive_io(&rt, &mut d).await;
        }
        assert_eq!(rt.eval::<i64>("return WRITES").unwrap(), 1);

        cmd(&mut r, &rt, &mut d, v, "caret_at", &["1"]);
        cmd(&mut r, &rt, &mut d, v, "quit_hook", &[]);
        drive_io(&rt, &mut d).await;
        assert_eq!(rt.eval::<i64>("return WRITES").unwrap(), 2);
    }

    /// `a` opened, moved to offset five, switched away from and killed, so the
    /// only trace of its caret is the position store. Returns the view left
    /// showing `b`.
    async fn leave_a_file_at_offset_five(
        r: &mut InputRouter,
        rt: &LuaRuntime,
        d: &mut Dispatcher,
        v: ViewId,
        a: &str,
        b: &str,
    ) -> ViewId {
        runtime_define(rt, CARET_AT);
        edit(r, rt, d, v, a, "0123456789abcdef\n").await;
        cmd(r, rt, d, v, "caret_at", &["5"]);
        edit(r, rt, d, v, b, "bravo\n").await;
        let (_c, on_b, _w) = last_layout(rt);
        cmd(r, rt, d, on_b, "buffer", &["1"]);
        let (_c, on_a, _w) = last_layout(rt);
        cmd(r, rt, d, on_a, "kill-buffer", &[]);
        let (_c, left, _w) = last_layout(rt);
        left
    }

    #[tokio::test]
    async fn a_jump_into_a_closed_file_keeps_the_jump_target() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt").to_str().unwrap().to_owned();
        let b = dir.path().join("b.txt").to_str().unwrap().to_owned();
        // What a project-search or LSP jump does: open, place the caret, then
        // announce the load.
        runtime_define(
            &rt,
            r#"iota.command.define("jump_into", function(ctx)
                 local dest, _, kind = iota.buffer.open(ctx, ctx.args[1])
                 local buffer = dest:buffer()
                 buffer:sync()
                 local at = tonumber(ctx.args[2])
                 dest:set_selections({ { anchor = at, head = at } })
                 if kind == "loaded" then
                   iota.hook.run("buffer-open", { view = dest, buffer = buffer, path = ctx.args[1] })
                 end
               end)"#,
        );
        let left = leave_a_file_at_offset_five(&mut r, &rt, &mut d, v, &a, &b).await;
        rt.lua().globals().set("A", a.as_str()).unwrap();
        rt.exec("assert(iota.session.positions.lookup(A) ~= nil)")
            .unwrap();

        cmd(&mut r, &rt, &mut d, left, "jump_into", &[a.as_str(), "9"]);
        drive_io(&rt, &mut d).await;

        let (_c, jumped, _w) = last_layout(&rt);
        assert_eq!(buffer_path(&rt, jumped).as_deref(), Some(a.as_str()));
        assert_eq!(cursor_set(&rt, jumped), (vec![(9, 9)], 0));
    }

    #[tokio::test]
    async fn edit_of_a_killed_file_restores_its_recorded_position() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.txt").to_str().unwrap().to_owned();
        let b = dir.path().join("b.txt").to_str().unwrap().to_owned();
        let left = leave_a_file_at_offset_five(&mut r, &rt, &mut d, v, &a, &b).await;

        edit(&mut r, &rt, &mut d, left, &a, "0123456789abcdef\n").await;

        let (_c, reopened, _w) = last_layout(&rt);
        assert_eq!(buffer_path(&rt, reopened).as_deref(), Some(a.as_str()));
        assert_eq!(cursor_set(&rt, reopened), (vec![(5, 5)], 0));
    }

    /// A session naming `count` files in `root`, all present, with the first
    /// two side by side; the paths are in the global `FILES`.
    fn write_many_file_session(
        rt: &LuaRuntime,
        root: &camino::Utf8Path,
        count: usize,
    ) -> (Vec<camino::Utf8PathBuf>, camino::Utf8PathBuf) {
        let files: Vec<_> = (0..count).map(|i| root.join(format!("f{i}.txt"))).collect();
        for file in &files {
            fs_err::write(file, "x\n").unwrap();
        }
        // Values, not source: a Windows path's `\` would be a Lua escape.
        let list = rt
            .lua()
            .create_sequence_from(files.iter().map(|f| f.as_str()))
            .unwrap();
        rt.lua().globals().set("FILES", list).unwrap();
        let saved = write_session(
            rt,
            r#"(function()
                 local buffers = {}
                 for i, path in ipairs(FILES) do buffers[i] = { path = path } end
                 return { version = 1, root = ROOT, buffers = buffers,
                          layout = { dir = "v", weights = { 1, 1 },
                                     children = { { path = FILES[1], focused = true },
                                                  { path = FILES[2] } } } }
               end)()"#,
        );
        (files, saved)
    }

    #[tokio::test]
    async fn two_restores_on_one_runtime_share_buffers() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        let (files, _saved) = write_many_file_session(&rt, &root, 2);
        ui_effects(&rt);

        // Two clients arrive on a fresh daemon before either has read the file.
        for client in [0, 7] {
            assert!(
                r.feed_command(rt.lua(), &mut d, client, v, "session-restore", &[])
                    .unwrap()
            );
        }
        assert_eq!(d.parked_count(), 2);
        drive_io(&rt, &mut d).await;

        let effects = ui_effects(&rt);
        let reported = |want: &str| {
            effects
                .iter()
                .filter(|e| {
                    matches!(e, ui::UiEffect::Status(s) | ui::UiEffect::Message(s) if s == want)
                })
                .count()
        };
        assert_eq!(reported("restored 2 buffers (0 missing)"), 1, "{effects:?}");
        assert_eq!(
            reported("session: not restored: files were opened meanwhile"),
            1,
            "{effects:?}"
        );
        let mut paths = pathed_buffers(&rt);
        paths.sort();
        assert_eq!(
            paths,
            files.iter().map(|f| f.to_string()).collect::<Vec<_>>(),
            "one buffer per file"
        );
    }

    #[tokio::test]
    async fn an_edit_during_the_gather_wins() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        // Enough files that the gather is still loading when the edit lands.
        let (_files, _saved) = write_many_file_session(&rt, &root, 6);
        let typed = root.join("typed.txt");
        fs_err::write(&typed, "typed\n").unwrap();
        ui_effects(&rt);
        let baseline = buffer_count(&rt);

        cmd(&mut r, &rt, &mut d, v, "session-restore", &[]);
        pump_until(&rt, &mut d, |rt| buffer_count(rt) == baseline + 1).await;
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "edit",
                &[typed.to_string()]
            )
            .unwrap()
        );
        let typed_path = typed.to_string();
        pump_until(&rt, &mut d, |rt| pathed_buffers(rt).contains(&typed_path)).await;
        drive_io(&rt, &mut d).await;

        let effects = ui_effects(&rt);
        assert!(
            effects.iter().any(|e| matches!(
                e,
                ui::UiEffect::Message(s) if s.starts_with("session: not restored: files were opened meanwhile")
            )),
            "{effects:?}"
        );
        assert!(
            !effects.iter().any(|e| matches!(
                e,
                ui::UiEffect::Status(s) if s.starts_with("restored")
            )),
            "{effects:?}"
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Layout { .. })),
            "no layout replaced the edit's"
        );
        assert_eq!(pathed_buffers(&rt), vec![typed_path.clone()]);
        assert_eq!(buffer_path(&rt, v), Some(typed_path));
    }

    #[tokio::test]
    async fn restore_with_an_unusable_layout_keeps_the_buffers_saved_cursors() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        let file = root.join("a.txt");
        fs_err::write(&file, "0123456789".repeat(10)).unwrap();
        rt.lua().globals().set("FILE", file.as_str()).unwrap();
        write_session(
            &rt,
            r#"{ version = 1, root = ROOT,
                 buffers = { { path = FILE, cursors = { { anchor = 60, head = 60, primary = true } } } },
                 layout = { dir = "sideways", children = {} } }"#,
        );
        drain_layouts(&rt);

        cmd(&mut r, &rt, &mut d, v, "session-restore", &[]);
        drive_io(&rt, &mut d).await;

        let (_c, focused, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 1);
        assert_eq!(buffer_path(&rt, focused).as_deref(), Some(file.as_str()));
        assert_eq!(cursor_set(&rt, focused), (vec![(60, 60)], 0));
    }

    #[tokio::test]
    async fn session_restore_keeps_a_file_whose_name_holds_the_new_file_marker() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = session_fixture(&rt);
        let odd = root.join("odd[new file].txt");
        fs_err::write(&odd, "odd\n").unwrap();
        rt.lua().globals().set("ODD", odd.as_str()).unwrap();
        write_session(
            &rt,
            r#"{ version = 1, root = ROOT, buffers = { { path = ODD } },
                 layout = { path = ODD, focused = true } }"#,
        );
        ui_effects(&rt);

        cmd(&mut r, &rt, &mut d, v, "session-restore", &[]);
        drive_io(&rt, &mut d).await;

        assert!(
            statuses(&rt)
                .iter()
                .any(|s| s == "restored 1 buffers (0 missing)")
        );
        assert_eq!(pathed_buffers(&rt), vec![odd.to_string()]);
    }

    #[tokio::test]
    async fn cancel_after_the_first_load_lets_a_later_restore_succeed() {
        // Canceled while parked on the first file's read, and on the second's
        // with the first already loaded and unshown.
        for parked_load in [1, 2] {
            let (rt, mut d, mut r, v) = setup();
            let (_dir, root) = session_fixture(&rt);
            let (files, saved) = write_many_file_session(&rt, &root, 2);
            let before = fs_err::read(&saved).unwrap();
            drain_layouts(&rt);
            let baseline = buffer_count(&rt);

            cmd(&mut r, &rt, &mut d, v, "session-restore", &[]);
            assert_eq!(d.parked_count(), 1, "parked on the read");
            // A load creates its buffer before it parks on the read.
            pump_until(&rt, &mut d, |rt| buffer_count(rt) == baseline + parked_load).await;
            assert_eq!(d.parked_count(), 1);
            d.cancel_all();
            d.pump(rt.lua()).unwrap();

            assert_eq!(d.parked_count(), 0);
            assert_eq!(fs_err::read(&saved).unwrap(), before);
            assert!(drain_layouts(&rt).is_empty(), "no layout was applied");
            assert_eq!(buffer_path(&rt, v), None, "the scratch is still shown");

            cmd(&mut r, &rt, &mut d, v, "session-restore", &[]);
            drive_io(&rt, &mut d).await;

            let (seen, layout) = statuses_and_layout(&rt);
            assert!(
                seen.iter().any(|s| s == "restored 2 buffers (0 missing)"),
                "after {parked_load}: {seen:?}"
            );
            assert_eq!(layout.unwrap().2.len(), 2);
            let mut paths = pathed_buffers(&rt);
            paths.sort();
            assert_eq!(
                paths,
                files.iter().map(|f| f.to_string()).collect::<Vec<_>>()
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_file_is_keyed_on_the_canonical_root() {
        let (rt, _d, _r, _v) = setup();
        let (dir, _root) = session_fixture(&rt);
        let base = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        let real = base.join("real-root");
        let alias = base.join("alias-root");
        fs_err::create_dir_all(&real).unwrap();
        fs_err::os::unix::fs::symlink(&real, &alias).unwrap();
        rt.lua().globals().set("REAL", real.as_str()).unwrap();
        rt.lua().globals().set("ALIAS", alias.as_str()).unwrap();

        rt.exec(
            r#"
            local ws = iota.workspace.current()
            ws:set_root(REAL)
            local by_real = iota.session.file(ws)
            ws:set_root(ALIAS)
            assert(iota.session.file(ws) == by_real, "one root, one file")
            assert(by_real:find("real-root-", 1, true), by_real)
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn iota_buffers_enumerates_open_buffers() {
        let (rt, _d, _r, _v) = setup();
        let before: usize = rt.eval("return #iota.buffers()").unwrap();
        rt.exec(r#"B = iota.create_buffer("x"); B:set_file_path("/w1/b.txt")"#)
            .unwrap();
        assert_eq!(
            rt.eval::<usize>("return #iota.buffers()").unwrap(),
            before + 1
        );
        let found: bool = rt
            .eval(
                r#"for _, b in ipairs(iota.buffers()) do
                     if b:file_path() == "/w1/b.txt" then return true end
                   end
                   return false"#,
            )
            .unwrap();
        assert!(found, "enumeration must expose the pathed buffer");
    }

    #[tokio::test]
    async fn ctrl_g_mid_chord_aborts_the_chord_only_then_cancels() {
        // The progressive quit, pinned at the router: a C-g arriving while
        // `C-w` waits for its continuation is consumed as the failed
        // continuation, so the chord is dropped and no global sweep fires. The
        // next C-g resolves through the base fallthrough to the `cancel`
        // command and enqueues the sweep effect.
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");

        key(&mut r, &rt, &mut d, v, "C-w");
        assert!(has_pending(rt.lua(), v));
        key(&mut r, &rt, &mut d, v, "C-g");
        assert!(
            !has_pending(rt.lua(), v),
            "the failed continuation must abort the chord"
        );
        let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        assert!(
            !effects.contains(&ui::UiEffect::CancelPending),
            "mid-chord C-g is consumed by the chord, not dispatched: {effects:?}"
        );

        key(&mut r, &rt, &mut d, v, "C-g");
        let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        assert!(effects.contains(&ui::UiEffect::CancelPending));
        assert!(effects.contains(&ui::UiEffect::Status("Quit".to_owned())));
    }

    #[tokio::test]
    async fn timeout_dispatch_carries_the_pending_client() {
        let (rt, mut d, mut r, v) = setup();
        // `g` both runs (recording `ctx.client`) and prefixes `gg`, so a bare `g`
        // arms the ambiguity timeout; firing it must dispatch with the client that
        // armed the sequence, not a default.
        runtime_define(
            &rt,
            r#"iota.state.define("navc", {
                 fallback = function(_ctx) end,
                 keymaps = {
                   ["g"] = {
                     run = function(ctx) SEEN_CLIENT = ctx.client end,
                     ["g"] = { run = function() end },
                   },
                 },
               })"#,
        );
        set_state(&rt, v, "navc");
        r.feed_key(rt.lua(), &mut d, 42, v, "g", None).unwrap();
        let deadline = r.next_timeout_deadline(rt.lua()).unwrap();
        assert_eq!(
            r.fire_next_due(rt.lua(), &mut d, deadline + Duration::from_millis(1))
                .unwrap(),
            Some(42),
        );
        assert_eq!(rt.eval::<u64>("SEEN_CLIENT").unwrap(), 42);
    }

    #[tokio::test]
    async fn fire_next_due_fires_one_pending_and_reports_its_client() {
        let (rt, mut d, mut r, v1) = setup();
        let v2 = {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            let buffer = editor.view(v1).unwrap().buffer_id();
            editor.open_view(buffer).unwrap()
        };
        // `g` both runs and prefixes `gg`, so a bare `g` arms the ambiguity
        // timeout on each view under a distinct arming client.
        runtime_define(
            &rt,
            r#"iota.state.define("navc", {
                 fallback = function(_ctx) end,
                 keymaps = {
                   ["g"] = {
                     run = function(ctx) SEEN = (SEEN or 0) + 1 end,
                     ["g"] = { run = function() end },
                   },
                 },
               })"#,
        );
        set_state(&rt, v1, "navc");
        set_state(&rt, v2, "navc");
        r.feed_key(rt.lua(), &mut d, 1, v1, "g", None).unwrap();
        r.feed_key(rt.lua(), &mut d, 2, v2, "g", None).unwrap();

        // Nothing is due until the deadline passes.
        assert!(
            r.fire_next_due(rt.lua(), &mut d, Instant::now())
                .unwrap()
                .is_none()
        );

        // Both are due; each call fires exactly one, earliest deadline first.
        let now = r.next_timeout_deadline(rt.lua()).unwrap() + Duration::from_millis(50);
        assert_eq!(
            r.fire_next_due(rt.lua(), &mut d, now).unwrap(),
            Some(1),
            "the earlier-armed view fires first, under its own client"
        );
        assert_eq!(
            u8::from(has_pending(rt.lua(), v1)) + u8::from(has_pending(rt.lua(), v2)),
            1,
            "exactly one pending fired"
        );
        assert_eq!(r.fire_next_due(rt.lua(), &mut d, now).unwrap(), Some(2));
        assert!(r.fire_next_due(rt.lua(), &mut d, now).unwrap().is_none());
        assert_eq!(rt.eval::<u32>("SEEN").unwrap(), 2);
    }

    // ── Mouse click-to-caret ──────────────────────────────────────────

    #[tokio::test]
    async fn mouse_click_places_a_collapsed_caret_at_the_clicked_position() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo\nthree")
            .unwrap();
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "mouse-click",
                &["1".to_owned(), "2".to_owned()],
            )
            .unwrap()
        );
        // Row 1, col 2 of "one\ntwo\nthree" is two chars into "two" (byte 6).
        assert_eq!(head(&rt, v), 6);
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(v).unwrap();
        let buffer = editor.buffer(view.buffer_id()).unwrap();
        let cursors = view.resolved_cursors(buffer);
        assert_eq!(cursors.len(), 1, "a click collapses to a single caret");
        assert_eq!(
            cursors[0].anchor, cursors[0].head,
            "the caret is collapsed (anchor == head)"
        );
    }

    #[tokio::test]
    async fn mouse_click_on_an_unfocused_window_refocuses_it() {
        let (rt, mut d, mut r, v) = setup();
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "split", &[])
                .unwrap()
        );
        let (_c, new_focus, _w) = last_layout(&rt); // split focuses the new window
        assert_ne!(new_focus, v);
        // Click in the other window (the original, now unfocused).
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "mouse-click",
                &["0".to_owned(), "0".to_owned()],
            )
            .unwrap()
        );
        let (_c, focused, _w) = last_layout(&rt);
        assert_eq!(
            focused, v,
            "the click re-points tree focus to the clicked window"
        );
    }

    #[tokio::test]
    async fn mouse_click_on_the_focused_window_emits_no_layout() {
        let (rt, mut d, mut r, v) = setup();
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "split", &[])
                .unwrap()
        );
        let (_c, new_focus, _w) = last_layout(&rt); // drains the split's own layout
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                new_focus,
                "mouse-click",
                &["0".to_owned(), "0".to_owned()],
            )
            .unwrap()
        );
        assert!(
            drain_layouts(&rt).is_empty(),
            "a click in the already-focused window emits no layout"
        );
    }

    #[tokio::test]
    async fn mouse_click_between_two_inserts_breaks_undo_coalescing() {
        let (rt, mut d, mut r, v) = setup();
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "b");
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "mouse-click",
                &["0".to_owned(), "0".to_owned()],
            )
            .unwrap()
        );
        key(&mut r, &rt, &mut d, v, "c");
        assert_eq!(view_text(&rt, v), "cab");
        // Two undo steps, not one: the click's `set_selections` is a motion
        // and breaks the insert-coalescing group like any other caret move.
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "ab");
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "");
    }

    // ── Explainable keys (docs/keybinding_packages.org) ─────────────────

    /// The results window after a browser or `describe-key` fills it (the
    /// split focuses the new window): its view, the window count, and its
    /// text. One drain of the layout queue, so call it once per fill.
    fn results_window(rt: &LuaRuntime) -> (ViewId, usize, String) {
        let (_, focused, windows) = last_layout(rt);
        let text = view_text(rt, focused);
        (focused, windows.len(), text)
    }

    /// `iota.keymap.pending` is nil when the view is idle and reports the
    /// count, the register selection (and its awaiting phase) and the pending
    /// tokens mid-sequence, then goes back to nil once the sequence resolves.
    #[tokio::test]
    async fn pending_accessor_is_nil_when_idle_and_tracks_count_register_and_tokens() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        rt.exec(r#"iota.command.define("probe", function(ctx) _G.pv = ctx.view end)"#)
            .unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        assert!(
            rt.eval::<bool>("return iota.keymap.pending(pv) == nil")
                .unwrap()
        );
        key(&mut r, &rt, &mut d, v, "3");
        assert_eq!(
            rt.eval::<i64>("return iota.keymap.pending(pv).count")
                .unwrap(),
            3
        );
        assert_eq!(
            rt.eval::<i64>("return #iota.keymap.pending(pv).tokens")
                .unwrap(),
            0
        );
        key(&mut r, &rt, &mut d, v, "\"");
        assert_eq!(
            rt.eval::<String>("return iota.keymap.pending(pv).awaiting")
                .unwrap(),
            "register"
        );
        key(&mut r, &rt, &mut d, v, "a");
        assert_eq!(
            rt.eval::<String>("return iota.keymap.pending(pv).register")
                .unwrap(),
            "a"
        );
        assert!(
            rt.eval::<bool>("return iota.keymap.pending(pv).awaiting == nil")
                .unwrap()
        );
        // `C-w` is a pure prefix in vim's normal map: the sequence waits.
        key(&mut r, &rt, &mut d, v, "C-w");
        assert_eq!(
            rt.eval::<String>("return iota.keymap.pending(pv).tokens[1]")
                .unwrap(),
            "C-w"
        );
        assert_eq!(
            rt.eval::<i64>("return iota.keymap.pending(pv).count")
                .unwrap(),
            3
        );
        // No binding for `C-w <esc>`: the sequence flushes and the view goes
        // idle.
        key(&mut r, &rt, &mut d, v, "<esc>");
        assert!(
            rt.eval::<bool>("return iota.keymap.pending(pv) == nil")
                .unwrap()
        );
        assert!(!has_pending(rt.lua(), v));
    }

    /// The pending map's borrow discipline: the accessor is callable from
    /// inside a dispatched command (the router's entry outlives the dispatch,
    /// so the command sees the sequence that invoked it) and from a state hook,
    /// with no app-data borrow held across either.
    #[tokio::test]
    async fn pending_is_readable_inside_a_dispatched_command_and_a_state_hook() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        rt.exec(
            r#"
            iota.state.__defs.normal.keymaps["Z"] = { run = function(ctx)
              local p = iota.keymap.pending(ctx.view)
              _G.seen = { count = p and p.count, first = p and p.tokens[1] }
            end }
            iota.state.define("probe-state", {
              on_enter = function(ctx)
                _G.hook_ran = true
                _G.hook_saw = iota.keymap.pending(ctx.view)
              end,
            })
            iota.state.__defs.normal.keymaps["Y"] = { run = function(ctx)
              ctx.view:set_state("probe-state")
            end }
            "#,
        )
        .unwrap();
        key(&mut r, &rt, &mut d, v, "2");
        key(&mut r, &rt, &mut d, v, "Z");
        assert_eq!(rt.eval::<i64>("return seen.count").unwrap(), 2);
        assert_eq!(rt.eval::<String>("return seen.first").unwrap(), "Z");
        assert!(
            !has_pending(rt.lua(), v),
            "the entry is dropped after the dispatch"
        );

        key(&mut r, &rt, &mut d, v, "Y");
        assert!(rt.eval::<bool>("return hook_ran == true").unwrap());
        // The hook fires inside the same dispatch cycle, while the entry is
        // still live: it sees the invoking token rather than nil.
        assert_eq!(rt.eval::<String>("return hook_saw.tokens[1]").unwrap(), "Y");
    }

    /// The explain walk reports every candidate in walk order — a state
    /// map whose `when` declines (fallthrough to base), a mode map by name and
    /// category, a pure prefix (`more`, no winner), a capture binding — and
    /// never evaluates a predicate the real walk would not reach.
    #[tokio::test]
    async fn explain_reports_fallthrough_mode_candidates_capture_and_continuation() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        rt.exec(
            r#"
            iota.command.define("probe-base", function() end, { desc = "Base probe" })
            iota.keymap.base["Q"] = { run = "probe-base" }
            iota.state.__defs.normal.keymaps["Q"] = {
              run = function() end, when = function() return false end, desc = "Declines",
            }
            iota.mode.define("probe-mode", {
              category = "ui",
              keybindings = { ["<f9>"] = { run = "probe-base" } },
            })
            iota.command.define("probe", function(ctx)
              iota.mode.__active[ctx.buffer:id()] = { "probe-mode" }
              _G.ctx = ctx
            end)
            "#,
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);

        rt.exec(r#"_G.t = iota.keymap.explain(ctx, { "Q" })"#)
            .unwrap();
        assert_eq!(rt.eval::<i64>("return #t.candidates").unwrap(), 3);
        assert_eq!(rt.eval::<i64>("return t.winner").unwrap(), 3);
        assert_eq!(rt.eval::<String>("return t.run").unwrap(), "probe-base");
        assert!(
            rt.eval::<bool>(
                "return t.candidates[1].origin == 'state:normal' and t.candidates[1].when == false \
                 and t.candidates[1].has_run and not t.candidates[1].winner \
                 and t.candidates[1].desc == 'Declines'"
            )
            .unwrap()
        );
        assert_eq!(
            rt.eval::<String>("return t.candidates[2].origin").unwrap(),
            "mode:probe-mode (ui)"
        );
        assert!(
            rt.eval::<bool>("return t.candidates[3].winner and t.candidates[3].origin == 'base'")
                .unwrap()
        );

        rt.exec(r#"_G.t = iota.keymap.explain(ctx, { "<f9>" })"#)
            .unwrap();
        assert_eq!(rt.eval::<i64>("return t.winner").unwrap(), 2);

        rt.exec(r#"_G.t = iota.keymap.explain(ctx, { "C-w" })"#)
            .unwrap();
        assert!(
            rt.eval::<bool>("return t.winner == nil and t.more == true and t.fallback == true")
                .unwrap()
        );

        rt.exec(r#"_G.t = iota.keymap.explain(ctx, { "m" })"#)
            .unwrap();
        assert!(
            rt.eval::<bool>("return t.winner == 1 and t.capture == true")
                .unwrap()
        );

        // A predicate below the winner is reported as skipped, not run.
        rt.exec(
            r#"
            iota.state.__defs.normal.keymaps["S"] = { run = function() end }
            _G.evaluated = false
            iota.keymap.base["S"] = {
              run = "probe-base", when = function() _G.evaluated = true return true end,
            }
            _G.t = iota.keymap.explain(ctx, { "S" })
            "#,
        )
        .unwrap();
        assert!(
            rt.eval::<bool>(
                "return t.winner == 1 and t.candidates[3].when == 'skipped' and evaluated == false"
            )
            .unwrap()
        );

        // A raising predicate is reported, never propagated.
        rt.exec(
            r#"
            iota.state.__defs.normal.keymaps["U"] = {
              run = function() end, when = function() error("boom") end,
            }
            _G.t = iota.keymap.explain(ctx, { "U" })
            "#,
        )
        .unwrap();
        assert!(
            rt.eval::<bool>(
                "return t.winner == nil and tostring(t.candidates[1].when):match('^error:') ~= nil"
            )
            .unwrap()
        );
    }

    /// The argument form, `describe-key C-w s`, fills the results window with
    /// the trace and echoes a one-line summary, without running the binding.
    #[tokio::test]
    async fn describe_key_with_arguments_fills_the_results_window() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        cmd(&mut r, &rt, &mut d, v, "describe-key", &["C-w", "s"]);
        // One drain returns both the summary status and the results layout.
        let effects = ui_effects(&rt);
        let summary = effects.iter().find_map(|e| match e {
            crate::ui::UiEffect::Status(s) if s.starts_with("C-w s →") => Some(s.clone()),
            _ => None,
        });
        assert!(summary.is_some(), "no summary status line in {effects:?}");
        let (focused, windows) = effects
            .iter()
            .find_map(|e| match e {
                ui::UiEffect::Layout {
                    focused, windows, ..
                } => Some((*focused, windows.len())),
                _ => None,
            })
            .unwrap();
        let text = view_text(&rt, focused);
        assert!(text.starts_with("C-w s  in state normal\n"), "{text}");
        assert!(
            text.contains("state:normal") && text.contains("← winner"),
            "{text}"
        );
        assert!(text.contains("pending: none"), "{text}");
        assert_eq!(
            windows, 2,
            "one results split, the chord itself did not run"
        );
        assert_ne!(focused, v);
    }

    /// The interactive form: with no arguments the view enters the
    /// `describe-key` capture state, keeps reading while the sequence is a
    /// proper prefix, then reports and returns to the resting state. The
    /// sequence is explained, not executed.
    #[tokio::test]
    async fn describe_key_interactive_reads_a_sequence_and_returns_to_the_resting_state() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        cmd(&mut r, &rt, &mut d, v, "describe-key", &[]);
        assert_eq!(view_state(rt.lua(), v).unwrap(), "describe-key");
        key(&mut r, &rt, &mut d, v, "C-w");
        assert_eq!(
            view_state(rt.lua(), v).unwrap(),
            "describe-key",
            "a proper prefix keeps reading"
        );
        key(&mut r, &rt, &mut d, v, "s");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        let (_, windows, text) = results_window(&rt);
        assert!(text.starts_with("C-w s  in state normal\n"), "{text}");
        assert!(text.contains("← winner"), "{text}");
        assert_eq!(windows, 2, "only the results split; `C-w s` did not run");
    }

    /// The capture state is `exclusive`: a key a mode map binds (a bundled
    /// language mode's `<tab>`) still reaches the capture fallback and is
    /// explained against the resting state rather than dispatched.
    #[tokio::test]
    async fn describe_key_capture_is_not_shadowed_by_mode_or_base_maps() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        rt.exec(
            r#"
            iota.mode.define("probe-mode", {
              category = "ui",
              keybindings = { ["<tab>"] = { run = function() _G.tab_ran = true end } },
            })
            iota.command.define("probe", function(ctx)
              iota.mode.__active[ctx.buffer:id()] = { "probe-mode" }
            end)
            "#,
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        cmd(&mut r, &rt, &mut d, v, "describe-key", &[]);
        key(&mut r, &rt, &mut d, v, "<tab>");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        assert!(
            rt.eval::<bool>("return tab_ran == nil").unwrap(),
            "the binding ran"
        );
        let (_, _, text) = results_window(&rt);
        assert!(
            text.contains("mode:probe-mode (ui)") && text.contains("← winner"),
            "{text}"
        );
    }

    /// `list-commands` rows show the commands' descriptions, the filter is a
    /// substring, and `<cr>` on a row runs that command in the origin view's
    /// context rather than on the results buffer.
    #[tokio::test]
    async fn list_commands_rows_carry_descriptions_and_enter_runs_the_row_in_the_origin_view() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        rt.exec(
            r#"
            iota.command.define("probe-run", function(ctx) _G.ran_in = ctx.view:id() end,
              { desc = "Probe row" })
            iota.command.define("probe-origin", function(ctx) _G.origin_id = ctx.view:id() end)
            "#,
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe-origin", &[]);
        cmd(&mut r, &rt, &mut d, v, "list-commands", &["probe-r"]);
        let (results, _, text) = results_window(&rt);
        assert_eq!(text, "probe-run — Probe row\n");
        assert_ne!(results, v);
        key(&mut r, &rt, &mut d, results, "<cr>");
        assert!(
            rt.eval::<bool>("return ran_in ~= nil and ran_in == origin_id")
                .unwrap(),
            "the row ran, and in the origin view"
        );

        // The unfiltered list includes the core backfill.
        cmd(&mut r, &rt, &mut d, v, "list-commands", &[]);
        // The reused results window emits no new layout (same tree), so read
        // the buffer directly.
        let text = view_text(&rt, results);
        assert!(text.contains("save [path] — Save the buffer"), "{text}");
        assert!(text.contains("edit <path> — Open a file"), "{text}");
        assert!(
            text.contains("describe-key — Explain how a key sequence resolves"),
            "{text}"
        );
    }

    /// `list-settings` rows show the resolved value, type, default and
    /// doc; `<cr>` prompts (pre-filled with the current value) and sets the
    /// answer buffer-locally on the origin buffer through `set-option`.
    #[tokio::test]
    async fn list_settings_enter_reads_a_value_and_sets_it_on_the_origin_buffer() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        rt.exec(
            r#"iota.settings.define({ name = "probe_width", type = "integer", default = 2, doc = "A probe" })"#,
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "list-settings", &["probe_w"]);
        let (results, _, text) = results_window(&rt);
        assert_eq!(text, "probe_width = 2 (integer, default 2) — A probe\n");
        key(&mut r, &rt, &mut d, results, "<cr>");
        // The row runs `set-option <name>` in the origin view, so the value
        // is read there with the current one as its default
        // (docs/commands.org).
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(statuses(&rt).iter().any(|s| s == "Value (default 2): "));
        type_line(&mut r, &rt, &mut d, v, "7");
        rt.exec(
            r#"iota.command.define("probe-get", function(ctx)
                 _G.got = iota.settings.get("probe_width", { buffer = ctx.buffer })
               end)"#,
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe-get", &[]);
        assert_eq!(rt.eval::<i64>("return got").unwrap(), 7);
    }

    /// Descriptions are stored beside the registry. `__defs` values stay
    /// bare callables (vim's ex aliases still copy them), `describe`/`names`
    /// expose the metadata, and redefining a command drops a stale
    /// description.
    #[tokio::test]
    async fn command_desc_lives_beside_the_registry_and_follows_redefinition() {
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            iota.command.define("probe", function() end, { desc = "First" })
            _G.callable = type(iota.command.__defs.probe) == "function"
            _G.first = iota.command.describe("probe").desc
            iota.command.define("probe", function() end)
            _G.second = iota.command.describe("probe")
            _G.listed = false
            for _, n in ipairs(iota.command.definitions()) do if n == "probe" then _G.listed = true end end
            _G.sorted = iota.command.definitions()[1] <= iota.command.definitions()[2]
            "#,
        )
        .unwrap();
        assert!(rt.eval::<bool>("return callable").unwrap());
        assert_eq!(rt.eval::<String>("return first").unwrap(), "First");
        // `describe` returns a table for every defined command, holding its
        // source at least; only the stale description is gone.
        assert!(
            rt.eval::<bool>("return second ~= nil and second.desc == nil")
                .unwrap()
        );
        assert!(rt.eval::<bool>("return listed and sorted").unwrap());
        let err = rt
            .exec(r#"iota.command.define("bad", function() end, "not a table")"#)
            .unwrap_err();
        assert!(
            err.to_string().contains("command options must be a table"),
            "{err}"
        );
    }

    /// A `when` predicate that raises must not leave the view stuck: the
    /// sequence is dropped (the next key resolves normally) and, on the timeout
    /// re-walk, so is the armed deadline. Otherwise the loop would re-fire it
    /// forever.
    #[tokio::test]
    async fn a_raising_when_predicate_does_not_leave_the_sequence_pending() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        rt.exec(
            r#"
            iota.state.__defs.normal.keymaps["W"] = {
              run = function() end, when = function() error("boom") end,
            }
            _G.calls = 0
            iota.state.__defs.normal.keymaps["g"]["Q"] = { run = function() end }
            iota.state.__defs.normal.keymaps["g"].run = function() end
            iota.state.__defs.normal.keymaps["g"].when = function()
              _G.calls = _G.calls + 1
              if _G.calls > 1 then error("boom") end
              return true
            end
            "#,
        )
        .unwrap();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        set_state(&rt, v, "normal");

        assert!(
            r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "W", Some("W"))
                .is_err()
        );
        assert!(
            !has_pending(rt.lua(), v),
            "the raising walk left the sequence pending"
        );
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "x");
        assert_eq!(view_text(&rt, v), "bc", "the next keys resolve normally");

        // `g` is now both a binding and a prefix: the first walk passes and
        // arms the timeout; the re-walk on expiry raises.
        key(&mut r, &rt, &mut d, v, "g");
        let deadline = r.next_timeout_deadline(rt.lua()).unwrap();
        let _ = messages(&rt);
        assert_eq!(
            r.fire_next_due(rt.lua(), &mut d, deadline + Duration::from_millis(1))
                .unwrap(),
            Some(TEST_CLIENT)
        );
        assert!(messages(&rt).iter().any(|m| m.contains("boom")));
        assert!(!has_pending(rt.lua(), v));
        assert!(
            r.next_deadline(rt.lua()).is_none(),
            "a past-due deadline survived the raise"
        );
    }

    // ── completion-accepted in `.`-repeat ──────────────────────────────

    /// Open the popup, select the first row and accept it, as a dispatched
    /// command (accept may park on a resolve tail). The buffer-word source
    /// completes the typed prefix against the rest of the buffer.
    fn accept_first_candidate(r: &mut InputRouter, rt: &LuaRuntime, d: &mut Dispatcher, v: ViewId) {
        rt.exec(
            r#"iota.command.define("probe-accept", function(ctx)
                 assert(iota.completion.trigger(ctx.view), "no candidates")
                 iota.completion.select(ctx.view, 1)
                 assert(iota.completion.accept(ctx.view), "accept refused")
               end)"#,
        )
        .unwrap();
        cmd(r, rt, d, v, "probe-accept", &[]);
    }

    /// The text an accept inserts reaches the open insert session, so `.`
    /// replays the accepted candidate rather than the typed prefix.
    #[tokio::test]
    async fn dot_repeats_an_insert_session_that_accepted_a_completion() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha\n")
            .unwrap();
        set_state(&rt, v, "normal");
        rt.exec(
            r#"
            _G.fired = {}
            iota.hook.add("completion-accepted", function(ev)
              fired[#fired + 1] = { replaced = ev.replaced, text = ev.text }
            end)
            "#,
        )
        .unwrap();
        key(&mut r, &rt, &mut d, v, "i"); // insert at the end of the buffer
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "l");
        accept_first_candidate(&mut r, &rt, &mut d, v);
        assert_eq!(view_text(&rt, v), "alpha\nalpha");
        // One firing, carrying what was replaced and what went in.
        assert_eq!(rt.eval::<i64>("return #fired").unwrap(), 1);
        assert_eq!(rt.eval::<String>("return fired[1].replaced").unwrap(), "al");
        assert_eq!(rt.eval::<String>("return fired[1].text").unwrap(), "alpha");

        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        key(&mut r, &rt, &mut d, v, ".");
        // vim's `<esc>` steps the caret back one, so the replayed
        // insert lands before the accepted text's last character, not after
        // the whole buffer.
        assert_eq!(
            view_text(&rt, v),
            "alpha\nalphalphaa",
            "`.` replays the accepted text, not the typed prefix"
        );
        // The `".` register holds the session's text with the accept in it too.
        assert_eq!(
            rt.eval::<String>(r#"local s = iota.register.get("."); return s[1]"#)
                .unwrap(),
            "alpha"
        );
    }

    /// The dirty rule: an accept that replaces text the session did not type
    /// (the prefix was there before `i`) cannot be expressed as accumulation,
    /// so the session goes dirty and `.` replays nothing rather than a wrong
    /// run.
    #[tokio::test]
    async fn an_accept_replacing_text_outside_the_session_marks_it_dirty() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "alpha\nal")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "i"); // session opens after "al" was typed
        accept_first_candidate(&mut r, &rt, &mut d, v);
        assert_eq!(view_text(&rt, v), "alpha\nalpha");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(
            view_text(&rt, v),
            "alpha\nalpha",
            "a dirty session replays no text"
        );
    }

    // ── vim motions and objects (docs/keybinding_packages.org) ───────────

    #[tokio::test]
    /// `w` over a punctuation run stops at the punctuation, then at the next word.
    async fn vim_w_stops_at_punctuation_then_the_next_word() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo.bar baz")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(primary_head(&rt, v), 3); // "."
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(primary_head(&rt, v), 4); // "bar"
    }

    #[tokio::test]
    /// `W` treats punctuation as a word character, jumping straight past it.
    async fn vim_capital_w_skips_punctuation_within_a_token() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo.bar baz")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "W");
        assert_eq!(primary_head(&rt, v), 8); // "baz"
    }

    #[tokio::test]
    /// `e` lands on the last char of a word (inclusive); `de` deletes exactly
    /// that word, not the punctuation after it.
    async fn vim_e_is_inclusive_and_de_deletes_the_word() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo.bar baz")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "e");
        assert_eq!(view_text(&rt, v), ".bar baz");
    }

    #[tokio::test]
    /// `b` from the start of a word steps back to the previous run's start:
    /// first the punctuation, then the word before it.
    async fn vim_b_steps_back_through_punctuation_and_words() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo.bar baz")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "w");
        key(&mut r, &rt, &mut d, v, "w"); // caret to "bar" (4)
        key(&mut r, &rt, &mut d, v, "b");
        assert_eq!(primary_head(&rt, v), 3); // "."
        key(&mut r, &rt, &mut d, v, "b");
        assert_eq!(primary_head(&rt, v), 0); // "foo"
    }

    #[tokio::test]
    /// `w` treats an empty line as a stop in its own right, even in the middle
    /// of skipping whitespace.
    async fn vim_w_stops_on_an_empty_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo\n\nbar")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(caret_line(&rt, v), 1);
    }

    #[tokio::test]
    /// `iw` on a punctuation character selects just that punctuation run, not
    /// the surrounding word.
    async fn vim_iw_on_punctuation_is_just_the_punctuation() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo.bar")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "l");
        key(&mut r, &rt, &mut d, v, "l");
        key(&mut r, &rt, &mut d, v, "l"); // caret on "."
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "foobar");
    }

    #[tokio::test]
    /// `iW` (WORD class) spans the whole punctuation-containing token, unlike `iw`.
    async fn vim_capital_iw_spans_the_whole_token() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo.bar baz")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "W");
        assert_eq!(view_text(&rt, v), " baz");
    }

    #[tokio::test]
    /// `daw` deletes a word plus its trailing space.
    async fn vim_daw_deletes_a_word_and_trailing_space() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo bar baz")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "bar baz");
    }

    #[tokio::test]
    /// `ci(` inside nested parens changes only the innermost pair's contents.
    async fn vim_ci_paren_changes_the_innermost_pair() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo(a(b)c)bar")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        for _ in 0..6 {
            key(&mut r, &rt, &mut d, v, "l"); // caret on "b" (6)
        }
        key(&mut r, &rt, &mut d, v, "c");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "(");
        assert_eq!(view_text(&rt, v), "foo(a()c)bar");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "insert");
    }

    #[tokio::test]
    /// A count on `i(` selects the Nth enclosing level (`2i(`).
    async fn vim_2di_paren_deletes_the_outer_level() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo(a(b)c)bar")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        for _ in 0..6 {
            key(&mut r, &rt, &mut d, v, "l");
        }
        key(&mut r, &rt, &mut d, v, "2");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "(");
        assert_eq!(view_text(&rt, v), "foo()bar");
    }

    #[tokio::test]
    /// `da[` deletes a bracket pair together with its contents.
    async fn vim_da_bracket_deletes_pair_and_contents() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "x[abc]y")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "l");
        key(&mut r, &rt, &mut d, v, "l"); // caret on "a"
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "[");
        assert_eq!(view_text(&rt, v), "xy");
    }

    #[tokio::test]
    /// `di"` from inside the second quoted string on a line targets that
    /// span, not the first.
    async fn vim_di_quote_from_inside_the_second_string() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "\"one\" \"two\"")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        for _ in 0..8 {
            key(&mut r, &rt, &mut d, v, "l"); // caret on "w" of "two" (8)
        }
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "\"");
        assert_eq!(view_text(&rt, v), "\"one\" \"\"");
    }

    #[tokio::test]
    /// `di"` before any quote on the line picks the first quoted span.
    async fn vim_di_quote_before_the_first_string_picks_it() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "z \"one\" \"two\"")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "\"");
        assert_eq!(view_text(&rt, v), "z \"\" \"two\"");
    }

    #[tokio::test]
    /// `dap` deletes a paragraph together with the run of blank lines after it.
    async fn vim_dap_deletes_paragraph_and_trailing_blank_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a\nb\n\nc\nd")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "p");
        assert_eq!(view_text(&rt, v), "c\nd");
    }

    #[tokio::test]
    /// `dip` deletes just the paragraph, leaving the blank-line run untouched.
    async fn vim_dip_deletes_just_the_paragraph() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a\nb\n\nc\nd")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "p");
        assert_eq!(view_text(&rt, v), "\nc\nd");
    }

    #[tokio::test]
    /// `gg`/`G` jump to the first/last line's first non-blank; a count on
    /// either is an absolute line number.
    async fn vim_gg_and_g_jump_to_first_and_last_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &hundred_lines())
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "G");
        assert_eq!(caret_line(&rt, v), 99);
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        assert_eq!(caret_line(&rt, v), 0);
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "G");
        assert_eq!(caret_line(&rt, v), 2);
    }

    #[tokio::test]
    /// `dG` deletes from the current line to the end of the buffer as whole lines.
    async fn vim_dg_deletes_to_end_of_buffer_linewise() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "l1\nl2\nl3\nl4")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "j"); // line 1 ("l2")
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "G");
        assert_eq!(view_text(&rt, v), "l1");
    }

    #[tokio::test]
    /// `H`/`M`/`L` jump to the viewport's top/middle/bottom line (first
    /// non-blank), against the view's default (unscrolled) viewport.
    async fn vim_h_m_l_jump_within_the_viewport() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &hundred_lines())
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "L");
        assert_eq!(caret_line(&rt, v), 23);
        key(&mut r, &rt, &mut d, v, "H");
        assert_eq!(caret_line(&rt, v), 0);
        key(&mut r, &rt, &mut d, v, "M");
        assert_eq!(caret_line(&rt, v), 11);
    }

    #[tokio::test]
    /// `d}` deletes up to (but not including) the next blank line.
    async fn vim_d_paragraph_forward_deletes_up_to_the_blank_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "l1\nl2\n\nl3")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "}");
        assert_eq!(view_text(&rt, v), "\nl3");
    }

    #[tokio::test]
    /// `%` jumps from a bracket — or the text before it on the line — to its
    /// match, for all three bracket kinds.
    async fn vim_percent_matches_all_three_bracket_kinds() {
        for (text, want) in [("a(b)c", 3usize), ("a[b]c", 3), ("a{b}c", 3)] {
            let (rt, mut d, mut r, v) = setup();
            r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, text).unwrap();
            set_state(&rt, v, "normal");
            move_to_start(&rt, v);
            key(&mut r, &rt, &mut d, v, "%");
            assert_eq!(primary_head(&rt, v), want, "text={text}");
        }
    }

    #[tokio::test]
    /// `d%` deletes from an opening bracket through its match, inclusive.
    async fn vim_d_percent_deletes_through_the_matching_bracket() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a(b)c")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "l"); // caret on "("
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "%");
        assert_eq!(view_text(&rt, v), "ac");
    }

    #[tokio::test]
    /// `dj` deletes the current line and the next.
    async fn vim_dj_deletes_current_and_next_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "l1\nl2\nl3")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "j");
        assert_eq!(view_text(&rt, v), "l3");
    }

    #[tokio::test]
    /// `dk` deletes the current line and the previous.
    async fn vim_dk_deletes_current_and_previous_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "l1\nl2\nl3")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "j");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "k");
        assert_eq!(view_text(&rt, v), "l3");
    }

    #[tokio::test]
    /// `viw` selects the inner word text object in visual mode; `d` deletes it.
    async fn vim_viw_then_d_deletes_the_word() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo bar baz")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "v");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "w");
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_text(&rt, v), " bar baz");
    }

    #[tokio::test]
    /// A count on `C-d` sets the view's half-page scroll size, which persists
    /// for a later bare `C-d` (vim's 'scroll' option).
    async fn vim_counted_ctrl_d_persists_the_scroll_size() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &hundred_lines())
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "C-d");
        assert_eq!(caret_line(&rt, v), 3);
        key(&mut r, &rt, &mut d, v, "C-d");
        assert_eq!(caret_line(&rt, v), 6);
    }

    #[tokio::test]
    /// `*` uses the neutral word scanner: on "bar" in `foo.bar`, it searches
    /// for "bar", not letting the neighboring punctuation into the pattern.
    async fn vim_star_uses_the_word_class_scanner_with_punctuation_neighbours() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo.bar baz bar")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "w");
        key(&mut r, &rt, &mut d, v, "w"); // caret to "bar" (4)
        key(&mut r, &rt, &mut d, v, "*");
        assert_eq!(primary_span(&rt, v), (12, 12));
    }

    #[tokio::test]
    /// `.` repeats a text-object change (`diw`) through the same recorder that
    /// motions use, so text objects need no special casing.
    async fn vim_dot_repeats_diw() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo bar baz")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), " bar baz");
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "bar baz");
    }

    #[tokio::test]
    /// `.` repeats `dW` (a WORD-class motion) at the current cursor.
    async fn vim_dot_repeats_d_capital_w() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aa.bb cc.dd ee")
            .unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "W");
        assert_eq!(view_text(&rt, v), "cc.dd ee");
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "ee");
    }

    // ── vim ex (docs/keybinding_packages.org) ───────────────────────────

    /// Type an ex line through the `:` prompt and submit it.
    fn ex(r: &mut InputRouter, rt: &LuaRuntime, d: &mut Dispatcher, v: ViewId, line: &str) {
        key(r, rt, d, v, ":");
        ex_rest(r, rt, d, v, line);
    }

    /// Type the rest of an ex line into the prompt already open and submit it.
    fn ex_rest(r: &mut InputRouter, rt: &LuaRuntime, d: &mut Dispatcher, v: ViewId, line: &str) {
        for ch in line.chars() {
            let token = ch.to_string();
            r.feed_key(rt.lua(), d, TEST_CLIENT, v, &token, Some(&token))
                .unwrap();
        }
        r.feed_key(rt.lua(), d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
    }

    fn messages(rt: &LuaRuntime) -> Vec<String> {
        ui_effects(rt)
            .into_iter()
            .filter_map(|e| match e {
                crate::ui::UiEffect::Message(m) | crate::ui::UiEffect::Status(m) => Some(m),
                _ => None,
            })
            .collect()
    }

    /// `:s` without `g` replaces the first match on each line of the range;
    /// with `g`, every match; `%` is the whole buffer.
    #[tokio::test]
    async fn ex_substitute_first_per_line_then_global() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aa\naa\n")
            .unwrap();
        set_state(&rt, v, "normal");
        ex(&mut r, &rt, &mut d, v, "%s/a/b/");
        assert_eq!(view_text(&rt, v), "ba\nba\n");
        ex(&mut r, &rt, &mut d, v, "%s/a/b/g");
        assert_eq!(view_text(&rt, v), "bb\nbb\n");
        // One undo node per substitute.
        assert!(undo(&rt, v));
        assert_eq!(view_text(&rt, v), "ba\nba\n");
    }

    /// A line range limits the substitute; `\1`/`\2` and `&` expand through
    /// the engine's group syntax; the current line is the default range.
    #[tokio::test]
    async fn ex_substitute_honours_ranges_and_groups() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "one two\nthree four\nfive six\n",
        )
        .unwrap();
        set_state(&rt, v, "normal");
        ex(&mut r, &rt, &mut d, v, "2,3s/(\\w+) (\\w+)/\\2 \\1/");
        assert_eq!(view_text(&rt, v), "one two\nfour three\nsix five\n");
        // `.` is the caret's line: `gg` first; `&` is the whole match.
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        ex(&mut r, &rt, &mut d, v, "s/one/[&]/");
        assert_eq!(view_text(&rt, v), "[one] two\nfour three\nsix five\n");
        // `$` addresses the last line; `'a` a mark.
        ex(&mut r, &rt, &mut d, v, "$s/six/6/");
        assert_eq!(view_text(&rt, v), "[one] two\nfour three\n6 five\n");
    }

    /// The view the last layout focused, or `v` when nothing was laid out.
    fn focused(rt: &LuaRuntime, v: ViewId) -> ViewId {
        drain_layouts(rt).pop().map_or(v, |layout| layout.1)
    }

    /// A vim runtime holding `text`, in normal state with the caret at the
    /// start.
    fn vim_with(text: &str) -> (LuaRuntime, Dispatcher, InputRouter, ViewId) {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, text).unwrap();
        set_state(&rt, v, "normal");
        move_to_start(&rt, v);
        let _ = ui_effects(&rt);
        (rt, d, r, v)
    }

    /// `/foo`, then `:%s//<replacement>/g`. A pattern reused from `/` is
    /// literal, and a literal query inserts its replacement verbatim, after
    /// `:s` has already rewritten `&` and `$` into the regex engine's
    /// expansion syntax.
    fn slash_then_substitute(replacement: &str) -> String {
        let (rt, mut d, mut r, v) = vim_with("-\nfoo");
        key(&mut r, &rt, &mut d, v, "/");
        type_line(&mut r, &rt, &mut d, v, "foo");
        ex(&mut r, &rt, &mut d, v, &format!("%s//{replacement}/g"));
        view_text(&rt, v)
    }

    #[tokio::test]
    async fn an_empty_substitute_pattern_after_slash_expands_the_replacement() {
        assert_eq!(slash_then_substitute("[&]"), "-\n[foo]");
    }

    #[tokio::test]
    async fn an_empty_substitute_pattern_after_slash_keeps_a_dollar() {
        assert_eq!(slash_then_substitute("$5"), "-\n$5");
    }

    /// `*` on `...` does not turn into a regex that matches any three-letter
    /// word when `:s` reuses it.
    #[tokio::test]
    async fn an_empty_substitute_pattern_after_star_stays_literal() {
        let (rt, mut d, mut r, v) = vim_with("...\nabc def\nfoo ... bar");
        key(&mut r, &rt, &mut d, v, "*");
        assert_eq!(
            rt.eval::<String>("return iota.search.last.pattern")
                .unwrap(),
            "...",
            "control: `*` stored the punctuation word"
        );
        ex(&mut r, &rt, &mut d, v, "%s//x/g");
        assert_eq!(view_text(&rt, v), "x\nabc def\nfoo x bar");
    }

    /// vim: `*` on a punctuation word searches for it without word boundaries,
    /// so it also finds the run that touches a word.
    #[tokio::test]
    async fn vim_star_finds_a_punctuation_word() {
        let (rt, mut d, mut r, v) = vim_with("...\nabc\nx...y\n...");
        key(&mut r, &rt, &mut d, v, "*");
        assert_eq!(caret_line(&rt, v), 2, "{:?}", messages(&rt));
        key(&mut r, &rt, &mut d, v, "n");
        assert_eq!(caret_line(&rt, v), 3);
        // The last run of `arr[0]` is its bracket, not the whole of it.
        let (rt, mut d, mut r, v) = vim_with("arr[0]\nx");
        press(&mut r, &rt, &mut d, v, &["$", "*"]);
        assert_eq!(
            rt.eval::<String>("return iota.search.last.pattern")
                .unwrap(),
            "]"
        );
    }

    /// `/foo` and `*` step through `Foo` and `FOO` (smart case), and the
    /// pattern reused in `:%s//x/g` replaces the same words.
    #[tokio::test]
    async fn an_empty_substitute_pattern_keeps_smart_case() {
        for search in [&["/", "f", "o", "o", "<cr>"][..], &["*"][..]] {
            let (rt, mut d, mut r, v) = vim_with("foo\nFoo FOO");
            press(&mut r, &rt, &mut d, v, search);
            assert_eq!(caret_line(&rt, v), 1, "control: smart case found `Foo`");
            ex(&mut r, &rt, &mut d, v, "%s//x/g");
            assert_eq!(view_text(&rt, v), "x\nx x", "{search:?}");
        }
        let (rt, mut d, mut r, v) = vim_with("foo\nFoo FOO");
        press(&mut r, &rt, &mut d, v, &["/", "F", "o", "o", "<cr>"]);
        ex(&mut r, &rt, &mut d, v, "%s//x/g");
        assert_eq!(view_text(&rt, v), "foo\nx FOO");
    }

    /// `:&`, a bare `:s` and `&` repeat the last substitution without its
    /// flags; `:&&` keeps them. The expected texts are vim's.
    #[tokio::test]
    async fn vim_repeats_the_last_substitution() {
        for (input, want) in [
            ("&", "XX XX\nXa aa\naa aa\naa aa"),
            ("s", "XX XX\nXa aa\naa aa\naa aa"),
            ("&&", "XX XX\nXX XX\naa aa\naa aa"),
            ("s g", "XX XX\nXX XX\naa aa\naa aa"),
            ("&g", "XX XX\nXX XX\naa aa\naa aa"),
            ("& g", "XX XX\nXX XX\naa aa\naa aa"),
            ("&&g", "XX XX\nXa aa\naa aa\naa aa"),
            ("2,3&", "XX XX\nXa aa\nXa aa\naa aa"),
            ("2,4&&", "XX XX\nXX XX\nXX XX\nXX XX"),
        ] {
            let (rt, mut d, mut r, v) = vim_with("aa aa\naa aa\naa aa\naa aa");
            ex(&mut r, &rt, &mut d, v, "s/a/X/g");
            press(&mut r, &rt, &mut d, v, &["j", "0"]);
            ex(&mut r, &rt, &mut d, v, input);
            assert_eq!(view_text(&rt, v), want, ":{input}: {:?}", messages(&rt));
        }
        let (rt, mut d, mut r, v) = vim_with("aa aa\naa aa");
        ex(&mut r, &rt, &mut d, v, "s/a/X/g");
        press(&mut r, &rt, &mut d, v, &["j", "0", "&"]);
        assert_eq!(view_text(&rt, v), "XX XX\nXa aa");
        // The pattern is the last substitution's, not the last search's.
        press(&mut r, &rt, &mut d, v, &["/", "z", "<cr>", "&"]);
        assert_eq!(view_text(&rt, v), "XX XX\nXX aa");
    }

    #[tokio::test]
    async fn vim_substitution_repeat_errors_and_case_flags() {
        let (rt, mut d, mut r, v) = vim_with("aa\naa");
        let mut said = |input: &str| {
            let _ = ui_effects(&rt);
            ex(&mut r, &rt, &mut d, v, input);
            (messages(&rt).join("; "), view_text(&rt, v))
        };
        let (message, text) = said("&");
        assert!(message.contains("E33:"), "{message}");
        assert_eq!(text, "aa\naa");
        // A case flag belongs to the substitution it was given to.
        assert_eq!(said("s/A/X/i").1, "Xa\naa");
        assert!(said("s").0.contains("E486:"));
        assert!(said("si").0.contains("unknown command: si"));
        assert_eq!(said("s i").1, "XX\naa");
        assert_eq!(said("2&&").1, "XX\nXa");
        assert!(said("&x").0.contains("E488:"));
        assert!(said("s x").0.contains("E146:"));
    }

    #[tokio::test]
    async fn an_empty_substitute_pattern_after_slash_stays_literal() {
        let (rt, mut d, mut r, v) = vim_with("-\na.b aXb a.b");
        key(&mut r, &rt, &mut d, v, "/");
        type_line(&mut r, &rt, &mut d, v, "a.b");
        ex(&mut r, &rt, &mut d, v, "%s//x/g");
        assert_eq!(view_text(&rt, v), "-\nx aXb x");
    }

    fn line_text(rt: &LuaRuntime, v: ViewId, n: usize) -> String {
        view_text(rt, v).lines().nth(n).unwrap_or("").to_owned()
    }

    /// Run `R X <mid> Y <esc>` on the first of two equal lines, then `.` on
    /// the second.
    fn replace_then_dot(mid: &str) -> (String, String) {
        let (rt, mut d, mut r, v) = vim_with("abcdefgh\nabcdefgh");
        press(&mut r, &rt, &mut d, v, &["R", "X", mid, "Y", "<esc>"]);
        let first = line_text(&rt, v, 0);
        press(&mut r, &rt, &mut d, v, &["j", "0", "."]);
        (first, line_text(&rt, v, 1))
    }

    /// vim's `<Tab>` in replace mode overwrites one character.
    #[tokio::test]
    async fn vim_replace_mode_tab_types_over_and_repeats() {
        let (first, second) = replace_then_dot("<tab>");
        assert_eq!(first, "X\tYdefgh");
        assert_eq!(second, first);
    }

    #[tokio::test]
    async fn vim_replace_mode_del_repeats() {
        let (first, second) = replace_then_dot("<del>");
        assert_eq!(first, "XYdefgh", "control: <del> removed `b`");
        assert_eq!(second, first);
    }

    /// A caret key ends the repeatable run: `.` must not type both halves side
    /// by side.
    #[tokio::test]
    async fn vim_replace_mode_arrow_ends_the_repeatable_run() {
        let (first, second) = replace_then_dot("<right>");
        assert_eq!(first, "XbYdefgh", "control: the caret moved");
        assert_eq!(second, "abcdefgh");
    }

    /// A forward delete is replayed between the texts it was made between.
    #[tokio::test]
    async fn vim_dot_repeats_a_forward_delete_in_an_insert_session() {
        let (rt, mut d, mut r, v) = vim_with("ab\ncd\nab\ncd");
        press(
            &mut r,
            &rt,
            &mut d,
            v,
            &["R", "X", "Y", "<del>", "Z", "<esc>"],
        );
        assert_eq!(view_text(&rt, v), "XYZd\nab\ncd");
        press(&mut r, &rt, &mut d, v, &["j", "0", "."]);
        assert_eq!(view_text(&rt, v), "XYZd\nXYZd");
        let (rt, mut d, mut r, v) = vim_with("abcd\nabcd");
        let session = ["i", "X", "Z", "<del>", "<bs>", "Y", "<esc>", "j", "0", "."];
        press(&mut r, &rt, &mut d, v, &session);
        assert_eq!(view_text(&rt, v), "XYbcd\nXYbcd");
    }

    /// The `n` flag counts without editing; a pattern with no match reports
    /// vim's E486; a range before a rangeless command reports E481.
    #[tokio::test]
    async fn ex_substitute_count_flag_and_errors() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a a\na\n")
            .unwrap();
        set_state(&rt, v, "normal");
        let _ = ui_effects(&rt);
        ex(&mut r, &rt, &mut d, v, "%s/a/x/gn");
        assert_eq!(view_text(&rt, v), "a a\na\n");
        assert!(
            messages(&rt).iter().any(|m| m == "3 matches on 2 lines"),
            "count message missing"
        );
        ex(&mut r, &rt, &mut d, v, "s/zzz/y/");
        assert!(messages(&rt).iter().any(|m| m.starts_with("E486")));
        ex(&mut r, &rt, &mut d, v, "3split");
        assert!(messages(&rt).iter().any(|m| m.starts_with("E481")));
    }

    /// `:N` lands on line N's first non-blank; `:$` on the last line.
    #[tokio::test]
    async fn ex_bare_range_goes_to_the_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a\n  b\nc\n")
            .unwrap();
        set_state(&rt, v, "normal");
        ex(&mut r, &rt, &mut d, v, "2");
        assert_eq!(caret_line(&rt, v), 1);
        set_state(&rt, v, "insert");
        key(&mut r, &rt, &mut d, v, "X");
        assert_eq!(view_text(&rt, v), "a\n  Xb\nc\n");
        set_state(&rt, v, "normal");
        // `$` is vim's last line: the one holding `c`, not the rope's empty
        // line after the trailing newline.
        ex(&mut r, &rt, &mut d, v, "$");
        assert_eq!(caret_line(&rt, v), 2);
        // A bare `N,M` lands on M.
        ex(&mut r, &rt, &mut d, v, "1,2");
        assert_eq!(caret_line(&rt, v), 1);
    }

    /// `:` from visual mode ends the selection and opens the line as
    /// `:'<,'>`, so what is typed next applies to the selected lines; the
    /// command runs in normal mode with one caret.
    #[tokio::test]
    async fn ex_from_visual_opens_the_line_on_the_selected_lines() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aa\naa\naa\naa\n")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["g", "g", "j", "v", "j"] {
            key(&mut r, &rt, &mut d, v, t); // lines 1-2, charwise
        }
        let _ = ui_effects(&rt);
        key(&mut r, &rt, &mut d, v, ":");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        // The visual state's exit hook clears the status *after* the
        // command body, so the echo must be what is showing at the end.
        assert_eq!(
            messages(&rt).last().map(String::as_str),
            Some(":'<,'>"),
            "the line opens as :'<,'> and stays shown"
        );
        ex_rest(&mut r, &rt, &mut d, v, "s/a/b/g");
        assert_eq!(view_text(&rt, v), "aa\nbb\nbb\naa\n");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        assert_eq!(cursor_count(&rt, v), 1);
    }

    /// The same from visual-line and visual-block: the range is the lines
    /// the selection or the rectangle spans.
    #[tokio::test]
    async fn ex_from_visual_line_and_block_takes_their_lines() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aa\naa\naa\naa\n")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["g", "g", "V", "j"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        ex(&mut r, &rt, &mut d, v, "s/a/b/");
        assert_eq!(view_text(&rt, v), "ba\nba\naa\naa\n");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        for t in ["g", "g", "j", "j", "C-v", "j"] {
            key(&mut r, &rt, &mut d, v, t); // rows 2-3
        }
        ex(&mut r, &rt, &mut d, v, "s/a/b/");
        assert_eq!(view_text(&rt, v), "ba\nba\nba\nba\n");
        assert_eq!(cursor_count(&rt, v), 1);
    }

    /// `'<` and `'>` address the last visual selection after it has ended,
    /// as ex addresses and as jump targets. A charwise selection is
    /// half-open in the engine, so `'>` is the line holding its last byte:
    /// `v` on an empty line selects that line's newline and stays there.
    #[tokio::test]
    async fn visual_marks_address_the_last_selection() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aa\naa\naa\n")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["g", "g", "v", "j", "<esc>"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        ex(&mut r, &rt, &mut d, v, "'<,'>s/a/b/");
        assert_eq!(view_text(&rt, v), "ba\nba\naa\n");
        ex(&mut r, &rt, &mut d, v, "'>");
        assert_eq!(caret_line(&rt, v), 1);
        key(&mut r, &rt, &mut d, v, "G");
        assert_eq!(caret_line(&rt, v), 2);
        key(&mut r, &rt, &mut d, v, "'");
        key(&mut r, &rt, &mut d, v, "<");
        assert_eq!(caret_line(&rt, v), 0);

        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aa\n\nbb\n")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["g", "g", "j", "v"] {
            key(&mut r, &rt, &mut d, v, t);
        }
        ex(&mut r, &rt, &mut d, v, "s/^/x/");
        assert_eq!(view_text(&rt, v), "aa\nx\nbb\n");
    }

    /// `gv` reselects a visual-block rectangle too, and `<esc>` out of one
    /// records it like the other shapes do.
    #[tokio::test]
    async fn vim_gv_reselects_the_last_block() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcd\nefgh\nijkl")
            .unwrap();
        set_state(&rt, v, "normal");
        for t in ["g", "g", "0", "C-v", "l", "j", "<esc>"] {
            key(&mut r, &rt, &mut d, v, t); // cols 0-1 × rows 0-1
        }
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        assert_eq!(cursor_count(&rt, v), 1);
        key(&mut r, &rt, &mut d, v, "G");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "v");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "visual-block");
        assert_eq!(cursor_count(&rt, v), 2);
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_text(&rt, v), "cd\ngh\nijkl");
    }

    /// `:q!` leaves at once; `:noh` clears the search highlight.
    #[tokio::test]
    async fn ex_q_bang_and_noh() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        rt.exec(r#"iota.command.define("search-clear", function() _G.cleared = true end)"#)
            .unwrap();
        ex(&mut r, &rt, &mut d, v, "noh");
        assert!(rt.eval::<bool>("return cleared == true").unwrap());
        let _ = ui_effects(&rt);
        ex(&mut r, &rt, &mut d, v, "q!");
        assert!(
            ui_effects(&rt)
                .iter()
                .any(|e| matches!(e, crate::ui::UiEffect::Quit))
        );
    }

    // ── Windows: close-others and directional focus ────────────────────

    /// `close-others` collapses the tree to the focused window (emacs's
    /// `C-x 1`, vim's `C-w o`).
    #[tokio::test]
    async fn close_others_keeps_only_the_focused_window() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "C-w");
        key(&mut r, &rt, &mut d, v, "s");
        let (_, second, _) = last_layout(&rt);
        key(&mut r, &rt, &mut d, second, "C-w");
        key(&mut r, &rt, &mut d, second, "v");
        let (_, third, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 3);
        cmd(&mut r, &rt, &mut d, third, "close-others", &[]);
        let (_, focused, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 1);
        assert_eq!(focused, third);
    }

    /// Directional focus picks the neighbor beyond the focused rect's edge
    /// (a vsplit puts the new window on the left, so `right` reaches the
    /// original); a direction with no neighbor is a no-op.
    #[tokio::test]
    async fn focus_direction_reaches_the_neighbour_and_ignores_empty_directions() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "C-w");
        key(&mut r, &rt, &mut d, v, "v");
        let (_, left, _) = last_layout(&rt);
        assert_ne!(left, v);
        cmd(&mut r, &rt, &mut d, left, "focus-direction", &["right"]);
        let (_, focused, _) = last_layout(&rt);
        assert_eq!(focused, v);
        cmd(&mut r, &rt, &mut d, v, "focus-direction", &["up"]);
        assert!(
            drain_layouts(&rt).is_empty(),
            "no neighbour above: no layout emitted"
        );
        cmd(&mut r, &rt, &mut d, v, "focus-direction", &["left"]);
        let (_, focused, _) = last_layout(&rt);
        assert_eq!(focused, left);
    }

    // ── Edits checked against Neovim ─────────────────────────────────────
    // The expected text and carets of these tables are what Neovim leaves for
    // the same keys (`startofline`, `noautoindent`, `nofixendofline`).

    /// Put `text` in the buffer with one caret at each of `carets`, in normal
    /// state.
    fn seed_carets(
        rt: &LuaRuntime,
        r: &mut InputRouter,
        d: &mut Dispatcher,
        v: ViewId,
        text: &str,
        carets: &[usize],
    ) {
        if !text.is_empty() {
            r.feed_text(rt.lua(), d, TEST_CLIENT, v, text).unwrap();
        }
        set_state(rt, v, "normal");
        let list: Vec<String> = carets.iter().map(usize::to_string).collect();
        rt.exec(&format!(
            "iota.command.define('seed-carets', function(ctx)\n\
               local sels = {{}}\n\
               for i, at in ipairs({{ {} }}) do sels[i] = {{ anchor = at, head = at }} end\n\
               ctx.view:set_selections(sels)\n\
             end)",
            list.join(", ")
        ))
        .unwrap();
        cmd(r, rt, d, v, "seed-carets", &[]);
    }

    /// Feed `sequence`, vim-style: one key per character, `<…>` one key.
    fn feed_sequence(
        rt: &LuaRuntime,
        r: &mut InputRouter,
        d: &mut Dispatcher,
        v: ViewId,
        sequence: &str,
    ) {
        let mut rest = sequence;
        while let Some(c) = rest.chars().next() {
            let len = match rest.find('>') {
                Some(end) if c == '<' => end + 1,
                _ => c.len_utf8(),
            };
            let (token, tail) = rest.split_at(len);
            let token = match token {
                "<space>" => " ",
                "<M-r>" => "M-r",
                other => other,
            };
            let text = (len == c.len_utf8()).then_some(token);
            r.feed_key(rt.lua(), d, TEST_CLIENT, v, token, text)
                .unwrap();
            rest = tail;
        }
    }

    fn caret_offsets(rt: &LuaRuntime, v: ViewId) -> Vec<usize> {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(v).unwrap();
        let buffer = editor.buffer(view.buffer_id()).unwrap();
        view.cursors()
            .iter()
            .map(|c| c.head_offset(buffer).unwrap())
            .collect()
    }

    /// Run `(keys, text, expected text, expected caret)` rows from a caret at
    /// the start of the buffer, reporting every row that differs.
    async fn check_nvim_rows(rows: &[(&str, &str, &str, usize)]) {
        let mut wrong = Vec::new();
        for (sequence, text, want, caret) in rows {
            let (rt, mut d, mut r, v) = setup();
            seed_carets(&rt, &mut r, &mut d, v, text, &[0]);
            feed_sequence(&rt, &mut r, &mut d, v, sequence);
            let got = (view_text(&rt, v), caret_offset(&rt, v));
            if got != ((*want).to_string(), *caret) {
                wrong.push(format!(
                    "{sequence:?} on {text:?}: {got:?}, not {:?}",
                    (want, caret)
                ));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// `cc`, `cj`, `cip` and `Vc` delete what is on their lines and leave one empty line to type on, wherever in the buffer they are.
    #[tokio::test]
    async fn vim_linewise_change_leaves_one_empty_line() {
        check_nvim_rows(&[
            ("jccQ<esc>", "a\nb\nc\n", "a\nQ\nc\n", 2),
            ("GccQ<esc>", "a\nb\nc", "a\nb\nQ", 4),
            ("GccQ<esc>", "a\nb\nc\n", "a\nb\nQ\n", 4),
            ("j3ccQ<esc>", "a\nb\nc\nd\n", "a\nQ\n", 2),
            ("j9ccQ<esc>", "a\nb\nc", "a\nQ", 2),
            ("jcjQ<esc>", "a\nb\nc\nd\n", "a\nQ\nd\n", 2),
            ("jckQ<esc>", "a\nb\nc\nd\n", "Q\nc\nd\n", 0),
            ("GckQ<esc>", "a\nb\nc\nd", "a\nb\nQ", 4),
            ("jcGQ<esc>", "a\nb\nc\nd", "a\nQ", 2),
            ("jcggQ<esc>", "a\nb\nc\nd", "Q\nc\nd", 0),
            ("jcipQ<esc>", "a\n\n\nb\n", "a\nQ\nb\n", 2),
            ("cipQ<esc>", "a\nb\n\nc\n", "Q\n\nc\n", 0),
            ("GcipQ<esc>", "a\n\nb\nc", "a\n\nQ", 3),
            ("VcQ<esc>", "a\nb\n", "Q\nb\n", 0),
            ("jVjcQ<esc>", "a\nb\nc\n", "a\nQ\n", 2),
            ("jVcQ<esc>", "a\nb", "a\nQ", 2),
            ("ccQ<esc>", "", "Q", 0),
            ("ccQ<esc>", "a", "Q", 0),
            ("jccQ<esc>", "a\n\nb\n", "a\nQ\nb\n", 2),
            ("jccQ<esc>jp", "a\nb\nc\n", "a\nQ\nc\nb\n", 6),
            ("j2ccQ<esc>j.", "a\nb\nc\nd\n", "a\nQ\nd\n", 4),
            ("jccQ<esc>u", "a\nb\nc\n", "a\nb\nc\n", 2),
            ("jccñ<esc>", "é\nñandú\nq\n", "é\nñ\nq\n", 3),
            ("jccQ<esc>", "a\r\nb\r\nc\r\n", "a\r\nQ\r\nc\r\n", 3),
            ("GccQ<esc>", "a\r\nb", "a\r\nQ", 3),
            ("jcjQ<esc>", "a\r\nb\r\nc\r\n", "a\r\nQ\r\n", 3),
        ])
        .await;
    }

    /// `x`, `cl`, `dw`, `daw` and a characterwise paste never take or cross a newline, whatever their count.
    #[tokio::test]
    async fn vim_character_edits_stay_on_their_line() {
        check_nvim_rows(&[
            ("$x", "ab\ncd\n", "a\ncd\n", 0),
            ("$xx", "ab\ncd\n", "\ncd\n", 0),
            ("9x", "ab\ncd\n", "\ncd\n", 0),
            ("l9x", "abc\nd", "a\nd", 0),
            ("x", "\nab\n", "\nab\n", 0),
            ("yljxp", "ab\n\ncd\n", "ab\na\ncd\n", 3),
            ("$dl", "ab\ncd\n", "a\ncd\n", 0),
            ("9dl", "ab\ncd\n", "\ncd\n", 0),
            ("$clQ<esc>", "ab\ncd\n", "aQ\ncd\n", 1),
            ("l5clQ<esc>", "abc\nd\n", "aQ\nd\n", 1),
            ("wdw", "ab cd\nef\n", "ab \nef\n", 2),
            ("wdw", "ab cd  \n  ef\n", "ab \n  ef\n", 2),
            ("w2dw", "ab cd\nef gh\n", "ab gh\n", 3),
            ("wdW", "ab c.d\nef\n", "ab \nef\n", 2),
            ("Gwdw", "a\nb c", "a\nb ", 3),
            ("wdaw", "ab cd\nef\n", "ab\nef\n", 1),
            ("wdiw", "ab cd\nef\n", "ab \nef\n", 2),
            ("daw", "ab\nef\n", "\nef\n", 0),
            ("jdiw", "ab\n\ncd\n", "ab\n\ncd\n", 3),
            ("daw", "  ab\ncd\n", "\ncd\n", 0),
            ("lldaw", "ab  \n  cd ef\n", "ab ef\n", 2),
            ("yl$p", "ab\ncd\n", "aba\ncd\n", 2),
            ("yljp", "ab\n\ncd\n", "ab\na\ncd\n", 3),
            ("ylGp", "ab\ncd", "ab\ncad", 4),
            ("$xp", "ab\ncd\n", "ab\ncd\n", 1),
            ("vjyP", "ab\ncd\nef\n", "ab\ncab\ncd\nef\n", 0),
            ("$xj.", "abc\ndef\n", "ab\ndf\n", 4),
            ("9xu", "ab\ncd\n", "ab\ncd\n", 0),
            ("$x", "aé\nñ\n", "a\nñ\n", 0),
            ("$x", "ae\u{301}\nb\n", "a\nb\n", 0),
            ("$x", "ab\r\ncd\r\n", "a\r\ncd\r\n", 0),
            ("9x", "ab\r\ncd\r\n", "\r\ncd\r\n", 0),
            ("wdw", "ab cd\r\nef\r\n", "ab \r\nef\r\n", 2),
            ("x", "", "", 0),
            ("D", "\nab\n", "\nab\n", 0),
            ("yljDp", "ab\n\ncd\n", "ab\na\ncd\n", 3),
        ])
        .await;
    }

    /// A normal-state caret stops on its line's last character, whichever command brought it there; insert and visual reach past it.
    #[tokio::test]
    async fn vim_normal_caret_rests_on_the_last_character() {
        check_nvim_rows(&[
            ("$", "abc\nd\n", "abc\nd\n", 2),
            ("9l", "abc\nd\n", "abc\nd\n", 2),
            ("$j", "abc\nd\n", "abc\nd\n", 4),
            ("w", "abc", "abc", 2),
            ("ww", "ab cd\n", "ab cd\n", 4),
            ("}", "a\nbc\n", "a\nbc\n", 3),
            ("j$", "ab\n\nc\n", "ab\n\nc\n", 3),
            ("$x", "abc", "ab", 1),
            ("wD", "ab cd\n", "ab \n", 2),
            ("$<space>", "ab\ncd\n", "ab\ncd\n", 3),
            ("j<bs>", "ab\ncd\n", "ab\ncd\n", 1),
            ("AQ<esc>", "abc\nd\n", "abcQ\nd\n", 3),
            ("$iQ<esc>", "abc\nd\n", "abQc\nd\n", 2),
            ("$vd", "abc\nd\n", "ab\nd\n", 1),
            ("v$d", "ab\ncd\n", "cd\n", 0),
            ("9l", "añé\nd\n", "añé\nd\n", 3),
            ("$", "ae\u{301}\nd\n", "ae\u{301}\nd\n", 1),
            ("$", "ab\r\ncd\r\n", "ab\r\ncd\r\n", 1),
            ("j", "ab\n", "ab\n", 0),
            ("G", "ab\ncd\n", "ab\ncd\n", 3),
            ("$xu", "abc\n", "abc\n", 2),
        ])
        .await;
    }

    /// A match at a line's end is stepped past from the character the caret settled on, and the caret after `:s` repeats the search without selecting.
    #[tokio::test]
    async fn vim_search_repeats_past_a_match_at_the_line_end() {
        check_nvim_rows(&[
            ("/<M-r>$<cr>x", "ab\ncd\n\nef\n", "a\ncd\n\nef\n", 0),
            ("/<M-r>$<cr>nx", "ab\ncd\n\nef\n", "ab\nc\n\nef\n", 3),
            ("/<M-r>$<cr>2n", "ab\ncd\n\nef\n", "ab\ncd\n\nef\n", 6),
            ("/<M-r>$<cr>nnnx", "ab\ncd\n\nef\n", "ab\ncd\n\ne\n", 7),
            ("/<M-r>$<cr>nnNx", "ab\ncd\n\nef\n", "ab\nc\n\nef\n", 3),
            ("$/<M-r>$<cr>x", "ab\ncd\n", "ab\nc\n", 3),
            ("/<M-r>b$<cr>nx", "ab\ncb\n", "ab\nc\n", 3),
            (":s/a/x/<cr>nx", "a b\na c\n", "x b\n c\n", 4),
        ])
        .await;
    }

    /// A linewise yank or delete keeps an empty first line, an over-long count stops at the last line without its newline, and the caret rests on the last line that is left.
    #[tokio::test]
    async fn vim_linewise_registers_and_rest() {
        check_nvim_rows(&[
            ("j2yyp", "ab\n\ncd\n", "ab\n\n\ncd\ncd\n", 4),
            ("jyyp", "ab\n\ncd\n", "ab\n\n\ncd\n", 4),
            ("jyjp", "ab\n\ncd\n", "ab\n\n\ncd\ncd\n", 4),
            ("jdjp", "a\n\n\nb\n", "a\nb\n\n\n", 4),
            ("jdipp", "a\n\n\nb\n", "a\nb\n\n\n", 4),
            ("jVjyp", "ab\n\ncd\n", "ab\n\n\ncd\ncd\n", 4),
            ("j2ddu", "ab\n\ncd\n", "ab\n\ncd\n", 3),
            ("Gdd", "a\nb\n", "a\n", 0),
            ("Gdd", "a\nb", "a", 0),
            ("Gdd", "  a\nb\n", "  a\n", 2),
            ("jd9d", "a\nb\nc\n", "a\n", 0),
            ("9dd", "a\nb\n", "", 0),
            ("9dd", "a\nb", "", 0),
            ("G2dd", "a\nb\n", "a\nb\n", 2),
            ("dj", "a\n", "a\n", 0),
            ("Gdd", "a\n\nb", "a\n", 2),
            ("dd", "", "", 0),
            ("ddp", "a\n", "\na\n", 1),
            ("ddp", "a\nb", "b\na", 2),
            ("GddP", "a\nb", "b\na", 0),
            ("jdd", "a\r\nb\r\n", "a\r\n", 0),
            ("jdd", "a\r\nb", "a", 0),
            ("ddp", "a\r\nb\r\n", "b\r\na\r\n", 3),
            ("yyp", "a\r\nb", "a\r\na\r\nb", 3),
            ("j2yyp", "ab\r\n\r\ncd\r\n", "ab\r\n\r\n\r\ncd\r\ncd\r\n", 6),
            ("lyyp", "é\nñ", "é\né\nñ", 3),
            ("dw", "\nab\n", "ab\n", 0),
            ("d}", "a\nb\n\nc\n", "\nc\n", 0),
            ("ld}", "ab\nc\n\nd\n", "a\n\nd\n", 0),
            ("jdb", "ab\ncd\n", "cd\n", 0),
            ("dc", "a\nb\n", "a\nb\n", 0),
            ("yd", "a\nb\n", "a\nb\n", 0),
            ("cfzQ<esc>", "ab\nc\n", "ab\nc\n", 0),
        ])
        .await;
    }

    /// Visual includes the characters under both ends, measures motions from the true caret, and moves the grown side when the caret crosses the anchor.
    #[tokio::test]
    async fn vim_visual_covers_both_ends() {
        check_nvim_rows(&[
            ("wved", "abc def\n", "abc \n", 3),
            ("ved", "abc def ghi\n", " def ghi\n", 0),
            ("vwd", "abc def ghi\n", "ef ghi\n", 0),
            ("vwwd", "abc def ghi\n", "hi\n", 0),
            ("wevbd", "abc def ghi\n", "abc  ghi\n", 4),
            ("wevhd", "abc def ghi\n", "abc d ghi\n", 5),
            ("wevhhd", "abc def ghi\n", "abc  ghi\n", 4),
            ("wvbd", "abc def ghi\n", "ef ghi\n", 0),
            ("wvbwd", "abc def ghi\n", "abc ef ghi\n", 4),
            ("wvhlld", "abc def ghi\n", "abc f ghi\n", 4),
            ("wvbbd", "abc def ghi\n", "ef ghi\n", 0),
            ("vipJ", "a\nb\n\nc\n", "a b\n\nc\n", 1),
            ("vipd", "a\nb\n\nc\n", "\nc\n", 0),
            ("vipcQ<esc>", "a\nb\n\nc\n", "Q\n\nc\n", 0),
            ("vjJ", "a\nb\nc\n", "a b\nc\n", 1),
            ("vkJ", "a\nb\nc\n", "a b\nc\n", 1),
            ("llvjd", "abc\nx\ndef\n", "abdef\n", 2),
            ("v$d", "ab\ncd\n", "cd\n", 0),
            ("lvjd", "ab\ncd\nef\n", "a\nef\n", 0),
            ("jv$d", "ab\ncd\n", "ab\n\n", 3),
            ("jv$d", "ab\ncd", "ab\n", 3),
            ("jvd", "a\n\nb\n", "a\nb\n", 2),
            ("ve<esc>x", "abc def\n", "ab def\n", 2),
            ("wvb<esc>x", "abc def\n", "bc def\n", 0),
            ("vfcd", "abcd c\n", "d c\n", 0),
            ("vtcd", "abcd c\n", "cd c\n", 0),
            ("$vFbd", "abcd c\n", "a\n", 0),
            ("wvecQ<esc>", "abc def\n", "abc Q\n", 4),
            ("vldj.", "abc\ndef\n", "c\nf\n", 2),
            ("vjVd", "a\nb\nc\n", "c\n", 0),
            ("viwd", "ab cd\n", " cd\n", 0),
            ("lvhd", "ñéa\n", "a\n", 0),
            ("vld", "e\u{301}e\u{301}x\n", "x\n", 0),
            ("$vhd", "ae\u{301}b\n", "a\n", 0),
            ("v$d", "ab\r\ncd\r\n", "cd\r\n", 0),
            ("vd", "", "", 0),
        ])
        .await;
    }

    /// The same commands under several carets: every caret's edit is applied,
    /// one undo takes them all back, and the command applies once for carets
    /// that share a line or a word.
    #[tokio::test]
    async fn vim_line_and_character_edits_hold_for_every_caret() {
        type Row<'a> = (&'a str, &'a str, &'a [usize], &'a str, &'a [usize]);
        let rows: &[Row] = &[
            ("ccQ<esc>", "a\nb\nc\n", &[0, 4], "Q\nb\nQ\n", &[0, 4]),
            ("ccQ<esc>", "a\nb\nc", &[2, 4], "a\nQ\nQ", &[2, 4]),
            ("ccQ<esc>", "ab\nc", &[0, 1], "Q\nc", &[0]),
            ("dd", "a\nb\nc", &[2, 4], "a", &[0]),
            ("dd", "a\nb\nc\n", &[0, 4], "b\n", &[0]),
            ("dd", "a\n\nb\n\n", &[2, 5], "a\nb\n", &[2]),
            ("2dd", "a\nb\nc\nd\n", &[0, 2], "d\n", &[0]),
            ("x", "ab\ncd\n", &[1, 4], "a\nc\n", &[0, 2]),
            ("5x", "abcd\nef\n", &[1, 2], "a\nef\n", &[0]),
            ("dw", "ab cd\nef gh\n", &[3, 9], "ab \nef \n", &[2, 6]),
            ("$", "abc\nd\n\n", &[0, 4, 6], "abc\nd\n\n", &[2, 4, 6]),
            ("l", "ab\ncd\n", &[0, 3], "ab\ncd\n", &[1, 4]),
            ("yyp", "a\nb\n", &[0, 2], "a\na\nb\nb\n", &[2, 6]),
            ("yiwP", "ab cd\n", &[0, 1], "abab cd\n", &[1]),
            ("ved", "ab cd\nef gh\n", &[0, 6], " cd\n gh\n", &[0, 4]),
            ("evbd", "ab cd\nef gh\n", &[0, 6], " cd\n gh\n", &[0, 4]),
            ("vj<esc>", "ab\ncd\nef\n", &[0, 3], "ab\ncd\nef\n", &[3, 6]),
        ];
        let mut wrong = Vec::new();
        for (sequence, text, carets, want, rest) in rows {
            let (rt, mut d, mut r, v) = setup();
            seed_carets(&rt, &mut r, &mut d, v, text, carets);
            feed_sequence(&rt, &mut r, &mut d, v, sequence);
            let got = (view_text(&rt, v), caret_offsets(&rt, v));
            if got != ((*want).to_string(), rest.to_vec()) {
                wrong.push(format!(
                    "{sequence:?} on {text:?} at {carets:?}: {got:?}, not {:?}",
                    (want, rest)
                ));
            }
            if want != text {
                key(&mut r, &rt, &mut d, v, "u");
                let back = view_text(&rt, v);
                if back != *text {
                    wrong.push(format!(
                        "{sequence:?} on {text:?} at {carets:?}: one undo leaves {back:?}"
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// A cut that takes nothing leaves the registers alone, a linewise one
    /// holds an empty first line, and a register's line breaks are `\n`
    /// whatever the buffer's are.
    #[tokio::test]
    async fn vim_registers_hold_what_was_taken() {
        for (sequence, text, want) in [
            ("yljx", "ab\n\ncd\n", "a"),
            ("yljD", "ab\n\ncd\n", "a"),
            ("j2dd", "ab\n\ncd\n", "\ncd"),
            ("Gdd", "ab\n\ncd", "cd"),
            ("j9dd", "a\nb\nc\n", "b\nc"),
            ("jcc<esc>", "a\nb\nc\n", "b"),
            ("vipcQ<esc>", "a\nb\n\nc\n", "a\nb"),
            ("2dd", "a\r\nb\r\n", "a\nb"),
            ("v$y", "ab\ncd\n", "ab\n"),
            ("Gv$y", "ab\ncd\n", "cd"),
        ] {
            let (rt, mut d, mut r, v) = setup();
            seed_carets(&rt, &mut r, &mut d, v, text, &[0]);
            feed_sequence(&rt, &mut r, &mut d, v, sequence);
            let got: String = rt.eval(r#"return iota.register.get('"')[1]"#).unwrap();
            assert_eq!(got, want, "{sequence:?} on {text:?}");
        }
    }

    /// Typing past a final newline leaves the caret on the empty line below
    /// it, where the next command picks up; motions do not go there.
    #[tokio::test]
    async fn vim_caret_stays_where_a_typed_newline_left_it() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        feed_sequence(&rt, &mut r, &mut d, v, "iab<cr><esc>");
        assert_eq!(caret_offset(&rt, v), 3);
        feed_sequence(&rt, &mut r, &mut d, v, "jicd<esc>");
        assert_eq!(view_text(&rt, v), "ab\ncd");
    }

    /// The caret rule is the vim normal state's `settle` hook: the modeless
    /// packages keep a caret at the end of the line, and a selection another
    /// command makes in normal state is not touched.
    #[tokio::test]
    async fn the_caret_rule_belongs_to_vims_normal_state() {
        for (rt, mut d, mut r, v) in [setup_emacs(), setup_cua()] {
            r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc\nd")
                .unwrap();
            for k in ["<up>", "<end>"] {
                key(&mut r, &rt, &mut d, v, k);
            }
            assert_eq!(caret_offset(&rt, v), 3);
        }
        let (rt, mut d, mut r, v) = setup();
        seed_carets(&rt, &mut r, &mut d, v, "abc\nd\n", &[0]);
        rt.exec("iota.command.define('pick', function(ctx) ctx.view:set_selections({ { anchor = 0, head = 3 } }) end)")
            .unwrap();
        cmd(&mut r, &rt, &mut d, v, "pick", &[]);
        assert_eq!(caret_offset(&rt, v), 3);
    }

    /// A state's `settle` runs after every command that leaves the view in it,
    /// after the entry hook, and not in another state.
    #[tokio::test]
    async fn settle_runs_after_each_command_in_its_state() {
        let (rt, mut d, mut r, v) = setup_cua();
        rt.exec(
            "LOG = {}\n\
             iota.state.define('probe', {\n\
               on_enter = function() LOG[#LOG + 1] = 'enter' end,\n\
               settle = function(ctx) LOG[#LOG + 1] = 'settle ' .. ctx.view:state() end,\n\
               keymaps = { a = { run = function() LOG[#LOG + 1] = 'a' end },\n\
                           q = { run = function(ctx) ctx.view:set_state('insert') end } },\n\
             })\n\
             iota.command.define('go-probe', function(ctx) ctx.view:set_state('probe') end)",
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "go-probe", &[]);
        for k in ["a", "q", "x"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        let log: Vec<String> = rt.eval("return LOG").unwrap();
        assert_eq!(log, ["enter", "settle probe", "a", "settle probe"]);
    }

    /// `:s` matches line by line as vim does: `^` and `$` are line boundaries,
    /// the empty line after a final newline is not one of the lines, only a
    /// spelled `\n` takes a newline, and what `n` counts and `c` offers is what
    /// the plain form replaces.
    #[tokio::test]
    async fn ex_substitute_matches_line_by_line_in_all_three_forms() {
        let rows = [
            ("%s/$/!/", "a\nb\n", "a!\nb!\n"),
            ("%s/^/> /", "a\nb\nc\n", "> a\n> b\n> c\n"),
            ("%s/\\s+$//", "a  \nb  \nc\n", "a\nb\nc\n"),
            ("s/\\s+$//", "a  \nb\n", "a\nb\n"),
            ("%s/\\s+$//", "a \n\n\nb \n", "a\n\n\nb\n"),
            ("%s/\\s*$/;/", "a \nb\n", "a;\nb;\n"),
            ("%s/^$/-/", "a\n\nb\n", "a\n-\nb\n"),
            ("%s/$/!/", "a\nb", "a!\nb!"),
            ("%s/$/!/g", "a\nb\n", "a!\nb!\n"),
            ("%s/^/> /g", "a\n\nb", "> a\n> \n> b"),
            ("2,3s/^/> /", "a\nb\nc\nd\n", "a\n> b\n> c\nd\n"),
            ("2,$s/;$//", "a;\nb;\nc;\n", "a;\nb\nc\n"),
            ("s/^/x/", "\n", "x\n"),
            ("s/^/x/", "ab\nc\n", "xab\nc\n"),
            ("%s/^\\s+//", "  a\n\tb\n", "a\nb\n"),
            ("%s/\\n/,/", "a\nb\nc\n", "a,b,c,\n"),
            ("s/\\n//", "a\nb\nc\n", "ab\nc\n"),
            ("%s/a\\nb/x/", "a\nb\na\nb\n", "x\nx\n"),
            ("%s/b\\s*\\n/-/", "b  \n\nc\n", "-\nc\n"),
            ("%s/b[^x]*\\n/-/", "bc\nd\nx\n", "-d\nx\n"),
            ("s/,/, ", "a,b\n", "a, b\n"),
            ("s/,/\\t/", "a,b\n", "a\tb\n"),
            ("s/,/\\r/", "a,b\n", "a\nb\n"),
            ("s/a/$1$$/", "a\n", "$1$$\n"),
            ("s /a/x/", "a\n", "x\n"),
            ("%s/a/x/", "a a\na a\n", "x a\nx a\n"),
            ("%s/a/x/g", "a a\na a\n", "x x\nx x\n"),
            ("%s/$/!/", "a\r\nb\r\n", "a!\r\nb!\r\n"),
            ("%s/;$//", "a;\r\nb;\r\n", "a\r\nb\r\n"),
            ("%s/\\s+$//", "a \r\nb\t\r\n", "a\r\nb\r\n"),
            ("s/,/\\r/", "a,b\r\n", "a\r\nb\r\n"),
            ("%s/a\\nb/x/", "a\r\nb\r\nc\r\n", "x\r\nc\r\n"),
            ("%s/$/ñ/", "aé\n日\n", "aéñ\n日ñ\n"),
            ("%s/.$/x/", "aé\n日\n", "ax\nx\n"),
        ];
        let count = |rt: &LuaRuntime, suffix: &str| -> usize {
            messages(rt)
                .iter()
                .filter(|m| m.contains(suffix))
                .filter_map(|m| m.split(' ').next()?.parse().ok())
                .next_back()
                .unwrap_or(0)
        };
        let mut wrong = Vec::new();
        for (line, text, want) in rows {
            let open = |line: &str| {
                let (rt, mut d, mut r, v) = setup();
                seed_carets(&rt, &mut r, &mut d, v, text, &[0]);
                let _ = ui_effects(&rt);
                ex(&mut r, &rt, &mut d, v, line);
                (rt, d, r, v)
            };
            let (rt, _, _, v) = open(line);
            let replaced = count(&rt, "substitution");
            if view_text(&rt, v) != want {
                wrong.push(format!(
                    ":{line} on {text:?}: {:?}, not {want:?}",
                    view_text(&rt, v)
                ));
            }
            // An unclosed body takes its flags after a closing delimiter.
            let closed = if line.matches('/').count() == 2 {
                format!("{line}/")
            } else {
                line.to_string()
            };
            let (rt, _, _, v) = open(&format!("{closed}n"));
            let counted = count(&rt, "match");
            if counted != replaced || view_text(&rt, v) != text {
                wrong.push(format!(
                    ":{line} on {text:?}: replaced {replaced}, `n` counts {counted}"
                ));
            }
            for answer in ["!", "y"] {
                let (rt, mut d, mut r, v) = open(&format!("{closed}c"));
                let mut asked = 0;
                while state_of(&rt, v) == "replace-pending" {
                    key(&mut r, &rt, &mut d, v, answer);
                    asked += 1;
                }
                if view_text(&rt, v) != want || (answer == "y" && asked != replaced) {
                    wrong.push(format!(
                        ":{line} on {text:?}: `c` and {asked} × {answer:?} leave {:?}",
                        view_text(&rt, v)
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// `:s…/c` keeps to its range at both ends, and to one match a line without
    /// `g`, whichever way each question is answered.
    #[tokio::test]
    async fn ex_substitute_confirm_stays_in_its_range() {
        for (line, answers, want) in [
            ("2,3s/a/x/c", "yy", "a a\nx a\nx a\na a\n"),
            ("2,3s/a/x/gc", "yyyy", "a a\nx x\nx x\na a\n"),
            ("2,3s/a/x/c", "ny", "a a\na a\nx a\na a\n"),
            ("2,3s/a/aaa/gc", "ynyn", "a a\naaa a\naaa a\na a\n"),
            ("2,3s/a/x/c", "yq", "a a\nx a\na a\na a\n"),
        ] {
            let (rt, mut d, mut r, v) = setup();
            seed_carets(&rt, &mut r, &mut d, v, "a a\na a\na a\na a\n", &[0]);
            ex(&mut r, &rt, &mut d, v, line);
            for answer in answers.chars() {
                assert_eq!(state_of(&rt, v), "replace-pending", "{line} {answers}");
                key(&mut r, &rt, &mut d, v, &answer.to_string());
            }
            assert_eq!(state_of(&rt, v), "normal", "{line} {answers}");
            assert_eq!(view_text(&rt, v), want, "{line} {answers}");
        }
    }

    // ── The emacs package (docs/keybinding_packages.org) ─────────────────

    /// The primary caret's byte offset.
    fn caret_offset(rt: &LuaRuntime, v: ViewId) -> usize {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(v).unwrap();
        let buffer = editor.buffer(view.buffer_id()).unwrap();
        view.primary().head_offset(buffer).unwrap()
    }

    /// The emacs package leaves base untouched and defines no `normal` state,
    /// and its prefixes wait forever.
    #[tokio::test]
    async fn emacs_leaves_base_neutral_and_prefixes_wait() {
        let (rt, mut d, mut r, v) = setup_emacs();
        assert!(
            rt.eval::<bool>("return iota.keymap.base['C-x'] == nil")
                .unwrap()
        );
        assert!(
            rt.eval::<bool>("return iota.state.__defs.normal == nil")
                .unwrap()
        );
        assert!(
            rt.eval::<bool>("return iota.state.__defs.insert.timeout == false")
                .unwrap()
        );
        key(&mut r, &rt, &mut d, v, "C-x");
        assert!(has_pending(rt.lua(), v));
        assert!(
            r.next_timeout_deadline(rt.lua()).is_none(),
            "a prefix must not arm a timeout"
        );
        key(&mut r, &rt, &mut d, v, "C-s");
        // `save` on a pathless buffer reads a path: the chord reached it.
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(statuses(&rt).iter().any(|s| s == "Save as: "));
    }

    /// `C-k` at a line's start kills its text, `C-k` again the newline, and
    /// the two append into one kill; `C-y` puts both back.
    #[tokio::test]
    async fn emacs_consecutive_kill_lines_append_and_yank_restores() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo\nthree")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-<");
        key(&mut r, &rt, &mut d, v, "C-k");
        assert_eq!(view_text(&rt, v), "\ntwo\nthree");
        key(&mut r, &rt, &mut d, v, "C-k");
        assert_eq!(view_text(&rt, v), "two\nthree");
        key(&mut r, &rt, &mut d, v, "C-y");
        decline_clipboard(&rt, &mut d);
        assert_eq!(view_text(&rt, v), "one\ntwo\nthree");
        assert_eq!(caret_offset(&rt, v), 4);
        // The kill reached the unnamed register too (cua/vim interop).
        assert_eq!(
            rt.eval::<String>(r#"local s = iota.register.get('"'); return s[1]"#)
                .unwrap(),
            "one\n"
        );
    }

    /// The universal argument: `C-u 3 C-f` moves three, `C-u x` inserts four
    /// x's, `M-2 y` two y's, and a digit typed after `C-u` continues it.
    #[tokio::test]
    async fn emacs_universal_argument_counts_motions_and_self_insert() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdefgh")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-<");
        key(&mut r, &rt, &mut d, v, "C-u");
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "C-f");
        assert_eq!(caret_offset(&rt, v), 3);
        key(&mut r, &rt, &mut d, v, "C-u");
        key(&mut r, &rt, &mut d, v, "x");
        assert_eq!(view_text(&rt, v), "abcxxxxdefgh");
        key(&mut r, &rt, &mut d, v, "M-2");
        key(&mut r, &rt, &mut d, v, "y");
        assert_eq!(view_text(&rt, v), "abcxxxxyydefgh");
        key(&mut r, &rt, &mut d, v, "C-u");
        key(&mut r, &rt, &mut d, v, "1");
        key(&mut r, &rt, &mut d, v, "2");
        key(&mut r, &rt, &mut d, v, "C-b");
        assert_eq!(
            caret_offset(&rt, v),
            0,
            "C-u 1 2 is twelve, clamped at the start"
        );
    }

    /// The mark makes motions extend a region, `C-w` kills it, `C-y` restores
    /// it; `C-x C-x` swaps point and mark.
    #[tokio::test]
    async fn emacs_mark_region_kill_and_yank() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello world")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-<");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "C- ", None)
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-f");
        assert!(rt.eval::<bool>("return true").unwrap());
        rt.exec(r#"iota.command.define("probe", function(ctx) local c = ctx.view:cursors()[1]; _G.sel = { c.anchor, c.head } end)"#).unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        assert_eq!(rt.eval::<Vec<i64>>("return sel").unwrap(), vec![0, 5]);
        key(&mut r, &rt, &mut d, v, "C-x");
        key(&mut r, &rt, &mut d, v, "C-x");
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        assert_eq!(rt.eval::<Vec<i64>>("return sel").unwrap(), vec![5, 0]);
        key(&mut r, &rt, &mut d, v, "C-w");
        assert_eq!(view_text(&rt, v), " world");
        key(&mut r, &rt, &mut d, v, "C-y");
        decline_clipboard(&rt, &mut d);
        assert_eq!(view_text(&rt, v), "hello world");
    }

    /// `M-y` after a yank replaces it with the previous kill; two kills
    /// separated by a motion stay separate entries.
    #[tokio::test]
    async fn emacs_yank_pop_rotates_the_ring() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo\nthree\n")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-<");
        key(&mut r, &rt, &mut d, v, "C-k");
        key(&mut r, &rt, &mut d, v, "C-n");
        key(&mut r, &rt, &mut d, v, "C-k");
        assert_eq!(view_text(&rt, v), "\n\nthree\n");
        key(&mut r, &rt, &mut d, v, "C-y");
        decline_clipboard(&rt, &mut d);
        assert_eq!(view_text(&rt, v), "\ntwo\nthree\n");
        key(&mut r, &rt, &mut d, v, "M-y");
        assert_eq!(view_text(&rt, v), "\none\nthree\n");
        key(&mut r, &rt, &mut d, v, "M-y");
        assert_eq!(view_text(&rt, v), "\ntwo\nthree\n", "the ring wraps");
    }

    /// The commands an init.lua would bind to get several cursors: no shipped
    /// emacs or cua key makes one.
    fn define_cursor_commands(rt: &LuaRuntime) {
        rt.exec(
            r#"
            iota.command.define("cursor-below", function(ctx) iota.cursors.add_below(ctx) end)
            iota.command.define("cursor-above", function(ctx) iota.cursors.add_above(ctx) end)
            "#,
        )
        .unwrap();
    }

    fn press(r: &mut InputRouter, rt: &LuaRuntime, d: &mut Dispatcher, v: ViewId, tokens: &[&str]) {
        for token in tokens {
            key(r, rt, d, v, token);
        }
    }

    #[tokio::test]
    async fn emacs_yank_pop_replaces_the_yank_at_every_cursor() {
        let mut got = Vec::new();
        for (name, downs, adds) in [
            ("primary first", 1, ["cursor-below", "cursor-below"]),
            ("primary middle", 2, ["cursor-above", "cursor-below"]),
            ("primary last", 3, ["cursor-above", "cursor-above"]),
        ] {
            let (rt, mut d, mut r, v) = setup_emacs();
            define_cursor_commands(&rt);
            r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "AAA\nBBB\n1\n2\n3\n")
                .unwrap();
            press(&mut r, &rt, &mut d, v, &["M-<", "C-k", "C-n", "C-k"]);
            assert_eq!(view_text(&rt, v), "\n\n1\n2\n3\n", "{name}: two kills");
            for _ in 0..downs {
                key(&mut r, &rt, &mut d, v, "C-n");
            }
            for add in adds {
                cmd(&mut r, &rt, &mut d, v, add, &[]);
            }
            assert_eq!(caret_heads(&rt, v).len(), 3, "{name}: three carets");
            key(&mut r, &rt, &mut d, v, "C-y");
            decline_clipboard(&rt, &mut d);
            assert_eq!(
                view_text(&rt, v),
                "\n\nBBB1\nBBB2\nBBB3\n",
                "{name}: the yank"
            );
            key(&mut r, &rt, &mut d, v, "M-y");
            let popped = view_text(&rt, v);
            let carets = caret_heads(&rt, v).len();
            press(&mut r, &rt, &mut d, v, &["C-x", "u"]);
            got.push((name, popped, carets, view_text(&rt, v)));
        }
        let want: Vec<_> = ["primary first", "primary middle", "primary last"]
            .into_iter()
            .map(|name| {
                (
                    name,
                    "\n\nAAA1\nAAA2\nAAA3\n".to_owned(),
                    3,
                    "\n\nBBB1\nBBB2\nBBB3\n".to_owned(),
                )
            })
            .collect();
        assert_eq!(got, want, "(where, after M-y, carets, after one undo)");
    }

    /// Several cursors with no configuration: `M-x search-select-all`.
    #[tokio::test]
    async fn emacs_yank_pop_works_on_the_cursors_of_search_select_all() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "AAA\nBBB\nx x x")
            .unwrap();
        press(
            &mut r,
            &rt,
            &mut d,
            v,
            &["M-<", "C-k", "C-n", "C-k", "C-s", "x", "<cr>"],
        );
        cmd(&mut r, &rt, &mut d, v, "search-select-all", &[]);
        assert_eq!(caret_heads(&rt, v).len(), 3, "control: three cursors");
        key(&mut r, &rt, &mut d, v, "C-y");
        decline_clipboard(&rt, &mut d);
        assert_eq!(view_text(&rt, v), "\n\nxBBB xBBB xBBB", "control: the yank");
        key(&mut r, &rt, &mut d, v, "M-y");
        assert_eq!(view_text(&rt, v), "\n\nxAAA xAAA xAAA");
    }

    /// An entry killed with several cursors has a slot for each of them.
    #[tokio::test]
    async fn emacs_yank_pop_gives_each_cursor_its_own_slot() {
        let text = "p1\np2\np3\nq1\nq2\nq3\n";
        let mut got = Vec::new();
        for (name, downs, adds) in [
            ("primary first", 0, ["cursor-below", "cursor-below"]),
            ("primary middle", 1, ["cursor-above", "cursor-below"]),
            ("primary last", 2, ["cursor-above", "cursor-above"]),
        ] {
            let (rt, mut d, mut r, v) = setup_emacs();
            define_cursor_commands(&rt);
            r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, text).unwrap();
            key(&mut r, &rt, &mut d, v, "M-<");
            for _ in 0..downs {
                key(&mut r, &rt, &mut d, v, "C-n");
            }
            for add in adds {
                cmd(&mut r, &rt, &mut d, v, add, &[]);
            }
            press(&mut r, &rt, &mut d, v, &["C-k", "C-n", "C-n", "C-n", "C-k"]);
            assert_eq!(view_text(&rt, v), "\n\n\n\n\n\n", "{name}: two kills");
            key(&mut r, &rt, &mut d, v, "C-y");
            decline_clipboard(&rt, &mut d);
            assert_eq!(view_text(&rt, v), "\n\n\nq1\nq2\nq3\n", "{name}: the yank");
            key(&mut r, &rt, &mut d, v, "M-y");
            let popped = view_text(&rt, v);
            let carets = caret_heads(&rt, v).len();
            press(&mut r, &rt, &mut d, v, &["C-x", "u"]);
            got.push((name, popped, carets, view_text(&rt, v)));
        }
        let want: Vec<_> = ["primary first", "primary middle", "primary last"]
            .into_iter()
            .map(|name| {
                (
                    name,
                    "\n\n\np1\np2\np3\n".to_owned(),
                    3,
                    "\n\n\nq1\nq2\nq3\n".to_owned(),
                )
            })
            .collect();
        assert_eq!(got, want, "(where, after M-y, carets, after one undo)");
    }

    /// The unnamed register's first slot: the text of the last kill.
    fn killed(rt: &LuaRuntime) -> String {
        rt.eval::<String>(r#"local s = iota.register.get('"'); return s[1]"#)
            .unwrap()
    }

    /// Answer a yank's clipboard read as a client that kept what was last
    /// written to it does.
    fn echo_clipboard(rt: &LuaRuntime, d: &mut Dispatcher) {
        let mut held = None;
        for effect in client_requests(rt) {
            match effect {
                crate::client_request::ClientRequestEffect::ClipboardWrite { text, .. } => {
                    held = Some(text);
                }
                crate::client_request::ClientRequestEffect::ClipboardRead { command, .. } => {
                    d.resolve(command, held.clone());
                }
                _ => {}
            }
        }
        d.pump(rt.lua()).unwrap();
    }

    /// One caret per offset, given in ascending order.
    fn place_carets(rt: &LuaRuntime, v: ViewId, at: &[usize]) {
        let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
        let (view, buffer) = editor.view_and_buffer_mut(v).unwrap();
        view.primary().move_to(buffer, at[0]).unwrap();
        for &offset in &at[1..] {
            view.add_cursor(buffer, offset).unwrap();
        }
    }

    fn caret_heads(rt: &LuaRuntime, v: ViewId) -> Vec<usize> {
        let editor = rt.lua().app_data_ref::<Editor>().unwrap();
        let view = editor.view(v).unwrap();
        let buffer = editor.buffer(view.buffer_id()).unwrap();
        view.resolved_cursors(buffer)
            .iter()
            .map(|c| c.head)
            .collect()
    }

    /// A kill taken with an argument ends in a newline and is still charwise:
    /// the yank puts back exactly that text, whether it comes from the ring or
    /// from a client's clipboard.
    #[tokio::test]
    async fn emacs_kill_line_with_an_argument_yanks_back_exactly() {
        let text = "one\ntwo\nthree\nfour\nfive\n";
        for (prefix, lines) in [
            (&["M-1"][..], 1),
            (&["M-2"][..], 2),
            (&["C-u"][..], 4),
            (&["C-u", "3"][..], 3),
        ] {
            for echoed in [false, true] {
                let (rt, mut d, mut r, v) = setup_emacs();
                r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, text).unwrap();
                key(&mut r, &rt, &mut d, v, "M-<");
                for k in prefix {
                    key(&mut r, &rt, &mut d, v, k);
                }
                key(&mut r, &rt, &mut d, v, "C-k");
                let rest: String = text.split_inclusive('\n').skip(lines).collect();
                assert_eq!(view_text(&rt, v), rest, "{prefix:?} C-k");
                key(&mut r, &rt, &mut d, v, "C-y");
                if echoed {
                    echo_clipboard(&rt, &mut d);
                } else {
                    decline_clipboard(&rt, &mut d);
                }
                assert_eq!(view_text(&rt, v), text, "{prefix:?}, echoed: {echoed}");
            }
        }
    }

    /// A clipboard that only echoes a newline-terminated kill adds nothing to
    /// the ring, so `M-y` reaches the kill before it.
    #[tokio::test]
    async fn emacs_an_echoed_line_kill_is_not_a_new_ring_entry() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo\nthree\n")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-<");
        key(&mut r, &rt, &mut d, v, "M-1");
        key(&mut r, &rt, &mut d, v, "C-k");
        key(&mut r, &rt, &mut d, v, "C-n");
        key(&mut r, &rt, &mut d, v, "M-1");
        key(&mut r, &rt, &mut d, v, "C-k");
        assert_eq!(view_text(&rt, v), "two\n");
        key(&mut r, &rt, &mut d, v, "C-y");
        echo_clipboard(&rt, &mut d);
        assert_eq!(view_text(&rt, v), "two\nthree\n");
        key(&mut r, &rt, &mut d, v, "M-y");
        assert_eq!(view_text(&rt, v), "two\none\n");
    }

    /// The argument counts from point, as emacs's does: `M-2 C-k` leaves what
    /// precedes point, `M-0 C-k` kills back to the line start and prepends,
    /// and the prefix keys between two kills do not separate them.
    #[tokio::test]
    async fn emacs_kill_line_argument_is_point_relative() {
        let text = "one\ntwo\nthree\n";
        for (at, keys, left, kill) in [
            (5, &["M-2", "C-k"][..], "one\nt", "wo\nthree\n"),
            (6, &["M-0", "C-k"][..], "one\no\nthree\n", "tw"),
            (5, &["C-k", "M-0", "C-k"][..], "one\n\nthree\n", "two"),
            (
                0,
                &["M-1", "C-k", "M-1", "C-k"][..],
                "three\n",
                "one\ntwo\n",
            ),
        ] {
            let (rt, mut d, mut r, v) = setup_emacs();
            r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, text).unwrap();
            place_carets(&rt, v, &[at]);
            for k in keys {
                key(&mut r, &rt, &mut d, v, k);
            }
            assert_eq!(view_text(&rt, v), left, "{keys:?}");
            assert_eq!(killed(&rt), kill, "{keys:?}");
            key(&mut r, &rt, &mut d, v, "C-y");
            decline_clipboard(&rt, &mut d);
            assert_eq!(view_text(&rt, v), text, "{keys:?}");
        }
    }

    /// Carets whose kills overlap have the union of their kills taken once, as
    /// a single slot that the merged caret yanks back.
    #[tokio::test]
    async fn emacs_overlapping_kills_take_the_text_once() {
        for (keys, text, left) in [
            (&["M-1", "C-k"][..], "abcdef\nxy\n", "axy\n"),
            (&["C-k"][..], "abcdef\nxy\n", "a\nxy\n"),
            (&["M-d"][..], "abcdef xy", "a xy"),
        ] {
            let (rt, mut d, mut r, v) = setup_emacs();
            r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, text).unwrap();
            place_carets(&rt, v, &[1, 3]);
            for k in keys {
                key(&mut r, &rt, &mut d, v, k);
            }
            assert_eq!(view_text(&rt, v), left, "{keys:?}");
            assert_eq!(caret_heads(&rt, v), vec![1], "{keys:?}");
            key(&mut r, &rt, &mut d, v, "C-y");
            decline_clipboard(&rt, &mut d);
            assert_eq!(view_text(&rt, v), text, "{keys:?}");
        }
    }

    /// `<esc> f` is `M-f`; `M-^` joins with one space; `C-t` and `M-u` edit
    /// at point.
    #[tokio::test]
    async fn emacs_esc_meta_join_transpose_and_case() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo\n   bar")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-^");
        assert_eq!(view_text(&rt, v), "foo bar");
        key(&mut r, &rt, &mut d, v, "M-<");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        key(&mut r, &rt, &mut d, v, "f");
        assert_eq!(caret_offset(&rt, v), 3, "<esc> f is forward-word");
        key(&mut r, &rt, &mut d, v, "M-<");
        key(&mut r, &rt, &mut d, v, "C-f");
        key(&mut r, &rt, &mut d, v, "C-t");
        assert_eq!(view_text(&rt, v), "ofo bar");
        key(&mut r, &rt, &mut d, v, "M-<");
        key(&mut r, &rt, &mut d, v, "M-u");
        assert_eq!(view_text(&rt, v), "OFO bar");
        assert_eq!(caret_offset(&rt, v), 3);
    }

    /// The case commands take accented letters as part of the word and map
    /// case by Unicode; point ends past the word whatever its new length.
    #[tokio::test]
    async fn emacs_case_commands_map_unicode_words() {
        for (chord, text, word) in [
            ("M-c", "été chaud", "Été"),
            ("M-c", "ÉCOLE chaud", "École"),
            ("M-u", "été chaud", "ÉTÉ"),
            ("M-l", "ÉTÉ CHAUD", "été"),
            ("M-u", "straße x", "STRASSE"),
            ("M-l", "\u{130}S x", "i\u{307}s"),
            ("M-c", "ΟΔΟΣ x", "Οδος"),
            ("M-c", "ßA x", "Ssa"),
            ("M-c", "“hELLO” x", "“Hello”"),
            ("M-c", "1ST x", "1st"),
        ] {
            let (rt, mut d, mut r, v) = setup_emacs();
            r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, text).unwrap();
            key(&mut r, &rt, &mut d, v, "M-<");
            key(&mut r, &rt, &mut d, v, chord);
            let rest = &text[text.find(' ').unwrap()..];
            assert_eq!(view_text(&rt, v), format!("{word}{rest}"), "{chord} {text}");
            assert_eq!(caret_offset(&rt, v), word.len(), "{chord} {text}");
        }
    }

    /// Several words and several carets are one undo step, and a caret lands
    /// after its own word even where the next caret's text begins there.
    #[tokio::test]
    async fn emacs_case_commands_keep_every_caret_in_one_undo() {
        for (keys, text, at, want, heads) in [
            (&["M-u"][..], "été ça", &[0, 6][..], "ÉTÉ ÇA", &[5, 9][..]),
            (
                &["M-2", "M-c"][..],
                "éTÉ ÇA va",
                &[0][..],
                "Été Ça va",
                &[9][..],
            ),
            // Two carets in one word rewrite it once.
            (&["M-u"][..], "straße x", &[0, 2][..], "STRASSE x", &[7][..]),
            (&["M-c"][..], "straße x", &[0, 2][..], "Straße x", &[7][..]),
            // The second span starts where the first ends, and grows.
            (
                &["M-l"][..],
                "\u{130} CD",
                &[0, 2][..],
                "i\u{307} cd",
                &[3, 6][..],
            ),
            (&["M-u"][..], "aß cd", &[0, 3][..], "ASS CD", &[3, 6][..]),
        ] {
            let (rt, mut d, mut r, v) = setup_emacs();
            r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, text).unwrap();
            place_carets(&rt, v, at);
            for k in keys {
                key(&mut r, &rt, &mut d, v, k);
            }
            assert_eq!(view_text(&rt, v), want, "{keys:?} {text}");
            assert_eq!(caret_heads(&rt, v), heads, "{keys:?} {text}");
            assert!(undo(&rt, v));
            assert_eq!(view_text(&rt, v), text, "{keys:?} {text}");
        }
    }

    /// `M-%` prompts for the pattern and the replacement, then enters the
    /// interactive replace state.
    #[tokio::test]
    async fn emacs_query_replace_prompts_then_enters_replace_pending() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a a")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-<");
        key(&mut r, &rt, &mut d, v, "M-%");
        // `M-%` is `replace-interactive`: its two parameters are read in the
        // command line (docs/commands.org), no client modal.
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(statuses(&rt).iter().any(|s| s == "Replace: "));
        type_line(&mut r, &rt, &mut d, v, "a");
        assert!(statuses(&rt).iter().any(|s| s == "With: "));
        type_line(&mut r, &rt, &mut d, v, "b");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "replace-pending");
        key(&mut r, &rt, &mut d, v, "!");
        assert_eq!(view_text(&rt, v), "b b");
    }

    /// `C-x 2` splits, `C-x 1` keeps only this window, `C-h k` reaches the
    /// key explainer.
    #[tokio::test]
    async fn emacs_windows_and_help_keys() {
        let (rt, mut d, mut r, v) = setup_emacs();
        key(&mut r, &rt, &mut d, v, "C-x");
        key(&mut r, &rt, &mut d, v, "2");
        let (_, focused, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 2);
        key(&mut r, &rt, &mut d, focused, "C-x");
        key(&mut r, &rt, &mut d, focused, "1");
        let (_, _, windows) = last_layout(&rt);
        assert_eq!(windows.len(), 1);
        key(&mut r, &rt, &mut d, focused, "C-h");
        key(&mut r, &rt, &mut d, focused, "k");
        assert_eq!(view_state(rt.lua(), focused).unwrap(), "describe-key");
    }

    /// `C-s` inside a search accepts it and steps to the next match.
    #[tokio::test]
    async fn emacs_c_s_inside_isearch_steps_to_the_next_match() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo foo")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-<");
        key(&mut r, &rt, &mut d, v, "C-s");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "search");
        for ch in ["f", "o", "o"] {
            key(&mut r, &rt, &mut d, v, ch);
        }
        key(&mut r, &rt, &mut d, v, "C-s");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "insert");
        assert_eq!(
            caret_offset(&rt, v),
            7,
            "landed on the second match, selected to its end"
        );
    }

    // The three search toggles are commands each package binds inside the
    // search state (docs/search.org): cua's find bar and vim's prompt use
    // the Alt chords that VS Code's find widget shows, and emacs isearch uses
    // its own.

    #[tokio::test]
    async fn cua_find_toggles_regex_on_alt_r() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "C-f");
        for ch in ["c", ".", "t"] {
            key(&mut r, &rt, &mut d, v, ch);
        }
        assert_eq!(
            messages(&rt).last().map(String::as_str),
            Some("Find: c.t  0/0")
        );
        key(&mut r, &rt, &mut d, v, "M-r");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "search");
        assert_eq!(
            messages(&rt).last().map(String::as_str),
            Some("Find: c.t  1/1  [r]"),
            "the regex flag shows in the prompt and the pattern now matches"
        );
    }

    #[tokio::test]
    async fn vim_search_toggles_case_on_alt_c() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "Cat cat")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "/");
        for ch in ["c", "a", "t"] {
            key(&mut r, &rt, &mut d, v, ch);
        }
        // Smart case: a lowercase pattern matches both.
        assert_eq!(messages(&rt).last().map(String::as_str), Some("/cat  2/2"));
        // The first press flips the *resolved* value, so it is visible.
        key(&mut r, &rt, &mut d, v, "M-c");
        assert_eq!(messages(&rt).last().map(String::as_str), Some("/cat  1/1"));
        key(&mut r, &rt, &mut d, v, "M-c");
        assert_eq!(
            messages(&rt).last().map(String::as_str),
            Some("/cat  2/2  [i]")
        );
    }

    #[tokio::test]
    async fn emacs_isearch_toggles_whole_word_on_meta_s_w() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cats cat")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-<");
        key(&mut r, &rt, &mut d, v, "C-s");
        for ch in ["c", "a", "t"] {
            key(&mut r, &rt, &mut d, v, ch);
        }
        assert_eq!(
            caret_offset(&rt, v),
            3,
            "the first match is the prefix of `cats`"
        );
        key(&mut r, &rt, &mut d, v, "M-s");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "search");
        assert_eq!(caret_offset(&rt, v), 8, "whole-word matching skips `cats`");
        assert_eq!(
            messages(&rt).last().map(String::as_str),
            Some("I-search: cat  1/1  [w]")
        );
    }

    #[tokio::test]
    async fn vim_macro_recording_survives_a_change_of_window_or_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let mut got = Vec::new();
        for (name, switch) in [
            ("buffer switch", &["C-^"][..]),
            ("split", &["C-w", "v"][..]),
            ("focus", &["C-w", "w"][..]),
        ] {
            let (rt, mut d, mut r, v) = setup();
            set_state(&rt, v, "normal");
            let a = format!("{}/{}-a.txt", dir.path().display(), got.len());
            let b = format!("{}/{}-b.txt", dir.path().display(), got.len());
            edit(&mut r, &rt, &mut d, v, &a, "").await;
            let v = focused(&rt, v);
            edit(&mut r, &rt, &mut d, v, &b, "").await;
            let mut v = focused(&rt, v);
            if name == "focus" {
                press(&mut r, &rt, &mut d, v, &["C-w", "v"]);
                v = focused(&rt, v);
            }
            press(&mut r, &rt, &mut d, v, &["q", "a", "i", "x", "<esc>"]);
            press(&mut r, &rt, &mut d, v, switch);
            let v = focused(&rt, v);
            press(&mut r, &rt, &mut d, v, &["i", "y", "<esc>", "q"]);
            let register: Option<String> = rt
                .eval(r#"local s = iota.register.get("a"); return s and s[1]"#)
                .unwrap();
            let waiting: Option<String> = {
                rt.lua()
                    .globals()
                    .set("TEST_VIEW", crate::view::ViewHandle::new(v))
                    .unwrap();
                rt.eval("local p = iota.keymap.pending(TEST_VIEW); return p and p.awaiting")
                    .unwrap()
            };
            got.push((name, register, waiting));
        }
        assert!(
            got.iter().all(|(_, reg, waiting)| reg
                .as_deref()
                .is_some_and(|s| s.ends_with("i y <esc>"))
                && waiting.is_none()),
            "(switch, register a after `q`, what the router waits for): {got:?}"
        );
    }

    /// Recording, a visit to the other window, back again, `q`.
    #[tokio::test]
    async fn vim_macro_records_the_keys_typed_in_another_window() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        press(&mut r, &rt, &mut d, v, &["C-w", "v"]);
        let first = focused(&rt, v);
        press(
            &mut r,
            &rt,
            &mut d,
            first,
            &["q", "a", "i", "x", "<esc>", "C-w", "w"],
        );
        let second = focused(&rt, first);
        assert_ne!(first, second, "control: another window");
        press(
            &mut r,
            &rt,
            &mut d,
            second,
            &["i", "y", "<esc>", "C-w", "w"],
        );
        assert_eq!(focused(&rt, second), first, "control: back");
        press(&mut r, &rt, &mut d, first, &["q"]);
        let register: String = rt
            .eval(r#"local s = iota.register.get("a"); return s and s[1] or """#)
            .unwrap();
        assert_eq!(register, "i x <esc> C-w w i y <esc> C-w w");
        // The replay goes to the window its keys move to, as typing them would.
        press(&mut r, &rt, &mut d, first, &["g", "g", "0"]);
        let before = view_text(&rt, first);
        press(&mut r, &rt, &mut d, first, &["@", "a"]);
        assert_eq!(
            r.drain_injection(rt.lua(), &mut d, TEST_CLIENT).unwrap(),
            10
        );
        assert_eq!(focused(&rt, first), first, "and back");
        assert_eq!(view_text(&rt, first).len(), before.len() + 2);
    }

    #[tokio::test]
    async fn emacs_macro_recording_survives_a_change_of_window_or_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let mut got = Vec::new();
        for switch in ["buffer switch", "split"] {
            let (rt, mut d, mut r, v) = setup_emacs();
            let a = format!("{}/{}-a.txt", dir.path().display(), got.len());
            let b = format!("{}/{}-b.txt", dir.path().display(), got.len());
            edit(&mut r, &rt, &mut d, v, &a, "").await;
            let v = focused(&rt, v);
            edit(&mut r, &rt, &mut d, v, &b, "").await;
            let v = focused(&rt, v);
            // An earlier macro, typing `z`.
            press(&mut r, &rt, &mut d, v, &["<f3>", "z", "<f4>", "<f3>", "x"]);
            if switch == "split" {
                press(&mut r, &rt, &mut d, v, &["C-x", "2"]);
            } else {
                cmd(&mut r, &rt, &mut d, v, "buffer-alternate", &[]);
            }
            let v = focused(&rt, v);
            key(&mut r, &rt, &mut d, v, "y");
            let _ = messages(&rt);
            press(&mut r, &rt, &mut d, v, &["C-x", ")"]);
            let said = messages(&rt);
            let before = view_text(&rt, v);
            // `<f4>` ends a definition, or replays the last macro.
            key(&mut r, &rt, &mut d, v, "<f4>");
            r.drain_injection(rt.lua(), &mut d, TEST_CLIENT).unwrap();
            got.push((switch, said, before, view_text(&rt, v)));
        }
        assert!(
            got.iter()
                .all(|(_, said, _, _)| said.iter().any(|m| m == "Keyboard macro defined")),
            "(switch, messages on C-x ), text before <f4>, text after <f4>): {got:?}"
        );
    }

    #[tokio::test]
    async fn cua_pastes_each_cursors_part_from_a_readable_clipboard() {
        fn run(readable: bool) -> String {
            let (rt, mut d, mut r, v) = setup_cua();
            define_cursor_commands(&rt);
            r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd\n")
                .unwrap();
            press(&mut r, &rt, &mut d, v, &["C-<home>"]);
            cmd(&mut r, &rt, &mut d, v, "cursor-below", &[]);
            press(
                &mut r,
                &rt,
                &mut d,
                v,
                &["S-<right>", "S-<right>", "C-c", "<esc>", "C-v"],
            );
            if readable {
                echo_clipboard(&rt, &mut d);
            } else {
                decline_clipboard(&rt, &mut d);
            }
            view_text(&rt, v)
        }
        assert_eq!(
            run(false),
            "abab\ncdcd\n",
            "control: a client that declines"
        );
        assert_eq!(run(true), "abab\ncdcd\n", "a client that reads it back");
        // A copy made elsewhere since is pasted whole at every cursor.
        let (rt, mut d, mut r, v) = setup_cua();
        define_cursor_commands(&rt);
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd\n")
            .unwrap();
        press(&mut r, &rt, &mut d, v, &["C-<home>"]);
        cmd(&mut r, &rt, &mut d, v, "cursor-below", &[]);
        press(&mut r, &rt, &mut d, v, &["S-<right>", "C-c", "<esc>"]);
        let _ = client_requests(&rt);
        key(&mut r, &rt, &mut d, v, "C-v");
        let requests = client_requests(&rt);
        let [crate::client_request::ClientRequestEffect::ClipboardRead { command, .. }] =
            requests.as_slice()
        else {
            unreachable!("expected one ClipboardRead, got {requests:?}");
        };
        d.resolve(*command, Some("x\ny".to_owned()));
        d.pump(rt.lua()).unwrap();
        assert_eq!(view_text(&rt, v), "ax\nyb\ncx\nyd\n");
    }

    /// A key that names a core command is not recorded as the last command.
    #[tokio::test]
    async fn emacs_yank_pop_refuses_after_a_core_command() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "AAA\nBBB\n")
            .unwrap();
        press(&mut r, &rt, &mut d, v, &["M-<", "C-k", "C-n", "C-k", "C-y"]);
        decline_clipboard(&rt, &mut d);
        assert_eq!(view_text(&rt, v), "\nBBB\n");
        key(&mut r, &rt, &mut d, v, "C-j");
        assert_eq!(view_text(&rt, v), "\nBBB\n\n");
        key(&mut r, &rt, &mut d, v, "M-y");
        assert_eq!(
            view_text(&rt, v),
            "\nBBB\n\n",
            "the last command was C-j, not a yank"
        );
    }

    /// A core command ends a run of kills and the pending argument.
    #[tokio::test]
    async fn emacs_core_commands_end_a_kill_run_and_the_argument() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo")
            .unwrap();
        press(&mut r, &rt, &mut d, v, &["M-<", "C-k", "C-j", "C-e", "C-f"]);
        press(&mut r, &rt, &mut d, v, &["C-k"]);
        assert_eq!(
            rt.eval::<String>(r#"return iota.register.get('"')[1]"#)
                .unwrap(),
            "two"
        );
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdefgh")
            .unwrap();
        press(&mut r, &rt, &mut d, v, &["M-<", "C-u", "3", "C-j", "C-f"]);
        assert_eq!(caret_offset(&rt, v), 2, "one newline, then one character");
        // Through `M-x`: the argument waits for the command, and a core one
        // ends it.
        press(&mut r, &rt, &mut d, v, &["C-u", "3", "M-x"]);
        type_line(&mut r, &rt, &mut d, v, "forward-char");
        assert_eq!(caret_offset(&rt, v), 5);
        press(&mut r, &rt, &mut d, v, &["C-u", "3", "M-x"]);
        type_line(&mut r, &rt, &mut d, v, "redraw");
        key(&mut r, &rt, &mut d, v, "C-f");
        assert_eq!(caret_offset(&rt, v), 6);
    }

    /// The yank belongs to the view, and another buffer in the window is
    /// another view.
    #[tokio::test]
    async fn emacs_yank_pop_refuses_in_another_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let (rt, mut d, mut r, v) = setup_emacs();
        let path = format!("{}/a.txt", dir.path().display());
        edit(&mut r, &rt, &mut d, v, &path, "one\ntwo\n").await;
        let v = focused(&rt, v);
        press(&mut r, &rt, &mut d, v, &["C-k", "C-n", "C-k", "C-y"]);
        decline_clipboard(&rt, &mut d);
        let other = format!("{}/b.txt", dir.path().display());
        edit(&mut r, &rt, &mut d, v, &other, "0123456789\n").await;
        let v = focused(&rt, v);
        let _ = messages(&rt);
        key(&mut r, &rt, &mut d, v, "M-y");
        assert_eq!(view_text(&rt, v), "0123456789\n");
        assert_eq!(messages(&rt), ["Previous command was not a yank"]);
    }

    /// `C-s` goes forward and `C-r` backward, whichever way the search began.
    #[tokio::test]
    async fn emacs_isearch_keys_name_the_direction() {
        // Matches begin at 0, 4, 8 and 12, and point starts at 8.
        fn at(tokens: &[&str]) -> usize {
            let (rt, mut d, mut r, v) = setup_emacs();
            r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo.foo.foo.foo")
                .unwrap();
            place_carets(&rt, v, &[8]);
            press(&mut r, &rt, &mut d, v, tokens);
            let (anchor, head) = primary_span(&rt, v);
            anchor.min(head)
        }
        let forward = at(&["C-s", "f", "o", "o", "C-s"]);
        assert_eq!(forward, 12, "control: C-s C-s goes forward");
        assert_eq!(at(&["C-r", "f", "o", "o", "<cr>"]), 4, "control: C-r");
        let got = [
            ("C-r foo C-s", at(&["C-r", "f", "o", "o", "C-s"])),
            ("C-r foo C-r", at(&["C-r", "f", "o", "o", "C-r"])),
            (
                "C-r foo RET C-s C-s",
                at(&["C-r", "f", "o", "o", "<cr>", "C-s", "C-s"]),
            ),
            (
                "C-r foo RET C-r C-r",
                at(&["C-r", "f", "o", "o", "<cr>", "C-r", "C-r"]),
            ),
        ];
        // What emacs does with the same keys, as the match point ends on.
        let forward_ok = |m: usize| m >= 4;
        let backward_ok = |m: usize| m < 4;
        assert!(
            forward_ok(got[0].1)
                && backward_ok(got[1].1)
                && forward_ok(got[2].1)
                && backward_ok(got[3].1),
            "match start after each sequence (C-s must be >= 4, C-r < 4): {got:?}"
        );
    }

    #[tokio::test]
    async fn emacs_esc_reaches_a_meta_binding_from_init() {
        let (rt, mut d, mut r, v) = setup_emacs();
        rt.exec(
            r#"iota.state.keymap("insert")["M-z"] = { run = function() RAN = (RAN or 0) + 1 end }"#,
        )
        .unwrap();
        key(&mut r, &rt, &mut d, v, "M-z");
        assert_eq!(rt.eval::<i64>("return RAN").unwrap(), 1, "control: M-z");
        press(&mut r, &rt, &mut d, v, &["<esc>", "z"]);
        assert_eq!(
            rt.eval::<i64>("return RAN").unwrap(),
            2,
            "<esc> z should be M-z; buffer is {:?}",
            view_text(&rt, v)
        );
    }

    /// A user's replacement of a shipped `M-` binding leaves `<esc>` on the
    /// old one.
    #[tokio::test]
    async fn emacs_esc_follows_a_rebound_meta_key() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo bar")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-<");
        press(&mut r, &rt, &mut d, v, &["<esc>", "f"]);
        assert_eq!(
            caret_offset(&rt, v),
            3,
            "control: <esc> f is the shipped M-f"
        );
        key(&mut r, &rt, &mut d, v, "M-<");
        rt.exec(r#"iota.state.keymap("insert")["M-f"] = { run = function() RAN = true end }"#)
            .unwrap();
        press(&mut r, &rt, &mut d, v, &["<esc>", "f"]);
        assert!(
            rt.eval::<bool>("return RAN == true").unwrap(),
            "<esc> f should run the new M-f; it moved the caret to {}",
            caret_offset(&rt, v)
        );
    }

    /// Emacs reads `ESC C-s` as `C-M-s`. Help and which-key list the ESC map as
    /// they do any other prefix, and a key set on it comes first.
    #[tokio::test]
    async fn emacs_esc_reaches_control_meta_and_is_listed() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat cot")
            .unwrap();
        press(&mut r, &rt, &mut d, v, &["M-<", "<esc>", "C-s"]);
        assert_eq!(state_of(&rt, v), "search");
        key(&mut r, &rt, &mut d, v, "<esc>");
        assert_eq!(state_of(&rt, v), "insert", "in a search <esc> cancels");
        rt.exec(
            r#"
            iota.state.keymap("insert")["<esc>"].u = { run = function() OWN = true end }
            iota.command.define("probe", function(ctx)
              LISTED = {}
              for _, row in ipairs(iota.keymap.continuations(ctx, { "<esc>" })) do
                LISTED[row.token] = row.run
              end
            end)"#,
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        assert_eq!(
            rt.eval::<(String, String, Option<String>)>(
                r#"return LISTED["f"], LISTED["C-s"], LISTED["<esc>"]"#
            )
            .unwrap(),
            (
                "forward-word".to_owned(),
                "isearch-forward-regexp".to_owned(),
                None
            )
        );
        press(&mut r, &rt, &mut d, v, &["<esc>", "u"]);
        assert!(rt.eval::<bool>("return OWN == true").unwrap());
    }

    #[tokio::test]
    async fn emacs_keys_open_and_move_the_completion_menu() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello help\nhe")
            .unwrap();
        rt.exec(
            r#"iota.command.define("probe-menu", function(ctx)
                 OPEN = iota.completion.active(ctx.view)
                 ROW = iota.completion.selected(ctx.view) or 0
               end)"#,
        )
        .unwrap();
        let mut after = |token: &str| {
            key(&mut r, &rt, &mut d, v, token);
            crate::completion::sweep(rt.lua(), Some(v));
            cmd(&mut r, &rt, &mut d, v, "probe-menu", &[]);
            rt.eval::<(bool, usize)>("return OPEN, ROW").unwrap()
        };
        assert_eq!(after("C-M-i"), (true, 0));
        assert_eq!(after("C-M-i"), (true, 1));
        assert_eq!(after("C-n"), (true, 2));
        assert_eq!(after("C-p"), (true, 1));
        cmd(&mut r, &rt, &mut d, v, "completion-dismiss", &[]);
        // With no menu they move by line.
        key(&mut r, &rt, &mut d, v, "C-p");
        assert_eq!(caret_line(&rt, v), 0);
        key(&mut r, &rt, &mut d, v, "M->");
        key(&mut r, &rt, &mut d, v, "M-<tab>");
        cmd(&mut r, &rt, &mut d, v, "probe-menu", &[]);
        assert!(rt.eval::<bool>("return OPEN").unwrap());
    }

    #[tokio::test]
    async fn a_capture_binding_gets_the_register() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        rt.exec(
            r#"
            local keys = iota.state.keymap("normal")
            keys["Z"] = { run = function(ctx) PLAIN = ctx.register end }
            keys["Q"] = { capture = true, run = function(ctx) ARG, CAPTURED = ctx.arg, ctx.register end }
            "#,
        )
        .unwrap();
        press(&mut r, &rt, &mut d, v, &["\"", "a", "Z"]);
        assert_eq!(rt.eval::<String>("return PLAIN").unwrap(), "a", "control");
        press(&mut r, &rt, &mut d, v, &["\"", "a", "Q", "x"]);
        assert_eq!(rt.eval::<String>("return ARG").unwrap(), "x", "control");
        assert_eq!(
            rt.eval::<Option<String>>("return CAPTURED")
                .unwrap()
                .as_deref(),
            Some("a")
        );
    }

    /// A node with `capture` and a longer binding: here a user's `m m` over
    /// vim's `m{a-z}`.
    #[tokio::test]
    async fn a_capture_binding_that_is_a_prefix_waits_for_its_argument() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo")
            .unwrap();
        set_state(&rt, v, "normal");
        rt.exec(
            r#"
            local keys = iota.state.keymap("normal")
            keys["Z"] = { capture = true, run = function(ctx) ARGS[#ARGS + 1] = tostring(ctx.arg) end,
                          Z = { run = function() end } }
            ARGS = {}
            keys["m"].m = { run = function() end }
            "#,
        )
        .unwrap();
        // The timeout.
        key(&mut r, &rt, &mut d, v, "Z");
        let deadline = r.next_timeout_deadline(rt.lua()).unwrap();
        r.fire_next_due(rt.lua(), &mut d, deadline).unwrap();
        assert!(rt.eval::<bool>("return #ARGS == 0").unwrap());
        key(&mut r, &rt, &mut d, v, "x");
        assert_eq!(rt.eval::<Vec<String>>("return ARGS").unwrap(), ["x"]);
        // vim's own `m`, both typed quickly and after the timeout.
        press(&mut r, &rt, &mut d, v, &["g", "g", "m", "a", "j", "m"]);
        let deadline = r.next_timeout_deadline(rt.lua()).unwrap();
        r.fire_next_due(rt.lua(), &mut d, deadline).unwrap();
        press(&mut r, &rt, &mut d, v, &["b", "`", "a"]);
        assert_eq!(caret_offset(&rt, v), 0);
        press(&mut r, &rt, &mut d, v, &["`", "b"]);
        assert_eq!(caret_offset(&rt, v), 4);
    }

    // ── vim motion and object edge cases ─────────────────────────────────

    /// Text with a trailing newline: the caret parked at the buffer end by
    /// `w` reads the last multibyte character, not a split scalar.
    #[tokio::test]
    async fn vim_iw_at_the_end_of_a_multibyte_buffer_does_not_raise() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "wörö")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "w");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "");
    }

    /// `%` from a closer jumps back to its opener; `ci(` with the caret on
    /// the closer changes that pair; on the inner closer of nested pairs it
    /// changes the inner pair.
    #[tokio::test]
    async fn vim_percent_and_pairs_from_a_closer() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "f(abc)g")
            .unwrap();
        set_state(&rt, v, "normal");
        rt.exec("iota.command.define(\"probe\", function(ctx) ctx.view:set_selections({ { anchor = 5, head = 5 } }) end)").unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        key(&mut r, &rt, &mut d, v, "%");
        assert_eq!(caret_offset(&rt, v), 1);
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        key(&mut r, &rt, &mut d, v, "c");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "(");
        assert_eq!(view_text(&rt, v), "f()g");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "insert");

        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "((a))")
            .unwrap();
        set_state(&rt, v, "normal");
        rt.exec("iota.command.define(\"probe\", function(ctx) ctx.view:set_selections({ { anchor = 3, head = 3 } }) end)").unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "(");
        assert_eq!(view_text(&rt, v), "(())");
    }

    /// A level past the outermost pair selects nothing.
    #[tokio::test]
    async fn vim_3di_paren_with_two_levels_does_nothing() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "((a))")
            .unwrap();
        set_state(&rt, v, "normal");
        rt.exec("iota.command.define(\"probe\", function(ctx) ctx.view:set_selections({ { anchor = 2, head = 2 } }) end)").unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "(");
        assert_eq!(view_text(&rt, v), "((a))");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    /// With a trailing newline, `L`, `99G` and `dL` stop on the last line
    /// that holds text, never on the rope's empty line after the newline.
    #[tokio::test]
    async fn vim_screen_and_goto_motions_stop_on_the_last_text_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "l1\nl2\nl3\nl4\nl5\n")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "L");
        assert_eq!(caret_line(&rt, v), 4);
        key(&mut r, &rt, &mut d, v, "9");
        key(&mut r, &rt, &mut d, v, "9");
        key(&mut r, &rt, &mut d, v, "G");
        assert_eq!(caret_line(&rt, v), 4);
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "j");
        key(&mut r, &rt, &mut d, v, "j");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "L");
        assert_eq!(view_text(&rt, v), "l1\nl2\n");
    }

    /// `3dG` composes the operator's count: it deletes to line 3, like `d3G`.
    #[tokio::test]
    async fn vim_3dg_deletes_to_line_three() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "l1\nl2\nl3\nl4\nl5\n")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "G");
        assert_eq!(view_text(&rt, v), "l4\nl5\n");
    }

    /// `dj` on the last line and `dk` on the first cannot move, so the
    /// operator aborts and nothing is deleted.
    #[tokio::test]
    async fn vim_dj_and_dk_at_the_buffer_edges_delete_nothing() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "l1\nl2\nl3\n")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "G");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "j");
        assert_eq!(view_text(&rt, v), "l1\nl2\nl3\n");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "k");
        assert_eq!(view_text(&rt, v), "l1\nl2\nl3\n");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    /// `dap` on the last paragraph takes the blank lines before it (there
    /// are none after), leaving the earlier text and its newline intact.
    #[tokio::test]
    async fn vim_dap_on_the_last_paragraph_takes_the_blank_lines_before_it() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "a1\na2\n\nb1\nb2\n\n\nc1\n",
        )
        .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "G");
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "p");
        assert_eq!(view_text(&rt, v), "a1\na2\n\nb1\nb2\n");
    }

    /// `daw` on a line's last word keeps the newline; `daw` on whitespace
    /// takes the run and the word after it.
    #[tokio::test]
    async fn vim_aw_keeps_newlines_and_takes_the_word_after_whitespace() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo bar\nbaz")
            .unwrap();
        set_state(&rt, v, "normal");
        rt.exec("iota.command.define(\"probe\", function(ctx) ctx.view:set_selections({ { anchor = 4, head = 4 } }) end)").unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "foo\nbaz");

        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo   bar")
            .unwrap();
        set_state(&rt, v, "normal");
        rt.exec("iota.command.define(\"probe\", function(ctx) ctx.view:set_selections({ { anchor = 4, head = 4 } }) end)").unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        key(&mut r, &rt, &mut d, v, "d");
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "foo");
    }

    /// Consecutive blank lines are one paragraph boundary: `}` from a blank
    /// crosses the paragraph after it, `{` from inside lands on the blank
    /// before it; `w`/`b` stop on an empty line, `e` does not.
    #[tokio::test]
    async fn vim_paragraph_motions_skip_blank_runs_and_word_motions_stop_on_empty_lines() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a\n\n\nb\n")
            .unwrap();
        set_state(&rt, v, "normal");
        rt.exec("iota.command.define(\"probe\", function(ctx) ctx.view:set_selections({ { anchor = 2, head = 2 } }) end)").unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        key(&mut r, &rt, &mut d, v, "}");
        assert_eq!(
            caret_offset(&rt, v),
            4,
            "the last character of `b`, the last paragraph"
        );
        key(&mut r, &rt, &mut d, v, "{");
        assert_eq!(caret_offset(&rt, v), 3, "the blank line right before `b`");
        key(&mut r, &rt, &mut d, v, "{");
        assert_eq!(caret_offset(&rt, v), 0);
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(caret_offset(&rt, v), 2, "`w` stops on the first empty line");
        key(&mut r, &rt, &mut d, v, "G");
        key(&mut r, &rt, &mut d, v, "b");
        assert_eq!(
            caret_offset(&rt, v),
            3,
            "`b` stops on the empty line before `b`"
        );
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "e");
        assert_eq!(
            caret_offset(&rt, v),
            4,
            "`e` crosses the blank run to the end of `b`"
        );
    }

    /// `*` with the caret on punctuation searches the next identifier on the
    /// line; `/` never lands on the match under the caret.
    #[tokio::test]
    async fn vim_star_on_punctuation_and_slash_skip_the_text_under_the_caret() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo.bar baz foo.bar")
            .unwrap();
        set_state(&rt, v, "normal");
        rt.exec("iota.command.define(\"probe\", function(ctx) ctx.view:set_selections({ { anchor = 3, head = 3 } }) end)").unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        key(&mut r, &rt, &mut d, v, "*");
        assert_eq!(
            caret_offset(&rt, v),
            16,
            "`bar` after the dot, found again at 16"
        );
        key(&mut r, &rt, &mut d, v, "0");
        for token in ["/", "f", "o", "o"] {
            key(&mut r, &rt, &mut d, v, token);
        }
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
        assert_eq!(
            caret_offset(&rt, v),
            12,
            "the next `foo`, not the one under the caret"
        );
    }

    /// cua's word hop keeps its own rule: no stop on an empty line.
    #[tokio::test]
    async fn cua_ctrl_right_does_not_stop_on_an_empty_line() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\n\ntwo three")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "C-<home>");
        key(&mut r, &rt, &mut d, v, "C-<right>");
        assert_eq!(caret_offset(&rt, v), 5);
    }

    // ── vim edits (docs/keybinding_packages.org) ─────────────────

    /// `>>` indents a line by one indent unit (four spaces, no language attached).
    #[tokio::test]
    async fn vim_gt_gt_indents_a_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ">");
        key(&mut r, &rt, &mut d, v, ">");
        assert_eq!(view_text(&rt, v), "    foo");
    }

    /// A count on `>>` indents that many lines.
    #[tokio::test]
    async fn vim_3_gt_gt_indents_three_lines() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a\nb\nc\nd")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, ">");
        key(&mut r, &rt, &mut d, v, ">");
        assert_eq!(view_text(&rt, v), "    a\n    b\n    c\nd");
    }

    /// `>` composes with a text object: `>ip` indents the whole paragraph.
    #[tokio::test]
    async fn vim_gt_ip_indents_the_paragraph() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo\nbar\n\nbaz")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, ">");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "p");
        assert_eq!(view_text(&rt, v), "    foo\n    bar\n\nbaz");
    }

    /// `<<` removes one indent unit's worth of leading whitespace.
    #[tokio::test]
    async fn vim_lt_lt_unindents_a_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "    foo")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "<");
        key(&mut r, &rt, &mut d, v, "<");
        assert_eq!(view_text(&rt, v), "foo");
    }

    /// With no language attached, `=`/`=G` are no-ops: `indent_at` has no
    /// opinion, so `reindent_edits` never touches the text.
    #[tokio::test]
    async fn vim_equals_is_a_noop_with_no_language() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "  foo\n bar")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "=");
        key(&mut r, &rt, &mut d, v, "=");
        assert_eq!(view_text(&rt, v), "  foo\n bar");
        key(&mut r, &rt, &mut d, v, "=");
        key(&mut r, &rt, &mut d, v, "G");
        assert_eq!(view_text(&rt, v), "  foo\n bar");
    }

    /// `gU` composes with a text object: `gUiw` uppercases the word.
    #[tokio::test]
    async fn vim_g_capital_u_iw_uppercases_the_word() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello world")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "U");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "HELLO world");
    }

    /// `guu` lowercases the whole line, like `dd`'s doubled form.
    #[tokio::test]
    async fn vim_g_u_u_lowercases_the_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "HELLO")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "u");
        key(&mut r, &rt, &mut d, v, "u");
        assert_eq!(view_text(&rt, v), "hello");
    }

    /// `g~w` toggles the case of a word-motion span.
    #[tokio::test]
    async fn vim_g_tilde_w_toggles_case_over_a_word() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "Hello World")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "~");
        key(&mut r, &rt, &mut d, v, "w");
        assert_eq!(view_text(&rt, v), "hELLO World");
    }

    /// Visual `U` uppercases the selection.
    #[tokio::test]
    async fn vim_visual_capital_u_uppercases_the_selection() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "v");
        key(&mut r, &rt, &mut d, v, "l");
        key(&mut r, &rt, &mut d, v, "l");
        key(&mut r, &rt, &mut d, v, "U");
        assert_eq!(view_text(&rt, v), "HELlo");
    }

    /// A count on `~` toggles that many characters and moves past them.
    #[tokio::test]
    async fn vim_tilde_with_a_count_toggles_and_advances() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdef")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "~");
        assert_eq!(view_text(&rt, v), "ABCdef");
        assert_eq!(caret_offset(&rt, v), 3);
    }

    /// A count on `r` replaces that many characters with one, resting the
    /// caret on the last one; `r<cr>` splits the line there instead.
    #[tokio::test]
    async fn vim_r_with_a_count_and_r_enter_splits_the_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdef")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "r");
        key(&mut r, &rt, &mut d, v, "x");
        assert_eq!(view_text(&rt, v), "xxxdef");
        assert_eq!(caret_offset(&rt, v), 2);

        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab").unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "r");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "\nb");
    }

    /// A count on `X` deletes that many characters before the caret.
    #[tokio::test]
    async fn vim_capital_x_with_a_count_deletes_backward() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdef")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "X");
        assert_eq!(view_text(&rt, v), "abc");
    }

    /// `J` joins with one space, vim's default rule.
    #[tokio::test]
    async fn vim_capital_j_joins_with_one_space() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo\nbar")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "J");
        assert_eq!(view_text(&rt, v), "foo bar");
    }

    /// `J` adds no space when the joined line starts with `)`.
    #[tokio::test]
    async fn vim_capital_j_before_close_paren_adds_no_space() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo\n)bar")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "J");
        assert_eq!(view_text(&rt, v), "foo)bar");
    }

    /// `3J` joins three lines into one.
    #[tokio::test]
    async fn vim_3_capital_j_joins_three_lines() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a\nb\nc\nd")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "J");
        assert_eq!(view_text(&rt, v), "a b c\nd");
    }

    /// `o`/`O` open a line with the current line's leading whitespace when no
    /// language is attached.
    #[tokio::test]
    async fn vim_o_and_capital_o_inherit_leading_whitespace() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "  foo")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "o");
        key(&mut r, &rt, &mut d, v, "b");
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "r");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "  foo\n  bar");

        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "  foo")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "O");
        key(&mut r, &rt, &mut d, v, "b");
        key(&mut r, &rt, &mut d, v, "a");
        key(&mut r, &rt, &mut d, v, "r");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "  bar\n  foo");
    }

    /// `A` appends at the end of the line regardless of the caret's column.
    #[tokio::test]
    async fn vim_capital_a_appends_at_the_line_end() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "foo")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "A");
        key(&mut r, &rt, &mut d, v, "!");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "foo!");
    }

    /// `I` inserts at the first non-blank of the line.
    #[tokio::test]
    async fn vim_capital_i_inserts_at_first_non_blank() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "  foo")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "I");
        key(&mut r, &rt, &mut d, v, "!");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "  !foo");
    }

    /// `gi` resumes insert exactly where it was last left, even after the
    /// caret has moved elsewhere.
    #[tokio::test]
    async fn vim_gi_resumes_the_last_insert_position() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab").unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "i");
        key(&mut r, &rt, &mut d, v, "X");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "Xab");
        rt.exec(
            "iota.command.define(\"probe\", function(ctx) ctx.view:set_selections({ { anchor = 2, head = 2 } }) end)",
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "i");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "insert");
        key(&mut r, &rt, &mut d, v, "Y");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "XYab");
    }

    /// `gv` reselects the last visual selection.
    #[tokio::test]
    async fn vim_gv_reselects_the_last_visual_selection() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello world")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "v");
        key(&mut r, &rt, &mut d, v, "l");
        key(&mut r, &rt, &mut d, v, "l");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "v");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "visual");
        key(&mut r, &rt, &mut d, v, "U");
        assert_eq!(view_text(&rt, v), "HELlo world");
    }

    /// `V j d` deletes whole lines; `V y p` yanks and pastes them as lines.
    #[tokio::test]
    async fn vim_visual_line_delete_and_yank_paste() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo\nthree")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "V");
        key(&mut r, &rt, &mut d, v, "j");
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_text(&rt, v), "three");

        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "V");
        key(&mut r, &rt, &mut d, v, "y");
        key(&mut r, &rt, &mut d, v, "p");
        assert_eq!(view_text(&rt, v), "one\none\ntwo");
    }

    /// Visual-line `>` indents every selected line.
    #[tokio::test]
    async fn vim_visual_line_gt_indents_the_selected_lines() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a\nb\nc")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "V");
        key(&mut r, &rt, &mut d, v, "j");
        key(&mut r, &rt, &mut d, v, ">");
        assert_eq!(view_text(&rt, v), "    a\n    b\nc");
    }

    /// `R` types over existing characters, extending past the line's end
    /// instead of consuming the next line.
    #[tokio::test]
    async fn vim_capital_r_types_over_past_the_line_end() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "R");
        key(&mut r, &rt, &mut d, v, "x");
        key(&mut r, &rt, &mut d, v, "y");
        key(&mut r, &rt, &mut d, v, "z");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "replace");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "xyz\ncd");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    /// `.` repeats `>>` at the new caret.
    #[tokio::test]
    async fn vim_dot_repeats_gt_gt() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a\nb")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, ">");
        key(&mut r, &rt, &mut d, v, ">");
        key(&mut r, &rt, &mut d, v, "j");
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "    a\n    b");
    }

    /// `.` repeats `J` at the new caret.
    #[tokio::test]
    async fn vim_dot_repeats_capital_j() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a\nb\nc\nd")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "J");
        assert_eq!(view_text(&rt, v), "a b\nc\nd");
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "a b c\nd");
    }

    /// `.` repeats `r` at the new caret.
    #[tokio::test]
    async fn vim_dot_repeats_r() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aa aa")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "r");
        key(&mut r, &rt, &mut d, v, "X");
        assert_eq!(view_text(&rt, v), "Xa aa");
        key(&mut r, &rt, &mut d, v, "w");
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "Xa Xa");
    }

    /// `.` repeats `o` (open + typed text) at the new caret.
    #[tokio::test]
    async fn vim_dot_repeats_o_with_text() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "o");
        key(&mut r, &rt, &mut d, v, "X");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "one\nX\ntwo");
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "one\nX\nX\ntwo");
    }

    /// `.` repeats `R` (type-over) at the new caret.
    #[tokio::test]
    async fn vim_dot_repeats_capital_r() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aabb")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "R");
        key(&mut r, &rt, &mut d, v, "X");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "Xabb");
        key(&mut r, &rt, &mut d, v, "l");
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "XXbb");
    }

    /// `D` deletes from the caret to the end of the line, filling the
    /// register like `d$`, and never consumes the newline.
    #[tokio::test]
    async fn vim_capital_d_deletes_to_the_end_of_the_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "hello world\nnext")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "w");
        key(&mut r, &rt, &mut d, v, "D");
        assert_eq!(view_text(&rt, v), "hello \nnext");
        assert_eq!(caret_offset(&rt, v), 5, "on the last character left");
        let reg = rt
            .eval::<String>(r#"local s = iota.register.get('"'); return s[1]"#)
            .unwrap();
        assert_eq!(reg, "world");
    }

    /// `.` repeats `D` at the new caret.
    #[tokio::test]
    async fn vim_dot_repeats_capital_d() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "l");
        key(&mut r, &rt, &mut d, v, "D");
        assert_eq!(view_text(&rt, v), "a\ncd");
        key(&mut r, &rt, &mut d, v, "j");
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "a\n");
    }

    /// `C` deletes to the end of the line and enters insert; `.` replays the
    /// change together with the text typed before `<esc>`, like `c$`.
    #[tokio::test]
    async fn vim_capital_c_changes_to_the_end_of_the_line_and_repeats() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aa bb\ncc dd")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "w");
        key(&mut r, &rt, &mut d, v, "C");
        key(&mut r, &rt, &mut d, v, "X");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_text(&rt, v), "aa X\ncc dd");
        key(&mut r, &rt, &mut d, v, "j");
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "aa X\ncc X");
    }

    /// `yyp` pastes the yanked line below, landing on its first non-blank.
    #[tokio::test]
    async fn vim_yyp_caret_on_the_pasted_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "y");
        key(&mut r, &rt, &mut d, v, "y");
        key(&mut r, &rt, &mut d, v, "p");
        assert_eq!(view_text(&rt, v), "one\none\ntwo");
        assert_eq!(caret_offset(&rt, v), 4);
    }

    /// `xp` transposes two characters, landing on the pasted one.
    #[tokio::test]
    async fn vim_xp_caret_on_the_pasted_character() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "cat")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "x");
        key(&mut r, &rt, &mut d, v, "p");
        assert_eq!(view_text(&rt, v), "act");
        assert_eq!(caret_offset(&rt, v), 1);
    }

    /// `<esc>` steps the caret back one character, but never past the start
    /// of the (current) line.
    #[tokio::test]
    async fn vim_esc_steps_back_but_not_past_the_line_start() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "x\nab")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "j"); // line 1, "ab"
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "i");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(
            caret_offset(&rt, v),
            2,
            "the start of line 1, not shifted onto line 0's last character"
        );
    }

    /// The `".` register still holds the last insert after `o`.
    #[tokio::test]
    async fn vim_dot_register_holds_the_last_insert_after_o() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "0");
        key(&mut r, &rt, &mut d, v, "o");
        key(&mut r, &rt, &mut d, v, "t");
        key(&mut r, &rt, &mut d, v, "w");
        key(&mut r, &rt, &mut d, v, "o");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(
            rt.eval::<String>(r#"local s = iota.register.get("."); return s[1]"#)
                .unwrap(),
            "two"
        );
    }

    /// `J` rests the caret on the join point: the inserted space, or the
    /// joined text's first character when vim inserts none (`)`), and the
    /// last join of a counted `J`.
    #[tokio::test]
    async fn vim_capital_j_rests_the_caret_on_the_join_point() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "foo\n  bar\n)baz\nqux\nend",
        )
        .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "J");
        assert_eq!(view_text(&rt, v), "foo bar\n)baz\nqux\nend");
        assert_eq!(caret_offset(&rt, v), 3, "on the inserted space");
        key(&mut r, &rt, &mut d, v, "J");
        assert_eq!(view_text(&rt, v), "foo bar)baz\nqux\nend");
        assert_eq!(caret_offset(&rt, v), 7, "on the `)` — no space before it");
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "J");
        assert_eq!(view_text(&rt, v), "foo bar)baz qux end");
        assert_eq!(caret_offset(&rt, v), 15, "the last join's space");
    }

    /// A `.`-replayed insert ends where `<esc>` leaves one: on the last
    /// inserted character, not past it, and `gi` resumes after that text.
    #[tokio::test]
    async fn dot_replay_of_an_insert_steps_the_caret_back_like_esc() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "x").unwrap();
        set_state(&rt, v, "normal");
        for k in ["o", "a", "b", "<esc>"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(view_text(&rt, v), "x\nab");
        assert_eq!(caret_offset(&rt, v), 3, "`<esc>` rests on the `b`");
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "x\nab\nab");
        assert_eq!(caret_offset(&rt, v), 6, "the replay rests on its `b` too");
        for k in ["g", "i", "c", "<esc>"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(
            view_text(&rt, v),
            "x\nab\nabc",
            "`gi` resumes after the replayed text"
        );
    }

    /// Two cursors: `o` opens a line under each and the typed text goes into
    /// each new line; `p` leaves every caret on its own pasted text, allowing
    /// for the shift that earlier cursors' inserts caused.
    #[tokio::test]
    async fn vim_o_and_p_place_every_cursor_after_earlier_inserts() {
        let (rt, mut d, mut r, v) = setup();
        rt.exec(
            r#"
            iota.command.define("two", function(ctx)
              ctx.view:set_selections({ { anchor = 0, head = 0 }, { anchor = 3, head = 3 } })
            end)
            iota.command.define("heads", function(ctx)
              HEADS = {}
              for i, cur in ipairs(ctx.view:cursors()) do HEADS[i] = cur.head end
            end)
            iota.command.define("reg", function(ctx)
              iota.register.set('"', { ctx.args[1] }, ctx.args[2] == "linewise")
            end)
            "#,
        )
        .unwrap();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aa\nbb")
            .unwrap();
        set_state(&rt, v, "normal");
        cmd(&mut r, &rt, &mut d, v, "two", &[]);
        for k in ["o", "X", "<esc>"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(view_text(&rt, v), "aa\nX\nbb\nX");

        let (rt, mut d, mut r, v) = setup();
        rt.exec(
            r#"
            iota.command.define("two", function(ctx)
              ctx.view:set_selections({ { anchor = 0, head = 0 }, { anchor = 3, head = 3 } })
            end)
            iota.command.define("heads", function(ctx)
              HEADS = {}
              for i, cur in ipairs(ctx.view:cursors()) do HEADS[i] = cur.head end
            end)
            iota.command.define("reg", function(ctx)
              iota.register.set('"', { ctx.args[1] }, ctx.args[2] == "linewise")
            end)
            "#,
        )
        .unwrap();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd")
            .unwrap();
        set_state(&rt, v, "normal");
        cmd(&mut r, &rt, &mut d, v, "reg", &["ZZ", "charwise"]);
        cmd(&mut r, &rt, &mut d, v, "two", &[]);
        key(&mut r, &rt, &mut d, v, "p");
        assert_eq!(view_text(&rt, v), "aZZb\ncZZd");
        cmd(&mut r, &rt, &mut d, v, "heads", &[]);
        assert_eq!(
            rt.eval::<Vec<i64>>("return HEADS").unwrap(),
            vec![2, 7],
            "each on its last Z"
        );
        undo(&rt, v);
        cmd(&mut r, &rt, &mut d, v, "reg", &["  Z", "linewise"]);
        cmd(&mut r, &rt, &mut d, v, "two", &[]);
        key(&mut r, &rt, &mut d, v, "p");
        assert_eq!(view_text(&rt, v), "ab\n  Z\ncd\n  Z");
        cmd(&mut r, &rt, &mut d, v, "heads", &[]);
        assert_eq!(
            rt.eval::<Vec<i64>>("return HEADS").unwrap(),
            vec![5, 12],
            "each on its Z"
        );
    }

    /// A linewise indent or case operator on the buffer's last line rests the
    /// caret on that line (its region starts on the preceding newline), so
    /// `.` repeats there, not one line up.
    #[tokio::test]
    async fn vim_linewise_operators_on_the_last_line_rest_on_that_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a\nb")
            .unwrap();
        set_state(&rt, v, "normal");
        for k in ["g", "g", "j", ">", ">"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(view_text(&rt, v), "a\n    b");
        assert_eq!(
            caret_offset(&rt, v),
            6,
            "the first non-blank of the indented line"
        );
        key(&mut r, &rt, &mut d, v, ".");
        assert_eq!(view_text(&rt, v), "a\n        b");
        for k in ["g", "U", "U"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(view_text(&rt, v), "a\n        B");
        assert_eq!(
            caret_offset(&rt, v),
            2,
            "`gUU` rests at column 0 of its line"
        );
        for k in ["$", "g", "u", "u"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(view_text(&rt, v), "a\n        b");
        assert_eq!(caret_offset(&rt, v), 2);
    }

    /// `J` inserts no space when either side of the join is empty.
    #[tokio::test]
    async fn vim_capital_j_inserts_no_space_around_an_empty_line() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "a\n\nb")
            .unwrap();
        set_state(&rt, v, "normal");
        for k in ["g", "g", "J"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(
            view_text(&rt, v),
            "a\nb",
            "no trailing space onto the empty line"
        );
        key(&mut r, &rt, &mut d, v, "J");
        assert_eq!(view_text(&rt, v), "a b");

        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "\nb")
            .unwrap();
        set_state(&rt, v, "normal");
        for k in ["g", "g", "J"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(
            view_text(&rt, v),
            "b",
            "no leading space from the empty line"
        );
    }

    /// With a grammar attached, `o`/`O` open with the fresh line's own
    /// tree-sitter indent (what `==` would give it), and `=G` reindents.
    #[tokio::test]
    async fn vim_o_and_equals_take_the_syntax_indent() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/a.rs", dir.path().display());
        edit(&mut r, &rt, &mut d, v, &path, "fn main() {\n}\n").await;
        set_state(&rt, v, "normal");
        for k in ["g", "g", "o", "l", "e", "t", " ", "y", ";", "<esc>"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(view_text(&rt, v), "fn main() {\n    let y;\n}\n");
        for k in ["j", "O", "l", "e", "t", " ", "z", ";", "<esc>"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(
            view_text(&rt, v),
            "fn main() {\n    let y;\n    let z;\n}\n"
        );

        let (rt, mut d, mut r, v) = setup();
        let path = format!("{}/b.rs", dir.path().display());
        edit(
            &mut r,
            &rt,
            &mut d,
            v,
            &path,
            "fn main() {\nlet x = 1;\n}\n",
        )
        .await;
        set_state(&rt, v, "normal");
        for k in ["g", "g", "=", "G"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(view_text(&rt, v), "fn main() {\n    let x = 1;\n}\n");
    }

    /// `X` never crosses the line start: a no-op at column 0 (the register
    /// untouched), and a count is clipped to the line.
    #[tokio::test]
    async fn vim_capital_x_stops_at_the_line_start() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\ncd")
            .unwrap();
        set_state(&rt, v, "normal");
        for k in ["G", "0", "X"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(view_text(&rt, v), "ab\ncd");
        assert_eq!(caret_offset(&rt, v), 3);
        for k in ["$", "5", "X"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(
            view_text(&rt, v),
            "ab\nd",
            "clipped to the one character before the caret"
        );
        assert_eq!(caret_offset(&rt, v), 3);
    }

    /// vim's normal mode never types: the keys the base map edits with act as
    /// vim's do (`<bs>` and space move, wrapping across lines as with vim's
    /// `whichwrap`; `<cr>` is `+`, `<del>` is `x`, `<tab>` is `C-i`), while
    /// insert mode keeps them as editing keys.
    #[tokio::test]
    async fn vim_normal_mode_editing_keys_move_instead_of_editing() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ab\n  cd")
            .unwrap();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "<bs>");
        assert_eq!(view_text(&rt, v), "ab\n  cd", "`<bs>` deletes nothing");
        assert_eq!(caret_offset(&rt, v), 6);
        for _ in 0..4 {
            key(&mut r, &rt, &mut d, v, "<bs>");
        }
        assert_eq!(
            caret_offset(&rt, v),
            1,
            "wrapped onto the previous line's last character"
        );
        key(&mut r, &rt, &mut d, v, "<cr>");
        assert_eq!(view_text(&rt, v), "ab\n  cd", "`<cr>` inserts nothing");
        assert_eq!(caret_offset(&rt, v), 5, "the next line's first non-blank");
        key(&mut r, &rt, &mut d, v, " ");
        assert_eq!(view_text(&rt, v), "ab\n  cd");
        assert_eq!(caret_offset(&rt, v), 6);
        key(&mut r, &rt, &mut d, v, "<tab>");
        assert_eq!(view_text(&rt, v), "ab\n  cd", "`<tab>` inserts nothing");
        key(&mut r, &rt, &mut d, v, "<del>");
        assert_eq!(view_text(&rt, v), "ab\n  c", "`<del>` is `x`");
        for k in ["i", "<bs>"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(
            view_text(&rt, v),
            "ab\n c",
            "insert mode still deletes backward"
        );
    }

    /// The same keys in the visual states move the selection or delete it,
    /// and in operator-pending they are motions (`d<bs>`, `d<cr>`) or a
    /// cancel (`d<tab>`), never a stray edit.
    #[tokio::test]
    async fn vim_visual_and_pending_editing_keys_never_type() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc\ndef")
            .unwrap();
        set_state(&rt, v, "normal");
        for k in ["g", "g", "v", "l", "l", "<bs>"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(
            view_text(&rt, v),
            "abc\ndef",
            "`<bs>` shrinks the selection"
        );
        key(&mut r, &rt, &mut d, v, "<del>");
        assert_eq!(view_text(&rt, v), "c\ndef", "`<del>` deletes the selection");
        for k in ["V", "<cr>"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(
            view_text(&rt, v),
            "c\ndef",
            "`<cr>` extends the line selection"
        );
        key(&mut r, &rt, &mut d, v, "<del>");
        assert_eq!(view_text(&rt, v), "", "both lines deleted");

        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc\ndef\nghi")
            .unwrap();
        set_state(&rt, v, "normal");
        for k in ["g", "g", "l", "l", "d", "<bs>"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(
            view_text(&rt, v),
            "ac\ndef\nghi",
            "`d<bs>` deletes the character before"
        );
        for k in ["d", "<cr>"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(
            view_text(&rt, v),
            "ghi",
            "`d<cr>` is linewise over two lines"
        );
        for k in ["d", "<tab>", "x"] {
            key(&mut r, &rt, &mut d, v, k);
        }
        assert_eq!(
            view_text(&rt, v),
            "hi",
            "`d<tab>` cancelled; `x` ran in normal mode"
        );
    }

    /// A UI mode's own `<cr>` (a results window) still takes precedence over
    /// vim's normal-mode `<cr>`.
    #[tokio::test]
    async fn vim_normal_enter_yields_to_a_ui_mode_binding() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "row\nnext")
            .unwrap();
        set_state(&rt, v, "normal");
        rt.exec(
            r#"
            iota.mode.define("probe-ui", { category = "ui", keybindings = {
              ["<cr>"] = { run = function() HIT = (HIT or 0) + 1 end },
            } })
            iota.command.define("probe", function(ctx)
              iota.mode.__active[ctx.buffer:id()] = { "probe-ui" }
            end)
            "#,
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, v, "probe", &[]);
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "g");
        key(&mut r, &rt, &mut d, v, "<cr>");
        assert_eq!(rt.eval::<i64>("return HIT").unwrap(), 1);
        assert_eq!(caret_offset(&rt, v), 0, "vim's `+` did not run");
    }

    // ── The state-file codec (docs/workspaces_sessions.org) ──────────────

    #[tokio::test]
    async fn serialize_round_trips_and_is_deterministic() {
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            local value = {
              version = 1, root = "/home/x/proj", ["odd key"] = true, [2.5] = "f",
              list = { "a", "b", { nested = { 1, 2, 3 } } },
              flags = { [true] = 1, [false] = 0 },
              text = "line one\nline \"two\"\t\0end",
              num = 1.0, big = 9007199254740993, neg = -3, frac = 0.1,
              empty = {},
            }
            local text = iota.serialize(value)
            assert(text:sub(1, 7) == "return ", text)
            assert(text == iota.serialize(value), "deterministic")
            local back, err = iota.deserialize(text)
            assert(back, err)
            assert(back.version == 1 and back.root == "/home/x/proj")
            assert(back["odd key"] == true and back[2.5] == "f")
            assert(#back.list == 3 and back.list[3].nested[3] == 3)
            assert(back.flags[true] == 1 and back.flags[false] == 0)
            assert(back.text == value.text)
            assert(math.type(back.num) == "float" and back.num == 1.0)
            assert(math.type(back.big) == "integer" and back.big == 9007199254740993)
            assert(back.neg == -3 and back.frac == 0.1)
            assert(next(back.empty) == nil)
            -- Sorted keys: `big` before `empty` before `flags`.
            local b, e, f = text:find("big = ", 1, true), text:find("empty = ", 1, true),
              text:find("flags = ", 1, true)
            assert(b and e and f and b < e and e < f, text)
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn serialize_raises_on_what_it_cannot_carry() {
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            local function raises(v, needle)
              local ok, err = pcall(iota.serialize, v)
              assert(not ok, "expected a raise for " .. needle)
              assert(tostring(err):find(needle, 1, true), tostring(err))
            end
            raises(function() end, "cannot serialize a function")
            raises({ f = print }, "cannot serialize a function")
            raises(iota.buffers()[1], "cannot serialize a userdata")
            raises({ b = iota.buffers()[1] }, "cannot serialize a userdata")
            raises(0/0, "NaN")
            assert(iota.deserialize(iota.serialize(math.huge)) == math.huge)
            assert(iota.deserialize(iota.serialize(-math.huge)) == -math.huge)
            assert(iota.deserialize(iota.serialize(math.mininteger)) == math.mininteger)
            local cyc = {}
            cyc.self = cyc
            raises(cyc, "cycle")
            raises({ [{}] = 1 }, "unsupported key type")
            -- Shared but acyclic subtables are fine.
            local shared = { 1 }
            assert(iota.serialize({ a = shared, b = shared }))
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn deserialize_runs_no_code_and_reports_bad_text() {
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            local v, err = iota.deserialize("return { x = os.exit() }")
            assert(v == nil and err:find("os", 1, true), tostring(err))
            local v2, err2 = iota.deserialize("return {")
            assert(v2 == nil and err2, "syntax error reported")
            local v3, err3 = iota.deserialize(42)
            assert(v3 == nil and err3)
            if string.dump then
              local v4, err4 = iota.deserialize(string.dump(function() return 1 end))
              assert(v4 == nil and err4, "binary chunk refused")
            end
            assert(iota.deserialize("return 'plain'") == "plain")
            local v5, err5 = iota.deserialize("")
            assert(v5 == nil and err5:find("no value"), tostring(err5))
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn serialize_edges_numbers_depth_and_metatables() {
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            -- Decimal, readable, subtype kept.
            local text = iota.serialize({ f = 0.1, w = 1.0, i = 3, m = math.mininteger, inf = math.huge })
            assert(text:find("f = 0.10000000000000001", 1, true), text)
            assert(text:find("w = 1.0,", 1, true), text)
            assert(text:find("i = 3,", 1, true), text)
            assert(text:find("inf = 1e9999", 1, true), text)
            local back = assert(iota.deserialize(text))
            assert(back.f == 0.1 and math.type(back.w) == "float" and math.type(back.i) == "integer")
            assert(back.m == math.mininteger and math.type(back.m) == "integer")
            assert(back.inf == math.huge)
            -- Deep nesting raises on the way out rather than failing on the way in.
            local deep = {}
            local cur = deep
            for _ = 1, 150 do cur.n = {}; cur = cur.n end
            local ok, err = pcall(iota.serialize, deep)
            assert(not ok and tostring(err):find("nesting deeper", 1, true), tostring(err))
            -- A table with a metatable is refused: pairs/index could lie.
            local mt = setmetatable({ real = 1 }, { __pairs = function() return function() end end })
            local ok2, err2 = pcall(iota.serialize, mt)
            assert(not ok2 and tostring(err2):find("metatable", 1, true), tostring(err2))
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn fs_and_io_shims_refuse_a_context_that_cannot_park() {
        // Staging before a yield that never reaches the dispatcher would leak
        // the path's in-flight marker for the process lifetime, so the shims
        // refuse before they stage anything. Top-level config code is the
        // usual such context.
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            local ok, err = pcall(iota.fs.write, "/tmp/iota-never", "x")
            assert(not ok and tostring(err):find("must run inside a command", 1, true), tostring(err))
            local ok2, err2 = pcall(iota.fs.read, "/tmp/iota-never")
            assert(not ok2 and tostring(err2):find("must run inside a command", 1, true), tostring(err2))
            local ok3, err3 = pcall(iota.fs.remove, "/tmp/iota-never")
            assert(not ok3, "remove refused too")
            local ok4, err4 = pcall(iota.io.save, iota.open_view(iota.create_buffer("")), "/tmp/iota-never")
            assert(not ok4 and tostring(err4):find("must run inside a command", 1, true), tostring(err4))
            "#,
        )
        .unwrap();
        assert_eq!(
            crate::io_effects::pending_writes(rt.lua()),
            0,
            "nothing was staged"
        );
    }

    // ── Workspaces (docs/workspaces_sessions.org) ────────────────────────

    fn tmp_root() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap().to_owned();
        (dir, root)
    }

    // A buffer switch re-enters the view's state, and vim echoes `-- INSERT
    // --` after the command's own status, so the command's line is looked up
    // among the segment's effects and not taken to be the last one.
    // One drain serves both readbacks: the helpers share the effects queue,
    // so a status read followed by a layout read would find the layout gone.
    type LayoutRecord = (u64, ViewId, Vec<ui::LayoutWindow>);

    fn statuses_and_layout(rt: &LuaRuntime) -> (Vec<String>, Option<LayoutRecord>) {
        let effects = rt.lua().app_data_ref::<ui::UiEffects>().unwrap().drain();
        let mut statuses = Vec::new();
        let mut layout = None;
        for effect in effects {
            match effect {
                ui::UiEffect::Status(text) => statuses.push(text),
                ui::UiEffect::Layout {
                    client,
                    focused,
                    windows,
                } => layout = Some((client, focused, windows)),
                _ => {}
            }
        }
        (statuses, layout)
    }

    fn statuses(rt: &LuaRuntime) -> Vec<String> {
        statuses_and_layout(rt).0
    }

    #[tokio::test]
    async fn two_workspaces_resolve_one_setting_to_two_values() {
        let (rt, _d, _r, _v) = setup();
        rt.exec(
            r#"
            iota.settings.define{ name = "probe_ws", type = "integer", default = 1 }
            WS_B = iota.workspace.create("/ws-b")
            A = iota.create_buffer("")
            B = iota.create_buffer("", { workspace = WS_B })
            assert(iota.workspace.of(A) == iota.workspace.current())
            assert(iota.workspace.of(B) == WS_B)
            iota.settings.set("probe_ws", 5, { scope = "workspace", workspace = iota.workspace.current() })
            iota.settings.set("probe_ws", 9, { scope = "workspace", workspace = WS_B })
            assert(iota.settings.get("probe_ws", { buffer = A }) == 5)
            assert(iota.settings.get("probe_ws", { buffer = B }) == 9)
            -- Bufferless reads resolve through the default workspace; an
            -- explicit workspace picks its layer.
            assert(iota.settings.get("probe_ws") == 5)
            assert(iota.settings.get("probe_ws", { workspace = WS_B }) == 9)
            -- A workspace-scope set naming no workspace writes the default one.
            iota.settings.set("probe_ws", 6, { scope = "workspace" })
            assert(iota.settings.get("probe_ws", { buffer = A }) == 6)
            assert(iota.settings.get("probe_ws", { buffer = B }) == 9)
            -- Naming a buffer writes that buffer's workspace; the hook says which.
            LAST = nil
            iota.hook.add("setting-changed", function(ev) LAST = ev end, { id = "probe-ws" })
            iota.settings.set("probe_ws", 7, { scope = "workspace", buffer = B })
            assert(LAST.scope == "workspace" and LAST.workspace == WS_B, "payload names the workspace")
            assert(iota.settings.get("probe_ws", { buffer = B }) == 7)
            assert(iota.settings.get("probe_ws", { buffer = A }) == 6)
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn placement_by_longest_root_prefix_and_loose_files() {
        let (rt, _d, _r, _v) = setup();
        let (_dir, root) = tmp_root();
        rt.lua().globals().set("ROOT", root.as_str()).unwrap();
        rt.exec(
            r#"
            WA = iota.workspace.create(ROOT .. "/a")
            WB = iota.workspace.create(ROOT .. "/a/b")
            local function placed(path, fallback)
              local buf = iota.create_buffer("")
              return iota.workspace.place(buf, path, fallback)
            end
            assert(placed(ROOT .. "/a/b/x.txt") == WB, "the deeper root wins")
            assert(placed(ROOT .. "/a/y.txt") == WA)
            assert(placed(ROOT .. "/a/bc/z.txt") == WA, "prefix by component, not by string")
            assert(placed(ROOT .. "/a/b") == WB, "the root itself is inside")
            assert(placed(ROOT .. "/elsewhere.txt", WB) == WB, "a loose file joins the fallback")
            assert(placed(ROOT .. "/elsewhere.txt") == iota.workspace.current(), "or the default")
            assert(placed(nil, WA) == WA, "a pathless buffer joins the fallback")
            -- A root is stored resolved, so a spelling with `./` and a
            -- trailing separator still contains its files.
            local WC = iota.workspace.create(ROOT .. "/c/./")
            assert(WC:root() == iota.io.resolve(ROOT .. "/c"), WC:root())
            assert(placed(ROOT .. "/c/x.txt") == WC, "a resolved root contains its files")
            -- for_path alone, and a relative path resolved against the cwd.
            assert(iota.workspace.for_path(ROOT .. "/a/b/deep/q") == WB)
            assert(iota.workspace.for_path("/nowhere") == nil)
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn detect_and_open_root_at_the_nearest_marker() {
        let (rt, _d, _r, _v) = setup();
        let (_dir, root) = tmp_root();
        fs_err::create_dir_all(format!("{root}/proj/src")).unwrap();
        fs_err::create_dir(format!("{root}/proj/.git")).unwrap();
        fs_err::create_dir(format!("{root}/plain")).unwrap();
        rt.lua().globals().set("ROOT", root.as_str()).unwrap();
        // Roots come back resolved: on Windows that is `\`-separated, so the
        // expectations are resolved too rather than spelled with `/`.
        rt.exec(r#"function J(rel) return iota.io.resolve(ROOT .. rel) end"#)
            .unwrap();
        rt.exec(
            r#"
            assert(iota.workspace.detect(ROOT .. "/proj/src") == J("/proj"))
            assert(iota.workspace.detect(ROOT .. "/proj") == J("/proj"))
            assert(iota.workspace.detect(ROOT .. "/plain") == nil)
            local ws, created = iota.workspace.open(ROOT .. "/proj/src")
            assert(created and ws:root() == J("/proj") and ws:name() == "proj")
            local again, created2 = iota.workspace.open(ROOT .. "/proj")
            assert(not created2 and again == ws, "found, not duplicated")
            local plain, created3 = iota.workspace.open(ROOT .. "/plain")
            assert(created3 and plain:root() == J("/plain"), "no marker: the directory itself")
            assert(#iota.workspace.list() == 3)
            -- The marker list is a setting.
            iota.settings.set("workspace.markers", { "MARK" })
            assert(iota.workspace.detect(ROOT .. "/proj/src") == nil)
            "#,
        )
        .unwrap();
        fs_err::write(format!("{root}/proj/src/MARK"), "").unwrap();
        rt.exec(r#"assert(iota.workspace.detect(ROOT .. "/proj/src") == J("/proj/src"))"#)
            .unwrap();
    }

    #[tokio::test]
    async fn startup_detection_re_roots_the_default_workspace() {
        let (rt, _d, _r, _v) = setup();
        let (_dir, root) = tmp_root();
        fs_err::create_dir_all(format!("{root}/proj/src")).unwrap();
        fs_err::create_dir(format!("{root}/proj/.git")).unwrap();
        rt.lua().globals().set("ROOT", root.as_str()).unwrap();
        rt.exec(
            r#"
            local proj = iota.io.resolve(ROOT .. "/proj")
            iota.workspace.current():set_root(ROOT .. "/proj/src")
            assert(iota.workspace.__startup() == proj)
            assert(iota.workspace.current():root() == proj)
            -- Idempotent, and a rootless default stays rootless.
            assert(iota.workspace.__startup() == proj)
            iota.workspace.current():set_root(nil)
            assert(iota.workspace.__startup() == nil)
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn ctx_workspace_is_the_buffers_workspace() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("probe_ws", function(ctx)
                 SEEN = ctx.workspace
                 assert(ctx.workspace == iota.workspace.of(ctx.buffer))
               end)"#,
        );
        cmd(&mut r, &rt, &mut d, v, "probe_ws", &[]);
        rt.exec("assert(SEEN == iota.workspace.current() and SEEN:is_default())")
            .unwrap();
        cmd(&mut r, &rt, &mut d, v, "describe-workspace", &[]);
        assert_eq!(
            last_status(&rt).as_deref(),
            Some("default: no root (1 buffer)")
        );
    }

    #[tokio::test]
    async fn edit_places_the_file_in_the_matching_workspace() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = tmp_root();
        fs_err::create_dir_all(format!("{root}/proj/.git")).unwrap();
        fs_err::create_dir_all(format!("{root}/proj/src")).unwrap();
        rt.lua().globals().set("ROOT", root.as_str()).unwrap();
        rt.exec(r#"WS = iota.workspace.open(ROOT .. "/proj")"#)
            .unwrap();
        // The untouched startup scratch is loaded in place and moves to the
        // file's workspace.
        edit(
            &mut r,
            &rt,
            &mut d,
            v,
            &format!("{root}/proj/src/a.txt"),
            "a\n",
        )
        .await;
        rt.exec("assert(iota.workspace.of(iota.buffers()[1]) == WS)")
            .unwrap();
        // A second file outside every root joins the acting workspace as a
        // loose file, because the window's buffer is in WS.
        edit(&mut r, &rt, &mut d, v, &format!("{root}/loose.txt"), "l\n").await;
        rt.exec(
            r#"
            assert(#iota.buffers() == 2)
            assert(iota.workspace.of(iota.buffers()[2]) == WS, "loose file follows the acting workspace")
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn set_workspace_option_writes_the_acting_workspace() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"
            iota.settings.define{ name = "probe_x", type = "integer", default = 1 }
            OTHER = iota.create_buffer("", { workspace = iota.workspace.create("/elsewhere") })
            "#,
        );
        cmd(
            &mut r,
            &rt,
            &mut d,
            v,
            "set-workspace-option",
            &["probe_x", "3"],
        );
        assert_eq!(
            last_status(&rt).as_deref(),
            Some("probe_x = 3 (workspace default)")
        );
        rt.exec(
            r#"
            assert(iota.settings.get("probe_x") == 3)
            assert(iota.settings.get("probe_x", { buffer = OTHER }) == 1, "the other workspace is untouched")
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn workspace_close_refuses_modified_then_kills_with_bang() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"
            WS_B = iota.workspace.create("/ws-b")
            B = iota.create_buffer("", { workspace = WS_B })
            B:insert(0, "unsaved")
            iota.command.define("show_b", function(ctx) iota.buffer.show(ctx, B) end)
            "#,
        );
        cmd(&mut r, &rt, &mut d, v, "show_b", &[]);
        let (_c, focused, _w) = last_layout(&rt);
        cmd(&mut r, &rt, &mut d, focused, "workspace-close", &[]);
        assert_eq!(
            last_message(&rt).as_deref(),
            Some("workspace-close: 1 modified buffer in ws-b; save them or use workspace-close!")
        );
        rt.exec("assert(iota.buffer.is_open(B) and #iota.workspace.list() == 2)")
            .unwrap();
        cmd(&mut r, &rt, &mut d, focused, "workspace-close!", &[]);
        let (seen, layout) = statuses_and_layout(&rt);
        assert!(
            seen.iter().any(|s| s == "closed workspace ws-b"),
            "{seen:?}"
        );
        rt.exec(
            r#"
            assert(not iota.buffer.is_open(B))
            assert(#iota.workspace.list() == 1, "the workspace is gone")
            "#,
        )
        .unwrap();
        // The window fell back to a scratch, which belongs to the default
        // workspace now that its own is closed.
        let (_c, focused, windows) = layout.unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(buffer_path(&rt, focused), None);
        rt.exec("assert(iota.workspace.of(iota.buffers()[#iota.buffers()]) == iota.workspace.current())")
            .unwrap();
        // Closing the default workspace is refused.
        cmd(&mut r, &rt, &mut d, focused, "workspace-close!", &[]);
        assert_eq!(
            last_message(&rt).as_deref(),
            Some("workspace-close: the default workspace cannot be closed")
        );
    }

    /// The session save parks, and an edit made meanwhile is unsaved work
    /// like any other: it stops the close unless that was forced.
    #[tokio::test]
    async fn workspace_close_counts_again_after_saving_the_session() {
        for forced in [false, true] {
            let (rt, mut d, mut r, v) = setup();
            let (_dir, _root) = session_fixture(&rt);
            runtime_define(
                &rt,
                r#"
                WS_B = iota.workspace.create("/ws-b")
                B = iota.create_buffer("", { workspace = WS_B })
                iota.command.define("show_b", function(ctx) iota.buffer.show(ctx, B) end)
                "#,
            );
            cmd(&mut r, &rt, &mut d, v, "show_b", &[]);
            let (_c, focused, _w) = last_layout(&rt);
            let name = if forced {
                "workspace-close!"
            } else {
                "workspace-close"
            };
            cmd(&mut r, &rt, &mut d, focused, name, &[]);
            assert_eq!(d.parked_count(), 1, "parked on the session write");
            rt.exec(r#"B:insert(0, "typed meanwhile")"#).unwrap();
            drive_io(&rt, &mut d).await;

            let open = rt.eval::<bool>("return iota.buffer.is_open(B)").unwrap();
            assert_eq!(open, !forced);
            assert_eq!(
                rt.eval::<usize>("return #iota.workspace.list()").unwrap(),
                if forced { 1 } else { 2 }
            );
            if !forced {
                assert_eq!(
                    last_message(&rt).as_deref(),
                    Some(
                        "workspace-close: 1 modified buffer in ws-b; save them or use workspace-close!"
                    )
                );
            }
        }
    }

    #[tokio::test]
    async fn workspace_close_when_it_holds_every_buffer() {
        // The startup scratch was loaded in place, so the only buffer belongs
        // to the closing workspace; the kill's fallback scratch is created
        // there too and must not block the close.
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = tmp_root();
        fs_err::create_dir_all(format!("{root}/proj/.git")).unwrap();
        rt.lua().globals().set("ROOT", root.as_str()).unwrap();
        rt.exec(r#"WS = iota.workspace.open(ROOT .. "/proj")"#)
            .unwrap();
        edit(&mut r, &rt, &mut d, v, &format!("{root}/proj/a.txt"), "a\n").await;
        rt.exec("assert(#iota.buffers() == 1 and iota.workspace.of(iota.buffers()[1]) == WS)")
            .unwrap();
        // The in-place load kept the window's view, so no layout was emitted.
        cmd(&mut r, &rt, &mut d, v, "workspace-close!", &[]);
        let (seen, layout) = statuses_and_layout(&rt);
        assert!(
            seen.iter().any(|s| s == "closed workspace proj"),
            "{seen:?}"
        );
        let (_c, focused, windows) = layout.unwrap();
        assert_eq!(windows.len(), 1);
        assert_eq!(buffer_path(&rt, focused), None, "a fresh scratch");
        rt.exec(
            r#"
            assert(#iota.workspace.list() == 1)
            assert(#iota.buffers() == 1 and iota.workspace.of(iota.buffers()[1]):is_default())
            "#,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn workspace_close_ignores_a_results_buffer() {
        // A results surface is always a modified scratch; it must not block
        // closing the workspace it was opened in.
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"
            WS_B = iota.workspace.create("/ws-b")
            B = iota.create_buffer("", { workspace = WS_B })
            iota.command.define("show_b", function(ctx) iota.buffer.show(ctx, B) end)
            "#,
        );
        cmd(&mut r, &rt, &mut d, v, "show_b", &[]);
        let (_c, focused, _w) = last_layout(&rt);
        cmd(&mut r, &rt, &mut d, focused, "list-buffers", &[]);
        let (_c, results, _w) = last_layout(&rt);
        rt.exec("assert(iota.workspace.of(iota.buffers()[#iota.buffers()]) == WS_B)")
            .unwrap();
        cmd(&mut r, &rt, &mut d, results, "workspace-close", &[]);
        assert!(statuses(&rt).iter().any(|s| s == "closed workspace ws-b"));
    }

    #[tokio::test]
    async fn workspace_list_rows_and_open_command() {
        let (rt, mut d, mut r, v) = setup();
        let (_dir, root) = tmp_root();
        fs_err::create_dir_all(format!("{root}/proj/.git")).unwrap();
        rt.lua().globals().set("ROOT", root.as_str()).unwrap();
        cmd(
            &mut r,
            &rt,
            &mut d,
            v,
            "workspace-open",
            &[&format!("{root}/proj")],
        );
        let proj = camino::Utf8Path::new(&root).join("proj");
        let opened = format!("opened proj: {proj} (1 buffer)");
        let (seen, layout) = statuses_and_layout(&rt);
        assert!(seen.contains(&opened), "{seen:?}");
        // The window now shows a scratch placed in the new workspace.
        let (_c, focused, _w) = layout.unwrap();
        rt.exec(
            r#"
            local all = iota.buffers()
            assert(#all == 2 and iota.workspace.of(all[2]):name() == "proj")
            "#,
        )
        .unwrap();
        cmd(&mut r, &rt, &mut d, focused, "workspace-list", &[]);
        let (seen, layout) = statuses_and_layout(&rt);
        assert!(seen.iter().any(|s| s == "2 workspaces"), "{seen:?}");
        let (_c, results, _w) = layout.unwrap();
        let text = view_text(&rt, results);
        let rows: Vec<&str> = text.lines().collect();
        assert_eq!(rows.len(), 2, "{text}");
        assert!(rows[0].starts_with("  1   default (1 buffers)"), "{text}");
        assert!(rows[1].starts_with("  2 * proj (1 buffers)"), "{text}");
        assert!(rows[1].ends_with(proj.as_str()), "{text}");
        // Opening the first workspace again switches without creating.
        cmd(
            &mut r,
            &rt,
            &mut d,
            results,
            "workspace-open",
            &[&format!("{root}/proj/anywhere")],
        );
        assert!(
            statuses(&rt)
                .iter()
                .any(|s| s.starts_with("switched to proj:"))
        );
    }

    // ── Keymap enumeration and which-key ────────────────────────────────
    // (docs/help.org)

    /// Run `body` as a one-off command in `v`'s context, so a probe can
    /// call the `ctx`-taking enumeration API and stash its result globally.
    fn in_context(rt: &LuaRuntime, d: &mut Dispatcher, r: &mut InputRouter, v: ViewId, body: &str) {
        runtime_define(
            rt,
            &format!("iota.command.define('rs2_probe', function(ctx) {body} end)"),
        );
        assert!(
            r.feed_command(rt.lua(), d, TEST_CLIENT, v, "rs2_probe", &[])
                .unwrap()
        );
    }

    /// `ROWS` (a `continuations` result) flattened to one comparable line per
    /// entry: `token|run|desc|more|when|origin`.
    fn rows_summary(rt: &LuaRuntime) -> Vec<String> {
        rt.eval::<Vec<String>>(
            r#"local out = {}
               for _, e in ipairs(ROWS) do
                 out[#out + 1] = table.concat({ e.token, tostring(e.run), tostring(e.desc),
                   tostring(e.more), tostring(e.when), tostring(e.origin) }, "|")
               end
               return out"#,
        )
        .unwrap()
    }

    /// The which-key panel's rows as plain text, or `None` when no panel
    /// (of any producer) shows on the view.
    fn panel_text(rt: &LuaRuntime, v: ViewId) -> Option<Vec<String>> {
        crate::panel::winner(rt.lua(), v).map(|data| {
            data.rows
                .iter()
                .map(|spans| spans.iter().map(|(text, _)| text.as_str()).collect())
                .collect()
        })
    }

    /// Bind `v` as the Lua global `RS2_VIEW` for probes that take a handle.
    fn bind_view(rt: &LuaRuntime, v: ViewId) {
        rt.lua()
            .globals()
            .set("RS2_VIEW", ViewHandle::new(v))
            .unwrap();
    }

    fn which_key_active(rt: &LuaRuntime, v: ViewId) -> bool {
        bind_view(rt, v);
        rt.eval::<Option<String>>("return iota.panel.active(RS2_VIEW)")
            .unwrap()
            .as_deref()
            == Some("which-key")
    }

    #[tokio::test]
    async fn is_metadata_is_public() {
        let (rt, _d, _r, _v) = setup();
        assert!(
            rt.eval::<bool>(
                r#"return iota.keymap.is_metadata("run") and iota.keymap.is_metadata("when")
                   and iota.keymap.is_metadata("desc") and iota.keymap.is_metadata("capture")
                   and not iota.keymap.is_metadata("C-x")"#
            )
            .unwrap()
        );
    }

    #[tokio::test]
    async fn continuations_merge_state_mode_and_base_first_wins_per_token() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("rs2_named", function() end, { desc = "From the command" })
               iota.state.define("rs2", {
                 fallback = function() end,
                 keymaps = { ["C-x"] = {
                   ["a"] = { run = function() end, desc = "State a" },
                   ["b"] = { run = "rs2_named" },
                   ["p"] = { ["q"] = { run = function() end } },
                 } },
               })
               iota.keymap.base["C-x"] = {
                 ["a"] = { run = function() end, desc = "Base a" },
                 ["c"] = { run = function() end, desc = "Base c" },
                 ["p"] = { run = function() end, desc = "Base p" },
               }
               iota.mode.define("rs2_mode", { category = "service", keybindings = {
                 ["C-x"] = { ["m"] = { run = function() end, desc = "Mode m" } },
               } })"#,
        );
        set_state(&rt, v, "rs2");
        in_context(
            &rt,
            &mut d,
            &mut r,
            v,
            r#"iota.mode.__active[ctx.buffer:id()] = { "rs2_mode" }
               ROWS = iota.keymap.continuations(ctx, { "C-x" })"#,
        );
        assert_eq!(
            rows_summary(&rt),
            [
                // Sorted by token; the state wins `a` over base.
                "a|<function>|State a|false|true|state:rs2",
                // A name with no binding desc reports its command's.
                "b|rs2_named|From the command|false|true|state:rs2",
                "c|<function>|Base c|false|true|base",
                "m|<function>|Mode m|false|true|mode:rs2_mode (service)",
                // The state only continues `p`, and base completes it: `more`
                // merges across maps, and the run comes from the first that has
                // one.
                "p|<function>|Base p|true|true|base",
            ]
        );
    }

    #[tokio::test]
    async fn continuations_evaluate_when_and_fall_through_like_walk() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.state.define("rs2w", {
                 fallback = function() end,
                 keymaps = { ["C-x"] = {
                   ["a"] = { run = function() end, when = function() return false end, desc = "Declined" },
                   ["b"] = { run = function() end, when = function() error("boom") end, desc = "Raised" },
                   ["c"] = { run = function() end, when = function() return false end, desc = "Only" },
                   ["d"] = { run = "rs2_no_such", desc = "Ghost" },
                   ["e"] = { run = function() end, when = function() error("alone") end, desc = "Alone" },
                 } },
               })
               iota.keymap.base["C-x"] = {
                 ["a"] = { run = function() end, desc = "Base a" },
                 ["b"] = { run = function() end, desc = "Base b" },
               }"#,
        );
        set_state(&rt, v, "rs2w");
        in_context(
            &rt,
            &mut d,
            &mut r,
            v,
            r#"ROWS = iota.keymap.continuations(ctx, { "C-x" })"#,
        );
        let rows = rows_summary(&rt);
        assert_eq!(
            rows[0], "a|<function>|Base a|false|true|base",
            "a declined falls through"
        );
        assert_eq!(
            rows[1], "b|<function>|Base b|false|true|base",
            "a raise falls through"
        );
        assert_eq!(
            rows[2], "c|<function>|Only|false|false|state:rs2w",
            "nothing below: reported declined"
        );
        assert_eq!(
            rows[3],
            "d|rs2_no_such (unknown command)|Ghost|false|false|state:rs2w"
        );
        assert!(
            rows[4].starts_with("e|<function>|Alone|false|error: ") && rows[4].contains("alone"),
            "{}",
            rows[4]
        );
    }

    #[tokio::test]
    async fn continuations_of_an_exclusive_state_see_only_its_map() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.state.define("rs2x", {
                 exclusive = true,
                 fallback = function() end,
                 keymaps = { ["C-x"] = { ["a"] = { run = function() end, desc = "Own" } } },
               })
               iota.keymap.base["C-x"] = { ["b"] = { run = function() end, desc = "Base b" } }"#,
        );
        set_state(&rt, v, "rs2x");
        in_context(
            &rt,
            &mut d,
            &mut r,
            v,
            r#"ROWS = iota.keymap.continuations(ctx, { "C-x" })"#,
        );
        assert_eq!(
            rows_summary(&rt),
            ["a|<function>|Own|false|true|state:rs2x"]
        );
    }

    #[tokio::test]
    async fn which_key_fires_once_after_its_delay_and_closes_with_the_entry() {
        // emacs: `C-x` is a prefix that waits forever, so the which-key
        // deadline is the only one armed.
        let (rt, mut d, mut r, v) = setup_emacs();
        runtime_define(&rt, r#"iota.settings.set("which_key.delay", 100)"#);
        let armed_at = Instant::now();
        key(&mut r, &rt, &mut d, v, "C-x");
        assert!(has_pending(rt.lua(), v));
        let deadline = r.next_deadline(rt.lua()).unwrap(); // which-key armed
        assert!(deadline <= armed_at + Duration::from_millis(150));
        assert!(!which_key_active(&rt, v), "nothing paints before the delay");
        assert!(
            !r.fire_which_key_due(rt.lua(), Instant::now()).unwrap(),
            "not due yet"
        );

        assert!(
            r.fire_which_key_due(rt.lua(), deadline + Duration::from_millis(1))
                .unwrap()
        );
        assert!(which_key_active(&rt, v));
        let rows = panel_text(&rt, v).unwrap();
        assert!(
            rows.iter().any(|row| row.contains("u  Undo")),
            "rows carry token and desc: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("C-s  Save the buffer")),
            "every continuation is on the panel: {rows:?}"
        );
        assert!(
            r.next_deadline(rt.lua()).is_none(),
            "fires once: the deadline is consumed"
        );
        assert!(
            !r.fire_which_key_due(rt.lua(), deadline + Duration::from_secs(1))
                .unwrap()
        );

        // The next key completes the sequence; the hint closes with the entry.
        key(&mut r, &rt, &mut d, v, "u");
        assert!(!has_pending(rt.lua(), v));
        assert!(!which_key_active(&rt, v));
    }

    #[tokio::test]
    async fn which_key_is_off_under_false_and_immediate_under_zero() {
        let (rt, mut d, mut r, v) = setup_emacs();
        runtime_define(&rt, r#"iota.settings.set("which_key.delay", false)"#);
        key(&mut r, &rt, &mut d, v, "C-x");
        assert!(has_pending(rt.lua(), v));
        assert!(r.next_deadline(rt.lua()).is_none(), "false arms nothing");
        key(&mut r, &rt, &mut d, v, "C-g"); // emacs: keyboard-quit drops the prefix
        assert!(!has_pending(rt.lua(), v));

        runtime_define(&rt, r#"iota.settings.set("which_key.delay", 0)"#);
        key(&mut r, &rt, &mut d, v, "C-x");
        assert!(which_key_active(&rt, v), "zero paints with the key");
        assert!(r.next_deadline(rt.lua()).is_none());
        key(&mut r, &rt, &mut d, v, "C-g");
        assert!(!which_key_active(&rt, v));
    }

    #[tokio::test]
    async fn which_key_closes_when_the_ambiguity_timeout_dispatches() {
        // An ambiguous node (`g` runs and `gx` continues) keeps its timeout:
        // the hint shows, then closes when the shorter binding fires.
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.settings.set("which_key.delay", 100)
               iota.state.define("rs2amb", {
                 fallback = function() end,
                 keymaps = { ["g"] = {
                   run = function() FIRED = "g" end, desc = "Short",
                   ["x"] = { run = function() FIRED = "gx" end, desc = "Long" },
                 } },
               })"#,
        );
        set_state(&rt, v, "rs2amb");
        key(&mut r, &rt, &mut d, v, "g");
        let hint = r.next_deadline(rt.lua()).unwrap();
        let timeout = r.next_timeout_deadline(rt.lua()).unwrap();
        assert!(hint < timeout, "the hint comes first at the defaults");
        assert!(
            r.fire_which_key_due(rt.lua(), hint + Duration::from_millis(1))
                .unwrap()
        );
        assert_eq!(panel_text(&rt, v).unwrap(), ["x  Long"]);
        assert_eq!(
            r.next_timeout_deadline(rt.lua()),
            Some(timeout),
            "an ambiguous prefix keeps its timeout"
        );
        r.fire_next_due(rt.lua(), &mut d, timeout + Duration::from_millis(1))
            .unwrap();
        assert_eq!(rt.eval::<String>("FIRED").unwrap(), "g");
        assert!(!has_pending(rt.lua(), v));
        assert!(!which_key_active(&rt, v));
    }

    #[tokio::test]
    async fn a_painted_pure_prefix_waits_for_its_key() {
        // vim's `C-w` has no binding of its own: once the hint is up the
        // timeout that would only have dropped the prefix is canceled.
        let (rt, mut d, mut r, v) = setup();
        runtime_define(&rt, r#"iota.settings.set("which_key.delay", 100)"#);
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "C-w");
        assert!(
            r.next_timeout_deadline(rt.lua()).is_some(),
            "armed until the hint paints"
        );
        let hint = r.next_deadline(rt.lua()).unwrap();
        assert!(
            r.fire_which_key_due(rt.lua(), hint + Duration::from_millis(1))
                .unwrap()
        );
        let rows = panel_text(&rt, v).unwrap();
        assert!(
            rows.iter().any(|row| row.contains("q  Close the window")),
            "{rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("s  Split the window")),
            "{rows:?}"
        );
        assert!(
            r.next_timeout_deadline(rt.lua()).is_none(),
            "the timeout is cancelled"
        );
        assert!(r.next_deadline(rt.lua()).is_none());
        assert!(has_pending(rt.lua(), v), "the prefix stays pending");
        // `s` completes it (the split lands as a window effect; the hint closes).
        key(&mut r, &rt, &mut d, v, "s");
        assert!(!has_pending(rt.lua(), v));
        assert!(!which_key_active(&rt, v));
    }

    #[tokio::test]
    async fn which_key_closes_and_rearms_when_the_prefix_extends() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.settings.set("which_key.delay", 100)
               iota.state.define("rs2deep", {
                 fallback = function() end,
                 keymaps = { ["a"] = { desc = "Top",
                   ["b"] = { desc = "Mid",
                     ["c"] = { run = function() DONE = true end, desc = "Leaf" } } } },
               })"#,
        );
        set_state(&rt, v, "rs2deep");
        key(&mut r, &rt, &mut d, v, "a");
        let hint = r.next_deadline(rt.lua()).unwrap();
        r.fire_which_key_due(rt.lua(), hint + Duration::from_millis(1))
            .unwrap();
        assert_eq!(
            panel_text(&rt, v).unwrap(),
            ["b  +Mid"],
            "a prefix row is marked +"
        );

        key(&mut r, &rt, &mut d, v, "b");
        assert!(
            !which_key_active(&rt, v),
            "the stale hint closes with the key"
        );
        let hint = r.next_deadline(rt.lua()).unwrap(); // re-armed for the longer prefix
        r.fire_which_key_due(rt.lua(), hint + Duration::from_millis(1))
            .unwrap();
        assert_eq!(panel_text(&rt, v).unwrap(), ["c  Leaf"]);

        key(&mut r, &rt, &mut d, v, "c");
        assert!(rt.eval::<bool>("DONE").unwrap());
        assert!(!which_key_active(&rt, v));
    }

    #[tokio::test]
    async fn which_key_rows_ignore_the_pending_count_and_register() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(&rt, r#"iota.settings.set("which_key.delay", 0)"#);
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "3");
        assert!(!which_key_active(&rt, v), "a count alone is no prefix");
        key(&mut r, &rt, &mut d, v, "\"");
        assert_eq!(panel_text(&rt, v).unwrap(), ["awaiting register"]);
        key(&mut r, &rt, &mut d, v, "a");
        assert!(
            !which_key_active(&rt, v),
            "the register name closes the wait"
        );
        key(&mut r, &rt, &mut d, v, "g");
        let rows = panel_text(&rt, v).unwrap();
        assert!(
            rows.iter()
                .any(|row| row.contains("g  Go to the first line")),
            "{rows:?}"
        );
        assert!(
            rows.iter()
                .all(|row| !row.contains("awaiting") && !row.starts_with('3')),
            "{rows:?}"
        );
        bind_view(&rt, v);
        assert_eq!(
            rt.eval::<(u32, String)>(
                r#"local p = iota.keymap.pending(RS2_VIEW)
                   return p.count, p.register"#,
            )
            .unwrap(),
            (3, "a".to_owned()),
            "the count and register ride the entry untouched"
        );
    }

    #[tokio::test]
    async fn which_key_shows_the_awaiting_row_for_a_capture() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abc")
            .unwrap();
        runtime_define(&rt, r#"iota.settings.set("which_key.delay", 0)"#);
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "m");
        assert_eq!(panel_text(&rt, v).unwrap(), ["awaiting argument"]);
        assert!(
            r.next_timeout_deadline(rt.lua()).is_none(),
            "a capture has no timeout"
        );
        key(&mut r, &rt, &mut d, v, "a");
        assert!(!has_pending(rt.lua(), v));
        assert!(!which_key_active(&rt, v));
    }

    #[tokio::test]
    async fn a_state_switch_is_not_a_prefix() {
        // vim's `d` enters operator-pending: nothing is pending, nothing
        // arms, nothing shows.
        let (rt, mut d, mut r, v) = setup();
        runtime_define(&rt, r#"iota.settings.set("which_key.delay", 0)"#);
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "d");
        assert!(!has_pending(rt.lua(), v));
        assert!(r.next_deadline(rt.lua()).is_none());
        assert!(!which_key_active(&rt, v));
    }

    #[tokio::test]
    async fn forget_view_drops_the_pending_entry_and_its_deadlines() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        assert!(r.next_deadline(rt.lua()).is_some());
        InputRouter::forget_view(rt.lua(), v);
        assert!(!has_pending(rt.lua(), v));
        assert!(
            r.next_deadline(rt.lua()).is_none(),
            "no deadline outlives its view"
        );
    }

    #[tokio::test]
    async fn a_timeout_on_a_closed_view_drops_the_entry() {
        // A second safeguard besides forget_view: even if a pending entry
        // outlived its view, the timeout must consume it and not leave a
        // past-due deadline the loop would spin on.
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "g");
        let deadline = r.next_timeout_deadline(rt.lua()).unwrap();
        {
            let mut editor = rt.lua().app_data_mut::<Editor>().unwrap();
            editor.close_view(v).unwrap();
        }
        assert!(
            r.fire_next_due(rt.lua(), &mut d, deadline + Duration::from_millis(1))
                .is_err(),
            "the context build fails on the closed view"
        );
        assert!(
            r.next_deadline(rt.lua()).is_none(),
            "the entry went with the failure"
        );
    }

    #[tokio::test]
    async fn which_key_delay_takes_integers_and_false_from_the_command_line() {
        let (rt, mut d, mut r, v) = setup();
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "set-option",
                &["which_key.delay".to_owned(), "250".to_owned()]
            )
            .unwrap()
        );
        in_context(
            &rt,
            &mut d,
            &mut r,
            v,
            r#"GOT = iota.settings.get("which_key.delay", { buffer = ctx.buffer })"#,
        );
        assert_eq!(rt.eval::<i64>("GOT").unwrap(), 250);
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "set-option",
                &["which_key.delay".to_owned(), "false".to_owned()]
            )
            .unwrap()
        );
        in_context(
            &rt,
            &mut d,
            &mut r,
            v,
            r#"GOT = iota.settings.get("which_key.delay", { buffer = ctx.buffer })"#,
        );
        assert!(!rt.eval::<bool>("GOT").unwrap());
        // The union type still refuses what neither member accepts.
        assert!(
            rt.exec(r#"iota.settings.set("which_key.delay", "soon")"#)
                .unwrap_err()
                .to_string()
                .contains("expects a integer|boolean")
        );
    }

    #[tokio::test]
    async fn which_key_packs_columns_by_height_and_clips_to_the_width() {
        let (rt, mut d, mut r, v) = setup();
        // 25 continuations under `panel.max_height` 10: three columns of nine
        // rows, each column a third of `panel.max_width` (60) less the gap —
        // 18 cells — so a long description clips with an ellipsis while the
        // short ones pad to the column.
        runtime_define(
            &rt,
            r#"iota.settings.set("which_key.delay", 0)
               local map = {}
               for i = 1, 25 do
                 local tok = string.char(string.byte("a") + i - 1)
                 map[tok] = { run = function() end, desc = "D" .. i }
               end
               map["a"].desc = "A description far longer than its column"
               map["z"] = { ["z"] = { run = function() end } }
               iota.state.define("rs2pack", { fallback = function() end, keymaps = { ["x"] = map } })"#,
        );
        set_state(&rt, v, "rs2pack");
        key(&mut r, &rt, &mut d, v, "x");
        let rows = panel_text(&rt, v).unwrap();
        assert_eq!(rows.len(), 9, "{rows:?}");
        assert_eq!(rows[0], "a  A description …  j  D10              s  D19");
        assert_eq!(rows[8], "i  D9               r  D18");
        assert!(
            rows.iter().any(|row| row.ends_with("z  +prefix")),
            "{rows:?}"
        );
        assert!(
            rows.iter().all(|row| row.chars().count() <= 60),
            "within panel.max_width: {rows:?}"
        );
    }

    #[tokio::test]
    async fn the_operator_registries_carry_a_desc() {
        let (rt, _d, _r, _v) = setup();
        assert_eq!(
            rt.eval::<(String, String, String)>(
                r#"return iota.motion.describe("w").desc, iota.textobject.describe("iw").desc,
                          iota.operator.describe("delete").desc"#
            )
            .unwrap(),
            (
                "To the next word start".to_owned(),
                "Inner word".to_owned(),
                "Delete into the register".to_owned()
            )
        );
        assert!(
            rt.eval::<bool>(r#"return iota.motion.describe("nope") == nil"#)
                .unwrap()
        );
        // Every shipped motion, text object and operator is described.
        let missing: Vec<String> = rt
            .eval(
                r#"local out = {}
                   for _, reg in ipairs({ "motion", "textobject", "operator" }) do
                     for name in pairs(iota[reg].__defs) do
                       local m = iota[reg].describe(name)
                       if not (m and m.desc) then out[#out + 1] = reg .. ":" .. name end
                     end
                   end
                   table.sort(out)
                   return out"#,
            )
            .unwrap();
        assert!(missing.is_empty(), "undescribed: {missing:?}");
    }

    // ── Parameters, the front door and the reader ────────────────────────
    // (docs/commands.org)

    /// A probe command with two string parameters that records its call.
    fn define_two(rt: &LuaRuntime) {
        runtime_define(
            rt,
            r#"CALLS = {}
               iota.command.define("two", function(ctx, first, second)
                 CALLS[#CALLS + 1] = { first = first, second = second, state = ctx.state,
                   key = ctx.key, args1 = ctx.args and ctx.args[1], args2 = ctx.args and ctx.args[2] }
               end, { desc = "Two strings", params = {
                 { "first", prompt = "First: " },
                 { "second", prompt = "Second: " },
               } })"#,
        );
    }

    fn calls(rt: &LuaRuntime) -> Vec<(String, String)> {
        rt.eval::<Vec<Vec<String>>>(
            r#"local out = {}
               for i, c in ipairs(CALLS) do out[i] = { tostring(c.first), tostring(c.second) } end
               return out"#,
        )
        .unwrap()
        .into_iter()
        .map(|pair| (pair[0].clone(), pair[1].clone()))
        .collect()
    }

    fn type_line(r: &mut InputRouter, rt: &LuaRuntime, d: &mut Dispatcher, v: ViewId, line: &str) {
        r.feed_text(rt.lua(), d, TEST_CLIENT, v, line).unwrap();
        r.feed_key(rt.lua(), d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
    }

    #[tokio::test]
    async fn typed_arguments_skip_the_reader() {
        let (rt, mut d, mut r, v) = setup();
        define_two(&rt);
        set_state(&rt, v, "normal");
        assert!(
            r.feed_command(
                rt.lua(),
                &mut d,
                TEST_CLIENT,
                v,
                "two",
                &["a".to_owned(), "b".to_owned()]
            )
            .unwrap()
        );
        assert_eq!(calls(&rt), [("a".to_owned(), "b".to_owned())]);
        assert_eq!(
            view_state(rt.lua(), v).unwrap(),
            "normal",
            "the state never changed"
        );
        // `ctx.args` still holds the raw strings for a body that reads it.
        assert_eq!(
            rt.eval::<(String, String)>("return CALLS[1].args1, CALLS[1].args2")
                .unwrap(),
            ("a".to_owned(), "b".to_owned())
        );
        // A command without params is stored raw: no front door, no body slot.
        assert!(
            rt.eval::<bool>(r#"return iota.command.__bodies["two"] ~= nil and iota.command.__bodies["save"] ~= nil
                                 and iota.command.__bodies["quit"] == nil
                                 and iota.command.__defs["two"] ~= iota.command.__bodies["two"]"#)
                .unwrap()
        );
    }

    #[tokio::test]
    async fn two_prompts_read_in_one_entry_then_run_in_the_resting_context() {
        let (rt, mut d, mut r, v) = setup();
        define_two(&rt);
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "two");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(statuses(&rt).iter().any(|s| s == "First: "));
        assert!(calls(&rt).is_empty());

        type_line(&mut r, &rt, &mut d, v, "hello world");
        // Still reading: the second prompt swapped in without leaving the state.
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(statuses(&rt).iter().any(|s| s == "Second: "));
        assert!(calls(&rt).is_empty());

        type_line(&mut r, &rt, &mut d, v, "");
        assert_eq!(calls(&rt), [("hello world".to_owned(), "".to_owned())]);
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        // The body saw the resting state and no key; `ctx.args` holds the raw
        // strings in parameter order.
        assert_eq!(
            rt.eval::<(String, String, String, String)>(
                "return CALLS[1].state, tostring(CALLS[1].key), CALLS[1].args1, CALLS[1].args2"
            )
            .unwrap(),
            (
                "normal".to_owned(),
                "nil".to_owned(),
                "hello world".to_owned(),
                "".to_owned()
            )
        );
        assert_eq!(
            last_status(&rt).as_deref(),
            Some(""),
            "the prompt is cleared"
        );
    }

    #[tokio::test]
    async fn cancel_after_the_first_value_calls_nothing() {
        let (rt, mut d, mut r, v) = setup();
        define_two(&rt);
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "two");
        type_line(&mut r, &rt, &mut d, v, "kept?");
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert!(calls(&rt).is_empty());
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        // The next invocation starts fresh: nothing of the first value remains.
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "two x y");
        assert_eq!(calls(&rt), [("x".to_owned(), "y".to_owned())]);
    }

    #[tokio::test]
    async fn a_number_parameter_validates_and_reprompts() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("times", function(ctx, n) GOT = n end,
                 { params = { { "n", type = "number", prompt = "How many: " } } })"#,
        );
        set_state(&rt, v, "normal");
        // Invalid on the invocation line: re-prompted, not reported as usage.
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "times abc");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        let effects = ui_effects(&rt);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Message(m) if m == "not a number: abc")),
            "{effects:?}"
        );
        // Invalid at the prompt: the message, the line cleared, still reading.
        type_line(&mut r, &rt, &mut d, v, "twelve");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(
            ui_effects(&rt)
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Message(m) if m == "not a number: twelve"))
        );
        assert!(rt.eval::<bool>("return GOT == nil").unwrap());
        type_line(&mut r, &rt, &mut d, v, "12");
        assert_eq!(rt.eval::<i64>("return GOT").unwrap(), 12);
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        // An empty answer to a non-string parameter is a mistake, not a value.
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "times");
        type_line(&mut r, &rt, &mut d, v, "");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(
            ui_effects(&rt)
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Message(m) if m == "n is required"))
        );
    }

    #[tokio::test]
    async fn an_optional_predicate_skips_the_prompt_when_it_holds() {
        // `save` on a pathed buffer never asks (the predicate holds); the
        // pathless case is covered by save_on_a_pathless_buffer_prompts_for_a_path.
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/pathed.txt", dir.path().display());
        fs_err::write(&path, "x").unwrap();
        r.feed_command(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "edit",
            std::slice::from_ref(&path),
        )
        .unwrap();
        drive_io(&rt, &mut d).await;
        set_state(&rt, v, "normal");
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "save", &[])
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal", "never prompted");
        drive_io(&rt, &mut d).await;
        assert!(statuses(&rt).iter().any(|s| s.starts_with("wrote ")));
    }

    #[tokio::test]
    async fn a_default_shows_in_the_prompt_and_an_empty_submit_takes_it() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("greet", function(ctx, who) WHO = who end, { params = {
                 { "who", prompt = "Greet: ", default = function(ctx, sofar) return "world" end },
               } })
               iota.command.define("salute", function(ctx, who) WHO = who end, { params = {
                 { "who", prompt = "Greet", default = "there" },
               } })"#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "greet");
        assert!(statuses(&rt).iter().any(|s| s == "Greet (default world): "));
        type_line(&mut r, &rt, &mut d, v, "");
        assert_eq!(rt.eval::<String>("return WHO").unwrap(), "world");
        // A typed answer wins over the default; a prompt without a colon
        // takes the default after it. (Named without a trailing digit: the
        // ex grammar would read `greet2` as `greet 2`.)
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "salute");
        let seen = statuses(&rt);
        assert!(
            seen.iter().any(|s| s == "Greet(default there) "),
            "{seen:?}"
        );
        type_line(&mut r, &rt, &mut d, v, "you");
        assert_eq!(rt.eval::<String>("return WHO").unwrap(), "you");
    }

    #[tokio::test]
    async fn a_raising_callback_cancels_the_invocation_with_its_message() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("boom", function(ctx, x) RAN = true end, { params = {
                 { "x", default = function() error("no default today") end },
               } })"#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "boom");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        assert!(rt.eval::<bool>("return RAN == nil").unwrap());
        let effects = ui_effects(&rt);
        assert!(
            effects.iter().any(|e| matches!(e, ui::UiEffect::Message(m) if m.starts_with("boom: ") && m.contains("no default today"))),
            "{effects:?}"
        );
    }

    #[tokio::test]
    async fn completion_in_a_buffer_prompt_lists_buffers_not_commands() {
        let (rt, mut d, mut r, v) = setup();
        // Buffer names are absolute paths here, and a macOS tempdir alone
        // fills the default 60-column panel: the rows would clip before the
        // file name the assertions look for.
        rt.exec(r#"iota.settings.set("completion.max_width", 200)"#)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/zeta.txt", dir.path().display());
        fs_err::write(&path, "z").unwrap();
        r.feed_command(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "edit",
            std::slice::from_ref(&path),
        )
        .unwrap();
        drive_io(&rt, &mut d).await;
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "buffer");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ze").unwrap();
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<tab>", None)
            .unwrap();
        let rows = panel_text(&rt, v).unwrap_or_default();
        assert!(rows.iter().any(|row| row.contains("zeta.txt")), "{rows:?}");
        assert!(
            rows.iter().all(|row| !row.contains("search-next")),
            "command names must not appear in a buffer prompt: {rows:?}"
        );
        // A second <tab> selects the first row; <cr> then accepts it into the
        // line (the state reimplements the completion keys' convention) and the
        // entry stays open; the next <cr> submits the completed name.
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<tab>", None)
            .unwrap();
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
        bind_view(&rt, v);
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(
            rt.eval::<String>("return iota.commandline.line(RS2_VIEW)")
                .unwrap()
                .ends_with("zeta.txt")
        );
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<cr>", None)
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        assert!(
            statuses(&rt).iter().any(|s| s.ends_with("zeta.txt")),
            "switched to it"
        );
    }

    #[tokio::test]
    async fn named_keys_pass_through_the_front_door() {
        // vim's `:w!` runs `save` with `{ force = true }` and no path: the
        // front door leaves the named key for the body.
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"local body = iota.command.__bodies.save
               iota.command.__bodies.save = function(ctx, path)
                 FORCE = ctx.args and ctx.args.force
                 PATH = path
                 return body(ctx, path)
               end"#,
        );
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/forced.txt", dir.path().display());
        fs_err::write(&path, "x").unwrap();
        r.feed_command(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "edit",
            std::slice::from_ref(&path),
        )
        .unwrap();
        drive_io(&rt, &mut d).await;
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "w!");
        drive_io(&rt, &mut d).await;
        assert!(
            rt.eval::<bool>("return FORCE == true and PATH == nil")
                .unwrap()
        );
    }

    /// Project roots `a` (the default workspace) and `b`, each holding a
    /// `shared.txt` that names its own root. Returns `b`'s root and the
    /// view of the window showing workspace `b`.
    async fn two_workspaces(
        rt: &LuaRuntime,
        d: &mut Dispatcher,
        r: &mut InputRouter,
        v: ViewId,
        base: &camino::Utf8Path,
    ) -> (camino::Utf8PathBuf, ViewId) {
        let (a, b) = (base.join("a"), base.join("b"));
        for (root, text) in [(&a, "needle in A"), (&b, "needle in B")] {
            fs_err::create_dir_all(root.join(".git")).unwrap();
            fs_err::write(root.join("shared.txt"), text).unwrap();
        }
        install_project_search(rt, v, &a);
        cmd(r, rt, d, v, "workspace-open", &[b.as_str()]);
        drive_io(rt, d).await;
        let (_, w, _) = last_layout(rt);
        set_state(rt, w, "normal");
        (b, w)
    }

    #[tokio::test]
    async fn project_search_from_list_commands_searches_the_acting_workspace() {
        for via_list in [false, true] {
            let (rt, mut d, mut r, v) = setup();
            let dir = tempfile::tempdir().unwrap();
            let base = fixture_root(&dir);
            let (_b, w) = two_workspaces(&rt, &mut d, &mut r, v, &base).await;
            if via_list {
                cmd(&mut r, &rt, &mut d, w, "list-commands", &["project-search"]);
                let (results, _, text) = results_window(&rt);
                assert!(text.starts_with("project-search <pattern>"), "{text}");
                key(&mut r, &rt, &mut d, results, "<cr>");
            } else {
                cmd(&mut r, &rt, &mut d, w, "project-search", &[]);
            }
            type_line(&mut r, &rt, &mut d, w, "needle");
            drive_io(&rt, &mut d).await;
            let (_, _, text) = results_window(&rt);
            assert!(text.contains("needle in B"), "via_list={via_list}: {text}");
        }
    }

    /// Run the `list-commands` row of `name` from the window `w`.
    fn run_row(
        rt: &LuaRuntime,
        d: &mut Dispatcher,
        r: &mut InputRouter,
        w: ViewId,
        name: &str,
    ) -> mlua::Result<()> {
        cmd(r, rt, d, w, "list-commands", &[name]);
        let (results, _, text) = results_window(rt);
        assert!(text.starts_with(name), "{text}");
        r.feed_key(rt.lua(), d, TEST_CLIENT, results, "<cr>", None)
            .map(|_| ())
    }

    #[tokio::test]
    async fn describe_workspace_from_list_commands_describes_the_acting_one() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let (_b, w) = two_workspaces(&rt, &mut d, &mut r, v, &fixture_root(&dir)).await;
        cmd(&mut r, &rt, &mut d, w, "describe-workspace", &[]);
        assert!(
            statuses(&rt).iter().any(|s| s.starts_with("b: ")),
            "control"
        );
        let outcome = run_row(&rt, &mut d, &mut r, w, "describe-workspace");
        assert!(outcome.is_ok(), "{outcome:?}");
    }

    #[tokio::test]
    async fn workspace_close_from_list_commands_closes_the_acting_one() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let (_b, w) = two_workspaces(&rt, &mut d, &mut r, v, &fixture_root(&dir)).await;
        let outcome = run_row(&rt, &mut d, &mut r, w, "workspace-close");
        assert!(outcome.is_ok(), "{outcome:?}");
    }

    #[tokio::test]
    async fn set_workspace_option_from_list_commands_sets_the_acting_workspace() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let (_b, w) = two_workspaces(&rt, &mut d, &mut r, v, &fixture_root(&dir)).await;
        let _ = ui_effects(&rt);
        run_row(&rt, &mut d, &mut r, w, "set-workspace-option").unwrap();
        type_line(&mut r, &rt, &mut d, w, "indent_width");
        type_line(&mut r, &rt, &mut d, w, "7");
        let seen = messages(&rt);
        assert!(
            seen.iter().any(|m| m == "indent_width = 7 (workspace b)"),
            "{seen:?}"
        );
    }

    #[tokio::test]
    async fn session_save_from_list_commands_saves_the_acting_workspace() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let base = fixture_root(&dir);
        rt.lua()
            .globals()
            .set("STATE", base.join("state").as_str())
            .unwrap();
        rt.exec("iota.paths.state = STATE").unwrap();
        let (_b, w) = two_workspaces(&rt, &mut d, &mut r, v, &base).await;
        let _ = ui_effects(&rt);
        run_row(&rt, &mut d, &mut r, w, "session-save").unwrap();
        drive_io(&rt, &mut d).await;
        let seen = messages(&rt);
        assert!(
            seen.iter()
                .any(|m| m.starts_with("saved ") && m.replace('\\', "/").contains("sessions/b-")),
            "{seen:?}"
        );
    }

    /// The results window is reused across workspaces and its buffer stays
    /// in the workspace it was first opened from, which is the root `<cr>`
    /// resolves the relative path against.
    #[tokio::test]
    async fn a_reused_results_window_jumps_into_the_workspace_searched() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let base = fixture_root(&dir);
        let (a, b) = (base.join("a"), base.join("b"));
        for (root, text) in [(&a, "needle in A"), (&b, "needle in B")] {
            fs_err::create_dir_all(root.join(".git")).unwrap();
            fs_err::write(root.join("shared.txt"), text).unwrap();
        }
        install_project_search(&rt, v, &a);
        cmd(&mut r, &rt, &mut d, v, "project-search", &["needle"]);
        drive_io(&rt, &mut d).await;
        let (results, _, text) = results_window(&rt);
        assert!(text.contains("needle in A"), "{text}");

        // Back to the file window, as a user would.
        press(&mut r, &rt, &mut d, results, &["C-w", "w"]);
        let (_, back, _) = last_layout(&rt);
        assert_eq!(back, v, "control: the origin window has focus");
        rt.lua().globals().set("B", b.as_str()).unwrap();
        rt.exec("iota.workspace.open(B)").unwrap();
        cmd(
            &mut r,
            &rt,
            &mut d,
            v,
            "edit",
            &[b.join("shared.txt").as_str()],
        );
        drive_io(&rt, &mut d).await;
        assert_eq!(view_text(&rt, v), "needle in B", "control: loaded in place");
        set_state(&rt, v, "normal");
        cmd(&mut r, &rt, &mut d, v, "project-search", &["needle"]);
        drive_io(&rt, &mut d).await;
        let shown = view_text(&rt, results);
        assert!(shown.contains("needle in B"), "control: {shown:?}");

        let _ = ui_effects(&rt);
        key(&mut r, &rt, &mut d, results, "<cr>");
        drive_io(&rt, &mut d).await;
        let (_, focused, _) = last_layout(&rt);
        assert_eq!(view_text(&rt, focused), "needle in B");
    }

    /// The same stale workspace reached through `list-commands`: the rows
    /// come from the default root and `<cr>` resolves them against the
    /// root of the window the search was asked from.
    #[tokio::test]
    async fn a_search_from_list_commands_opens_the_file_its_row_shows() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let (_b, w) = two_workspaces(&rt, &mut d, &mut r, v, &fixture_root(&dir)).await;
        run_row(&rt, &mut d, &mut r, w, "project-search").unwrap();
        type_line(&mut r, &rt, &mut d, w, "needle");
        drive_io(&rt, &mut d).await;
        let (results, _, row) = results_window(&rt);
        key(&mut r, &rt, &mut d, results, "<cr>");
        drive_io(&rt, &mut d).await;
        let (_, focused, _) = last_layout(&rt);
        let opened = view_text(&rt, focused);
        assert!(row.contains(&opened), "row {row:?} opened {opened:?}");
    }

    #[tokio::test]
    async fn list_commands_enter_on_a_parameterised_row_reads_in_the_origin_view() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        cmd(&mut r, &rt, &mut d, v, "list-commands", &["edit"]);
        let (results, _, text) = results_window(&rt);
        let line = text
            .lines()
            .position(|l| l.starts_with("edit <path>"))
            .unwrap(); // the edit row
        // Move the results caret onto the row and press <cr>.
        for _ in 0..line {
            key(&mut r, &rt, &mut d, results, "j");
        }
        key(&mut r, &rt, &mut d, results, "<cr>");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(statuses(&rt).iter().any(|s| s == "File: "));
    }

    #[tokio::test]
    async fn set_option_reads_the_name_then_the_value_with_the_current_one_as_default() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.settings.define({ name = "probe_mx", type = "integer", default = 4 })"#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "set-option");
        assert!(statuses(&rt).iter().any(|s| s == "Set option: "));
        type_line(&mut r, &rt, &mut d, v, "no_such_setting");
        assert!(ui_effects(&rt).iter().any(
            |e| matches!(e, ui::UiEffect::Message(m) if m == "unknown setting: no_such_setting")
        ));
        type_line(&mut r, &rt, &mut d, v, "probe_mx");
        assert!(statuses(&rt).iter().any(|s| s == "Value (default 4): "));
        type_line(&mut r, &rt, &mut d, v, "nine");
        assert!(
            ui_effects(&rt)
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Message(m) if m == "not a number: nine"))
        );
        type_line(&mut r, &rt, &mut d, v, "9");
        bind_view(&rt, v);
        assert_eq!(
            rt.eval::<i64>(
                r#"return iota.settings.get("probe_mx", { buffer = RS2_VIEW:buffer() })"#
            )
            .unwrap(),
            9
        );
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    #[tokio::test]
    async fn signatures_render_required_and_optional_parameters() {
        let (rt, _d, _r, _v) = setup();
        assert_eq!(
            rt.eval::<(String, String, String)>(
                r#"return iota.command.signature("edit"), iota.command.signature("save"),
                          iota.command.signature("quit")"#
            )
            .unwrap(),
            (
                "edit <path>".to_owned(),
                "save [path]".to_owned(),
                "quit".to_owned()
            )
        );
        assert!(
            rt.eval::<bool>(
                r#"return iota.command.describe("edit").params[1][1] == "path"
                                 and iota.command.describe("edit").params[1].type == "path""#
            )
            .unwrap()
        );
        // A malformed declaration is a programmer error at define time.
        assert!(
            rt.exec(r#"iota.command.define("bad", function() end, { params = { { "x", type = "nope" } } })"#)
                .unwrap_err()
                .to_string()
                .contains("unknown type")
        );
    }

    // ── The built-in commands' parameters ───────────────────────────────
    // (docs/commands.org)

    /// `execute-extended-command` keeps the universal argument: `C-u 3
    /// M-x forward-char` moves three, and the next motion is a plain one.
    /// The emacs names reach M-x because the package's `cmd()` wrapper
    /// registers each free one (docs/keybinding_packages.org).
    #[tokio::test]
    async fn emacs_universal_argument_survives_m_x() {
        let (rt, mut d, mut r, v) = setup_emacs();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "abcdefgh")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-<");
        key(&mut r, &rt, &mut d, v, "C-u");
        key(&mut r, &rt, &mut d, v, "3");
        key(&mut r, &rt, &mut d, v, "M-x");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        type_line(&mut r, &rt, &mut d, v, "forward-char");
        assert_eq!(caret_offset(&rt, v), 3, "the count survived M-x");
        key(&mut r, &rt, &mut d, v, "C-f");
        assert_eq!(caret_offset(&rt, v), 4, "and was consumed by it");
        assert_eq!(
            rt.eval::<String>(r#"return iota.command.describe("forward-char").desc"#)
                .unwrap(),
            "Move forward a character"
        );
    }

    /// `C-x b` runs `buffer` with no arguments: the name is read in the
    /// command line, `<tab>` completing buffer names and no command name.
    #[tokio::test]
    async fn emacs_c_x_b_reads_a_buffer_name_with_completion() {
        let (rt, mut d, mut r, v) = setup_emacs();
        // Buffer names are absolute paths here, and a macOS tempdir alone
        // fills the default 60-column panel: the rows would clip before the
        // file name the assertions look for.
        rt.exec(r#"iota.settings.set("completion.max_width", 200)"#)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/zeta.txt", dir.path().display());
        fs_err::write(&path, "z").unwrap();
        r.feed_command(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "edit",
            std::slice::from_ref(&path),
        )
        .unwrap();
        drive_io(&rt, &mut d).await;
        key(&mut r, &rt, &mut d, v, "C-x");
        key(&mut r, &rt, &mut d, v, "b");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(
            statuses(&rt).iter().any(|s| s.starts_with("Buffer")),
            "the buffer prompt"
        );
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "ze").unwrap();
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<tab>", None)
            .unwrap();
        let rows = panel_text(&rt, v).unwrap_or_default();
        assert!(rows.iter().any(|row| row.contains("zeta.txt")), "{rows:?}");
        assert!(
            rows.iter().all(|row| !row.contains("forward-char")),
            "no command names in a buffer prompt: {rows:?}"
        );
        // <esc> closes the popup and a second one cancels the read; nothing
        // ran.
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "insert");
    }

    /// `C-x C-w` is the named `write-file`: the buffer's path is the
    /// prompt's default and an empty answer saves there.
    #[tokio::test]
    async fn emacs_write_file_shows_the_buffer_path_as_its_default() {
        let (rt, mut d, mut r, v) = setup_emacs();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/named.txt", dir.path().display());
        fs_err::write(&path, "before").unwrap();
        r.feed_command(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "edit",
            std::slice::from_ref(&path),
        )
        .unwrap();
        drive_io(&rt, &mut d).await;
        assert_eq!(
            view_text(&rt, v),
            "before",
            "loaded into the untouched scratch"
        );
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "after ")
            .unwrap();
        key(&mut r, &rt, &mut d, v, "C-x");
        key(&mut r, &rt, &mut d, v, "C-w");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        let want = format!("Write file (default {path}): ");
        assert!(
            statuses(&rt).contains(&want),
            "expected the prompt {want:?}"
        );
        type_line(&mut r, &rt, &mut d, v, "");
        drive_io(&rt, &mut d).await;
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "after before");
        assert_eq!(
            rt.eval::<String>(r#"return iota.command.signature("write-file")"#)
                .unwrap(),
            "write-file <path>"
        );
    }

    /// The built-in parameter declarations render signatures, and no
    /// description contains usage text, under vim and under emacs.
    #[tokio::test]
    async fn migrated_commands_declare_parameters_and_descriptions_drop_usage_text() {
        for emacs in [false, true] {
            let (rt, _d, _r, _v) = if emacs { setup_emacs() } else { setup() };
            let mut expect = vec![
                ("kill-buffer", "kill-buffer [name] [force]"),
                ("set-language", "set-language <name>"),
                ("project-search", "project-search <pattern>"),
                ("workspace-open", "workspace-open <dir>"),
                ("workspace-close", "workspace-close [name]"),
                ("workspace-close!", "workspace-close! [name]"),
                ("focus-direction", "focus-direction <dir>"),
                ("resize-window", "resize-window <dim> <delta>"),
                ("lsp-rename", "lsp-rename <name>"),
                ("lsp-symbols", "lsp-symbols <query>"),
                ("list-commands", "list-commands [filter]"),
                ("list-settings", "list-settings [filter]"),
                ("reload", "reload [path]"),
                ("reload!", "reload! [path]"),
                ("session-restore", "session-restore [file]"),
                ("recover-discard", "recover-discard [path]"),
            ];
            if emacs {
                expect.push(("write-file", "write-file <path>"));
            }
            for (name, signature) in expect {
                assert_eq!(
                    rt.eval::<String>(&format!(r#"return iota.command.signature("{name}")"#))
                        .unwrap(),
                    signature,
                    "{name} under {}",
                    if emacs { "emacs" } else { "vim" }
                );
            }
            let offenders: Vec<String> = rt
                .eval(
                    r#"local out = {}
                       for _, name in ipairs(iota.command.definitions()) do
                         local meta = iota.command.describe(name)
                         local desc = meta and meta.desc or ""
                         if desc:find(": " .. name, 1, true) or desc:lower():find("usage", 1, true) then
                           out[#out + 1] = name .. " — " .. desc
                         end
                       end
                       return out"#,
                )
                .unwrap();
            assert!(
                offenders.is_empty(),
                "usage text in descriptions: {offenders:?}"
            );
        }
    }

    /// A `choice` parameter rejects text outside its set from the
    /// invocation line and re-prompts; `resize-window`'s delta is a
    /// number. The answers reach the window primitives.
    #[tokio::test]
    async fn focus_direction_validates_its_choice_and_resize_window_its_delta() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.window.focus_direction = function(_ctx, dir) DIR = dir end
               iota.window.resize = function(_ctx, dim, delta) DIM, DELTA = dim, delta; return true end"#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "focus-direction sideways");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        let effects = ui_effects(&rt);
        assert!(
            effects.iter().any(|e| matches!(e, ui::UiEffect::Message(m)
                if m == "expected one of left, right, up, down")),
            "{effects:?}"
        );
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Status(s) if s == "Direction: ")),
            "{effects:?}"
        );
        type_line(&mut r, &rt, &mut d, v, "left");
        assert_eq!(rt.eval::<String>("return DIR").unwrap(), "left");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");

        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "resize-window height 2x");
        let effects = ui_effects(&rt);
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Message(m) if m == "not a number: 2x")),
            "{effects:?}"
        );
        assert!(
            effects
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Status(s) if s == "Delta: ")),
            "{effects:?}"
        );
        type_line(&mut r, &rt, &mut d, v, "2");
        assert_eq!(
            rt.eval::<(String, i64)>("return DIM, DELTA").unwrap(),
            ("height".to_owned(), 2)
        );
    }

    /// `lsp-rename` and `lsp-symbols` read their argument in the command
    /// line before any server is involved; rename refuses an empty name.
    #[tokio::test]
    async fn lsp_rename_and_symbols_read_in_the_command_line() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "lsp-rename");
        assert!(statuses(&rt).iter().any(|s| s == "Rename to: "));
        type_line(&mut r, &rt, &mut d, v, "");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(
            ui_effects(&rt)
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Message(m) if m == "a name is required"))
        );
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "lsp-symbols");
        assert!(statuses(&rt).iter().any(|s| s == "Symbol: "));
        r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "<esc>", None)
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    /// `project-search` reads one pattern — the whole prompted line — and
    /// an invocation line with several tokens still searches the phrase.
    #[tokio::test]
    async fn project_search_reads_one_pattern_and_a_typed_phrase_stays_whole() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let root = fixture_root(&dir);
        fs_err::write(root.join("a.txt"), "no match\ncat food\ncat").unwrap();
        install_project_search(&rt, v, &root);
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "project-search");
        assert!(statuses(&rt).iter().any(|s| s == "Project search: "));
        type_line(&mut r, &rt, &mut d, v, "cat food");
        drive_io(&rt, &mut d).await;
        let (results, _, text) = results_window(&rt);
        assert!(text.contains("a.txt:2:1: cat food"), "got: {text}");
        assert!(
            !text.contains("a.txt:3:1"),
            "the phrase, not its first word: {text}"
        );
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "project-search cat food");
        drive_io(&rt, &mut d).await;
        let text = view_text(&rt, results);
        assert!(text.contains("a.txt:2:1: cat food"), "got: {text}");
        assert!(!text.contains("a.txt:3:1"), "{text}");
    }

    /// `workspace-close` completes workspace names; `set-language` reads
    /// a name and an empty answer detaches.
    #[tokio::test]
    async fn workspace_close_completes_names_and_set_language_reads_one() {
        let (rt, mut d, mut r, v) = setup();
        let names: Vec<String> = rt
            .eval(
                r#"local p = iota.command.describe("workspace-close").params[1]
                   return p.complete({}, "", {})"#,
            )
            .unwrap();
        let current: String = rt.eval("return iota.workspace.current():name()").unwrap();
        assert!(names.contains(&current), "{names:?}");
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "set-language");
        assert!(statuses(&rt).iter().any(|s| s == "Language: "));
        type_line(&mut r, &rt, &mut d, v, "");
        assert!(statuses(&rt).iter().any(|s| s == "language: none"));
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
    }

    // ── Help (docs/help.org) ─────────────────────────────────────────────

    /// The results window's text and the statuses of the same drain: the two
    /// readbacks share one effects queue, so a page and its status line are
    /// read by one call.
    fn page_and_statuses(rt: &LuaRuntime) -> (String, Vec<String>) {
        let (statuses, layout) = statuses_and_layout(rt);
        let (_, focused, _) = layout.unwrap();
        (view_text(rt, focused), statuses)
    }

    /// Move the results caret down from the top of the page to the line equal
    /// to `row` and press `<cr>` there.
    fn select_results_row(
        r: &mut InputRouter,
        rt: &LuaRuntime,
        d: &mut Dispatcher,
        results: ViewId,
        row: &str,
    ) {
        let text = view_text(rt, results);
        let line = text.lines().position(|l| l == row);
        assert!(line.is_some(), "no row {row:?} in: {text}");
        for _ in 0..line.unwrap() {
            key(r, rt, d, results, "j");
        }
        key(r, rt, d, results, "<cr>");
    }

    #[tokio::test]
    async fn commands_carry_the_chunk_that_defined_them_as_their_source() {
        let (rt, _d, _r, _v) = setup();
        runtime_define(&rt, r#"iota.command.define("rs3_inline", function() end)"#);
        let source = |name: &str| {
            rt.eval::<Option<String>>(&format!(
                r#"local meta = iota.command.describe("{name}"); return meta and meta.source"#
            ))
            .unwrap()
        };
        assert_eq!(source("save").as_deref(), Some("base/init.lua"));
        assert_eq!(
            source("describe-key").as_deref(),
            Some("core/introspect.lua")
        );
        assert_eq!(source("ex").as_deref(), Some("vim"));
        assert_eq!(source("w").as_deref(), Some("vim"));
        assert_eq!(
            rt.eval::<String>(r#"return iota.command.describe("w").alias"#)
                .unwrap(),
            "save"
        );
        // Defined outside any loader: registered, but with no source.
        assert!(
            rt.eval::<bool>(r#"return iota.command.describe("rs3_inline") ~= nil"#)
                .unwrap()
        );
        assert_eq!(source("rs3_inline"), None);
        assert!(
            rt.eval::<bool>(r#"return iota.command.describe("nope") == nil"#)
                .unwrap()
        );
        // The loaders clear the label once the chunks have run.
        assert!(rt.eval::<bool>("return iota.__loading == nil").unwrap());
    }

    #[tokio::test]
    async fn a_runtime_file_stamps_its_commands_and_names_its_chunk() {
        let (rt, _d, _r, _v) = setup();
        load_runtime_file(
            rt.lua(),
            "x/init.lua",
            r#"iota.command.define("rs3_cfg", function() end)"#,
        )
        .unwrap();
        assert_eq!(
            rt.eval::<String>(r#"return iota.command.describe("rs3_cfg").source"#)
                .unwrap(),
            "x/init.lua"
        );
        let err =
            load_runtime_file(rt.lua(), "x/bad.lua", "-- a comment\nerror('boom')").unwrap_err();
        assert!(
            crate::ui::brief_error(&err).contains("x/bad.lua:2: boom"),
            "{err}"
        );
        // A chunk that raised must not leave later definitions stamped.
        assert!(rt.eval::<bool>("return iota.__loading == nil").unwrap());
    }

    #[tokio::test]
    async fn an_alias_describes_lists_and_runs_as_its_target() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("rs3_probe", function(_ctx, x) RS3_RAN = x or "none" end, {
                 desc = "Probe it", params = { { "x", optional = true } },
               })
               iota.command.alias("rs3_al", "rs3_probe")"#,
        );
        set_state(&rt, v, "normal");
        cmd(&mut r, &rt, &mut d, v, "describe-command", &["rs3_al"]);
        let (results, _, text) = results_window(&rt);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines[0], "rs3_al — alias of rs3_probe", "{text}");
        assert!(lines.iter().any(|l| l.contains("Probe it")), "{text}");
        assert!(
            lines.iter().any(|l| l.trim_start().starts_with("source:")),
            "{text}"
        );

        cmd(&mut r, &rt, &mut d, v, "list-commands", &["rs3_al"]);
        let text = view_text(&rt, results);
        assert!(
            text.lines().any(|l| l == "rs3_al — alias of rs3_probe"),
            "{text}"
        );

        in_context(
            &rt,
            &mut d,
            &mut r,
            v,
            r#"iota.command.run(ctx, "rs3_al", {})"#,
        );
        assert_eq!(rt.eval::<String>("return RS3_RAN").unwrap(), "none");
        // The alias shares the target's parameters.
        in_context(
            &rt,
            &mut d,
            &mut r,
            v,
            r#"iota.command.run(ctx, "rs3_al", { "7" })"#,
        );
        assert_eq!(rt.eval::<String>("return RS3_RAN").unwrap(), "7");
    }

    #[tokio::test]
    async fn bindings_for_finds_state_mode_and_base_bindings_in_that_order() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.command.define("rs3_probe", function() end)
               iota.state.define("rs3s", {
                 fallback = function() end,
                 keymaps = { ["C-x"] = { ["p"] = { run = "rs3_probe" } } },
               })
               iota.mode.define("rs3m", {
                 keybindings = { ["<f9>"] = { run = "rs3_probe" } },
               })
               iota.keymap.base["<f8>"] = { run = "rs3_probe" }"#,
        );
        in_context(
            &rt,
            &mut d,
            &mut r,
            v,
            r#"ROWS = iota.keymap.bindings_for(ctx, "rs3_probe")"#,
        );
        let rows: Vec<String> = rt
            .eval(
                r#"local out = {}
                   for _, b in ipairs(ROWS) do
                     out[#out + 1] = table.concat(b.tokens, " ") .. "|" .. b.origin
                   end
                   return out"#,
            )
            .unwrap();
        assert_eq!(
            rows,
            ["C-x p|state:rs3s", "<f9>|mode:rs3m", "<f8>|base"],
            "states, then modes, then base"
        );
    }

    #[tokio::test]
    async fn an_undeclared_event_is_logged_once_and_declaring_it_clears_the_note() {
        let (rt, _d, _r, _v) = setup();
        // Every subscription the core and the vim package make is declared.
        assert_eq!(
            rt.eval::<Vec<String>>("return iota.hook.undeclared()")
                .unwrap(),
            Vec::<String>::new()
        );
        runtime_define(
            &rt,
            r#"LOGGED = 0
               iota.log = function() LOGGED = LOGGED + 1 end
               iota.hook.add("rs3-event", function() end)
               iota.hook.add("rs3-event", function() end)"#,
        );
        assert_eq!(
            rt.eval::<Vec<String>>("return iota.hook.undeclared()")
                .unwrap(),
            ["rs3-event"]
        );
        assert_eq!(rt.eval::<i64>("return LOGGED").unwrap(), 1);

        runtime_define(
            &rt,
            r#"iota.hook.declare("rs3-event", { desc = "x", payload = { "a" } })"#,
        );
        assert!(
            rt.eval::<Vec<String>>("return iota.hook.undeclared()")
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            rt.eval::<String>(
                r#"for _, e in ipairs(iota.hook.events()) do
                     if e.name == "rs3-event" then
                       return e.desc .. "|" .. table.concat(e.payload, ",")
                     end
                   end
                   return "missing""#
            )
            .unwrap(),
            "x|a"
        );
    }

    #[tokio::test]
    async fn help_without_a_word_opens_the_index() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        cmd(&mut r, &rt, &mut d, v, "help", &[]);
        let (_, windows, text) = results_window(&rt);
        assert_eq!(windows, 2, "the page opens in a split");
        let version: String = rt.eval("return tostring(iota.version)").unwrap();
        assert_eq!(text.lines().next().unwrap(), format!("iota {version}"));
        for line in ["package: vim", "command line: :", "help: <f1>"] {
            assert!(text.lines().any(|l| l == line), "no {line:?} in: {text}");
        }
        assert!(
            text.lines().any(|l| l.starts_with("manual: https://")),
            "{text}"
        );
    }

    #[tokio::test]
    async fn apropos_matches_descriptions_and_groups_the_hits_by_kind() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        // `save` is found by a word only its description holds.
        cmd(&mut r, &rt, &mut d, v, "help", &["asking"]);
        let (results, _, text) = results_window(&rt);
        assert!(text.lines().any(|l| l == "commands"), "{text}");
        assert!(
            text.lines()
                .any(|l| l == "  save — Save the buffer, asking for a path if it has none"),
            "{text}"
        );

        cmd(&mut r, &rt, &mut d, v, "help", &["continuations"]);
        let text = view_text(&rt, results);
        let lines: Vec<&str> = text.lines().collect();
        let group = lines.iter().position(|l| *l == "settings");
        assert!(group.is_some(), "{text}");
        assert!(
            lines[group.unwrap()..]
                .iter()
                .any(|l| l.starts_with("  which_key.delay")),
            "{text}"
        );

        cmd(&mut r, &rt, &mut d, v, "help", &["<f1>"]);
        let text = view_text(&rt, results);
        let lines: Vec<&str> = text.lines().collect();
        let group = lines.iter().position(|l| *l == "keys");
        assert!(group.is_some(), "{text}");
        assert!(
            lines[group.unwrap()..]
                .iter()
                .any(|l| l.contains("<f1>  help")),
            "{text}"
        );
    }

    #[tokio::test]
    async fn apropos_with_no_match_says_so_and_opens_nothing() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        cmd(&mut r, &rt, &mut d, v, "apropos", &["zzzznothing"]);
        let effects = ui_effects(&rt);
        assert!(
            effects.iter().any(|e| matches!(e, ui::UiEffect::Message(m)
                if m == "help: nothing matches zzzznothing")),
            "{effects:?}"
        );
        assert!(
            !effects
                .iter()
                .any(|e| matches!(e, ui::UiEffect::Layout { .. })),
            "a miss must not open a results window"
        );
    }

    #[tokio::test]
    async fn describe_command_lists_every_key_with_its_origin() {
        let (rt, mut d, mut r, v) = setup_emacs();
        cmd(&mut r, &rt, &mut d, v, "describe-command", &["save"]);
        let (_, _, text) = results_window(&rt);
        for line in [
            "  source: base/init.lua",
            "    C-s  (base)",
            "    C-x C-s  (state:insert)",
            "  (a key bound to a closure rather than a command name is not listed)",
        ] {
            assert!(text.lines().any(|l| l == line), "no {line:?} in: {text}");
        }

        cmd(&mut r, &rt, &mut d, v, "describe-command", &["nope"]);
        assert!(messages(&rt).iter().any(|m| m == "unknown command: nope"));
    }

    #[tokio::test]
    async fn enter_on_a_help_row_describes_the_item_under_it() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        cmd(&mut r, &rt, &mut d, v, "help", &["asking"]);
        let (results, _, _) = results_window(&rt);
        select_results_row(
            &mut r,
            &rt,
            &mut d,
            results,
            "  save — Save the buffer, asking for a path if it has none",
        );
        let text = view_text(&rt, results);
        assert!(
            text.starts_with("save [path] — Save the buffer"),
            "a command row describes the command: {text}"
        );

        // A key row under it describes the key, as `describe-key` would.
        select_results_row(&mut r, &rt, &mut d, results, "    C-s  (base)");
        let text = view_text(&rt, results);
        assert!(
            text.starts_with("C-s  in state"),
            "a key row traces the key: {text}"
        );
    }

    #[tokio::test]
    async fn list_bindings_groups_the_reachable_keys_by_origin() {
        let (rt, mut d, mut r, v) = setup_cua();
        cmd(&mut r, &rt, &mut d, v, "list-bindings", &[]);
        let (text, statuses) = page_and_statuses(&rt);
        let lines: Vec<&str> = text.lines().collect();
        // The rows of one group: the indented lines under its header.
        let group = |origin: &str| -> Vec<&str> {
            let header = lines.iter().position(|l| *l == origin);
            assert!(header.is_some(), "no {origin:?} group in: {text}");
            lines[header.unwrap() + 1..]
                .iter()
                .take_while(|l| l.starts_with("  "))
                .copied()
                .collect()
        };
        let insert = group("state:insert");
        assert!(
            insert.iter().any(|l| l.contains("<f1>  help")),
            "{insert:?}"
        );
        let base = group("base");
        assert!(base.iter().any(|l| l.contains("C-s  save")), "{base:?}");
        assert!(
            statuses
                .iter()
                .any(|s| s.ends_with("bindings in state insert")),
            "{statuses:?}"
        );
    }

    #[tokio::test]
    async fn list_hooks_shows_each_declared_event_with_its_payload_and_handlers() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        cmd(&mut r, &rt, &mut d, v, "list-hooks", &[]);
        let (_, _, text) = results_window(&rt);
        for event in [
            "before-quit",
            "buffer-open",
            "buffer-save",
            "client-detach",
            "completion-accepted",
            "diagnostics-updated",
            "file-changed",
            "journal-tick",
            "mode-defined",
            "mode-enter",
            "mode-exit",
            "setting-changed",
            "view-closed",
        ] {
            assert!(
                text.lines().any(|l| l.starts_with(&format!("{event} "))),
                "no row for {event} in: {text}"
            );
        }
        let row = text
            .lines()
            .find(|l| l.starts_with("buffer-open "))
            .unwrap();
        assert!(row.contains("(payload: view, buffer, path)"), "{row}");
        assert!(
            row.ends_with("handlers]") || row.ends_with("handler]"),
            "{row}"
        );
        assert!(
            !text.contains("(undeclared)"),
            "every core event is declared: {text}"
        );
    }

    #[tokio::test]
    async fn describe_mode_and_list_modes_report_what_is_active_on_the_buffer() {
        let (rt, mut d, mut r, v) = setup();
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/main.rs", dir.path().display());
        edit(&mut r, &rt, &mut d, v, &path, "fn main() {}\n").await;
        cmd(&mut r, &rt, &mut d, v, "describe-mode", &[]);
        let (results, _, text) = results_window(&rt);
        assert!(text.starts_with("rust (language)"), "{text}");
        assert!(text.contains("activates on: extensions rs"), "{text}");

        cmd(&mut r, &rt, &mut d, v, "list-modes", &[]);
        let text = view_text(&rt, results);
        assert!(
            text.lines().any(|l| l.starts_with("* rust (language)")),
            "{text}"
        );

        cmd(&mut r, &rt, &mut d, v, "describe-mode", &["nope"]);
        assert!(messages(&rt).iter().any(|m| m == "unknown mode: nope"));

        // A scratch buffer has no mode to describe.
        let (rt, mut d, mut r, v) = setup();
        cmd(&mut r, &rt, &mut d, v, "describe-mode", &[]);
        assert!(
            messages(&rt)
                .iter()
                .any(|m| m == "no mode is active on this buffer")
        );
    }

    #[tokio::test]
    async fn a_raising_when_at_dispatch_is_echoed_once_and_leaves_nothing_pending() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.state.define("rs3w", {
                 fallback = function() end,
                 keymaps = { ["x"] = {
                   run = function() end, when = function() error("boom") end,
                 } },
               })"#,
        );
        set_state(&rt, v, "rs3w");
        assert!(
            r.feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "x", Some("x"))
                .is_err()
        );
        let shown = messages(&rt);
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(
            shown[0].starts_with("when raised at x: ") && shown[0].contains("boom"),
            "{shown:?}"
        );
        in_context(
            &rt,
            &mut d,
            &mut r,
            v,
            "IDLE = iota.keymap.pending(ctx.view) == nil",
        );
        assert!(rt.eval::<bool>("return IDLE").unwrap());
    }

    #[tokio::test]
    async fn a_raising_when_during_enumeration_is_echoed_once_for_the_first_key() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"iota.state.define("rs3e", {
                 fallback = function() end,
                 keymaps = { ["C-x"] = {
                   ["a"] = { run = function() end, when = function() error("first") end },
                   ["b"] = { run = function() end, when = function() error("second") end },
                 } },
               })"#,
        );
        set_state(&rt, v, "rs3e");
        in_context(
            &rt,
            &mut d,
            &mut r,
            v,
            r#"ROWS = iota.keymap.continuations(ctx, { "C-x" })"#,
        );
        let shown = messages(&rt);
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(
            shown[0].starts_with("when raised at C-x a: ") && shown[0].contains("first"),
            "{shown:?}"
        );
    }

    #[tokio::test]
    async fn a_failing_hook_handler_is_named_in_its_message() {
        let (rt, _d, _r, _v) = setup();
        runtime_define(
            &rt,
            r#"iota.hook.add("rs3e", function() error("kaput") end, { id = "h1" })
               iota.hook.run("rs3e")"#,
        );
        let shown = messages(&rt);
        assert_eq!(shown.len(), 1, "{shown:?}");
        assert!(
            shown[0].starts_with("hook handler 'h1' failed in 'rs3e':")
                && shown[0].contains("kaput"),
            "{shown:?}"
        );
    }

    #[tokio::test]
    async fn m_x_runs_scroll_up_command_under_emacs() {
        let (rt, mut d, mut r, v) = setup_emacs();
        let text: String = (0..30).map(|n| format!("line {n}\n")).collect();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, &text)
            .unwrap();
        key(&mut r, &rt, &mut d, v, "M-<");
        assert_eq!(caret_line(&rt, v), 0);
        key(&mut r, &rt, &mut d, v, "M-x");
        type_line(&mut r, &rt, &mut d, v, "scroll-up-command");
        let shown = messages(&rt);
        assert!(
            !shown.iter().any(|m| m.contains("unknown command")),
            "{shown:?}"
        );
        assert!(caret_line(&rt, v) > 0, "the page did not scroll");
    }

    #[tokio::test]
    async fn cua_opens_help_on_f1_and_the_command_line_on_m_x() {
        let (rt, mut d, mut r, v) = setup_cua();
        key(&mut r, &rt, &mut d, v, "<f1>");
        let (results, _, text) = results_window(&rt);
        assert!(text.starts_with("iota "), "{text}");

        // Replace the page, so the command line's run is seen to refill it.
        cmd(&mut r, &rt, &mut d, v, "help", &["asking"]);
        assert!(!view_text(&rt, results).starts_with("iota "));
        key(&mut r, &rt, &mut d, v, "M-x");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        assert!(statuses(&rt).iter().any(|s| s.contains("M-x ")));
        type_line(&mut r, &rt, &mut d, v, "help");
        assert!(view_text(&rt, results).starts_with("iota "));
    }

    #[tokio::test]
    async fn vim_reaches_help_through_the_ex_line_and_its_h_alias() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "h asking");
        let (results, _, text) = results_window(&rt);
        assert!(
            text.lines()
                .any(|l| l == "  save — Save the buffer, asking for a path if it has none"),
            "{text}"
        );

        key(&mut r, &rt, &mut d, v, ":");
        type_line(&mut r, &rt, &mut d, v, "help");
        let text = view_text(&rt, results);
        assert!(text.starts_with("iota "), "{text}");
    }

    #[tokio::test]
    async fn emacs_opens_help_and_its_browsers_under_c_h() {
        let (rt, mut d, mut r, v) = setup_emacs();
        key(&mut r, &rt, &mut d, v, "C-h");
        key(&mut r, &rt, &mut d, v, "?");
        let (results, _, text) = results_window(&rt);
        assert!(text.starts_with("iota "), "{text}");

        key(&mut r, &rt, &mut d, v, "C-h");
        key(&mut r, &rt, &mut d, v, "b");
        let text = view_text(&rt, results);
        assert!(text.lines().any(|l| l == "state:insert"), "{text}");

        key(&mut r, &rt, &mut d, v, "<f1>");
        let text = view_text(&rt, results);
        assert!(text.starts_with("iota "), "{text}");

        key(&mut r, &rt, &mut d, v, "C-h");
        key(&mut r, &rt, &mut d, v, "m");
        assert!(
            messages(&rt)
                .iter()
                .any(|m| m == "no mode is active on this buffer")
        );
    }

    #[tokio::test]
    async fn describe_setting_names_its_scope_and_list_settings_prints_table_literals() {
        let (rt, mut d, mut r, v) = setup();
        set_state(&rt, v, "normal");
        cmd(
            &mut r,
            &rt,
            &mut d,
            v,
            "describe-setting",
            &["which_key.delay"],
        );
        let shown = statuses(&rt);
        assert!(
            shown
                .iter()
                .any(|s| s.contains("scope buffer") && s.contains("— Milliseconds")),
            "{shown:?}"
        );

        cmd(
            &mut r,
            &rt,
            &mut d,
            v,
            "list-settings",
            &["workspace.markers"],
        );
        let (_, _, text) = results_window(&rt);
        let row = text.lines().find(|l| l.starts_with("workspace.markers"));
        assert!(row.is_some(), "{text}");
        let row = row.unwrap();
        assert!(
            row.contains("{ \".git\""),
            "a literal, not an address: {row}"
        );
        assert!(!row.contains("table: 0x"), "{row}");
    }

    // ── Keys while a prompt is open ──────────────────────────────────

    #[tokio::test]
    async fn a_prompt_reopened_from_itself_still_returns_to_the_resting_state() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "save", &[])
            .unwrap();
        // A command that was parked meanwhile asks for its own argument, and
        // a search opens over that.
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "save", &[])
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "command-line");
        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "search-forward", &[])
            .unwrap();
        assert_eq!(view_state(rt.lua(), v).unwrap(), "search");
        key(&mut r, &rt, &mut d, v, "<esc>");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "insert");
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "typed")
            .unwrap();
        assert_eq!(view_text(&rt, v), "typed");
    }

    #[tokio::test]
    async fn keys_a_prompt_does_not_bind_leave_the_document_alone() {
        for package in ["cua", "emacs", "vim"] {
            let (rt, mut d, mut r, v) = match package {
                "cua" => setup_cua(),
                "emacs" => setup_emacs(),
                _ => setup(),
            };
            r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one\ntwo\n")
                .unwrap();
            move_to_start(&rt, v);
            let caret = primary_selection(&rt, v);
            for command in ["command-line", "search-forward"] {
                r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, command, &[])
                    .unwrap();
                let state = view_state(rt.lua(), v).unwrap();
                for unbound in [
                    "<del>",
                    "C-z",
                    "C-y",
                    "C-s",
                    "<left>",
                    "<right>",
                    "<home>",
                    "<end>",
                    "<pagedown>",
                    "<pageup>",
                ] {
                    // isearch's own repeat key.
                    if package == "emacs" && command == "search-forward" && unbound == "C-s" {
                        continue;
                    }
                    key(&mut r, &rt, &mut d, v, unbound);
                    assert_eq!(
                        view_text(&rt, v),
                        "one\ntwo\n",
                        "{package} {command} {unbound}"
                    );
                    assert_eq!(
                        primary_selection(&rt, v),
                        caret,
                        "{package} {command} {unbound}"
                    );
                    assert_eq!(view_state(rt.lua(), v).unwrap(), state);
                }
                key(&mut r, &rt, &mut d, v, "<esc>");
            }
        }
    }

    #[tokio::test]
    async fn an_interactive_replace_ignores_editing_keys_and_pastes() {
        let (rt, mut d, mut r, v) = setup_cua();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "aba")
            .unwrap();
        move_to_start(&rt, v);
        r.feed_command(
            rt.lua(),
            &mut d,
            TEST_CLIENT,
            v,
            "replace-interactive",
            &["a".to_owned(), "x".to_owned()],
        )
        .unwrap();
        key(&mut r, &rt, &mut d, v, "<del>");
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "pasted")
            .unwrap();
        assert_eq!(view_text(&rt, v), "aba");
        key(&mut r, &rt, &mut d, v, "y");
        key(&mut r, &rt, &mut d, v, "C-g");
        assert_eq!(view_text(&rt, v), "xba");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "insert");
    }

    #[tokio::test]
    async fn a_path_argument_keeps_its_spaces() {
        let (rt, _, _, _) = setup();
        runtime_define(
            &rt,
            r#"
            local function same(got_name, got, name, want)
              assert(got_name == name, tostring(got_name))
              assert(#got == #want, name .. ": " .. #got .. " arguments")
              for i, arg in ipairs(want) do assert(got[i] == arg, name .. ": [" .. tostring(got[i]) .. "]") end
            end
            local function ex(line, name, want)
              local got_name, got = iota.vim.ex.parse(line)
              same(got_name, got, name, want)
            end
            ex("w my file.txt  ", "w", { "my file.txt" })
            ex([[e my\ other\ file.txt]], "e", { "my other file.txt" })
            ex("w! a b", "w!", { "a b" })
            ex("e! a b", "e!", { "a b" })
            ex("wq a b", "wq", { "a b" })
            ex("w", "w", {})
            ex("set-option tab.width  4", "set-option", { "tab.width", "4" })
            local args = iota.command.split_args("edit", [[ a\ b  c ]])
            same("edit", args, "edit", { [[a\ b  c]] })
            same("nothing", iota.command.split_args("nothing", " a  b "), "nothing", { "a", "b" })
        "#,
        );
    }

    #[tokio::test]
    async fn a_motion_that_raises_ends_the_pending_operator() {
        let (rt, mut d, mut r, v) = setup();
        r.feed_text(rt.lua(), &mut d, TEST_CLIENT, v, "one two")
            .unwrap();
        runtime_define(
            &rt,
            r#"
            iota.state.keymap("operator-pending")["Q"] = { run = function(ctx)
              iota.op.complete(ctx, function() error("no such place") end)
            end }
        "#,
        );
        set_state(&rt, v, "normal");
        key(&mut r, &rt, &mut d, v, "d");
        assert_eq!(view_state(rt.lua(), v).unwrap(), "operator-pending");
        let err = r
            .feed_key(rt.lua(), &mut d, TEST_CLIENT, v, "Q", None)
            .unwrap_err();
        assert!(crate::ui::brief_error(&err).contains("no such place"));
        assert_eq!(view_state(rt.lua(), v).unwrap(), "normal");
        assert_eq!(view_text(&rt, v), "one two");
    }

    #[tokio::test]
    async fn state_hooks_run_for_a_command_that_raised_after_switching() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"
            iota.state.define("entered", { on_enter = function() ENTERED = true end })
            iota.command.define("half", function(ctx)
              ctx.view:set_state("entered")
              error("half way")
            end)
        "#,
        );
        assert!(
            r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "half", &[])
                .is_err()
        );
        assert!(rt.eval::<bool>("return ENTERED == true").unwrap());
    }

    /// A state hook that raises is reported and stops nothing: the hooks due
    /// after it, the next state's caret shape and `settle` all still come.
    #[tokio::test]
    async fn a_state_hook_that_raises_does_not_stop_the_others() {
        let (rt, mut d, mut r, v) = setup();
        runtime_define(
            &rt,
            r#"
            LOG = {}
            local function log(text) LOG[#LOG + 1] = text end
            iota.state.define("broken", {
              on_enter = function(ctx) ctx.view:set_state("last"); error("bad enter") end,
              on_exit = function() log("exit"); error("bad exit") end,
            })
            iota.state.define("last", {
              cursor = "bar",
              on_enter = function() log("enter") end,
              settle = function() log("settle"); error("bad settle") end,
            })
            iota.command.define("switch", function(ctx) ctx.view:set_state("broken") end)
            iota.command.define("stay", function() log("stay") end)
        "#,
        );
        ui_effects(&rt);

        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "switch", &[])
            .unwrap();

        assert_eq!(
            rt.eval::<String>("return table.concat(LOG, ' ')").unwrap(),
            "exit enter settle"
        );
        let mut said = Vec::new();
        let mut shape = None;
        for effect in ui_effects(&rt) {
            match effect {
                ui::UiEffect::Message(text) => said.push(text),
                ui::UiEffect::CursorStyle { shape: s, .. } => shape = Some(s),
                _ => {}
            }
        }
        assert_eq!(said.len(), 3, "{said:?}");
        for (text, want) in said.iter().zip(["bad enter", "bad exit", "bad settle"]) {
            assert!(text.contains(want), "{said:?}");
        }
        assert_eq!(shape.as_deref(), Some("bar"));

        r.feed_command(rt.lua(), &mut d, TEST_CLIENT, v, "stay", &[])
            .unwrap();
        assert_eq!(
            rt.eval::<String>("return table.concat(LOG, ' ')").unwrap(),
            "exit enter settle stay settle"
        );
    }
}
