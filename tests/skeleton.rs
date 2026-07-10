//! End-to-end walking-skeleton tests: drive the real client over the real
//! transport against the real server, headlessly (decision #17).
#![allow(clippy::unwrap_used)]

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
