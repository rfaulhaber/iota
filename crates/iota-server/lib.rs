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
//! The loop is still synchronous and single-connection: a walking skeleton, not
//! the final two-domain async server. But it is now genuinely Lua-driven —
//! `dispatch.rs` is gone. The server is the *only* place that maps
//! connection-scoped wire ids ([`iota_protocol::ViewId`]) to `iota-core` slotmap
//! keys; clients never see a core type (Protocol Discipline Rule 1).

mod render;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use iota_core::editor::Editor;
use iota_core::view::ViewId as CoreViewId;
use iota_lua::command::Dispatcher;
use iota_lua::keymap::InputRouter;
use iota_lua::runtime::LuaRuntime;
use iota_lua::scheduler::Scheduler;
use iota_lua::ui::{self, UiEffect, UiEffects};
use iota_lua::{keymap, register};
use iota_protocol::{
    ClientNotification, ClientRequest, Disconnected, FromClient, FromServer, HelloResult, Incoming,
    KeyCode, KeyEvent, Modifiers, PROTOCOL_VERSION, ProtocolError, RequestId, ServerNotification,
    ServerResponse, ServerTransport, ViewId as WireViewId,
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

    /// Drive one connection until the client leaves, asks to quit, or the
    /// transport disconnects.
    ///
    /// When a key leaves the keymap in an ambiguous-prefix state, the loop waits
    /// only until that prefix's timeout deadline (via `recv_deadline`) rather
    /// than blocking for the next client message — so `d`-then-pause resolves on
    /// its own (keymap design §7).
    pub fn run(mut self, transport: ServerTransport) -> Result<(), Disconnected> {
        let mut conn = Connection::new();
        loop {
            let incoming = match self.input.next_deadline() {
                Some(deadline) => transport.recv_deadline(deadline),
                None => transport.recv().map(Incoming::Message),
            };
            let message = match incoming {
                Ok(Incoming::Message(message)) => message,
                Ok(Incoming::Timeout) => {
                    if let Err(err) = self.input.fire_due(
                        self.runtime.lua(),
                        &mut self.dispatcher,
                        Instant::now(),
                    ) {
                        log::warn!("keymap timeout failed: {err}");
                    }
                    self.after_input(&mut conn, &transport)?;
                    continue;
                }
                Err(Disconnected) => return Ok(()),
            };
            match message {
                FromClient::Request { id, request } => {
                    handle_request(&self.runtime, &mut conn, &transport, id, request)?;
                }
                FromClient::Notification(notification) => {
                    let flow = handle_notification(
                        &self.runtime,
                        &mut self.dispatcher,
                        &mut self.input,
                        &mut conn,
                        &transport,
                        notification,
                    )?;
                    match flow {
                        Flow::Continue => self.after_input(&mut conn, &transport)?,
                        Flow::Quit => {
                            transport
                                .send(FromServer::Notification(ServerNotification::Shutdown))?;
                            return Ok(());
                        }
                    }
                }
                // The client only answers our requests; the skeleton issues none,
                // so a stray response is ignored.
                FromClient::Response { .. } => {}
            }
        }
    }

    /// After any input (a key, a timeout, a command): resume demoted commands,
    /// flush queued UI effects, and re-render the focused view.
    fn after_input(
        &mut self,
        conn: &mut Connection,
        transport: &ServerTransport,
    ) -> Result<(), Disconnected> {
        if let Err(err) = self.dispatcher.pump(self.runtime.lua()) {
            log::warn!("command pump failed: {err}");
        }
        emit_ui_effects(&self.runtime, transport)?;
        render_focused(&self.runtime, conn, transport)
    }
}

/// Per-connection wire-id ↔ core-id translation and viewport state.
struct Connection {
    next_wire_view: u64,
    views: HashMap<WireViewId, CoreViewId>,
    focused: Option<WireViewId>,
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

fn handle_request(
    runtime: &LuaRuntime,
    conn: &mut Connection,
    transport: &ServerTransport,
    id: RequestId,
    request: ClientRequest,
) -> Result<(), Disconnected> {
    match request {
        ClientRequest::Hello {
            client_name,
            version,
        } => {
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

            let opened = match runtime.lua().app_data_mut::<Editor>() {
                Some(mut editor) => {
                    let buffer = editor.create_buffer_from_text("");
                    editor.open_view(buffer)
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
            let wire_view = conn.register_view(core_view);
            conn.focused = Some(wire_view);

            transport.send(FromServer::Response {
                id,
                result: Ok(ServerResponse::Hello(HelloResult {
                    server_name: "iota".to_owned(),
                    version: PROTOCOL_VERSION,
                })),
            })?;
            transport.send(FromServer::Notification(ServerNotification::StyleTable(
                render::default_style_table(),
            )))?;
            render_focused(runtime, conn, transport)
        }
        ClientRequest::AttachView { .. } => transport.send(reject(
            "view attach is not supported by the skeleton server",
            id,
        )),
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
            return execute_command(
                runtime, dispatcher, input, core_view, transport, &command, &args,
            );
        }
        ClientNotification::Goodbye => return Ok(Flow::Quit),
        ClientNotification::Mouse(_) | ClientNotification::DetachView { .. } => {}
    }
    Ok(Flow::Continue)
}

/// Run a named command. `quit` is server flow control (it stops the loop) and
/// stays in Rust; everything else dispatches through the Lua command registry.
fn execute_command(
    runtime: &LuaRuntime,
    dispatcher: &mut Dispatcher,
    input: &mut InputRouter,
    core_view: CoreViewId,
    transport: &ServerTransport,
    command: &str,
    args: &[String],
) -> Result<Flow, Disconnected> {
    match command {
        "quit" | "q" => Ok(Flow::Quit),
        other => {
            match input.feed_command(runtime.lua(), dispatcher, core_view, other, args) {
                Ok(true) => {}
                Ok(false) => {
                    transport.send(FromServer::Notification(ServerNotification::MessageArea {
                        text: format!("unknown command: {other}"),
                    }))?;
                }
                Err(err) => log::warn!("command {other:?} failed: {err}"),
            }
            Ok(Flow::Continue)
        }
    }
}

/// Translate any UI effects Lua commands queued into protocol notifications.
fn emit_ui_effects(runtime: &LuaRuntime, transport: &ServerTransport) -> Result<(), Disconnected> {
    let effects = match runtime.lua().app_data_ref::<UiEffects>() {
        Some(queue) => queue.drain(),
        None => return Ok(()),
    };
    for effect in effects {
        let notification = match effect {
            UiEffect::Status(text) => ServerNotification::StatusUpdate { text },
            UiEffect::Message(text) => ServerNotification::MessageArea { text },
        };
        transport.send(FromServer::Notification(notification))?;
    }
    Ok(())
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
}
