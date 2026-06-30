//! The iota walking skeleton (decision #17).
//!
//! Runs the server and the crude debug client in one process, wired by the
//! in-process transport. This is the one place allowed to see both worlds —
//! `iota-core` (to build the [`Editor`]) and the client crates — because
//! embedding both ends *is* what in-process transport means. When the server
//! moves out of process (Phase 4), this binary keeps only the client half and
//! connects over a socket instead; nothing else changes (Protocol Discipline).

use std::io;
use std::thread;

use iota_protocol::in_process;
use iota_server::Server;

fn main() {
    env_logger::init();

    let (client_transport, server_transport) = in_process();

    let server = thread::spawn(move || match Server::new() {
        Ok(server) => {
            // The demo binary opts into the vim package so normal-mode editing
            // (operators, `dd`, word motions) is reachable; the library default
            // is paradigm-neutral. Eventually the user's init.lua chooses.
            if let Err(err) = server.enable_vim_bindings() {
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

    let stdin = io::stdin();
    let stdout = io::stdout();
    if let Err(err) = iota_debug_client::run(&mut client, stdin.lock(), stdout.lock()) {
        log::error!("client i/o error: {err}");
    }

    let _ = server.join();
}
