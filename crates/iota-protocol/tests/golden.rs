//! Golden-message corpus: pins the MessagePack wire format (DESIGN §6.4).
//!
//! Each test encodes a representative message and compares the bytes against
//! a pinned hex string. A failure means the wire format changed: before the
//! Phase 5 freeze that may be intentional — update the pin from the hex the
//! assertion prints — but after the freeze it is a compatibility break and
//! needs a protocol version bump instead.
//!
//! Decoding is also checked (pin → message), so the corpus catches asymmetric
//! codec changes and stale pins alike.

#![allow(clippy::unwrap_used)]

use iota_protocol::{
    ClientNotification, ClientRequest, CursorMarker, FromClient, FromServer, HelloResult, KeyCode,
    KeyEvent, LineUpdate, Modifiers, PROTOCOL_VERSION, RequestId, Rgb, ServerNotification,
    ServerResponse, Style, StyleId, StyleTableUpdate, StyledSpan, ViewDelta, ViewId, ViewSnapshot,
    decode, encode,
};

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn from_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect()
}

/// Assert `message` encodes to exactly `pinned` hex and decodes back from it.
fn assert_golden<T>(message: &T, pinned: &str)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let encoded = encode(message).unwrap();
    assert_eq!(
        to_hex(&encoded),
        pinned,
        "wire format changed for {message:?}\nactual hex: {}",
        to_hex(&encoded)
    );
    let decoded: T = decode(&from_hex(pinned)).unwrap();
    assert_eq!(&decoded, message);
}

#[test]
fn hello_request() {
    assert_golden(
        &FromClient::Request {
            id: RequestId(1),
            request: ClientRequest::Hello {
                client_name: "golden".to_owned(),
                version: PROTOCOL_VERSION,
            },
        },
        "81a752657175657374920181a548656c6c6f92a6676f6c64656e920001",
    );
}

#[test]
fn key_notification() {
    assert_golden(
        &FromClient::Notification(ClientNotification::Key(KeyEvent::new(
            KeyCode::Char('x'),
            Modifiers {
                ctrl: true,
                ..Modifiers::NONE
            },
        ))),
        "81ac4e6f74696669636174696f6e81a34b65799281a443686172a17894c3c2c2c2",
    );
}

#[test]
fn text_input_notification() {
    assert_golden(
        &FromClient::Notification(ClientNotification::TextInput {
            text: "a".to_owned(),
        }),
        "81ac4e6f74696669636174696f6e81a954657874496e70757491a161",
    );
}

#[test]
fn hello_response() {
    assert_golden(
        &FromServer::Response {
            id: RequestId(1),
            result: Ok(ServerResponse::Hello(HelloResult {
                server_name: "iota".to_owned(),
                version: PROTOCOL_VERSION,
            })),
        },
        "81a8526573706f6e7365920181a24f6b81a548656c6c6f92a4696f7461920001",
    );
}

#[test]
fn style_table_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::StyleTable(StyleTableUpdate {
            entries: vec![(StyleId(0), Style::default())],
        })),
        "81ac4e6f74696669636174696f6e81aa5374796c655461626c659191920095c0c0c2c2c2",
    );
}

#[test]
fn view_delta_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::ViewDelta(ViewDelta {
            view: ViewId(0),
            version: 1,
            scroll: None,
            truncate: None,
            lines: vec![LineUpdate {
                line: 0,
                spans: vec![StyledSpan {
                    text: "a".to_owned(),
                    style: StyleId(0),
                }],
            }],
            cursors: vec![CursorMarker {
                line: 0,
                column: 1,
                primary: true,
            }],
        })),
        "81ac4e6f74696669636174696f6e81a95669657744656c7461960001c0c09192009192a1610091930001c3",
    );
}

/// TS-3: a palette extension carrying a real color — the shape the server
/// pushes when highlight styles are interned.
#[test]
fn styled_style_table_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::StyleTable(StyleTableUpdate {
            entries: vec![(
                StyleId(1),
                Style {
                    fg: Some(Rgb {
                        r: 0xc6,
                        g: 0x78,
                        b: 0xdd,
                    }),
                    bg: None,
                    bold: false,
                    italic: true,
                    underline: false,
                },
            )],
        })),
        "81ac4e6f74696669636174696f6e81aa5374796c655461626c65919192019593ccc678ccddc0c2c3c2",
    );
}

/// TS-3: a delta whose line carries multiple styled runs.
#[test]
fn highlighted_view_delta_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::ViewDelta(ViewDelta {
            view: ViewId(0),
            version: 2,
            scroll: None,
            truncate: None,
            lines: vec![LineUpdate {
                line: 0,
                spans: vec![
                    StyledSpan {
                        text: "fn".to_owned(),
                        style: StyleId(1),
                    },
                    StyledSpan {
                        text: " ".to_owned(),
                        style: StyleId(0),
                    },
                    StyledSpan {
                        text: "main".to_owned(),
                        style: StyleId(2),
                    },
                ],
            }],
            cursors: vec![CursorMarker {
                line: 0,
                column: 7,
                primary: true,
            }],
        })),
        "81ac4e6f74696669636174696f6e81a95669657744656c7461960002c0c09192009392a2666e0192a1200092a46d61696e0291930007c3",
    );
}

#[test]
fn view_snapshot_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::ViewSnapshot(ViewSnapshot {
            view: ViewId(0),
            version: 0,
            top_line: 0,
            lines: vec![LineUpdate {
                line: 0,
                spans: Vec::new(),
            }],
            cursors: vec![CursorMarker {
                line: 0,
                column: 0,
                primary: true,
            }],
        })),
        "81ac4e6f74696669636174696f6e81ac56696577536e617073686f74950000009192009091930000c3",
    );
}
