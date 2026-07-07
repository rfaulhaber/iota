//! The iota walking skeleton (decision #17).
//!
//! Runs the server and a client in one process, wired by the in-process
//! transport. This is the one place allowed to see both worlds — `iota-core`
//! (to build the [`Editor`]) and the client crates — because embedding both
//! ends *is* what in-process transport means. When the server moves out of
//! process (Phase 4), this binary keeps only the client half and connects over
//! a socket instead; nothing else changes (Protocol Discipline).
//!
//! Default: the interactive [`iota_tui`] terminal client. `--debug` selects the
//! crude line-oriented [`iota_debug_client`] REPL (a protocol test harness). A
//! non-flag argument (`iota <file>`) is opened via the `edit` command once
//! connected.

use std::io;
use std::thread;

use iota_protocol::in_process;
use iota_server::Server;

fn main() {
    env_logger::init();

    let mut debug = false;
    let mut file: Option<String> = None;
    for arg in std::env::args().skip(1) {
        if arg == "--debug" {
            debug = true;
        } else if !arg.starts_with('-') && file.is_none() {
            file = Some(arg);
        }
    }

    let (client_transport, server_transport) = in_process();

    // The user's init.lua chooses packages (E-4). Resolve the config dir from the
    // environment before spawning so the read happens once.
    let config_dir = iota_server::resolve_config_dir(
        std::env::var("IOTA_CONFIG").ok().as_deref(),
        std::env::var("XDG_CONFIG_HOME").ok().as_deref(),
        std::env::var("HOME").ok().as_deref(),
    );

    let server = thread::spawn(move || match Server::new() {
        Ok(server) => {
            // Load the user's init.lua if present (it `require`s the packages it
            // wants). With no config, fall back to the vim package so the demo
            // binary stays usable out of the box — the binary's zero-config
            // default, not the library's (which is paradigm-neutral).
            let loaded = match &config_dir {
                Some(dir) => server.load_user_config(dir).unwrap_or_else(|err| {
                    log::error!("failed to load config from {dir}: {err}");
                    false
                }),
                None => false,
            };
            if !loaded && let Err(err) = server.enable_vim_bindings() {
                log::error!("failed to load vim bindings: {err}");
            }
            if let Err(err) = server.run(server_transport) {
                log::error!("server stopped: {err}");
            }
        }
        Err(err) => log::error!("server failed to start: {err}"),
    });

    let mut client = match iota_client::Client::connect(client_transport, "debug-client") {
        Ok(client) => client,
        Err(err) => {
            log::error!("failed to connect: {err}");
            return;
        }
    };

    // Open the requested file before the first paint (one render per input, so
    // tick to fold the load into the cache). A load error surfaces in the
    // message area; the editor still opens on an empty buffer.
    if let Some(file) = file {
        let _ = client.execute_command("edit", vec![file]);
        let _ = client.tick();
    }

    let result = if debug {
        let stdin = io::stdin();
        let stdout = io::stdout();
        iota_debug_client::run(&mut client, stdin.lock(), stdout.lock())
    } else {
        iota_tui::run(&mut client)
    };
    if let Err(err) = result {
        log::error!("client i/o error: {err}");
    }

    let _ = server.join();
}
