//! `iota-server`: the editor server — the single owner of all state.
//!
//! The [`Server`] owns a [`LuaRuntime`] (which holds the
//! [`Editor`](iota_core::editor::Editor) in its `app_data`) and the command
//! [`Dispatcher`]. Input flows *through Lua*: the server normalizes a protocol
//! `KeyEvent` to a canonical token (the one place that touches wire types and
//! the keymap notation), then hands it to the [`keymap`] layer, which resolves a
//! binding and dispatches it as a coroutine. This is the keymap-design §2
//! ownership inversion — the editor's behaviour is Lua, the server is the
//! transport-and-state shell around it.
//!
//! The loop is synchronous but **multi-client** (F-2): per-connection forwarder
//! threads drain each transport into one merged, connection-tagged channel the
//! single Lua thread services (`docs/protocol.md` P4-8), so many clients share
//! one editor without a background async runtime yet. Clients open independent
//! views onto shared buffers; an edit from one is broadcast to the others. The
//! server is the *only* place that maps connection-scoped wire ids
//! ([`iota_protocol::ViewId`]) to `iota-core` slotmap keys; clients never see a
//! core type (Protocol Discipline Rule 1).

mod render;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use iota_core::buffer::BufferId;
use iota_core::editor::Editor;
use iota_core::view::ViewId as CoreViewId;
use iota_lua::command::Dispatcher;
use iota_lua::keymap::InputRouter;
use iota_lua::runtime::LuaRuntime;
use iota_lua::scheduler::Scheduler;
use iota_lua::ui::{self, UiEffect, UiEffects};
use iota_lua::{keymap, register};
use iota_protocol::{
    ClientNotification, ClientRequest, Disconnected, FromClient, FromServer, HelloResult, KeyCode,
    KeyEvent, Modifiers, PROTOCOL_VERSION, ProtocolError, ProtocolVersion, RequestId,
    ServerNotification, ServerResponse, ServerTransport, ViewId as WireViewId,
};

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

/// Resolve the config directory holding `init.lua` (E-4, C-3), from the three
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

/// The editor server: owns the Lua runtime, the dispatcher, and the background
/// runtime that backs demoted commands.
pub struct Server {
    runtime: LuaRuntime,
    dispatcher: Dispatcher,
    /// The cross-keystroke input state machine (pending tokens, counts, the
    /// ambiguity timeout). Owns no state core cares about — it sits beside the
    /// dispatcher (keymap design §6).
    input: InputRouter,
    /// The background-domain runtime. Held for its lifetime so the
    /// [`Scheduler`]'s handle stays valid; demoted commands run their effects on
    /// it. Unused directly — hence the leading underscore.
    _background: tokio::runtime::Runtime,
}

impl Server {
    /// Build a server with the full editor API installed: buffers, the command
    /// dispatcher, the UI-effect channel, and the keymap/state layer with the
    /// baseline `insert`/`normal` states and default bindings.
    pub fn new() -> Result<Self, ServerError> {
        let background = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;

        let runtime = LuaRuntime::new(Editor::new())?;
        ui::install(runtime.lua())?;
        register::install(runtime.lua())?;

        let scheduler = Arc::new(Scheduler::new(background.handle().clone()));
        let dispatcher = Dispatcher::new(scheduler);
        dispatcher.install(runtime.lua())?;
        keymap::install(runtime.lua())?;
        // Make the shipped packages `require`-able so a user's `init.lua` can
        // `require("vim")` (E-4, C-2); this does not load them.
        keymap::register_packages(runtime.lua())?;

        Ok(Self {
            runtime,
            dispatcher,
            input: InputRouter::new(),
            _background: background,
        })
    }

    /// Run a Lua configuration chunk against this server (e.g. user `init.lua`,
    /// or a test rebinding a key). Errors surface as [`ServerError::Lua`].
    pub fn load_config(&self, code: &str) -> Result<(), ServerError> {
        self.runtime.exec(code).map_err(ServerError::from)
    }

    /// Load a user's configuration from `dir` (E-4). Prepends `dir` to Lua's
    /// `package.path` so `init.lua` can `require` sibling modules (the "require
    /// paths", C-3), then runs `dir/init.lua` if it exists. Returns whether a
    /// config was loaded — `false` (not an error) when there is no `init.lua`,
    /// so the caller can apply its own zero-config default.
    pub fn load_user_config(&self, dir: &camino::Utf8Path) -> Result<bool, ServerError> {
        self.extend_package_path(dir)?;
        let init = dir.join("init.lua");
        match fs_err::read_to_string(init.as_std_path()) {
            Ok(code) => {
                self.runtime.exec(&code)?;
                Ok(true)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(ServerError::Config(err)),
        }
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
    /// library default is paradigm-neutral (keymap design §13); a client/binary
    /// (or eventually the user's `init.lua`) chooses which package to load.
    pub fn enable_vim_bindings(&self) -> Result<(), ServerError> {
        keymap::install_vim(self.runtime.lua()).map_err(ServerError::from)
    }

    /// Serve a single in-process connection until it leaves — the default binary
    /// and tests. Equivalent to [`serve`](Self::serve) with no listener and one
    /// initial transport.
    pub fn run(self, transport: ServerTransport) -> Result<(), Disconnected> {
        self.serve(None, vec![transport])
    }

    /// Serve multiple clients over `listener` — the daemon (F-2). Accepts
    /// connections, multiplexes their input onto this single Lua thread, and
    /// shares buffer state across them.
    pub fn serve_socket(self, listener: iota_protocol::SocketListener) -> Result<(), Disconnected> {
        self.serve(Some(listener), Vec::new())
    }

    /// The multi-client loop (P4-8/9/10/11). One merged channel carries accepted
    /// connections and every client's forwarded input; the loop drains it with a
    /// deadline (the keymap ambiguity timeout, §7). All clients share one scratch
    /// buffer; each `Hello` opens its own view onto it. A no-listener run (the
    /// walking skeleton) ends once every client has left; a listener makes it a
    /// persistent daemon that idles on an empty session set (P4-15).
    fn serve(
        self,
        listener: Option<iota_protocol::SocketListener>,
        initial: Vec<ServerTransport>,
    ) -> Result<(), Disconnected> {
        let Server {
            runtime,
            dispatcher,
            input,
            _background,
        } = self;
        let (events_tx, events_rx) = crossbeam_channel::unbounded::<ServerEvent>();

        // P4-15: persistence is a property of *having a listener*, captured
        // before the listener moves into the accept thread below.
        let persistent = listener.is_some();
        // The accept thread turns each new connection into an `Accepted` event.
        if let Some(listener) = listener {
            let tx = events_tx.clone();
            std::thread::spawn(move || {
                while let Ok(transport) = listener.accept() {
                    if tx.send(ServerEvent::Accepted(transport)).is_err() {
                        break;
                    }
                }
            });
        }

        // One scratch buffer shared by every client's initial view (P4-9).
        let shared_buffer = match runtime.lua().app_data_mut::<Editor>() {
            Some(mut editor) => editor.create_buffer_from_text(""),
            None => {
                log::error!("editor not initialized");
                return Ok(());
            }
        };

        ServeLoop {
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
        }
        .run(&events_rx, initial)
    }
}

/// A connection identifier, local to one [`Server::serve`] run.
type ConnId = u64;

/// A connected client: its transport (for sending) and per-connection state.
struct Session {
    transport: ServerTransport,
    conn: Connection,
}

/// The merged event stream the single loop drains (P4-8): accepted connections
/// and every client's forwarded input, tagged by connection.
enum ServerEvent {
    Accepted(ServerTransport),
    Client(ConnId, ClientEvent),
}

enum ClientEvent {
    Message(FromClient),
    Disconnected,
}

/// The running serve loop: everything [`Server::serve`] threads through the
/// merged-channel drain. Holding the state here (rather than as `serve` locals
/// routed through free functions) gives the F-4 lifecycle logic a home and keeps
/// the per-message dispatch off the 8-argument path clippy warned about.
struct ServeLoop {
    runtime: LuaRuntime,
    dispatcher: Dispatcher,
    input: InputRouter,
    /// The background-domain runtime, held for the loop's lifetime so the
    /// [`Scheduler`]'s handle stays valid (demoted commands run on it). Unused
    /// directly — hence the leading underscore.
    _background: tokio::runtime::Runtime,
    sessions: HashMap<ConnId, Session>,
    next_conn: ConnId,
    /// The session's primary shared view — the first view opened. A client that
    /// mirrors (F-3) attaches to it, and it is the durable seat a teardown never
    /// closes (P4-16).
    primary_view: Option<CoreViewId>,
    /// The scratch buffer every client's initial view opens onto (P4-9).
    shared_buffer: BufferId,
    /// Whether a listener backs this run (P4-15): a persistent daemon idles on an
    /// empty session set and stops only on `shutdown`; the walking skeleton exits
    /// when its last client leaves.
    persistent: bool,
    events_tx: crossbeam_channel::Sender<ServerEvent>,
}

impl ServeLoop {
    fn run(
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
            let event = match self.input.next_deadline() {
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
                // Keymap ambiguity timeout: fire due prefixes, then re-render all.
                None => {
                    {
                        let Self {
                            runtime,
                            dispatcher,
                            input,
                            ..
                        } = &mut *self;
                        if let Err(err) = input.fire_due(runtime.lua(), dispatcher, Instant::now())
                        {
                            log::warn!("keymap timeout failed: {err}");
                        }
                        pump(runtime, dispatcher);
                    }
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
                        // P4-19 `shutdown`: notify every session and stop.
                        self.shutdown_all();
                        return Ok(());
                    }
                }
            }

            // P4-15: only the walking-skeleton (no-listener) path exits on empty;
            // a persistent daemon keeps running with zero sessions.
            if !self.persistent && ever_connected && self.sessions.is_empty() {
                return Ok(());
            }
        }
    }

    /// Register a new connection: assign an id, spawn a forwarder thread that
    /// drains the connection's inbound receiver into the merged channel (P4-8),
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
    }

    /// Route one message to session `id`, run the after-input step for that
    /// (acting) session, then broadcast the resulting buffer change to observer
    /// sessions (P4-10). Returns `true` when the whole server should stop
    /// (P4-19 `shutdown`). A `quit` or a mid-handling disconnect removes only
    /// that session (P4-16).
    fn handle_client_message(&mut self, id: ConnId, message: FromClient) -> bool {
        let (gone, shutdown) = {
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
                } => (
                    handle_request(
                        runtime,
                        &mut session.conn,
                        &session.transport,
                        request_id,
                        request,
                        *shared_buffer,
                        primary_view,
                    )
                    .is_err(),
                    false,
                ),
                // Input: run it, resume, flush effects (which also reports the
                // P4-19 quit/shutdown verbs), then render the acting view.
                FromClient::Notification(notification) => match handle_notification(
                    runtime,
                    dispatcher,
                    input,
                    &mut session.conn,
                    &session.transport,
                    notification,
                ) {
                    Ok(Flow::Continue) => {
                        pump(runtime, dispatcher);
                        match emit_ui_effects(runtime, &session.transport) {
                            // Messages have been forwarded already; the verb wins.
                            Ok(outcome) if outcome.shutdown => (false, true),
                            Ok(outcome) if outcome.quit => {
                                let _ = session
                                    .transport
                                    .send(FromServer::Notification(ServerNotification::Shutdown));
                                (true, false)
                            }
                            Ok(_) => (
                                render_focused(runtime, &mut session.conn, &session.transport)
                                    .is_err(),
                                false,
                            ),
                            Err(Disconnected) => (true, false),
                        }
                    }
                    // `Goodbye` is a protocol-level leave, not a command (P4-19).
                    Ok(Flow::Quit) => {
                        let _ = session
                            .transport
                            .send(FromServer::Notification(ServerNotification::Shutdown));
                        (true, false)
                    }
                    Err(Disconnected) => (true, false),
                },
                // The client only answers our requests; the skeleton issues none.
                FromClient::Response { .. } => (false, false),
            }
        };
        if shutdown {
            return true;
        }
        // The view the acting session drove — an observer mirroring it (F-3) must
        // re-render even on a cursor-only move, which advances no buffer version.
        let acting_core = self
            .sessions
            .get(&id)
            .and_then(|session| session.conn.focused_core())
            .map(|(_, core)| core);
        if gone {
            self.remove_session(id);
        }
        self.broadcast_to_observers(id, acting_core);
        false
    }

    /// Re-render every session *other* than `acting` that needs it: one
    /// **mirroring** the acting view (same core view — F-3, so a shared
    /// cursor/scroll change shows up), or an **observer** on the same buffer
    /// whose version advanced (P4-10, it re-syncs with a snapshot since the
    /// acting delta drained the damage). A send failure tears down that observer.
    fn broadcast_to_observers(&mut self, acting: ConnId, acting_core: Option<CoreViewId>) {
        let mut disconnected = Vec::new();
        {
            let Self {
                runtime, sessions, ..
            } = &mut *self;
            for (&id, session) in sessions.iter_mut() {
                if id == acting {
                    continue;
                }
                let Some((wire, core)) = session.conn.focused_core() else {
                    continue;
                };
                let mirrors_acting = acting_core == Some(core);
                let version_advanced = session
                    .conn
                    .last_render
                    .get(&wire)
                    .map(|state| state.version)
                    != Some(view_buffer_version(runtime, core));
                if !mirrors_acting && !version_advanced {
                    continue;
                }
                if render_focused(runtime, &mut session.conn, &session.transport).is_err() {
                    disconnected.push(id);
                }
            }
        }
        for id in disconnected {
            self.remove_session(id);
        }
    }

    /// Re-render every session's focused view (after a keymap timeout, which has
    /// no single acting connection). Tears down any that disconnect on send.
    fn render_all(&mut self) {
        let mut disconnected = Vec::new();
        {
            let Self {
                runtime, sessions, ..
            } = &mut *self;
            for (&id, session) in sessions.iter_mut() {
                if render_focused(runtime, &mut session.conn, &session.transport).is_err() {
                    disconnected.push(id);
                }
            }
        }
        for id in disconnected {
            self.remove_session(id);
        }
    }

    /// Remove session `id` and tear down the core views it opened (P4-16). Closes
    /// every view the departing connection registered **except** (a) the session
    /// primary — the durable seat a reconnecting mirror resumes — and (b) any
    /// view another live session still references. A no-op for an unknown id (a
    /// session already removed by its `quit` flow, then reported disconnected).
    fn remove_session(&mut self, id: ConnId) {
        let Some(session) = self.sessions.remove(&id) else {
            return;
        };
        let others: HashSet<CoreViewId> = self
            .sessions
            .values()
            .flat_map(|session| session.conn.views.values().copied())
            .collect();
        let to_close = views_to_close(&session.conn, &others, self.primary_view);
        if to_close.is_empty() {
            return;
        }
        let Some(mut editor) = self.runtime.lua().app_data_mut::<Editor>() else {
            return;
        };
        for core in to_close {
            if let Err(err) = editor.close_view(core) {
                log::warn!("closing a departed session's view failed: {err}");
            }
        }
    }

    /// Notify every session the server is stopping (P4-19 `shutdown`).
    fn shutdown_all(&self) {
        for session in self.sessions.values() {
            let _ = session
                .transport
                .send(FromServer::Notification(ServerNotification::Shutdown));
        }
    }
}

/// The core views a departing connection opened that must be closed now (P4-16):
/// all of its registered views except (a) the session `primary` (the durable
/// seat) and (b) any view another live session still references (`others`). A
/// connection may register one core view under several wire ids (a mirror is a
/// second registration), so the result is deduplicated.
fn views_to_close(
    departing: &Connection,
    others: &HashSet<CoreViewId>,
    primary: Option<CoreViewId>,
) -> Vec<CoreViewId> {
    let mut seen = HashSet::new();
    let mut to_close = Vec::new();
    for &core in departing.views.values() {
        if Some(core) == primary || others.contains(&core) {
            continue;
        }
        if seen.insert(core) {
            to_close.push(core);
        }
    }
    to_close
}

/// The current version of the buffer a view shows (0 if the view or buffer is
/// gone) — the observer-broadcast staleness signal (P4-10).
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

/// Resume any demoted commands. A pump failure is logged, never fatal.
fn pump(runtime: &LuaRuntime, dispatcher: &mut Dispatcher) {
    if let Err(err) = dispatcher.pump(runtime.lua()) {
        log::warn!("command pump failed: {err}");
    }
}

/// Per-connection wire-id ↔ core-id translation and viewport state.
struct Connection {
    next_wire_view: u64,
    views: HashMap<WireViewId, CoreViewId>,
    focused: Option<WireViewId>,
    /// The view this connection's own `Hello` opened (P4-17): where `DetachView`
    /// returns focus, and the "already connected" guard for a second `Hello`
    /// (P4-20). `None` until the handshake completes.
    own_view: Option<WireViewId>,
    /// Viewport height in lines (updated by `Resize`).
    height: u64,
    /// What was last rendered per view — the snapshot-vs-delta decision
    /// compares against it (DESIGN §6.3).
    last_render: HashMap<WireViewId, render::RenderState>,
}

impl Connection {
    fn new() -> Self {
        Self {
            next_wire_view: 0,
            views: HashMap::new(),
            focused: None,
            own_view: None,
            height: 24,
            last_render: HashMap::new(),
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
}

enum Flow {
    Continue,
    Quit,
}

/// Which P4-19 lifecycle verbs a command left on the effect queue. Status and
/// message effects are forwarded as notifications during the drain; these flags
/// are what the loop turns into flow control afterwards.
#[derive(Debug, Default, Clone, Copy)]
struct EffectOutcome {
    quit: bool,
    shutdown: bool,
}

fn handle_request(
    runtime: &LuaRuntime,
    conn: &mut Connection,
    transport: &ServerTransport,
    id: RequestId,
    request: ClientRequest,
    shared_buffer: BufferId,
    primary_view: &mut Option<CoreViewId>,
) -> Result<(), Disconnected> {
    match request {
        ClientRequest::Hello {
            client_name,
            version,
        } => {
            // P4-20: a connection negotiates exactly once; a second `Hello`
            // would silently open another view, so reject it as a client bug.
            if conn.own_view.is_some() {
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

            // Each client opens its *own* view onto the *shared* scratch buffer
            // (P4-9): independent views, shared state.
            let opened = match runtime.lua().app_data_mut::<Editor>() {
                Some(mut editor) => editor.open_view(shared_buffer),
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
            // The first view opened is the session's primary — the one a later
            // client mirrors (F-3).
            primary_view.get_or_insert(core_view);
            let wire_view = conn.register_view(core_view);
            conn.focused = Some(wire_view);
            conn.own_view = Some(wire_view);

            transport.send(FromServer::Response {
                id,
                result: Ok(ServerResponse::Hello(HelloResult {
                    server_name: "iota".to_owned(),
                    // P4-20: agree to the lower minor under the shared major, the
                    // version the server actually speaks to this client.
                    version: ProtocolVersion::new(
                        PROTOCOL_VERSION.major,
                        PROTOCOL_VERSION.minor.min(version.minor),
                    ),
                })),
            })?;
            transport.send(FromServer::Notification(ServerNotification::StyleTable(
                render::default_style_table(),
            )))?;
            render_focused(runtime, conn, transport)
        }
        // Mirror the session's primary view (F-3, DESIGN §3.2): the client's
        // focused window re-points to the shared primary view, so it sees the
        // same cursors and scroll as the client that owns it. (F-3 supports the
        // one primary; naming arbitrary shared views needs a view-enumeration
        // message, deferred — so the request's `view` field is unused here.)
        ClientRequest::AttachView { .. } => {
            // P4-20: mirroring needs a negotiated connection; before `Hello`
            // there is no `own_view` to fall back to and no version was agreed.
            if conn.own_view.is_none() {
                return transport.send(reject("hello required before attach", id));
            }
            let Some(core_view) = *primary_view else {
                return transport.send(reject("no view to mirror yet", id));
            };
            let wire_view = conn.register_view(core_view);
            conn.focused = Some(wire_view);
            transport.send(FromServer::Response {
                id,
                result: Ok(ServerResponse::AttachView { view: wire_view }),
            })?;
            render_focused(runtime, conn, transport)
        }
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
    conn: &mut Connection,
    transport: &ServerTransport,
    notification: ClientNotification,
) -> Result<Flow, Disconnected> {
    let Some((_, core_view)) = conn.focused_core() else {
        // No focused view yet (client misbehaved): nothing to do.
        return Ok(Flow::Continue);
    };

    match notification {
        ClientNotification::Key(key) => {
            if let Some(token) = key_token(&key) {
                let text = printable_text(&key);
                if let Err(err) = input.feed_key(
                    runtime.lua(),
                    dispatcher,
                    core_view,
                    &token,
                    text.as_deref(),
                ) {
                    log::warn!("key dispatch failed: {err}");
                }
            }
        }
        ClientNotification::TextInput { text } => {
            if let Err(err) = input.feed_text(runtime.lua(), dispatcher, core_view, &text) {
                log::warn!("text input failed: {err}");
            }
        }
        ClientNotification::Resize { height, .. } => conn.height = u64::from(height).max(1),
        ClientNotification::ViewportMoved { view, top_line } => {
            if let Some(&core) = conn.views.get(&view) {
                set_scroll(runtime, core, top_line);
            }
        }
        ClientNotification::ExecuteCommand { command, args } => {
            execute_command(
                runtime, dispatcher, input, core_view, transport, &command, &args,
            )?;
        }
        // P4-17: re-point focus to this connection's own view (the one its
        // `Hello` opened) and drop the mirror's wire id. The message's `view`
        // field is advisory (like AttachView's, F-3) — detach always means "back
        // to own view" until view enumeration exists, so it is ignored. No reply:
        // the after-input render on this path re-syncs the own view — a full
        // snapshot if the buffer changed underneath, else (like any no-op input)
        // a cursor-only delta that also re-announces the own view as focused.
        ClientNotification::DetachView { .. } => {
            if let Some(own) = conn.own_view
                && conn.focused != Some(own)
            {
                if let Some(focused) = conn.focused {
                    conn.views.remove(&focused);
                    conn.last_render.remove(&focused);
                }
                conn.focused = Some(own);
            }
        }
        ClientNotification::Goodbye => return Ok(Flow::Quit),
        ClientNotification::Mouse(_) => {}
    }
    Ok(Flow::Continue)
}

/// Run a named command through the Lua command registry. Lifecycle verbs
/// (`quit`/`shutdown`) are no longer special-cased here (P4-19): they flow as
/// ordinary commands that enqueue effects the loop turns into flow control.
fn execute_command(
    runtime: &LuaRuntime,
    dispatcher: &mut Dispatcher,
    input: &mut InputRouter,
    core_view: CoreViewId,
    transport: &ServerTransport,
    command: &str,
    args: &[String],
) -> Result<(), Disconnected> {
    match input.feed_command(runtime.lua(), dispatcher, core_view, command, args) {
        Ok(true) => {}
        Ok(false) => {
            transport.send(FromServer::Notification(ServerNotification::MessageArea {
                text: format!("unknown command: {command}"),
            }))?;
        }
        Err(err) => log::warn!("command {command:?} failed: {err}"),
    }
    Ok(())
}

/// Drain the UI-effect queue after a command: forward status/message effects as
/// notifications and report which P4-19 lifecycle verbs were seen. Messages are
/// forwarded before the verb takes effect.
fn emit_ui_effects(
    runtime: &LuaRuntime,
    transport: &ServerTransport,
) -> Result<EffectOutcome, Disconnected> {
    let effects = match runtime.lua().app_data_ref::<UiEffects>() {
        Some(queue) => queue.drain(),
        None => return Ok(EffectOutcome::default()),
    };
    let mut outcome = EffectOutcome::default();
    for effect in effects {
        match effect {
            UiEffect::Status(text) => {
                transport.send(FromServer::Notification(ServerNotification::StatusUpdate {
                    text,
                }))?
            }
            UiEffect::Message(text) => {
                transport.send(FromServer::Notification(ServerNotification::MessageArea {
                    text,
                }))?
            }
            UiEffect::Quit => outcome.quit = true,
            UiEffect::Shutdown => outcome.shutdown = true,
        }
    }
    Ok(outcome)
}

fn set_scroll(runtime: &LuaRuntime, core: CoreViewId, top_line: u64) {
    let Some(mut editor) = runtime.lua().app_data_mut::<Editor>() else {
        return;
    };
    let Some(buffer_id) = editor.view(core).map(|view| view.buffer_id()) else {
        return;
    };
    let Some(offset) = editor
        .buffer(buffer_id)
        .and_then(|buffer| buffer.line_to_byte(top_line as usize).ok())
    else {
        return;
    };
    if let Some(view) = editor.view_mut(core) {
        view.set_scroll_top(offset);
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
    let rendered = render::render(
        runtime.lua(),
        core_view,
        wire_view,
        conn.height,
        conn.last_render.get(&wire_view).copied(),
    );
    let Some((message, state)) = rendered else {
        return Ok(());
    };
    conn.last_render.insert(wire_view, state);
    // Any styles the render interned must reach the client before the spans
    // that reference them (docs/treesitter.md §6, HL-4).
    let new_styles = iota_lua::highlight::take_new_styles(runtime.lua());
    if !new_styles.is_empty() {
        transport.send(FromServer::Notification(ServerNotification::StyleTable(
            render::style_updates(new_styles),
        )))?;
    }
    transport.send(FromServer::Notification(match message {
        render::Render::Snapshot(snapshot) => ServerNotification::ViewSnapshot(snapshot),
        render::Render::Delta(delta) => ServerNotification::ViewDelta(delta),
    }))
}

// ── Key normalization (keymap design §3) ─────────────────────────────
//
// The server owns the protocol→token mapping: it is the single source of truth
// for the canonical notation, kept here (next to the wire types) so `iota-lua`
// never sees a `KeyEvent`.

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

/// Modifier prefix for a named key — `S-` is meaningful here (e.g. `S-<tab>`).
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
    use super::*;
    use iota_protocol::{Style, in_process};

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
    /// line — proving the path runs through Lua self-insert *and* the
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
                assert_eq!(delta.truncate, None);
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

    /// DESIGN §6.3 invariant #7: a one-character keystroke produces a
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

    /// A structural edit (line count changes) reports `truncate` so the
    /// client can evict stale cached tail lines.
    #[test]
    fn structural_edit_delta_reports_truncate() {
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
                assert_eq!(delta.truncate, Some(2));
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
    /// reference them (docs/treesitter.md §6).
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
    /// arrives as a delta — undo/redo shares the mutation path damage rides on.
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

    /// Handshake + drain the Hello response, style table, and initial snapshot.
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
        for _ in 0..3 {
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

    // ── Slice E-4: config loading ─────────────────────────────────────────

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

    // ── Slice F-2: multi-client sessions ──────────────────────────────────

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
        // scratch buffer (P4-9), so one client's edit is broadcast to the other
        // (P4-10) — the F-2 milestone.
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

    #[test]
    fn a_client_leaving_does_not_disturb_the_other() {
        // One client disconnecting removes only its session; the other keeps
        // editing the shared buffer (P4-11).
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

    // ── Slice F-3: shared-view mirroring ──────────────────────────────────

    /// Send `AttachView` and drain through the attach response and its render, so
    /// the client is now focused on the shared primary view.
    fn mirror(client: &iota_protocol::ClientTransport) {
        client
            .send(FromClient::Request {
                id: RequestId(1),
                request: ClientRequest::AttachView {
                    view: iota_protocol::ViewId(0),
                },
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
        // Client B mirrors A's (primary) view, so A moving its cursor moves B's
        // — they are the *same* view (F-3), not two independent views on one
        // buffer.
        let (client_a, server_a) = in_process();
        let (client_b, server_b) = in_process();
        let handle = std::thread::spawn(move || {
            Server::new().unwrap().serve(None, vec![server_a, server_b])
        });

        hello(&client_a);
        // A types "ab" (round-tripping each render so the edits are committed
        // before B connects — no race on the merged channel).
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

    // ── Slice F-4: connection lifecycle ───────────────────────────────────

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

    #[test]
    fn shutdown_command_notifies_all_sessions_and_stops() {
        // `shutdown` (P4-19) stops the whole server: every session receives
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
        // The vim `:q` ex-command flows feed_command → Lua `quit` → effect → flow
        // control (P4-19), shutting this one session down; serve returns on the
        // non-persistent path once it is the last client.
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

    #[test]
    fn daemon_survives_zero_clients_and_serves_a_reconnect() {
        // A daemon (real socket) keeps the shared buffer alive across a client's
        // full departure (P4-15/P4-16): a later client reconnecting sees the text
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
        // carry "X" — the shared buffer persisted with zero clients.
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
        let snap = c2.recv().unwrap();
        assert_eq!(
            render_parts(&snap).map(|(_, text, _)| text).as_deref(),
            Some("X"),
            "reconnecting client resumes the persisted buffer",
        );

        c2.send(FromClient::Notification(
            ClientNotification::ExecuteCommand {
                command: "shutdown".to_owned(),
                args: vec![],
            },
        ))
        .unwrap();
        assert!(recv_until_shutdown(&c2));
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn detach_returns_to_own_view() {
        // A mirror (F-3) can detach back to its own view (P4-17): later input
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
            .send(FromClient::Notification(ClientNotification::DetachView {
                view: iota_protocol::ViewId(0),
            }))
            .unwrap();
        client_b.send(char_key('Z')).unwrap();

        // The insert lands in B's own view (wire id 0, caret was at origin),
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
        // The primary is the durable seat (P4-16): after the client that opened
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
                request: ClientRequest::AttachView {
                    view: iota_protocol::ViewId(0),
                },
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
        // A connection negotiates once (P4-20); a second `Hello` is a client bug.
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
        // `AttachView` before `Hello` used to silently drive the primary view
        // unversioned; it is now rejected (P4-20).
        let (client, server) = in_process();
        let handle = std::thread::spawn(move || Server::new().unwrap().run(server));

        client
            .send(FromClient::Request {
                id: RequestId(3),
                request: ClientRequest::AttachView {
                    view: iota_protocol::ViewId(0),
                },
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
    fn hello_negotiates_the_min_minor() {
        // `HelloResult.version` is the version the server agreed to speak: the
        // lower minor under the shared major (P4-20), not an echo of the client's.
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
        // The teardown helper (P4-16) closes only the departing connection's own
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

        let others: HashSet<CoreViewId> = [shared].into_iter().collect();
        let to_close = views_to_close(&departing, &others, Some(primary));

        assert_eq!(
            to_close,
            vec![owned],
            "only the departing connection's own unshared view closes, once",
        );
    }
}
