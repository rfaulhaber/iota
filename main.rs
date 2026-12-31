//! The iota entry binary.
//!
//! `--mode` picks which halves of the editor this process runs:
//! - `in-process` (the default): server and client in one process over the
//!   in-process transport. This is the one place allowed to use both the
//!   server side and the client side.
//! - `daemon`: bind the socket and serve every client that connects, with no
//!   client of its own; it idles on zero clients until `shutdown`.
//! - `connect`: a client against a daemon's socket. `--mirror` attaches it to
//!   the session's shared view instead of opening an independent one.
//!
//! The client is the terminal UI unless `--debug` selects the line-oriented
//! [`iota_debug_client`] REPL or `--gui` the [`iota_gui`] window. The file
//! named on the command line (`iota notes.txt`; `--file` is the older
//! spelling) is opened once connected: through `session-restore`, so the
//! workspace's session comes back first, or through `edit` for a mirror,
//! which restores nothing. `--tab-width` is the clients' display width of a
//! tab.
//!
//! `-c/--config <file>` loads that Lua file as the config, overriding the
//! `IOTA_CONFIG`/XDG directory resolution. It is the quick way to test an
//! init file without arranging a config directory. It applies to in-process
//! and daemon; the server owns config, so `connect` has nothing to load.

use std::io;
use std::process::ExitCode;
use std::thread;

use camino::Utf8PathBuf;
use clap::Parser;

use iota_client::Client;
use iota_protocol::in_process;
use iota_server::Server;

use iota::{Args, Mode};

/// Which concrete client renders this session (the server side is identical).
enum Ui {
    Debug,
    Tui(iota_tui::Options),
    Gui(iota_gui::Options),
}

/// `--tab-width` outside 1..=16 is clamped with a warning rather than
/// rejected: a typo in a shell alias should not keep the editor from opening.
fn clamp_tab_width(requested: u16) -> u16 {
    let clamped = requested.clamp(1, 16);
    if clamped != requested {
        log::warn!("--tab-width {requested} is outside 1..16; using {clamped}");
    }
    clamped
}

/// `--font-size` outside what can be laid out is clamped for the same reason: a
/// cell of no width panics the text shaper, and a negative one hangs it.
fn clamp_font_size(requested: f32) -> f32 {
    if requested.is_nan() {
        let default = iota_gui::Options::default().font_size;
        log::warn!("--font-size is not a number; using {default}");
        return default;
    }
    let clamped = requested.clamp(4.0, 256.0);
    if clamped != requested {
        log::warn!("--font-size {requested} is outside 4..256; using {clamped}");
    }
    clamped
}

fn main() -> ExitCode {
    // The statistics clock starts before anything else.
    iota_server::stats::start();
    init_logger();

    let args = Args::parse();

    let Args {
        debug,
        gui,
        font,
        font_size,
        no_animate,
        tab_width,
        mode,
        file,
        file_flag,
        mirror,
        config,
        ..
    } = args;
    let file = file.or(file_flag);

    let tab_width = clamp_tab_width(tab_width);
    let ui = if debug {
        Ui::Debug
    } else if gui {
        let defaults = iota_gui::Options::default();
        Ui::Gui(iota_gui::Options {
            font_family: font,
            font_size: font_size.map_or(defaults.font_size, clamp_font_size),
            animate: !no_animate,
            tab_width,
        })
    } else {
        Ui::Tui(iota_tui::Options { tab_width })
    };

    // Every failure has been logged where it happened; the exit status is what
    // a script or a service manager sees.
    let ok = match mode {
        Mode::InProcess => run_in_process(ui, file, config),
        Mode::Daemon => run_daemon(config),
        Mode::Connect => run_connect(ui, mirror, file),
    };
    iota_server::stats::exit();
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// `RUST_LOG` as usual, except that `IOTA_STATS=1` alone must show the
/// statistics: that target is raised to `info` so the lines are printed
/// without the user also setting `RUST_LOG`.
fn init_logger() {
    let mut builder = env_logger::Builder::from_default_env();
    if iota_server::stats::enabled() {
        builder.filter_module(iota_server::stats::TARGET, log::LevelFilter::Info);
    }
    builder.init();
}

/// The default: server and client in one process over the in-process transport.
/// The client (and for the GUI, its windowing event loop) stays on the main
/// thread — a platform requirement winit enforces — so the server takes the
/// spawned thread. Returns whether the session ran and ended cleanly, as the
/// other two modes do.
fn run_in_process(ui: Ui, file: Option<Utf8PathBuf>, config: Option<Utf8PathBuf>) -> bool {
    let (client_transport, server_transport) = in_process();

    let server = thread::spawn(move || {
        let Some(server) = build_server(config) else {
            return false;
        };
        match server.run(server_transport) {
            Ok(()) => true,
            Err(err) => {
                log::error!("server stopped: {err}");
                false
            }
        }
    });

    let began = std::time::Instant::now();
    let client_ok = match Client::connect(client_transport, "iota") {
        Ok(client) => {
            iota_server::stats::note("connect", began);
            run_client(client, ui, file, false)
        }
        Err(err) => {
            log::error!("failed to connect: {err}");
            false
        }
    };

    // A server thread that panicked joins as an error.
    server.join().unwrap_or(false) && client_ok
}

/// `--mode daemon`: bind the socket and serve every client until `shutdown` or
/// a signal. A clean exit leaves no stale socket path.
fn run_daemon(config: Option<Utf8PathBuf>) -> bool {
    let socket = socket_path();
    // `listen` secures the containing directory (per-user, 0o700, owner-verified).
    let listener = match iota_protocol::listen(&socket) {
        Ok(listener) => listener,
        Err(err) => {
            log::error!("could not bind {socket}: {err}");
            return false;
        }
    };
    let Some(server) = build_server(config) else {
        return false;
    };
    if let Err(err) = iota_server::signal::stop_on_termination(server.stopper()) {
        log::warn!("a signal will end the daemon without saving: {err}");
    }
    log::info!("iota daemon listening on {socket}");
    // Serve every client until an explicit shutdown: a persistent daemon idles
    // on `recv` rather than exiting when the session set empties.
    let served = server.serve_socket(listener);
    if let Err(err) = &served {
        log::error!("server stopped: {err}");
    }
    // The accept thread owns the `SocketListener` and is blocked in `accept()`
    // when shutdown arrives, so its Drop (which normally removes the socket
    // file) never runs; remove it here instead.
    iota_protocol::remove_socket_file(&socket);
    served.is_ok()
}

/// `--mode connect`: run the client half against a daemon over the socket. With
/// `--mirror`, attach to the session's shared primary view instead of opening
/// an independent one.
fn run_connect(ui: Ui, mirror: bool, file: Option<Utf8PathBuf>) -> bool {
    let socket = socket_path();
    let transport = match iota_protocol::connect(&socket) {
        Ok(transport) => transport,
        Err(err) => {
            log::error!("could not connect to iota daemon at {socket}: {err}");
            return false;
        }
    };
    let began = std::time::Instant::now();
    let mut client = match Client::connect(transport, "iota") {
        Ok(client) => client,
        Err(err) => {
            log::error!("handshake failed: {err}");
            return false;
        }
    };
    iota_server::stats::note("connect", began);
    if mirror && let Err(err) = client.mirror() {
        log::error!("failed to mirror the shared view: {err}");
        return false;
    }
    run_client(client, ui, file, mirror)
}

/// Build the server and apply the config policy: load the config file named by
/// `--config` if given (overriding the environment resolution entirely), else
/// the resolved directory's init.lua if present, else fall back to the cua
/// package, the neutral release default. To get vim, add `require("vim")` to
/// init.lua. `None` if the runtime failed to initialize. A config that fails
/// to load logs and boots the cua fallback rather than aborting, for the flag
/// and directory alike.
fn build_server(config_file: Option<Utf8PathBuf>) -> Option<Server> {
    let server = match Server::new() {
        Ok(server) => server,
        Err(err) => {
            log::error!("server failed to start: {err}");
            return None;
        }
    };
    let config_dir = match &config_file {
        // An explicit file's directory is what `iota.paths.config` reports;
        // a bare filename's parent is "", which means the working directory.
        Some(file) => Some(match file.parent() {
            Some(dir) if !dir.as_str().is_empty() => dir.to_path_buf(),
            _ => Utf8PathBuf::from("."),
        }),
        None => iota_server::resolve_config_dir(
            std::env::var("IOTA_CONFIG").ok().as_deref(),
            std::env::var("XDG_CONFIG_HOME").ok().as_deref(),
            std::env::var("HOME").ok().as_deref(),
        ),
    };
    // The state directory (sessions and journals; docs/workspaces_sessions.org)
    // is handed to Lua before the config runs, so init.lua can read it.
    let state_dir = iota_server::resolve_state_dir(
        std::env::var("IOTA_STATE").ok().as_deref(),
        std::env::var("XDG_STATE_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    );
    if let Err(err) = server.set_paths(config_dir.as_deref(), state_dir.as_deref()) {
        log::error!("failed to publish the config and state directories: {err}");
    }
    if state_dir.is_none() {
        log::warn!(
            "no state directory (none of IOTA_STATE, XDG_STATE_HOME, HOME is set): \
             sessions and journals are off"
        );
    }
    let mark = std::time::Instant::now();
    let loaded = match &config_file {
        Some(file) => server
            .load_user_config_file(file)
            .map(|()| true)
            .unwrap_or_else(|err| {
                log::error!("failed to load config from {file}: {err}");
                report_config_failure(&server, &err);
                false
            }),
        None => match &config_dir {
            Some(dir) => server.load_user_config(dir).unwrap_or_else(|err| {
                log::error!("failed to load config from {dir}: {err}");
                report_config_failure(&server, &err);
                false
            }),
            None => false,
        },
    };
    if !loaded && let Err(err) = server.enable_cua_bindings() {
        log::error!("failed to load cua bindings: {err}");
    }
    let mark = iota_server::stats::phase(if loaded { "config" } else { "default package" }, mark);
    // The project root above the working directory, with the marker list the
    // config may have changed.
    match server.detect_workspace_root() {
        Ok(Some(root)) => log::info!("workspace root {root}"),
        Ok(None) => {}
        Err(err) => log::error!("workspace detection failed: {err}"),
    }
    iota_server::stats::phase("workspace", mark);
    Some(server)
}

/// Tell the first client its config did not load: one line in the message
/// area, queued now and sent with the first render. The log holds the full
/// error. The editor still opens, on the default keymap, and the message says
/// so.
fn report_config_failure(server: &Server, err: &iota_server::ServerError) {
    if let Err(queue_err) = server.queue_message(&format!(
        "init.lua: {} (falling back to the default keymap)",
        err.brief()
    )) {
        log::error!("failed to queue the config-failure message: {queue_err}");
    }
}

/// Restore the workspace's session and open the requested file, then run the
/// chosen client to completion. A `mirror` client attaches to another client's
/// view, so it restores nothing. Returns whether the client ended cleanly.
fn run_client(mut client: Client, ui: Ui, file: Option<Utf8PathBuf>, mirror: bool) -> bool {
    // Do this before the first paint (one render per input, so tick to fold the
    // load into the cache). A load error surfaces in the message area; the
    // editor still opens on an empty buffer. One command restores and opens the
    // file because the tick returns at the first render, before a parked command
    // finishes: a separate `edit` would race the restore
    // (docs/workspaces_sessions.org). This blocking tick is safe for the GUI
    // too: its forwarder thread only starts inside `iota_gui::run`.
    if mirror {
        if let Some(file) = file {
            let _ = client.execute_command("edit", vec![file.to_string()]);
            let _ = client.tick();
        }
    } else {
        let began = std::time::Instant::now();
        let args = file.map(|file| vec![file.to_string()]).unwrap_or_default();
        let _ = client.execute_command("session-restore", args);
        let _ = client.tick();
        iota_server::stats::note("restore", began);
    }

    let ended =
        match ui {
            Ui::Debug => {
                let stdin = io::stdin();
                let stdout = io::stdout();
                iota_debug_client::run(&mut client, stdin.lock(), stdout.lock())
                    .map_err(|err| format!("client i/o error: {err}"))
            }
            Ui::Tui(options) => iota_tui::run(&mut client, options)
                .map_err(|err| format!("client i/o error: {err}")),
            Ui::Gui(options) => iota_gui::run(&mut client, options)
                .map_err(|err| format!("gui client error: {err}")),
        };
    if let Err(err) = &ended {
        log::error!("{err}");
    }
    ended.is_ok()
}

/// The socket path shared by `--mode daemon` and `--mode connect`. Tagged by
/// the real uid so a shared `/tmp` fallback is per-user.
fn socket_path() -> String {
    iota_protocol::resolve_socket_path(
        std::env::var("IOTA_SOCKET").ok().as_deref(),
        std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
        iota_protocol::current_uid(),
    )
}
