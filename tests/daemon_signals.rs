//! What a signal does to a daemon, against the real binary: a handler is
//! process-wide, so no in-process test can cover it.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::panic)]

use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use iota_client::Client;

struct Daemon {
    dir: tempfile::TempDir,
    child: Child,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    fn start() -> Self {
        Self::start_under(Command::new(env!("CARGO_BIN_EXE_iota")))
    }

    /// Start with `command`, to which the daemon's arguments are added.
    fn start_under(mut command: Command) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["config", "project/.git"] {
            fs_err::create_dir_all(dir.path().join(sub)).unwrap();
        }
        let child = command
            .args(["--mode", "daemon"])
            .current_dir(dir.path().join("project"))
            .env("IOTA_CONFIG", dir.path().join("config"))
            .env("IOTA_STATE", dir.path().join("state"))
            .env("IOTA_SOCKET", dir.path().join("run/s.sock"))
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        Self { dir, child }
    }

    fn socket(&self) -> String {
        self.dir.path().join("run/s.sock").to_str().unwrap().into()
    }

    fn connect(&self) -> Client {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            match iota_protocol::connect(&self.socket()) {
                Ok(transport) => return Client::connect(transport, "test").unwrap(),
                Err(err) if Instant::now() > deadline => panic!("no daemon: {err}"),
                Err(_) => std::thread::park_timeout(Duration::from_millis(20)),
            }
        }
    }

    fn signal(&self, name: &str) {
        let sent = Command::new("kill")
            .args(["-s", name, &self.child.id().to_string()])
            .status()
            .unwrap();
        assert!(sent.success());
    }

    fn exit_within(&mut self, limit: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::park_timeout(Duration::from_millis(20));
        }
        None
    }

    /// The text of every file in the state directory's `sub`, joined.
    fn state(&self, sub: &str) -> String {
        let Ok(entries) = fs_err::read_dir(self.dir.path().join("state").join(sub)) else {
            return String::new();
        };
        entries
            .map(|entry| fs_err::read_to_string(entry.unwrap().path()).unwrap())
            .collect()
    }
}

/// Tick until `done`, since a command that opens a file renders before and
/// after the load.
fn tick_until(client: &mut Client, done: impl Fn(&Client) -> bool) {
    while !done(client) {
        client.tick().unwrap();
    }
}

fn shows(client: &Client, text: &str) -> bool {
    client
        .primary_view()
        .is_some_and(|(_, view)| view.line_text(0).contains(text))
}

/// Typing that no journal timer has had time to write survives, and the
/// session is saved.
#[test]
fn a_signal_stops_a_daemon_and_keeps_its_work() {
    for name in ["TERM", "INT", "HUP"] {
        let mut daemon = Daemon::start();
        let file = daemon.dir.path().join("project/notes.txt");
        fs_err::write(&file, "on disk\n").unwrap();
        let mut client = daemon.connect();
        client
            .execute_command("edit", vec![file.to_str().unwrap().into()])
            .unwrap();
        tick_until(&mut client, |client| shows(client, "on disk"));
        client.send_text("just typed ").unwrap();
        tick_until(&mut client, |client| shows(client, "just typed"));
        daemon.signal(name);

        let status = daemon
            .exit_within(Duration::from_secs(20))
            .unwrap_or_else(|| panic!("SIG{name}: still running"));
        assert!(status.success(), "SIG{name}: {status}");
        assert!(
            daemon.state("journal").contains("just typed on disk"),
            "SIG{name}"
        );
        assert!(daemon.state("sessions").contains("notes.txt"), "SIG{name}");
        assert!(!fs_err::exists(daemon.socket()).unwrap(), "SIG{name}");
        assert_eq!(fs_err::read_to_string(&file).unwrap(), "on disk\n");
    }
}

/// The last client's windows are still in the session of a daemon that is
/// stopped after everyone has left.
#[test]
fn a_daemon_stopped_with_no_clients_keeps_the_last_layout() {
    let mut daemon = Daemon::start();
    let file = daemon.dir.path().join("project/notes.txt");
    fs_err::write(&file, "on disk\n").unwrap();
    let mut client = daemon.connect();
    client
        .execute_command("edit", vec![file.to_str().unwrap().into()])
        .unwrap();
    tick_until(&mut client, |client| shows(client, "on disk"));
    client.execute_command("split", vec![]).unwrap();
    tick_until(&mut client, |client| {
        client
            .layout()
            .is_some_and(|layout| layout.windows.len() == 2)
    });
    client.goodbye().unwrap();
    drop(client);

    let deadline = Instant::now() + Duration::from_secs(20);
    while !daemon.state("sessions").contains("layout") {
        assert!(Instant::now() < deadline, "the detach saved no layout");
        std::thread::park_timeout(Duration::from_millis(20));
    }
    daemon.signal("TERM");
    let status = daemon.exit_within(Duration::from_secs(20)).unwrap();
    assert!(status.success(), "{status}");
    let session = daemon.state("sessions");
    assert!(session.contains("layout"), "{session}");
}

/// A signal the daemon was started to ignore, as `nohup` does with SIGHUP,
/// stays ignored.
#[test]
fn an_ignored_signal_stays_ignored() {
    let mut shell = Command::new("sh");
    shell.args([
        "-c",
        r#"trap '' HUP; exec "$0" "$@""#,
        env!("CARGO_BIN_EXE_iota"),
    ]);
    let mut daemon = Daemon::start_under(shell);
    drop(daemon.connect());
    daemon.signal("HUP");
    assert_eq!(daemon.exit_within(Duration::from_millis(500)), None);
    daemon.signal("TERM");
    let status = daemon.exit_within(Duration::from_secs(20)).unwrap();
    assert!(status.success(), "{status}");
}
