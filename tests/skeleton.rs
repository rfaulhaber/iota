//! End-to-end walking-skeleton tests: drive the real client over the real
//! transport against the real server, headlessly (decision #17).
#![allow(clippy::unwrap_used)]

use std::cell::RefCell;
use std::io;
use std::rc::Rc;
use std::thread;

use iota_client::Client;
use iota_protocol::in_process;
use iota_server::Server;

#[test]
fn type_and_render_through_the_protocol() {
    let (client_transport, server_transport) = in_process();
    let server = thread::spawn(move || Server::new().unwrap().run(server_transport));

    let mut client = Client::connect(client_transport, "test").unwrap();
    client.send_text("hello world").unwrap();
    client.tick().unwrap();

    let (_, view) = client.primary_view().unwrap();
    assert_eq!(view.line_text(0), "hello world");
    assert_eq!(view.primary_cursor().unwrap().column, 11);

    client.goodbye().unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn save_writes_the_buffer_to_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("scratch.txt");
    let path_str = path.to_str().unwrap().to_owned();

    let (client_transport, server_transport) = in_process();
    let server = thread::spawn(move || Server::new().unwrap().run(server_transport));

    let mut client = Client::connect(client_transport, "test").unwrap();
    client.send_text("persisted").unwrap();
    client.tick().unwrap();
    client.execute_command("save", vec![path_str]).unwrap();
    // Two renders: the input segment's (the save demotes at the write,
    // AL2-3), then the resumed segment's, whose preceding StatusUpdate
    // carries the result over the doorbell.
    client.tick().unwrap();
    client.tick().unwrap();

    assert!(
        client.status().starts_with("wrote"),
        "unexpected status: {}",
        client.status()
    );
    let contents = fs_err::read(&path).unwrap();
    assert_eq!(contents, b"persisted");

    client.goodbye().unwrap();
    server.join().unwrap().unwrap();
}

#[test]
fn newline_then_edit_spans_two_lines() {
    let (client_transport, server_transport) = in_process();
    let server = thread::spawn(move || Server::new().unwrap().run(server_transport));

    let mut client = Client::connect(client_transport, "test").unwrap();
    client.send_text("first\nsecond").unwrap();
    client.tick().unwrap();

    let (_, view) = client.primary_view().unwrap();
    assert_eq!(view.line_text(0), "first");
    assert_eq!(view.line_text(1), "second");
    let cursor = view.primary_cursor().unwrap();
    assert_eq!((cursor.line, cursor.column), (1, 6));

    client.goodbye().unwrap();
    server.join().unwrap().unwrap();
}

/// The output of a debug client, kept for a look at it afterwards.
#[derive(Clone, Default)]
struct Printed(Rc<RefCell<Vec<u8>>>);

impl io::Write for Printed {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Detaching puts the client's own view in front of it alone, also when that
/// was half of the split it leaves.
#[test]
fn a_debug_client_that_detaches_from_a_split_prints_its_whole_window() {
    let (client_transport, server_transport) = in_process();
    let server = thread::spawn(move || {
        let server = Server::new().unwrap();
        server
            .load_config(
                r#"iota.command.define("fill", function(ctx)
                     ctx.view:buffer():insert(0, ("text\n"):rep(200))
                     ctx.view:set_selections({ { anchor = 0, head = 0 } })
                   end)"#,
            )
            .unwrap();
        server.run(server_transport)
    });

    let mut client = Client::connect(client_transport, "test").unwrap();
    let script = format!(
        ":cmd fill\n:cmd split\n:detach\n{}:q\n",
        ":down\n".repeat(15)
    );
    let printed = Printed::default();
    iota_debug_client::run(&mut client, io::Cursor::new(script), printed.clone()).unwrap();
    server.join().unwrap().unwrap();

    let printed = String::from_utf8(printed.0.borrow().clone()).unwrap();
    // How many lines each print shows, and whether the caret's is among them.
    let frames: Vec<(usize, bool)> = printed
        .split("── iota")
        .skip(1)
        .map(|frame| {
            let lines = || frame.lines().filter(|line| line.contains('│'));
            (lines().count(), lines().any(|line| line.starts_with('>')))
        })
        .collect();
    assert_eq!((frames[1], frames[2]), ((24, true), (11, true)));
    // A split sends two renders, and the second can still be in the queue when
    // the detach waits for its own, so the frame it prints is left out.
    assert_eq!(frames[4..], [(24, true); 16]);
}
