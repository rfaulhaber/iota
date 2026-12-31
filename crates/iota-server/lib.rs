//! `iota-server`: the editor server, the single owner of all state.
//!
//! The [`Server`] owns a [`LuaRuntime`] (which holds the
//! [`Editor`](iota_core::editor::Editor) in its `app_data`) and the command
//! [`Dispatcher`]. Input flows *through Lua*: the server normalizes a protocol
//! `KeyEvent` to a canonical token (the one place that touches wire types and
//! the keymap notation), then hands it to the [`keymap`] layer, which resolves a
//! binding and dispatches it as a coroutine. Lua defines the editor's behavior,
//! and the server handles transport and state (docs/keymap-state-mode.org).
//!
//! The loop is synchronous but **multi-client**: per-connection forwarder
//! threads drain each transport into one merged, connection-tagged channel that
//! the single Lua thread services (`docs/protocol.org`), so many clients share
//! one editor. Background work runs on a tokio runtime and wakes the loop
//! through the same channel. Clients open independent views onto shared
//! buffers; an edit from one is broadcast to the others. The server is the
//! *only* place that maps connection-scoped wire ids
//! ([`iota_protocol::ViewId`]) to `iota-core` slotmap keys; clients never see a
//! core type.

mod place;
mod render;
pub mod signal;
pub mod stats;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use iota_core::buffer::BufferId;
use iota_core::editor::Editor;
use iota_core::view::ViewId as CoreViewId;
use iota_lua::client_request::{ClientRequestEffect, ClientRequests};
use iota_lua::command::{CommandId, Dispatcher};
use iota_lua::completion;
use iota_lua::journal;
use iota_lua::keymap::InputRouter;
use iota_lua::lsp;
use iota_lua::panel;
use iota_lua::project_search;
use iota_lua::replace_jobs;
use iota_lua::runtime::LuaRuntime;
use iota_lua::scheduler::Scheduler;
use iota_lua::search_jobs;
use iota_lua::state::ModeChanges;
use iota_lua::syntax_jobs;
use iota_lua::ui::{self, LayoutWindow, UiEffect, UiEffects};
use iota_lua::view::ViewSnapshot;
use iota_lua::watch;
use iota_lua::word_jobs;
use iota_lua::{keymap, register};
use iota_protocol::{
    ClientNotification, ClientRequest, ClientResponse, CursorShape, CursorStyle, Disconnected,
    FromClient, FromServer, HelloResult, KeyCode, KeyEvent, Layout, Modifiers, MouseButton,
    MouseKind, PROTOCOL_VERSION, Place, ProtocolError, ProtocolVersion, RequestId,
    ServerNotification, ServerRequest, ServerResponse, ServerTransport, ViewId as WireViewId,
    ViewInfo, Window, WindowId,
};

use crate::place::{Reported, ViewportMoved, WindowPlace};

/// A failure setting up the server before its loop runs.
#[derive(Debug, thiserror::Error)]
pub enum ServerError {
    /// The Lua runtime, command surface, or base config failed to initialize.
    #[error("lua runtime initialization failed: {0}")]
    Lua(#[from] mlua::Error),
    /// The background-domain tokio runtime could not be built.
    #[error("async runtime initialization failed: {0}")]
    Runtime(#[from] std::io::Error),
    /// The user config file exists but could not be read.
    #[error("reading config failed: {0}")]
    Config(std::io::Error),
}

impl ServerError {
    /// The one line to show a user: for a Lua failure the chunk location and
    /// message without the traceback, else the error.
    pub fn brief(&self) -> String {
        match self {
            ServerError::Lua(err) => ui::brief_error(err),
            other => other.to_string(),
        }
    }
}

/// Resolve the config directory holding `init.lua`, from the three
/// relevant environment values: `$IOTA_CONFIG` (an explicit override) wins, else
/// `$XDG_CONFIG_HOME/iota`, else `$HOME/.config/iota`. Pure over its arguments so
/// the binary reads the process env and this stays testable; `None` when none is
/// set (the binary then applies its zero-config default).
pub fn resolve_config_dir(
    iota_config: Option<&str>,
    xdg_config_home: Option<&str>,
    home: Option<&str>,
) -> Option<camino::Utf8PathBuf> {
    if let Some(dir) = iota_config.filter(|s| !s.is_empty()) {
        return Some(camino::Utf8PathBuf::from(dir));
    }
    if let Some(xdg) = xdg_config_home.filter(|s| !s.is_empty()) {
        return Some(camino::Utf8PathBuf::from(xdg).join("iota"));
    }
    if let Some(home) = home.filter(|s| !s.is_empty()) {
        return Some(camino::Utf8PathBuf::from(home).join(".config").join("iota"));
    }
    None
}

/// Resolve the state directory for the editor's own files (sessions and
/// journals, `docs/workspaces_sessions.org`): `$IOTA_STATE` (an explicit
/// override) wins, else `$XDG_STATE_HOME/iota`, else `$HOME/.local/state/iota`.
/// Pure like [`resolve_config_dir`]; `None` when nothing is set, which turns
/// the persistence policies off rather than guessing a location.
pub fn resolve_state_dir(
    iota_state: Option<&str>,
    xdg_state_home: Option<&str>,
    home: Option<&str>,
) -> Option<camino::Utf8PathBuf> {
    if let Some(dir) = iota_state.filter(|s| !s.is_empty()) {
        return Some(camino::Utf8PathBuf::from(dir));
    }
    if let Some(xdg) = xdg_state_home.filter(|s| !s.is_empty()) {
        return Some(camino::Utf8PathBuf::from(xdg).join("iota"));
    }
    if let Some(home) = home.filter(|s| !s.is_empty()) {
        return Some(
            camino::Utf8PathBuf::from(home)
                .join(".local")
                .join("state")
                .join("iota"),
        );
    }
    None
}

/// The editor server: owns the Lua runtime, the dispatcher, and the background
/// runtime that backs demoted commands.
pub struct Server {
    runtime: LuaRuntime,
    dispatcher: Dispatcher,
    /// The cross-keystroke input state machine (pending tokens, counts, the
    /// ambiguity timeout). Core depends on none of its state; it sits beside
    /// the dispatcher (docs/keymap-state-mode.org).
    input: InputRouter,
    /// The background-domain runtime. Held for its lifetime so the
    /// [`Scheduler`]'s handle stays valid; demoted commands run their effects on
    /// it. Unused directly, hence the leading underscore.
    _background: tokio::runtime::Runtime,
    /// The merged channel the serve loop drains. It exists before the loop does
    /// so that a [`Stopper`] can be handed out first.
    events: (
        crossbeam_channel::Sender<ServerEvent>,
        crossbeam_channel::Receiver<ServerEvent>,
    ),
}

/// Stops a running server from another thread, as the `shutdown!` command does
/// from inside it: `before-quit` runs, so the session is saved, and unsaved text
/// goes to the crash-recovery journal. Nobody is asked anything.
#[derive(Clone)]
pub struct Stopper(crossbeam_channel::Sender<ServerEvent>);

impl Stopper {
    /// Ask the server to stop. One that has not begun to serve stops as soon as
    /// it does; one that has already stopped ignores this.
    pub fn stop(&self) {
        let _ = self.0.send(ServerEvent::Stop);
    }
}

impl Server {
    /// Build a server with the full editor API installed: buffers, the command
    /// dispatcher, the UI-effect channel, and the keymap/state layer with the
    /// baseline `insert` state and default bindings.
    pub fn new() -> Result<Self, ServerError> {
        let mark = std::time::Instant::now();
        let background = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let mark = stats::phase("tokio", mark);

        let mut editor = Editor::new();
        // The default workspace roots at the server's working directory, which
        // is the project-search walk root (docs/search.org);
        // `detect_workspace_root` moves it to the project root later. A
        // non-UTF-8 cwd leaves the root unset; project search then reports
        // `no_root`.
        if let Ok(cwd) = std::env::current_dir()
            && let Ok(cwd) = camino::Utf8PathBuf::from_path_buf(cwd)
        {
            let workspace = editor.default_workspace();
            if let Some(workspace) = editor.workspace_mut(workspace) {
                workspace.set_root(Some(cwd));
            }
        }
        let runtime = LuaRuntime::new(editor)?;
        let mark = stats::phase("lua runtime", mark);
        ui::install(runtime.lua())?;
        register::install(runtime.lua())?;

        let scheduler = Arc::new(Scheduler::new(background.handle().clone()));
        let dispatcher = Dispatcher::new(Arc::clone(&scheduler));
        dispatcher.install(runtime.lua())?;
        // The syntax layer spawns its background parses on the same scheduler;
        // absent this install, `set_language` always parses inline. The search
        // layer likewise; absent its install, the search session scans every
        // buffer synchronously. The project-search walker uses the same
        // scheduler.
        search_jobs::install(runtime.lua(), Arc::clone(&scheduler))?;
        project_search::install(runtime.lua(), Arc::clone(&scheduler));
        // The LSP engine layer (docs/lsp.org): registry, (server, root)
        // instances, and debounced document sync. CORE_LSP's policy wrappers
        // (loaded by keymap::install below) bind to it.
        lsp::install(runtime.lua(), Arc::clone(&scheduler))?;
        // The crash-recovery journal (docs/workspaces_sessions.org): its timer
        // and its writes use the same scheduler.
        journal::install(runtime.lua(), Arc::clone(&scheduler))?;
        syntax_jobs::install(runtime.lua(), scheduler);
        // The file watcher (docs/workspaces_sessions.org): its thread starts
        // with the first buffer that has a path.
        watch::install(runtime.lua());
        let mark = stats::phase("engine", mark);
        keymap::install(runtime.lua())?;
        // Make the shipped packages `require`-able so a user's `init.lua` can
        // `require("vim")`; this does not load them.
        keymap::register_packages(runtime.lua())?;
        stats::phase("core lua", mark);

        Ok(Self {
            runtime,
            dispatcher,
            input: InputRouter::new(),
            _background: background,
            events: crossbeam_channel::unbounded(),
        })
    }

    /// A handle that stops this server once it serves.
    pub fn stopper(&self) -> Stopper {
        Stopper(self.events.0.clone())
    }

    /// Tell Lua where the config and state directories are (`iota.paths`). The
    /// binary calls this once it has resolved them; a server on which it is
    /// never called (tests, embeddings) leaves both `nil`, and nothing writes
    /// state.
    pub fn set_paths(
        &self,
        config: Option<&camino::Utf8Path>,
        state: Option<&camino::Utf8Path>,
    ) -> Result<(), ServerError> {
        iota_lua::paths::set(
            self.runtime.lua(),
            config.map(camino::Utf8Path::as_str),
            state.map(camino::Utf8Path::as_str),
        )?;
        Ok(())
    }

    /// Re-root the default workspace at the project root above the working
    /// directory, using the `workspace.markers` a config may have set, so the
    /// binary calls this after the config loads. Returns the root that
    /// results.
    pub fn detect_workspace_root(&self) -> Result<Option<String>, ServerError> {
        let root: Option<String> = self
            .runtime
            .lua()
            .load("return iota.workspace.__startup()")
            .eval()?;
        Ok(root)
    }

    /// Run a Lua configuration chunk against this server (e.g. user `init.lua`,
    /// or a test rebinding a key). Errors surface as [`ServerError::Lua`].
    pub fn load_config(&self, code: &str) -> Result<(), ServerError> {
        self.runtime.exec(code).map_err(ServerError::from)
    }

    /// Load a user's configuration from `dir`. Prepends `dir` to Lua's
    /// `package.path` so `init.lua` can `require` sibling modules, then runs
    /// `dir/init.lua` if it exists. Returns whether a config was loaded:
    /// `false` (not an error) when there is no `init.lua`, so the caller can
    /// apply its own zero-config default.
    pub fn load_user_config(&self, dir: &camino::Utf8Path) -> Result<bool, ServerError> {
        self.extend_package_path(dir)?;
        let init = dir.join("init.lua");
        match fs_err::read_to_string(init.as_std_path()) {
            Ok(code) => {
                self.run_config_chunk(&init, &code)?;
                Ok(true)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(ServerError::Config(err)),
        }
    }

    /// Load one explicitly named config file (the `--config` flag), bypassing
    /// the directory convention. The file's directory joins the require path
    /// so it can `require` siblings, exactly like a directory config's
    /// init.lua. Unlike [`load_user_config`](Server::load_user_config), a
    /// missing file is an error, not a fallback: the user named it, so
    /// silently booting the zero-config default would mask a typo.
    pub fn load_user_config_file(&self, file: &camino::Utf8Path) -> Result<(), ServerError> {
        // A bare filename's parent is `Some("")`, which must not become a
        // rooted `/?.lua` require entry — it means the current directory.
        let dir = match file.parent() {
            Some(dir) if !dir.as_str().is_empty() => dir,
            _ => camino::Utf8Path::new("."),
        };
        self.extend_package_path(dir)?;
        let code = fs_err::read_to_string(file.as_std_path()).map_err(ServerError::Config)?;
        self.run_config_chunk(file, &code)
    }

    /// Run a config chunk with `iota.__loading` set to its path, so the
    /// commands it defines report the file as their source, and the chunk named
    /// by the path, so its errors read `<path>:<line>: …`.
    fn run_config_chunk(&self, path: &camino::Utf8Path, code: &str) -> Result<(), ServerError> {
        let lua = self.runtime.lua();
        let iota: mlua::Table = lua.globals().get("iota")?;
        iota.set("__loading", path.as_str())?;
        let result = lua.load(code).set_name(format!("@{path}")).exec();
        iota.set("__loading", mlua::Value::Nil)?;
        Ok(result?)
    }

    /// Queue a message for the first client's message area, sent with the
    /// first segment that renders for it. The binary reports a config that
    /// failed to load this way: the editor still opens, on the
    /// default keymap, and says why.
    pub fn queue_message(&self, text: &str) -> Result<(), ServerError> {
        ui::message(self.runtime.lua(), text).map_err(ServerError::from)
    }

    /// Prepend `dir/?.lua` and `dir/?/init.lua` to Lua's `package.path`, so a
    /// config's `require("name")` resolves against the config directory first.
    fn extend_package_path(&self, dir: &camino::Utf8Path) -> Result<(), ServerError> {
        let package: mlua::Table = self.runtime.lua().globals().get("package")?;
        let current: String = package.get("path")?;
        let prefixed = format!("{dir}/?.lua;{dir}/?/init.lua;{current}");
        package.set("path", prefixed)?;
        Ok(())
    }

    /// Load the opt-in vim keybinding package over the neutral baseline. The
    /// library default is paradigm-neutral (docs/keymap-state-mode.org); a
    /// client/binary (or the user's `init.lua`) chooses which package to load.
    pub fn enable_vim_bindings(&self) -> Result<(), ServerError> {
        keymap::install_vim(self.runtime.lua()).map_err(ServerError::from)
    }

    /// Load the cua package, the modeless CUA/nano-style release default
    /// (docs/keymap-state-mode.org). Like vim, an opt-in over the neutral
    /// baseline; the binary applies it when no user config loads.
    pub fn enable_cua_bindings(&self) -> Result<(), ServerError> {
        keymap::install_cua(self.runtime.lua()).map_err(ServerError::from)
    }

    /// Serve a single in-process connection until it leaves; the default binary
    /// and tests use this. Equivalent to [`serve`](Self::serve) with no
    /// listener and one initial transport.
    pub fn run(self, transport: ServerTransport) -> Result<(), Disconnected> {
        self.serve(None, vec![transport])
    }

    /// Serve multiple clients over `listener`, as the daemon does.
    /// Accepts connections, multiplexes their input onto this single Lua
    /// thread, and shares buffer state across them.
    pub fn serve_socket(self, listener: iota_protocol::SocketListener) -> Result<(), Disconnected> {
        self.serve(Some(listener), Vec::new())
    }

    /// The multi-client loop. One merged channel carries accepted connections
    /// and every client's forwarded input; the loop drains it with a deadline
    /// (the keymap ambiguity timeout, docs/keymap-state-mode.org). All clients
    /// share one scratch buffer; each `Hello` opens its own view onto it. A run
    /// with no listener ends once every client has left; a listener makes it a
    /// persistent daemon that idles on an empty session set.
    fn serve(
        self,
        listener: Option<iota_protocol::SocketListener>,
        initial: Vec<ServerTransport>,
    ) -> Result<(), Disconnected> {
        match self.into_loop(listener) {
            Some((mut serve, events_rx)) => serve.run(&events_rx, initial),
            None => Ok(()),
        }
    }

    /// The loop [`serve`](Self::serve) runs, and the events that drive it.
    /// `None` without an editor.
    fn into_loop(
        self,
        listener: Option<iota_protocol::SocketListener>,
    ) -> Option<(ServeLoop, crossbeam_channel::Receiver<ServerEvent>)> {
        let Server {
            runtime,
            dispatcher,
            input,
            _background,
            events: (events_tx, events_rx),
        } = self;

        // Background completions wake the loop through the merged channel.
        // This doorbell makes demoted commands and finished parses wake
        // sources, so they do not wait for the next unrelated input.
        let waker: Arc<dyn Fn() + Send + Sync> = {
            let tx = events_tx.clone();
            Arc::new(move || {
                let _ = tx.send(ServerEvent::Wake);
            })
        };
        dispatcher.set_waker(Arc::clone(&waker));
        search_jobs::set_waker(runtime.lua(), Arc::clone(&waker));
        lsp::set_waker(runtime.lua(), Arc::clone(&waker));
        watch::set_waker(runtime.lua(), Arc::clone(&waker));
        journal::set_waker(runtime.lua(), Arc::clone(&waker));
        syntax_jobs::set_waker(runtime.lua(), waker);

        // A run is persistent if it *has a listener*. Record that before the
        // listener moves into the accept thread below.
        let persistent = listener.is_some();
        // The accept thread turns each new connection into an `Accepted` event.
        if let Some(listener) = listener {
            let tx = events_tx.clone();
            std::thread::spawn(move || accept_loop(&listener, &tx));
        }

        // One scratch buffer shared by every client's initial view.
        let shared_buffer = match runtime.lua().app_data_mut::<Editor>() {
            Some(mut editor) => editor.create_buffer_from_text(""),
            None => {
                log::error!("editor not initialized");
                return None;
            }
        };

        let serve = ServeLoop {
            runtime,
            dispatcher,
            input,
            _background,
            sessions: HashMap::new(),
            next_conn: 0,
            primary_view: None,
            shared_buffer,
            persistent,
            events_tx,
            next_request: 0,
            pending_requests: HashMap::new(),
            command_owners: HashMap::new(),
            detaching: HashSet::new(),
            announcements: Vec::new(),
            stop_by: None,
        };
        Some((serve, events_rx))
    }
}

/// How long the accept loop waits after a failed accept before trying again.
const ACCEPT_BACKOFF: std::time::Duration = std::time::Duration::from_millis(200);

/// How long the `before-quit` handlers have to finish once a [`Stopper`] has
/// asked the server to stop. Whatever sent the request is waiting, and ends the
/// process by force if it waits too long.
const STOP_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Turn each new connection into an [`ServerEvent::Accepted`] until the serve
/// loop is gone. A failed accept (the descriptor limit, a peer that hung up in
/// the backlog) is logged and retried: returning would drop the listener and
/// unlink its socket, leaving a running daemon no client can reach. Only the
/// first failure of a run is a warning, since one that lasts repeats at every
/// backoff.
fn accept_loop(
    listener: &iota_protocol::SocketListener,
    events: &crossbeam_channel::Sender<ServerEvent>,
) {
    let mut failing = false;
    loop {
        match listener.accept() {
            Ok(transport) => {
                failing = false;
                if events.send(ServerEvent::Accepted(transport)).is_err() {
                    return;
                }
            }
            Err(err) => {
                if failing {
                    log::debug!("still cannot accept a client: {err}");
                } else {
                    log::warn!("could not accept a client, retrying: {err}");
                }
                failing = true;
                std::thread::park_timeout(ACCEPT_BACKOFF);
            }
        }
    }
}

/// A connection identifier, local to one [`Server::serve`] run.
type ConnId = u64;

/// A connected client: its transport (for sending) and per-connection state.
struct Session {
    transport: ServerTransport,
    conn: Connection,
}

/// The merged event stream the single loop drains: accepted connections,
/// every client's forwarded input tagged by connection, and the background
/// doorbell.
enum ServerEvent {
    Accepted(ServerTransport),
    Client(ConnId, ClientEvent),
    /// The doorbell: a background completion — a demoted command's job,
    /// a [`Dispatcher::resolve`], a finished parse — queued work for the main
    /// thread. Payload-free: values travel on their own channels; this only
    /// wakes the loop. Spurious wakes are harmless; N completions coalesce.
    Wake,
    /// A [`Stopper`] asked the server to stop.
    Stop,
}

enum ClientEvent {
    Message(FromClient),
    Disconnected,
}

/// The running serve loop: everything [`Server::serve`] threads through the
/// merged-channel drain. Holding the state here, rather than in `serve` locals
/// passed to free functions, puts the connection lifecycle logic in one place
/// and keeps the per-message dispatch from needing the 8 arguments that clippy
/// warns about.
struct ServeLoop {
    runtime: LuaRuntime,
    dispatcher: Dispatcher,
    input: InputRouter,
    /// The background-domain runtime, held for the loop's lifetime so the
    /// [`Scheduler`]'s handle stays valid (demoted commands run on it). Unused
    /// directly, hence the leading underscore.
    _background: tokio::runtime::Runtime,
    sessions: HashMap<ConnId, Session>,
    next_conn: ConnId,
    /// The session's primary shared view, which is the first view opened. A
    /// client that mirrors attaches to it, and it is the durable seat a
    /// teardown never closes.
    primary_view: Option<CoreViewId>,
    /// The scratch buffer every client's initial view opens onto.
    shared_buffer: BufferId,
    /// Whether a listener backs this run: a persistent daemon idles on an empty
    /// session set and stops only on `shutdown`. Without a listener the server
    /// exits when its last client leaves.
    persistent: bool,
    events_tx: crossbeam_channel::Sender<ServerEvent>,
    /// The next server→client request id. Server-initiated requests are
    /// their own MessagePack-RPC number space, independent of the client's.
    next_request: u64,
    /// Requests awaiting a client response: which connection each was
    /// sent to and the parked [`CommandId`] to resume (`None` for a
    /// fire-and-forget clipboard write, whose `Ack` resolves nothing).
    pending_requests: HashMap<RequestId, (ConnId, Option<CommandId>)>,
    /// Which connection owns each demoted command: assigned at first park from
    /// the spawning segment's owner, dropped when the command retires. An
    /// owner's disconnect leaves the entry: the command keeps running, and its
    /// owner-targeted effects find no session. The global cancel sweep clears
    /// the whole map.
    command_owners: HashMap<CommandId, ConnId>,
    /// Sessions whose teardown is under way. A `client-detach` handler's
    /// effects may address the departing session itself, whose dead transport
    /// fails the send and routes back into [`Self::remove_session`].
    detaching: HashSet<ConnId>,
    /// Announcements that nobody was attached to hear, for the next client.
    announcements: Vec<String>,
    /// When the server stops whether or not the `before-quit` handlers have
    /// finished, once a [`Stopper`] has asked it to.
    stop_by: Option<Instant>,
}

impl ServeLoop {
    fn run(
        &mut self,
        events_rx: &crossbeam_channel::Receiver<ServerEvent>,
        initial: Vec<ServerTransport>,
    ) -> Result<(), Disconnected> {
        let result = self.run_inner(events_rx, initial);
        // Hot exit: every path out of the loop reaches this point, so
        // the journal catches up on the last seconds of typing before the
        // drain below waits for it. Two rounds: the second retires the
        // journals the first round's writes replaced, so it waits for those
        // writes to finish.
        journal::flush(self.runtime.lua());
        iota_lua::io_effects::drain_writes(self.runtime.lua(), std::time::Duration::from_secs(5));
        journal::flush(self.runtime.lua());
        // An in-flight atomic write survives the loop's return only if
        // we wait for it. Dropping the runtime aborts its task at the next
        // await point, which does not corrupt the file (temp + rename) but
        // *does* silently lose the save. Every exit path passes through here;
        // `quit` (one client leaving a live server) never reaches it.
        if !iota_lua::io_effects::drain_writes(
            self.runtime.lua(),
            std::time::Duration::from_secs(5),
        ) {
            log::warn!("stopping with file writes still in flight after 5s");
        }
        journal::report_unkept(self.runtime.lua());
        // Language servers last: the files are safe by now, and this wait is
        // for the servers' own tidying up (docs/lsp.org).
        lsp::shutdown_all(self.runtime.lua());
        result
    }

    fn run_inner(
        &mut self,
        events_rx: &crossbeam_channel::Receiver<ServerEvent>,
        initial: Vec<ServerTransport>,
    ) -> Result<(), Disconnected> {
        let mut ever_connected = false;
        for transport in initial {
            self.register_session(transport);
            ever_connected = true;
        }

        loop {
            if self.stop_by.is_some_and(|by| by <= Instant::now()) {
                log::warn!("stopping before the before-quit handlers finished");
                self.shutdown_all();
                return Ok(());
            }
            let key_deadline = self.input.next_deadline(self.runtime.lua());
            let event = match key_deadline.into_iter().chain(self.stop_by).min() {
                Some(deadline) => match events_rx.recv_deadline(deadline) {
                    Ok(event) => Some(event),
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => None,
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return Ok(()),
                },
                None => match events_rx.recv() {
                    Ok(event) => Some(event),
                    Err(_) => return Ok(()),
                },
            };

            match event {
                // Keymap ambiguity timeout: fire due prefixes — each firing is
                // its own attributed segment of the connection that armed the
                // pending sequence — then any due which-key hint (a
                // panel change, no segment of its own), then re-render all.
                None => {
                    if self.fire_due_segments() {
                        self.shutdown_all();
                        return Ok(());
                    }
                    self.fire_which_key();
                    self.render_all();
                }
                Some(ServerEvent::Accepted(transport)) => {
                    self.register_session(transport);
                    ever_connected = true;
                }
                Some(ServerEvent::Client(id, ClientEvent::Disconnected)) => {
                    self.remove_session(id);
                }
                Some(ServerEvent::Client(id, ClientEvent::Message(message))) => {
                    if self.handle_client_message(id, message) {
                        // `shutdown`: notify every session and stop.
                        self.shutdown_all();
                        return Ok(());
                    }
                }
                // The doorbell: resume ready commands and install
                // finished parses, each resume its own attributed segment.
                Some(ServerEvent::Wake) => {
                    if self.drain_background() {
                        self.shutdown_all();
                        return Ok(());
                    }
                }
                Some(ServerEvent::Stop) => {
                    if self.begin_stop() {
                        self.shutdown_all();
                        return Ok(());
                    }
                }
            }

            if self.finish_event() {
                self.shutdown_all();
                return Ok(());
            }

            // Only the no-listener path exits on empty; a persistent daemon
            // keeps running with zero sessions.
            if !self.persistent && ever_connected && self.sessions.is_empty() {
                return Ok(());
            }
        }
    }

    /// Run `iota.shutdown` for a [`Stopper`], with no client to ask. Returns
    /// whether the server stops now; a `before-quit` handler that parks makes
    /// it stop when the command resumes, or at [`STOP_GRACE`].
    fn begin_stop(&mut self) -> bool {
        if self.stop_by.is_some() {
            return false;
        }
        self.stop_by = Some(Instant::now() + STOP_GRACE);
        let begun = {
            let Self {
                runtime,
                dispatcher,
                ..
            } = &mut *self;
            let lua = runtime.lua();
            lua.load("iota.shutdown(nil, { force = true })")
                .set_name("=stop")
                .into_function()
                .and_then(|run| dispatcher.dispatch_function(lua, run, mlua::Value::Nil))
        };
        if let Err(err) = begun {
            log::warn!("stopping without the before-quit handlers: {err}");
            return true;
        }
        self.after_segment(None).shutdown
    }

    /// Fire every due pending keychord sequence, one attributed segment per
    /// firing: the segment's owner is the connection that armed the
    /// sequence, so a timed-out binding's effects reach the client that typed
    /// the prefix. Returns whether a firing asked the server to stop. A firing
    /// error aborts the sweep (the remaining due sequences re-fire on the next
    /// deadline); its segment still drains, so none of its effects carry into
    /// the next one.
    fn fire_due_segments(&mut self) -> bool {
        loop {
            let fired = {
                let Self {
                    runtime,
                    dispatcher,
                    input,
                    sessions,
                    ..
                } = &mut *self;
                let now = Instant::now();
                let typed = input.next_due_client(runtime.lua(), now);
                if let Some(session) = typed.and_then(|client| sessions.get(&(client as ConnId))) {
                    show_viewports(runtime, &session.conn);
                }
                input.fire_next_due(runtime.lua(), dispatcher, now)
            };
            let (owner, failed) = match fired {
                Ok(Some(client)) => (Some(client as ConnId), false),
                Ok(None) => return false,
                Err(err) => {
                    log::warn!("keymap timeout failed: {err}");
                    (None, true)
                }
            };
            let flags = self.after_segment(owner);
            if flags.shutdown {
                return true;
            }
            if flags.gone
                && let Some(owner) = owner
            {
                self.remove_session(owner);
            }
            if failed {
                return false;
            }
        }
    }

    /// Paint every due which-key hint (docs/help.org). The producer only writes
    /// the panel store, so this does not open a segment: the `render_all` that
    /// follows the deadline branch sends the panel to every connection showing
    /// the view. A failed paint is logged; its deadline is already consumed.
    fn fire_which_key(&mut self) {
        let Self { runtime, input, .. } = &mut *self;
        if let Err(err) = input.fire_which_key_due(runtime.lua(), Instant::now()) {
            log::warn!("which-key failed: {err}");
        }
    }

    /// One wake's worth of background completions: resume every ready
    /// command — each resume its own attributed segment of the command's
    /// recorded owner, rendered with the input path's fan-out — then install
    /// finished background parses, rendering exactly the windows that show
    /// them. Returns whether a resumed command asked the server to stop. A
    /// resumed command's Lua error is reported to its owner and retires the
    /// command, since Lua errors are caught at the dispatch boundary; its
    /// segment still drains.
    fn drain_background(&mut self) -> bool {
        loop {
            let pumped = {
                let Self {
                    runtime,
                    dispatcher,
                    ..
                } = &mut *self;
                match dispatcher.pump_one(runtime.lua()) {
                    Ok(pumped) => pumped,
                    Err(err) => {
                        log::warn!("command pump failed: {err}");
                        None
                    }
                }
            };
            let Some(pumped) = pumped else { break };
            if let Some(error) = &pumped.error {
                ui::report_error(self.runtime.lua(), "a resumed command", error);
            }
            let owner = if pumped.terminal {
                self.command_owners.remove(&pumped.id)
            } else {
                self.command_owners.get(&pumped.id).copied()
            };
            // State transitions the resumed segment recorded fire here, in the
            // same segment: only a dispatch drains them otherwise, so a demoted
            // `edit` that swapped its window would show its mode change on the
            // next keystroke.
            {
                let Self {
                    runtime,
                    dispatcher,
                    input,
                    ..
                } = &mut *self;
                let client = owner.unwrap_or(0);
                if let Err(err) = input.fire_pending_hooks(runtime.lua(), dispatcher, client) {
                    ui::report_error(runtime.lua(), "a state hook", &err);
                }
            }
            let flags = self.after_segment(owner);
            if flags.shutdown {
                return true;
            }
            // The input path's render fan-out, keyed to the owner: its windows
            // render unconditionally (the resumed command may have moved a
            // cursor without an edit), observers re-sync through the version
            // gate. A segment that changed nothing sends nothing, so the
            // lockstep debug client is not flooded with no-op deltas. An
            // owner-less segment still broadcasts: its edits reach every
            // session through that same gate.
            let owner_core = owner
                .and_then(|id| self.sessions.get(&id))
                .and_then(|session| session.conn.focused_core())
                .map(|(_, core)| core);
            let mut gone = flags.gone;
            if let Some(owner) = owner {
                if !gone {
                    gone = self.render_acting(owner);
                }
                if gone {
                    self.remove_session(owner);
                }
            }
            self.broadcast_to_observers(owner, owner_core);
        }
        let installed = {
            let Self { runtime, .. } = &mut *self;
            syntax_jobs::install_ready(runtime.lua())
        };
        for buffer in installed {
            self.render_buffer_windows(buffer);
        }
        // Finished background scans, one at a time so each install's UI
        // effects (the async match-count echo) attribute to the connection
        // that typed the search (the session's recorded `ctx.client`),
        // following the pump loop's owner rule. The install painted the view's
        // overlay, so the epoch bump is what makes the buffer-window render
        // below repaint.
        loop {
            let landed = {
                let Self { runtime, .. } = &mut *self;
                search_jobs::install_next(runtime.lua())
            };
            let Some(install) = landed else { break };
            let owner = install
                .client
                .map(|client| client as ConnId)
                .filter(|id| self.sessions.contains_key(id));
            let flags = self.after_segment(owner);
            if flags.shutdown {
                return true;
            }
            if flags.gone
                && let Some(owner) = owner
            {
                self.remove_session(owner);
            }
            self.render_buffer_windows(install.buffer);
        }
        // LSP traffic (docs/lsp.org): pump instance events
        // (deferred didOpens, exits, publishDiagnostics installs) and flush
        // due document-sync deadlines. Buffers whose diagnostics changed
        // render like a finished background parse. A publish is not an edit
        // (no damage, no version bump), so each window's re-render is
        // triggered by the diagnostics-epoch compare.
        let repainted = {
            let Self { runtime, .. } = &mut *self;
            lsp::drain(runtime.lua())
        };
        for buffer in repainted {
            self.render_buffer_windows(buffer);
        }
        // The file watcher: files that changed on disk fire
        // `file-changed`. The handlers ran outside any segment, so the tail
        // runs ownerless: it dispatches what they spawned (the reload) and
        // routes their buffer-addressed reports; an edit a handler
        // made directly reaches every session through the observer gate. The
        // default reload's content renders when its own resumed segment runs.
        let changed = {
            let Self { runtime, .. } = &mut *self;
            watch::drain(runtime.lua())
        };
        if !changed.is_empty() {
            if self.after_segment(None).shutdown {
                return true;
            }
            self.broadcast_to_observers(None, None);
        }
        // The journal tick: at its deadline the drain writes and fires
        // `journal-tick`, whose handlers spawn (the session save) and report
        // to buffers (the size cap); the tail dispatches and routes them.
        let ticked = {
            let Self { runtime, .. } = &mut *self;
            journal::drain(runtime.lua())
        };
        if ticked {
            if self.after_segment(None).shutdown {
                return true;
            }
            self.broadcast_to_observers(None, None);
        }
        false
    }

    /// Render every visible window of every session that shows `buffer`: the
    /// render after a background parse, search matches or diagnostics install.
    /// None of these is an edit, so no version bump tells a window it is out of
    /// date; the epoch each one moves is what makes [`render::render`] send the
    /// restyled lines. Sessions that fail to send are torn down.
    fn render_buffer_windows(&mut self, buffer: BufferId) {
        let mut disconnected = Vec::new();
        {
            let Self {
                runtime, sessions, ..
            } = &mut *self;
            for (&id, session) in sessions.iter_mut() {
                for (wire, core) in visible_views(&session.conn) {
                    let shows_buffer = runtime
                        .lua()
                        .app_data_ref::<Editor>()
                        .and_then(|editor| editor.view(core).map(|view| view.buffer_id()))
                        == Some(buffer);
                    if shows_buffer
                        && render_view(runtime, &mut session.conn, &session.transport, wire, core)
                            .is_err()
                    {
                        disconnected.push(id);
                        break;
                    }
                }
            }
        }
        for id in disconnected {
            self.remove_session(id);
        }
    }

    /// The attributed drain that ends every Lua segment: record
    /// ownership for commands that parked in it, route its UI effects and
    /// client requests to `owner`, and emit mode changes. `owner` is `None`
    /// when the segment has no live owner (its connection already left, or
    /// the origin is unknowable): owner-targeted effects drop, prompts and
    /// clipboard reads resolve `nil`, global verbs still apply. In the
    /// returned flags, `gone` means the owner's session must be removed by
    /// the caller, because a send failed or the segment asked to quit.
    fn after_segment(&mut self, owner: Option<ConnId>) -> AfterInput {
        // Replay what the segment queued via `iota.keymap.inject` — a macro's
        // keys (docs/keybinding_packages.org) — as ordinary input under the
        // segment's owner. First, so the sweeps below see the replayed edits
        // and the whole macro is in this segment's render. An ownerless
        // segment feeds under the null client, as the hook drain does.
        {
            let Self {
                runtime,
                dispatcher,
                input,
                ..
            } = &mut *self;
            if let Err(err) = input.drain_injection(runtime.lua(), dispatcher, owner.unwrap_or(0)) {
                ui::report_error(runtime.lua(), "macro replay", &err);
            }
        }
        // The LSP dirty sweep (docs/lsp.org): every edit source ends its
        // segment here, so a version compare against the sync ledger is the
        // whole keystroke-path cost of document sync.
        lsp::note_edits(self.runtime.lua());
        // The watcher's sweep: watch the paths of newly opened or
        // re-pointed buffers, release closed ones.
        watch::note_paths(self.runtime.lua());
        // The journal's sweep: note changed buffers for the idle tick and
        // remove the journals of buffers that became clean or closed.
        journal::note_edits(self.runtime.lua());
        // The completion-session sweep (docs/completion.org): re-derive
        // each live session's prefix and liveness. One map check when no
        // session is open. The owner's focused view is the acting view, the
        // only one the auto-trigger consult may fire for.
        let acting = owner
            .and_then(|id| self.sessions.get(&id))
            .and_then(|session| session.conn.focused_core())
            .map(|(_, core)| core);
        completion::sweep(self.runtime.lua(), acting);
        // The generic panel's sweep (docs/help.org): a hover or signature panel
        // whose caret left its line or whose buffer changed closes here, before
        // this segment's render.
        panel::sweep(self.runtime.lua());
        // Dispatch what the segment queued via `iota.command.spawn`, mainly
        // parked completion gathers. Before the demotion drain, so a
        // spawned command that parks is owned by this segment's owner.
        self.dispatcher.drain_spawns(self.runtime.lua());
        for id in self.dispatcher.take_newly_demoted() {
            if let Some(owner) = owner {
                self.command_owners.insert(id, owner);
            }
        }
        let (outcome, mut gone) = self.emit_ui_effects(owner);
        if outcome.shutdown {
            return AfterInput {
                gone,
                shutdown: true,
            };
        }
        if outcome.quit {
            // The command asked its owner to leave: tell it, then the
            // caller drops it.
            if let Some(session) = owner.and_then(|id| self.sessions.get(&id)) {
                let _ = session
                    .transport
                    .send(FromServer::Notification(ServerNotification::Shutdown));
            }
            gone = true;
        }
        // Requests queued by a quitting/vanished owner drain as owner-gone
        // (resolved `nil`), so they do not stay queued and carry into the next
        // segment (docs/async-loop.org).
        let relay_owner = if gone { None } else { owner };
        if self.relay_client_requests(relay_owner) {
            gone = true;
        }
        self.emit_mode_changes();
        if outcome.cancel_pending {
            // End of the tail: the `take_newly_demoted` drain above has
            // already recorded this segment's parks, so the sweep sees fully
            // current bookkeeping, including a prompt this same segment queued.
            self.run_cancel_sweep(if gone { None } else { owner });
        }
        AfterInput {
            gone,
            shutdown: false,
        }
    }

    /// The global C-g sweep (`docs/async-loop.org`): drop every parked
    /// command and its background job, clear the ownership and prompt
    /// bookkeeping, then sweep each subsystem registry for orphaned artifacts,
    /// in a fixed order. Canceling comes first, so the registries'
    /// "nothing left to resume" assumption holds when their waiters drop
    /// unfired. A completion racing past the sweep resolves against a gone id
    /// and is discarded (`pump_one`'s stale-resumption rule); what it staged is
    /// one bounded orphan for the next sweep. The count status goes to the
    /// acting connection only, overriding the command's own "Quit" echo; a
    /// failed send is ignored like the quit notification above.
    fn run_cancel_sweep(&mut self, owner: Option<ConnId>) {
        let cancelled = self.dispatcher.parked_count();
        self.dispatcher.cancel_all();
        Dispatcher::clear_spawns(self.runtime.lua());
        // Queued macro keys are pending input too. The drain at the head of
        // `after_segment` empties the queue before the sweep runs, so this
        // clear, which the contract asks for, is a redundant safeguard.
        InputRouter::clear_injection(self.runtime.lua());
        self.command_owners.clear();
        // Command-bound prompt/clipboard entries drop, so the late reply then
        // hits a missing entry and no-ops. Fire-and-forget clipboard
        // acks keep theirs: nothing is parked on them.
        self.pending_requests
            .retain(|_, (_, command)| command.is_none());
        let lua = self.runtime.lua();
        project_search::clear(lua);
        replace_jobs::clear(lua);
        word_jobs::clear(lua);
        iota_lua::io_effects::clear(lua);
        lsp::clear_requests(lua);
        // Sessions last: their parked gathers were dropped by `cancel_all`
        // above and their batch stashes by the LSP step, so closing every
        // session here leaves a late batch with nothing to install into. The
        // epoch bumps reach this same tick's render, so every client's panel
        // is erased now.
        completion::clear(lua);
        panel::clear(lua);
        if cancelled > 0
            && let Some(session) = owner.and_then(|id| self.sessions.get(&id))
        {
            let _ = session.transport.send(FromServer::Notification(
                ServerNotification::StatusUpdate {
                    text: format!("Quit — cancelled {cancelled}"),
                },
            ));
        }
    }

    /// Register a new connection: assign an id, spawn a forwarder thread that
    /// drains the connection's inbound receiver into the merged channel,
    /// and record the session. The transport stays in the session for sending.
    fn register_session(&mut self, transport: ServerTransport) {
        let id = self.next_conn;
        self.next_conn += 1;

        let rx = transport.receiver_clone();
        let tx = self.events_tx.clone();
        std::thread::spawn(move || {
            while let Ok(message) = rx.recv() {
                if tx
                    .send(ServerEvent::Client(id, ClientEvent::Message(message)))
                    .is_err()
                {
                    return;
                }
            }
            let _ = tx.send(ServerEvent::Client(id, ClientEvent::Disconnected));
        });

        self.sessions.insert(
            id,
            Session {
                transport,
                conn: Connection::new(),
            },
        );
        self.note_attached();
    }

    /// Tell Lua how many clients are attached, so `iota.quit` knows whether
    /// the server stops when the quitting client leaves.
    fn note_attached(&self) {
        iota_lua::ui::set_attached(self.runtime.lua(), self.persistent, self.sessions.len());
    }

    /// Route one message to session `id`, run the after-input step for that
    /// (acting) session, then broadcast the resulting buffer change to observer
    /// sessions. Returns `true` when the whole server should stop
    /// (`shutdown`). A `quit` or a mid-handling disconnect removes only
    /// that session.
    fn handle_client_message(&mut self, id: ConnId, message: FromClient) -> bool {
        if matches!(message, FromClient::Request { .. }) {
            self.renew_primary();
        }
        // The feed step touches only the acting session (borrow-split); the
        // after-input step needs the whole session map, so it runs
        // as its own methods once the feed's outcome is known.
        let routed = {
            let Self {
                runtime,
                dispatcher,
                input,
                sessions,
                primary_view,
                shared_buffer,
                ..
            } = &mut *self;
            let Some(session) = sessions.get_mut(&id) else {
                return false;
            };
            match message {
                // A request handles its own reply and render (Hello sends the
                // initial snapshot); it is not an input, so no after-input step.
                FromClient::Request {
                    id: request_id,
                    request,
                } => Routed::Handled {
                    gone: handle_request(
                        runtime,
                        &mut session.conn,
                        &session.transport,
                        id,
                        request_id,
                        request,
                        shared_buffer,
                        primary_view,
                    )
                    .is_err(),
                },
                FromClient::Notification(notification) => match handle_notification(
                    runtime,
                    dispatcher,
                    input,
                    id,
                    &mut session.conn,
                    &session.transport,
                    notification,
                ) {
                    Ok(Flow::Continue) => Routed::Input,
                    // `Goodbye` is a protocol-level leave, not a command.
                    Ok(Flow::Quit) => {
                        let _ = session
                            .transport
                            .send(FromServer::Notification(ServerNotification::Shutdown));
                        Routed::Gone
                    }
                    Err(Disconnected) => Routed::Gone,
                },
                // The client's answer to a server-initiated request.
                FromClient::Response {
                    id: request_id,
                    response,
                } => Routed::Response {
                    request_id,
                    response,
                },
            }
        };

        self.close_left_split(id);
        let AfterInput { gone, shutdown } = match routed {
            Routed::Handled { gone } => AfterInput {
                gone: gone || self.deliver_held(id),
                shutdown: false,
            },
            Routed::Gone => AfterInput {
                gone: true,
                shutdown: false,
            },
            Routed::Input => self.after_input(id),
            Routed::Response {
                request_id,
                response,
            } => self.handle_response(id, request_id, response),
        };

        if shutdown {
            return true;
        }
        // This is the view the acting session drove. An observer mirroring it
        // must re-render even on a cursor-only move, which advances no
        // buffer version.
        let acting_core = self
            .sessions
            .get(&id)
            .and_then(|session| session.conn.focused_core())
            .map(|(_, core)| core);
        if gone {
            self.remove_session(id);
        }
        self.broadcast_to_observers(Some(id), acting_core);
        false
    }

    /// The after-input step for the acting session `id`: drain the input
    /// segment attributed to the actor, then render the actor's visible
    /// windows. The render stays last because it is the client's sync point.
    /// Demoted commands are *not* resumed here: their completions arrive as
    /// [`ServerEvent::Wake`] and run as their owners' own segments. `gone`
    /// reports whether the actor must be removed; `shutdown` whether a command
    /// asked the server to stop.
    fn after_input(&mut self, id: ConnId) -> AfterInput {
        let flags = self.after_segment(Some(id));
        if flags.shutdown {
            return flags;
        }
        let mut gone = flags.gone;
        if !gone {
            gone = self.render_acting(id);
        }
        AfterInput {
            gone,
            shutdown: false,
        }
    }

    /// Handle a client's response to a server-initiated request. The
    /// response is honored only from the connection the request was sent to;
    /// anything else (unknown id, wrong connection) is ignored. A matched entry
    /// carrying a [`CommandId`] resolves that command with the answer; the
    /// resolve rings the doorbell, so the resume runs as the next event's own
    /// attributed segment. Same-thread FIFO keeps it effectively
    /// immediate. An entry with no command (a fire-and-forget write's `Ack`)
    /// is just dropped.
    fn handle_response(
        &mut self,
        id: ConnId,
        request_id: RequestId,
        response: ClientResponse,
    ) -> AfterInput {
        let quiet = AfterInput {
            gone: false,
            shutdown: false,
        };
        let Some(&(conn_id, command)) = self.pending_requests.get(&request_id) else {
            log::debug!("response for unknown request {request_id:?} ignored");
            return quiet;
        };
        if conn_id != id {
            log::debug!("response for {request_id:?} from the wrong connection ignored");
            return quiet;
        }
        self.pending_requests.remove(&request_id);
        let Some(command) = command else {
            // A fire-and-forget clipboard write's `Ack`: nothing parked on it.
            return quiet;
        };
        let value = match response {
            ClientResponse::Prompt { answer } => answer,
            ClientResponse::Clipboard { text } => text,
            ClientResponse::Ack => None,
        };
        self.dispatcher.resolve(command, value);
        quiet
    }

    /// Drain the UI-effect queue after a Lua segment.
    /// Status/message effects go to the segment's owner only. `None` (the
    /// owner already left) drops them; the buffer-addressed forms
    /// ([`UiEffect::BufferStatus`], [`UiEffect::BufferMessage`]) go to
    /// every session with a visible window on the buffer, owner or not. An
    /// [`UiEffect::Announcement`] goes to every session, or waits for one. A
    /// [`UiEffect::CursorStyle`] goes to every session focused on the tagged
    /// view — mirrors included, since a shared caret shares its shape —
    /// translated to each session's own wire id. `quit` / `shutdown` verbs are
    /// reported via [`EffectOutcome`]. Returns whether a send to the owner
    /// failed; other sessions that fail are torn down.
    fn emit_ui_effects(&mut self, owner: Option<ConnId>) -> (EffectOutcome, bool) {
        let effects = match self.runtime.lua().app_data_ref::<UiEffects>() {
            Some(queue) => queue.drain(),
            None => return (EffectOutcome::default(), false),
        };
        let mut outcome = EffectOutcome::default();
        let mut acting_gone = false;
        let mut failed: Vec<ConnId> = Vec::new();
        for effect in effects {
            match effect {
                UiEffect::Status(text) => {
                    if let Some(session) = owner.and_then(|id| self.sessions.get(&id))
                        && session
                            .transport
                            .send(FromServer::Notification(ServerNotification::StatusUpdate {
                                text,
                            }))
                            .is_err()
                    {
                        acting_gone = true;
                    }
                }
                UiEffect::Message(text) => {
                    if let Some(session) = owner.and_then(|id| self.sessions.get(&id))
                        && session
                            .transport
                            .send(FromServer::Notification(ServerNotification::MessageArea {
                                text,
                            }))
                            .is_err()
                    {
                        acting_gone = true;
                    }
                }
                UiEffect::BufferStatus { buffer, text } => {
                    let (owner_gone, others) = self.notify_showing(
                        buffer,
                        &ServerNotification::StatusUpdate { text },
                        owner,
                    );
                    acting_gone |= owner_gone;
                    failed.extend(others);
                }
                UiEffect::BufferMessage { buffer, text } => {
                    let (owner_gone, others) = self.notify_showing(
                        buffer,
                        &ServerNotification::MessageArea { text },
                        owner,
                    );
                    acting_gone |= owner_gone;
                    failed.extend(others);
                }
                UiEffect::Announcement(text) => {
                    let (owner_gone, others) = self.announce(text, owner);
                    acting_gone |= owner_gone;
                    failed.extend(others);
                }
                UiEffect::Quit => outcome.quit = true,
                UiEffect::Shutdown => outcome.shutdown = true,
                UiEffect::CancelPending => outcome.cancel_pending = true,
                UiEffect::CursorStyle { view, shape, blink } => {
                    let Some(shape) = parse_cursor_shape(&shape) else {
                        log::warn!("ignoring unknown cursor shape {shape:?}");
                        continue;
                    };
                    let style = CursorStyle { shape, blink };
                    for (&sid, session) in &self.sessions {
                        let Some((wire, core)) = session.conn.focused_core() else {
                            continue;
                        };
                        if core != view {
                            continue;
                        }
                        if session
                            .transport
                            .send(FromServer::Notification(ServerNotification::CursorStyle {
                                view: wire,
                                style,
                            }))
                            .is_err()
                        {
                            if Some(sid) == owner {
                                acting_gone = true;
                            } else {
                                failed.push(sid);
                            }
                        }
                    }
                }
                // Apply a window layout to the connection it names. The effect
                // carries the acting `ctx.client`; an effect for a session that
                // has since gone is dropped inside `apply_layout`.
                UiEffect::Layout {
                    client,
                    focused,
                    windows,
                } => {
                    if self.apply_layout(client, focused, windows) {
                        if Some(client as ConnId) == owner {
                            acting_gone = true;
                        } else {
                            failed.push(client as ConnId);
                        }
                    }
                }
            }
        }
        for sid in failed {
            self.remove_session(sid);
        }
        (outcome, acting_gone)
    }

    /// Send `text` to the message area of every connected client, or hold it for
    /// the next one when there is none. A session on its way out does not
    /// count, since it will not show it. Returns whether the send to `owner`
    /// failed, and the other sessions it failed for.
    fn announce(&mut self, text: String, owner: Option<ConnId>) -> (bool, Vec<ConnId>) {
        let (mut heard, mut owner_gone, mut failed) = (false, false, Vec::new());
        for (&id, session) in &self.sessions {
            if session.conn.negotiated.is_none() || self.detaching.contains(&id) {
                continue;
            }
            let message = ServerNotification::MessageArea { text: text.clone() };
            if session
                .transport
                .send(FromServer::Notification(message))
                .is_ok()
            {
                heard = true;
            } else if Some(id) == owner {
                owner_gone = true;
            } else {
                failed.push(id);
            }
        }
        if !heard && !self.announcements.contains(&text) {
            self.announcements.push(text);
        }
        (owner_gone, failed)
    }

    /// Send the held announcements to `id` once it has connected. Returns whether
    /// a send failed.
    fn deliver_held(&mut self, id: ConnId) -> bool {
        let Some(session) = self.sessions.get(&id) else {
            return false;
        };
        if session.conn.negotiated.is_none() {
            return false;
        }
        std::mem::take(&mut self.announcements)
            .into_iter()
            .any(|text| {
                let message = ServerNotification::MessageArea { text };
                session
                    .transport
                    .send(FromServer::Notification(message))
                    .is_err()
            })
    }

    /// Send `notification` once to every session with a visible window
    /// showing `buffer`. Returns whether the send to `owner` failed,
    /// and the other sessions it failed for.
    fn notify_showing(
        &self,
        buffer: BufferId,
        notification: &ServerNotification,
        owner: Option<ConnId>,
    ) -> (bool, Vec<ConnId>) {
        let mut owner_gone = false;
        let mut failed = Vec::new();
        let Some(editor) = self.runtime.lua().app_data_ref::<Editor>() else {
            return (owner_gone, failed);
        };
        for (&id, session) in &self.sessions {
            let shows_buffer = visible_views(&session.conn)
                .into_iter()
                .any(|(_, core)| editor.view(core).map(|view| view.buffer_id()) == Some(buffer));
            if shows_buffer
                && session
                    .transport
                    .send(FromServer::Notification(notification.clone()))
                    .is_err()
            {
                if Some(id) == owner {
                    owner_gone = true;
                } else {
                    failed.push(id);
                }
            }
        }
        (owner_gone, failed)
    }

    /// Relay the client requests a segment queued to its owner, recording each
    /// in the pending map keyed by a fresh server→client
    /// request id. A `Prompt`/`ClipboardRead` keeps its parked [`CommandId`] so the
    /// eventual response resumes it; a `ClipboardWrite` is fire-and-forget (`None`).
    /// If the owner is already gone (`None`, or its session vanished), the parked
    /// command is resolved with `nil` so it never waits forever: a slept
    /// command prompting after its client left gets a declined prompt, not a
    /// hang. Returns whether a send to the owner failed.
    fn relay_client_requests(&mut self, owner: Option<ConnId>) -> bool {
        let requests = match self.runtime.lua().app_data_ref::<ClientRequests>() {
            Some(queue) => queue.drain(),
            None => return false,
        };
        let mut acting_gone = false;
        for request in requests {
            let (wire_request, command) = match request {
                ClientRequestEffect::Prompt {
                    message,
                    default,
                    command,
                } => (ServerRequest::Prompt { message, default }, Some(command)),
                ClientRequestEffect::ClipboardRead { register, command } => {
                    (ServerRequest::ClipboardRead { register }, Some(command))
                }
                ClientRequestEffect::ClipboardWrite { register, text } => {
                    (ServerRequest::ClipboardWrite { register, text }, None)
                }
            };
            let request_id = RequestId(self.next_request);
            self.next_request += 1;
            let sent = owner
                .and_then(|id| self.sessions.get(&id))
                .is_some_and(|session| {
                    session
                        .transport
                        .send(FromServer::Request {
                            id: request_id,
                            request: wire_request,
                        })
                        .is_ok()
                });
            if sent && let Some(owner) = owner {
                self.pending_requests.insert(request_id, (owner, command));
            } else {
                acting_gone = true;
                if let Some(command) = command {
                    self.dispatcher.resolve(command, None);
                }
            }
        }
        acting_gone
    }

    /// Drain the mode-change queue and send `ModeChanged` to every session
    /// focused on the transitioned view (mirrors included, translated to each
    /// session's own wire id). Chained hook transitions emit one message each.
    /// Runs before the render, which stays the client's sync point.
    fn emit_mode_changes(&mut self) {
        let changes = match self.runtime.lua().app_data_ref::<ModeChanges>() {
            Some(queue) => queue.drain(),
            None => return,
        };
        let mut failed: Vec<ConnId> = Vec::new();
        for (view, mode) in changes {
            for (&sid, session) in &self.sessions {
                let Some((wire, core)) = session.conn.focused_core() else {
                    continue;
                };
                if core != view {
                    continue;
                }
                if session
                    .transport
                    .send(FromServer::Notification(ServerNotification::ModeChanged {
                        view: wire,
                        mode: mode.clone(),
                    }))
                    .is_err()
                {
                    failed.push(sid);
                }
            }
        }
        for sid in failed {
            self.remove_session(sid);
        }
    }

    /// Render every visible window of the acting session: the focused view
    /// first (its delta drains the buffer damage), then each sibling window the
    /// gate says is stale (a split's new/resized window, another view on the same
    /// buffer). Returns whether a send failed.
    fn render_acting(&mut self, id: ConnId) -> bool {
        let Self {
            runtime, sessions, ..
        } = &mut *self;
        let Some(session) = sessions.get_mut(&id) else {
            return false;
        };
        let acting_core = session.conn.focused_core().map(|(_, core)| core);
        render_connection(runtime, &mut session.conn, &session.transport, acting_core).is_err()
    }

    /// Re-render every *visible* window of every session other than `acting` that
    /// needs it: a window **mirroring** the acting view (same core view, so a
    /// shared cursor/scroll change shows up), or an **observer** on the same
    /// buffer whose version advanced (it re-syncs with a snapshot since the
    /// acting delta drained the damage). A user's scroll of the acting session
    /// is handed on first, to hidden windows too. Only stale windows render, so
    /// no unchanged sibling emits an empty delta. A send failure tears down that
    /// session. `acting` is `None` for an owner-less wake segment: nobody is
    /// skipped, and everything stays behind the staleness gate.
    fn broadcast_to_observers(&mut self, acting: Option<ConnId>, acting_core: Option<CoreViewId>) {
        let mut disconnected = Vec::new();
        {
            let Self {
                runtime, sessions, ..
            } = &mut *self;
            let acting_conn = acting.and_then(|id| sessions.get_mut(&id));
            let scrolled = acting_conn.and_then(|session| session.conn.user_scroll.take());
            for (&id, session) in sessions.iter_mut() {
                if Some(id) == acting {
                    continue;
                }
                if let Some((core, line)) = scrolled
                    && let Some(mut editor) = runtime.lua().app_data_mut::<Editor>()
                {
                    jump_windows(&mut editor, &mut session.conn, core, line, None);
                }
                for (wire, core) in visible_views(&session.conn) {
                    if !needs_resync(&session.conn, runtime, wire, core, acting_core) {
                        continue;
                    }
                    if render_view(runtime, &mut session.conn, &session.transport, wire, core)
                        .is_err()
                    {
                        disconnected.push(id);
                        break;
                    }
                }
            }
        }
        for id in disconnected {
            self.remove_session(id);
        }
    }

    /// Re-render every session's visible windows (after a keymap timeout, which
    /// has no single acting connection): the focused window unconditionally (its
    /// state may have transitioned), the rest gated. Tears down any that
    /// disconnect on send.
    fn render_all(&mut self) {
        let mut disconnected = Vec::new();
        {
            let Self {
                runtime, sessions, ..
            } = &mut *self;
            for (&id, session) in sessions.iter_mut() {
                if render_connection(runtime, &mut session.conn, &session.transport, None).is_err()
                {
                    disconnected.push(id);
                }
            }
        }
        for id in disconnected {
            self.remove_session(id);
        }
    }

    /// Apply a `UiEffect::Layout` to the connection it names. For that
    /// connection: register wire ids for views it has not seen, re-point focus to
    /// the effect's focused view, cache the fractional layout, multiply it to
    /// cell rects, and emit `LayoutUpdate`. Then run the visibility
    /// diff — a view this connection stopped showing that no connection still
    /// shows (and is not the session primary) is closed and unregistered.
    ///
    /// The application does **not** render new windows: the render pass
    /// right after handles them via the no-`RenderState` rule; only the
    /// `LayoutUpdate` is emitted here. Returns whether the send to the named
    /// connection failed. A vanished connection drops the effect.
    fn apply_layout(
        &mut self,
        client: u64,
        focused: CoreViewId,
        windows: Vec<LayoutWindow>,
    ) -> bool {
        let id = client as ConnId;
        let Self {
            runtime, sessions, ..
        } = &mut *self;

        // The set this connection showed *before* this layout, captured against
        // the old cache before it is overwritten (the visibility diff's `from`).
        let previously_visible: HashSet<CoreViewId> = match sessions.get(&id) {
            Some(session) => visible_cores(&session.conn).into_iter().collect(),
            None => return false,
        };
        let now_visible: HashSet<CoreViewId> = windows.iter().map(|window| window.view).collect();

        let gone = {
            let Some(session) = sessions.get_mut(&id) else {
                return false;
            };
            let conn = &mut session.conn;
            for window in &windows {
                if conn.wire_for(window.view).is_none() {
                    conn.register_view(window.view);
                }
            }
            if let Some(wire) = conn.wire_for(focused) {
                conn.focused = Some(wire);
            }
            conn.layout = Some(
                windows
                    .iter()
                    .map(|window| (window.view, window.fx, window.fy, window.fw, window.fh))
                    .collect(),
            );
            let cells = compute_cells(
                conn,
                conn.width,
                conn.height,
                windows
                    .iter()
                    .map(|window| (window.view, window.fx, window.fy, window.fw, window.fh)),
            );
            show_viewports(runtime, conn);
            match conn.focused {
                Some(focused_wire) => session
                    .transport
                    .send(FromServer::Notification(ServerNotification::LayoutUpdate(
                        Layout {
                            windows: cells,
                            focused: focused_wire,
                        },
                    )))
                    .is_err(),
                None => false,
            }
        };

        // The primary view went with its buffer: whoever showed it now shows
        // what took its place, which is what a later mirror should join.
        if let Some(primary) = self.primary_view
            && previously_visible.contains(&primary)
            && self
                .runtime
                .lua()
                .app_data_ref::<Editor>()
                .is_some_and(|editor| editor.view(primary).is_none())
        {
            self.primary_view = Some(focused);
        }

        // Close views that dropped out of this connection's visible set.
        // After the cache above, which is what says who shows what.
        let candidates = previously_visible
            .into_iter()
            .filter(|core| !now_visible.contains(core));
        self.close_unshown(candidates);
        gone
    }

    /// Close what is left of the split session `id` just attached or detached
    /// out of. Its own view stays, for a detach to go back to.
    fn close_left_split(&mut self, id: ConnId) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        let conn = &mut session.conn;
        let mut left = std::mem::take(&mut conn.left);
        if left.is_empty() {
            return;
        }
        let own = conn.own_view.and_then(|own| conn.views.get(&own));
        left.retain(|core| Some(core) != own);
        self.close_unshown(left);
    }

    /// Close those of `candidates` that are shown by no connection, sparing the
    /// session primary (the teardown rule, shared via [`views_to_close`]).
    fn close_unshown(&mut self, candidates: impl IntoIterator<Item = CoreViewId>) {
        let Self {
            runtime,
            sessions,
            primary_view,
            ..
        } = &mut *self;
        let spared: HashSet<CoreViewId> = sessions
            .values()
            .flat_map(|session| visible_cores(&session.conn))
            .collect();
        let to_close: HashSet<CoreViewId> = views_to_close(candidates, &spared, *primary_view)
            .into_iter()
            .collect();
        if !to_close.is_empty() {
            // Another session may have one of them registered without showing it.
            for session in sessions.values_mut() {
                unregister_views(runtime, &mut session.conn, &to_close);
            }
            let mut snapshots = HashMap::new();
            if let Some(mut editor) = runtime.lua().app_data_mut::<Editor>() {
                for &core in &to_close {
                    capture_snapshot(&editor, core, &mut snapshots);
                    // A buffer close (`kill-buffer`, `workspace-close`) closes
                    // its views before the diff runs, so a view that is already
                    // gone is the expected outcome.
                    match editor.close_view(core) {
                        Ok(()) | Err(iota_core::error::Error::ViewNotFound) => {}
                        Err(err) => {
                            log::warn!("closing an orphaned window's view failed: {err}");
                        }
                    }
                }
            }
            forget_view_state(runtime, &to_close, snapshots);
        }
    }

    /// Remove session `id` and tear down the core views it opened. Closes
    /// every view the departing connection registered **except** (a) the session
    /// primary — the durable seat a reconnecting mirror resumes — and (b) any
    /// view another live session still references. A no-op for an unknown id (a
    /// session already removed by its `quit` flow, then reported disconnected).
    ///
    /// `client-detach` fires before anything is torn down.
    ///
    /// Any server request this connection still owes an answer to is
    /// resolved with `nil` first, so a command parked on a prompt/clipboard read
    /// resumes rather than waiting forever on a vanished client.
    ///
    /// Slow-client *eviction* routes here too: a peer whose outbound queue
    /// overflowed is torn down by this same path, distinguished only by the
    /// warning it logs.
    ///
    /// Re-entry for a session already being removed is a no-op: its detach
    /// handlers may send to it, fail, and ask for its removal again.
    fn remove_session(&mut self, id: ConnId) {
        if !self.detaching.insert(id) {
            return;
        }
        self.teardown_session(id);
        self.detaching.remove(&id);
    }

    fn teardown_session(&mut self, id: ConnId) {
        if self.sessions.contains_key(&id) {
            self.fire_client_detach(id);
        }
        let owed: Vec<RequestId> = self
            .pending_requests
            .iter()
            .filter(|&(_, &(conn_id, _))| conn_id == id)
            .map(|(&request_id, _)| request_id)
            .collect();
        for request_id in owed {
            if let Some((_, Some(command))) = self.pending_requests.remove(&request_id) {
                self.dispatcher.resolve(command, None);
            }
        }
        let Some(mut session) = self.sessions.remove(&id) else {
            return;
        };
        for (_, place) in session.conn.places.drain() {
            release_place(&self.runtime, place);
        }
        self.note_attached();
        if session.transport.evicted() {
            // This connection was dropped for not draining its socket, not
            // by the user leaving. Log it, since from the client's side it
            // looks like the server vanished.
            log::warn!(
                "evicted client {id}: it stopped reading and its outbound queue overflowed \
                 (docs/protocol.org); reconnecting resyncs from scratch"
            );
        }
        let spared: HashSet<CoreViewId> = self
            .sessions
            .values()
            .flat_map(|session| session.conn.views.values().copied())
            .collect();
        let to_close = views_to_close(
            session.conn.views.values().copied(),
            &spared,
            self.primary_view,
        );
        if to_close.is_empty() {
            return;
        }
        let mut snapshots = HashMap::new();
        {
            let Some(mut editor) = self.runtime.lua().app_data_mut::<Editor>() else {
                return;
            };
            for &core in &to_close {
                capture_snapshot(&editor, core, &mut snapshots);
                match editor.close_view(core) {
                    Ok(()) | Err(iota_core::error::Error::ViewNotFound) => {}
                    Err(err) => {
                        log::warn!("closing a departed session's view failed: {err}");
                    }
                }
            }
        }
        forget_view_state(&self.runtime, &to_close, snapshots);
        InputRouter::forget_client(self.runtime.lua(), id);
    }

    /// Fire `client-detach` `{ client }` for session `id`, before any
    /// of its teardown so the handlers can still see its views. Half the ways
    /// a session ends (a `Goodbye`, a hangup) never run a Lua command, so this
    /// is where their session state can be saved.
    ///
    /// Runs as an ownerless dispatched coroutine rather than a bare hook call
    /// so a handler may park: the `iota.fs.*` shims reject a context that
    /// cannot. A write it stages is spawned by the dispatch itself, and is
    /// added to the in-flight set that the shutdown drain waits on. What
    /// the segment queues is drained here with no owner, so nothing carries
    /// into the next segment's owner. The full `after_segment` tail must not run
    /// here: `remove_session` is reached from inside other segments' drains (a
    /// failed send to a non-owner), whose own prompts and keys may still be
    /// queued. Those are set aside meanwhile. A detach handler cannot prompt,
    /// use the clipboard, inject keys, cancel or ask for a shutdown: a prompt or
    /// a clipboard read is answered with `nil`, and the rest is dropped with a
    /// warning.
    fn fire_client_detach(&mut self, id: ConnId) {
        let requests = self
            .runtime
            .lua()
            .app_data_ref::<ClientRequests>()
            .map(|queue| queue.drain());
        let keys = InputRouter::swap_injection(self.runtime.lua(), Default::default());
        {
            let Self {
                runtime,
                dispatcher,
                ..
            } = &mut *self;
            if let Err(err) = dispatch_client_detach(runtime.lua(), dispatcher, id) {
                log::warn!("client-detach hook failed: {err}");
            }
            dispatcher.drain_spawns(runtime.lua());
            // Ownerless: a handler that parked has no owner to record.
            let _ = dispatcher.take_newly_demoted();
        }
        let (outcome, _) = self.emit_ui_effects(None);
        if outcome.shutdown || outcome.quit || outcome.cancel_pending {
            log::warn!("a client-detach handler asked for a shutdown, quit or cancel; ignored");
        }
        if self.relay_client_requests(None) {
            log::warn!("a client-detach handler prompted or used the clipboard; nobody is there");
        }
        if !InputRouter::swap_injection(self.runtime.lua(), keys).is_empty() {
            log::warn!("a client-detach handler injected keys; ignored");
        }
        if let Some(requests) = requests
            && let Some(queue) = self.runtime.lua().app_data_ref::<ClientRequests>()
        {
            queue.restore(requests);
        }
    }

    /// Make good what an event did to a window outside a Lua segment. A handler
    /// of `client-detach` or `diagnostics-updated`, or the C-g sweep, may close a
    /// buffer that a window shows, or give the window another view. The layout
    /// that says so is then still queued, or was sent with no render to follow,
    /// and the client could do nothing with its keys meanwhile. Returns whether
    /// what ran asked the server to stop.
    fn finish_event(&mut self) -> bool {
        let settled = {
            let editor = self.runtime.lua().app_data_ref::<Editor>();
            let is_open = |core| editor.as_ref().is_some_and(|e| e.view(core).is_some());
            self.sessions.values().all(|session| {
                let conn = &session.conn;
                visible_views(conn)
                    .into_iter()
                    .all(|(wire, core)| conn.last_render.contains_key(&wire) && is_open(core))
            })
        };
        if settled {
            return false;
        }
        {
            let Self {
                runtime,
                dispatcher,
                input,
                ..
            } = &mut *self;
            if let Err(err) = input.fire_pending_hooks(runtime.lua(), dispatcher, 0) {
                ui::report_error(runtime.lua(), "a state hook", &err);
            }
        }
        if self.after_segment(None).shutdown {
            return true;
        }
        self.broadcast_to_observers(None, None);
        false
    }

    /// Have `primary_view` name a view that is open, for a client that is about
    /// to mirror it. The one it named may have been closed with its buffer while
    /// no window showed it; what the client connected longest looks at takes its
    /// place.
    fn renew_primary(&mut self) {
        let Some(editor) = self.runtime.lua().app_data_ref::<Editor>() else {
            return;
        };
        let is_open = |core: &CoreViewId| editor.view(*core).is_some();
        if self.primary_view.as_ref().is_none_or(is_open) {
            return;
        }
        self.primary_view = self
            .sessions
            .iter()
            .filter_map(|(&id, session)| Some((id, session.conn.focused_core()?.1)))
            .filter(|(_, core)| is_open(core))
            .min_by_key(|&(id, _)| id)
            .map(|(_, core)| core);
    }

    /// Notify every session the server is stopping (`shutdown`).
    fn shutdown_all(&self) {
        for session in self.sessions.values() {
            let _ = session
                .transport
                .send(FromServer::Notification(ServerNotification::Shutdown));
        }
    }
}

/// The views from `candidates` that must be closed now, sparing (a) the session
/// `primary` (the durable seat) and (b) any view in `spared` (one that another
/// live connection still references or shows). Deduplicated, since a core may
/// reach the candidate set under several wire ids (a mirror is a second
/// registration). Shared by the disconnect teardown (candidates = the
/// departing connection's registered views, spared = every other connection's
/// registered views) and the visibility diff (candidates = the
/// views this connection stopped showing, spared = every connection's current
/// visible set).
fn views_to_close(
    candidates: impl IntoIterator<Item = CoreViewId>,
    spared: &HashSet<CoreViewId>,
    primary: Option<CoreViewId>,
) -> Vec<CoreViewId> {
    let mut seen = HashSet::new();
    let mut to_close = Vec::new();
    for core in candidates {
        if Some(core) == primary || spared.contains(&core) {
            continue;
        }
        if seen.insert(core) {
            to_close.push(core);
        }
    }
    to_close
}

/// Dispatch `iota.hook.run("client-detach", { client })` as one coroutine.
fn dispatch_client_detach(
    lua: &mlua::Lua,
    dispatcher: &mut Dispatcher,
    client: ConnId,
) -> mlua::Result<()> {
    let payload = lua.create_table()?;
    payload.set("client", client)?;
    let run = lua
        .load(r#"iota.hook.run("client-detach", ...)"#)
        .set_name("=client-detach")
        .into_function()?;
    dispatcher.dispatch_function(lua, run, mlua::Value::Table(payload))?;
    Ok(())
}

/// Read `core`'s resolved cursors and its buffer's path into `snapshots`. Must
/// run before `Editor::close_view`, which frees the marks the cursors resolve
/// through.
fn capture_snapshot(
    editor: &Editor,
    core: CoreViewId,
    snapshots: &mut HashMap<CoreViewId, ViewSnapshot>,
) {
    if let Some(snapshot) = ViewSnapshot::capture(editor, core) {
        snapshots.insert(core, snapshot);
    }
}

/// Release the per-view state kept outside the `Editor` for views the server
/// has just destroyed: the router's pending input, the background
/// search scan, the completion session (plus its bookkeeping) and the
/// generic panel store directly, everything else through the `view-closed`
/// hook, which fires last, carrying the view's entry in `snapshots`. Runs
/// after the `Editor` borrow drops, because every step except the router,
/// search and panel ones calls Lua.
fn forget_view_state<'a>(
    runtime: &LuaRuntime,
    closed: impl IntoIterator<Item = &'a CoreViewId>,
    mut snapshots: HashMap<CoreViewId, ViewSnapshot>,
) {
    for &core in closed {
        InputRouter::forget_view(runtime.lua(), core);
        search_jobs::forget_view(runtime.lua(), core);
        completion::forget_view(runtime.lua(), core);
        panel::forget_view(runtime.lua(), core);
        iota_lua::view::notify_view_closed_with(runtime.lua(), core, snapshots.remove(&core));
    }
}

/// The current version of the buffer a view shows (0 if the view or buffer is
/// gone). This is the observer-broadcast staleness signal.
fn view_buffer_version(runtime: &LuaRuntime, core: CoreViewId) -> u64 {
    let Some(editor) = runtime.lua().app_data_ref::<Editor>() else {
        return 0;
    };
    let Some(buffer_id) = editor.view(core).map(|view| view.buffer_id()) else {
        return 0;
    };
    editor
        .buffer(buffer_id)
        .map_or(0, |buffer| buffer.version())
}

/// One window of a connection's cached fractional layout: a core view and
/// its `(fx, fy, fw, fh)` rect in `0..1` of the drawable area.
type LayoutFrame = (CoreViewId, f64, f64, f64, f64);

/// Per-connection wire-id ↔ core-id translation and viewport state.
struct Connection {
    next_wire_view: u64,
    views: HashMap<WireViewId, CoreViewId>,
    focused: Option<WireViewId>,
    /// The view this connection's own `Hello` opened: where `DetachView`
    /// returns focus. `None` until then, and again once that view is closed.
    own_view: Option<WireViewId>,
    /// Height of the drawable area in lines (updated by `Resize`), at least 1.
    height: u64,
    /// Viewport width in columns (updated by `Resize`); the `LayoutUpdate`
    /// window's width.
    width: u64,
    /// The fractional split layout this connection last received, as
    /// `(view, fx, fy, fw, fh)` in `0..1`. `None` for a never-split connection,
    /// which has the implicit single window over the focused view (its visible
    /// set is then `{focused}`). Cached so a terminal `Resize` reflows by
    /// re-multiplying the fractions with no Lua round trip, and so the
    /// visibility diff knows what this connection was showing before a
    /// new layout arrived.
    layout: Option<Vec<LayoutFrame>>,
    /// The views of a split this client attached or detached out of, until
    /// those that nobody shows are closed.
    left: Vec<CoreViewId>,
    /// What was last rendered per view — the snapshot-vs-delta decision
    /// compares against it (DESIGN §6.3).
    last_render: HashMap<WireViewId, render::RenderState>,
    /// Where each window is scrolled to (docs/display.org), from its
    /// first render until its wire id goes ([`Connection::forget_view`]).
    places: HashMap<WireViewId, WindowPlace>,
    /// The view this client just scrolled and the line it scrolled to, until
    /// the other clients showing it are taken along.
    user_scroll: Option<(CoreViewId, u64)>,
    /// The version this connection negotiated at `Hello`: the minimum
    /// of both minors under the shared major. What a lower minor has no arm
    /// for is to be withheld against it, by
    /// [`ProtocolVersion::at_least`] — the client would fail to decode it,
    /// not skip it. `None` until the handshake completes, which is how the other
    /// requests know whether it has.
    negotiated: Option<ProtocolVersion>,
    /// This connection's high-water mark into the VM-wide style registry:
    /// `render_view` sends everything interned since this mark
    /// before the render that references it, so a fresh connection replays
    /// the whole backlog and an already-caught-up one gets only the delta.
    style_mark: u32,
}

impl Connection {
    fn new() -> Self {
        Self {
            next_wire_view: 0,
            views: HashMap::new(),
            focused: None,
            own_view: None,
            height: 24,
            width: 80,
            layout: None,
            left: Vec::new(),
            last_render: HashMap::new(),
            places: HashMap::new(),
            user_scroll: None,
            negotiated: None,
            style_mark: 0,
        }
    }

    fn register_view(&mut self, core: CoreViewId) -> WireViewId {
        let id = WireViewId(self.next_wire_view);
        self.next_wire_view += 1;
        self.views.insert(id, core);
        id
    }

    fn focused_core(&self) -> Option<(WireViewId, CoreViewId)> {
        let wire = self.focused?;
        self.views.get(&wire).map(|&core| (wire, core))
    }

    /// The wire id this connection registered for `core`, if any. A connection
    /// normally holds one wire id per core. When it mirrors the view it opened
    /// itself it holds two, and the later one is what it is looking at.
    fn wire_for(&self, core: CoreViewId) -> Option<WireViewId> {
        self.views
            .iter()
            .filter_map(|(&wire, &c)| (c == core).then_some(wire))
            .max()
    }

    /// The rows of text in the window showing `wire`: the smaller one's when a
    /// layout shows it twice, so that what is in sight there is in sight in
    /// both. A view the layout does not name has the whole area to itself.
    fn rows_of(&self, wire: WireViewId) -> u64 {
        let frames = self.layout.iter().flatten().copied();
        let cells = compute_cells(self, self.width, self.height, frames);
        let split = cells.len() >= 2;
        cells
            .iter()
            .filter(|window| window.view == wire)
            .map(|window| viewport_rows(window.height, split))
            .min()
            .unwrap_or(self.height)
    }

    /// Go back to showing the focused window alone.
    fn leave_split(&mut self) {
        let frames = self.layout.take().into_iter().flatten();
        self.left.extend(frames.map(|(core, ..)| core));
    }

    /// Drop a view's wire id and all that is kept by it.
    fn forget_view(&mut self, runtime: &LuaRuntime, wire: WireViewId) {
        self.views.remove(&wire);
        self.last_render.remove(&wire);
        if let Some(place) = self.places.remove(&wire) {
            release_place(runtime, place);
        }
    }
}

/// Free what `place` holds in its buffer, which may be closed by now.
fn release_place(runtime: &LuaRuntime, place: WindowPlace) {
    if let Some(mut editor) = runtime.lua().app_data_mut::<Editor>()
        && let Some(buffer) = editor.buffer_mut(place.buffer())
    {
        place.release(buffer);
    }
}

/// The core views this connection currently shows: its cached layout's
/// views, or — for a never-split connection — the single focused view.
fn visible_cores(conn: &Connection) -> Vec<CoreViewId> {
    match &conn.layout {
        Some(layout) => layout.iter().map(|&(core, ..)| core).collect(),
        None => conn
            .focused_core()
            .map(|(_, core)| core)
            .into_iter()
            .collect(),
    }
}

/// The `(wire, core)` windows this connection currently shows: its cached
/// layout resolved to wire ids, or the single focused window when never split.
fn visible_views(conn: &Connection) -> Vec<(WireViewId, CoreViewId)> {
    match &conn.layout {
        Some(layout) => layout
            .iter()
            .filter_map(|&(core, ..)| conn.wire_for(core).map(|wire| (wire, core)))
            .collect(),
        None => conn.focused_core().into_iter().collect(),
    }
}

enum Flow {
    Continue,
    Quit,
}

/// Which lifecycle verbs a command left on the effect queue. Status and
/// message effects are forwarded as notifications during the drain; these flags
/// are what the loop turns into flow control afterwards.
#[derive(Debug, Default, Clone, Copy)]
struct EffectOutcome {
    quit: bool,
    shutdown: bool,
    /// The segment asked for the global C-g sweep (docs/async-loop.org).
    /// Handled at the end of the tail, once ownership bookkeeping is current.
    cancel_pending: bool,
}

/// What the feed step decided a message needs next. The after-input step and
/// the observer broadcast run against the whole session map afterwards.
enum Routed {
    /// A request (Hello/AttachView) that replied and rendered itself.
    Handled { gone: bool },
    /// An input notification fed cleanly: run the after-input step.
    Input,
    /// The session leaves (a `Goodbye`, or a feed that hit a dead transport).
    Gone,
    /// A response to a server-initiated request.
    Response {
        request_id: RequestId,
        response: ClientResponse,
    },
}

/// The outcome of an after-input step: whether the acting session left (a send
/// failed or a `quit` verb) and whether the whole server should stop (`shutdown`).
#[derive(Debug, Default, Clone, Copy)]
struct AfterInput {
    gone: bool,
    shutdown: bool,
}

#[allow(clippy::too_many_arguments)]
fn handle_request(
    runtime: &LuaRuntime,
    conn: &mut Connection,
    transport: &ServerTransport,
    client: ConnId,
    id: RequestId,
    request: ClientRequest,
    shared_buffer: &mut BufferId,
    primary_view: &mut Option<CoreViewId>,
) -> Result<(), Disconnected> {
    match request {
        ClientRequest::Hello {
            client_name,
            version,
        } => {
            // A connection negotiates exactly once; a second `Hello`
            // would silently open another view, so reject it as a client bug.
            if conn.negotiated.is_some() {
                return transport.send(reject("already connected", id));
            }
            if !PROTOCOL_VERSION.is_compatible_with(version) {
                return transport.send(FromServer::Response {
                    id,
                    result: Err(ProtocolError::IncompatibleVersion {
                        server: PROTOCOL_VERSION,
                        client: version,
                    }),
                });
            }
            log::info!("client {client_name:?} connected (protocol {version:?})");

            // Each client opens its *own* view onto the *shared* scratch
            // buffer.
            let opened = match runtime.lua().app_data_mut::<Editor>() {
                Some(mut editor) => {
                    // Somebody may have closed it.
                    if editor.buffer(*shared_buffer).is_none() {
                        *shared_buffer = editor.create_buffer_from_text("");
                    }
                    editor.open_view(*shared_buffer)
                }
                None => {
                    log::error!("editor not initialized");
                    return transport.send(reject("editor not initialized", id));
                }
            };
            let core_view = match opened {
                Ok(view) => view,
                Err(err) => {
                    log::error!("failed to open initial view: {err}");
                    return transport.send(reject("failed to open view", id));
                }
            };
            // The first view opened is the session's primary, the one a later
            // client mirrors.
            primary_view.get_or_insert(core_view);
            let wire_view = conn.register_view(core_view);
            conn.focused = Some(wire_view);
            conn.own_view = Some(wire_view);
            iota_lua::view::seed_windows(runtime.lua(), client, core_view);
            show_viewport(runtime, conn, wire_view, core_view);

            // Agree to the lower minor under the shared major, the
            // version the server actually speaks to this client — and keep
            // it for the notifications a later minor adds.
            // The minimum is the server's own minor for as long as that is 0,
            // which is all the lint sees.
            #[allow(clippy::unnecessary_min_or_max)]
            let minor = PROTOCOL_VERSION.minor.min(version.minor);
            let version = ProtocolVersion::new(PROTOCOL_VERSION.major, minor);
            conn.negotiated = Some(version);
            transport.send(FromServer::Response {
                id,
                result: Ok(ServerResponse::Hello(HelloResult {
                    server_name: "iota".to_owned(),
                    version,
                })),
            })?;
            transport.send(FromServer::Notification(ServerNotification::StyleTable(
                render::default_style_table(),
            )))?;
            // A one-window layout precedes the initial snapshot so the
            // client caches its geometry before the first content arrives.
            if let Some(layout) = layout_notification(conn) {
                transport.send(FromServer::Notification(layout))?;
            }
            render_focused(runtime, conn, transport)
        }
        // Mirror the session's primary view (DESIGN §3.2): the client's
        // focused window re-points to the shared primary view, so it sees the
        // same cursors and scroll as the client that owns it.
        ClientRequest::AttachView => {
            // Mirroring needs a negotiated connection; before `Hello`
            // no version was agreed.
            if conn.negotiated.is_none() {
                return transport.send(reject("hello required before attach", id));
            }
            let Some(core_view) = *primary_view else {
                return transport.send(reject("no view to mirror yet", id));
            };
            // Attaching again takes the place of the last time.
            let mirrors = conn.views.iter();
            let replaced: Vec<WireViewId> = mirrors
                .filter(|&(&wire, &core)| core == core_view && Some(wire) != conn.own_view)
                .map(|(&wire, _)| wire)
                .collect();
            for wire in replaced {
                conn.forget_view(runtime, wire);
            }
            let wire_view = conn.register_view(core_view);
            conn.focused = Some(wire_view);
            conn.leave_split();
            iota_lua::view::seed_windows(runtime.lua(), client, core_view);
            show_viewport(runtime, conn, wire_view, core_view);
            transport.send(FromServer::Response {
                id,
                result: Ok(ServerResponse::AttachView { view: wire_view }),
            })?;
            // Focus moved to the mirrored view, so the layout's window
            // now names it. Re-emit the layout before the render.
            if let Some(layout) = layout_notification(conn) {
                transport.send(FromServer::Notification(layout))?;
            }
            render_focused(runtime, conn, transport)
        }
    }
}

/// The one-window `LayoutUpdate` for `conn`'s current focus: window 0
/// showing the focused view over the full drawable area from the last `Resize`.
/// `None` before the handshake gives the connection a focused view.
fn layout_notification(conn: &Connection) -> Option<ServerNotification> {
    let view = conn.focused?;
    Some(ServerNotification::LayoutUpdate(Layout {
        windows: vec![Window {
            id: WindowId(0),
            view,
            x: 0,
            y: 0,
            width: conn.width as u32,
            height: conn.height as u32,
        }],
        focused: view,
    }))
}

/// Map a fractional edge (`0..1`) to a cell column/row over an `extent`-cell
/// axis. Rounds then clamps so the `f64`→`u32` cast can neither truncate a
/// boundary nor wrap. Edge-stable by construction: a window's right edge
/// (`round((fx+fw)·W)`) and its neighbor's left edge (`round(fx'·W)`, where
/// `fx' == fx+fw`) round the *same* value, so rects tile with no gap or overlap,
/// and the last window's `fx+fw == 1.0` comes out equal to `extent`.
fn frac_to_cell(frac: f64, extent: u64) -> u32 {
    let extent = extent as f64;
    (frac * extent).round().clamp(0.0, extent) as u32
}

/// The viewport (text) rows a window `height` cells tall gives its view:
/// in a real split (two or more emitted windows) one row is the window's status
/// bar, but a one-window layout draws no status row at all (vim `laststatus=1`,
/// the rule the TUI paints by). A collapsed split must therefore
/// get its full height back, or its last text row is never rendered. At least
/// one row, so a degenerate window still renders a line.
fn viewport_rows(window_height: u32, split: bool) -> u64 {
    let rows = if split {
        window_height.saturating_sub(1)
    } else {
        window_height
    };
    u64::from(rows.max(1))
}

/// Multiply a connection's fractional windows by its `width`×`height` cell area
/// into concrete [`Window`] rects. A window whose core has no wire id is
/// skipped (it was dropped between caching and this call).
fn compute_cells(
    conn: &Connection,
    width: u64,
    height: u64,
    frames: impl Iterator<Item = LayoutFrame>,
) -> Vec<Window> {
    let mut cells = Vec::new();
    for (index, (core, fx, fy, fw, fh)) in frames.enumerate() {
        let Some(wire) = conn.wire_for(core) else {
            continue;
        };
        let x = frac_to_cell(fx, width);
        let y = frac_to_cell(fy, height);
        cells.push(Window {
            id: WindowId(index as u64),
            view: wire,
            x,
            y,
            width: frac_to_cell(fx + fw, width).saturating_sub(x),
            height: frac_to_cell(fy + fh, height).saturating_sub(y),
        });
    }
    cells
}

/// Reflow a split connection's cached fractions to the current cell size:
/// re-multiply and re-emit `LayoutUpdate`. Visibility does not change on a
/// resize, so no diff runs. A never-split connection (`layout` is `None`) is
/// handled by [`layout_notification`] instead.
fn reflow(conn: &Connection, transport: &ServerTransport) -> Result<(), Disconnected> {
    let Some(layout) = conn.layout.clone() else {
        return Ok(());
    };
    let cells = compute_cells(conn, conn.width, conn.height, layout.into_iter());
    let Some(focused) = conn.focused else {
        return Ok(());
    };
    transport.send(FromServer::Notification(ServerNotification::LayoutUpdate(
        Layout {
            windows: cells,
            focused,
        },
    )))
}

/// Send `conn` the layout it has. A split connection reflows with no Lua round
/// trip, a never-split one gets its one-window layout again.
/// Either precedes the after-input render, which stays the sync point.
fn announce_layout(conn: &Connection, transport: &ServerTransport) -> Result<(), Disconnected> {
    if conn.layout.is_some() {
        return reflow(conn, transport);
    }
    match layout_notification(conn) {
        Some(layout) => transport.send(FromServer::Notification(layout)),
        None => Ok(()),
    }
}

/// Drop `cores` from `conn`'s wire-id maps after their views were closed:
/// remove every wire id registered for each, and clear `own_view` if it named
/// one. A later `DetachView` with no `own_view` then stays where it is
/// (documented in [`handle_notification`]).
fn unregister_views(runtime: &LuaRuntime, conn: &mut Connection, cores: &HashSet<CoreViewId>) {
    let stale: Vec<WireViewId> = conn
        .views
        .iter()
        .filter_map(|(&wire, core)| cores.contains(core).then_some(wire))
        .collect();
    for wire in stale {
        conn.forget_view(runtime, wire);
        if conn.own_view == Some(wire) {
            conn.own_view = None;
        }
    }
}

/// Parse a Lua cursor-shape name to its protocol enum; `None` for an
/// unknown name, which the caller warns about and skips.
fn parse_cursor_shape(shape: &str) -> Option<CursorShape> {
    match shape {
        "block" => Some(CursorShape::Block),
        "bar" => Some(CursorShape::Bar),
        "underline" => Some(CursorShape::Underline),
        _ => None,
    }
}

fn reject(message: &str, id: RequestId) -> FromServer {
    FromServer::Response {
        id,
        result: Err(ProtocolError::BadRequest(message.to_owned())),
    }
}

fn handle_notification(
    runtime: &LuaRuntime,
    dispatcher: &mut Dispatcher,
    input: &mut InputRouter,
    client: ConnId,
    conn: &mut Connection,
    transport: &ServerTransport,
    notification: ClientNotification,
) -> Result<Flow, Disconnected> {
    let Some((_, core_view)) = conn.focused_core() else {
        // No focused view yet (client misbehaved): nothing to do.
        return Ok(Flow::Continue);
    };
    show_viewports(runtime, conn);

    match notification {
        ClientNotification::Key(key) => {
            if let Some(token) = key_token(&key) {
                let text = printable_text(&key);
                if let Err(err) = input.feed_key(
                    runtime.lua(),
                    dispatcher,
                    client,
                    core_view,
                    &token,
                    text.as_deref(),
                ) {
                    ui::report_error(runtime.lua(), "a key binding", &err);
                }
            }
        }
        ClientNotification::TextInput { text } => {
            if let Err(err) = input.feed_text(runtime.lua(), dispatcher, client, core_view, &text) {
                ui::report_error(runtime.lua(), "text input", &err);
            }
        }
        ClientNotification::Resize { width, height } => {
            conn.height = u64::from(height).max(1);
            conn.width = u64::from(width).max(1);
            announce_layout(conn, transport)?;
            show_viewports(runtime, conn);
        }
        ClientNotification::ViewportMoved {
            view,
            serial,
            version,
            placement,
            first_line,
            line_count,
            by_user,
        } => {
            let moved = ViewportMoved {
                serial,
                version,
                placement,
                first_line,
                line_count,
                by_user,
            };
            if let Some(&core) = conn.views.get(&view) {
                take_report(runtime, conn, view, core, &moved);
                show_viewport(runtime, conn, view, core);
            }
        }
        // An unmodified left press is the only panel click with a meaning; the
        // rest, like a click on a panel that has since changed, is answered by
        // the after-input render alone. The command runs on the view the panel
        // belongs to, which need not be the focused one.
        ClientNotification::PanelClick {
            view,
            serial,
            row,
            col,
            kind: MouseKind::Press(MouseButton::Left),
            modifiers: Modifiers::NONE,
        } => {
            if let Some(&clicked_core_view) = conn.views.get(&view)
                && let Some(target) =
                    panel::click_target(runtime.lua(), clicked_core_view, serial, row)
            {
                execute_command(
                    runtime,
                    dispatcher,
                    input,
                    client,
                    clicked_core_view,
                    transport,
                    "panel-click",
                    &[target.producer, target.row.to_string(), col.to_string()],
                )?;
            }
        }
        ClientNotification::PanelClick { .. } => {}
        ClientNotification::ExecuteCommand { command, args } => {
            execute_command(
                runtime, dispatcher, input, client, core_view, transport, &command, &args,
            )?;
        }
        // Re-point focus to this connection's own view (the one its
        // `Hello` opened) and drop every other wire id: the mirror's, and those
        // of a split around it. No reply: the after-input render
        // on this path re-syncs the own view — a full snapshot if the buffer
        // changed underneath, else (like any no-op input) a cursor-only delta
        // that also re-announces the own view as focused. Without an own view to
        // go back to (it was closed, or went with its buffer while this client
        // looked elsewhere) the focus stays. The client flips its own without
        // asking, so it is told the layout in every case.
        ClientNotification::DetachView => {
            let is_open = |core| {
                let editor = runtime.lua().app_data_ref::<Editor>();
                editor.is_some_and(|editor| editor.view(core).is_some())
            };
            if let Some(own) = conn.own_view
                && let Some(&own_core) = conn.views.get(&own)
                && conn.focused != Some(own)
                && is_open(own_core)
            {
                conn.leave_split();
                let others: Vec<WireViewId> = conn
                    .views
                    .keys()
                    .copied()
                    .filter(|&wire| wire != own)
                    .collect();
                for wire in others {
                    conn.forget_view(runtime, wire);
                }
                conn.focused = Some(own);
                iota_lua::view::seed_windows(runtime.lua(), client, own_core);
            }
            announce_layout(conn, transport)?;
        }
        ClientNotification::Goodbye => return Ok(Flow::Quit),
        // Only left-press is meaningful (clients send nothing else); route it
        // through the ordinary command path as `mouse-click`
        // so it gets a fresh coroutine, an undo boundary, and the standard
        // after-input render like any other command. The acting view is the
        // *clicked* one, named by the event's own `view` field. It is not the
        // `core_view` resolved above, which is this connection's focus and
        // may be a different window in a split. An unresolvable view (a wire
        // id this connection never registered) is ignored, not an error: a
        // click can race a layout change that already dropped the window.
        ClientNotification::Mouse(mouse) => {
            if let MouseKind::Press(MouseButton::Left) = mouse.kind
                && let Some(&clicked_core_view) = conn.views.get(&mouse.view)
            {
                execute_command(
                    runtime,
                    dispatcher,
                    input,
                    client,
                    clicked_core_view,
                    transport,
                    "mouse-click",
                    &[mouse.line.to_string(), mouse.col.to_string()],
                )?;
            }
        }
    }
    Ok(Flow::Continue)
}

/// Run a named command through the Lua command registry. Lifecycle verbs
/// (`quit`/`shutdown`) are not special-cased here: they are ordinary
/// commands that enqueue effects the loop turns into flow control.
// The extra argument is the acting client, which is threaded through the feed
// path.
#[allow(clippy::too_many_arguments)]
fn execute_command(
    runtime: &LuaRuntime,
    dispatcher: &mut Dispatcher,
    input: &mut InputRouter,
    client: ConnId,
    core_view: CoreViewId,
    transport: &ServerTransport,
    command: &str,
    args: &[String],
) -> Result<(), Disconnected> {
    match input.feed_command(runtime.lua(), dispatcher, client, core_view, command, args) {
        Ok(true) => {}
        Ok(false) => {
            transport.send(FromServer::Notification(ServerNotification::MessageArea {
                text: format!("unknown command: {command}"),
            }))?;
        }
        Err(err) => ui::report_error(runtime.lua(), &format!("command {command:?}"), &err),
    }
    Ok(())
}

/// The place of the window that shows `core` as `wire`. A window begins at the
/// line the view was last seen at, so a mirror opens where the window it joins
/// is, or as near to it as shows the caret.
fn place_of<'a>(
    places: &'a mut HashMap<WireViewId, WindowPlace>,
    editor: &mut Editor,
    wire: WireViewId,
    core: CoreViewId,
) -> Option<&'a mut WindowPlace> {
    use std::collections::hash_map::Entry;
    match places.entry(wire) {
        Entry::Occupied(entry) => Some(entry.into_mut()),
        Entry::Vacant(entry) => {
            let (view, buffer) = editor.view_and_buffer_mut(core)?;
            let id = view.buffer_id();
            let top = view.scroll_top(buffer);
            let caret = view.primary().head_offset(buffer).unwrap_or(0);
            let asked = view.scroll_requests_taken();
            // A client waits for its render, so a place that cannot be made
            // where it should be is made at the start of the text, which every
            // buffer has. The render then takes it to the caret.
            let place = WindowPlace::new(core, id, buffer, top, caret, asked)
                .or_else(|err| {
                    log::error!("cannot place a window at byte {top}: {err}");
                    WindowPlace::new(core, id, buffer, 0, 0, asked)
                })
                .ok()?;
            Some(entry.insert(place))
        }
    }
}

/// Take in what `conn` reports of its window `wire` on `core`. Its other
/// windows on the view go along with a user's scroll at once; those of other
/// clients do before they are next rendered ([`Connection::user_scroll`]).
fn take_report(
    runtime: &LuaRuntime,
    conn: &mut Connection,
    wire: WireViewId,
    core: CoreViewId,
    moved: &ViewportMoved,
) {
    let Some(mut editor) = runtime.lua().app_data_mut::<Editor>() else {
        return;
    };
    let Some(place) = place_of(&mut conn.places, &mut editor, wire, core) else {
        return;
    };
    let Some(buffer) = editor.buffer_mut(place.buffer()) else {
        return;
    };
    if let Reported::UserScroll(line) = place.reported(buffer, moved) {
        conn.user_scroll = Some((core, line));
        jump_windows(&mut editor, conn, core, line, Some(wire));
    }
}

/// Scroll every window of `conn` on `core` but `except` to `line`, because
/// another one was. None of them carries out what a command asked for before.
fn jump_windows(
    editor: &mut Editor,
    conn: &mut Connection,
    core: CoreViewId,
    line: u64,
    except: Option<WireViewId>,
) {
    let Some((view, buffer)) = editor.view_and_buffer_mut(core) else {
        return;
    };
    let request = view.scroll_request(buffer);
    view.take_scroll_request();
    for (wire, place) in &mut conn.places {
        if conn.views.get(wire) != Some(&core) {
            continue;
        }
        place.scrolled_since(request);
        if Some(*wire) != except {
            place.jump(buffer, line);
        }
    }
}

/// Have `view:viewport()` answer for `conn`, the client whose input is about to
/// run or has just moved or sized its windows (docs/display.org).
fn show_viewports(runtime: &LuaRuntime, conn: &Connection) {
    for (wire, core) in visible_views(conn) {
        show_viewport(runtime, conn, wire, core);
    }
}

/// [`show_viewports`] for one window.
fn show_viewport(runtime: &LuaRuntime, conn: &Connection, wire: WireViewId, core: CoreViewId) {
    let Some(buffer_id) = view_buffer(runtime, core) else {
        return;
    };
    // This can run the user's Lua, so it comes before the editor is borrowed.
    let wraps = iota_lua::display::hints(runtime.lua(), buffer_id).wrap;
    let rows = conn.rows_of(wire);
    if let Some(mut editor) = runtime.lua().app_data_mut::<Editor>()
        && let Some((view, buffer)) = editor.view_and_buffer_mut(core)
    {
        let place = conn.places.get(&wire);
        let (top, lines) = match place {
            Some(place) => place.visible(buffer, rows, wraps),
            None => (view.scroll_top(buffer), rows),
        };
        let follows = place.is_none_or(WindowPlace::following);
        view.set_visible(buffer, top, lines as usize, follows);
    }
}

fn render_focused(
    runtime: &LuaRuntime,
    conn: &mut Connection,
    transport: &ServerTransport,
) -> Result<(), Disconnected> {
    let Some((wire_view, core_view)) = conn.focused_core() else {
        return Ok(());
    };
    render_view(runtime, conn, transport, wire_view, core_view)
}

/// Render one `(wire, core)` window of `conn` against what was last sent for it
/// (snapshot vs delta, DESIGN §6.3), updating that view's `last_render`. The
/// per-window generalization of the focused render: `render_focused`
/// picks the focused pair, the visible-set passes render the rest.
///
/// This is the sole chokepoint that sends a `ViewSnapshot`/`ViewDelta` to a
/// connection: every render path — Hello, split registration, attach,
/// resize/resync, and the ordinary after-input render — goes through here,
/// so the buffer-identity diff below runs exactly once per render message
/// rather than being duplicated at each call site.
fn render_view(
    runtime: &LuaRuntime,
    conn: &mut Connection,
    transport: &ServerTransport,
    wire_view: WireViewId,
    core_view: CoreViewId,
) -> Result<(), Disconnected> {
    let previous = conn.last_render.get(&wire_view).cloned();
    let rows = conn.rows_of(wire_view);
    let place = runtime
        .lua()
        .app_data_mut::<Editor>()
        .and_then(|mut editor| place_of(&mut conn.places, &mut editor, wire_view, core_view));
    let rendered = place.and_then(|place| {
        render::render(
            runtime.lua(),
            core_view,
            wire_view,
            previous.clone(),
            place,
            rows,
        )
    });
    let Some((message, state)) = rendered else {
        return Ok(());
    };
    let prev_panel_epoch = previous.as_ref().map_or(0, |last| last.panel_epoch);
    let panel_epoch = state.panel_epoch;

    // A view's buffer identity rides ahead of its render message. An absent
    // map entry (never rendered for this connection) and a present one that
    // says something else both count as "changed" — a fresh `Hello`, reattach,
    // or a mid-session `:e` all clear or mutate the entry, so this one
    // comparison covers every case without the emit needing to be duplicated
    // at each render call site.
    if !previous.is_some_and(|last| last.has_same_info(&state)) {
        transport.send(FromServer::Notification(ServerNotification::ViewInfo(
            ViewInfo {
                view: wire_view,
                path: state.path.clone(),
                name: state.name.clone(),
                hints: render::view_hints(state.hints),
            },
        )))?;
    }
    conn.last_render.insert(wire_view, state);
    // Any styles interned since this connection last looked must reach it
    // before the spans that reference them (docs/treesitter.org).
    // A fresh connection replays the whole backlog here.
    let (new_styles, mark) = iota_lua::highlight::styles_since(runtime.lua(), conn.style_mark);
    conn.style_mark = mark;
    if !new_styles.is_empty() {
        transport.send(FromServer::Notification(ServerNotification::StyleTable(
            render::style_updates(new_styles),
        )))?;
    }
    // A changed panel epoch re-emits the view's panel (or its close)
    // ahead of the render message, so a lockstep client picks up both in one
    // tick.
    if panel_epoch != prev_panel_epoch {
        transport.send(FromServer::Notification(
            match render::panel(runtime.lua(), core_view, wire_view) {
                Some(panel) => ServerNotification::PanelUpdate(panel),
                None => ServerNotification::PanelClose { view: wire_view },
            },
        ))?;
    }
    transport.send(FromServer::Notification(match message {
        render::Render::Snapshot(snapshot) => ServerNotification::ViewSnapshot(snapshot),
        render::Render::Delta(delta) => ServerNotification::ViewDelta(delta),
    }))
}

/// Render every visible window of `conn`, focused first: the focused view
/// is always re-rendered — it is the client's sync point, even a cursor-only
/// delta — then each other visible window the gate ([`needs_resync`]) reports
/// stale. `acting_core` is the view the input drove (the focused view on the
/// acting path; `None` on the timeout path, which has no actor).
fn render_connection(
    runtime: &LuaRuntime,
    conn: &mut Connection,
    transport: &ServerTransport,
    acting_core: Option<CoreViewId>,
) -> Result<(), Disconnected> {
    render_focused(runtime, conn, transport)?;
    stats::first_render();
    let focused = conn.focused;
    for (wire, core) in visible_views(conn) {
        // The focused view rendered above; do not double-render it.
        if Some(wire) == focused {
            continue;
        }
        if needs_resync(conn, runtime, wire, core, acting_core) {
            render_view(runtime, conn, transport, wire, core)?;
        }
    }
    Ok(())
}

/// Whether a non-focused visible window needs re-rendering, the pre-filter that
/// keeps an unchanged window from emitting a spurious empty delta. It fires
/// when the window: mirrors the acting view (a shared caret/scroll moved with
/// no version bump); was never rendered or its buffer advanced (the acting
/// delta drained the damage so this re-syncs with a snapshot); was restyled
/// without an edit; is called or laid out differently; was scrolled, here or in
/// another window on the view or by a command, or owes its client the
/// acknowledgment of a report; or its height changed (a split or a resize).
/// The snapshot-vs-delta decision itself stays inside `render`.
fn needs_resync(
    conn: &Connection,
    runtime: &LuaRuntime,
    wire: WireViewId,
    core: CoreViewId,
    acting_core: Option<CoreViewId>,
) -> bool {
    if acting_core == Some(core) {
        return true;
    }
    let last = conn.last_render.get(&wire);
    if last.map(|state| state.version) != Some(view_buffer_version(runtime, core)) {
        return true;
    }
    // A panel change bumps no buffer version; without this a mirror showing
    // the session's view as a non-focused window would never learn of it.
    if last.map_or(0, |state| state.panel_epoch) != panel::epoch(runtime.lua(), core) {
        return true;
    }
    // Neither does a restyle: a language attached, a tree that replaced the
    // approximate one this window drew from, or the buffer's decorations.
    if last.map(|state| state.syntax_epoch) != Some(view_syntax_epoch(runtime, core)) {
        return true;
    }
    if last.map(|state| state.decoration_epoch) != Some(view_decoration_epoch(runtime, core)) {
        return true;
    }
    if last.is_some_and(|state| view_info_changed(runtime, core, state)) {
        return true;
    }
    if awaits_scroll(runtime, conn, wire, core) {
        return true;
    }
    last.map(|state| (Some(state.place), state.rows))
        != Some((window_place(runtime, conn, wire), conn.rows_of(wire)))
}

/// Whether the window `wire` on `core` has yet to go where a command asked for.
fn awaits_scroll(
    runtime: &LuaRuntime,
    conn: &Connection,
    wire: WireViewId,
    core: CoreViewId,
) -> bool {
    let editor = runtime.lua().app_data_ref::<Editor>();
    let Some((editor, place)) = editor.as_ref().zip(conn.places.get(&wire)) else {
        return false;
    };
    let view = editor.view(core);
    let request = view.and_then(|view| {
        let buffer = editor.buffer(view.buffer_id())?;
        view.scroll_request(buffer)
    });
    place.awaits(request)
}

/// The [`highlight::epoch`](iota_lua::highlight::epoch) of `core`'s buffer.
fn view_syntax_epoch(runtime: &LuaRuntime, core: CoreViewId) -> u64 {
    view_buffer(runtime, core).map_or(0, |id| iota_lua::highlight::epoch(runtime.lua(), id))
}

/// The [`decorations::epoch`](iota_lua::decorations::epoch) of `core`'s buffer.
fn view_decoration_epoch(runtime: &LuaRuntime, core: CoreViewId) -> u64 {
    view_buffer(runtime, core).map_or(0, |id| iota_lua::decorations::epoch(runtime.lua(), id))
}

/// Whether `core`'s buffer has another path, name or view hints than `last`
/// was drawn with (docs/display.org). None of them is an edit.
fn view_info_changed(runtime: &LuaRuntime, core: CoreViewId, last: &render::RenderState) -> bool {
    let Some(id) = view_buffer(runtime, core) else {
        return false;
    };
    if last.hints != iota_lua::display::hints(runtime.lua(), id) {
        return true;
    }
    let editor = runtime.lua().app_data_ref::<Editor>();
    let Some(buffer) = editor.as_ref().and_then(|editor| editor.buffer(id)) else {
        return false;
    };
    last.name.as_deref() != buffer.display_name()
        || last.path.as_deref() != buffer.file_path().map(|path| path.as_str())
}

fn view_buffer(runtime: &LuaRuntime, core: CoreViewId) -> Option<BufferId> {
    let editor = runtime.lua().app_data_ref::<Editor>()?;
    editor.view(core).map(|view| view.buffer_id())
}

/// Where the window `wire` of `conn` is at this moment, `None` before its first
/// render and once its buffer is closed.
fn window_place(runtime: &LuaRuntime, conn: &Connection, wire: WireViewId) -> Option<Place> {
    let editor = runtime.lua().app_data_ref::<Editor>()?;
    let place = conn.places.get(&wire)?;
    Some(place.wire(editor.buffer(place.buffer())?))
}

// ── Key normalization (docs/keymap-state-mode.org) ───────────────────
//
// The server maps protocol keys to tokens. The canonical notation is defined
// only here, next to the wire types, so `iota-lua` never sees a `KeyEvent`.

/// Normalize a [`KeyEvent`] to its canonical token (`"a"`, `"C-x"`, `"<cr>"`,
/// `"M-<tab>"`). Returns `None` only for codes with no token form.
fn key_token(key: &KeyEvent) -> Option<String> {
    let modifiers = &key.modifiers;
    match key.code {
        // Shift is folded into the produced character, so it never prefixes a
        // printable.
        KeyCode::Char(c) => Some(format!("{}{c}", char_mods(modifiers))),
        KeyCode::Function(n) => Some(format!("{}<f{n}>", named_mods(modifiers))),
        code => named_base(code).map(|base| format!("{}{base}", named_mods(modifiers))),
    }
}

/// Modifier prefix for a printable key (`C-`/`M-`/`s-`, never `S-`).
fn char_mods(modifiers: &Modifiers) -> String {
    let mut prefix = String::new();
    if modifiers.ctrl {
        prefix.push_str("C-");
    }
    if modifiers.alt {
        prefix.push_str("M-");
    }
    if modifiers.meta {
        prefix.push_str("s-");
    }
    prefix
}

/// Modifier prefix for a named key. `S-` is meaningful here (e.g. `S-<tab>`).
fn named_mods(modifiers: &Modifiers) -> String {
    let mut prefix = char_mods(modifiers);
    if modifiers.shift {
        prefix.push_str("S-");
    }
    prefix
}

/// The angle-bracketed base token for a named key, or `None` for codes handled
/// elsewhere (`Char`, `Function`).
fn named_base(code: KeyCode) -> Option<&'static str> {
    Some(match code {
        KeyCode::Enter => "<cr>",
        KeyCode::Tab => "<tab>",
        KeyCode::Backspace => "<bs>",
        KeyCode::Delete => "<del>",
        KeyCode::Insert => "<insert>",
        KeyCode::Escape => "<esc>",
        KeyCode::Up => "<up>",
        KeyCode::Down => "<down>",
        KeyCode::Left => "<left>",
        KeyCode::Right => "<right>",
        KeyCode::Home => "<home>",
        KeyCode::End => "<end>",
        KeyCode::PageUp => "<pageup>",
        KeyCode::PageDown => "<pagedown>",
        KeyCode::Char(_) | KeyCode::Function(_) => return None,
    })
}

/// The text an unmodified printable key should self-insert, or `None`.
fn printable_text(key: &KeyEvent) -> Option<String> {
    match key.code {
        KeyCode::Char(c) if !key.modifiers.ctrl && !key.modifiers.alt && !key.modifiers.meta => {
            Some(c.to_string())
        }
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use std::time::Duration;

    /// The startup measurement: how long a headless server takes to build, to
    /// load each shipped package and to detect its workspace, over several
    /// rounds, with the resident set at the end. The budgets and reference
    /// numbers are in docs/releasing.org. Run:
    /// `cargo test -p iota-server --release measure_startup -- --ignored --nocapture`
    #[test]
    #[ignore]
    #[allow(clippy::print_stdout)]
    fn measure_startup() {
        use std::time::Instant;
        const ROUNDS: usize = 10;
        fn summary(label: &str, samples: &mut [Duration]) {
            samples.sort();
            let ms = |d: Duration| format!("{:.2} ms", d.as_secs_f64() * 1000.0);
            println!(
                "{label:<18} min {:>9}  median {:>9}  max {:>9}",
                ms(samples[0]),
                ms(samples[samples.len() / 2]),
                ms(samples[samples.len() - 1])
            );
        }
        let mut new = Vec::new();
        let mut root = Vec::new();
        let mut packages: Vec<(&str, Vec<Duration>)> = ["cua", "vim", "emacs", "surround"]
            .into_iter()
            .map(|name| (name, Vec::new()))
            .collect();
        for _ in 0..ROUNDS {
            let began = Instant::now();
            let server = Server::new().unwrap();
            new.push(began.elapsed());
            let began = Instant::now();
            server.detect_workspace_root().unwrap();
            root.push(began.elapsed());
            for (name, samples) in &mut packages {
                // A fresh runtime per package: a `require` is cached after
                // the first, and the packages are not meant to stack.
                let server = Server::new().unwrap();
                let began = Instant::now();
                server.load_config(&format!("require({name:?})")).unwrap();
                samples.push(began.elapsed());
            }
        }
        println!("startup, {ROUNDS} rounds, headless:");
        summary("Server::new", &mut new);
        for (name, samples) in &mut packages {
            summary(&format!("require({name})"), samples);
        }
        summary("workspace root", &mut root);
        println!(
            "rss now: {}",
            stats::rss_bytes().map_or("unknown".to_string(), |b| format!(
                "{:.1} MiB",
                b as f64 / 1048576.0
            ))
        );
    }

    use super::*;
    use iota_client::layout::{Geometry, RowRef};
    use iota_client::wrap::{Cell, break_rows};
    use iota_protocol::{LineHint, LineUpdate, Place, Style, ViewHint, in_process};

    /// Drive the server with a Hello request and assert it opens a view and
    /// returns a snapshot of the (empty) scratch buffer.
    #[test]
    fn hello_opens_a_view_and_snapshots() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        client
            .send(FromClient::Request {
                id: RequestId(0),
                request: ClientRequest::Hello {
                    client_name: "test".to_owned(),
                    version: PROTOCOL_VERSION,
                },
            })
            .unwrap();

        // Response, then style table, then the initial snapshot.
        assert!(matches!(
            client.recv().unwrap(),
            FromServer::Response {
                id: RequestId(0),
                result: Ok(ServerResponse::Hello(_))
            }
        ));
        assert!(matches!(
            client.recv().unwrap(),
            FromServer::Notification(ServerNotification::StyleTable(_))
        ));
        // A one-window layout naming the focused view precedes the snapshot.
        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::LayoutUpdate(layout)) => {
                assert_eq!(layout.windows.len(), 1);
                assert_eq!(layout.windows[0].id, WindowId(0));
                assert_eq!(layout.windows[0].view, WireViewId(0));
            }
            other => panic!("expected layout, got {other:?}"),
        }
        // The first render for any (connection, view) is always preceded
        // by a `ViewInfo`. Here it is a scratch buffer, so its path is `None`.
        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::ViewInfo(info)) => {
                assert_eq!(info.view, WireViewId(0));
                assert_eq!(info.path, None);
            }
            other => panic!("expected view info, got {other:?}"),
        }
        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::ViewSnapshot(snap)) => {
                assert_eq!(snap.view, WireViewId(0));
                assert_eq!(snap.version, 0);
            }
            other => panic!("expected snapshot, got {other:?}"),
        }

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        assert!(matches!(
            client.recv().unwrap(),
            FromServer::Notification(ServerNotification::Shutdown)
        ));
        handle.join().unwrap().unwrap();
    }

    /// Typing text produces a damaged-line delta covering exactly the edited
    /// line, which shows that the path runs through Lua self-insert *and* the
    /// damage-tracking render (DESIGN §6.3).
    #[test]
    fn text_input_produces_a_one_line_delta() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "hello".to_owned(),
            }))
            .unwrap();

        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::ViewDelta(delta)) => {
                assert_eq!(delta.version, 1);
                assert_eq!(delta.lines.len(), 1);
                let text: String = delta.lines[0]
                    .spans
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect();
                assert_eq!(text, "hello");
                let cursor = delta.cursors.iter().find(|c| c.primary).unwrap();
                assert_eq!((cursor.line, cursor.column), (0, 5));
            }
            other => panic!("expected delta, got {other:?}"),
        }

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// DESIGN §6.3: a one-character keystroke produces a
    /// `ViewDelta` of one damaged line, encoding to a few hundred bytes.
    #[test]
    fn one_char_keystroke_delta_is_one_line_and_small() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::Char('a'), Modifiers::NONE),
            )))
            .unwrap();

        match client.recv().unwrap() {
            FromServer::Notification(notification) => {
                let encoded =
                    iota_protocol::encode(&FromServer::Notification(notification.clone())).unwrap();
                assert!(
                    encoded.len() < 512,
                    "one-char delta encoded to {} bytes",
                    encoded.len()
                );
                match notification {
                    ServerNotification::ViewDelta(delta) => {
                        assert_eq!(delta.lines.len(), 1);
                    }
                    other => panic!("expected delta, got {other:?}"),
                }
            }
            other => panic!("expected notification, got {other:?}"),
        }

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// The client drops the cached lines past the end by the line count of the
    /// same delta.
    #[test]
    fn a_structural_edits_delta_carries_the_line_count() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "one\ntwo".to_owned(),
            }))
            .unwrap();

        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::ViewDelta(delta)) => {
                assert_eq!(delta.place.lines, 2);
                let texts: Vec<String> = delta
                    .lines
                    .iter()
                    .map(|l| l.spans.iter().map(|s| s.text.as_str()).collect())
                    .collect();
                assert_eq!(texts, vec!["one".to_owned(), "two".to_owned()]);
            }
            other => panic!("expected delta, got {other:?}"),
        }

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// `set-language` restyles without any buffer edit: the server must push
    /// a style table for the new interned styles and a render whose spans
    /// reference them (docs/treesitter.org).
    #[test]
    fn set_language_pushes_styles_and_styled_spans() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "fn main() {}".to_owned(),
            }))
            .unwrap();
        client.recv().unwrap(); // the insert's (unstyled) delta

        client
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "set-language".to_owned(),
                    args: vec!["rust".to_owned()],
                },
            ))
            .unwrap();

        let mut style_entries = Vec::new();
        let lines = loop {
            match client.recv().unwrap() {
                FromServer::Notification(ServerNotification::StyleTable(update)) => {
                    style_entries.extend(update.entries);
                }
                FromServer::Notification(ServerNotification::ViewDelta(delta)) => {
                    break delta.lines;
                }
                FromServer::Notification(ServerNotification::ViewSnapshot(snap)) => {
                    break snap.lines;
                }
                // Status line ("language: rust") and other chatter.
                FromServer::Notification(_) => {}
                other => panic!("unexpected message: {other:?}"),
            }
        };

        assert!(
            style_entries
                .iter()
                .any(|(id, style)| id.0 > 0 && *style != Style::default()),
            "expected non-default interned styles, got {style_entries:?}"
        );
        let line = lines.iter().find(|l| l.line == 0).expect("line 0 resent");
        let text: String = line.spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(text, "fn main() {}", "span texts must reassemble the line");
        assert!(
            line.spans.len() > 1,
            "expected multiple styled runs: {:?}",
            line.spans
        );
        let styled: Vec<_> = line.spans.iter().filter(|s| s.style.0 > 0).collect();
        assert!(!styled.is_empty(), "no span references an interned style");
        assert!(
            styled
                .iter()
                .all(|s| style_entries.iter().any(|(id, _)| *id == s.style)),
            "every referenced style id must have been announced first"
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// A tree that arrives from a background parse restyles lines that were
    /// not edited, at a version every window has already drawn. The first
    /// window to render drains that damage, so the others must be told another
    /// way.
    #[test]
    fn a_background_reparse_restyles_every_window() {
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            let server = Server::new().unwrap();
            let none = std::time::Duration::ZERO;
            syntax_jobs::set_budgets(server.runtime.lua(), none, none);
            server
                .load_config(
                    r#"iota.command.define("open-comment", function(ctx)
                         ctx.view:buffer():insert(0, "/*")
                       end)"#,
                )
                .unwrap();
            server.serve(None, vec![server_a, server_b])
        });
        hello(&client_a);
        hello(&client_b);

        /// Read until line 1, last received as `text`, is one styled run or
        /// not.
        fn until_line_1(client: &iota_protocol::ClientTransport, text: &str, one_run: bool) {
            let deadline = Instant::now() + std::time::Duration::from_secs(5);
            loop {
                assert!(Instant::now() < deadline, "line 1 was never restyled");
                let Some(message) = client.try_recv().unwrap() else {
                    std::thread::yield_now();
                    continue;
                };
                let lines = match message {
                    FromServer::Notification(ServerNotification::ViewSnapshot(s)) => s.lines,
                    FromServer::Notification(ServerNotification::ViewDelta(d)) => d.lines,
                    _ => continue,
                };
                let Some(line) = lines.iter().find(|line| line.line == 1) else {
                    continue;
                };
                let styled = line.spans.iter().any(|span| span.style.0 > 0);
                let whole = line.spans.len() == 1 && line.spans[0].text == text;
                if styled && whole == one_run {
                    return;
                }
            }
        }

        client_a
            .send(text_input("\nfn main() {}\n*/ fn f() {}\n"))
            .unwrap();
        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "set-language".to_owned(),
                    args: vec!["rust".to_owned()],
                },
            ))
            .unwrap();
        for client in [&client_a, &client_b] {
            until_line_1(client, "fn main() {}", false);
        }
        client_a.send(execute("open-comment")).unwrap();
        for client in [&client_a, &client_b] {
            until_line_1(client, "fn main() {}", true);
        }

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    /// A client attaching after styles are already interned opens a
    /// fresh view onto the shared scratch buffer and so gets a full
    /// snapshot on its first render, which must not reference any style id
    /// its own `StyleTable` stream hasn't announced yet. This guards against a
    /// global, one-shot registry drain: A's earlier render empties it, so B's
    /// snapshot styles spans with ids B never saw.
    #[test]
    fn late_joining_client_receives_the_style_backlog() {
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);

        client_a
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "fn main() {}".to_owned(),
            }))
            .unwrap();
        client_a.recv().unwrap(); // the insert's (unstyled) delta

        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "set-language".to_owned(),
                    args: vec!["rust".to_owned()],
                },
            ))
            .unwrap();
        // Drain A's own StyleTable and render by type so the registry has
        // settled before B joins.
        loop {
            if let FromServer::Notification(
                ServerNotification::ViewDelta(_) | ServerNotification::ViewSnapshot(_),
            ) = client_a.recv().unwrap()
            {
                break;
            }
        }

        client_b
            .send(FromClient::Request {
                id: RequestId(0),
                request: ClientRequest::Hello {
                    client_name: "test".to_owned(),
                    version: PROTOCOL_VERSION,
                },
            })
            .unwrap();

        let mut known_ids = HashSet::new();
        let lines = loop {
            match client_b.recv().unwrap() {
                FromServer::Notification(ServerNotification::StyleTable(update)) => {
                    known_ids.extend(update.entries.iter().map(|(id, _)| id.0));
                }
                FromServer::Notification(ServerNotification::ViewDelta(delta)) => {
                    break delta.lines;
                }
                FromServer::Notification(ServerNotification::ViewSnapshot(snap)) => {
                    break snap.lines;
                }
                _ => {}
            }
        };

        let referenced = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.style.0 > 0);
        assert!(referenced, "expected B's snapshot to carry a styled span");
        for line in &lines {
            for span in &line.spans {
                assert!(
                    span.style.0 == 0 || known_ids.contains(&span.style.0),
                    "B's render references style {} before any StyleTable announced it",
                    span.style.0
                );
            }
        }

        client_a
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        client_b
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// A client that attached before any style existed must still learn about
    /// styles interned afterward by another connection: B's next render,
    /// reached through `broadcast_to_observers` rather than its own input,
    /// must carry a `StyleTable` covering every id its spans reference.
    /// This guards against a one-shot registry drain that belongs to whichever
    /// connection renders first (A here): B's later resync carries the
    /// already-attached highlighting, finds the shared `pending` queue already
    /// emptied, and is left with undeclared ids. Attaching a language alone
    /// bumps no buffer version, so B is only resynced once A edits again after
    /// the attach; that resync is the one under test.
    #[test]
    fn a_second_client_receives_styles_interned_after_it_attached() {
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        client_a
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "fn main() {}".to_owned(),
            }))
            .unwrap();
        client_a.recv().unwrap(); // A's own (unstyled) delta
        // B's resync from that same edit, still unstyled (no language yet). It
        // is drained here so the assertion below cannot pass against it by
        // accident.
        loop {
            if let FromServer::Notification(
                ServerNotification::ViewDelta(_) | ServerNotification::ViewSnapshot(_),
            ) = client_b.recv().unwrap()
            {
                break;
            }
        }

        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "set-language".to_owned(),
                    args: vec!["rust".to_owned()],
                },
            ))
            .unwrap();
        // Drain A's own StyleTable and render by type.
        loop {
            if let FromServer::Notification(
                ServerNotification::ViewDelta(_) | ServerNotification::ViewSnapshot(_),
            ) = client_a.recv().unwrap()
            {
                break;
            }
        }

        // B never typed or set a language; only A's next edit gives it a
        // version bump to resync on, and that resync is reached purely
        // through `broadcast_to_observers`.
        client_a
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "!".to_owned(),
            }))
            .unwrap();

        let mut known_ids = HashSet::new();
        let lines = loop {
            match client_b.recv().unwrap() {
                FromServer::Notification(ServerNotification::StyleTable(update)) => {
                    known_ids.extend(update.entries.iter().map(|(id, _)| id.0));
                }
                FromServer::Notification(ServerNotification::ViewDelta(delta)) => {
                    break delta.lines;
                }
                FromServer::Notification(ServerNotification::ViewSnapshot(snap)) => {
                    break snap.lines;
                }
                _ => {}
            }
        };

        let referenced = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .any(|span| span.style.0 > 0);
        assert!(referenced, "expected B's resync to carry a styled span");
        for line in &lines {
            for span in &line.spans {
                assert!(
                    span.style.0 == 0 || known_ids.contains(&span.style.0),
                    "B's render references style {} before any StyleTable announced it",
                    span.style.0
                );
            }
        }

        client_a
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        client_b
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// Resize invalidates the viewport: the next render is a full snapshot.
    #[test]
    fn resize_forces_a_snapshot() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::Resize {
                width: 80,
                height: 40,
            }))
            .unwrap();

        // The resize re-emits the layout ahead of the forced snapshot.
        assert!(matches!(
            client.recv().unwrap(),
            FromServer::Notification(ServerNotification::LayoutUpdate(_))
        ));
        assert!(matches!(
            client.recv().unwrap(),
            FromServer::Notification(ServerNotification::ViewSnapshot(_))
        ));

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// Undoing through the neutral `C-z` binding damages the restored line and
    /// arrives as a delta, because undo/redo uses the same mutation path that
    /// records damage.
    #[test]
    fn undo_arrives_as_a_damaged_line_delta() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "hello".to_owned(),
            }))
            .unwrap();
        client.recv().unwrap(); // the insert's delta

        client
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(
                    KeyCode::Char('z'),
                    Modifiers {
                        ctrl: true,
                        ..Modifiers::NONE
                    },
                ),
            )))
            .unwrap();

        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::ViewDelta(delta)) => {
                assert_eq!(delta.lines.len(), 1);
                let text: String = delta.lines[0]
                    .spans
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect();
                assert_eq!(text, "");
            }
            other => panic!("expected delta, got {other:?}"),
        }

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// A Lua config that rebinds a key takes effect end-to-end: pressing `a`
    /// runs the rebound command instead of self-inserting `a`.
    #[test]
    fn lua_config_can_rebind_a_key() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"
                    iota.command.define("bang", function(ctx) ctx.view:insert("!") end)
                    iota.keymap.base["a"] = { run = "bang" }
                "#,
            )
            .unwrap();
            srv.run(server)
        });

        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::Char('a'), Modifiers::NONE),
            )))
            .unwrap();

        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::ViewDelta(delta)) => {
                let text: String = delta.lines[0]
                    .spans
                    .iter()
                    .map(|s| s.text.as_str())
                    .collect();
                assert_eq!(text, "!", "rebound key should insert '!' not 'a'");
            }
            other => panic!("expected delta, got {other:?}"),
        }

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// Tokens a command queues with `iota.keymap.inject`
    /// (docs/keybinding_packages.org) replay inside the segment that queued
    /// them: the key's first render already carries the replayed keys' edits,
    /// and nothing waits for the next keystroke.
    #[test]
    fn injected_keys_replay_within_the_segment_that_queued_them() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"
                    iota.keymap.base["a"] = function(ctx)
                      ctx.view:insert("[")
                      iota.keymap.inject(ctx.view, { "x", "y" })
                    end
                "#,
            )
            .unwrap();
            srv.run(server)
        });

        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::Char('a'), Modifiers::NONE),
            )))
            .unwrap();

        let text = loop {
            let message = client.recv().unwrap();
            if let Some(text) = render_text(&message) {
                break text;
            }
        };
        assert_eq!(
            text, "[xy",
            "the replay should land in the key's own render"
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// Handshake + drain the Hello response, style table, layout, the scratch
    /// `ViewInfo` (the first render for any view is always preceded by
    /// one), and the initial snapshot (the layout precedes the snapshot).
    fn hello(client: &iota_protocol::ClientTransport) {
        client
            .send(FromClient::Request {
                id: RequestId(0),
                request: ClientRequest::Hello {
                    client_name: "test".to_owned(),
                    version: PROTOCOL_VERSION,
                },
            })
            .unwrap();
        for _ in 0..5 {
            client.recv().unwrap();
        }
    }

    #[test]
    fn key_tokens_normalize_canonically() {
        let tok = |code, modifiers| key_token(&KeyEvent::new(code, modifiers));
        assert_eq!(
            tok(KeyCode::Char('a'), Modifiers::NONE).as_deref(),
            Some("a")
        );
        assert_eq!(
            tok(KeyCode::Char('A'), Modifiers::NONE).as_deref(),
            Some("A")
        );
        assert_eq!(
            tok(
                KeyCode::Char('x'),
                Modifiers {
                    ctrl: true,
                    ..Modifiers::NONE
                }
            )
            .as_deref(),
            Some("C-x")
        );
        assert_eq!(
            tok(KeyCode::Enter, Modifiers::NONE).as_deref(),
            Some("<cr>")
        );
        assert_eq!(
            tok(
                KeyCode::Tab,
                Modifiers {
                    ctrl: true,
                    shift: true,
                    ..Modifiers::NONE
                }
            )
            .as_deref(),
            Some("C-S-<tab>")
        );
    }

    // ── Config loading ────────────────────────────────────────────────────

    // The state directory resolves like the config directory, with its own
    // override and XDG variable.
    #[test]
    fn resolve_state_dir_precedence() {
        assert_eq!(
            resolve_state_dir(Some("/explicit"), Some("/xdg"), Some("/home")),
            Some(camino::Utf8PathBuf::from("/explicit")),
        );
        assert_eq!(
            resolve_state_dir(None, Some("/xdg"), Some("/home")),
            Some(camino::Utf8PathBuf::from("/xdg/iota")),
        );
        assert_eq!(
            resolve_state_dir(None, None, Some("/home")),
            Some(camino::Utf8PathBuf::from("/home/.local/state/iota")),
        );
        assert_eq!(resolve_state_dir(Some(""), Some(""), None), None);
        assert_eq!(resolve_state_dir(None, None, None), None);
    }

    #[test]
    fn set_paths_reaches_lua() {
        let server = Server::new().unwrap();
        server
            .load_config("assert(iota.paths.state == nil and iota.paths.config == nil)")
            .unwrap();
        server
            .set_paths(
                Some(camino::Utf8Path::new("/cfg")),
                Some(camino::Utf8Path::new("/st")),
            )
            .unwrap();
        server
            .load_config(r#"assert(iota.paths.state == "/st" and iota.paths.config == "/cfg")"#)
            .unwrap();
    }

    #[test]
    fn resolve_config_dir_precedence() {
        // $IOTA_CONFIG overrides everything.
        assert_eq!(
            resolve_config_dir(Some("/explicit"), Some("/xdg"), Some("/home")),
            Some(camino::Utf8PathBuf::from("/explicit")),
        );
        // else $XDG_CONFIG_HOME/iota.
        assert_eq!(
            resolve_config_dir(None, Some("/xdg"), Some("/home")),
            Some(camino::Utf8PathBuf::from("/xdg/iota")),
        );
        // else $HOME/.config/iota.
        assert_eq!(
            resolve_config_dir(None, None, Some("/home")),
            Some(camino::Utf8PathBuf::from("/home/.config/iota")),
        );
        // Empty strings are skipped; nothing set → None.
        assert_eq!(resolve_config_dir(Some(""), None, None), None);
        assert_eq!(resolve_config_dir(None, None, None), None);
    }

    #[test]
    fn require_loads_the_vim_package() {
        let srv = Server::new().unwrap();
        // Neutral until required: vim's `normal` state does not exist yet.
        assert!(
            !srv.runtime
                .eval::<bool>("return iota.state.__defs.normal ~= nil")
                .unwrap()
        );
        srv.load_config("require('vim')").unwrap();
        assert!(
            srv.runtime
                .eval::<bool>("return iota.state.__defs.normal ~= nil")
                .unwrap()
        );
    }

    #[test]
    fn load_user_config_runs_init_lua() {
        let dir = tempfile::tempdir().unwrap();
        fs_err::write(dir.path().join("init.lua"), "CONFIG_MARK = 'loaded'").unwrap();
        let cfg = camino::Utf8Path::from_path(dir.path()).unwrap();

        let srv = Server::new().unwrap();
        assert!(srv.load_user_config(cfg).unwrap());
        assert_eq!(
            srv.runtime.eval::<String>("return CONFIG_MARK").unwrap(),
            "loaded",
        );
    }

    #[test]
    fn load_user_config_absent_returns_false() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = camino::Utf8Path::from_path(dir.path()).unwrap();
        let srv = Server::new().unwrap();
        assert!(!srv.load_user_config(cfg).unwrap());
    }

    #[test]
    fn load_user_config_file_runs_the_named_file() {
        // The `--config` override: any filename works (not just init.lua),
        // and siblings resolve via the require path like a directory config.
        let dir = tempfile::tempdir().unwrap();
        fs_err::write(dir.path().join("helper.lua"), "return { value = 9 }").unwrap();
        fs_err::write(
            dir.path().join("scratch.lua"),
            "FILE_MARK = require('helper').value",
        )
        .unwrap();
        let file = camino::Utf8PathBuf::from_path_buf(dir.path().join("scratch.lua")).unwrap();

        let srv = Server::new().unwrap();
        srv.load_user_config_file(&file).unwrap();
        assert_eq!(srv.runtime.eval::<i64>("return FILE_MARK").unwrap(), 9);
    }

    #[test]
    fn load_user_config_file_missing_is_an_error() {
        // Unlike the directory probe, an explicitly named file must not
        // silently fall through to the zero-config default.
        let dir = tempfile::tempdir().unwrap();
        let file = camino::Utf8PathBuf::from_path_buf(dir.path().join("nope.lua")).unwrap();
        let srv = Server::new().unwrap();
        assert!(srv.load_user_config_file(&file).is_err());
    }

    #[test]
    fn init_lua_can_require_a_sibling_module() {
        // The "require paths": a module beside init.lua resolves via package.path.
        let dir = tempfile::tempdir().unwrap();
        fs_err::write(dir.path().join("helper.lua"), "return { value = 7 }").unwrap();
        fs_err::write(
            dir.path().join("init.lua"),
            "REQUIRED = require('helper').value",
        )
        .unwrap();
        let cfg = camino::Utf8Path::from_path(dir.path()).unwrap();

        let srv = Server::new().unwrap();
        assert!(srv.load_user_config(cfg).unwrap());
        assert_eq!(srv.runtime.eval::<i64>("return REQUIRED").unwrap(), 7);
    }

    #[test]
    fn a_command_that_raises_says_so_to_its_client() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"
                iota.command.define("boom", function() error("it broke", 0) end)
                iota.command.define("late", function()
                  iota.async.sleep(1)
                  error("it broke later", 0)
                end)
                iota.keymap.base["C-b"] = { run = "boom" }
                "#,
            )
            .unwrap();
            srv.run(server)
        });
        hello(&client);
        let execute = |command: &str| {
            client
                .send(FromClient::Notification(
                    ClientNotification::ExecuteCommand {
                        command: command.to_owned(),
                        args: vec![],
                    },
                ))
                .unwrap();
        };
        execute("boom");
        assert_eq!(recv_message(&client), "it broke");
        client.send(ctrl_key('b')).unwrap();
        assert_eq!(recv_message(&client), "it broke");
        execute("late");
        assert_eq!(recv_message(&client), "it broke later");
        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn a_command_defined_by_a_config_reports_the_config_path_as_its_source() {
        let dir = tempfile::tempdir().unwrap();
        fs_err::write(
            dir.path().join("init.lua"),
            r#"iota.command.define("rs3_cfg", function() end)"#,
        )
        .unwrap();
        let cfg = camino::Utf8Path::from_path(dir.path()).unwrap();

        let srv = Server::new().unwrap();
        assert!(srv.load_user_config(cfg).unwrap());
        assert_eq!(
            srv.runtime
                .eval::<String>(r#"return iota.command.describe("rs3_cfg").source"#)
                .unwrap(),
            cfg.join("init.lua").as_str()
        );
    }

    /// A config that fails to load must be reported: the default keymap opens
    /// and the first render says why.
    #[test]
    fn a_failing_init_lua_is_echoed_on_the_first_render_and_the_editor_opens_anyway() {
        let dir = tempfile::tempdir().unwrap();
        fs_err::write(
            dir.path().join("init.lua"),
            "-- a comment\nerror(\"boom\")\n",
        )
        .unwrap();
        let cfg = camino::Utf8Path::from_path(dir.path()).unwrap().to_owned();
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            let err = srv.load_user_config(&cfg).unwrap_err();
            // Lua may shorten a long chunk name with a leading "...".
            assert!(err.brief().contains("init.lua:2: boom"), "{}", err.brief());
            srv.queue_message(&format!(
                "init.lua: {} (falling back to the default keymap)",
                err.brief()
            ))
            .unwrap();
            srv.enable_cua_bindings().unwrap();
            srv.run(server)
        });

        hello(&client);
        client.send(text_input("a")).unwrap();
        let mut echoed = None;
        for _ in 0..20 {
            if let FromServer::Notification(ServerNotification::MessageArea { text }) =
                client.recv().unwrap()
            {
                echoed = Some(text);
                break;
            }
        }
        let text = echoed.expect("no message area notification reached the client");
        assert!(text.starts_with("init.lua: "), "{text}");
        assert!(text.contains(":2: boom"), "{text}");
        assert!(
            text.ends_with("(falling back to the default keymap)"),
            "{text}"
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    // ── Multi-client sessions ─────────────────────────────────────────────

    /// Concatenated text of a render message's lines, or `None` if the message
    /// is not a snapshot/delta.
    fn render_text(message: &FromServer) -> Option<String> {
        let lines = match message {
            FromServer::Notification(ServerNotification::ViewSnapshot(snapshot)) => &snapshot.lines,
            FromServer::Notification(ServerNotification::ViewDelta(delta)) => &delta.lines,
            _ => return None,
        };
        Some(
            lines
                .iter()
                .flat_map(|line| line.spans.iter().map(|span| span.text.as_str()))
                .collect(),
        )
    }

    #[test]
    fn two_clients_share_buffer_state() {
        // Two connections onto one server open independent views on the *same*
        // scratch buffer, so one client's edit is broadcast to the other.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        // Client A inserts 'X' into the shared buffer.
        client_a
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::Char('X'), Modifiers::NONE),
            )))
            .unwrap();

        // Client B, viewing the same buffer, receives a render carrying 'X'.
        let seen = render_text(&client_b.recv().unwrap());
        assert_eq!(seen.as_deref(), Some("X"), "observer B should see A's edit");

        // Both leave; the server loop returns once the last client is gone.
        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    /// A client that has not run a command yet follows a kill of the buffer it
    /// is looking at, the same as a client that has.
    #[test]
    fn killing_a_buffer_another_client_shows_moves_that_client_on() {
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });
        hello(&client_a);
        hello(&client_b);
        client_a.send(text_input("doomed")).unwrap();
        recv_text_containing(&client_b, "doomed");

        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "kill-buffer".to_owned(),
                    args: vec!["!".to_owned()],
                },
            ))
            .unwrap();
        recv_layout(&client_b);
        client_b.send(text_input("typed after")).unwrap();
        recv_text_containing(&client_b, "typed after");
        recv_text_containing(&client_a, "typed after");

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    /// The scratch buffer clients start on can be closed; the next client
    /// starts on a new one.
    #[test]
    fn a_client_connects_after_the_startup_buffer_was_killed() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = iota_protocol::listen(&path).unwrap();
        let handle = std::thread::spawn(move || Server::new().unwrap().serve_socket(listener));

        let client_a = iota_protocol::connect(&path).unwrap();
        hello(&client_a);
        client_a.send(execute("kill-buffer")).unwrap();
        recv_layout(&client_a);

        let client_b = iota_protocol::connect(&path).unwrap();
        hello(&client_b);
        client_b.send(text_input("here")).unwrap();
        recv_text_containing(&client_b, "here");
        // The primary view was closed with the buffer and has a successor.
        client_b
            .send(FromClient::Request {
                id: RequestId(1),
                request: ClientRequest::AttachView,
            })
            .unwrap();
        client_a.send(text_input("mirrored")).unwrap();
        recv_text_containing(&client_b, "mirrored");

        client_b.send(execute("shutdown!")).unwrap();
        handle.join().unwrap().unwrap();
    }

    /// Block until a render whose lines contain `wanted`.
    fn recv_text_containing(client: &iota_protocol::ClientTransport, wanted: &str) {
        loop {
            let message = client.recv().unwrap();
            if render_text(&message).is_some_and(|text| text.contains(wanted)) {
                return;
            }
        }
    }

    #[test]
    fn a_client_leaving_does_not_disturb_the_other() {
        // One client disconnecting removes only its session; the other keeps
        // editing the shared buffer.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        drop(client_a); // A leaves.

        // B can still type and get its own render back.
        client_b
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::Char('Y'), Modifiers::NONE),
            )))
            .unwrap();
        assert_eq!(render_text(&client_b.recv().unwrap()).as_deref(), Some("Y"));

        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    // ── Shared-view mirroring ─────────────────────────────────────────────

    /// Send `AttachView` and drain through the attach response and its render, so
    /// the client is now focused on the shared primary view.
    fn mirror(client: &iota_protocol::ClientTransport) {
        client
            .send(FromClient::Request {
                id: RequestId(1),
                request: ClientRequest::AttachView,
            })
            .unwrap();
        loop {
            match client.recv().unwrap() {
                FromServer::Notification(
                    ServerNotification::ViewSnapshot(_) | ServerNotification::ViewDelta(_),
                ) => break,
                _ => continue,
            }
        }
    }

    /// Block for the next render and return its primary cursor's column.
    fn recv_cursor_column(client: &iota_protocol::ClientTransport) -> u64 {
        loop {
            let cursors = match client.recv().unwrap() {
                FromServer::Notification(ServerNotification::ViewSnapshot(s)) => s.cursors,
                FromServer::Notification(ServerNotification::ViewDelta(d)) => d.cursors,
                _ => continue,
            };
            let cursor = cursors
                .iter()
                .find(|c| c.primary)
                .or_else(|| cursors.first())
                .copied()
                .expect("a render carries at least one cursor");
            return cursor.column;
        }
    }

    #[test]
    fn a_mirroring_client_shares_the_cursor() {
        // Client B mirrors A's (primary) view, so A moving its cursor moves
        // B's. They are the *same* view, not two independent views on
        // one buffer.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        // A types "ab" (round-tripping each render so the edits are committed
        // before B connects, so there is no race on the merged channel).
        for ch in ['a', 'b'] {
            client_a
                .send(FromClient::Notification(ClientNotification::Key(
                    KeyEvent::new(KeyCode::Char(ch), Modifiers::NONE),
                )))
                .unwrap();
            let _ = client_a.recv().unwrap();
        }

        hello(&client_b);
        mirror(&client_b); // B now focuses A's primary view; caret rests at col 2.

        // A moves its caret one column left; B, mirroring, sees the same move.
        client_a
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::Left, Modifiers::NONE),
            )))
            .unwrap();
        assert_eq!(recv_cursor_column(&client_b), 1, "B should share A's caret");

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn text_input_applies_while_a_second_client_is_connected() {
        // With any second client connected, mirror or not, the first client's
        // `TextInput` must commit just as its `Key` events do.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        client_a
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "XYZ".to_owned(),
            }))
            .unwrap();
        let text = loop {
            if let Some((_, text, _)) = render_parts(&client_a.recv().unwrap()) {
                break text;
            }
        };
        assert_eq!(
            text, "XYZ",
            "TextInput must commit with a second client connected"
        );

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn key_self_insert_applies_while_a_second_client_is_connected() {
        // Self-insert via `Key` events must also commit with a second client
        // connected.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        client_a.send(char_key('x')).unwrap();
        let text = loop {
            if let Some((_, text, _)) = render_parts(&client_a.recv().unwrap()) {
                break text;
            }
        };
        assert_eq!(
            text, "x",
            "self-insert must commit with a second client connected"
        );

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn text_input_commits_and_reaches_a_mirror_after_attach() {
        // Multi-client text input end to end, over the daemon's real accept
        // path: A opens a file (an *async* load, so its render splits in two),
        // B attaches as a mirror, and only then does A move and commit text.
        // Both connections must converge on the committed content. Assertions
        // drain to a sentinel and judge cumulative text, never recv positions,
        // because unsolicited pushes (the load render, the mirror re-sync)
        // interleave freely here.
        let dir = tempfile::tempdir().unwrap();
        let file = format!("{}/smoke.rs", dir.path().display());
        fs_err::write(&file, "fn main() {\n}\n").unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = iota_protocol::listen(&path).unwrap();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.enable_cua_bindings().unwrap();
            srv.serve_socket(listener)
        });

        let client_a = iota_protocol::connect(&path).unwrap();
        hello(&client_a);
        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "edit".to_owned(),
                    args: vec![file],
                },
            ))
            .unwrap();
        recv_render_containing(&client_a, "fn main");

        let client_b = iota_protocol::connect(&path).unwrap();
        hello(&client_b);
        mirror(&client_b);

        client_a
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::End, Modifiers::NONE),
            )))
            .unwrap();
        client_a
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "XYZ".to_owned(),
            }))
            .unwrap();

        // The committed text must reach the acting client's own render stream
        // and — through the observer broadcast and re-sync — the mirror's.
        recv_render_containing(&client_a, "XYZ");
        recv_render_containing(&client_b, "XYZ");

        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "shutdown!".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();
        assert!(recv_until_shutdown(&client_a));
        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    // ── Connection lifecycle ──────────────────────────────────────────────

    /// Drain a client's stream until the server tells it to shut down, tolerating
    /// any renders/status in between. `false` if the transport closed first.
    fn recv_until_shutdown(client: &iota_protocol::ClientTransport) -> bool {
        loop {
            match client.recv() {
                Ok(FromServer::Notification(ServerNotification::Shutdown)) => return true,
                Ok(_) => continue,
                Err(_) => return false,
            }
        }
    }

    /// The wire view id, concatenated text, and primary caret column of a render
    /// message (snapshot or delta); `None` for anything else.
    fn render_parts(message: &FromServer) -> Option<(WireViewId, String, u64)> {
        let (view, lines, cursors) = match message {
            FromServer::Notification(ServerNotification::ViewSnapshot(s)) => {
                (s.view, &s.lines, &s.cursors)
            }
            FromServer::Notification(ServerNotification::ViewDelta(d)) => {
                (d.view, &d.lines, &d.cursors)
            }
            _ => return None,
        };
        let text = lines
            .iter()
            .flat_map(|line| line.spans.iter().map(|span| span.text.as_str()))
            .collect();
        let column = cursors
            .iter()
            .find(|c| c.primary)
            .or_else(|| cursors.first())
            .map_or(0, |c| c.column);
        Some((view, text, column))
    }

    /// One `Key` notification for an unmodified character.
    fn char_key(ch: char) -> FromClient {
        FromClient::Notification(ClientNotification::Key(KeyEvent::new(
            KeyCode::Char(ch),
            Modifiers::NONE,
        )))
    }

    fn ctrl_key(ch: char) -> FromClient {
        FromClient::Notification(ClientNotification::Key(KeyEvent::new(
            KeyCode::Char(ch),
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        )))
    }

    #[test]
    fn shutdown_command_notifies_all_sessions_and_stops() {
        // `shutdown` stops the whole server: every session receives
        // `Shutdown` and the loop returns, regardless of which client issued it.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "shutdown".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();

        assert!(recv_until_shutdown(&client_a), "the issuing client is told");
        assert!(
            recv_until_shutdown(&client_b),
            "every other session is told"
        );
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn vim_colon_q_quits_the_session() {
        // The vim `:q` ex-command runs feed_command, then Lua `quit`, whose
        // effect the loop turns into flow control, shutting this one
        // session down; serve returns on the non-persistent path once it is
        // the last client.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.enable_vim_bindings().unwrap();
            srv.run(server)
        });

        hello(&client);

        // A fresh view opens in the modeless `insert` baseline (core default);
        // `<esc>` reaches vim `normal`, where `:` binds the command line.
        for key in [
            KeyEvent::new(KeyCode::Escape, Modifiers::NONE),
            KeyEvent::new(KeyCode::Char(':'), Modifiers::NONE),
            KeyEvent::new(KeyCode::Char('q'), Modifiers::NONE),
            KeyEvent::new(KeyCode::Enter, Modifiers::NONE),
        ] {
            client
                .send(FromClient::Notification(ClientNotification::Key(key)))
                .unwrap();
        }

        assert!(recv_until_shutdown(&client));
        handle.join().unwrap().unwrap();
    }

    /// cua's `C-q` is a server quit end to end: the chord resolves in the
    /// package keymap, the `quit` command's effect shuts the session down, and
    /// the client is told. The TUI relies on this flow because it does not
    /// intercept the key itself.
    #[test]
    fn cua_ctrl_q_quits_the_session() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.enable_cua_bindings().unwrap();
            srv.run(server)
        });

        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(
                    KeyCode::Char('q'),
                    Modifiers {
                        ctrl: true,
                        ..Modifiers::NONE
                    },
                ),
            )))
            .unwrap();

        assert!(recv_until_shutdown(&client));
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn daemon_survives_zero_clients_and_serves_a_reconnect() {
        // A daemon (real socket) keeps the shared buffer alive across a client's
        // full departure: a later client reconnecting sees the text
        // the first one typed.
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = iota_protocol::listen(&path).unwrap();
        let handle = std::thread::spawn(move || Server::new().unwrap().serve_socket(listener));

        // Client 1 types "X", then leaves cleanly.
        let c1 = iota_protocol::connect(&path).unwrap();
        hello(&c1);
        c1.send(FromClient::Notification(ClientNotification::TextInput {
            text: "X".to_owned(),
        }))
        .unwrap();
        loop {
            let msg = c1.recv().unwrap();
            if render_parts(&msg).map(|(_, text, _)| text).as_deref() == Some("X") {
                break;
            }
        }
        c1.send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        assert!(recv_until_shutdown(&c1));
        drop(c1);

        // Client 2 connects after client 1 is gone; its initial snapshot must
        // carry "X", because the shared buffer persisted with zero clients.
        let c2 = iota_protocol::connect(&path).unwrap();
        c2.send(FromClient::Request {
            id: RequestId(0),
            request: ClientRequest::Hello {
                client_name: "c2".to_owned(),
                version: PROTOCOL_VERSION,
            },
        })
        .unwrap();
        assert!(matches!(
            c2.recv().unwrap(),
            FromServer::Response {
                result: Ok(ServerResponse::Hello(_)),
                ..
            }
        ));
        assert!(matches!(
            c2.recv().unwrap(),
            FromServer::Notification(ServerNotification::StyleTable(_))
        ));
        assert!(matches!(
            c2.recv().unwrap(),
            FromServer::Notification(ServerNotification::LayoutUpdate(_))
        ));
        // The first render for c2's fresh view is preceded by a ViewInfo
        // (scratch, no `:e` ran).
        assert!(matches!(
            c2.recv().unwrap(),
            FromServer::Notification(ServerNotification::ViewInfo(_))
        ));
        let snap = c2.recv().unwrap();
        assert_eq!(
            render_parts(&snap).map(|(_, text, _)| text).as_deref(),
            Some("X"),
            "reconnecting client resumes the persisted buffer",
        );

        c2.send(FromClient::Notification(
            ClientNotification::ExecuteCommand {
                command: "shutdown!".to_owned(),
                args: vec![],
            },
        ))
        .unwrap();
        assert!(recv_until_shutdown(&c2));
        handle.join().unwrap().unwrap();
    }

    // ── Non-blocking socket sends ─────────────────────────────────────────

    /// A client that completes `Hello` by hand and then *never reads*, so its
    /// receive buffer fills and stays full. This is the stalled peer.
    /// Framed directly (length prefix + `encode`) because a `ClientTransport`
    /// would spawn a reader thread and drain the very buffer the test needs
    /// full.
    #[cfg(unix)]
    fn stalled_client(path: &str) -> std::os::unix::net::UnixStream {
        use std::io::Write;

        let mut stream = std::os::unix::net::UnixStream::connect(path).unwrap();
        let hello = iota_protocol::encode(&FromClient::Request {
            id: RequestId(0),
            request: ClientRequest::Hello {
                client_name: "stalled".to_owned(),
                version: PROTOCOL_VERSION,
            },
        })
        .unwrap();
        let len = u32::try_from(hello.len()).unwrap();
        stream.write_all(&len.to_be_bytes()).unwrap();
        stream.write_all(&hello).unwrap();
        stream.flush().unwrap();
        stream
    }

    /// Type `rounds` blocks of `KILO_BLOCK` into `client`'s view, waiting for
    /// each round's own render before typing the next. Every round re-renders
    /// the whole (single, growing) line to every other session, so a session
    /// that never drains accumulates quadratically.
    #[cfg(unix)]
    fn flood(
        client: &iota_protocol::ClientTransport,
        rx: &crossbeam_channel::Receiver<FromServer>,
    ) {
        let payload = "x".repeat(16 * 1024);
        for round in 0..48 {
            client
                .send(FromClient::Notification(ClientNotification::TextInput {
                    text: payload.clone(),
                }))
                .unwrap();
            loop {
                let message = rx
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap_or_else(|err| {
                        panic!("round {round}: the acting client stopped hearing back ({err})")
                    });
                if render_parts(&message).is_some() {
                    break;
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_stalled_client_does_not_block_the_others() {
        // One client that stops reading must not freeze the single Lua
        // thread. B's socket buffer fills (~176 KiB on Linux) and stays full;
        // A must keep getting renders regardless.
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = iota_protocol::listen(&path).unwrap();
        let handle = std::thread::spawn(move || Server::new().unwrap().serve_socket(listener));

        let a = iota_protocol::connect(&path).unwrap();
        hello(&a);
        let a_rx = a.receiver_clone();
        let _b = stalled_client(&path);

        flood(&a, &a_rx);

        a.send(FromClient::Notification(
            ClientNotification::ExecuteCommand {
                command: "shutdown!".to_owned(),
                args: vec![],
            },
        ))
        .unwrap();
        loop {
            let message = a_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            if matches!(
                message,
                FromServer::Notification(ServerNotification::Shutdown)
            ) {
                break;
            }
        }
        handle.join().unwrap().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn an_evicted_client_is_torn_down_like_any_disconnect() {
        // Overflowing the outbound queue drops the *connection*, which
        // takes the server's ordinary `Disconnected` teardown path. The
        // evicted peer sees its buffered prefix and then EOF, as if the server
        // process had gone away, and the daemon stops cleanly.
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = iota_protocol::listen(&path).unwrap();
        let handle = std::thread::spawn(move || Server::new().unwrap().serve_socket(listener));

        let a = iota_protocol::connect(&path).unwrap();
        hello(&a);
        let a_rx = a.receiver_clone();
        let mut b = stalled_client(&path);
        // Set while B's socket is still healthy: once the server has evicted
        // and closed the connection, macOS refuses `setsockopt(2)` on a socket
        // shut down in both directions with EINVAL (xnu `sosetoptlock`), where
        // Linux still accepts it.
        b.set_read_timeout(Some(Duration::from_secs(10))).unwrap();

        flood(&a, &a_rx);

        // A is unharmed by B's eviction: one more edit, one more render.
        a.send(FromClient::Notification(ClientNotification::TextInput {
            text: "!".to_owned(),
        }))
        .unwrap();
        loop {
            let message = a_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            if render_parts(&message).is_some() {
                break;
            }
        }

        // B finally reads: whatever fit in the socket, then EOF.
        let mut buf = vec![0u8; 64 * 1024];
        let mut buffered = 0usize;
        loop {
            match b.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => buffered += n,
                Err(err) => panic!("the evicted client's socket never reached EOF: {err}"),
            }
        }
        assert!(
            buffered > 0,
            "the evicted client should still see the prefix it was sent",
        );

        a.send(FromClient::Notification(
            ClientNotification::ExecuteCommand {
                command: "shutdown!".to_owned(),
                args: vec![],
            },
        ))
        .unwrap();
        loop {
            let message = a_rx.recv_timeout(Duration::from_secs(10)).unwrap();
            if matches!(
                message,
                FromServer::Notification(ServerNotification::Shutdown)
            ) {
                break;
            }
        }
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn detach_returns_to_own_view() {
        // A mirror can detach back to its own view: later input
        // drives *its* view and caret, tagged with its own wire id, not the
        // shared primary's.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        for ch in ['a', 'b'] {
            client_a.send(char_key(ch)).unwrap();
            let _ = client_a.recv().unwrap();
        }

        hello(&client_b);
        mirror(&client_b); // B focuses A's primary; shared caret at col 2.

        client_b
            .send(FromClient::Notification(ClientNotification::DetachView))
            .unwrap();
        client_b.send(char_key('Z')).unwrap();

        // The insert goes into B's own view (wire id 0, caret was at origin),
        // making "Zab" with B's caret at column 1.
        loop {
            let msg = client_b.recv().unwrap();
            if let Some((view, text, column)) = render_parts(&msg)
                && text == "Zab"
            {
                assert_eq!(view, WireViewId(0), "detach returns B to its own wire view");
                assert_eq!(column, 1, "B types at its own caret, not the shared one");
                break;
            }
        }

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn mirror_survives_the_owners_disconnect() {
        // The primary is the durable seat: after the client that opened
        // it leaves, a new client can still mirror it and sees its content/caret.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        for ch in ['a', 'b'] {
            client_a.send(char_key(ch)).unwrap();
            let _ = client_a.recv().unwrap();
        }
        drop(client_a); // A leaves; the primary seat must persist.

        hello(&client_b);
        client_b
            .send(FromClient::Request {
                id: RequestId(1),
                request: ClientRequest::AttachView,
            })
            .unwrap();
        let (_, text, column) = loop {
            let msg = client_b.recv().unwrap();
            if let Some(parts) = render_parts(&msg) {
                break parts;
            }
        };
        assert_eq!(text, "ab", "B mirrors A's persisted content");
        assert_eq!(column, 2, "B sees A's caret on the persisted primary seat");

        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn second_hello_is_rejected() {
        // A connection negotiates once; a second `Hello` is a client bug.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        client
            .send(FromClient::Request {
                id: RequestId(9),
                request: ClientRequest::Hello {
                    client_name: "again".to_owned(),
                    version: PROTOCOL_VERSION,
                },
            })
            .unwrap();
        match client.recv().unwrap() {
            FromServer::Response {
                id: RequestId(9),
                result: Err(ProtocolError::BadRequest(msg)),
            } => assert!(msg.contains("already connected"), "got: {msg}"),
            other => panic!("expected BadRequest, got {other:?}"),
        }

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn attach_before_hello_is_rejected() {
        // `AttachView` before `Hello` is rejected: it would otherwise
        // drive the primary view with no version negotiated.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        client
            .send(FromClient::Request {
                id: RequestId(3),
                request: ClientRequest::AttachView,
            })
            .unwrap();
        match client.recv().unwrap() {
            FromServer::Response {
                id: RequestId(3),
                result: Err(ProtocolError::BadRequest(msg)),
            } => assert!(msg.contains("hello"), "got: {msg}"),
            other => panic!("expected BadRequest, got {other:?}"),
        }

        drop(client); // never fully connected; the loop ends when it leaves.
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn hello_with_a_mismatched_major_is_rejected() {
        // A client speaking a different major cannot be made compatible by
        // minor-negotiation; the connection is rejected before any view opens.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        let client_version = ProtocolVersion::new(PROTOCOL_VERSION.major + 1, 0);
        client
            .send(FromClient::Request {
                id: RequestId(0),
                request: ClientRequest::Hello {
                    client_name: "future".to_owned(),
                    version: client_version,
                },
            })
            .unwrap();
        match client.recv().unwrap() {
            FromServer::Response {
                id: RequestId(0),
                result:
                    Err(ProtocolError::IncompatibleVersion {
                        server: server_version,
                        client: reported_client_version,
                    }),
            } => {
                assert_eq!(server_version, PROTOCOL_VERSION);
                assert_eq!(reported_client_version, client_version);
            }
            other => panic!("expected IncompatibleVersion, got {other:?}"),
        }

        // No session was ever established, so nothing else — no view, layout,
        // or render notification — follows the rejection.
        assert_eq!(client.try_recv().unwrap(), None);

        drop(client); // never fully connected; the loop ends when it leaves.
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn a_2_1_client_is_refused() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        client
            .send(FromClient::Request {
                id: RequestId(0),
                request: ClientRequest::Hello {
                    client_name: "older".to_owned(),
                    version: ProtocolVersion::new(2, 1),
                },
            })
            .unwrap();
        assert_eq!(
            client.recv().unwrap(),
            FromServer::Response {
                id: RequestId(0),
                result: Err(ProtocolError::IncompatibleVersion {
                    server: PROTOCOL_VERSION,
                    client: ProtocolVersion::new(2, 1),
                }),
            }
        );

        drop(client);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn hello_negotiates_the_min_minor() {
        // `HelloResult.version` is the version the server agreed to speak: the
        // lower minor under the shared major, not an echo of the client's.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        client
            .send(FromClient::Request {
                id: RequestId(0),
                request: ClientRequest::Hello {
                    client_name: "newer".to_owned(),
                    version: ProtocolVersion::new(
                        PROTOCOL_VERSION.major,
                        PROTOCOL_VERSION.minor + 5,
                    ),
                },
            })
            .unwrap();
        match client.recv().unwrap() {
            FromServer::Response {
                result: Ok(ServerResponse::Hello(result)),
                ..
            } => {
                assert_eq!(result.version.major, PROTOCOL_VERSION.major);
                assert_eq!(
                    result.version.minor, PROTOCOL_VERSION.minor,
                    "server agrees down to its own lower minor",
                );
            }
            other => panic!("expected Hello ok, got {other:?}"),
        }

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn views_to_close_spares_the_primary_and_shared_views() {
        // The teardown helper closes only the departing connection's own
        // unshared views: the primary seat and any view a live session still
        // holds are spared, and a core view registered under several wire ids
        // (a mirror is a second registration) is closed at most once.
        let mut editor = Editor::new();
        let buffer = editor.create_buffer_from_text("");
        let primary = editor.open_view(buffer).unwrap();
        let shared = editor.open_view(buffer).unwrap();
        let owned = editor.open_view(buffer).unwrap();

        let mut departing = Connection::new();
        let primary_wire = departing.register_view(primary);
        departing.own_view = Some(primary_wire);
        departing.register_view(shared);
        let _dup = departing.register_view(owned);
        let _dup_again = departing.register_view(owned); // same core, second wire id

        let spared: HashSet<CoreViewId> = [shared].into_iter().collect();
        let to_close = views_to_close(departing.views.values().copied(), &spared, Some(primary));

        assert_eq!(
            to_close,
            vec![owned],
            "only the departing connection's own unshared view closes, once",
        );
    }

    // ── Server-initiated requests, mode/cursor/layout emission ─────────────

    /// An escape keystroke (leaves vim insert for normal).
    fn esc_key() -> FromClient {
        FromClient::Notification(ClientNotification::Key(KeyEvent::new(
            KeyCode::Escape,
            Modifiers::NONE,
        )))
    }

    /// Drain a client's stream until the server issues a request; return its id
    /// and payload, skipping any renders/notifications in between.
    fn recv_request(client: &iota_protocol::ClientTransport) -> (RequestId, ServerRequest) {
        loop {
            if let FromServer::Request { id, request } = client.recv().unwrap() {
                return (id, request);
            }
        }
    }

    /// Drain until both a `ModeChanged` and a `CursorStyle` have arrived (their
    /// relative order is unimportant), returning the mode and shape.
    fn recv_mode_and_style(
        client: &iota_protocol::ClientTransport,
    ) -> (String, iota_protocol::CursorShape) {
        let mut mode = None;
        let mut shape = None;
        loop {
            match client.recv().unwrap() {
                FromServer::Notification(ServerNotification::ModeChanged { mode: m, .. }) => {
                    mode = Some(m);
                }
                FromServer::Notification(ServerNotification::CursorStyle { style, .. }) => {
                    shape = Some(style.shape);
                }
                _ => continue,
            }
            if let (Some(mode), Some(shape)) = (&mode, &shape) {
                return (mode.clone(), *shape);
            }
        }
    }

    /// Drain until a full snapshot at `version` arrives (skipping stale observer
    /// snapshots queued from earlier edits); return its concatenated line text.
    fn snapshot_text_at(client: &iota_protocol::ClientTransport, version: u64) -> String {
        loop {
            if let FromServer::Notification(ServerNotification::ViewSnapshot(snap)) =
                client.recv().unwrap()
                && snap.version == version
            {
                return snap
                    .lines
                    .iter()
                    .flat_map(|line| line.spans.iter().map(|span| span.text.as_str()))
                    .collect();
            }
        }
    }

    /// Drain until a render whose concatenated text contains `needle`.
    fn recv_render_containing(client: &iota_protocol::ClientTransport, needle: &str) {
        loop {
            let msg = client.recv().unwrap();
            if let Some((_, text, _)) = render_parts(&msg)
                && text.contains(needle)
            {
                return;
            }
        }
    }

    /// A command that prompts and inserts the answer, or reports a cancel. This
    /// drives the full suspend/resume round trip from Lua.
    const ASK_COMMAND: &str = r#"
        iota.command.define("ask", function(ctx)
            local a = iota.prompt("Name? ")
            if a then ctx.view:insert(a) else iota.message("cancelled") end
        end)
    "#;

    #[test]
    fn prompt_round_trip() {
        // A command suspends on `iota.prompt`; the server relays a `Prompt`
        // request, feeds the answer back, and the resumed command edits.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(ASK_COMMAND).unwrap();
            srv.run(server)
        });

        hello(&client);
        client
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "ask".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();

        let (id, request) = recv_request(&client);
        match request {
            ServerRequest::Prompt { message, default } => {
                assert_eq!(message, "Name? ");
                assert_eq!(default, None);
            }
            other => panic!("expected Prompt, got {other:?}"),
        }

        client
            .send(FromClient::Response {
                id,
                response: ClientResponse::Prompt {
                    answer: Some("bob".to_owned()),
                },
            })
            .unwrap();

        recv_render_containing(&client, "bob");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn declined_prompt_resumes_nil() {
        // A declined prompt resumes the command with `nil`: no edit, but
        // the command's cancel branch runs, so a message still arrives (no hang).
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(ASK_COMMAND).unwrap();
            srv.run(server)
        });

        hello(&client);
        client
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "ask".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();

        let (id, _) = recv_request(&client);
        client
            .send(FromClient::Response {
                id,
                response: ClientResponse::Prompt { answer: None },
            })
            .unwrap();

        let cancelled = loop {
            if let FromServer::Notification(ServerNotification::MessageArea { text }) =
                client.recv().unwrap()
            {
                break text;
            }
        };
        assert_eq!(cancelled, "cancelled");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn response_from_wrong_connection_is_ignored() {
        // A response is honored only from the connection the request was sent
        // to: B answering A's prompt is dropped, so A's own answer still
        // resumes the command.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(ASK_COMMAND).unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "ask".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();
        let (id, _) = recv_request(&client_a);

        // B tries to answer A's request; it must be ignored.
        client_b
            .send(FromClient::Response {
                id,
                response: ClientResponse::Prompt {
                    answer: Some("evil".to_owned()),
                },
            })
            .unwrap();

        // Now A answers, which proves that B did not consume the request.
        client_a
            .send(FromClient::Response {
                id,
                response: ClientResponse::Prompt {
                    answer: Some("bob".to_owned()),
                },
            })
            .unwrap();
        recv_render_containing(&client_a, "bob");

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn disconnect_with_pending_prompt_resolves_nil() {
        // A client that drops with a prompt outstanding must not hang the loop:
        // its parked command is resolved `nil` on teardown, and the server
        // keeps serving the other client.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(ASK_COMMAND).unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "ask".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();
        recv_request(&client_a); // the prompt is now pending on A
        drop(client_a);

        // The server still responds to B after A vanishes mid-prompt.
        client_b.send(char_key('Q')).unwrap();
        recv_render_containing(&client_b, "Q");

        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn vim_clipboard_round_trip() {
        // `"+yy` writes the line to the wire clipboard (fire-and-forget);
        // `"+p` reads it back over a server request and pastes it.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.enable_vim_bindings().unwrap();
            srv.run(server)
        });

        hello(&client);

        // Type a line, then leave insert for normal (like vim_colon_q_quits).
        client
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "hello".to_owned(),
            }))
            .unwrap();
        client.send(esc_key()).unwrap();

        // `"+yy`: yank the line into the system-clipboard register.
        for ch in ['"', '+', 'y', 'y'] {
            client.send(char_key(ch)).unwrap();
        }
        let (write_id, request) = recv_request(&client);
        match request {
            ServerRequest::ClipboardWrite { register, text } => {
                assert_eq!(register.as_deref(), Some("+"));
                assert_eq!(text, "hello\n");
            }
            other => panic!("expected ClipboardWrite, got {other:?}"),
        }
        client
            .send(FromClient::Response {
                id: write_id,
                response: ClientResponse::Ack,
            })
            .unwrap();

        // `"+p`: read the clipboard back and paste it.
        for ch in ['"', '+', 'p'] {
            client.send(char_key(ch)).unwrap();
        }
        let (read_id, request) = recv_request(&client);
        match request {
            ServerRequest::ClipboardRead { register } => {
                assert_eq!(register.as_deref(), Some("+"));
            }
            other => panic!("expected ClipboardRead, got {other:?}"),
        }
        client
            .send(FromClient::Response {
                id: read_id,
                response: ClientResponse::Clipboard {
                    text: Some("clip\n".to_owned()),
                },
            })
            .unwrap();
        recv_render_containing(&client, "clip");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn mode_changed_and_cursor_style_on_insert() {
        // Entering/leaving vim insert emits `ModeChanged` + `CursorStyle`
        // to the actor *and* a mirror sharing its view.
        use iota_protocol::CursorShape;

        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.enable_vim_bindings().unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);
        mirror(&client_b); // B shares A's caret, so it shares its mode/shape.

        // The fresh vim view already opens in `normal` (the vim package
        // claims the engine's default view state), so no initial `Esc` is
        // needed to reach it before exercising the insert/normal round trip.
        client_a.send(char_key('i')).unwrap();
        assert_eq!(
            recv_mode_and_style(&client_a),
            ("insert".to_owned(), CursorShape::Bar)
        );
        assert_eq!(
            recv_mode_and_style(&client_b),
            ("insert".to_owned(), CursorShape::Bar),
            "the mirror shares the caret's shape",
        );

        client_a.send(esc_key()).unwrap();
        assert_eq!(
            recv_mode_and_style(&client_a),
            ("normal".to_owned(), CursorShape::Block)
        );
        assert_eq!(
            recv_mode_and_style(&client_b),
            ("normal".to_owned(), CursorShape::Block)
        );

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn layout_update_on_hello_and_resize() {
        // The one-window layout is pinned on hello and re-emitted on resize with
        // the new drawable size.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        client
            .send(FromClient::Request {
                id: RequestId(0),
                request: ClientRequest::Hello {
                    client_name: "test".to_owned(),
                    version: PROTOCOL_VERSION,
                },
            })
            .unwrap();
        // Response, style table, then the layout, before the initial snapshot.
        client.recv().unwrap();
        client.recv().unwrap();
        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::LayoutUpdate(layout)) => {
                assert_eq!(layout.windows.len(), 1);
                let window = layout.windows[0];
                assert_eq!(window.id, WindowId(0));
                assert_eq!(window.view, WireViewId(0));
                assert_eq!((window.width, window.height), (80, 24));
            }
            other => panic!("expected layout, got {other:?}"),
        }
        // The scratch view's first render is preceded by a ViewInfo.
        assert!(matches!(
            client.recv().unwrap(),
            FromServer::Notification(ServerNotification::ViewInfo(_))
        ));
        assert!(matches!(
            client.recv().unwrap(),
            FromServer::Notification(ServerNotification::ViewSnapshot(_))
        ));

        client
            .send(FromClient::Notification(ClientNotification::Resize {
                width: 100,
                height: 40,
            }))
            .unwrap();
        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::LayoutUpdate(layout)) => {
                let window = layout.windows[0];
                assert_eq!((window.width, window.height), (100, 40));
            }
            other => panic!("expected layout, got {other:?}"),
        }

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn two_clients_converge() {
        // Interleaved edits from two independent views on the shared buffer leave
        // both clients rendering the same final text.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        // Round-trip each edit (drain the actor's render) so they serialize.
        for (client, ch) in [
            (&client_a, 'a'),
            (&client_b, 'b'),
            (&client_a, 'c'),
            (&client_b, 'd'),
        ] {
            client
                .send(FromClient::Notification(ClientNotification::TextInput {
                    text: ch.to_string(),
                }))
                .unwrap();
            loop {
                if render_parts(&client.recv().unwrap()).is_some() {
                    break;
                }
            }
        }

        // A resize to a new size forces each a full snapshot (a same-size resize
        // is a no-op); four edits leave the shared buffer at version 4, the
        // version both must converge on.
        for client in [&client_a, &client_b] {
            client
                .send(FromClient::Notification(ClientNotification::Resize {
                    width: 100,
                    height: 40,
                }))
                .unwrap();
        }
        let text_a = snapshot_text_at(&client_a, 4);
        let text_b = snapshot_text_at(&client_b, 4);
        assert_eq!(
            text_a, text_b,
            "both clients converge on the same buffer text"
        );

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    // ── Viewport & scrolling ──────────────────────────────────────────────

    /// One arrow-`Down` key notification (base moves the caret down a line).
    fn down_key() -> FromClient {
        FromClient::Notification(ClientNotification::Key(KeyEvent::new(
            KeyCode::Down,
            Modifiers::NONE,
        )))
    }

    /// One arrow-`Up` key notification.
    fn up_key() -> FromClient {
        FromClient::Notification(ClientNotification::Key(KeyEvent::new(
            KeyCode::Up,
            Modifiers::NONE,
        )))
    }

    /// One `Enter` key notification (base inserts a newline).
    fn cr_key() -> FromClient {
        FromClient::Notification(ClientNotification::Key(KeyEvent::new(
            KeyCode::Enter,
            Modifiers::NONE,
        )))
    }

    /// Block until the next render (snapshot or delta), discarding any other
    /// notifications in between; every input yields exactly one render.
    fn recv_render(client: &iota_protocol::ClientTransport) -> FromServer {
        loop {
            let msg = client.recv().unwrap();
            if render_parts(&msg).is_some() {
                return msg;
            }
        }
    }

    /// The `top_line` of a render message when it is a snapshot; `None` for a
    /// delta or anything else (only snapshots carry the viewport origin).
    fn snapshot_top_line(message: &FromServer) -> Option<u64> {
        match message {
            FromServer::Notification(ServerNotification::ViewSnapshot(snap)) => {
                Some(snap.place.top_line)
            }
            _ => None,
        }
    }

    /// Load `n` numbered lines into the focused view and return the caret to the
    /// top (line 0, top_line 0), draining every render the process emits.
    fn load_and_top(client: &iota_protocol::ClientTransport, n: usize) {
        let text = (0..n)
            .map(|i| format!("line{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        client
            .send(FromClient::Notification(ClientNotification::TextInput {
                text,
            }))
            .unwrap();
        recv_render(client);
        // The load parks the caret on the last line (past the window, so it
        // scrolled); walk it back to line 0 with existing arrow motions.
        for _ in 0..(n + 5) {
            client.send(up_key()).unwrap();
            recv_render(client);
        }
    }

    /// A wheel turn's report: `view` scrolled to `first_line`, as the
    /// connection's `serial`th for that view.
    fn scroll_to(view: WireViewId, serial: u64, first_line: u64) -> FromClient {
        FromClient::Notification(ClientNotification::ViewportMoved {
            view,
            serial,
            version: 0,
            placement: 0,
            first_line,
            line_count: 24,
            by_user: true,
        })
    }

    /// The view, place and first line's text of a render message.
    fn render_place(message: &FromServer) -> (WireViewId, Place, Option<String>) {
        let (view, place, lines) = match message {
            FromServer::Notification(ServerNotification::ViewSnapshot(s)) => {
                (s.view, s.place, &s.lines)
            }
            FromServer::Notification(ServerNotification::ViewDelta(d)) => {
                (d.view, d.place, &d.lines)
            }
            other => panic!("expected a render, got {other:?}"),
        };
        let text = lines.first().map(|line| {
            line.spans
                .iter()
                .map(|span| span.text.as_str())
                .collect::<String>()
        });
        (view, place, text)
    }

    #[test]
    fn caret_past_bottom_scrolls_the_view() {
        // Driving the caret below the last visible row scrolls the view so
        // it reappears at the bottom row. The render is a snapshot with the
        // corrected top.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        load_and_top(&client, 40);

        // From line 0, 30 downs reach line 30; the default 24-row window then
        // shows lines 7..=30, so the clamp settles top_line at 30 - 23 = 7.
        let mut last = None;
        for _ in 0..30 {
            client.send(down_key()).unwrap();
            last = Some(recv_render(&client));
        }
        assert_eq!(
            snapshot_top_line(&last.unwrap()),
            Some(7),
            "the caret past the bottom scrolls to reveal it at the last row",
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn typing_at_the_bottom_row_scrolls_by_one() {
        // A caret sitting on the last visible row, pushed one line past it,
        // advances the viewport by exactly one line.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);

        // 23 newlines put the caret on line 23, the last visible row of the
        // default 24-row window, with top_line still 0.
        client
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "\n".repeat(23),
            }))
            .unwrap();
        recv_render(&client);

        // A newline at the bottom moves the caret to line 24, one past the
        // window, so the view scrolls from top_line 0 to 1.
        client.send(cr_key()).unwrap();
        assert_eq!(
            snapshot_top_line(&recv_render(&client)),
            Some(1),
            "typing past the bottom row advances the viewport by one",
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn wheel_peek_survives_and_caret_snaps_back() {
        // A `ViewportMoved` (wheel) peek leaves the caret alone, so the
        // caret-moved gate does not snap it back and the peeked top
        // holds. The next caret motion then trips the clamp and pulls the view
        // back.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        load_and_top(&client, 40);

        // Peek to line 10 with the caret still at line 0: the render honors the
        // peeked top (no snap-back), because the caret did not move.
        client
            .send(scroll_to(iota_protocol::ViewId(0), 1, 10))
            .unwrap();
        assert_eq!(
            snapshot_top_line(&recv_render(&client)),
            Some(10),
            "a wheel peek with an unmoved caret is not snapped back",
        );

        // One caret move now trips the clamp: the caret (line 1) is above the
        // peeked window, so the view snaps to put it at the top.
        client.send(down_key()).unwrap();
        assert_eq!(
            snapshot_top_line(&recv_render(&client)),
            Some(1),
            "the next caret motion snaps the viewport back to the caret",
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn a_scroll_is_acknowledged_even_when_it_changes_nothing() {
        // A client that sent a report waits for the render carrying its
        // serial, so a scroll that moves nothing has to be answered like one
        // that does, and one past the end has to land somewhere.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));
        let view = iota_protocol::ViewId(0);

        hello(&client);
        load_and_top(&client, 40);

        client.send(scroll_to(view, 1, 0)).unwrap();
        let (_, place, _) = render_place(&recv_render(&client));
        assert_eq!((place.report, place.top_line), (1, 0));

        client.send(scroll_to(view, 2, 5_000)).unwrap();
        let (_, place, text) = render_place(&recv_render(&client));
        assert_eq!((place.report, place.top_line), (2, 39));
        assert_eq!(text.as_deref(), Some("line39"), "the last line is on top");

        // The acknowledgment stands on later renders, and an older serial
        // arriving late does not take it back.
        client.send(scroll_to(view, 1, 39)).unwrap();
        let (_, place, _) = render_place(&recv_render(&client));
        assert_eq!(place.report, 2);

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn a_scroll_of_an_unfocused_window_is_acknowledged_there() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        resize(&client, 80, 24);
        client.send(text_input("one\ntwo")).unwrap();
        recv_render(&client);
        client.send(execute("split")).unwrap();
        let layout = recv_layout(&client);
        let focused = layout.focused;
        let other = layout
            .windows
            .iter()
            .map(|window| window.view)
            .find(|&view| view != focused)
            .unwrap();
        recv_render(&client);
        recv_render(&client);

        // Already on top: nothing but the report makes this window stale, and
        // it is acknowledged once. The keys behind it render the focused view
        // alone.
        client.send(scroll_to(other, 1, 0)).unwrap();
        client.send(up_key()).unwrap();
        client.send(up_key()).unwrap();
        let (view, place, _) = render_place(&recv_render(&client));
        assert_eq!((view, place.report), (focused, 0));
        let (view, place, _) = render_place(&recv_render(&client));
        assert_eq!((view, place.report), (other, 1));

        assert_eq!(render_place(&recv_render(&client)).0, focused);
        assert_eq!(render_place(&recv_render(&client)).0, focused);

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn resize_updates_the_view_height() {
        // After a `Resize` the window follows its caret by the new
        // height — a 10-row window puts a caret on line 15 at the bottom, so
        // top_line = 15 - 9 = 6.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        load_and_top(&client, 30);

        client
            .send(FromClient::Notification(ClientNotification::Resize {
                width: 80,
                height: 10,
            }))
            .unwrap();
        recv_render(&client); // the resize's forced snapshot (top_line still 0)

        let mut last = None;
        for _ in 0..15 {
            client.send(down_key()).unwrap();
            last = Some(recv_render(&client));
        }
        assert_eq!(
            snapshot_top_line(&last.unwrap()),
            Some(6),
            "the clamp uses the resized 10-row height (15 - 9 = 6)",
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn mirror_shares_the_scroll() {
        // A client that mirrors A's view opens its window where A's is —
        // B's attach snapshot carries the top A scrolled to. A scrolls first
        // (before B connects) to keep the sequence tight.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        load_and_top(&client_a, 40);

        // A drives its caret past the bottom; the shared view scrolls to top 7.
        for _ in 0..30 {
            client_a.send(down_key()).unwrap();
            recv_render(&client_a);
        }

        // B connects and mirrors A's primary view; its first render of the
        // shared view must carry the same scroll top.
        hello(&client_b);
        client_b
            .send(FromClient::Request {
                id: RequestId(1),
                request: ClientRequest::AttachView,
            })
            .unwrap();
        assert_eq!(
            snapshot_top_line(&recv_render(&client_b)),
            Some(7),
            "the mirror shares the scrolled view's top_line",
        );

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    // ── Places of windows (docs/display.org) ──────────────────────────────

    /// A serve loop stepped by hand, on `line 0` up to `line 199`, for tests
    /// that look inside it between two messages.
    struct Stage {
        serve: ServeLoop,
        events: crossbeam_channel::Receiver<ServerEvent>,
        clients: Vec<iota_protocol::ClientTransport>,
        /// What each client last saw of its focused window.
        seen: Vec<Seen>,
        /// What the client library makes of the messages to each client.
        models: Vec<iota_client::Client>,
        /// Where the messages of `models` arrive.
        outboxes: Vec<ServerTransport>,
    }

    #[derive(Debug, Clone, Default)]
    struct Seen {
        place: Option<Place>,
        caret: u64,
        renders: usize,
        /// All the last look found, of every window.
        sent: Vec<ServerNotification>,
    }

    /// A client that takes in what it is given, and where what it says arrives.
    /// Connecting waits for a render, so it has been given an empty one.
    fn model_client() -> (iota_client::Client, ServerTransport) {
        let (client, server) = in_process();
        let hello = iota_protocol::HelloResult {
            server_name: "test".to_owned(),
            version: PROTOCOL_VERSION,
        };
        let id = RequestId(0);
        let result = Ok(ServerResponse::Hello(hello));
        server.send(FromServer::Response { id, result }).unwrap();
        let empty = ServerNotification::ViewSnapshot(iota_protocol::ViewSnapshot {
            view: WireViewId(0),
            version: 0,
            place: Place::default(),
            lines: vec![],
            cursors: vec![],
        });
        server.send(FromServer::Notification(empty)).unwrap();
        let client = iota_client::Client::connect(client, "test").unwrap();
        server.recv().unwrap(); // its Hello
        (client, server)
    }

    fn resize_to(height: u32) -> FromClient {
        FromClient::Notification(ClientNotification::Resize { width: 80, height })
    }

    fn end_key() -> FromClient {
        FromClient::Notification(ClientNotification::Key(KeyEvent::new(
            KeyCode::End,
            Modifiers::NONE,
        )))
    }

    fn page_down_key() -> FromClient {
        FromClient::Notification(ClientNotification::Key(KeyEvent::new(
            KeyCode::PageDown,
            Modifiers::NONE,
        )))
    }

    impl Stage {
        /// One client for each of `heights`. The first opens the view that is
        /// there to mirror.
        fn new(heights: &[u32]) -> Self {
            let (serve, events) = Server::new().unwrap().into_loop(None).unwrap();
            let text: String = (0..200).map(|line| format!("line {line}\n")).collect();
            serve.runtime.lua().globals().set("text", text).unwrap();
            serve
                .runtime
                .exec("iota.buffers()[1]:insert(0, text)")
                .unwrap();
            let mut stage = Self {
                serve,
                events,
                clients: Vec::new(),
                seen: Vec::new(),
                models: Vec::new(),
                outboxes: Vec::new(),
            };
            for &height in heights {
                let client = stage.join();
                stage.send(client, resize_to(height));
            }
            stage
        }

        /// Mirrors of one view, one for each of `heights`.
        fn mirrors(heights: &[u32]) -> Self {
            let mut stage = Self::new(heights);
            for client in 1..heights.len() {
                stage.attach(client);
            }
            stage
        }

        fn join(&mut self) -> usize {
            let (client, server) = in_process();
            self.serve.register_session(server);
            self.clients.push(client);
            self.seen.push(Seen::default());
            let (model, outbox) = model_client();
            self.models.push(model);
            self.outboxes.push(outbox);
            let hello = ClientRequest::Hello {
                client_name: "test".to_owned(),
                version: PROTOCOL_VERSION,
            };
            self.request(self.clients.len() - 1, hello);
            self.clients.len() - 1
        }

        fn attach(&mut self, client: usize) {
            self.request(client, ClientRequest::AttachView);
        }

        fn request(&mut self, client: usize, request: ClientRequest) {
            let id = RequestId(0);
            self.send(client, FromClient::Request { id, request });
        }

        fn send(&mut self, client: usize, message: FromClient) {
            self.serve.handle_client_message(client as ConnId, message);
            for session in self.serve.sessions.values() {
                let conn = &session.conn;
                assert!(conn.places.keys().all(|wire| conn.views.contains_key(wire)));
            }
            self.look();
        }

        /// Let the clients take in what they were sent.
        fn look(&mut self) {
            for (id, client) in self.clients.iter().enumerate() {
                let seen = &mut self.seen[id];
                seen.renders = 0;
                seen.sent.clear();
                while let Ok(Some(message)) = client.try_recv() {
                    if let FromServer::Notification(notification) = &message {
                        seen.sent.push(notification.clone());
                        self.models[id].apply_message(message.clone()).unwrap();
                    }
                    if render_parts(&message).is_none() {
                        continue;
                    }
                    let (view, place, _) = render_place(&message);
                    let cursors = match &message {
                        FromServer::Notification(ServerNotification::ViewSnapshot(s)) => &s.cursors,
                        FromServer::Notification(ServerNotification::ViewDelta(d)) => &d.cursors,
                        _ => continue,
                    };
                    let focused = self.serve.sessions.get(&(id as ConnId));
                    if focused.and_then(|session| session.conn.focused) == Some(view) {
                        seen.place = Some(place);
                        seen.caret = cursors.iter().find(|cursor| cursor.primary).unwrap().line;
                        seen.renders += 1;
                    }
                }
            }
        }

        /// The end of a client that hung up.
        fn hang_up(&mut self, client: usize) {
            self.serve.remove_session(client as ConnId);
            self.serve.finish_event();
            self.look();
        }

        fn conn(&self, client: usize) -> &Connection {
            &self.serve.sessions[&(client as ConnId)].conn
        }

        fn focused(&self, client: usize) -> WireViewId {
            self.conn(client).focused.unwrap()
        }

        fn top(&self, client: usize) -> u64 {
            self.seen[client].place.unwrap().top_line
        }

        fn wheel_to(&mut self, client: usize, line: u64) {
            let serial = self.seen[client].place.unwrap().report + 1;
            self.send(client, scroll_to(self.focused(client), serial, line));
        }

        /// The marks and the scroll anchors on the text every test starts on.
        fn held(&self) -> (usize, usize) {
            let editor = self.serve.runtime.lua().app_data_ref::<Editor>().unwrap();
            let text = editor.buffer(self.serve.shared_buffer).unwrap();
            (text.mark_count(), text.scroll_anchor_count())
        }

        /// Run what the background has finished, until `done`.
        fn background_until(&mut self, done: impl Fn(&Self) -> bool) {
            while !done(self) {
                self.events.recv_timeout(Duration::from_secs(5)).unwrap();
                self.serve.drain_background();
                self.look();
            }
        }

        /// Type nothing until no chord is pending.
        fn wait_out_the_chord(&mut self) {
            while let Some(due) = self.serve.input.next_deadline(self.serve.runtime.lua()) {
                if self.events.recv_deadline(due).is_err() {
                    self.serve.fire_due_segments();
                    self.serve.fire_which_key();
                }
            }
            self.look();
        }
    }

    #[test]
    fn mirrors_of_different_heights_each_show_the_caret() {
        let mut stage = Stage::mirrors(&[10, 40]);
        for _ in 0..45 {
            stage.send(0, down_key());
        }
        assert_eq!((stage.seen[0].caret, stage.seen[1].caret), (45, 45));
        assert_eq!((stage.top(0), stage.top(1)), (36, 6));
        for _ in 0..12 {
            stage.send(1, up_key());
        }
        assert_eq!((stage.top(0), stage.top(1)), (33, 6));
    }

    /// The server settles where a mirror goes and counts that, so that the
    /// mirror's client does not take it for an edit. The view's own caret
    /// brings either one back.
    #[test]
    fn a_scroll_moves_the_other_mirror() {
        let mut stage = Stage::mirrors(&[10, 40]);
        let before = stage.seen[1].place.unwrap();
        stage.wheel_to(0, 60);
        assert_eq!((stage.top(0), stage.top(1)), (60, 60));
        let (own, other) = (stage.seen[0].place.unwrap(), stage.seen[1].place.unwrap());
        assert_eq!((own.report, other.report), (1, 0));
        assert_eq!(other.placement, before.placement + 1);
        assert!(!own.following && !other.following);

        // Nothing is left of the scroll: a motion takes both to the caret, and
        // an unrelated input of the other client is not a second scroll.
        stage.send(1, down_key());
        assert_eq!((stage.top(0), stage.top(1)), (1, 1));
        stage.wheel_to(1, 30);
        stage.send(0, resize_to(12));
        assert_eq!((stage.top(0), stage.top(1)), (30, 30));
    }

    /// Scrolling to where the window is already ends the following, which its
    /// mirror has to hear of although no line on its screen changes.
    #[test]
    fn a_scroll_that_moves_nothing_reaches_the_other_mirror_once() {
        let mut stage = Stage::mirrors(&[10, 40]);
        let elsewhere = stage.join();
        stage.wheel_to(0, 0);
        assert_eq!(stage.seen[1].renders, 1);
        assert!(!stage.seen[1].place.unwrap().following);
        stage.wheel_to(elsewhere, 5);
        assert_eq!((stage.seen[0].renders, stage.seen[1].renders), (0, 0));
    }

    #[test]
    fn an_edit_above_a_scrolled_window_keeps_its_first_line() {
        // The second client has a view of its own.
        let mut stage = Stage::new(&[10, 40]);
        stage.wheel_to(0, 60);
        stage.send(1, text_input("one\ntwo\n"));
        assert_eq!(stage.top(0), 62);

        // A command that waited edits for whoever is looking by then.
        stage
            .serve
            .runtime
            .exec(
                r#"iota.command.define("late", function(ctx)
                     iota.async.sleep(1)
                     iota.buffers()[1]:insert(0, "three\n")
                   end)"#,
            )
            .unwrap();
        stage.send(1, execute("late"));
        assert_eq!(stage.top(0), 62);
        stage.background_until(|stage| stage.top(0) != 62);
        assert_eq!(stage.top(0), 63);
        // Text put before the very first line is on screen where that was.
        assert_eq!((stage.top(1), stage.seen[1].caret), (0, 3));
    }

    #[test]
    fn viewport_answers_for_the_client_typing() {
        let mut stage = Stage::mirrors(&[10, 40]);
        stage.send(0, page_down_key());
        assert_eq!((stage.seen[0].caret, stage.top(0)), (10, 1));
        stage.send(1, page_down_key());
        assert_eq!((stage.seen[1].caret, stage.top(1)), (50, 11));
        stage.send(0, page_down_key());
        assert_eq!((stage.seen[0].caret, stage.top(0)), (60, 51));
    }

    /// What a page key does in a view that does not wrap, down to the bytes of
    /// the messages that answer it: the caret's line, the window's first, and
    /// how many bytes were sent, with a checksum over them.
    #[test]
    fn paging_an_unwrapped_view_is_unchanged() {
        let key = |code, modifiers| {
            FromClient::Notification(ClientNotification::Key(KeyEvent::new(code, modifiers)))
        };
        let ctrl = |letter| {
            let held = Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            };
            key(KeyCode::Char(letter), held)
        };
        let plain = |code| key(code, Modifiers::NONE);
        let paged = |package: &str, keys: &[FromClient]| -> Vec<(u64, u64, usize, u32)> {
            let mut stage = Stage::new(&[10]);
            if !package.is_empty() {
                let load = format!("require({package:?})");
                stage.serve.runtime.exec(&load).unwrap();
            }
            stage.send(0, down_key());
            stage.send(0, plain(KeyCode::Escape));
            let mut paged = Vec::new();
            for key in keys {
                stage.send(0, key.clone());
                let mut bytes = Vec::new();
                for message in &stage.seen[0].sent {
                    bytes.extend(iota_protocol::codec::encode(message).unwrap());
                }
                let sum = bytes.iter().fold(0x811c_9dc5_u32, |sum, &byte| {
                    (sum ^ u32::from(byte)).wrapping_mul(0x0100_0193)
                });
                paged.push((stage.seen[0].caret, stage.top(0), bytes.len(), sum));
            }
            paged
        };
        let (down, up) = (plain(KeyCode::PageDown), plain(KeyCode::PageUp));
        let base = paged("", &[down.clone(), down.clone(), up.clone(), up]);
        let vim = [
            ctrl('f'),
            ctrl('d'),
            ctrl('u'),
            ctrl('b'),
            plain(KeyCode::Char('3')),
            ctrl('f'),
            plain(KeyCode::Char('v')),
            ctrl('f'),
        ];
        let vim = paged("vim", &vim);
        let alt = Modifiers {
            alt: true,
            ..Modifiers::NONE
        };
        let meta = key(KeyCode::Char('v'), alt);
        let emacs = paged("emacs", &[ctrl('v'), ctrl('v'), meta, down]);
        assert_eq!(
            base,
            [
                (11, 2, 162, 602575661),
                (21, 12, 170, 1536718812),
                (11, 11, 170, 2187189557),
                (1, 1, 161, 1545649285),
            ]
        );
        assert_eq!(
            vim,
            [
                (11, 2, 162, 602575661),
                (16, 7, 167, 3032257932),
                (11, 7, 27, 3956559370),
                (1, 1, 161, 1146269310),
                (1, 1, 27, 290238981),
                (31, 22, 170, 1015882438),
                (31, 22, 274, 669044482),
                (41, 32, 173, 768681877),
            ]
        );
        assert_eq!(
            emacs,
            [
                (1, 0, 27, 1424866025),
                (9, 0, 27, 3425022401),
                (1, 0, 27, 1424866025),
                (11, 2, 162, 602575661),
            ]
        );
    }

    /// A command sees the window it scrolls without waiting for the render,
    /// and where the client scrolled it to.
    #[test]
    fn viewport_follows_edits_and_scrolls_of_the_window() {
        let mut stage = Stage::mirrors(&[10, 40]);
        stage
            .serve
            .runtime
            .exec(
                r#"iota.command.define("look", function(ctx)
                     local view = ctx.view:viewport()
                     iota.buffers()[1]:insert(0, "one\n")
                     local edited = ctx.view:viewport()
                     LOOK = { view.top_line, view.height, edited.top_line }
                   end)"#,
            )
            .unwrap();
        let looked = |stage: &Stage| -> Vec<u64> {
            let lua = stage.serve.runtime.lua();
            lua.globals().get("LOOK").unwrap()
        };
        stage.wheel_to(1, 60);
        stage.send(0, execute("look"));
        assert_eq!(looked(&stage), [60, 10, 61]);
        stage.send(1, execute("look"));
        assert_eq!(looked(&stage), [61, 40, 62]);
    }

    /// A binding that waited out its chord moves by the window of the client
    /// that typed it, whoever was heard from since.
    #[test]
    fn viewport_answers_for_the_client_whose_chord_timed_out() {
        let mut stage = Stage::mirrors(&[10, 40]);
        stage
            .serve
            .runtime
            .exec(
                r#"iota.state.define("chords", {
                     fallback = function(_ctx) end,
                     keymaps = { ["g"] = {
                       run = function(ctx) HEIGHT = ctx.view:viewport().height end,
                       ["g"] = { run = function() end },
                     } },
                   })
                   iota.command.define("chords", function(ctx) ctx.view:set_state("chords") end)"#,
            )
            .unwrap();
        stage.send(0, execute("chords"));
        stage.send(0, char_key('g'));
        stage.send(1, resize_to(38));
        stage.wait_out_the_chord();
        let globals = stage.serve.runtime.lua().globals();
        assert_eq!(globals.get::<u64>("HEIGHT").unwrap(), 10);
    }

    /// Attaching puts one window in front of the client, whatever it was split
    /// into, and so does going back to its own view.
    #[test]
    fn a_client_that_attaches_leaves_its_split_behind() {
        let mut stage = Stage::new(&[10, 40]);
        stage.send(1, execute("split"));
        assert_eq!(stage.conn(1).rows_of(stage.focused(1)), 19);
        stage.attach(1);
        assert_eq!(stage.conn(1).rows_of(stage.focused(1)), 40);

        stage.send(1, execute("split"));
        stage.attach(1);
        assert_eq!(stage.conn(1).rows_of(stage.focused(1)), 40);
        assert_eq!(visible_views(stage.conn(1)).len(), 1);

        stage.send(1, execute("split"));
        let detach = ClientNotification::DetachView;
        stage.send(1, FromClient::Notification(detach));
        let own = stage.focused(1);
        assert_eq!(Some(own), stage.conn(1).own_view);
        assert_eq!(stage.conn(1).rows_of(own), 40);
        assert_eq!(visible_views(stage.conn(1))[0].0, own);
    }

    /// Nothing is left of a split once its client attaches or detaches: no view,
    /// no mark, and no window for the next command to lay out.
    #[test]
    fn a_split_that_is_left_is_closed() {
        let mut stage = Stage::new(&[24]);
        // The buffer keeps the caret of the last view closed on it.
        stage.send(0, execute("split"));
        stage.send(0, execute("close-window"));
        let held = |stage: &Stage| {
            let editor = stage.serve.runtime.lua().app_data_ref::<Editor>().unwrap();
            (stage.held(), editor.view_ids().count())
        };
        let detach = || FromClient::Notification(ClientNotification::DetachView);
        let alone = held(&stage);
        let other = stage.join();
        let own = stage.focused(other);
        let two = held(&stage);
        stage.attach(other);
        let mirrored = held(&stage);
        stage.send(other, detach());
        assert_eq!(held(&stage), two, "detached");

        stage.send(other, execute("split"));
        assert_ne!(stage.focused(other), own);
        stage.attach(other);
        assert_eq!(held(&stage), mirrored, "split, attached");
        stage.send(other, execute("split"));
        stage.attach(other);
        assert_eq!(held(&stage), mirrored, "attached, split, attached again");
        stage.send(other, execute("split"));
        stage.send(other, detach());
        assert_eq!(held(&stage), two, "attached, split, detached");
        assert_eq!(stage.focused(other), own);

        stage.send(other, execute("split"));
        let shown = visible_views(stage.conn(other));
        assert_eq!(shown.len(), 2);
        assert!(shown.iter().any(|&(wire, _)| wire == own));
        stage.send(other, detach());
        assert_eq!(held(&stage), two, "split, detached from the other half");

        stage.attach(other);
        stage.send(other, execute("split"));
        stage.send(other, detach());
        stage.hang_up(other);
        assert_eq!(held(&stage), alone, "hung up");
    }

    /// Detach client 1, which has no view of its own to go back to. The client
    /// library turns to the first view it was shown before it hears back.
    fn assert_detach_stays(stage: &mut Stage) {
        let focused = stage.focused(1);
        stage.models[1].detach().unwrap();
        assert_ne!(stage.models[1].primary_view().unwrap().0, focused);
        let detach = stage.outboxes[1].recv().unwrap();
        stage.send(1, detach);
        assert_eq!(stage.focused(1), focused);
        assert_eq!(stage.seen[1].renders, 1);
        let layouts = stage.seen[1].sent.iter().filter_map(|sent| match sent {
            ServerNotification::LayoutUpdate(layout) => Some(layout.focused),
            _ => None,
        });
        assert_eq!(layouts.collect::<Vec<_>>(), [focused]);
        assert_eq!(stage.models[1].primary_view().unwrap().0, focused);

        stage.send(1, down_key());
        assert_eq!(stage.seen[1].renders, 1, "and is answered from there on");
    }

    #[test]
    fn a_detach_after_the_own_view_went_with_its_buffer_stays() {
        let mut stage = Stage::mirrors(&[10, 40]);
        let own = stage.conn(1).own_view.unwrap();
        stage.send(0, execute_with("kill-buffer", &["!"]));
        assert_eq!(stage.conn(1).own_view, Some(own), "nobody noticed");
        assert_detach_stays(&mut stage);

        stage.send(1, execute("split"));
        assert_detach_stays(&mut stage);
        assert_eq!(visible_views(stage.conn(1)).len(), 2, "and so does a split");
    }

    #[test]
    fn a_detach_without_an_own_view_stays() {
        let mut stage = Stage::new(&[10, 40]);
        stage.send(1, execute_with("edit", &["/nonexistent/own.txt"]));
        stage.background_until(|stage| stage.conn(1).own_view.is_none());
        assert_detach_stays(&mut stage);
    }

    /// What a client may do depends on its handshake, not on whether the view
    /// that opened is still there.
    #[test]
    fn a_client_without_an_own_view_can_mirror() {
        let mut stage = Stage::new(&[10, 40]);
        stage.send(1, execute_with("edit", &["/nonexistent/own.txt"]));
        stage.background_until(|stage| stage.conn(1).own_view.is_none());
        let left = stage.focused(1);
        stage.wheel_to(0, 60);
        stage.attach(1);
        let mirror = stage.focused(1);
        assert_ne!(mirror, left);
        assert_eq!(
            stage.conn(1).views[&mirror],
            stage.conn(0).views[&WireViewId(0)]
        );
        assert_eq!(stage.models[1].layout().unwrap().focused, mirror);
        assert_eq!(stage.seen[1].renders, 1);
        assert_eq!(stage.models[1].view(mirror).unwrap().line_text(3), "line 3");

        assert_detach_stays(&mut stage);
        for _ in 0..3 {
            stage.send(1, down_key());
            assert_eq!(stage.seen[1].renders, 1);
        }
        assert_eq!((stage.seen[0].caret, stage.seen[1].caret), (4, 4));

        // It is still connected, so it does not get another view by asking.
        let views = stage.conn(1).views.len();
        let hello = ClientRequest::Hello {
            client_name: "again".to_owned(),
            version: PROTOCOL_VERSION,
        };
        stage.request(1, hello);
        assert_eq!(stage.conn(1).views.len(), views);
    }

    /// One wire view shown twice has one place, and what is in sight in the
    /// smaller window is in sight in both.
    #[test]
    fn a_view_in_two_windows_is_as_high_as_the_smaller() {
        let mut stage = Stage::new(&[30]);
        stage
            .serve
            .runtime
            .exec(
                r#"iota.command.define("twice", function(ctx)
                     iota.window.__emit(ctx.client, ctx.view, {
                       { view = ctx.view, fx = 0, fy = 0, fw = 1, fh = 2 / 3 },
                       { view = ctx.view, fx = 0, fy = 2 / 3, fw = 1, fh = 1 / 3 },
                     })
                   end)"#,
            )
            .unwrap();
        stage.send(0, execute("twice"));
        assert_eq!(stage.conn(0).rows_of(stage.focused(0)), 9);
        for _ in 0..12 {
            stage.send(0, down_key());
        }
        assert_eq!(stage.top(0), 4);
    }

    /// The session's own view, opened a second time by attaching to it: the
    /// window that is gone does not come back with a split.
    #[test]
    fn a_client_mirroring_itself_keeps_the_later_window() {
        let mut stage = Stage::new(&[24]);
        stage.wheel_to(0, 60);
        stage.attach(0);
        let mirror = stage.focused(0);
        assert_ne!(Some(mirror), stage.conn(0).own_view);
        assert_eq!(stage.top(0), 0, "a window opens with the caret in it");
        stage.wheel_to(0, 90);
        stage.send(0, execute("split"));
        let own = stage.conn(0).own_view.unwrap();
        let conn = stage.conn(0);
        assert!(!visible_views(conn).iter().any(|&(wire, _)| wire == own));
        assert_eq!(conn.places.len(), 3);
    }

    #[test]
    fn a_closed_window_leaves_no_marks() {
        let mut stage = Stage::new(&[24]);
        // The buffer keeps the caret of the last view closed on it.
        stage.send(0, execute("split"));
        stage.send(0, execute("close-window"));
        let alone = stage.held();

        stage.send(0, execute("split"));
        assert_ne!(stage.held(), alone);
        stage.send(0, execute("close-window"));
        assert_eq!(stage.held(), alone, "a closed split");

        let other = stage.join();
        let two = stage.held();
        assert_ne!(two, alone);
        stage.attach(other);
        let mirrored = stage.held();
        assert_ne!(mirrored, two);
        stage.attach(other);
        assert_eq!(stage.held(), mirrored, "attached again");
        let detach = ClientNotification::DetachView;
        stage.send(other, FromClient::Notification(detach));
        assert_eq!(stage.held(), two, "detached");

        stage.attach(other);
        stage.hang_up(other);
        assert_eq!(stage.held(), alone, "hung up");

        // The mirrored view outlives the client.
        let other = stage.join();
        stage.attach(other);
        stage.send(other, FromClient::Notification(ClientNotification::Goodbye));
        assert_eq!(stage.held(), alone, "said goodbye");
        let other = stage.join();
        stage.attach(other);
        stage.send(other, execute("quit"));
        assert_eq!(stage.held(), alone, "quit");

        let other = stage.join();
        stage.send(other, execute_with("edit", &["/nonexistent/place.txt"]));
        stage.background_until(|stage| stage.held().1 == alone.1);
        // The jump list keeps the place the client left.
        assert_eq!(stage.held().0, alone.0 + 1, "another buffer");
        assert_eq!(stage.conn(other).places.len(), 1);
    }

    /// The views of a killed buffer go with it, and so do the marks. Every
    /// window that showed it goes on elsewhere.
    #[test]
    fn a_place_goes_with_its_buffer() {
        let mut stage = Stage::mirrors(&[10, 40]);
        stage.send(0, execute("split"));
        stage.wheel_to(0, 60);
        stage.send(0, execute_with("kill-buffer", &["!"]));
        let editor = stage.serve.runtime.lua().app_data_ref::<Editor>().unwrap();
        assert!(editor.buffer(stage.serve.shared_buffer).is_none());
        for client in 0..2 {
            let conn = stage.conn(client);
            for (wire, _) in visible_views(conn) {
                assert!(editor.buffer(conn.places[&wire].buffer()).is_some());
            }
        }
    }

    // ── A buffer closed under a window ────────────────────────────────────

    /// Tests that close a buffer from Lua while windows show it. `other` is a
    /// second buffer, for the windows to go on to.
    impl Stage {
        fn closing(heights: &[u32]) -> Self {
            let mut stage = Self::new(heights);
            stage.exec(r#"other = iota.create_buffer("other text\n")"#);
            stage
        }

        /// What `client` sees in its focused window, which has to be the one
        /// that its layout names and that the server feeds its input to.
        fn showing(&self, client: usize) -> String {
            let model = &self.models[client];
            let (view, state) = model.primary_view().unwrap();
            assert_eq!(view, self.focused(client));
            assert_eq!(model.layout().unwrap().focused, view);
            state.line_text(0)
        }

        /// The core view in `client`'s focused window.
        fn core(&self, client: usize) -> CoreViewId {
            self.conn(client).focused_core().unwrap().1
        }

        /// The state of the view in `client`'s focused window.
        fn state(&self, client: usize) -> String {
            let editor = self.serve.runtime.lua().app_data_ref::<Editor>().unwrap();
            editor.view(self.core(client)).unwrap().state().to_string()
        }

        /// `client` types, sees it, and is answered once.
        fn assert_answers(&mut self, client: usize) {
            let line = self.showing(client);
            self.send(client, text_input("typed "));
            assert_eq!(self.seen[client].renders, 1);
            assert_eq!(self.showing(client), format!("typed {line}"));
        }
    }

    #[test]
    fn a_window_goes_on_when_its_buffer_is_closed() {
        let mut stage = Stage::closing(&[24]);
        stage.run(0, "buf:close()");
        assert_eq!(stage.seen[0].renders, 1);
        assert_eq!(stage.showing(0), "other text");
        stage.assert_answers(0);

        // With no other buffer to go on to, it gets an empty one.
        stage.run(0, "buf:close()");
        assert_eq!(stage.seen[0].renders, 1);
        assert_eq!(stage.showing(0), "");
        stage.assert_answers(0);
        assert_eq!(visible_views(stage.conn(0)).len(), 1);
    }

    #[test]
    fn every_client_goes_on_when_a_buffer_is_closed() {
        let mut stage = Stage::closing(&[24, 24]);
        stage.run(0, "buf:close()");
        for client in 0..2 {
            assert_eq!(stage.seen[client].renders, 1);
            assert_eq!(stage.showing(client), "other text");
        }
        assert_ne!(stage.core(0), stage.core(1));
        stage.assert_answers(1);
        stage.assert_answers(0);
    }

    /// The other half of a split takes the space, whichever half the focus was
    /// in.
    #[test]
    fn a_split_loses_the_window_of_a_closed_buffer() {
        for focused in [true, false] {
            let mut stage = Stage::closing(&[24]);
            stage.run(0, r#"iota.window.split(ctx, "h", other)"#);
            let other = stage.core(0);
            if focused {
                stage.send(0, execute("focus-next"));
            }
            stage.exec("doomed = iota.buffers()[1]");
            stage.run(0, "doomed:close()");
            assert_eq!(stage.seen[0].renders, 1);
            assert_eq!(stage.core(0), other);
            assert_eq!(stage.showing(0), "other text");
            assert_eq!(visible_views(stage.conn(0)).len(), 1);
            assert_eq!(stage.conn(0).rows_of(stage.focused(0)), 24);
            assert_eq!(stage.conn(0).views.len(), 1);
            stage.assert_answers(0);
        }
    }

    #[test]
    fn a_split_on_one_closed_buffer_becomes_one_window() {
        let mut stage = Stage::closing(&[24]);
        stage.send(0, execute("split"));
        stage.send(0, execute("vsplit"));
        stage.run(0, "buf:close()");
        assert_eq!(stage.seen[0].renders, 1);
        assert_eq!(stage.showing(0), "other text");
        assert_eq!(visible_views(stage.conn(0)).len(), 1);
        stage.assert_answers(0);
    }

    /// A mirror goes where the client it mirrors goes, and still mirrors it.
    #[test]
    fn mirrors_stay_together_when_their_buffer_is_closed() {
        let halves = ["ctx.view:buffer()", "other"];
        let splits = (0..2).flat_map(|client| halves.map(|half| Some((client, half))));
        for (closing, split) in splits
            .chain([None])
            .flat_map(|split| [(0, split), (1, split)])
        {
            let mut stage = Stage::closing(&[24, 12]);
            stage.attach(1);
            assert_eq!(stage.core(0), stage.core(1));
            if let Some((client, half)) = split {
                stage.run(client, &format!(r#"iota.window.split(ctx, "v", {half})"#));
            }
            stage.exec("doomed = iota.buffers()[1]");
            stage.run(closing, "doomed:close()");
            assert_eq!(stage.core(0), stage.core(1), "{closing} {split:?}");
            for client in 0..2 {
                assert_eq!(stage.showing(client), "other text");
            }
            stage.assert_answers(1);
            assert_eq!(stage.showing(0), "typed other text");
            assert_eq!(stage.serve.primary_view, Some(stage.core(0)));

            // Its own view was on the same buffer, so there is no way back.
            assert_detach_stays(&mut stage);
        }
    }

    #[test]
    fn a_background_command_can_close_the_buffer_on_screen() {
        for owner in 0..2 {
            let mut stage = Stage::closing(&[24, 24]);
            stage.run(owner, "iota.async.sleep(1) buf:close()");
            stage.background_until(|stage| stage.showing(0) == "other text");
            assert_eq!(stage.showing(1), "other text");
            for client in 0..2 {
                assert_eq!(stage.seen[client].renders, 1);
                stage.assert_answers(client);
            }
        }
    }

    /// A handler that runs while the server is not in a command of anybody's:
    /// what it closes is made good before the next message.
    #[test]
    fn a_detach_handler_can_close_the_buffer_another_client_shows() {
        let mut stage = Stage::closing(&[24, 24]);
        stage.exec(
            r#"doomed = iota.buffers()[1]
               iota.hook.add("client-detach", function() doomed:close() end, { id = "test" })"#,
        );
        stage.hang_up(1);
        assert_eq!(stage.seen[0].renders, 1);
        assert_eq!(stage.showing(0), "other text");
        stage.assert_answers(0);
    }

    /// The last thing a command can ask for is the sweep of all that waits,
    /// and that closes the buffers loaded for an edit nobody will apply.
    #[test]
    fn what_closes_after_the_layouts_went_out_is_made_good() {
        let mut stage = Stage::closing(&[24]);
        stage.exec("doomed = iota.buffers()[1]");
        stage.serve.runtime.exec("doomed:close()").unwrap();
        assert!(!stage.serve.finish_event());
        stage.look();
        assert_eq!(stage.seen[0].renders, 1);
        assert_eq!(stage.showing(0), "other text");
        assert!(!stage.serve.finish_event());
        stage.look();
        assert_eq!(stage.seen[0].renders, 0, "nothing is left to do");
    }

    /// The view that new clients mirror can be closed while no window shows it.
    #[test]
    fn a_mirror_finds_a_view_after_the_first_one_was_closed() {
        let mut stage = Stage::closing(&[24, 24]);
        stage.run(0, "iota.buffer.show(ctx, other)");
        stage.run(1, "iota.buffer.show(ctx, other)");
        stage.exec("iota.buffers()[1]:close()");
        stage.attach(1);
        assert_eq!(stage.seen[1].renders, 1);
        assert_eq!(stage.core(1), stage.core(0));
        stage.assert_answers(1);

        let late = stage.join();
        stage.attach(late);
        assert_eq!(stage.core(late), stage.core(0));
    }

    /// The window keeps what the user was doing in it.
    #[test]
    fn a_window_that_goes_on_keeps_its_state() {
        let mut stage = Stage::closing(&[24]);
        stage.load("vim");
        stage.press("i");
        stage.run(0, "buf:close()");
        let view = stage.focused(0);
        assert_eq!(stage.models[0].mode(view), Some("insert"));
        let style = stage.models[0].cursor_style(view).unwrap();
        assert_eq!(style.shape, CursorShape::Bar);
        stage.assert_answers(0);
        stage.press("<esc>");
        assert_eq!(stage.models[0].mode(view), Some("normal"));
    }

    /// Whatever the user was in the middle of when another buffer came into
    /// the window, the keys do nothing to that one until they lead out, and
    /// vim's `:q!` works from there.
    #[test]
    fn a_window_that_goes_on_can_be_quit_from_every_state() {
        let pick = r#"ctx.view:set_state("pick")"#;
        let pair = r#"require("surround")
            iota.surround.read(ctx, function(ctx, key) ctx.view:insert(key) end)"#;
        let replace = r#"iota.search.replace_interactive(ctx, "line", "row")"#;
        let describe = r#"iota.command.run(ctx, "describe-key")"#;
        // What is typed or run before, the state the window goes on in, and the
        // keys that lead from there to normal.
        for (keys, command, state, out) in [
            ("", "", "normal", ""),
            ("i", "", "insert", "<esc>"),
            ("R", "", "replace", "<esc>"),
            ("v", "", "visual", "<esc>"),
            ("V", "", "visual-line", "<esc>"),
            ("V", "", "visual-line", "V"),
            ("V", "", "visual-line", "j"),
            ("V", "", "visual-line", "d"),
            ("V", "", "visual-line", "J"),
            // The line opens on the selection's range, which `:q!` does not take.
            ("V", "", "visual-line", ": <esc>"),
            ("C-v", "", "visual-block", "<esc>"),
            ("d", "", "operator-pending", "<esc>"),
            ("d", "", "operator-pending", "w"),
            ("d", "", "operator-pending", "d"),
            ("r", "", "vim-replace-char", "x"),
            (": a", "", "command-line", "x i q <esc>"),
            ("/ l", "", "search", "x i q <esc>"),
            ("", pick, "pick", "x i <esc>"),
            ("", pick, "pick", "C-g"),
            ("", pick, "pick", "1"),
            ("", pair, "surround-pair", "x"),
            ("", pair, "surround-pair", "<esc>"),
            ("", replace, "replace-pending", "x <esc>"),
            ("", replace, "replace-pending", "y"),
            ("", describe, "describe-key", "x"),
        ] {
            for change in [
                "doomed:close()",
                "iota.buffer.kill(ctx, doomed, true)",
                "iota.buffer.show(ctx, other)",
            ] {
                let at = format!("{keys:?} {command:?} {out:?} {change}");
                let mut stage = Stage::closing(&[24]);
                stage.load("vim");
                stage.exec("doomed = iota.buffers()[1]");
                stage.run(0, &format!("iota.async.sleep(1) {change}"));
                if !keys.is_empty() {
                    stage.press(keys);
                }
                if !command.is_empty() {
                    stage.exec(&format!(
                        r#"iota.command.define("begin", function(ctx) {command} end)"#
                    ));
                    stage.send(0, execute("begin"));
                }
                assert_eq!(stage.showing(0), "line 0", "{at}");
                stage.background_until(|stage| stage.showing(0) == "other text");
                assert_eq!(stage.state(0), state, "{at}");
                if !out.is_empty() {
                    stage.press(out);
                }
                assert_eq!(stage.state(0), "normal", "{at}");
                assert_eq!(stage.showing(0), "other text", "{at}");
                stage.press(": q !");
                stage.send(0, cr_key());
                assert!(stage.serve.sessions.is_empty(), "{at}");
            }
        }
    }

    // ── Lines around a wrapped window (docs/display.org) ──────────────────

    /// Tests on what each client holds of the text.
    impl Stage {
        /// [`Stage::new`], in windows that wrap.
        fn wrapped(heights: &[u32]) -> Self {
            let mut stage = Self::new(heights);
            stage.set_wrap(true);
            stage
        }

        fn set_wrap(&mut self, on: bool) {
            self.exec(&format!(r#"iota.settings.set("display.wrap", {on})"#));
        }

        /// Run `code` for no client in particular, as what waited in the
        /// background does.
        fn exec(&mut self, code: &str) {
            self.serve.runtime.exec(code).unwrap();
            self.serve.broadcast_to_observers(None, None);
            self.look();
        }

        /// Run `code`, Lua that has `ctx` and the buffer of its view as `buf`,
        /// as a command of `client`.
        fn run(&mut self, client: usize, code: &str) {
            self.serve
                .runtime
                .exec(&format!(
                    r#"iota.command.define("run", function(ctx)
                         local buf = ctx.view:buffer()
                         {code}
                       end)"#
                ))
                .unwrap();
            self.send(client, execute("run"));
            assert_eq!(self.models[client].message(), "", "{code}");
        }

        /// Have the first client's keys be those of `package`.
        fn load(&mut self, package: &str) {
            let load = format!("require({package:?})");
            self.serve.runtime.exec(&load).unwrap();
            if package == "vim" {
                self.send(0, down_key());
                self.exec(r#"iota.buffers()[1]:views()[1]:set_state("normal")"#);
            }
        }

        /// Have the first client press `keys`, each spelled as in a keymap.
        fn press(&mut self, keys: &str) {
            for token in keys.split(' ') {
                let (held, name) = token.split_at(token.len() - 1);
                let modifiers = Modifiers {
                    ctrl: held == "C-",
                    alt: held == "M-",
                    ..Modifiers::NONE
                };
                let code = match name.chars().next().unwrap() {
                    '>' if held == "<esc" => KeyCode::Escape,
                    digit if held == "F" => KeyCode::Function(digit as u8 - b'0'),
                    letter => KeyCode::Char(letter),
                };
                let key = KeyEvent::new(code, modifiers);
                self.send(0, FromClient::Notification(ClientNotification::Key(key)));
            }
        }

        /// Have a command of the first client replay `keys`, as a macro does.
        fn inject(&mut self, keys: &str) {
            let tokens: Vec<String> = keys.split(' ').map(|key| format!("{key:?}")).collect();
            let keys = tokens.join(", ");
            self.run(0, &format!("iota.keymap.inject(ctx.view, {{ {keys} }})"));
        }

        fn text(&self) -> String {
            let editor = self.serve.runtime.lua().app_data_ref::<Editor>().unwrap();
            let text = editor.buffer(self.serve.shared_buffer).unwrap();
            text.slice(0, text.len_bytes()).unwrap()
        }

        /// The byte each line starts at.
        fn starts(&self) -> Vec<usize> {
            let editor = self.serve.runtime.lua().app_data_ref::<Editor>().unwrap();
            let text = editor.buffer(self.serve.shared_buffer).unwrap();
            let lines = 0..text.len_lines();
            lines.map(|line| text.line_to_byte(line).unwrap()).collect()
        }

        fn start_of(&self, line: usize) -> usize {
            self.starts()[line]
        }

        /// What `client` says after it laid out the window `view`.
        fn lay_out(&mut self, client: usize, view: WireViewId, first_line: u64, line_count: u64) {
            let state = self.models[client].view(view).unwrap();
            let moved = ClientNotification::ViewportMoved {
                view,
                serial: state.place.report + 1,
                version: state.version,
                placement: state.place.placement,
                first_line,
                line_count,
                by_user: false,
            };
            self.send(client, FromClient::Notification(moved));
        }

        /// The last message to `client` brought these lines and no others.
        fn assert_brought(&self, client: usize, lines: impl IntoIterator<Item = u64>) {
            let brought = match self.seen[client].sent.last().unwrap() {
                ServerNotification::ViewDelta(delta) => &delta.lines,
                ServerNotification::ViewSnapshot(snapshot) => &snapshot.lines,
                other => panic!("no render: {other:?}"),
            };
            let brought: Vec<u64> = brought.iter().map(|line| line.line).collect();
            assert_eq!(brought, Vec::from_iter(lines));
        }

        /// The clients hold the lines of each of their windows as the text has
        /// them, drawn as a snapshot would draw them now: one window from the
        /// place on, or that, one more, and one above if it wraps.
        fn check_held(&self) {
            let lua = self.serve.runtime.lua();
            // Every view here is on the one buffer.
            let id = self.serve.shared_buffer;
            let wraps = iota_lua::display::hints(lua, id).wrap;
            for (client, model) in self.models.iter().enumerate() {
                let conn = self.conn(client);
                for (wire, core) in visible_views(conn) {
                    let view = model.view(wire).unwrap();
                    let (place, rows) = (view.place, conn.rows_of(wire));
                    let fresh = render::snapshot(lua, core, wire, place, rows, wraps).unwrap();
                    let held = view.lines.iter().map(|(&line, spans)| LineUpdate {
                        line,
                        spans: spans.clone(),
                        hints: view.line_hints.get(&line).cloned().unwrap_or_default(),
                    });
                    assert_eq!(
                        Vec::from_iter(held),
                        fresh.lines,
                        "client {client}, {wire:?}"
                    );

                    let editor = lua.app_data_ref::<Editor>().unwrap();
                    let buffer = editor.buffer(id).unwrap();
                    assert_eq!(view.hints.contains(&ViewHint::Wrap), wraps);
                    let place = conn.places[&wire].wire(buffer);
                    assert_eq!((view.version, view.place), (buffer.version(), place));

                    let top = place.top_line as usize;
                    let rows = rows as usize;
                    let sent = if wraps {
                        top.saturating_sub(rows)..top + 2 * rows
                    } else {
                        top..top + rows
                    };
                    let expected: Vec<(u64, String)> = (sent.start
                        ..sent.end.min(buffer.len_lines()))
                        .map(|line| {
                            let text = buffer.line(line).unwrap();
                            (line as u64, text.trim_end_matches(['\n', '\r']).to_owned())
                        })
                        .collect();
                    let held = view.lines.keys().map(|&line| (line, view.line_text(line)));
                    let held: Vec<(u64, String)> = held.collect();
                    assert_eq!(held, expected, "client {client}, {wire:?}");
                }
            }
        }
    }

    #[test]
    fn an_unwrapped_view_sends_what_it_did() {
        let mut stage = Stage::new(&[10]);
        stage.wheel_to(0, 60);
        stage.send(0, down_key());
        stage.send(0, char_key('x'));
        let place = Place {
            top_line: 1,
            placement: 1,
            following: true,
            report: 1,
            lines: 201,
        };
        let delta = |version, count, lines: Vec<(u64, String)>, cursor| {
            let place = Place {
                lines: count,
                ..place
            };
            let line = |(line, text)| LineUpdate {
                line,
                spans: vec![iota_protocol::StyledSpan {
                    text,
                    style: iota_protocol::StyleId(0),
                }],
                hints: vec![],
            };
            let (line_at, column) = cursor;
            ServerNotification::ViewDelta(iota_protocol::ViewDelta {
                view: WireViewId(0),
                version,
                place,
                lines: lines.into_iter().map(line).collect(),
                cursors: vec![iota_protocol::CursorMarker {
                    line: line_at,
                    column,
                    primary: true,
                }],
            })
        };
        let bytes = |messages: &[ServerNotification]| -> Vec<Vec<u8>> {
            let message = |sent: &ServerNotification| FromServer::Notification(sent.clone());
            let encode = |sent| iota_protocol::encode(&message(sent)).unwrap();
            messages.iter().map(encode).collect()
        };
        let typed = delta(2, 201, vec![(1, "xline 1".to_owned())], (1, 1));
        assert_eq!(bytes(&stage.seen[0].sent), bytes(&[typed]));

        // A line split in two renumbers those below it, as far as the window
        // goes.
        stage.send(0, cr_key());
        let below = (3..11).map(|line| (line, format!("line {}", line - 1)));
        let lines = [(1, "x".to_owned()), (2, "line 1".to_owned())];
        let lines = lines.into_iter().chain(below).collect();
        let split = delta(3, 202, lines, (2, 0));
        assert_eq!(bytes(&stage.seen[0].sent), bytes(&[split]));
    }

    #[test]
    fn a_wrapped_delta_carries_damage_in_the_margin() {
        let mut stage = Stage::wrapped(&[10]);
        stage.wheel_to(0, 60);
        stage.assert_brought(0, 50..80);

        let is_delta = |stage: &Stage| {
            let sent = &stage.seen[0].sent[..];
            matches!(sent, [ServerNotification::ViewDelta(_)])
        };
        // The outermost lines the client holds, and those next to them.
        for (line, held) in [(49, false), (50, true), (65, true), (79, true), (80, false)] {
            let at = stage.start_of(line);
            stage.run(0, &format!(r#"buf:insert({at}, "x")"#));
            assert!(is_delta(&stage), "line {line}: {:?}", stage.seen[0].sent);
            stage.assert_brought(0, held.then_some(line as u64));
            stage.check_held();
        }
        // More lines below the first one keep it where it is.
        for line in [60, 65, 79, 80, 200] {
            let at = stage.start_of(line) + 1;
            stage.run(0, &format!(r#"buf:insert({at}, "a\nb\n")"#));
            assert!(is_delta(&stage), "line {line}: {:?}", stage.seen[0].sent);
            stage.assert_brought(0, line as u64..80);
            stage.check_held();
        }
    }

    /// The window goes along with the text, and so do the lines around it.
    #[test]
    fn lines_put_in_or_above_the_margin_of_a_wrapped_window_renumber_it() {
        for line in [20, 50, 55, 59] {
            let mut stage = Stage::wrapped(&[10]);
            stage.wheel_to(0, 60);
            let at = stage.start_of(line);
            stage.run(0, &format!(r#"buf:insert({at}, "a\nb\n")"#));
            assert_eq!(stage.top(0), 62, "line {line}");
            stage.check_held();
            let end = stage.start_of(line + 5);
            stage.run(0, &format!("buf:delete({at}, {end})"));
            assert_eq!(stage.top(0), 57.max(line as u64), "line {line}");
            stage.check_held();
        }
    }

    #[test]
    fn a_layout_report_of_a_wrapped_window_brings_the_lines_around_it() {
        let mut stage = Stage::wrapped(&[10, 6]);
        stage.attach(1);
        stage.wheel_to(0, 60);
        let window = stage.focused(0);
        for (line, lines) in [(64, 54..84), (3, 0..23), (199, 189..201)] {
            stage.lay_out(0, window, line, 4);
            stage.assert_brought(0, lines);
            assert_eq!(stage.top(1), 60, "the other mirror stays");
            stage.check_held();
        }
        // As many lines from the same place are news to the server alone.
        stage.lay_out(0, window, 199, 2);
        stage.assert_brought(0, []);
        stage.check_held();

        // A window without the focus is answered with its lines too.
        stage.send(0, execute("split"));
        assert_ne!(stage.focused(0), window);
        stage.lay_out(0, window, 100, 4);
        let rows = stage.conn(0).rows_of(window);
        stage.assert_brought(0, 100 - rows..100 + 2 * rows);
        stage.check_held();
    }

    #[test]
    fn a_wrapped_window_pages_by_the_lines_its_client_reported() {
        let mut stage = Stage::wrapped(&[10]);
        let page = |stage: &mut Stage| {
            let before = stage.seen[0].caret;
            stage.send(0, page_down_key());
            stage.seen[0].caret - before
        };
        // To the last line there was, which is the first then.
        assert_eq!(page(&mut stage), 9, "before any report");
        let (window, top) = (stage.focused(0), stage.top(0));
        assert_eq!(top, 9);
        stage.lay_out(0, window, top, 4);
        assert_eq!(page(&mut stage), 3);
        assert_eq!(page(&mut stage), 3);
        assert_eq!(stage.top(0), 15);
        // The count is of the window as it was. A smaller one cannot show more
        // lines than it has rows.
        stage.send(0, resize_to(3));
        assert_eq!(page(&mut stage), 2);
        // Nor does it say anything of a window that does not wrap.
        stage.send(0, resize_to(8));
        assert_eq!(page(&mut stage), 3);
        stage.set_wrap(false);
        assert_eq!(page(&mut stage), 8);
    }

    /// What the client library makes of a window `columns` by `rows` that wraps,
    /// in a client that has a cell for every character.
    fn laid_out<R>(
        model: &iota_client::Client,
        view: WireViewId,
        (columns, rows): (u32, u32),
        act: impl FnOnce(&Geometry) -> R,
    ) -> R {
        let state = model.view(view).unwrap();
        let starts = |line| {
            state.lines.contains_key(&line).then(|| {
                let cells: Vec<Cell> = state
                    .line_text(line)
                    .chars()
                    .map(|c| Cell {
                        width: 1,
                        space: c == ' ',
                    })
                    .collect();
                break_rows(&cells, columns as u16)
            })
        };
        let caret = state.primary_cursor().map(|caret| {
            let starts = starts(caret.line).unwrap_or_default();
            let row = starts.iter().rposition(|&at| at as u64 <= caret.column);
            (caret.line, row.unwrap_or(0) as u32)
        });
        act(&Geometry {
            rows,
            row_count: &|line| starts(line).map(|starts| starts.len() as u32),
            caret,
            reports: true,
        })
    }

    /// The client that turned the page and its mirror, each by its own height.
    #[test]
    fn a_page_takes_the_mirrors_of_a_wrapped_window_along() {
        let mut stage = Stage::wrapped(&[10, 6]);
        stage.attach(1);
        for client in 0..2 {
            let (window, top) = (stage.focused(client), stage.top(client));
            stage.lay_out(client, window, top, 4);
        }
        stage.send(0, page_down_key());
        assert_eq!((stage.seen[0].caret, stage.top(0), stage.top(1)), (3, 3, 3));
        stage.send(1, page_down_key());
        assert_eq!((stage.seen[0].caret, stage.top(0), stage.top(1)), (6, 6, 6));
        // Up, each has the caret on its last row.
        stage.wheel_to(0, 60);
        let up = KeyEvent::new(KeyCode::PageUp, Modifiers::NONE);
        stage.send(0, FromClient::Notification(ClientNotification::Key(up)));
        assert_eq!(
            (stage.seen[0].caret, stage.top(0), stage.top(1)),
            (60, 51, 55)
        );
    }

    /// Keys that a macro replays run without a render between them, so each page
    /// has to go on from where the one before will be. That makes them as many
    /// pages as the count takes them for.
    #[test]
    fn replayed_pages_go_on_from_each_other() {
        // How the package records and replays what is between the two, where
        // that is done, and what comes to the same or what is expected of it.
        let cases = [
            ("vim", "q a", "C-f C-f C-f", "q g g", "@ a", (9, 9)),
            ("vim", "q a", "C-f", "q g g", "4 @ a", (12, 12)),
            ("vim", "q a", "C-d C-d C-d", "q g g", "@ a", (6, 6)),
            ("vim", "q a", "C-b C-b C-b C-b", "q G", "@ a", (178, 187)),
            ("vim", "q a", "G C-b", "q g g", "@ a", (187, 196)),
            ("vim", "q a", "C-f 1 0 j C-f", "q g g", "@ a", (13, 13)),
            // The line that would come first is deleted.
            ("vim", "q a", "C-f d d C-f", "q g g", "@ a", (6, 6)),
            ("vim", "q a", "C-f x C-f", "q g g", "@ a", (6, 6)),
            ("emacs", "F3", "C-v C-v C-v", "F4 M-<", "F4", (9, 9)),
            ("emacs", "F3", "M-v M-v M-v M-v", "F4 M->", "F4", (179, 188)),
        ];
        for (package, record, keys, stop, replay, expected) in cases {
            let mut stage = Stage::wrapped(&[10]);
            stage.load(package);
            let (window, top) = (stage.focused(0), stage.top(0));
            stage.lay_out(0, window, top, 4);
            for keys in [record, keys, stop, replay] {
                stage.press(keys);
            }
            let reached = (stage.top(0), stage.seen[0].caret);
            assert_eq!(reached, expected, "{package} {keys}, {replay}");
        }
    }

    /// Whatever stands between the pages: with lines of one row the server knows
    /// what each window will show, so keys that wait for a render and keys that
    /// do not put the caret in the same places and edit the same lines. The window
    /// may end up elsewhere: it follows the caret once and not after each key.
    #[test]
    fn replayed_keys_do_what_pressed_ones_do() {
        let vim = [
            "C-f",
            "C-b",
            "C-d",
            "C-u",
            "2 C-f",
            "2 C-b",
            "5 j",
            "5 k",
            "1 5 j",
            "1 5 k",
            "j",
            "k",
            "x",
            "d d",
            "O a <esc>",
            "G",
            "g g",
            "u",
            "d C-b",
            "d C-d",
        ];
        let emacs = [
            "C-v",
            "M-v",
            "C-u 2 C-v",
            "C-u 2 M-v",
            "C-u 5 C-n",
            "C-u 5 C-p",
            "C-n",
            "C-p",
            "C-u 1 5 C-n",
            "C-u 1 5 C-p",
            "C-d",
            "C-k",
            "a",
            "M-<",
            "M->",
        ];
        let middle = "buf:delete(0, buf:len_bytes()) buf:insert(0, text) \
                      local at = buf:line_to_byte(99) \
                      ctx.view:set_selections({ { anchor = at, head = at } }, 1) \
                      ctx.view:show_from(95)";
        for (package, steps) in [("vim", &vim[..]), ("emacs", &emacs[..])] {
            let mut stages = [Stage::wrapped(&[10]), Stage::wrapped(&[10])];
            stages.iter_mut().for_each(|stage| stage.load(package));
            let mut state = 0x9e37_79b9_7f4a_7c15_u64;
            let mut below = |bound: usize| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % bound as u64) as usize
            };
            for round in 0..100 {
                // A mix of all, or of the first few and one more.
                let few = below(2) == 0;
                let keys: Vec<&str> = (0..2 + below(5))
                    .map(|_| steps[below(if few { 10 } else { steps.len() })])
                    .collect();
                let keys = keys.join(" ");
                let [pressed, replayed] = &mut stages;
                pressed.run(0, middle);
                pressed.press(&keys);
                replayed.run(0, middle);
                replayed.inject(&keys);
                let name = format!("{package}, round {round}: {keys}");
                let carets = (replayed.seen[0].caret, pressed.seen[0].caret);
                assert_eq!(carets.0, carets.1, "{name}");
                assert_eq!(replayed.text(), pressed.text(), "{name}");
            }
        }
    }

    /// `H`, `M` and `L` are about the window the keys before them lead to.
    #[test]
    fn replayed_window_motions_go_by_the_window_of_the_moment() {
        let middle = "buf:delete(0, buf:len_bytes()) buf:insert(0, text) \
                      local at = buf:line_to_byte(92) \
                      ctx.view:set_selections({ { anchor = at, head = at } }, 1) \
                      ctx.view:show_from(88)";
        for wraps in [false, true] {
            let mut stages = [Stage::new(&[10]), Stage::new(&[10])];
            for stage in &mut stages {
                stage.set_wrap(wraps);
                stage.load("vim");
            }
            let pages = ["C-f", "C-b", "C-d", "C-u", "2 C-f", "3 0 j", "3 0 k"];
            for page in pages
                .into_iter()
                .chain(["g g", "G", "G C-b", "1 8 0 G C-f"])
            {
                for motion in ["H", "M", "L", "3 H", "3 L", "d H", "d M", "d L"] {
                    let keys = format!("{page} {motion}");
                    for stage in &mut stages {
                        stage.run(0, middle);
                        if wraps {
                            stage.lay_out(0, stage.focused(0), 88, 10);
                        }
                    }
                    let [pressed, replayed] = &mut stages;
                    pressed.press(&keys);
                    replayed.inject(&keys);
                    let name = format!("wraps {wraps}: {keys}");
                    assert_eq!(replayed.seen[0].caret, pressed.seen[0].caret, "{name}");
                    assert_eq!(replayed.text(), pressed.text(), "{name}");
                }
            }
        }
    }

    /// The window that a page has brought is where it is from the render on, and
    /// a key that comes before the client has laid it out finds it there: how
    /// many lines the client counted in the one before says nothing about it.
    #[test]
    fn a_window_motion_does_not_wait_for_the_layout() {
        for page in ["C-b", "2 0 k", "G", "C-f", "g g"] {
            for replays in [false, true] {
                let mut stage = Stage::wrapped(&[10]);
                stage.load("vim");
                let turned = |stage: &mut Stage| {
                    let three_shown = "buf:delete(0, buf:len_bytes()) buf:insert(0, text) \
                                       local at = buf:line_to_byte(92) \
                                       ctx.view:set_selections({ { anchor = at, head = at } }, 1) \
                                       ctx.view:show_from(90)";
                    stage.run(0, three_shown);
                    stage.lay_out(0, stage.focused(0), 90, 3);
                    stage.press(page);
                    (stage.top(0), stage.seen[0].caret)
                };
                let play = |stage: &mut Stage, keys| match replays {
                    false => stage.press(keys),
                    true => stage.inject(keys),
                };
                let name = format!("{page}, replays {replays}");
                let (top, _) = turned(&mut stage);
                play(&mut stage, "H");
                assert_eq!(stage.seen[0].caret, top, "{name}");

                let (top, caret) = turned(&mut stage);
                let text = stage.text();
                let mut lines: Vec<&str> = text.split_inclusive('\n').collect();
                lines.drain(top as usize..=caret as usize);
                play(&mut stage, "d H");
                assert_eq!(stage.text(), lines.concat(), "{name}");
            }
        }
    }

    /// A page cannot wait either, and takes the window to be as full as the last
    /// one: in tall lines a second page up would pass over some that were never
    /// on screen if it went by the server's guess of one row for each.
    #[test]
    fn a_page_before_the_layout_passes_no_line_over() {
        let mut stage = Stage::wrapped(&[10]);
        stage.load("vim");
        for lays_out in [true, false] {
            let three_shown = "local at = buf:line_to_byte(92) \
                               ctx.view:set_selections({ { anchor = at, head = at } }, 1) \
                               ctx.view:show_from(90)";
            stage.run(0, three_shown);
            stage.lay_out(0, stage.focused(0), 90, 3);
            stage.press("C-b");
            if lays_out {
                stage.lay_out(0, stage.focused(0), 88, 3);
            }
            stage.press("C-b");
            assert_eq!(stage.seen[0].caret, 88, "lays out {lays_out}");
        }
    }

    /// Nothing else that a command does before the render leaves it wrong about
    /// the line the window will begin with.
    #[test]
    fn a_command_is_told_where_the_window_will_be() {
        for wraps in [false, true] {
            let mut stage = Stage::new(&[10]);
            stage.set_wrap(wraps);
            let mut state = 0x9e37_79b9_7f4a_7c15_u64;
            let mut below = |bound: u64| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state % bound
            };
            for round in 0..200 {
                if below(3) == 0 {
                    stage.wheel_to(0, below(190));
                }
                let mut code = String::new();
                for _ in 0..1 + below(3) {
                    let line = below(100);
                    code += &match below(5) {
                        0 => format!(
                            "local at = buf:line_to_byte({line}) \
                             ctx.view:set_selections({{ {{ anchor = at, head = at }} }}, 1) "
                        ),
                        1 => format!("ctx.view:show_from({line}) "),
                        2 => format!("buf:insert(buf:line_to_byte({line}), 'one more\\n') "),
                        3 => format!(
                            "do local at = buf:line_to_byte({line}) buf:delete(at, at + 3) end "
                        ),
                        _ => "ctx.view:insert('typed\\n') ".to_owned(),
                    };
                }
                code += "NEXT = ctx.view:viewport().next_top_line";
                stage.run(0, &code);
                let next: u64 = stage.serve.runtime.lua().globals().get("NEXT").unwrap();
                assert_eq!(next, stage.top(0), "round {round}, wraps {wraps}: {code}");
            }
        }
    }

    /// The scroll is the newer of the two, though the request has yet to be
    /// carried out by a window that is out of sight.
    #[test]
    fn a_window_scrolled_out_of_sight_carries_out_no_older_request() {
        for scrolling in 0..2 {
            // The first client's own window shows the view it mirrors, unseen.
            let mut stage = Stage::mirrors(&[10, 10]);
            let own = stage.focused(0);
            stage.attach(0);
            assert_ne!(stage.focused(0), own);
            stage.run(
                0,
                "local at = buf:line_to_byte(55) \
                 ctx.view:set_selections({ { anchor = at, head = at } }, 1) ctx.view:show_from(50)",
            );
            assert_eq!((stage.top(0), stage.top(1)), (50, 50));
            stage.wheel_to(scrolling, 52);
            let back = ClientNotification::DetachView;
            stage.send(0, FromClient::Notification(back));
            assert_eq!(stage.focused(0), own);
            assert_eq!(stage.top(0), 52, "scrolled by {scrolling}");
        }
    }

    /// It opens where the others are, wherever they were asked to be before.
    #[test]
    fn a_window_that_joins_carries_out_no_earlier_request() {
        let mut stage = Stage::new(&[10, 10]);
        stage.exec(
            "local buf = iota.buffers()[1] local view = buf:views()[1] \
             local at = buf:line_to_byte(105) \
             view:set_selections({ { anchor = at, head = at } }, 1) view:show_from(100)",
        );
        assert_eq!(stage.top(0), 100);
        stage.wheel_to(0, 98);
        stage.attach(1);
        assert_eq!((stage.top(0), stage.top(1)), (98, 98));
    }

    /// What asks can be a command that was resumed, for no client in particular.
    #[test]
    fn a_request_from_the_background_is_carried_out_once() {
        let mut stage = Stage::mirrors(&[10, 40]);
        let held = stage.held();
        stage.wheel_to(0, 60);
        stage.exec("iota.buffers()[1]:views()[1]:show_from(0)");
        assert_eq!((stage.top(0), stage.top(1)), (0, 0));
        assert_eq!((stage.seen[0].renders, stage.seen[1].renders), (1, 1));
        assert!(stage.seen[0].place.unwrap().following);
        stage.exec("");
        assert_eq!((stage.seen[0].renders, stage.seen[1].renders), (0, 0));
        assert_eq!(stage.held(), held);
    }

    /// Two mirrors that break the lines at different places come to rest after
    /// every input, with the caret in sight of each that follows it.
    #[test]
    fn wrapped_mirrors_settle() {
        const SIZES: [(u32, u32); 2] = [(30, 10), (80, 25)];
        let seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut state = seed;
        let mut below = |bound: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % bound
        };
        let mut stage = Stage::mirrors(&[10, 25]);
        stage.set_wrap(true);
        for (client, (width, height)) in SIZES.into_iter().enumerate() {
            let resize = ClientNotification::Resize { width, height };
            stage.send(client, FromClient::Notification(resize));
        }
        // Paragraphs of up to seventeen rows in the narrow window.
        stage.run(
            0,
            r#"for i = 0, 59 do buf:insert(0, ("word "):rep(i * 37 % 101) .. "\n") end
               ctx.view:set_selections({ { anchor = 0, head = 0 } })"#,
        );
        // Each connection has its own name for the view.
        let windows = [stage.focused(0), stage.focused(1)];

        let (mut followed, mut scrolled) = (0, 0);
        for step in 0..100 {
            let at = format!("seed {seed:#x}, step {step}");
            let client = below(2) as usize;
            let mut messages = 0;
            if below(3) == 0 {
                let rows = below(41) as i64 - 20;
                let model = &stage.models[client];
                let turn = |g: &Geometry| model.wheel(windows[client], rows, g).unwrap();
                assert!(
                    laid_out(model, windows[client], SIZES[client], turn),
                    "{at}"
                );
            } else {
                let key = match below(9) {
                    0 => char_key('x'),
                    1 => char_key(' '),
                    2 => cr_key(),
                    3 => page_down_key(),
                    4 => up_key(),
                    5 | 6 => end_key(),
                    _ => down_key(),
                };
                stage.send(client, key);
                messages += stage.seen.iter().map(|seen| seen.sent.len()).sum::<usize>();
            }
            loop {
                for ((model, size), window) in stage.models.iter().zip(SIZES).zip(windows) {
                    laid_out(model, window, size, |g| model.settle(window, g)).unwrap();
                }
                let said = stage.outboxes.iter().enumerate();
                let said: Vec<(usize, FromClient)> = said
                    .flat_map(|(id, outbox)| {
                        std::iter::from_fn(|| outbox.try_recv().unwrap()).map(move |m| (id, m))
                    })
                    .collect();
                if said.is_empty() {
                    break;
                }
                for (id, message) in said {
                    stage.send(id, message);
                    messages += 1;
                    messages += stage.seen.iter().map(|seen| seen.sent.len()).sum::<usize>();
                }
                assert!(messages <= 16, "{at}: {messages} messages and no rest");
            }

            for (id, (model, size)) in stage.models.iter().zip(SIZES).enumerate() {
                let window = windows[id];
                let layout = model.layout_of(window).unwrap();
                let place = model.view(window).unwrap().place;
                assert!(layout.answered_by(&place), "{at}: client {id}");
                assert_eq!(layout.first().line, place.top_line, "{at}: client {id}");
                if !layout.follows() {
                    scrolled += 1;
                    continue;
                }
                followed += 1;
                laid_out(model, window, size, |g| {
                    let caret = g.caret.map(|(line, row)| RowRef { line, row }).unwrap();
                    let shown = layout.visible(g);
                    assert!(shown.contains(&caret), "{at}: client {id}, {shown:?}");
                });
            }
        }
        assert!(followed > 50 && scrolled > 50, "{followed}, {scrolled}");
    }

    #[test]
    fn wrap_is_not_sent_for_a_cell_grid_buffer() {
        let grid = "buf:set_cell_grid(true)";
        let wrap = r#"iota.settings.set("display.wrap", true, { buffer = buf })"#;
        for window in EVERY_WINDOW {
            let sent = sent_about(window, grid, wrap);
            let drawn =
                |message: &ServerNotification| !matches!(message, ServerNotification::ViewDelta(_));
            assert!(!sent.iter().any(drawn), "{window:?}: {sent:?}");
            let sent = sent_about(window, wrap, grid);
            let expected = [Some(&[ViewHint::CellGrid][..]), None];
            assert_eq!(info_and_snapshots(&sent), expected, "{window:?}");
        }
        let mut stage = Stage::wrapped(&[10]);
        stage.wheel_to(0, 60);
        stage.exec("iota.buffers()[1]:set_cell_grid(true)");
        stage.assert_brought(0, 60..70);
        stage.check_held();
    }

    /// The hints of each `ViewInfo` in `sent`, and `None` for each snapshot.
    fn info_and_snapshots(sent: &[ServerNotification]) -> Vec<Option<&[ViewHint]>> {
        let each = sent.iter().filter_map(|message| match message {
            ServerNotification::ViewInfo(info) => Some(Some(&info.hints[..])),
            ServerNotification::ViewSnapshot(_) => Some(None),
            _ => None,
        });
        each.collect()
    }

    #[test]
    fn turning_wrap_on_sends_a_snapshot() {
        let set =
            |to: &str| format!(r#"iota.settings.set("display.wrap", {to}, {{ buffer = buf }})"#);
        for window in EVERY_WINDOW {
            for wait in ["", "iota.async.sleep(1) "] {
                let (on, off) = (set("true"), set("nil"));
                let sent = sent_about(window, "", &format!("{wait}{on}"));
                let expected = [Some(&[ViewHint::Wrap][..]), None];
                assert_eq!(info_and_snapshots(&sent), expected, "{window:?}: {wait}");
                let sent = sent_about(window, &on, &format!("{wait}{off}"));
                let expected = [Some(&[][..]), None];
                assert_eq!(info_and_snapshots(&sent), expected, "{window:?}: {wait}");
            }
        }
    }

    #[test]
    fn a_cell_grid_is_announced_once_with_a_snapshot() {
        let set = |to: bool| format!("buf:set_cell_grid({to})");
        for window in EVERY_WINDOW {
            for wait in ["", "iota.async.sleep(1) "] {
                let (on, off) = (set(true), set(false));
                let sent = sent_about(window, "", &format!("{wait}{on}"));
                let expected = [Some(&[ViewHint::CellGrid][..]), None];
                assert_eq!(info_and_snapshots(&sent), expected, "{window:?}: {wait}");
                let sent = sent_about(window, &on, &format!("{wait}{on}"));
                assert_eq!(info_and_snapshots(&sent), [], "{window:?}: {wait}");
                let sent = sent_about(window, &on, &format!("{wait}{off}"));
                let expected = [Some(&[][..]), None];
                assert_eq!(info_and_snapshots(&sent), expected, "{window:?}: {wait}");
            }
        }
    }

    /// Whatever happens to the text and the windows, every client holds the
    /// lines it is to have, wrapped or not.
    #[test]
    fn clients_hold_the_text_around_wrapped_windows_after_random_edits() {
        for seed in 1..=4u64 {
            let held = std::panic::catch_unwind(|| random_edits(seed));
            if held.is_err() {
                panic!("seed {seed}");
            }
        }
    }

    fn random_edits(seed: u64) {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut below = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state % bound as u64) as usize
        };
        // Two mirrors, and a client with a split of its own.
        let mut stage = Stage::new(&[10, 6, 21]);
        stage.attach(1);
        stage.send(2, execute("split"));
        stage.run(0, r#"buf:set_language("rust")"#);
        let (mut styled, mut hinted) = (false, false);
        for step in 0..150 {
            let client = below(3);
            let starts = stage.starts();
            // Near the top of a window as often as not.
            let near = stage.top(below(3)) as usize + below(50);
            let line = if below(2) == 0 {
                near.saturating_sub(25).min(starts.len() - 1)
            } else {
                below(starts.len())
            };
            let len = starts[starts.len() - 1];
            let from = (starts[line] + below(3)).min(len);
            let to = (from + below(60)).min(len);
            let edit = match below(8) {
                0 | 1 => format!("buf:delete({from}, {to})"),
                2 => format!(r#"buf:insert({from}, "{step}")"#),
                3 => format!(r#"buf:insert({from}, "{step}\n")"#),
                4 => format!(
                    r#"buf:insert({from}, ("fn f() {{ {step} }}\n"):rep({}))"#,
                    below(30)
                ),
                // Both restyle lines far from their own.
                5 => format!(r#"buf:insert({from}, "/*")"#),
                6 => format!(r#"buf:insert({from}, "*/")"#),
                _ => format!(
                    r#"buf:{}_decorations("test", {{
                         {{ line = {line}, fill = "diff.added" }},
                         {{ line = {line}, sign = {{ "+", "diff.added" }} }},
                         {{ from = {from}, to = {to}, group = "keyword" }},
                       }})"#,
                    ["set", "add"][below(2)]
                ),
            };
            let windows = visible_views(stage.conn(client));
            match below(12) {
                0..4 => stage.run(client, &edit),
                4 => stage.exec(&format!("local buf = iota.buffers()[1] {edit}")),
                5 => stage.run(client, "ctx.view:undo()"),
                6 => stage.send(client, down_key()),
                7 => stage.send(client, page_down_key()),
                8 => stage.wheel_to(client, line as u64),
                9 => {
                    let (window, _) = windows[below(windows.len())];
                    stage.lay_out(client, window, line as u64, below(7) as u64);
                }
                10 => stage.send(client, resize_to(3 + below(20) as u32)),
                _ => {
                    let on = below(3) > 0;
                    stage.set_wrap(on);
                }
            }
            stage.check_held();
            let (_, view) = stage.models[0].primary_view().unwrap();
            styled |= view.lines.values().flatten().any(|span| span.style.0 > 0);
            hinted |= !view.line_hints.is_empty();
        }
        assert!(styled && hinted, "nothing but plain text was drawn");
    }

    // ── Splits & windows ──────────────────────────────────────────────────

    /// A `TextInput` notification carrying `text`.
    fn text_input(text: &str) -> FromClient {
        FromClient::Notification(ClientNotification::TextInput {
            text: text.to_owned(),
        })
    }

    /// An `ExecuteCommand` notification for a no-argument command.
    fn execute(command: &str) -> FromClient {
        FromClient::Notification(ClientNotification::ExecuteCommand {
            command: command.to_owned(),
            args: vec![],
        })
    }

    /// Block until the next `LayoutUpdate`, returning its layout; discard anything
    /// in between. A layout always precedes the renders it triggers, so draining
    /// to it never skips a render a test then wants.
    fn recv_layout(client: &iota_protocol::ClientTransport) -> Layout {
        loop {
            if let FromServer::Notification(ServerNotification::LayoutUpdate(layout)) =
                client.recv().unwrap()
            {
                return layout;
            }
        }
    }

    /// Resize a never-split connection and drain its response: the re-emitted
    /// one-window `LayoutUpdate` plus the after-input render.
    fn resize(client: &iota_protocol::ClientTransport, width: u32, height: u32) {
        client
            .send(FromClient::Notification(ClientNotification::Resize {
                width,
                height,
            }))
            .unwrap();
        recv_layout(client);
        recv_render(client);
    }

    #[test]
    fn split_emits_a_two_window_layout_and_snapshots_the_new_view() {
        // `split` opens a new window on the same buffer, stacked above the
        // original over the drawable area, and both windows render.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        resize(&client, 80, 24);

        client.send(text_input("hello")).unwrap();
        let (orig_view, orig_text, _) = render_parts(&recv_render(&client)).unwrap();
        assert_eq!(orig_text, "hello");

        client.send(execute("split")).unwrap();

        let layout = recv_layout(&client);
        assert_eq!(layout.windows.len(), 2, "a split yields two windows");
        // Stacked, full width, equal heights summing to the 24-row area, y 0 / 12.
        assert_eq!((layout.windows[0].x, layout.windows[0].y), (0, 0));
        assert_eq!(
            (layout.windows[0].width, layout.windows[0].height),
            (80, 12)
        );
        assert_eq!((layout.windows[1].x, layout.windows[1].y), (0, 12));
        assert_eq!(
            (layout.windows[1].width, layout.windows[1].height),
            (80, 12)
        );
        // The new (upper) window is focused, under a fresh wire id; the original
        // is the lower window.
        let new_view = layout.windows[0].view;
        assert_eq!(layout.focused, new_view, "the new window takes focus");
        assert_ne!(new_view, orig_view, "the new window has its own wire id");
        assert_eq!(layout.windows[1].view, orig_view);

        // The focused (new) window snapshots first, carrying the shared text.
        let (first_view, first_text, _) = render_parts(&recv_render(&client)).unwrap();
        assert_eq!(first_view, new_view);
        assert_eq!(first_text, "hello", "the new view shows the shared buffer");
        // The original window re-syncs (its rect shrank) with the same text.
        let (second_view, second_text, _) = render_parts(&recv_render(&client)).unwrap();
        assert_eq!(second_view, orig_view, "the sibling window re-syncs");
        assert_eq!(second_text, "hello", "both windows show the same buffer");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn resize_window_command_reshapes_the_cell_rects() {
        // End to end, `resize-window height 0.1` shifts the stacked split
        // to 0.6/0.4, and the server's cell math turns that into 14/10 rows of
        // the 24-row drawable area (edge-stable rounding at 14.4). This needs
        // no wire change: the same LayoutUpdate message carries the new rects.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        resize(&client, 80, 24);
        client.send(execute("split")).unwrap();
        recv_layout(&client);

        client
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "resize-window".to_owned(),
                    args: vec!["height".to_owned(), "0.1".to_owned()],
                },
            ))
            .unwrap();
        let layout = recv_layout(&client);
        assert_eq!(layout.windows.len(), 2);
        assert_eq!((layout.windows[0].y, layout.windows[0].height), (0, 14));
        assert_eq!((layout.windows[1].y, layout.windows[1].height), (14, 10));
        assert_eq!(layout.focused, layout.windows[0].view, "focus unchanged");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn focus_next_routes_input_to_the_other_window() {
        // After a split (focus on the new window), `focus-next` moves focus back
        // to the original, so subsequent input edits the original view, which
        // has a caret independent of the new window's.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        resize(&client, 80, 24);

        client.send(text_input("hello")).unwrap();
        let (orig_view, _, _) = render_parts(&recv_render(&client)).unwrap();

        client.send(execute("split")).unwrap();
        let new_view = recv_layout(&client).focused;
        recv_render(&client); // new window snapshot
        recv_render(&client); // sibling re-sync

        client.send(execute("focus-next")).unwrap();
        assert_eq!(
            recv_layout(&client).focused,
            orig_view,
            "focus-next cycles back to the original window",
        );
        recv_render(&client); // the refocused window's cursor-only delta

        // Input now edits the original view; its caret advances, the new view's
        // stays at 0.
        client.send(text_input("X")).unwrap();
        let (delta_view, delta_text, delta_col) = render_parts(&recv_render(&client)).unwrap();
        assert_eq!(
            delta_view, orig_view,
            "input routes to the refocused window"
        );
        assert_eq!(delta_text, "helloX");
        assert_eq!(delta_col, 6, "the original caret advanced past the insert");
        let (sibling_view, _, sibling_col) = render_parts(&recv_render(&client)).unwrap();
        assert_eq!(sibling_view, new_view);
        assert_eq!(
            sibling_col, 0,
            "the new window's caret is independent, still 0"
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn a_wake_segment_results_fill_reaches_the_owner() {
        // A parked command that splits and fills the results window on
        // *resume* (as lsp-references does, docs/lsp.org): the wake
        // segment's layout, content render, and status must all reach the
        // owning client. This exercises attribution past the park.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"
                iota.command.define("late-fill", function(ctx)
                  iota.async.sleep(10)
                  local session = iota.project.results_session(ctx)
                  local buf = session.buffer
                  buf:sync()
                  buf:insert(0, "a.txt:1:1: hit\n")
                  session.view:set_selections({ { anchor = 0, head = 0 } })
                  iota.status("filled")
                end)
                "#,
            )
            .unwrap();
            srv.run(server)
        });

        hello(&client);
        client
            .send(FromClient::Notification(ClientNotification::Resize {
                width: 80,
                height: 24,
            }))
            .unwrap();
        let original = recv_layout(&client).focused;
        recv_render(&client);
        client.send(execute("late-fill")).unwrap();

        // The resumed segment pushes, in order: the two-window layout
        // focused on the results view, the status, and the fill's render.
        let layout = recv_layout(&client);
        assert_eq!(layout.windows.len(), 2, "the results split exists");
        assert_ne!(layout.focused, original, "focus moved to the results view");
        assert_eq!(recv_status(&client), "filled");
        recv_render_containing(&client, "a.txt:1:1: hit");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn edit_renders_both_windows_on_the_same_buffer() {
        // An edit in the focused window renders its delta and re-syncs the sibling
        // window on the same buffer with a snapshot (the acting delta
        // drained the damage, so the sibling has none to send as a delta).
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        resize(&client, 80, 24);

        client.send(text_input("hello")).unwrap();
        let (orig_view, _, _) = render_parts(&recv_render(&client)).unwrap();

        client.send(execute("split")).unwrap();
        let new_view = recv_layout(&client).focused;
        recv_render(&client);
        recv_render(&client);

        // Focus is on the new window; an insert there edits the shared buffer.
        client.send(text_input("Z")).unwrap();
        let acting = recv_render(&client);
        let (acting_view, acting_text, _) = render_parts(&acting).unwrap();
        assert_eq!(acting_view, new_view, "the acting window renders");
        assert!(
            matches!(
                acting,
                FromServer::Notification(ServerNotification::ViewDelta(_))
            ),
            "the acting window sends a delta",
        );
        assert_eq!(acting_text, "Zhello");

        let sibling = recv_render(&client);
        let (sibling_view, sibling_text, _) = render_parts(&sibling).unwrap();
        assert_eq!(sibling_view, orig_view, "the sibling window re-syncs");
        assert!(
            matches!(
                sibling,
                FromServer::Notification(ServerNotification::ViewSnapshot(_))
            ),
            "the sibling re-syncs with a snapshot (its damage was drained)",
        );
        assert_eq!(
            sibling_text, "Zhello",
            "both windows show the edited buffer"
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn close_window_closes_the_orphaned_view() {
        // `close-window` drops back to one full-area window and reaps the view no
        // window shows. The session primary survives, so a later mirror
        // still attaching to it is the behavioral proof that the reap spared
        // the seat.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        resize(&client_a, 80, 24);
        client_a.send(text_input("hello")).unwrap();
        recv_render(&client_a);

        client_a.send(execute("split")).unwrap();
        recv_layout(&client_a);
        recv_render(&client_a);
        recv_render(&client_a);

        client_a.send(execute("close-window")).unwrap();
        let layout = recv_layout(&client_a);
        assert_eq!(layout.windows.len(), 1, "close returns to a single window");
        assert_eq!(
            (layout.windows[0].width, layout.windows[0].height),
            (80, 24),
            "the surviving window fills the drawable area again",
        );
        recv_render(&client_a); // the survivor re-syncs; the server does not crash

        // The primary was not reaped: a second client mirrors it and sees "hello".
        hello(&client_b);
        client_b
            .send(FromClient::Request {
                id: RequestId(1),
                request: ClientRequest::AttachView,
            })
            .unwrap();
        assert!(
            matches!(
                client_b.recv().unwrap(),
                FromServer::Response {
                    result: Ok(ServerResponse::AttachView { .. }),
                    ..
                }
            ),
            "attaching to the intact primary succeeds",
        );
        let (_, mirror_text, _) = render_parts(&recv_render(&client_b)).unwrap();
        assert_eq!(mirror_text, "hello", "the mirror sees the intact primary");

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    /// A runtime with the full core policy layer over one buffer in one
    /// view (exposed to Lua as `buf` / `view`), without a server around
    /// it. The tests below drive this construction directly.
    fn policy_runtime(text: &str) -> (LuaRuntime, CoreViewId) {
        let runtime = LuaRuntime::new(Editor::new()).unwrap();
        ui::install(runtime.lua()).unwrap();
        register::install(runtime.lua()).unwrap();
        let dispatcher =
            Dispatcher::new(Arc::new(Scheduler::new(tokio::runtime::Handle::current())));
        dispatcher.install(runtime.lua()).unwrap();
        keymap::install(runtime.lua()).unwrap();
        runtime
            .exec(&format!(
                "buf = iota.create_buffer({text:?}); view = iota.open_view(buf)"
            ))
            .unwrap();
        let view = {
            let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
            let buffer = editor.buffer_ids().next().unwrap();
            editor.views_of(buffer).next().unwrap()
        };
        (runtime, view)
    }

    #[tokio::test]
    async fn a_store_producers_panel_reaches_the_render_seam() {
        // `render::panel` asks the generic store, not completion
        // alone, and the epoch `RenderState` carries is the merged one.
        let (runtime, core) = policy_runtime("hello\n");
        let wire = iota_protocol::ViewId(0);
        let mut places = HashMap::new();
        let mut draw = |last| {
            let lua = runtime.lua();
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            let place = place_of(&mut places, &mut editor, wire, core).unwrap();
            drop(editor);
            render::render(lua, core, wire, last, place, 24).unwrap().1
        };
        let first = draw(None);
        assert_eq!(first.panel_epoch, 0);
        assert!(render::panel(runtime.lua(), core, wire).is_none());

        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "hover",
                     anchor = { line = 0, col = 2 }, rows = { "doc" } })"#,
            )
            .unwrap();
        let second = draw(Some(first.clone()));
        assert!(second.panel_epoch > first.panel_epoch);
        let panel = render::panel(runtime.lua(), core, wire).unwrap();
        assert_eq!(panel.view, wire);
        assert_eq!(
            panel.anchor,
            iota_protocol::PanelAnchor::Text { line: 0, col: 2 }
        );
        assert_eq!(panel_row_text(&panel), ["doc"]);
        assert_eq!(panel.selected, None);

        // Closing it is a change too, and the close must reach the client.
        runtime.exec(r#"iota.panel.close(view, "hover")"#).unwrap();
        let third = draw(Some(second.clone()));
        assert!(third.panel_epoch > second.panel_epoch);
        assert!(render::panel(runtime.lua(), core, wire).is_none());
    }

    #[tokio::test]
    async fn closing_a_view_drops_its_panels_and_fires_view_closed_last() {
        // The generic store is a separate step in `forget_view_state`,
        // and the `view-closed` hook fires from `forget_view_state` after
        // every step, not from inside completion's.
        let (runtime, view) = policy_runtime("hello\n");
        runtime
            .exec(
                r#"iota.panel.show(view, { producer = "hover",
                     anchor = { line = 0, col = 0 }, rows = { "doc" } })
                   iota.commandline.enter({ view = view }, ':')
                   assert(iota.commandline.line(view) == '')"#,
            )
            .unwrap();
        assert!(iota_lua::panel::has_view_state(runtime.lua(), view));
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            editor.close_view(view).unwrap();
        }
        forget_view_state(&runtime, std::iter::once(&view), HashMap::new());
        assert!(!iota_lua::panel::has_view_state(runtime.lua(), view));
        // The command-line entry is dropped by the hook and has no step of its
        // own; it would otherwise hold the line of a view that no longer
        // exists.
        runtime
            .exec("assert(iota.commandline.line(view) == nil)")
            .unwrap();
    }

    #[tokio::test]
    async fn closing_a_view_forgets_its_pending_search_scan() {
        // SEARCH_SYNC_MAX (512 KiB) makes forcing an in-flight background
        // scan through the full-protocol harness above impractically slow
        // and racy; this drives `forget_view_state` directly against a
        // `LuaRuntime`, the construction `search_jobs`'s own tests use.
        // `install_next` returning `None` doesn't discriminate the wiring
        // under test from the lazy `Fate::Dead` path (both
        // leave a closed view's scan uninstalled), so the assertion instead
        // watches the doorbell: a job that ran to completion rings it, one
        // canceled before its match loop starts never does.
        use std::sync::atomic::{AtomicBool, Ordering};

        let editor = Editor::new();
        let runtime = LuaRuntime::new(editor).unwrap();
        let scheduler = Arc::new(Scheduler::new(tokio::runtime::Handle::current()));
        search_jobs::install_with_threshold(runtime.lua(), scheduler, 8).unwrap();
        let rang = Arc::new(AtomicBool::new(false));
        search_jobs::set_waker(runtime.lua(), {
            let rang = Arc::clone(&rang);
            Arc::new(move || rang.store(true, Ordering::SeqCst))
        });
        runtime
            .exec(r#"buf = iota.create_buffer("cat dog cat"); view = iota.open_view(buf)"#)
            .unwrap();
        runtime
            .exec(r#"assert(view:search_scan({ pattern = "cat" }, 0))"#)
            .unwrap();

        let view_id = {
            let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
            let buffer_id = editor.buffer_ids().next().unwrap();
            editor.views_of(buffer_id).next().unwrap()
        };
        {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            editor.close_view(view_id).unwrap();
        }
        forget_view_state(&runtime, std::iter::once(&view_id), HashMap::new());

        for _ in 0..25 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(
            !rang.load(Ordering::SeqCst),
            "the scan job was never cancelled: it completed and rang the doorbell"
        );
    }

    #[test]
    fn a_collapsed_split_regains_its_full_viewport_height() {
        // `viewport_rows` spends a row on the window status bar only in a real
        // split: a one-window layout draws no status row (the `laststatus=1`
        // rule the TUI paints by), so the survivor of a collapse must be taken
        // to have the full drawable height. One row short and its last text row
        // goes permanently unrendered.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        resize(&client, 80, 24);

        // More buffer lines than the viewport, so line count measures height.
        let text = (1..=30).fold(String::new(), |acc, i| acc + &format!("line {i}\n"));
        client.send(text_input(&text)).unwrap();
        recv_render(&client);

        client.send(execute("split")).unwrap();
        recv_layout(&client);
        recv_render(&client);
        recv_render(&client);

        client.send(execute("close-window")).unwrap();
        let layout = recv_layout(&client);
        let survivor = layout.windows[0].view;
        recv_render(&client); // the survivor's post-collapse re-sync

        // Scroll to the top: the resulting snapshot spans exactly the stamped
        // viewport height, making an off-by-one directly observable.
        client.send(scroll_to(survivor, 1, 0)).unwrap();
        let render = recv_render(&client);
        let FromServer::Notification(ServerNotification::ViewSnapshot(snapshot)) = render else {
            panic!("expected the scrolled survivor's snapshot, got {render:?}");
        };
        assert_eq!(
            snapshot.lines.len(),
            24,
            "the collapsed window renders its full drawable height again",
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn resize_reflows_a_split_layout_without_lua() {
        // A split connection reflows on `Resize` by re-multiplying its cached
        // fractions, with no Lua round trip.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        resize(&client, 80, 24);

        client.send(execute("split")).unwrap();
        recv_layout(&client);
        recv_render(&client);
        recv_render(&client);

        client
            .send(FromClient::Notification(ClientNotification::Resize {
                width: 100,
                height: 40,
            }))
            .unwrap();
        let layout = recv_layout(&client);
        assert_eq!(layout.windows.len(), 2);
        // Fractions re-multiplied by 100×40: two stacked 100×20 windows, y 0 / 20.
        assert_eq!((layout.windows[0].y, layout.windows[0].width), (0, 100));
        assert_eq!(layout.windows[0].height, 20);
        assert_eq!((layout.windows[1].y, layout.windows[1].width), (20, 100));
        assert_eq!(layout.windows[1].height, 20);

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn viewport_heights_follow_the_window_rects() {
        // Each split window sizes its view's clamp to the *window* height, not the
        // terminal's. A 12-row window is 11 text rows, so driving the
        // caret to line 20 scrolls the view to top = 20 - (11 - 1) = 10, from
        // the window height and not the terminal's 24.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        resize(&client, 80, 24);

        client.send(execute("split")).unwrap();
        let layout = recv_layout(&client);
        let new_view = layout.focused;
        assert_eq!(
            layout.windows[0].height, 12,
            "a 24-row area splits into 12-row windows",
        );
        recv_render(&client); // new window snapshot
        recv_render(&client); // sibling re-sync

        client.send(text_input(&"\n".repeat(20))).unwrap();
        let render = recv_render(&client);
        let (view, _, _) = render_parts(&render).unwrap();
        assert_eq!(view, new_view, "the focused window renders first");
        assert_eq!(
            snapshot_top_line(&render),
            Some(10),
            "the clamp uses the 11-row window height, not the full terminal",
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    // ── Mouse click-to-caret ───────────────────────────────────────────────

    /// A left-press `Mouse` notification at `(line, col)` in `view`'s window.
    fn mouse_click(view: WireViewId, line: u64, col: u32) -> FromClient {
        FromClient::Notification(ClientNotification::Mouse(iota_protocol::MouseEvent {
            kind: MouseKind::Press(MouseButton::Left),
            view,
            line,
            col,
            modifiers: Modifiers::NONE,
        }))
    }

    /// The wire view id and primary caret (line, column) of a render message
    /// (snapshot or delta); `None` for anything else. Contrast `render_parts`,
    /// which only needs the column.
    fn render_cursor(message: &FromServer) -> Option<(WireViewId, u64, u64)> {
        let (view, cursors) = match message {
            FromServer::Notification(ServerNotification::ViewSnapshot(s)) => (s.view, &s.cursors),
            FromServer::Notification(ServerNotification::ViewDelta(d)) => (d.view, &d.cursors),
            _ => return None,
        };
        let cursor = cursors
            .iter()
            .find(|c| c.primary)
            .or_else(|| cursors.first())?;
        Some((view, cursor.line, cursor.column))
    }

    #[test]
    fn mouse_click_moves_the_caret() {
        // A left-press notification routes through the ordinary command
        // path as `mouse-click` and answers with exactly the one render every
        // command produces (never split, so there is no sibling to re-sync).
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        resize(&client, 80, 24);

        client.send(text_input("hello\nworld")).unwrap();
        let (view, _, _) = render_parts(&recv_render(&client)).unwrap();

        client.send(mouse_click(view, 0, 2)).unwrap();
        let (clicked_view, line, column) = render_cursor(&recv_render(&client)).unwrap();
        assert_eq!(clicked_view, view);
        assert_eq!(line, 0);
        assert_eq!(column, 2, "the caret lands at the clicked column");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn mouse_click_on_the_other_window_focuses_it_and_routes_input() {
        // A click naming the unfocused window's view re-points `LayoutUpdate.focused`
        // exactly like `focus-next` does, and subsequent input follows it.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        resize(&client, 80, 24);

        client.send(text_input("hello")).unwrap();
        let (orig_view, _, _) = render_parts(&recv_render(&client)).unwrap();

        client.send(execute("split")).unwrap();
        recv_layout(&client); // the new window takes focus
        recv_render(&client); // new window snapshot
        recv_render(&client); // sibling re-sync

        client.send(mouse_click(orig_view, 0, 0)).unwrap();
        assert_eq!(
            recv_layout(&client).focused,
            orig_view,
            "the click re-points focus to the clicked window",
        );
        // The clicked window's caret placement. Its sibling needs no resync (no
        // buffer edit, no rect change), so this is the only render.
        recv_render(&client);

        client.send(text_input("X")).unwrap();
        let (delta_view, delta_text, _) = render_parts(&recv_render(&client)).unwrap();
        assert_eq!(delta_view, orig_view, "input routes to the clicked window");
        assert_eq!(
            delta_text, "Xhello",
            "the click placed the caret at the start"
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn a_click_in_a_scrolled_window_lands_on_the_line_it_names() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));
        let view = iota_protocol::ViewId(0);

        hello(&client);
        load_and_top(&client, 40);
        client.send(scroll_to(view, 1, 10)).unwrap();
        recv_render(&client);

        client.send(mouse_click(view, 12, 3)).unwrap();
        let (_, line, column) = render_cursor(&recv_render(&client)).unwrap();
        assert_eq!((line, column), (12, 3));

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn mouse_click_past_eof_lands_on_the_last_line() {
        // `position_to_offset` clamps a line past the buffer's end to the
        // last line rather than raising — a click is a gesture at wherever the
        // user aimed.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        resize(&client, 80, 24);

        client.send(text_input("one\ntwo\nthree")).unwrap();
        let (view, _, _) = render_parts(&recv_render(&client)).unwrap();

        client.send(mouse_click(view, 500, 0)).unwrap();
        let (clicked_view, line, _) = render_cursor(&recv_render(&client)).unwrap();
        assert_eq!(clicked_view, view);
        assert_eq!(line, 2, "the caret clamps to the last line");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    // ── Buffer identity on the wire (ViewInfo) ─────────────────────────────

    /// An `ExecuteCommand` notification for `edit` with a single path argument.
    fn edit_command(path: &str) -> FromClient {
        FromClient::Notification(ClientNotification::ExecuteCommand {
            command: "edit".to_owned(),
            args: vec![path.to_owned()],
        })
    }

    /// A real file in a fresh temp directory, containing `contents`. Returns
    /// the guard (dropping it deletes the directory) and the file's path.
    fn temp_file(name: &str, contents: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(name);
        fs_err::write(&file, contents).unwrap();
        let path = camino::Utf8Path::from_path(&file).unwrap().to_string();
        (dir, path)
    }

    #[test]
    fn edit_command_emits_view_info_with_the_bound_path_before_the_render() {
        // `:cmd edit <path>` binds a real path to the buffer; the next render
        // for that view must be preceded by a ViewInfo carrying it. The read
        // demotes the command, so the input segment renders first (path still
        // unbound, so no ViewInfo yet); the resumed segment then emits the
        // status, the identity notification, and the content render, strictly
        // in that order.
        let (_dir, path) = temp_file("note.txt", "hi");
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        client.send(edit_command(&path)).unwrap();

        // Skip the input segment's traffic; nothing before the status may
        // carry the bound path's identity.
        loop {
            match client.recv().unwrap() {
                FromServer::Notification(ServerNotification::StatusUpdate { .. }) => break,
                FromServer::Notification(ServerNotification::ViewInfo(info)) => {
                    panic!("ViewInfo before the resumed edit's status: {info:?}")
                }
                _ => continue,
            }
        }
        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::ViewInfo(info)) => {
                assert_eq!(info.view, WireViewId(0));
                assert_eq!(info.path.as_deref(), Some(path.as_str()));
            }
            other => panic!("expected view info, got {other:?}"),
        }
        let (_, text, _) = render_parts(&recv_render(&client)).unwrap();
        assert_eq!(text, "hi", "the render carries the loaded file's content");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn ordinary_edit_after_a_bound_path_emits_no_view_info() {
        // Once a path is bound and its ViewInfo sent, an ordinary content
        // edit must not re-emit it: the path itself did not change, so
        // the comparison matches.
        let (_dir, path) = temp_file("note.txt", "hi");
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        client.send(edit_command(&path)).unwrap();
        // The demoted edit's resumed segment ends with the content render;
        // everything up to it, ViewInfo included, is consumed here.
        collect_until_render_containing(&client, "hi");

        // An ordinary keystroke edits the buffer without touching its path.
        client.send(text_input("!")).unwrap();
        let next = client.recv().unwrap();
        assert!(
            !matches!(
                next,
                FromServer::Notification(ServerNotification::ViewInfo(_))
            ),
            "an ordinary edit must not re-emit ViewInfo: {next:?}"
        );
        assert!(
            render_parts(&next).is_some(),
            "expected the edit's render, got {next:?}"
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn split_emits_view_info_for_the_new_windows_own_view() {
        // A split opens a new View on the same buffer under a fresh
        // wire id; this connection never rendered that wire id before, so its
        // first render is preceded by its own ViewInfo carrying the
        // buffer's already-bound path, even though that path's ViewInfo was
        // already sent once, for the original window.
        let (_dir, path) = temp_file("note.txt", "hello");
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);
        resize(&client, 80, 24);

        client.send(edit_command(&path)).unwrap();
        // Consume the demoted edit's traffic through its content render. The
        // original window's ViewInfo is part of it.
        collect_until_render_containing(&client, "hello");

        client.send(execute("split")).unwrap();
        let layout = recv_layout(&client);
        let new_view = layout.focused;

        match client.recv().unwrap() {
            FromServer::Notification(ServerNotification::ViewInfo(info)) => {
                assert_eq!(info.view, new_view);
                assert_eq!(info.path.as_deref(), Some(path.as_str()));
            }
            other => panic!("expected the new window's view info, got {other:?}"),
        }
        recv_render(&client); // the new window's snapshot

        // The sibling (original) window re-syncs (its rect shrank) but its
        // path is unchanged, so it gets no ViewInfo of its own.
        let sibling = client.recv().unwrap();
        assert!(
            !matches!(
                sibling,
                FromServer::Notification(ServerNotification::ViewInfo(_))
            ),
            "the unchanged sibling should not get a ViewInfo: {sibling:?}"
        );
        assert!(
            render_parts(&sibling).is_some(),
            "expected the sibling's re-sync render, got {sibling:?}"
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    // ── The async loop (wake, attribution, owners, bg parse) ──────────────

    /// Block until a `StatusUpdate`, returning its text; renders and other
    /// notifications are skipped. A slept command's status arrives behind its
    /// owner's observer renders, so this matches on the message and
    /// does not rely on a fixed message count.
    fn recv_message(client: &iota_protocol::ClientTransport) -> String {
        loop {
            if let FromServer::Notification(ServerNotification::MessageArea { text }) =
                client.recv().unwrap()
            {
                return text;
            }
        }
    }

    fn recv_status(client: &iota_protocol::ClientTransport) -> String {
        loop {
            if let FromServer::Notification(ServerNotification::StatusUpdate { text }) =
                client.recv().unwrap()
            {
                return text;
            }
        }
    }

    /// Blocking-drain until a render whose text contains `needle`, returning every
    /// message seen up to and including it. A negative — "B never received X" —
    /// cannot be proven by a blocking recv, so a test drives its *own* edit to a
    /// known render and inspects this backlog: a misrouted owner-only effect
    /// would appear here ahead of the render, sent during the earlier
    /// resume segment, which the FIFO transport ordered before this input.
    fn collect_until_render_containing(
        client: &iota_protocol::ClientTransport,
        needle: &str,
    ) -> Vec<FromServer> {
        let mut seen = Vec::new();
        loop {
            let message = client.recv().unwrap();
            let hit = render_parts(&message).is_some_and(|(_, text, _)| text.contains(needle));
            seen.push(message);
            if hit {
                return seen;
            }
        }
    }

    /// Everything `client` has queued right now, without blocking. This is the
    /// trailing backlog after a synchronizing round-trip, for the same negative
    /// assertions.
    fn drain_pending(client: &iota_protocol::ClientTransport) -> Vec<FromServer> {
        let mut seen = Vec::new();
        while let Ok(Some(message)) = client.try_recv() {
            seen.push(message);
        }
        seen
    }

    #[test]
    fn slept_command_resumes_with_no_further_input() {
        // A demoted `iota.async.sleep` completes on the scheduler and rings the
        // doorbell, so the loop resumes the command and delivers its status
        // with *no* subsequent client event. This guards against a resumption
        // channel that the blocking point cannot see, under which an idle
        // server leaves the command parked forever.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"iota.command.define("nap", function()
                     iota.async.sleep(20)
                     iota.status("woke")
                   end)"#,
            )
            .unwrap();
            srv.run(server)
        });

        hello(&client);
        client
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "nap".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();

        // Nothing else is sent: the resume must arrive on the doorbell alone.
        assert_eq!(recv_status(&client), "woke");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn slept_status_reaches_its_owner_not_the_actor() {
        // Attribution: A's slept command resumes under the doorbell and its
        // status routes to A, the command's recorded owner, even though B's
        // keystroke was the traffic in flight when the sleep elapsed. This
        // guards against routing the effect to whoever pumps next, which would
        // send A's status to B (the actor).
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"iota.command.define("nap", function()
                     iota.async.sleep(30)
                     iota.status("woke-a")
                   end)"#,
            )
            .unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "nap".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();
        // B types while A sleeps; its edit is serviced (proving B's input flows
        // during the sleep) before A's resume fires.
        client_b.send(char_key('x')).unwrap();
        recv_render_containing(&client_b, "x");

        // A's status reaches A, and only after the sleep, through the doorbell
        // resume.
        assert_eq!(recv_status(&client_a), "woke-a");

        // B round-trips its own edit so the loop has run everything through A's
        // resume segment; B's whole backlog must then carry no StatusUpdate.
        client_b.send(char_key('z')).unwrap();
        let mut backlog = collect_until_render_containing(&client_b, "z");
        backlog.extend(drain_pending(&client_b));
        assert!(
            backlog.iter().all(|message| !matches!(
                message,
                FromServer::Notification(ServerNotification::StatusUpdate { .. })
            )),
            "B (the actor, not the owner) must never receive A's slept status: {backlog:?}",
        );

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn slept_quit_removes_owner_not_actor() {
        // Attribution of the `quit` verb: A's slept command calls
        // iota.quit() on resume; the teardown targets A (the owner), not whoever's
        // keystroke was in flight. B keeps editing and the server survives.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"iota.command.define("nap_quit", function()
                     iota.async.sleep(20)
                     iota.quit()
                   end)"#,
            )
            .unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "nap_quit".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();
        client_b.send(char_key('x')).unwrap();
        recv_render_containing(&client_b, "x"); // B edits during A's sleep

        // A's resumed quit shuts A's session down: A is told, B is not.
        assert!(recv_until_shutdown(&client_a));

        // B is unaffected and keeps editing the shared buffer.
        client_b.send(char_key('z')).unwrap();
        recv_render_containing(&client_b, "xz");

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn slept_prompt_asks_its_owner() {
        // A prompt from a *resumed* command is addressed to the
        // command's owner (A), whose answer resumes it; B, the actor during the
        // sleep, gets no request at all. This guards against addressing it by
        // drain-time identity, under which a post-sleep `iota.prompt` reaches
        // whoever pumps.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"iota.command.define("nap_ask", function()
                     iota.async.sleep(20)
                     local answer = iota.prompt("Q?")
                     iota.status("got " .. tostring(answer))
                   end)"#,
            )
            .unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "nap_ask".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();
        client_b.send(char_key('x')).unwrap();
        recv_render_containing(&client_b, "x"); // B types during A's sleep

        // The prompt from the resumed command is relayed to A, its owner.
        let (id, request) = recv_request(&client_a);
        assert!(
            matches!(request, ServerRequest::Prompt { ref message, .. } if message == "Q?"),
            "the resumed prompt must reach the owner A, got {request:?}",
        );

        client_a
            .send(FromClient::Response {
                id,
                response: ClientResponse::Prompt {
                    answer: Some("yep".to_owned()),
                },
            })
            .unwrap();
        assert_eq!(recv_status(&client_a), "got yep");

        // B, the actor during the sleep, must never have seen the request.
        client_b.send(char_key('z')).unwrap();
        let mut backlog = collect_until_render_containing(&client_b, "z");
        backlog.extend(drain_pending(&client_b));
        assert!(
            backlog
                .iter()
                .all(|message| !matches!(message, FromServer::Request { .. })),
            "B must not receive the owner's prompt request: {backlog:?}",
        );

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn timeout_fired_binding_delivers_its_effects() {
        // The keychord-ambiguity branch is an attributed segment: a
        // binding that is both complete and a prefix fires the shorter binding
        // on the timeout, and *its* effects drain to the arming client. This
        // guards against a timeout branch that pumps but drains no effects,
        // which leaves the status queued until unrelated later input flushes
        // (and misattributes) it.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"
                iota.command.define("timed_cmd", function() iota.status("timed") end)
                -- `g` is a complete binding and a prefix of `gx`, so a lone `g`
                -- is ambiguous and arms the timeout in the default insert state.
                iota.keymap.base["g"] = {
                  run = "timed_cmd",
                  ["x"] = { run = function() end },
                }
                "#,
            )
            .unwrap();
            srv.run(server)
        });

        hello(&client);
        client
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::Char('g'), Modifiers::NONE),
            )))
            .unwrap();

        // No second key: after the ~500ms ambiguity deadline the short binding
        // fires and its status arrives with nothing else sent.
        assert_eq!(recv_status(&client), "timed");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn which_key_reaches_the_client_after_its_delay_and_waits_for_the_key() {
        // End to end: a pending prefix arms the which-key deadline, the
        // loop wakes for it, and the hint goes out as the panel ahead of a
        // render. The prefix has no binding of its own, so the ambiguity
        // timeout is canceled and the hint waits for its key, which then
        // closes it.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"
                iota.settings.set("which_key.delay", 50)
                iota.keymap.base["g"] = {
                  ["x"] = { run = function() iota.status("ran gx") end, desc = "Probe x" },
                }
                "#,
            )
            .unwrap();
            srv.run(server)
        });

        hello(&client);
        client
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::Char('g'), Modifiers::NONE),
            )))
            .unwrap();

        // The hint arrives on the panel, echo-anchored, before anything else
        // the prefix could have produced.
        let panel = loop {
            match client.recv().unwrap() {
                FromServer::Notification(ServerNotification::PanelUpdate(panel)) => break panel,
                FromServer::Notification(ServerNotification::PanelClose { .. }) => {
                    panic!("the hint closed before it showed")
                }
                _ => continue,
            }
        };
        assert_eq!(panel.anchor, iota_protocol::PanelAnchor::EchoArea);
        assert_eq!(panel_row_text(&panel), ["x  Probe x"]);
        // The render that the hint preceded.
        while render_parts(&client.recv().unwrap()).is_none() {}

        // Past the 500ms ambiguity window the prefix is still pending: no
        // close and no flush reach the client while the window elapses. Then
        // `x` completes it, the hint closes, and the binding's status follows.
        let window = Instant::now() + Duration::from_millis(700);
        while Instant::now() < window {
            if let Some(message) = client.try_recv().unwrap() {
                assert!(
                    !matches!(
                        message,
                        FromServer::Notification(ServerNotification::PanelClose { .. })
                    ),
                    "the hint must outlive the ambiguity window"
                );
            }
            std::thread::yield_now();
        }
        client
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::Char('x'), Modifiers::NONE),
            )))
            .unwrap();
        // The status is an effect of the segment and the close is sent with
        // the segment's render (ordered ahead of the render message), so
        // read through to that render and check both.
        let (mut closed, mut status) = (false, None);
        loop {
            let message = client.recv().unwrap();
            match &message {
                FromServer::Notification(ServerNotification::PanelClose { .. }) => closed = true,
                FromServer::Notification(ServerNotification::StatusUpdate { text }) => {
                    status = Some(text.clone())
                }
                _ => {}
            }
            if render_parts(&message).is_some() {
                break;
            }
        }
        assert_eq!(status.as_deref(), Some("ran gx"));
        assert!(closed, "the hint closes with the entry");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn owner_disconnect_drops_slept_effects_without_killing_the_server() {
        // A command outlives its owner's disconnect; it is not
        // canceled. When it resumes, its owner-targeted status finds no
        // session and drops, and the loop neither panics nor misroutes. B keeps
        // working throughout, and the serve thread returns cleanly.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"
                iota.command.define("nap_mark", function()
                  iota.async.sleep(30)
                  RESUMED = true          -- observable proof the resume body ran
                  iota.status("woke")     -- routed to A, whose session has left
                end)
                iota.command.define("check_resumed", function()
                  iota.status(RESUMED and "resumed=yes" or "resumed=no")
                end)
                "#,
            )
            .unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "nap_mark".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();
        drop(client_a); // A leaves immediately, mid-sleep.

        // B polls until the orphaned command has resumed (its Lua ran). This is a
        // deterministic wait — no fixed test-side sleep — that also proves B keeps
        // being serviced while A's command completes owner-less.
        let mut resumed = false;
        for _ in 0..100_000 {
            client_b
                .send(FromClient::Notification(
                    ClientNotification::ExecuteCommand {
                        command: "check_resumed".to_owned(),
                        args: vec![],
                    },
                ))
                .unwrap();
            if recv_status(&client_b) == "resumed=yes" {
                resumed = true;
                break;
            }
        }
        assert!(
            resumed,
            "the owner-less command must still resume; its effects merely drop",
        );

        // B still edits and renders; then it leaves and the loop returns Ok.
        client_b.send(char_key('z')).unwrap();
        recv_render_containing(&client_b, "z");

        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    // ── Global cancel (docs/async-loop.org) ───────────────────────────────

    /// The nap/check config the cancel tests share: `NAPPING` proves the
    /// command parked (set before its yield), `RESUMED` that its body ran on.
    const NAP_COMMANDS: &str = r#"
        iota.command.define("nap_mark", function()
          NAPPING = true
          iota.async.sleep(30)
          RESUMED = true
        end)
        iota.command.define("check_nap", function()
          iota.status(RESUMED and "resumed" or (NAPPING and "napping" or "idle"))
        end)
    "#;

    #[test]
    fn ctrl_g_with_nothing_pending_reports_quit_only() {
        // No-op: the base C-g dispatches `cancel`, whose own "Quit" echo
        // arrives. With nothing parked, no count status follows.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"iota.command.define("marker", function() iota.status("marker") end)"#,
            )
            .unwrap();
            srv.run(server)
        });

        hello(&client);
        client.send(ctrl_key('g')).unwrap();
        assert_eq!(recv_status(&client), "Quit");

        // Wire order shows that no "cancelled" count came in between: the very
        // next status is the marker's own.
        client
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "marker".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();
        assert_eq!(recv_status(&client), "marker");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn ctrl_g_cancels_a_slept_command_and_reports_the_count() {
        // Sleep-park: C-g drops the parked command for good. The count
        // status arrives, and the body after the yield never runs even well
        // past the sleep's own deadline.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(NAP_COMMANDS).unwrap();
            srv.run(server)
        });

        hello(&client);
        client
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "nap_mark".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();
        // Same transport, so the nap is parked before the key is processed.
        client.send(ctrl_key('g')).unwrap();
        assert_eq!(recv_status(&client), "Quit");
        assert_eq!(recv_status(&client), "Quit — cancelled 1");

        // A time-floored poll (the owner_disconnect pattern, inverted): had
        // the 30 ms sleep survived, its resume would arrive inside this window
        // and change the status to "resumed".
        let deadline = std::time::Instant::now() + Duration::from_millis(120);
        while std::time::Instant::now() < deadline {
            client
                .send(FromClient::Notification(
                    ClientNotification::ExecuteCommand {
                        command: "check_nap".to_owned(),
                        args: vec![],
                    },
                ))
                .unwrap();
            assert_eq!(
                recv_status(&client),
                "napping",
                "a cancelled command must never resume"
            );
        }

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn ctrl_g_drops_a_parked_prompt_and_the_late_reply_noops() {
        // Prompt-park: the sweep drops the pending request entry,
        // so the client's late answer resolves nothing — no resume,
        // no panic — and the server keeps serving. Wire order on the single
        // connection makes the negative deterministic: the late reply is
        // processed before the check that observes nothing happened.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"
                iota.command.define("ask_mark", function()
                  ANSWERED = iota.prompt("Name? ") or "declined"
                end)
                iota.command.define("check_answered", function()
                  iota.status(ANSWERED or "unanswered")
                end)
                "#,
            )
            .unwrap();
            srv.run(server)
        });

        hello(&client);
        client
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "ask_mark".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();
        let (id, _) = recv_request(&client);

        client.send(ctrl_key('g')).unwrap();
        assert_eq!(recv_status(&client), "Quit");
        assert_eq!(recv_status(&client), "Quit — cancelled 1");

        client
            .send(FromClient::Response {
                id,
                response: ClientResponse::Prompt {
                    answer: Some("bob".to_owned()),
                },
            })
            .unwrap();
        client
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "check_answered".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();
        assert_eq!(recv_status(&client), "unanswered");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn ctrl_g_is_global_across_clients() {
        // One C-g drops every parked command regardless of owner. Mirroring is
        // one human at two clients, and no sweep registry records an owner, so
        // the cancel is not scoped by owner.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            // B sees the nap and cancels it in two round trips, which a loaded
            // machine can take well over the shared 30 ms to schedule.
            srv.load_config(&NAP_COMMANDS.replace("sleep(30)", "sleep(400)"))
                .unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);

        client_a
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "nap_mark".to_owned(),
                    args: vec![],
                },
            ))
            .unwrap();
        // Cross-connection ordering is not guaranteed, so B waits until the
        // server is known to have parked A's command before canceling.
        loop {
            client_b
                .send(FromClient::Notification(
                    ClientNotification::ExecuteCommand {
                        command: "check_nap".to_owned(),
                        args: vec![],
                    },
                ))
                .unwrap();
            if recv_status(&client_b) == "napping" {
                break;
            }
        }

        client_b.send(ctrl_key('g')).unwrap();
        assert_eq!(recv_status(&client_b), "Quit");
        assert_eq!(
            recv_status(&client_b),
            "Quit — cancelled 1",
            "B's C-g must drop A's command (global cancel)"
        );

        // A's command is gone, not delayed (the time-floored poll again).
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        while std::time::Instant::now() < deadline {
            client_a
                .send(FromClient::Notification(
                    ClientNotification::ExecuteCommand {
                        command: "check_nap".to_owned(),
                        args: vec![],
                    },
                ))
                .unwrap();
            assert_eq!(recv_status(&client_a), "napping");
        }

        client_a
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        client_b
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn background_parse_installs_and_restyles_with_no_further_input() {
        // Attaching a language to an over-threshold buffer parses on the
        // scheduler; the install and its styled repaint arrive via the doorbell,
        // with no further client input. The parse ran off the interactive thread,
        // and its result caught up and rendered as its own wake iteration.
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        hello(&client);

        // A rust buffer comfortably past SYNC_PARSE_MAX (64 KiB), so `set-language`
        // takes the background path instead of parsing inline.
        let source = "fn f() { let x = 1; }\n".repeat(3200);
        assert!(
            source.len() > 64 * 1024,
            "fixture must exceed the background threshold, got {} bytes",
            source.len(),
        );
        client.send(text_input(&source)).unwrap();
        recv_render(&client); // the insert's (unstyled) render

        client
            .send(FromClient::Notification(
                ClientNotification::ExecuteCommand {
                    command: "set-language".to_owned(),
                    args: vec!["rust".to_owned()],
                },
            ))
            .unwrap();

        // No further input. The immediate status and the still-unstyled pending
        // render precede the background install, which interns the theme styles
        // and pushes them ahead of the repaint (docs/treesitter.org).
        let mut style_entries = Vec::new();
        loop {
            match client.recv().unwrap() {
                FromServer::Notification(ServerNotification::StyleTable(update)) => {
                    style_entries.extend(update.entries);
                    break;
                }
                FromServer::Notification(_) => {}
                other => panic!("unexpected message before the style table: {other:?}"),
            }
        }
        assert!(
            style_entries
                .iter()
                .any(|(id, style)| id.0 > 0 && *style != Style::default()),
            "the background install must intern non-default styles: {style_entries:?}",
        );

        // The convergence render follows, its spans referencing the new styles.
        // It arrives on the doorbell alone, with nothing else sent.
        let lines = loop {
            let (lines, styled) = match client.recv().unwrap() {
                FromServer::Notification(ServerNotification::ViewDelta(delta)) => {
                    let styled = delta
                        .lines
                        .iter()
                        .any(|line| line.spans.iter().any(|span| span.style.0 > 0));
                    (delta.lines, styled)
                }
                FromServer::Notification(ServerNotification::ViewSnapshot(snap)) => {
                    let styled = snap
                        .lines
                        .iter()
                        .any(|line| line.spans.iter().any(|span| span.style.0 > 0));
                    (snap.lines, styled)
                }
                FromServer::Notification(_) => continue,
                other => panic!("unexpected message before the styled render: {other:?}"),
            };
            if styled {
                break lines;
            }
        };

        let styled_spans: Vec<_> = lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .filter(|span| span.style.0 > 0)
            .collect();
        assert!(
            !styled_spans.is_empty(),
            "the repaint must carry spans with interned styles",
        );
        assert!(
            styled_spans
                .iter()
                .all(|span| style_entries.iter().any(|(id, _)| *id == span.style)),
            "every styled span references a style announced in the table first",
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// An `ExecuteCommand` notification carrying arguments.
    fn execute_with(command: &str, args: &[&str]) -> FromClient {
        FromClient::Notification(ClientNotification::ExecuteCommand {
            command: command.to_owned(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
        })
    }

    /// The `save` command demotes at the write effect and resumes via
    /// the doorbell: its status arrives with no further input, and the file
    /// is written atomically.
    #[test]
    fn async_save_delivers_status_via_wake() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.txt");
        let path_str = path.to_str().unwrap();

        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));
        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "hello, disk".to_owned(),
            }))
            .unwrap();
        client.send(execute_with("save", &[path_str])).unwrap();

        // Nothing further is sent: the write ran on the scheduler and the
        // resumed segment's status arrived through the wake path alone.
        assert_eq!(recv_status(&client), format!("wrote {path_str}"));
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "hello, disk");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// End to end: a client that saves and immediately leaves still gets
    /// its file, because every serve-loop exit drains in-flight writes before
    /// the runtime (and its write task) is dropped.
    #[test]
    fn save_then_immediate_quit_lands_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("durable.txt");
        let path_str = path.to_str().unwrap();

        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));
        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "durable".to_owned(),
            }))
            .unwrap();
        // The stage + job spawn happen inside the save command's own segment,
        // so by the time the Goodbye is processed the write is registered as
        // in flight. The drain must wait for it even though the loop exits
        // before the command ever resumes.
        client.send(execute_with("save", &[path_str])).unwrap();
        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();

        handle.join().unwrap().unwrap();
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "durable");
    }

    /// The `edit` command's read runs on the scheduler: the loaded
    /// content renders via the doorbell with no further input, and the status
    /// names the file.
    #[test]
    fn async_edit_loads_via_wake() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("novel.txt");
        fs_err::write(&path, "call me ishmael").unwrap();
        let path_str = path.to_str().unwrap();

        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));
        hello(&client);

        client.send(execute_with("edit", &[path_str])).unwrap();

        let backlog = collect_until_render_containing(&client, "call me ishmael");
        assert!(
            backlog.iter().any(|message| matches!(
                message,
                FromServer::Notification(ServerNotification::StatusUpdate { text })
                    if text == &format!("opened {path_str}")
            )),
            "the resumed edit's status precedes or accompanies its render",
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// A state change made by a demoted command's *resumed* segment fires its
    /// hooks in that segment, not the next keystroke's: under vim,
    /// typing dirties the scratch buffer so `edit` opens the file in a new
    /// view; the swap re-enters `insert` on that view when the read resumes,
    /// and vim's `-- INSERT --` arrives with the resumed render rather than
    /// after some later key.
    #[test]
    fn a_resumed_segments_state_change_fires_its_hooks_in_that_segment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("other.txt");
        fs_err::write(&path, "elsewhere").unwrap();
        let path_str = path.to_str().unwrap();

        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.enable_vim_bindings().unwrap();
            srv.run(server)
        });
        hello(&client);

        // Into insert (`-- INSERT --` once), type so the scratch is no longer
        // an untouched buffer `edit` would load in place.
        client
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::Escape, Modifiers::NONE),
            )))
            .unwrap();
        client
            .send(FromClient::Notification(ClientNotification::Key(
                KeyEvent::new(KeyCode::Char('i'), Modifiers::NONE),
            )))
            .unwrap();
        client.send(text_input("dirty")).unwrap();
        let _ = collect_until_render_containing(&client, "dirty");
        let _ = drain_pending(&client);

        client.send(execute_with("edit", &[path_str])).unwrap();
        let backlog = collect_until_render_containing(&client, "elsewhere");
        assert!(
            backlog.iter().any(|message| matches!(
                message,
                FromServer::Notification(ServerNotification::StatusUpdate { text })
                    if text == "-- INSERT --"
            )),
            "the swapped view's insert hook fired with the resumed segment: {backlog:?}",
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    // ── Completion sessions and the anchored panel ───────────────────────

    /// Drain until the next render, returning the panel notifications seen on
    /// the way. A panel change is ordered ahead of its render message, so
    /// the messages for one render always include it.
    fn recv_render_collecting_panels(
        client: &iota_protocol::ClientTransport,
    ) -> (Vec<ServerNotification>, FromServer) {
        let mut panels = Vec::new();
        loop {
            let message = client.recv().unwrap();
            if let FromServer::Notification(
                notification @ (ServerNotification::PanelUpdate(_)
                | ServerNotification::PanelClose { .. }),
            ) = message
            {
                panels.push(notification);
                continue;
            }
            if render_parts(&message).is_some() {
                return (panels, message);
            }
        }
    }

    fn panel_row_text(panel: &iota_protocol::Panel) -> Vec<String> {
        panel
            .rows
            .iter()
            .map(|row| row.spans.iter().map(|span| span.text.as_str()).collect())
            .collect()
    }

    /// `clickable` opens a panel of three rows; a click writes its row and
    /// column into the buffer, and one on the last row raises.
    const CLICKABLE_PANEL: &str = r#"
        iota.command.define("clickable", function(ctx)
            iota.panel.show(ctx.view, {
                producer = "test", anchor = "echo", rows = { "one", "two", "raises" },
                on_click = function(cctx, row, col)
                    if row == 2 then error("no such luck") end
                    cctx.view:insert(string.format("<%d:%d>", row, col))
                end,
            })
        end)
    "#;

    /// A client whose view shows the `clickable` panel, with the panel.
    fn with_clickable_panel() -> (
        iota_protocol::ClientTransport,
        std::thread::JoinHandle<Result<(), Disconnected>>,
        iota_protocol::Panel,
    ) {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(CLICKABLE_PANEL).unwrap();
            srv.run(server)
        });
        hello(&client);
        client.send(execute("clickable")).unwrap();
        let (panels, _) = recv_render_collecting_panels(&client);
        match <[_; 1]>::try_from(panels) {
            Ok([ServerNotification::PanelUpdate(panel)]) => (client, handle, panel),
            other => panic!("expected one PanelUpdate, got {other:?}"),
        }
    }

    fn panel_click(
        panel: &iota_protocol::Panel,
        row: u32,
        kind: MouseKind,
        modifiers: Modifiers,
    ) -> FromClient {
        FromClient::Notification(ClientNotification::PanelClick {
            view: panel.view,
            serial: panel.serial,
            row,
            col: 2,
            kind,
            modifiers,
        })
    }

    /// Send `click`, then type `mark`, and return the text of every render up
    /// to the one that shows the mark: one for the click, one for the typing.
    fn click_then_type(
        client: &iota_protocol::ClientTransport,
        click: FromClient,
        mark: &str,
    ) -> Vec<String> {
        client.send(click).unwrap();
        client.send(text_input(mark)).unwrap();
        let mut texts = Vec::new();
        loop {
            let (_, text, _) = render_parts(&recv_render(client)).unwrap();
            let last = text.contains(mark);
            texts.push(text);
            if last {
                return texts;
            }
        }
    }

    #[test]
    fn a_right_click_or_a_modified_click_on_a_panel_does_nothing() {
        let (client, handle, panel) = with_clickable_panel();
        let left = MouseKind::Press(MouseButton::Left);
        let held = |ctrl, alt, shift, meta| Modifiers {
            ctrl,
            alt,
            shift,
            meta,
        };
        let ignored = [
            (MouseKind::Press(MouseButton::Right), Modifiers::NONE),
            (MouseKind::Press(MouseButton::Middle), Modifiers::NONE),
            (MouseKind::Release(MouseButton::Left), Modifiers::NONE),
            (MouseKind::Drag(MouseButton::Left), Modifiers::NONE),
            (MouseKind::ScrollDown, Modifiers::NONE),
            (left, held(true, false, false, false)),
            (left, held(false, true, false, false)),
            (left, held(false, false, true, false)),
            (left, held(false, false, false, true)),
        ];
        let mut typed = String::new();
        for (n, (kind, modifiers)) in ignored.into_iter().enumerate() {
            let mark = format!("[{n}]");
            typed.push_str(&mark);
            let texts = click_then_type(&client, panel_click(&panel, 1, kind, modifiers), &mark);
            assert_eq!(texts.len(), 2, "{kind:?} {modifiers:?}: {texts:?}");
            assert_eq!(texts[1], typed, "{kind:?} {modifiers:?}");
        }

        // The panel is still the one that was clicked: a plain click lands.
        let texts = click_then_type(
            &client,
            panel_click(&panel, 1, left, Modifiers::NONE),
            "end",
        );
        assert_eq!(texts[1], format!("{typed}<1:2>end"));

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn a_panel_click_is_answered_by_one_render() {
        let (client, handle, panel) = with_clickable_panel();
        let left = MouseKind::Press(MouseButton::Left);
        let click = |row| panel_click(&panel, row, left, Modifiers::NONE);

        let texts = click_then_type(&client, click(0), "a");
        assert_eq!(texts, ["<0:2>", "<0:2>a"]);

        // A row that is not there, and a handler that raises.
        assert_eq!(click_then_type(&client, click(3), "b").len(), 2);
        client.send(click(2)).unwrap();
        let reported = loop {
            match client.recv().unwrap() {
                FromServer::Notification(ServerNotification::MessageArea { text }) => break text,
                message => assert!(render_parts(&message).is_none(), "no error was reported"),
            }
        };
        assert!(reported.contains("no such luck"), "{reported}");
        recv_render(&client);
        client.send(text_input("c")).unwrap();
        assert_eq!(render_parts(&recv_render(&client)).unwrap().1, "<0:2>abc");

        // The panel is shown again, so the one that was clicked is gone.
        client.send(execute("clickable")).unwrap();
        recv_render(&client);
        let texts = click_then_type(&client, click(0), "d");
        assert_eq!(texts.len(), 2);
        assert_eq!(texts[1], "<0:2>abcd");

        // A view this connection never had.
        let mut elsewhere = panel.clone();
        elsewhere.view = WireViewId(99);
        let click = panel_click(&elsewhere, 0, left, Modifiers::NONE);
        assert_eq!(click_then_type(&client, click, "e").len(), 2);

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn a_panel_click_acts_on_the_panels_view_and_leaves_the_focus() {
        let mut stage = Stage::new(&[24]);
        stage.serve.runtime.exec(CLICKABLE_PANEL).unwrap();
        stage.send(0, execute("clickable"));
        let clicked = stage.focused(0);
        stage.send(0, execute("split"));
        let focused = stage.focused(0);
        assert_ne!(focused, clicked);
        stage.send(0, down_key());

        let panel = stage.models[0].panel(clicked).unwrap().clone();
        assert!(stage.models[0].panel(focused).is_none());
        let left = MouseKind::Press(MouseButton::Left);
        stage.send(0, panel_click(&panel, 1, left, Modifiers::NONE));
        assert!(stage.text().starts_with("<1:2>line 0\nline 1\n"));
        assert_eq!(stage.focused(0), focused);
        assert_eq!(stage.models[0].layout().unwrap().focused, focused);
        stage.send(0, text_input("x"));
        assert!(stage.text().starts_with("<1:2>line 0\nxline 1\n"));
    }

    #[test]
    fn a_click_on_a_command_line_candidate_completes_the_line() {
        let mut stage = Stage::new(&[24]);
        stage.send(0, execute("command-line"));
        stage.send(0, text_input("focus-"));
        stage.press("C-n");
        let text = stage.text();
        let panel = stage.models[0].panel(stage.focused(0)).unwrap().clone();
        assert_eq!(panel.anchor, iota_protocol::PanelAnchor::EchoArea);
        let candidates = panel_row_text(&panel);
        let row = candidates
            .iter()
            .position(|row| row.starts_with("focus-next "));
        let row = row.unwrap_or_else(|| panic!("{candidates:?}"));
        assert_ne!(row, 0);

        let left = MouseKind::Press(MouseButton::Left);
        stage.send(0, panel_click(&panel, row as u32, left, Modifiers::NONE));
        assert_eq!(stage.models[0].status(), "M-x focus-next");
        assert!(stage.models[0].panel(stage.focused(0)).is_none());
        // The line is not run, and stays open for its arguments.
        stage.send(0, text_input("!"));
        assert_eq!(stage.models[0].status(), "M-x focus-next!");
        assert_eq!(stage.text(), text);
    }

    #[test]
    fn completion_panel_opens_cycles_and_accepts() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));
        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "hello help he".to_owned(),
            }))
            .unwrap();
        recv_render(&client);

        // C-n with no session triggers: the panel update precedes the
        // render, rows are the "he"-prefixed words, browsing not started.
        client.send(ctrl_key('n')).unwrap();
        let (panels, _) = recv_render_collecting_panels(&client);
        let panel = match panels.as_slice() {
            [ServerNotification::PanelUpdate(panel)] => panel,
            other => panic!("expected one PanelUpdate, got {other:?}"),
        };
        assert_eq!(panel_row_text(panel), ["hello", "help"]);
        assert_eq!(panel.selected, None);
        assert_eq!(
            panel.anchor,
            iota_protocol::PanelAnchor::Text { line: 0, col: 11 }
        );

        // C-n with the session open selects; the refreshed panel renders the
        // selection into its rows and reports it.
        client.send(ctrl_key('n')).unwrap();
        let (panels, _) = recv_render_collecting_panels(&client);
        match panels.as_slice() {
            [ServerNotification::PanelUpdate(panel)] => {
                assert_eq!(panel.selected, Some(0));
                // Filled in the style its text is painted in, so the row reads
                // as one bar; the others keep the panel's own background.
                let style = panel.rows[0].spans[0].style;
                assert_eq!(panel.rows[0].hints, [LineHint::Fill(style)]);
                assert_eq!(panel.rows[1].hints, []);
            }
            other => panic!("expected one PanelUpdate, got {other:?}"),
        }

        // Accepting replaces the prefix with the selected row, closes the
        // panel, and the render carrying the new text follows it.
        client.send(cr_key()).unwrap();
        let (panels, render) = recv_render_collecting_panels(&client);
        assert!(
            matches!(panels.as_slice(), [ServerNotification::PanelClose { .. }]),
            "accept closes the panel, got {panels:?}"
        );
        let (_, text, _) = render_parts(&render).unwrap();
        assert!(text.contains("hello help hello"), "got {text:?}");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// What a client was told of the gallery's window, styles by value: ids
    /// are the sender's own.
    #[derive(Debug, PartialEq)]
    struct Shown {
        name: Option<String>,
        hints: Vec<ViewHint>,
        lines: Vec<(u64, ShownRow)>,
        cursors: Vec<iota_protocol::CursorMarker>,
        panel: Option<(iota_protocol::PanelAnchor, Vec<ShownRow>, Option<u32>)>,
    }

    /// A line's or a panel row's text by style, and its hints.
    type ShownRow = (Vec<(String, Style)>, Vec<ShownHint>);

    #[derive(Debug, PartialEq)]
    enum ShownHint {
        Fill(Style),
        Sign(String, Style),
    }

    fn shown(client: &iota_client::Client) -> Shown {
        let (id, view) = client.primary_view().unwrap();
        let spans = |spans: &[iota_protocol::StyledSpan]| -> Vec<(String, Style)> {
            // The engine joins neighbors of one style.
            let mut runs: Vec<(String, Style)> = Vec::new();
            for span in spans {
                let style = client.style(span.style);
                match runs.last_mut() {
                    Some((text, last)) if *last == style => text.push_str(&span.text),
                    _ => runs.push((span.text.clone(), style)),
                }
            }
            runs
        };
        let hints = |hints: &[LineHint]| -> Vec<ShownHint> {
            let hint = |hint: &LineHint| match hint {
                LineHint::Fill(style) => ShownHint::Fill(client.style(*style)),
                LineHint::Sign(s) => ShownHint::Sign(s.text.clone(), client.style(s.style)),
            };
            hints.iter().map(hint).collect()
        };
        Shown {
            name: view.name.clone(),
            hints: view.hints.clone(),
            lines: view
                .lines
                .iter()
                .map(|(line, text)| {
                    let on_line = view.line_hints.get(line).map_or(&[][..], Vec::as_slice);
                    (*line, (spans(text), hints(on_line)))
                })
                .collect(),
            cursors: view.cursors.clone(),
            panel: client.panel(id).map(|panel| {
                let row = |row: &iota_protocol::PanelRow| (spans(&row.spans), hints(&row.hints));
                (
                    panel.anchor,
                    panel.rows.iter().map(row).collect(),
                    panel.selected,
                )
            }),
        }
    }

    /// The clients are tested on the gallery's messages and looked at on the
    /// gallery itself; this is what makes those one thing.
    #[test]
    fn the_gallery_sends_what_the_clients_are_tested_on() {
        let sent = gallery_shows("gallery", iota_client::gallery::messages());
        assert!(sent.panel.is_some());
        gallery_shows("gallery-grid", iota_client::gallery::grid_messages());
    }

    /// Run `command` of the display gallery and return what it shows, which is
    /// what `messages` say.
    fn gallery_shows(command: &str, messages: Vec<ServerNotification>) -> Shown {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            let root = camino::Utf8Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
            assert!(
                srv.load_user_config(&root.join("examples/display_gallery"))
                    .unwrap()
            );
            srv.run(server)
        });
        let mut running = iota_client::Client::connect(client, "test").unwrap();
        let (columns, rows) = iota_client::gallery::SIZE;
        running.resize(columns, rows).unwrap();
        running.execute_command(command, vec![]).unwrap();
        // One render answers each, and the command's brings all it shows.
        running.tick().unwrap();
        running.tick().unwrap();
        let sent = shown(&running);
        assert_eq!(running.message(), "");
        running.goodbye().unwrap();
        handle.join().unwrap().unwrap();

        let (client, server) = in_process();
        let hello = iota_protocol::HelloResult {
            server_name: "gallery".to_owned(),
            version: PROTOCOL_VERSION,
        };
        server
            .send(FromServer::Response {
                id: RequestId(0),
                result: Ok(ServerResponse::Hello(hello)),
            })
            .unwrap();
        for message in messages {
            server.send(FromServer::Notification(message)).unwrap();
        }
        let mut fixture = iota_client::Client::connect(client, "test").unwrap();
        fixture.drain().unwrap();
        let expected = shown(&fixture);
        for (sent, expected) in sent.lines.iter().zip(&expected.lines) {
            assert_eq!(sent, expected);
        }
        assert_eq!(sent.panel, expected.panel);
        assert_eq!(sent, expected);
        sent
    }

    #[test]
    fn cr_without_selection_falls_through_to_newline() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));
        hello(&client);

        client
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "hello help he".to_owned(),
            }))
            .unwrap();
        recv_render(&client);

        client.send(ctrl_key('n')).unwrap();
        let (panels, _) = recv_render_collecting_panels(&client);
        assert!(matches!(
            panels.as_slice(),
            [ServerNotification::PanelUpdate(_)]
        ));

        // No row selected: `<cr>` is still a newline. The caret leaves
        // the anchor line, so the session dies and its panel closes.
        client.send(cr_key()).unwrap();
        let (panels, render) = recv_render_collecting_panels(&client);
        assert!(
            matches!(panels.as_slice(), [ServerNotification::PanelClose { .. }]),
            "the newline killed the session, got {panels:?}"
        );
        let (_, _, column) = render_parts(&render).unwrap();
        assert_eq!(column, 0, "the caret moved to the new line");

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn panels_reach_a_3_0_client() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        client
            .send(FromClient::Request {
                id: RequestId(0),
                request: ClientRequest::Hello {
                    client_name: "test".to_owned(),
                    version: ProtocolVersion::new(3, 0),
                },
            })
            .unwrap();
        for _ in 0..5 {
            client.recv().unwrap();
        }

        client.send(text_input("hello help he")).unwrap();
        recv_render(&client);

        let mut serials = Vec::new();
        for _ in 0..2 {
            client.send(ctrl_key('n')).unwrap();
            let (panels, _) = recv_render_collecting_panels(&client);
            match panels.as_slice() {
                [ServerNotification::PanelUpdate(panel)] => {
                    assert_eq!(panel_row_text(panel), ["hello", "help"]);
                    serials.push(panel.serial);
                }
                other => panic!("expected one PanelUpdate, got {other:?}"),
            }
        }
        assert!(
            serials[0] < serials[1],
            "a changed panel has its own serial, got {serials:?}"
        );

        client.send(cr_key()).unwrap();
        let (panels, _) = recv_render_collecting_panels(&client);
        assert!(
            matches!(panels.as_slice(), [ServerNotification::PanelClose { .. }]),
            "got {panels:?}"
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn panels_stay_with_their_view() {
        // Panels follow attribution: A's session paints only where A's view
        // renders. B holds its own view onto the shared scratch buffer, sees
        // A's edits as renders, and must never see A's panel.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });
        hello(&client_a);
        hello(&client_b);

        client_a
            .send(FromClient::Notification(ClientNotification::TextInput {
                text: "hello help he".to_owned(),
            }))
            .unwrap();
        recv_render(&client_a);
        client_a.send(ctrl_key('n')).unwrap();
        let (panels, _) = recv_render_collecting_panels(&client_a);
        assert!(matches!(
            panels.as_slice(),
            [ServerNotification::PanelUpdate(_)]
        ));

        // B's backlog has the broadcast renders of A's typing and no panel
        // arm.
        let backlog = drain_pending(&client_b);
        assert!(
            backlog.iter().any(|m| render_parts(m).is_some()),
            "B observed A's edits"
        );
        assert!(
            !backlog.iter().any(|m| matches!(
                m,
                FromServer::Notification(
                    ServerNotification::PanelUpdate(_) | ServerNotification::PanelClose { .. }
                )
            )),
            "B never sees A's panel"
        );

        drop(client_a);
        drop(client_b);
        handle.join().unwrap().unwrap();
    }

    // ── Changes without an edit (docs/display.org) ───────────────────────

    /// Three clients on one buffer: the acting one shows it in two windows,
    /// one has a window of its own, and one mirrors the acting window.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Onlooker {
        ActingWindow,
        SecondWindow,
        OtherClient,
        Mirror,
    }

    const EVERY_WINDOW: [Onlooker; 4] = [
        Onlooker::ActingWindow,
        Onlooker::SecondWindow,
        Onlooker::OtherClient,
        Onlooker::Mirror,
    ];

    /// Run `body`, Lua that has `ctx` and the shared buffer as `buf`, as a
    /// command of the acting client, and return what the server then sent
    /// about `window`. The buffer reads `one`, `two`, `three`, and a `body`
    /// may yield. `before` runs first, unobserved.
    fn sent_about(window: Onlooker, before: &str, body: &str) -> Vec<ServerNotification> {
        let config = format!(
            r#"local function define(name, body)
                 iota.command.define(name, function(ctx)
                   body(ctx, ctx.view:buffer())
                   iota.status(name .. " done")
                 end)
               end
               define("before", function(ctx, buf) {before} end)
               define("act", function(ctx, buf) {body} end)
               define("settled", function() end)"#
        );
        let (transports, servers): (Vec<_>, Vec<_>) = (0..3).map(|_| in_process()).unzip();
        let handle = std::thread::spawn(move || {
            let server = Server::new().unwrap();
            server.load_config(&config).unwrap();
            server.serve(None, servers)
        });
        let [acting, other, mirroring] = &transports[..] else {
            panic!("three clients");
        };
        // Everything the segments of a command sent has arrived everywhere
        // once the acting client hears from a command after it.
        let run = |command: &str| {
            let mut sent = Vec::new();
            for command in [command, "settled"] {
                acting.send(execute(command)).unwrap();
                let done = format!("{command} done");
                loop {
                    let FromServer::Notification(message) = acting.recv().unwrap() else {
                        continue;
                    };
                    let is_done = matches!(
                        &message,
                        ServerNotification::StatusUpdate { text } if *text == done
                    );
                    sent.push(message);
                    if is_done {
                        break;
                    }
                }
            }
            sent
        };

        hello(acting);
        resize(acting, 80, 24);
        acting.send(text_input("one\ntwo\nthree")).unwrap();
        let first = render_parts(&recv_render(acting)).unwrap().0;
        acting.send(execute("split")).unwrap();
        let second = recv_layout(acting).focused;
        acting.send(execute("focus-next")).unwrap();
        while recv_layout(acting).focused != first {}
        hello(other);
        hello(mirroring);
        mirror(mirroring);
        run("before");
        for client in [acting, other, mirroring] {
            drain_pending(client);
        }

        let to_acting = run("act");
        let (view, sent) = match window {
            Onlooker::ActingWindow => (first, to_acting),
            Onlooker::SecondWindow => (second, to_acting),
            Onlooker::OtherClient | Onlooker::Mirror => {
                let client = if window == Onlooker::Mirror {
                    mirroring
                } else {
                    other
                };
                let messages = drain_pending(client).into_iter();
                let messages = messages.filter_map(|message| match message {
                    FromServer::Notification(message) => Some(message),
                    _ => None,
                });
                // Each of these has one window.
                let messages: Vec<_> = messages.collect();
                let view = messages.iter().find_map(about).unwrap_or(first);
                (view, messages)
            }
        };
        drop(transports);
        handle.join().unwrap().unwrap();
        let mut sent = sent;
        sent.retain(|message| about(message) == Some(view));
        sent
    }

    /// The view a message draws or describes.
    fn about(message: &ServerNotification) -> Option<WireViewId> {
        match message {
            ServerNotification::ViewSnapshot(snapshot) => Some(snapshot.view),
            ServerNotification::ViewDelta(delta) => Some(delta.view),
            ServerNotification::ViewInfo(info) => Some(info.view),
            _ => None,
        }
    }

    /// The last content sent for `line`.
    fn last_sent(sent: &[ServerNotification], line: u64) -> Option<&LineUpdate> {
        sent.iter().rev().find_map(|message| {
            let lines = match message {
                ServerNotification::ViewSnapshot(snapshot) => &snapshot.lines,
                ServerNotification::ViewDelta(delta) => &delta.lines,
                _ => return None,
            };
            lines.iter().find(|update| update.line == line)
        })
    }

    const DECORATE: &str = r#"buf:set_decorations("test", {
        { line = 1, fill = "diff.added" },
        { line = 1, sign = { "+", "diff.added" } },
        { from = 4, to = 6, group = "keyword" },
    })"#;

    fn assert_decorated(window: Onlooker, sent: &[ServerNotification]) {
        let line = last_sent(sent, 1).unwrap_or_else(|| panic!("{window:?} saw nothing: {sent:?}"));
        assert!(
            matches!(
                &line.hints[..],
                [LineHint::Fill(fill), LineHint::Sign(sign)]
                    if fill.0 > 0 && sign.text == "+" && sign.style == *fill
            ),
            "{window:?}: {line:?}"
        );
        let runs: Vec<(&str, bool)> = line
            .spans
            .iter()
            .map(|span| (span.text.as_str(), span.style.0 > 0))
            .collect();
        assert_eq!(runs, [("tw", true), ("o", false)], "{window:?}");
    }

    #[test]
    fn a_decoration_repaints_the_acting_window() {
        let window = Onlooker::ActingWindow;
        assert_decorated(window, &sent_about(window, "", DECORATE));
    }

    #[test]
    fn a_decoration_repaints_a_second_window() {
        let window = Onlooker::SecondWindow;
        assert_decorated(window, &sent_about(window, "", DECORATE));
    }

    #[test]
    fn a_decoration_repaints_another_clients_window() {
        let window = Onlooker::OtherClient;
        assert_decorated(window, &sent_about(window, "", DECORATE));
    }

    #[test]
    fn a_decoration_repaints_a_mirror() {
        let window = Onlooker::Mirror;
        assert_decorated(window, &sent_about(window, "", DECORATE));
    }

    #[test]
    fn a_decoration_repaints_from_a_resumed_command() {
        let resumed = format!("iota.async.sleep(1) {DECORATE}");
        for window in EVERY_WINDOW {
            assert_decorated(window, &sent_about(window, "", &resumed));
        }
    }

    #[test]
    fn clearing_decorations_repaints_every_window() {
        for window in EVERY_WINDOW {
            let sent = sent_about(window, DECORATE, r#"buf:clear_decorations("test")"#);
            let line = last_sent(&sent, 1).unwrap();
            assert!(line.hints.is_empty(), "{window:?}: {line:?}");
            assert!(line.spans.iter().all(|span| span.style.0 == 0));
        }
    }

    #[test]
    fn clearing_nothing_sends_other_windows_nothing() {
        for window in [Onlooker::SecondWindow, Onlooker::OtherClient] {
            let sent = sent_about(window, DECORATE, r#"buf:clear_decorations("other")"#);
            assert_eq!(sent, [], "{window:?}");
        }
    }

    /// The path, the name and the hints last sent for a window.
    fn last_info(sent: &[ServerNotification]) -> Option<(Option<&str>, Option<&str>, &[ViewHint])> {
        sent.iter().rev().find_map(|message| match message {
            ServerNotification::ViewInfo(info) => {
                Some((info.path.as_deref(), info.name.as_deref(), &info.hints[..]))
            }
            _ => None,
        })
    }

    #[test]
    fn a_name_or_a_setting_sends_view_info() {
        let cases = [
            (r#"buf:set_name("notes")"#, (None, Some("notes"), &[][..])),
            (
                r#"buf:set_file_path("/tmp/notes.txt")"#,
                (Some("/tmp/notes.txt"), None, &[][..]),
            ),
            (
                r#"iota.settings.set("display.line_numbers", false, { buffer = buf })"#,
                (None, None, &[ViewHint::NoLineNumbers][..]),
            ),
        ];
        for (act, expected) in cases {
            for window in EVERY_WINDOW {
                let sent = sent_about(window, "", act);
                assert_eq!(last_info(&sent), Some(expected), "{window:?}: {act}");
                let resumed = format!("iota.async.sleep(1) {act}");
                let sent = sent_about(window, "", &resumed);
                assert_eq!(last_info(&sent), Some(expected), "{window:?}: {resumed}");
            }
        }
    }

    #[test]
    fn taking_a_name_or_a_setting_back_sends_view_info() {
        let given = r#"buf:set_name("notes")
            iota.settings.set("display.line_numbers", false, { buffer = buf })"#;
        let taken = r#"buf:set_name(nil)
            iota.settings.set("display.line_numbers", nil, { buffer = buf })"#;
        for window in EVERY_WINDOW {
            let sent = sent_about(window, given, taken);
            assert_eq!(last_info(&sent), Some((None, None, &[][..])), "{window:?}");
        }
    }

    #[test]
    fn setting_the_same_value_sends_other_windows_nothing() {
        let same = r#"buf:set_name("notes")
            buf:set_file_path("/tmp/notes.txt")
            iota.settings.set("display.line_numbers", false, { buffer = buf })
            iota.settings.set("display.wrap", true, { buffer = buf })"#;
        for window in [Onlooker::SecondWindow, Onlooker::OtherClient] {
            assert_eq!(sent_about(window, same, same), [], "{window:?}");
        }
        for window in [Onlooker::ActingWindow, Onlooker::Mirror] {
            let sent = sent_about(window, same, same);
            assert_eq!(last_info(&sent), None, "{window:?}: {sent:?}");
        }
    }

    // ── The measure_render_observers harness ───────────────────────────────

    /// Classify one render message into the observer accounting: bytes and a
    /// count, bucketed by whether it is a full `ViewSnapshot` or a
    /// damaged-line `ViewDelta`. Anything else (a status line, a panel) is
    /// not a render and is ignored. `recv_render` never hands one back.
    fn tally_render(
        msg: &FromServer,
        snap_bytes: &mut u64,
        snap_n: &mut u64,
        delta_bytes: &mut u64,
        delta_n: &mut u64,
    ) {
        let len = iota_protocol::encode(msg).unwrap().len() as u64;
        match msg {
            FromServer::Notification(ServerNotification::ViewSnapshot(_)) => {
                *snap_n += 1;
                *snap_bytes += len;
            }
            FromServer::Notification(ServerNotification::ViewDelta(_)) => {
                *delta_n += 1;
                *delta_bytes += len;
            }
            _ => {}
        }
    }

    /// How the cost of one keystroke's own render (`render_acting`) plus the
    /// observer resync loop (`broadcast_to_observers`) scales with the number
    /// of other views on the buffer that are watching. Each observer is a
    /// separate connection (`Server::serve` opens every `Hello` its own view
    /// onto the shared buffer) rather than a same-session split, so each takes
    /// the version-mismatch path: its damage was already drained by the acting
    /// render, so it re-syncs with a full `ViewSnapshot` rather than a
    /// `ViewDelta`. Timing spans the in-process channel round trip (send the
    /// keystroke, receive every session's render); that channel is a
    /// microsecond-class addition next to the render costs under measurement.
    /// The tally (bytes and message kind) is taken after the timed region:
    /// this transport is in-process, so no protocol encoding happens on it; a
    /// socket transport would add a per-observer encode this number omits. Run:
    /// `cargo test -p iota-server --release measure_render_observers -- --ignored --nocapture`
    #[test]
    #[ignore]
    #[allow(clippy::print_stdout)]
    fn measure_render_observers() {
        let unit = "fn frobnicate(registry: &mut Registry, plan: &DamagePlan) -> Result<Vec<Span>, Error> {\n    registry.apply(plan)\n}\n";
        let mut text = String::new();
        while text.len() < 200 * 1024 {
            text.push_str(unit);
        }

        println!(
            "{:>9}  {:>15}  {:>14}  {:>10}  {:>14}  {:>10}  {:>15}",
            "observers",
            "keystroke p50us",
            "snap B/key",
            "snap n/key",
            "delta B/key",
            "delta n/key",
            "total B/key"
        );

        for &observers in &[0usize, 1, 7] {
            let (client_a, server_a) = in_process();
            let mut initial = vec![server_a];
            let mut obs_clients = Vec::new();
            for _ in 0..observers {
                let (c, s) = in_process();
                initial.push(s);
                obs_clients.push(c);
            }
            let handle = std::thread::spawn(move || Server::new().unwrap().serve(None, initial));

            hello(&client_a);
            for c in &obs_clients {
                hello(c);
            }

            // One load sends the ~200 KiB buffer to every session already
            // watching.
            client_a.send(text_input(&text)).unwrap();
            recv_render(&client_a);
            for c in &obs_clients {
                recv_render(c);
            }

            let runs = 30usize;
            let mut times_us = Vec::with_capacity(runs);
            let (mut snap_bytes, mut snap_n, mut delta_bytes, mut delta_n) =
                (0u64, 0u64, 0u64, 0u64);
            for i in 0..runs {
                let ch = char::from(b'a' + (i % 26) as u8);
                let t = Instant::now();
                client_a.send(text_input(&ch.to_string())).unwrap();
                let acting = recv_render(&client_a);
                let observed: Vec<FromServer> = obs_clients.iter().map(recv_render).collect();
                times_us.push(t.elapsed().as_micros());

                tally_render(
                    &acting,
                    &mut snap_bytes,
                    &mut snap_n,
                    &mut delta_bytes,
                    &mut delta_n,
                );
                for msg in &observed {
                    tally_render(
                        msg,
                        &mut snap_bytes,
                        &mut snap_n,
                        &mut delta_bytes,
                        &mut delta_n,
                    );
                }
            }
            times_us.sort_unstable();
            println!(
                "{observers:>9}  {:>15}  {:>14}  {:>10}  {:>14}  {:>10}  {:>15}",
                times_us[times_us.len() / 2],
                snap_bytes / runs as u64,
                snap_n / runs as u64,
                delta_bytes / runs as u64,
                delta_n / runs as u64,
                (snap_bytes + delta_bytes) / runs as u64,
            );

            drop(client_a);
            for c in obs_clients {
                drop(c);
            }
            handle.join().unwrap().unwrap();
        }
    }

    /// Highlighting's worst inputs, timed on the main thread: one-line JSON
    /// (every span on one line), an unclosed quote or bracket (error recovery
    /// over the rest of the buffer), and ten thousand search matches on one
    /// line. `key` is the edit plus its render and wire encoding, `later` the
    /// slowest render that installed a background parse, `settled` the time
    /// from the key until the tree matched the text. docs/treesitter.org
    /// tabulates `key` and `settled`. Run:
    /// `cargo test -p iota-server --release measure_highlight_worst -- --ignored --nocapture`
    #[test]
    #[ignore]
    #[allow(clippy::print_stdout)]
    fn measure_highlight_worst() {
        struct Screen {
            srv: Server,
            buffer: BufferId,
            view: CoreViewId,
            places: HashMap<WireViewId, WindowPlace>,
            last: Option<render::RenderState>,
            idle_tasks: usize,
            opened: Instant,
        }

        impl Screen {
            fn new(text: &str, language: Option<&str>) -> Self {
                let srv = Server::new().unwrap();
                let idle_tasks = srv._background.metrics().num_alive_tasks();
                let lua = srv.runtime.lua();
                lua.globals().set("text", text).unwrap();
                srv.load_config("buf = iota.create_buffer(text)").unwrap();
                let (buffer, view) = {
                    let mut editor = lua.app_data_mut::<Editor>().unwrap();
                    let created =
                        |id: &BufferId| editor.buffer(*id).unwrap().len_bytes() == text.len();
                    let buffer = editor.buffer_ids().find(created).unwrap();
                    let view = editor.open_view(buffer).unwrap();
                    (buffer, view)
                };
                lua.globals().set("lang", language).unwrap();
                let opened = Instant::now();
                srv.load_config("buf:set_language(lang)").unwrap();
                Self {
                    srv,
                    buffer,
                    view,
                    places: HashMap::new(),
                    last: None,
                    idle_tasks,
                    opened,
                }
            }

            fn draw(&mut self) {
                let lua = self.srv.runtime.lua();
                let last = self.last.take();
                let wire = iota_protocol::ViewId(1);
                let mut editor = lua.app_data_mut::<Editor>().unwrap();
                let place = place_of(&mut self.places, &mut editor, wire, self.view).unwrap();
                drop(editor);
                let (message, state) =
                    render::render(lua, self.view, wire, last, place, 50).unwrap();
                self.last = Some(state);
                let message = match message {
                    render::Render::Snapshot(snap) => ServerNotification::ViewSnapshot(snap),
                    render::Render::Delta(delta) => ServerNotification::ViewDelta(delta),
                };
                iota_protocol::encode(&FromServer::Notification(message)).unwrap();
            }

            /// Run the background parses to completion and return the slowest
            /// main-thread step.
            fn settle(&mut self) -> Duration {
                let mut slowest = Duration::ZERO;
                loop {
                    let busy = self.srv._background.metrics().num_alive_tasks() > self.idle_tasks;
                    let started = Instant::now();
                    let installed = syntax_jobs::install_ready(self.srv.runtime.lua());
                    if installed.contains(&self.buffer) {
                        self.draw();
                        slowest = slowest.max(started.elapsed());
                    } else if !busy {
                        return slowest;
                    } else {
                        std::thread::yield_now();
                    }
                }
            }

            fn key(&mut self, lua: &str) -> (Duration, Duration, Duration) {
                let started = Instant::now();
                self.srv.load_config(lua).unwrap();
                self.draw();
                let key = started.elapsed();
                let later = self.settle();
                (key, later, started.elapsed())
            }
        }

        let ms = |d: Duration| format!("{:.2}", d.as_secs_f64() * 1e3);
        println!("{:<34} {:>9} {:>9} {:>9}", "ms", "key", "later", "settled");
        let row = |label: &str, (key, later, settled): (Duration, Duration, Duration)| {
            println!(
                "{label:<34} {:>9} {:>9} {:>9}",
                ms(key),
                ms(later),
                ms(settled)
            );
        };

        let only = std::env::var("ONLY").unwrap_or_default();
        for kib in [48usize, 100, 400, 1024] {
            if !"json".contains(&only) {
                break;
            }
            let mut json = String::from("[");
            while json.len() < kib * 1024 {
                json.push_str(r#"{"id":12345,"name":"widget","tags":["a","b"],"ok":true},"#);
            }
            json.push_str("0]");
            let mut screen = Screen::new(&json, Some("json"));
            screen.draw();
            let key = screen.opened.elapsed();
            let later = screen.settle();
            row(
                &format!("json {kib} KiB, open"),
                (key, later, screen.opened.elapsed()),
            );
            screen.key(r#"buf:insert(8, "1")"#);
            row(
                &format!("json {kib} KiB, a digit"),
                screen.key(r#"buf:insert(8, "1")"#),
            );
        }

        let vim = include_str!("../../runtime/vim/init.lua").to_owned();
        let mut table = String::from("return {\n");
        while table.len() < 300 * 1024 {
            table.push_str("  { name = \"widget\", size = 12, tags = { \"a\", 'b' } },\n");
        }
        table.push_str("}\n");
        let quarters: &[usize] = &[1, 3, 5, 7];
        for (label, text, eighths) in [
            ("vim/init.lua", &vim, quarters),
            ("lua table 300 KiB", &table, &[2]),
        ] {
            if !"lua".contains(&only) {
                break;
            }
            for typed in ["x", "\"", "("] {
                let mut slowest = [(Duration::ZERO, Duration::ZERO, Duration::ZERO); 3];
                for eighth in eighths {
                    let mut screen = Screen::new(text, Some("lua"));
                    screen.draw();
                    screen.settle();
                    let line = text[..text.len() * eighth / 8].rfind('\n').unwrap() + 1;
                    let keys = [
                        format!("buf:insert({line}, {typed:?})"),
                        format!("buf:insert({}, 'a')", line + 1),
                        format!("buf:delete({line}, {})", line + 2),
                    ];
                    for (slowest, key) in slowest.iter_mut().zip(&keys) {
                        let took = screen.key(key);
                        slowest.0 = slowest.0.max(took.0);
                        slowest.1 = slowest.1.max(took.1);
                        slowest.2 = slowest.2.max(took.2);
                    }
                }
                for (what, slowest) in ["typed", "then a", "both deleted"].iter().zip(slowest) {
                    row(&format!("{label}, {typed} {what}"), slowest);
                }
            }
        }

        if "matches".contains(&only) {
            let mut screen = Screen::new(&"ab ".repeat(10_000), None);
            screen.draw();
            {
                let lua = screen.srv.runtime.lua();
                let mut editor = lua.app_data_mut::<Editor>().unwrap();
                let version = editor.buffer(screen.buffer).unwrap().version();
                let spans = (0..10_000).map(|i| (i * 3..i * 3 + 2, 1u32)).collect();
                let overlay = iota_core::view::Overlay { version, spans };
                let view = editor.view_mut(screen.view).unwrap();
                view.set_overlay("search", overlay);
            }
            let started = Instant::now();
            screen.draw();
            let key = started.elapsed();
            row("10000 matches on one line", (key, Duration::ZERO, key));
        }
    }

    /// `line_update` (render.rs) sends a damaged line's whole text with no
    /// column clipping, so a single logical line materializes and
    /// re-serializes in full on every keystroke that damages it, however long
    /// the line is. One client, no observers, so the round trip measured is
    /// `render_acting` alone, with no observer resync or save-path encode
    /// (command.rs) mixed in. KNOWN-ISSUES.org has the numbers.
    /// Run: `cargo test -p iota-server --release measure_long_line -- --ignored --nocapture`
    #[test]
    #[ignore]
    #[allow(clippy::print_stdout)]
    fn measure_long_line() {
        /// `bytes` of filler, either one logical line (`wrap: None`) or
        /// wrapped to `wrap` columns with newlines.
        fn filled(bytes: usize, wrap: Option<usize>) -> String {
            let unit = "the quick brown fox jumps over the lazy dog and then trots home ";
            let mut out = String::with_capacity(bytes);
            let mut col = 0usize;
            'fill: loop {
                for ch in unit.chars() {
                    if out.len() >= bytes {
                        break 'fill;
                    }
                    out.push(ch);
                    col += 1;
                    if let Some(w) = wrap
                        && col >= w
                    {
                        out.push('\n');
                        col = 0;
                    }
                }
            }
            out
        }

        println!(
            "{:>15}  {:>10}  {:>15}",
            "shape", "bytes", "keystroke p50us"
        );

        for &(label, bytes, wrap) in &[
            ("64KiB one-line", 64 * 1024, None),
            ("64KiB wrapped", 64 * 1024, Some(80usize)),
            ("1MiB one-line", 1024 * 1024, None),
            ("1MiB wrapped", 1024 * 1024, Some(80usize)),
        ] {
            let text = filled(bytes, wrap);
            let (client, server) = in_process();
            let handle =
                std::thread::spawn(move || Server::new().unwrap().serve(None, vec![server]));

            hello(&client);
            client.send(text_input(&text)).unwrap();
            recv_render(&client);

            let runs = 20usize;
            let mut times_us = Vec::with_capacity(runs);
            for i in 0..runs {
                let ch = char::from(b'a' + (i % 26) as u8);
                let t = Instant::now();
                client.send(text_input(&ch.to_string())).unwrap();
                recv_render(&client);
                times_us.push(t.elapsed().as_micros());
            }
            times_us.sort_unstable();
            println!(
                "{label:>15}  {:>10}  {:>15}",
                text.len(),
                times_us[times_us.len() / 2],
            );

            drop(client);
            handle.join().unwrap().unwrap();
        }
    }

    // ── Session lifecycle seams (docs/workspaces_sessions.org) ───────────

    /// Install a `record(text)` global in `srv`'s Lua that sends each call down
    /// `tx`, so a test reads what its handlers saw once the server thread has
    /// finished. The assertions judge order by position in that record, never
    /// by recv sequence.
    fn install_recorder(srv: &Server, tx: crossbeam_channel::Sender<String>) {
        let lua = srv.runtime.lua();
        let record = lua
            .create_function(move |_, text: String| {
                let _ = tx.send(text);
                Ok(())
            })
            .unwrap();
        lua.globals().set("record", record).unwrap();
    }

    /// The index of the first record equal to or starting with `prefix`.
    fn position_of(log: &[String], prefix: &str) -> usize {
        log.iter()
            .position(|entry| entry.starts_with(prefix))
            .unwrap_or_else(|| panic!("no record starting with {prefix:?} in {log:?}"))
    }

    /// A `Goodbye` — which never runs a Lua command — still fires
    /// `client-detach` naming the departing client, and fires it while that
    /// client's views are still visible to the handler: the hook precedes the
    /// `view-closed` its teardown produces. Client B's own view is the one that
    /// closes; A's is the session primary and survives.
    #[test]
    fn goodbye_fires_client_detach_before_the_views_close() {
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let (tx, log) = crossbeam_channel::unbounded::<String>();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            install_recorder(&srv, tx);
            srv.load_config(
                r#"
                    iota.command.define("remember", function(ctx)
                      seen = ctx.view
                      record("client " .. ctx.client)
                    end)
                    iota.hook.add("client-detach", function(ev)
                      local alive = pcall(function() return seen:buffer() end)
                      record("detach " .. ev.client .. " alive=" .. tostring(alive))
                    end)
                    iota.hook.add("view-closed", function() record("closed") end)
                "#,
            )
            .unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);
        client_b.send(execute("remember")).unwrap();
        recv_render(&client_b);

        client_b
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        assert!(recv_until_shutdown(&client_b));
        client_a
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();

        let log: Vec<String> = log.try_iter().collect();
        let client = &log[position_of(&log, "client ")]["client ".len()..];
        let detach = position_of(&log, &format!("detach {client} alive=true"));
        let closed = position_of(&log, "closed");
        assert!(
            detach < closed,
            "the hook fires before the view closes: {log:?}"
        );
    }

    /// A hangup closes the departing client's view with the position it held:
    /// `view-closed` carries `snapshot = { path, cursors }`, the cursor rows in
    /// the shape `view:cursors()` returns, read before the close freed them.
    #[test]
    fn view_closed_carries_a_snapshot_on_detach() {
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let (tx, log) = crossbeam_channel::unbounded::<String>();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            install_recorder(&srv, tx);
            srv.load_config(
                r#"
                    iota.command.define("prep", function(ctx)
                      ctx.view:insert("hello world")
                      ctx.buffer:set_file_path("/tmp/iota-snapshot.txt")
                      ctx.view:add_cursor(3)
                    end)
                    iota.hook.add("view-closed", function(ev)
                      local snapshot = ev.snapshot
                      if snapshot == nil then
                        record("closed without a snapshot")
                        return
                      end
                      local heads, primaries = {}, 0
                      for _, row in ipairs(snapshot.cursors) do
                        heads[#heads + 1] = row.head
                        if row.primary then primaries = primaries + 1 end
                      end
                      table.sort(heads)
                      record("closed path=" .. tostring(snapshot.path)
                        .. " heads=" .. table.concat(heads, ",")
                        .. " primaries=" .. primaries)
                    end)
                "#,
            )
            .unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);
        client_b.send(execute("prep")).unwrap();
        recv_render(&client_b);

        drop(client_b);
        client_a
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();

        let log: Vec<String> = log.try_iter().collect();
        assert_eq!(
            log,
            vec!["closed path=/tmp/iota-snapshot.txt heads=3,11 primaries=1".to_owned()],
        );
    }

    /// The visibility diff's close captures its snapshot too: a
    /// `close-window` after a split closes the split's view, and its
    /// `view-closed` carries the path and cursor it held.
    #[test]
    fn apply_layout_close_carries_a_snapshot() {
        let (client, server) = in_process();
        let (tx, log) = crossbeam_channel::unbounded::<String>();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            install_recorder(&srv, tx);
            srv.load_config(
                r#"
                    iota.command.define("bind", function(ctx)
                      ctx.buffer:set_file_path("/tmp/iota-layout.txt")
                    end)
                    iota.hook.add("view-closed", function(ev)
                      local snapshot = ev.snapshot
                      record("closed path=" .. tostring(snapshot and snapshot.path)
                        .. " cursors=" .. tostring(snapshot and #snapshot.cursors))
                    end)
                "#,
            )
            .unwrap();
            srv.run(server)
        });

        hello(&client);
        resize(&client, 80, 24);
        client.send(text_input("hello")).unwrap();
        recv_render(&client);
        client.send(execute("bind")).unwrap();
        recv_render(&client);

        client.send(execute("split")).unwrap();
        recv_layout(&client);
        recv_render(&client);
        recv_render(&client);

        client.send(execute("close-window")).unwrap();
        recv_layout(&client);
        recv_render(&client);

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();

        let log: Vec<String> = log.try_iter().collect();
        assert_eq!(
            log,
            vec!["closed path=/tmp/iota-layout.txt cursors=1".to_owned()],
        );
    }

    /// `buffer:views()` lists every live view on the buffer, whichever client
    /// owns it, and forgets a view once its client leaves.
    #[test]
    fn buffer_views_lists_every_view_on_the_buffer() {
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let (tx, log) = crossbeam_channel::unbounded::<String>();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            install_recorder(&srv, tx);
            srv.load_config(
                r#"
                    iota.command.define("count", function(ctx)
                      local mine = false
                      local views = ctx.buffer:views()
                      for _, view in ipairs(views) do
                        if view:id() == ctx.view:id() then mine = true end
                      end
                      record("views n=" .. #views .. " mine=" .. tostring(mine))
                    end)
                "#,
            )
            .unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);
        client_a.send(execute("count")).unwrap();
        recv_render(&client_a);

        // B's Shutdown is sent while handling its Goodbye, so A's next command
        // is dequeued after B's teardown has finished.
        client_b
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        assert!(recv_until_shutdown(&client_b));
        client_a.send(execute("count")).unwrap();
        recv_render(&client_a);

        client_a
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();

        let log: Vec<String> = log.try_iter().collect();
        assert_eq!(
            log,
            vec![
                "views n=2 mine=true".to_owned(),
                "views n=1 mine=true".to_owned()
            ],
        );
    }

    /// A `client-detach` handler may park on a file write: the ownerless
    /// segment spawns the job and registers it in flight, so the non-persistent
    /// exit that follows the last client's departure still waits for it
    /// and the file is on disk once the server has returned.
    #[test]
    fn a_client_detach_write_lands_before_the_server_exits() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/state/sessions/detached.txt", dir.path().display());
        let (client, server) = in_process();
        let handle = std::thread::spawn({
            let path = path.clone();
            move || {
                let srv = Server::new().unwrap();
                // A long-bracket literal: a Windows path's `\` is no escape
                // there.
                srv.load_config(&format!(
                    r#"
                        iota.hook.add("client-detach", function(ev)
                          iota.fs.write([==[{path}]==], "detached " .. ev.client)
                        end)
                    "#
                ))
                .unwrap();
                srv.run(server)
            }
        });

        hello(&client);
        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();

        let written = fs_err::read_to_string(&path).unwrap();
        assert!(
            written.starts_with("detached "),
            "unexpected contents: {written:?}"
        );
    }

    /// Leaving tells the language servers, rather than only killing them.
    /// The stand-in records what it is sent and never answers, so it is still
    /// starting, and is told only to exit.
    #[cfg(unix)]
    #[test]
    fn language_servers_are_told_when_the_server_exits() {
        let dir = tempfile::tempdir().unwrap();
        let dir = camino::Utf8Path::from_path(dir.path()).unwrap();
        let source = dir.join("main.rs");
        fs_err::write(&source, "fn main() {}\n").unwrap();
        let (client, server) = in_process();
        let config = format!(
            r#"iota.lsp.register({{
                name = "recorder", cmd = "sh", args = {{ "-c", "cat > {dir}/received" }},
                languages = {{ "rust" }},
            }})"#
        );
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(&config).unwrap();
            srv.run(server)
        });
        hello(&client);
        client
            .send(execute_with("edit", &[source.as_str()]))
            .unwrap();
        recv_render_containing(&client, "fn main");
        client.send(execute("quit")).unwrap();
        assert!(recv_until_shutdown(&client));
        handle.join().unwrap().unwrap();

        let received = fs_err::read_to_string(dir.join("received")).unwrap();
        assert!(received.contains(r#""method":"initialize""#), "{received}");
        assert!(received.contains(r#""method":"exit""#), "{received}");
    }

    /// `iota.quit` runs `before-quit` first, in the quitting command's
    /// coroutine, and the departure's `client-detach` follows once the quit
    /// effect has been applied.
    #[test]
    fn quit_runs_before_quit_ahead_of_the_teardown() {
        let (client, server) = in_process();
        let (tx, log) = crossbeam_channel::unbounded::<String>();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            install_recorder(&srv, tx);
            srv.load_config(
                r#"
                    iota.hook.add("before-quit", function(ev)
                      record("before-quit " .. ev.kind .. " " .. tostring(ev.client))
                    end)
                    iota.hook.add("client-detach", function(ev) record("detach " .. tostring(ev.client)) end)
                "#,
            )
            .unwrap();
            srv.run(server)
        });

        hello(&client);
        client.send(execute("quit")).unwrap();
        assert!(recv_until_shutdown(&client));
        handle.join().unwrap().unwrap();

        let log: Vec<String> = log.try_iter().collect();
        // The quitting command's own client is in the payload (the `quit`
        // command passes its ctx), and the detach names the same one.
        let before = log
            .iter()
            .find(|line| line.starts_with("before-quit quit "));
        let detach = log.iter().find(|line| line.starts_with("detach "));
        assert!(before.is_some() && detach.is_some(), "{log:?}");
        let client_id = before.unwrap().trim_start_matches("before-quit quit ");
        assert_ne!(client_id, "nil", "{log:?}");
        assert_eq!(
            detach.unwrap().trim_start_matches("detach "),
            client_id,
            "{log:?}"
        );
        assert!(
            position_of(&log, before.unwrap()) < position_of(&log, detach.unwrap()),
            "{log:?}"
        );
    }

    /// When the server will exit with its last client, that client is asked
    /// before unsaved text that nothing journals is lost; this server has no
    /// state directory.
    #[test]
    fn the_last_client_is_asked_before_unsaved_text_is_lost() {
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));
        hello(&client);
        client.send(text_input("unsaved")).unwrap();
        recv_render_containing(&client, "unsaved");

        for answer in ["n", "y"] {
            client.send(execute("quit")).unwrap();
            let (id, request) = recv_request(&client);
            assert!(
                matches!(&request, ServerRequest::Prompt { message, .. }
                    if message.starts_with("1 unsaved buffer will be lost")),
                "{request:?}"
            );
            client
                .send(FromClient::Response {
                    id,
                    response: ClientResponse::Prompt {
                        answer: Some(answer.to_owned()),
                    },
                })
                .unwrap();
        }
        assert!(recv_until_shutdown(&client));
        handle.join().unwrap().unwrap();
    }

    /// The window's close button asks as `quit` does, unless
    /// `gui.confirm_close` is off.
    #[test]
    fn closing_the_window_asks_unless_the_setting_is_off() {
        for confirm in [true, false] {
            let (client, server) = in_process();
            let handle = std::thread::spawn(move || {
                let srv = Server::new().unwrap();
                if !confirm {
                    srv.load_config(r#"iota.settings.set("gui.confirm_close", false)"#)
                        .unwrap();
                }
                srv.run(server)
            });
            hello(&client);
            client.send(text_input("unsaved")).unwrap();
            recv_render_containing(&client, "unsaved");
            client.send(execute("client-close")).unwrap();
            if confirm {
                let (id, request) = recv_request(&client);
                assert!(
                    matches!(&request, ServerRequest::Prompt { message, .. }
                        if message.starts_with("1 unsaved buffer will be lost")),
                    "{request:?}"
                );
                client
                    .send(FromClient::Response {
                        id,
                        response: ClientResponse::Prompt {
                            answer: Some("y".to_owned()),
                        },
                    })
                    .unwrap();
            }
            loop {
                match client.recv().unwrap() {
                    FromServer::Notification(ServerNotification::Shutdown) => break,
                    FromServer::Request { request, .. } => panic!("asked {request:?}"),
                    _ => {}
                }
            }
            handle.join().unwrap().unwrap();
        }
    }

    /// A stop runs `before-quit`, asks nobody although unsaved text will be
    /// lost, and tells every client.
    #[test]
    fn a_stopper_runs_the_handlers_and_asks_nobody() {
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let srv = Server::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log").to_str().unwrap().to_owned();
        srv.load_config(&format!(
            r#"iota.hook.add("before-quit", function(ev)
                 iota.async.sleep(20)
                 iota.fs.write([==[{log}]==], ev.kind .. " " .. tostring(ev.client))
               end)"#
        ))
        .unwrap();
        let stopper = srv.stopper();
        let handle = std::thread::spawn(move || srv.serve(None, vec![server_a, server_b]));
        hello(&client_a);
        hello(&client_b);
        client_a.send(text_input("unsaved")).unwrap();
        recv_render_containing(&client_a, "unsaved");
        stopper.stop();
        for client in [&client_a, &client_b] {
            loop {
                match client.recv().unwrap() {
                    FromServer::Notification(ServerNotification::Shutdown) => break,
                    FromServer::Request { request, .. } => panic!("asked {request:?}"),
                    _ => {}
                }
            }
        }
        handle.join().unwrap().unwrap();
        assert_eq!(fs_err::read_to_string(&log).unwrap(), "shutdown nil");
    }

    /// A `before-quit` handler that never finishes delays a stop, and a later
    /// request does not extend the delay.
    #[test]
    fn a_stuck_handler_does_not_hold_up_a_stop_for_good() {
        let (client, server) = in_process();
        let srv = Server::new().unwrap();
        srv.load_config(r#"iota.hook.add("before-quit", function() iota.async.sleep(600000) end)"#)
            .unwrap();
        let stopper = srv.stopper();
        let handle = std::thread::spawn(move || srv.run(server));
        hello(&client);
        let began = Instant::now();
        stopper.stop();
        std::thread::park_timeout(STOP_GRACE / 2);
        stopper.stop();
        assert!(recv_until_shutdown(&client));
        let took = began.elapsed();
        assert!(took >= STOP_GRACE, "{took:?}");
        assert!(took < STOP_GRACE + STOP_GRACE / 2, "{took:?}");
        handle.join().unwrap().unwrap();
    }

    /// A daemon keeps its buffers when a client quits, so it asks nothing
    /// then; `shutdown` ends it and does ask.
    #[cfg(unix)]
    #[test]
    fn a_daemon_asks_at_shutdown_and_not_at_quit() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/run/s.sock", dir.path().display());
        let listener = iota_protocol::listen(&path).unwrap();
        let handle = std::thread::spawn(move || Server::new().unwrap().serve_socket(listener));
        let first = iota_protocol::connect(&path).unwrap();
        hello(&first);
        first.send(text_input("unsaved")).unwrap();
        recv_render_containing(&first, "unsaved");
        first.send(execute("quit")).unwrap();
        assert!(recv_until_shutdown(&first), "left without a question");
        drop(first);

        let second = iota_protocol::connect(&path).unwrap();
        hello(&second);
        second.send(execute("shutdown")).unwrap();
        let (_, request) = recv_request(&second);
        assert!(
            matches!(&request, ServerRequest::Prompt { message, .. }
                if message.contains("shut down anyway?")),
            "{request:?}"
        );
        second.send(execute("shutdown!")).unwrap();
        assert!(recv_until_shutdown(&second));
        handle.join().unwrap().unwrap();
    }

    // ── The file watcher and buffer-addressed reports ────────────────────

    /// A server whose session writes all fail, because a file sits where the
    /// `sessions` directory belongs. Failed automatic saves go to `tx`.
    fn unsaveable_server(
        dir: &camino::Utf8Path,
        idle: Duration,
        tx: crossbeam_channel::Sender<String>,
    ) -> Server {
        fs_err::create_dir_all(dir.join("state")).unwrap();
        fs_err::write(dir.join("state/sessions"), "in the way").unwrap();
        let srv = journaling_server(dir, idle, tx);
        srv.load_config(
            r#"local announce = iota.__announce
               iota.__announce = function(t) record("said " .. t); return announce(t) end"#,
        )
        .unwrap();
        srv
    }

    fn not_saved(message: &FromServer) -> bool {
        matches!(message, FromServer::Notification(ServerNotification::MessageArea { text })
            if text.starts_with("session: not saved"))
    }

    fn await_said(log: &crossbeam_channel::Receiver<String>) {
        while !log
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .starts_with("said session: not saved")
        {}
    }

    /// A temporary directory holding `a.txt`, and that file's path.
    fn one_file() -> (tempfile::TempDir, camino::Utf8PathBuf, String) {
        let temp = tempfile::tempdir().unwrap();
        let dir = camino::Utf8PathBuf::from_path_buf(temp.path().to_owned()).unwrap();
        let path = dir.join("a.txt").into_string();
        fs_err::write(&path, "one\n").unwrap();
        (temp, dir, path)
    }

    /// The timer's save has no owner, and its failure still reaches the client
    /// without further input. It stops the timer, but quitting tries again,
    /// which succeeds once the directory can be written.
    #[test]
    fn a_failed_timer_save_is_shown_and_quit_tries_again() {
        for repaired in [false, true] {
            let (_temp, dir, path) = one_file();
            let (client, server) = in_process();
            let (tx, _log) = crossbeam_channel::unbounded::<String>();
            let handle = std::thread::spawn({
                let dir = dir.clone();
                move || unsaveable_server(&dir, Duration::from_millis(50), tx).run(server)
            });
            hello(&client);
            client.send(execute_with("edit", &[&path])).unwrap();
            let rx = client.receiver_clone();
            assert!(wait_for(&rx, Duration::from_secs(5), &not_saved));
            if repaired {
                fs_err::remove_file(dir.join("state/sessions")).unwrap();
            }
            client.send(execute("quit")).unwrap();
            let mut said_again = false;
            while let Ok(m) = rx.recv_timeout(Duration::from_secs(5)) {
                said_again |= not_saved(&m);
                if matches!(m, FromServer::Notification(ServerNotification::Shutdown)) {
                    break;
                }
            }
            handle.join().unwrap().unwrap();
            assert_eq!(said_again, !repaired);
            assert_eq!(dir.join("state/sessions").is_dir(), repaired);
        }
    }

    /// The save made as a client leaves is reported to the clients that stay,
    /// or, when none is connected yet, to the next one to connect.
    #[test]
    fn a_failed_disconnect_save_is_shown_to_whoever_is_left_or_comes_next() {
        for connected in [true, false] {
            let (_temp, dir, path) = one_file();
            let (client_a, server_a) = in_process();
            let (client_b, server_b) = in_process();
            let (tx, log) = crossbeam_channel::unbounded::<String>();
            let handle = std::thread::spawn(move || {
                unsaveable_server(&dir, Duration::from_secs(600), tx)
                    .serve(None, vec![server_a, server_b])
            });
            hello(&client_a);
            if connected {
                hello(&client_b);
            }
            client_a.send(execute_with("edit", &[&path])).unwrap();
            recv_render_containing(&client_a, "one");
            client_a
                .send(FromClient::Notification(ClientNotification::Goodbye))
                .unwrap();
            await_said(&log);
            if !connected {
                hello(&client_b);
            }
            let rx = client_b.receiver_clone();
            let shown = wait_for(&rx, Duration::from_secs(5), &not_saved);
            client_b
                .send(FromClient::Notification(ClientNotification::Goodbye))
                .unwrap();
            handle.join().unwrap().unwrap();
            assert!(shown, "connected before the failure: {connected}");
        }
    }

    /// Whether a message satisfying `wanted` arrives on `rx` within
    /// `timeout`; what precedes it is consumed.
    fn wait_for(
        rx: &crossbeam_channel::Receiver<FromServer>,
        timeout: Duration,
        wanted: &dyn Fn(&FromServer) -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            match rx.recv_timeout(left) {
                Ok(message) if wanted(&message) => return true,
                Ok(_) => {}
                Err(_) => return false,
            }
        }
        false
    }

    /// Rewrite `path` with ever-longer text until `wanted` arrives on `rx`.
    /// A rewrite of the length the file had, inside one timestamp tick, would
    /// keep its identity, so each write differs from the last
    /// in length and none can be mistaken for it.
    fn rewrite_until(
        path: &str,
        rx: &crossbeam_channel::Receiver<FromServer>,
        wanted: &dyn Fn(&FromServer) -> bool,
    ) {
        for attempt in 1..=20 {
            fs_err::write(path, format!("{}\n", "two ".repeat(attempt))).unwrap();
            if wait_for(rx, Duration::from_millis(300), wanted) {
                return;
            }
        }
        panic!("no report of a change to {path}");
    }

    fn is_status(message: &FromServer, want: &str) -> bool {
        matches!(
            message,
            FromServer::Notification(ServerNotification::StatusUpdate { text }) if text == want
        )
    }

    fn is_message(message: &FromServer, want: &str) -> bool {
        matches!(
            message,
            FromServer::Notification(ServerNotification::MessageArea { text }) if text == want
        )
    }

    fn shows_text(message: &FromServer, needle: &str) -> bool {
        render_parts(message).is_some_and(|(_, text, _)| text.contains(needle))
    }

    /// `iota.status` and `iota.message` with `{ buffer = ctx.buffer }` reach
    /// every session with a window on that buffer — the acting client and a
    /// mirror alike — and no session showing another buffer.
    #[test]
    fn a_buffer_addressed_report_reaches_the_sessions_showing_the_buffer() {
        let dir = tempfile::tempdir().unwrap();
        let elsewhere = format!("{}/elsewhere.txt", dir.path().display());
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let (client_c, server_c) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"
                    iota.command.define("tell", function(ctx)
                      iota.status("told status", { buffer = ctx.buffer })
                      iota.message("told message", { buffer = ctx.buffer })
                    end)
                "#,
            )
            .unwrap();
            srv.serve(None, vec![server_a, server_b, server_c])
        });

        hello(&client_a);
        hello(&client_b);
        hello(&client_c);
        // Typing makes the shared scratch worth keeping, so C's `edit` opens
        // its file in a buffer of its own instead of loading it in place.
        client_a.send(text_input("x")).unwrap();
        recv_render(&client_a);
        client_c.send(execute_with("edit", &[&elsewhere])).unwrap();
        loop {
            if let FromServer::Notification(ServerNotification::ViewInfo(info)) =
                client_c.recv().unwrap()
                && info.path.as_deref() == Some(elsewhere.as_str())
            {
                break;
            }
        }

        client_a.send(execute("tell")).unwrap();
        let a = client_a.receiver_clone();
        let b = client_b.receiver_clone();
        for rx in [&a, &b] {
            let timeout = Duration::from_secs(5);
            assert!(wait_for(rx, timeout, &|m| is_status(m, "told status")));
            assert!(wait_for(rx, timeout, &|m| is_message(m, "told message")));
        }

        // C's own input is handled after A's command, so anything the command
        // sent C is already queued ahead of this render.
        client_c.send(text_input("z")).unwrap();
        let mut seen = Vec::new();
        loop {
            let message = client_c.recv().unwrap();
            let done = shows_text(&message, "z");
            seen.push(message);
            if done {
                break;
            }
        }
        assert!(
            !seen
                .iter()
                .any(|m| is_status(m, "told status") || is_message(m, "told message")),
            "a session showing another buffer was told: {seen:?}"
        );

        for client in [&client_a, &client_b, &client_c] {
            client
                .send(FromClient::Notification(ClientNotification::Goodbye))
                .unwrap();
        }
        handle.join().unwrap().unwrap();
    }

    /// A `file-changed` handler runs from the watcher's wake, in no client's
    /// segment. Its buffer-addressed message still reaches every session that
    /// shows the file.
    #[test]
    fn a_file_changed_handler_reports_to_every_session_showing_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/a.txt", dir.path().display());
        fs_err::write(&path, "one\n").unwrap();
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"
                    pcall(iota.hook.remove, "file-changed", "recovery.autoread")
                    iota.hook.add("file-changed", function(ev)
                      iota.message("handler saw " .. ev.kind, { buffer = ev.buffer })
                    end)
                "#,
            )
            .unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);
        client_a.send(execute_with("edit", &[&path])).unwrap();
        recv_render_containing(&client_a, "one");
        recv_render_containing(&client_b, "one");

        let a = client_a.receiver_clone();
        let b = client_b.receiver_clone();
        rewrite_until(&path, &a, &|m| is_message(m, "handler saw modified"));
        assert!(wait_for(&b, Duration::from_secs(5), &|m| is_message(
            m,
            "handler saw modified"
        )));

        for client in [&client_a, &client_b] {
            client
                .send(FromClient::Notification(ClientNotification::Goodbye))
                .unwrap();
        }
        handle.join().unwrap().unwrap();
    }

    /// The default policy end to end: a file rewritten outside the editor
    /// reloads in the buffer two clients share, and both are told and shown
    /// the new text.
    #[test]
    fn an_external_write_reloads_the_buffer_for_every_client_showing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/a.txt", dir.path().display());
        fs_err::write(&path, "one\n").unwrap();
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);
        client_a.send(execute_with("edit", &[&path])).unwrap();
        recv_render_containing(&client_a, "one");
        recv_render_containing(&client_b, "one");

        let a = client_a.receiver_clone();
        let b = client_b.receiver_clone();
        let reloaded = format!("reloaded {path} (changed on disk)");
        rewrite_until(&path, &a, &|m| is_status(m, &reloaded));
        let timeout = Duration::from_secs(5);
        assert!(wait_for(&a, timeout, &|m| shows_text(m, "two")));
        assert!(wait_for(&b, timeout, &|m| is_status(m, &reloaded)));
        assert!(wait_for(&b, timeout, &|m| shows_text(m, "two")));

        for client in [&client_a, &client_b] {
            client
                .send(FromClient::Notification(ClientNotification::Goodbye))
                .unwrap();
        }
        handle.join().unwrap().unwrap();
    }

    /// A `file-changed` handler that edits the buffer itself, in no client's
    /// segment, still reaches every session showing it: the ownerless tail
    /// after the watcher's drain broadcasts like a resumed segment does.
    #[test]
    fn a_file_changed_handlers_edit_renders_everywhere() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/a.txt", dir.path().display());
        fs_err::write(&path, "one\n").unwrap();
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"
                    pcall(iota.hook.remove, "file-changed", "recovery.autoread")
                    iota.hook.add("file-changed", function(ev)
                      ev.buffer:sync()
                      ev.buffer:insert(0, "EDITED ")
                    end)
                "#,
            )
            .unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);
        client_a.send(execute_with("edit", &[&path])).unwrap();
        recv_render_containing(&client_a, "one");
        recv_render_containing(&client_b, "one");

        let a = client_a.receiver_clone();
        let b = client_b.receiver_clone();
        rewrite_until(&path, &a, &|m| shows_text(m, "EDITED "));
        assert!(wait_for(&b, Duration::from_secs(5), &|m| shows_text(
            m, "EDITED "
        )));

        for client in [&client_a, &client_b] {
            client
                .send(FromClient::Notification(ClientNotification::Goodbye))
                .unwrap();
        }
        handle.join().unwrap().unwrap();
    }

    /// A `client-detach` handler that reports to a buffer the departing
    /// client shows sends to that client's dead transport too. The failed
    /// send must not start the same session's removal again (which would
    /// recurse until the stack overflows); the survivors are still told.
    #[test]
    fn a_detach_report_to_the_departing_clients_buffer_does_not_recurse() {
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            srv.load_config(
                r#"
                    iota.hook.add("client-detach", function()
                      iota.message("a client left", { buffer = iota.buffers()[1] })
                    end)
                "#,
            )
            .unwrap();
            srv.serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        hello(&client_b);
        drop(client_b);
        let a = client_a.receiver_clone();
        assert!(wait_for(&a, Duration::from_secs(5), &|m| is_message(
            m,
            "a client left"
        )));
        client_a.send(text_input("still here")).unwrap();
        recv_render_containing(&client_a, "still here");

        client_a
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// A save through the command path never fires `file-changed`, though the
    /// watcher does see its rename; a later outside write does.
    #[test]
    fn a_save_from_a_client_never_fires_file_changed() {
        let dir = tempfile::tempdir().unwrap();
        let path = format!("{}/a.txt", dir.path().display());
        fs_err::write(&path, "one\n").unwrap();
        let (client, server) = in_process();
        let (tx, log) = crossbeam_channel::unbounded::<String>();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            install_recorder(&srv, tx);
            srv.load_config(
                r#"
                    pcall(iota.hook.remove, "file-changed", "recovery.autoread")
                    iota.hook.add("file-changed", function(ev) record("file-changed " .. ev.kind) end)
                "#,
            )
            .unwrap();
            srv.run(server)
        });

        hello(&client);
        client.send(execute_with("edit", &[&path])).unwrap();
        recv_render_containing(&client, "one");
        client.send(text_input("typed ")).unwrap();
        recv_render_containing(&client, "typed one");
        client.send(execute("save")).unwrap();
        let rx = client.receiver_clone();
        assert!(wait_for(&rx, Duration::from_secs(5), &|m| matches!(
            m,
            FromServer::Notification(ServerNotification::StatusUpdate { text })
                if text.starts_with("wrote ")
        )));
        assert_eq!(fs_err::read_to_string(&path).unwrap(), "typed one\n");

        // Several debounces, with the save's events long since reported.
        assert!(
            log.recv_timeout(Duration::from_millis(500)).is_err(),
            "the save announced itself"
        );

        // The watch is alive: an outside write is seen.
        fs_err::write(&path, "outside write\n").unwrap();
        assert_eq!(
            log.recv_timeout(Duration::from_secs(5)).unwrap(),
            "file-changed modified"
        );

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    // ── The crash-recovery journal ───────────────────────────────────

    /// A server with a state directory under `dir`, its journal on `idle`,
    /// recording `journal-tick` as `tick`. Sends back the journal's instance.
    fn journaling_server(
        dir: &camino::Utf8Path,
        idle: Duration,
        tx: crossbeam_channel::Sender<String>,
    ) -> Server {
        let srv = Server::new().unwrap();
        srv.set_paths(None, Some(&dir.join("state"))).unwrap();
        journal::set_timing(srv.runtime.lua(), idle, Duration::from_secs(30));
        let _ = tx.send(journal::instance(srv.runtime.lua()).unwrap());
        install_recorder(&srv, tx);
        srv.load_config(r#"iota.hook.add("journal-tick", function() record("tick") end)"#)
            .unwrap();
        srv
    }

    /// This process's journals of the file at `path`, under `dir`'s state
    /// directory. A journal's name also includes the buffer, which the test
    /// cannot know, so they are found by the `<key>-<instance>-` prefix.
    fn journals_of(dir: &camino::Utf8Path, path: &str, instance: &str) -> Vec<camino::Utf8PathBuf> {
        let prefix = format!(
            "{:016x}-{instance}-",
            iota_lua::paths::fnv1a_64(path.as_bytes())
        );
        let journals = dir.join("state/journal");
        let Ok(entries) = fs_err::read_dir(journals.as_std_path()) else {
            return Vec::new();
        };
        entries
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.starts_with(&prefix) && name.ends_with(".journal"))
            .map(|name| journals.join(name))
            .collect()
    }

    /// The text of a journal, without its header line.
    fn journal_text(file: &camino::Utf8Path) -> Option<String> {
        let written = fs_err::read_to_string(file.as_std_path()).ok()?;
        Some(written.split_once('\n')?.1.to_owned())
    }

    /// Poll until `done` holds, for up to five seconds.
    fn eventually(done: &dyn Fn() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if done() {
                return true;
            }
            let _ = crossbeam_channel::after(Duration::from_millis(5)).recv();
        }
        false
    }

    /// Poll for `path`'s one journal to hold `text`.
    fn journal_holds(dir: &camino::Utf8Path, path: &str, instance: &str, text: &str) -> bool {
        eventually(&|| {
            let files = journals_of(dir, path, instance);
            files.len() == 1 && journal_text(&files[0]).as_deref() == Some(text)
        })
    }

    /// Save a large file, optionally pressing C-g while the write runs, then
    /// type and save again. Returns what the second save asked or said.
    fn second_save(cancel_the_first: bool) -> String {
        let temp = tempfile::tempdir().unwrap();
        let dir = camino::Utf8PathBuf::from_path_buf(temp.path().to_owned()).unwrap();
        let path = dir.join("big.txt").into_string();
        fs_err::write(&path, "x\n".repeat(16 << 20)).unwrap();
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));
        hello(&client);
        client.send(execute_with("edit", &[&path])).unwrap();
        recv_render_containing(&client, "x");
        client.send(text_input("Y")).unwrap();
        recv_render_containing(&client, "Yx");
        let rx = client.receiver_clone();
        let wait = Duration::from_secs(30);
        client.send(execute("save")).unwrap();
        if cancel_the_first {
            client.send(ctrl_key('g')).unwrap();
            // Positive control: the save was still parked when C-g arrived.
            assert!(
                wait_for(&rx, wait, &|m| is_status(m, "Quit \u{2014} cancelled 1")),
                "C-g did not catch the save in flight"
            );
        } else {
            assert!(wait_for(&rx, wait, &|m| {
                matches!(m, FromServer::Notification(ServerNotification::StatusUpdate { text })
                    if text.starts_with("wrote "))
            }));
        }
        // The write lands whether or not anyone is waiting for it.
        assert!(eventually(&|| {
            use std::io::Read;
            let mut head = [0u8; 2];
            fs_err::File::open(&path)
                .and_then(|mut file| file.read_exact(&mut head))
                .is_ok()
                && &head == b"Yx"
        }));
        let _ = crossbeam_channel::after(Duration::from_millis(500)).recv();
        client.send(text_input("Z")).unwrap();
        client.send(execute("save")).unwrap();
        let said = std::cell::RefCell::new(String::new());
        assert!(wait_for(&rx, wait, &|m| {
            let text = match m {
                FromServer::Request {
                    request: ServerRequest::Prompt { message, .. },
                    ..
                } => message,
                FromServer::Notification(ServerNotification::StatusUpdate { text })
                    if !text.starts_with("Quit") =>
                {
                    text
                }
                _ => return false,
            };
            said.borrow_mut().clone_from(text);
            true
        }));
        drop(client);
        handle.join().unwrap().unwrap();
        said.into_inner()
    }

    #[test]
    fn a_save_after_a_canceled_one_does_not_ask_about_iotas_own_write() {
        let said = second_save(true);
        assert!(said.starts_with("wrote "), "{said}");
    }

    /// Client A leaves while a `client-detach` handler runs `body`, then
    /// client B types. Returns the prompts B was sent and B's last view text.
    fn after_a_detach_handler(body: &str) -> (Vec<String>, String) {
        let config =
            format!(r#"iota.hook.add("client-detach", function(ev) record("detach") {body} end)"#);
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let (tx, log) = crossbeam_channel::unbounded::<String>();
        let handle = std::thread::spawn(move || {
            let srv = Server::new().unwrap();
            install_recorder(&srv, tx);
            srv.load_config(&config).unwrap();
            srv.serve(None, vec![server_a, server_b])
        });
        hello(&client_a);
        hello(&client_b);
        client_a
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        // The handler has run before B's input can reach the loop.
        assert_eq!(log.recv_timeout(Duration::from_secs(5)).unwrap(), "detach");
        let rx = client_b.receiver_clone();
        client_b.send(text_input("b")).unwrap();
        let prompts = std::cell::RefCell::new(Vec::new());
        let last = std::cell::RefCell::new(String::new());
        let _ = wait_for(&rx, Duration::from_millis(700), &|m| {
            match m {
                FromServer::Request {
                    request: ServerRequest::Prompt { message, .. },
                    ..
                } => prompts.borrow_mut().push(message.clone()),
                FromServer::Notification(ServerNotification::ViewDelta(delta)) => {
                    for line in &delta.lines {
                        *last.borrow_mut() =
                            line.spans.iter().map(|span| span.text.as_str()).collect();
                    }
                }
                _ => {}
            }
            false
        });
        drop(client_b);
        handle.join().unwrap().unwrap();
        (prompts.into_inner(), last.into_inner())
    }

    #[test]
    fn a_detach_handlers_prompt_reaches_nobody() {
        let (prompts, _) = after_a_detach_handler(
            r#"record("answered " .. tostring(iota.prompt("leaving, save notes? ")))"#,
        );
        assert_eq!(prompts, Vec::<String>::new());
    }

    #[test]
    fn a_detach_handlers_keys_are_not_typed_into_another_client() {
        let (_, text) = after_a_detach_handler(
            r#"for _, buf in ipairs(iota.buffers()) do
                 local view = buf:views()[1]
                 if view then iota.keymap.inject(view, { "Z" }) end
               end"#,
        );
        assert_eq!(text, "b");
    }

    /// The idle timer rings the loop's doorbell; the wake's drain writes the
    /// journal and fires `journal-tick` in an ownerless segment.
    #[test]
    fn the_journal_tick_writes_through_the_wake_path() {
        let temp = tempfile::tempdir().unwrap();
        let dir = camino::Utf8PathBuf::from_path_buf(temp.path().to_owned()).unwrap();
        let path = dir.join("a.txt").into_string();
        fs_err::write(&path, "one\n").unwrap();
        let (client, server) = in_process();
        let (tx, log) = crossbeam_channel::unbounded::<String>();
        let handle = std::thread::spawn({
            let dir = dir.clone();
            move || journaling_server(&dir, Duration::from_millis(50), tx).run(server)
        });
        let instance = log.recv().unwrap();

        hello(&client);
        client.send(execute_with("edit", &[&path])).unwrap();
        recv_render_containing(&client, "one");
        // The open's own tick, with nothing to journal.
        assert_eq!(log.recv_timeout(Duration::from_secs(5)).unwrap(), "tick");
        assert!(journals_of(&dir, &path, &instance).is_empty());
        client.send(text_input("typed ")).unwrap();
        recv_render_containing(&client, "typed one");

        assert_eq!(log.recv_timeout(Duration::from_secs(5)).unwrap(), "tick");
        assert!(journal_holds(&dir, &path, &instance, "typed one\n"));

        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();
    }

    /// Hot exit: the last client leaving before the idle deadline
    /// still leaves the latest text journaled by the time the server returns.
    #[test]
    fn an_exit_before_the_idle_deadline_journals_the_latest_text() {
        let temp = tempfile::tempdir().unwrap();
        let dir = camino::Utf8PathBuf::from_path_buf(temp.path().to_owned()).unwrap();
        let path = dir.join("a.txt").into_string();
        fs_err::write(&path, "one\n").unwrap();
        let (client, server) = in_process();
        let (tx, log) = crossbeam_channel::unbounded::<String>();
        let handle = std::thread::spawn({
            let dir = dir.clone();
            move || journaling_server(&dir, Duration::from_secs(60), tx).run(server)
        });
        let instance = log.recv().unwrap();

        hello(&client);
        client.send(execute_with("edit", &[&path])).unwrap();
        recv_render_containing(&client, "one");
        client.send(text_input("typed ")).unwrap();
        recv_render_containing(&client, "typed one");
        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();

        let journals = journals_of(&dir, &path, &instance);
        assert_eq!(journals.len(), 1, "{journals:?}");
        let written = fs_err::read_to_string(journals[0].as_std_path()).unwrap();
        let (header, text) = written.split_once('\n').unwrap();
        assert!(header.starts_with("iota-journal\t1\tfile\t"), "{header:?}");
        assert_eq!(text, "typed one\n");
    }

    /// A buffer saved before the exit leaves no journal behind: the save's
    /// sweep removes it, and the exit waits for the removal.
    #[test]
    fn a_saved_buffers_journal_is_gone_after_the_exit() {
        let temp = tempfile::tempdir().unwrap();
        let dir = camino::Utf8PathBuf::from_path_buf(temp.path().to_owned()).unwrap();
        let path = dir.join("a.txt").into_string();
        fs_err::write(&path, "one\n").unwrap();
        let (client, server) = in_process();
        let (tx, log) = crossbeam_channel::unbounded::<String>();
        let handle = std::thread::spawn({
            let dir = dir.clone();
            move || journaling_server(&dir, Duration::from_millis(20), tx).run(server)
        });
        let instance = log.recv().unwrap();

        hello(&client);
        client.send(execute_with("edit", &[&path])).unwrap();
        recv_render_containing(&client, "one");
        client.send(text_input("typed ")).unwrap();
        recv_render_containing(&client, "typed one");
        assert!(journal_holds(&dir, &path, &instance, "typed one\n"));
        client.send(execute("save")).unwrap();
        let rx = client.receiver_clone();
        assert!(wait_for(&rx, Duration::from_secs(5), &|m| matches!(
            m,
            FromServer::Notification(ServerNotification::StatusUpdate { text })
                if text.starts_with("wrote ")
        )));
        // The save's own segment removes it; the exit is not needed for that.
        assert!(eventually(
            &|| journals_of(&dir, &path, &instance).is_empty()
        ));
        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();

        assert!(journals_of(&dir, &path, &instance).is_empty());
    }

    /// A write at the exit that replaces a buffer's journal under another name
    /// retires the old one before the server returns, leaving one file with the
    /// latest text. The replacement here is a rebind; a recovered journal
    /// replaced by the buffer's own-named one takes the same path.
    #[test]
    fn a_journal_replaced_at_the_exit_is_retired_before_the_server_returns() {
        let temp = tempfile::tempdir().unwrap();
        let dir = camino::Utf8PathBuf::from_path_buf(temp.path().to_owned()).unwrap();
        let path = dir.join("a.txt").into_string();
        let moved = dir.join("b.txt").into_string();
        fs_err::write(&path, "one\n").unwrap();
        let (client, server) = in_process();
        let (tx, log) = crossbeam_channel::unbounded::<String>();
        let handle = std::thread::spawn({
            let dir = dir.clone();
            move || {
                let srv = journaling_server(&dir, Duration::from_millis(200), tx);
                srv.load_config(
                    r#"iota.command.define("rebind", function(ctx)
                         ctx.buffer:set_file_path(ctx.args[1])
                       end)"#,
                )
                .unwrap();
                srv.run(server)
            }
        });
        let instance = log.recv().unwrap();

        hello(&client);
        client.send(execute_with("edit", &[&path])).unwrap();
        recv_render_containing(&client, "one");
        client.send(text_input("typed ")).unwrap();
        recv_render_containing(&client, "typed one");
        assert!(journal_holds(&dir, &path, &instance, "typed one\n"));
        // Well inside the idle wait: only the exit journals the new name.
        client.send(execute_with("rebind", &[&moved])).unwrap();
        client.send(text_input("x")).unwrap();
        recv_render_containing(&client, "typed xone");
        client
            .send(FromClient::Notification(ClientNotification::Goodbye))
            .unwrap();
        handle.join().unwrap().unwrap();

        let new = journals_of(&dir, &moved, &instance);
        assert_eq!(new.len(), 1, "{new:?}");
        assert_eq!(journal_text(&new[0]).as_deref(), Some("typed xone\n"));
        let old = journals_of(&dir, &path, &instance);
        assert!(old.is_empty(), "{old:?}");
    }
}
