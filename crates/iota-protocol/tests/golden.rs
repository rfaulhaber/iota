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
    ClientNotification, ClientRequest, ClientResponse, CursorMarker, CursorShape, CursorStyle,
    FromClient, FromServer, HelloResult, KeyCode, KeyEvent, Layout, LineHint, LineUpdate,
    Modifiers, MouseButton, MouseEvent, MouseKind, PROTOCOL_VERSION, Panel, PanelAnchor, PanelRow,
    Place, ProtocolError, ProtocolVersion, RequestId, Rgb, ServerNotification, ServerRequest,
    ServerResponse, Style, StyleId, StyleTableUpdate, StyledSpan, UnderlineKind, ViewDelta,
    ViewHint, ViewId, ViewInfo, ViewSnapshot, Window, WindowId, decode, encode,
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
        "81a752657175657374920181a548656c6c6f92a6676f6c64656e920300",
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
        "81a8526573706f6e7365920181a24f6b81a548656c6c6f92a4696f7461920300",
    );
}

#[test]
fn style_table_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::StyleTable(StyleTableUpdate {
            entries: vec![(StyleId(0), Style::default())],
        })),
        "81ac4e6f74696669636174696f6e81aa5374796c655461626c659191920098c0c0c2c2c0c0c200",
    );
}

#[test]
fn view_delta_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::ViewDelta(ViewDelta {
            view: ViewId(0),
            version: 1,
            place: Place::default(),
            truncate: None,
            lines: vec![LineUpdate {
                line: 0,
                spans: vec![StyledSpan {
                    text: "a".to_owned(),
                    style: StyleId(0),
                }],
                hints: Vec::new(),
            }],
            cursors: vec![CursorMarker {
                line: 0,
                column: 1,
                primary: true,
            }],
        })),
        "81ac4e6f74696669636174696f6e81a95669657744656c7461960001950000c20000c09193009192a161009091930001c3",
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
                    underline: None,
                    underline_color: None,
                    strikethrough: false,
                    attrs: 0,
                },
            )],
        })),
        "81ac4e6f74696669636174696f6e81aa5374796c655461626c65919192019893ccc678ccddc0c2c3c0c0c200",
    );
}

/// GC-P: the GU-1 widening — an undercurl with its own color (the diagnostics
/// squiggle shape) and a double-underlined strikethrough entry, pinning the
/// [`UnderlineKind`] variant encoding.
#[test]
fn widened_style_table_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::StyleTable(StyleTableUpdate {
            entries: vec![
                (
                    StyleId(2),
                    Style {
                        fg: None,
                        bg: None,
                        bold: false,
                        italic: false,
                        underline: Some(UnderlineKind::Curl),
                        underline_color: Some(Rgb {
                            r: 0xe0,
                            g: 0x6c,
                            b: 0x75,
                        }),
                        strikethrough: false,
                        attrs: 0,
                    },
                ),
                (
                    StyleId(3),
                    Style {
                        fg: None,
                        bg: None,
                        bold: false,
                        italic: false,
                        underline: Some(UnderlineKind::Double),
                        underline_color: None,
                        strikethrough: true,
                        attrs: 0,
                    },
                ),
            ],
        })),
        "81ac4e6f74696669636174696f6e81aa5374796c655461626c659192920298c0c0c2c2a44375726c93cce06c75c200920398c0c0c2c2a6446f75626c65c0c300",
    );
}

/// TS-3: a delta whose line carries multiple styled runs.
#[test]
fn highlighted_view_delta_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::ViewDelta(ViewDelta {
            view: ViewId(0),
            version: 2,
            place: Place::default(),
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
                hints: Vec::new(),
            }],
            cursors: vec![CursorMarker {
                line: 0,
                column: 7,
                primary: true,
            }],
        })),
        "81ac4e6f74696669636174696f6e81a95669657744656c7461960002950000c20000c09193009392a2666e0192a1200092a46d61696e029091930007c3",
    );
}

#[test]
fn view_snapshot_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::ViewSnapshot(ViewSnapshot {
            view: ViewId(0),
            version: 0,
            place: Place::default(),
            lines: vec![LineUpdate {
                line: 0,
                spans: Vec::new(),
                hints: Vec::new(),
            }],
            cursors: vec![CursorMarker {
                line: 0,
                column: 0,
                primary: true,
            }],
        })),
        "81ac4e6f74696669636174696f6e81ac56696577536e617073686f74950000950000c20000919300909091930000c3",
    );
}

// ── ServerNotification: remaining catalog variants (P4-28) ─────────

#[test]
fn status_update_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::StatusUpdate {
            text: "-- INSERT --".to_owned(),
        }),
        "81ac4e6f74696669636174696f6e81ac53746174757355706461746591ac2d2d20494e53455254202d2d",
    );
}

#[test]
fn message_area_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::MessageArea {
            text: "written".to_owned(),
        }),
        "81ac4e6f74696669636174696f6e81ab4d6573736167654172656191a77772697474656e",
    );
}

#[test]
fn mode_changed_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::ModeChanged {
            view: ViewId(1),
            mode: "insert".to_owned(),
        }),
        "81ac4e6f74696669636174696f6e81ab4d6f64654368616e6765649201a6696e73657274",
    );
}

#[test]
fn cursor_style_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::CursorStyle {
            view: ViewId(1),
            style: CursorStyle {
                shape: CursorShape::Bar,
                blink: false,
            },
        }),
        "81ac4e6f74696669636174696f6e81ab437572736f725374796c65920192a3426172c2",
    );
}

#[test]
fn layout_update_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::LayoutUpdate(Layout {
            windows: vec![Window {
                id: WindowId(0),
                view: ViewId(0),
                x: 0,
                y: 0,
                width: 80,
                height: 24,
            }],
            focused: ViewId(0),
        })),
        "81ac4e6f74696669636174696f6e81ac4c61796f757455706461746592919600000000501800",
    );
}

#[test]
fn view_info_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::ViewInfo(ViewInfo {
            view: ViewId(1),
            path: Some("/tmp/example.txt".to_owned()),
            name: None,
            hints: Vec::new(),
        })),
        "81ac4e6f74696669636174696f6e81a856696577496e666f9401b02f746d702f6578616d706c652e747874c090",
    );
}

// The first post-freeze additions (CP-1, (2,0) → (2,1)): both anchor
// variants pinned from day one — `EchoArea` is unused until the
// commandline site (CS-4), but anchors encode positionally-adjacent enum
// data and a late variant would break exhaustive clients (the GU-1
// lesson).

#[test]
fn panel_update_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::PanelUpdate(Panel {
            view: ViewId(1),
            serial: 6,
            anchor: PanelAnchor::Text { line: 4, col: 2 },
            rows: vec![
                PanelRow {
                    spans: vec![StyledSpan {
                        text: "hello".to_owned(),
                        style: StyleId(7),
                    }],
                    hints: Vec::new(),
                },
                PanelRow {
                    spans: vec![StyledSpan {
                        text: "help".to_owned(),
                        style: StyleId(8),
                    }],
                    hints: Vec::new(),
                },
            ],
            selected: Some(1),
        })),
        "81ac4e6f74696669636174696f6e81ab50616e656c55706461746595010681a45465787492040292929192a568656c6c6f0790929192a468656c70089001",
    );
}

#[test]
fn panel_update_echo_area_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::PanelUpdate(Panel {
            view: ViewId(0),
            serial: 0,
            anchor: PanelAnchor::EchoArea,
            rows: vec![PanelRow {
                spans: vec![StyledSpan {
                    text: "edit".to_owned(),
                    style: StyleId(7),
                }],
                hints: Vec::new(),
            }],
            selected: None,
        })),
        "81ac4e6f74696669636174696f6e81ab50616e656c557064617465950000a84563686f4172656191929192a4656469740790c0",
    );
}

#[test]
fn panel_close_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::PanelClose { view: ViewId(1) }),
        "81ac4e6f74696669636174696f6e81aa50616e656c436c6f73659101",
    );
}

#[test]
fn shutdown_notification() {
    assert_golden(
        &FromServer::Notification(ServerNotification::Shutdown),
        "81ac4e6f74696669636174696f6ea853687574646f776e",
    );
}

// ── ServerRequest: server-initiated requests (P4-21/22) ────────────

#[test]
fn prompt_request() {
    assert_golden(
        &FromServer::Request {
            id: RequestId(1),
            request: ServerRequest::Prompt {
                message: "File: ".to_owned(),
                default: None,
            },
        },
        "81a752657175657374920181a650726f6d707492a646696c653a20c0",
    );
}

#[test]
fn clipboard_read_request() {
    assert_golden(
        &FromServer::Request {
            id: RequestId(1),
            request: ServerRequest::ClipboardRead {
                register: Some("+".to_owned()),
            },
        },
        "81a752657175657374920181ad436c6970626f6172645265616491a12b",
    );
}

#[test]
fn clipboard_write_request() {
    assert_golden(
        &FromServer::Request {
            id: RequestId(1),
            request: ServerRequest::ClipboardWrite {
                register: Some("+".to_owned()),
                text: "hello\n".to_owned(),
            },
        },
        "81a752657175657374920181ae436c6970626f617264577269746592a12ba668656c6c6f0a",
    );
}

// ── ClientResponse: replies to ServerRequest ────────────────────────

#[test]
fn prompt_response_answered() {
    assert_golden(
        &FromClient::Response {
            id: RequestId(1),
            response: ClientResponse::Prompt {
                answer: Some("a.txt".to_owned()),
            },
        },
        "81a8526573706f6e7365920181a650726f6d707491a5612e747874",
    );
}

#[test]
fn prompt_response_cancelled() {
    assert_golden(
        &FromClient::Response {
            id: RequestId(1),
            response: ClientResponse::Prompt { answer: None },
        },
        "81a8526573706f6e7365920181a650726f6d707491c0",
    );
}

#[test]
fn clipboard_response() {
    assert_golden(
        &FromClient::Response {
            id: RequestId(1),
            response: ClientResponse::Clipboard {
                text: Some("hello\n".to_owned()),
            },
        },
        "81a8526573706f6e7365920181a9436c6970626f61726491a668656c6c6f0a",
    );
}

#[test]
fn ack_response() {
    assert_golden(
        &FromClient::Response {
            id: RequestId(1),
            response: ClientResponse::Ack,
        },
        "81a8526573706f6e73659201a341636b",
    );
}

// ── ClientRequest: AttachView + its ServerResponse ──────────────────

#[test]
fn attach_view_request() {
    assert_golden(
        &FromClient::Request {
            id: RequestId(1),
            request: ClientRequest::AttachView { view: ViewId(3) },
        },
        "81a752657175657374920181aa417474616368566965779103",
    );
}

#[test]
fn attach_view_response() {
    assert_golden(
        &FromServer::Response {
            id: RequestId(1),
            result: Ok(ServerResponse::AttachView { view: ViewId(3) }),
        },
        "81a8526573706f6e7365920181a24f6b81aa417474616368566965779103",
    );
}

// ── ClientNotification: remaining catalog variants (P4-28) ─────────

#[test]
fn detach_view_notification() {
    assert_golden(
        &FromClient::Notification(ClientNotification::DetachView { view: ViewId(2) }),
        "81ac4e6f74696669636174696f6e81aa446574616368566965779102",
    );
}

#[test]
fn goodbye_notification() {
    assert_golden(
        &FromClient::Notification(ClientNotification::Goodbye),
        "81ac4e6f74696669636174696f6ea7476f6f64627965",
    );
}

#[test]
fn execute_command_notification() {
    assert_golden(
        &FromClient::Notification(ClientNotification::ExecuteCommand {
            command: "edit".to_owned(),
            args: vec!["a.txt".to_owned()],
        }),
        "81ac4e6f74696669636174696f6e81ae45786563757465436f6d6d616e6492a46564697491a5612e747874",
    );
}

#[test]
fn resize_notification() {
    assert_golden(
        &FromClient::Notification(ClientNotification::Resize {
            width: 80,
            height: 24,
        }),
        "81ac4e6f74696669636174696f6e81a6526573697a65925018",
    );
}

#[test]
fn viewport_moved_notification() {
    assert_golden(
        &FromClient::Notification(ClientNotification::ViewportMoved {
            view: ViewId(0),
            serial: 2,
            version: 7,
            placement: 1,
            first_line: 3,
            line_count: 24,
            by_user: true,
        }),
        "81ac4e6f74696669636174696f6e81ad56696577706f72744d6f76656497000207010318c3",
    );
}

#[test]
fn mouse_notification() {
    assert_golden(
        &FromClient::Notification(ClientNotification::Mouse(MouseEvent {
            kind: MouseKind::Press(MouseButton::Left),
            view: ViewId(5),
            line: 70_000,
            col: 5,
            modifiers: Modifiers::NONE,
        })),
        "81ac4e6f74696669636174696f6e81a54d6f7573659581a55072657373a44c65667405ce000111700594c2c2c2c2",
    );
}

// ── Hints and places (docs/display.org DV-2) ───────────────────────

#[test]
fn line_update_with_hints() {
    assert_golden(
        &LineUpdate {
            line: 3,
            spans: vec![StyledSpan {
                text: "added".to_owned(),
                style: StyleId(1),
            }],
            hints: vec![
                LineHint::Fill(StyleId(7)),
                LineHint::Sign(StyledSpan {
                    text: "+".to_owned(),
                    style: StyleId(3),
                }),
            ],
        },
        "93039192a56164646564019281a446696c6c0781a45369676e92a12b03",
    );
}

/// What an ordinary file's line costs: one byte for the empty hint list.
#[test]
fn line_update_without_hints() {
    assert_golden(
        &LineUpdate {
            line: 3,
            spans: vec![StyledSpan {
                text: "plain".to_owned(),
                style: StyleId(1),
            }],
            hints: Vec::new(),
        },
        "93039192a5706c61696e0190",
    );
}

#[test]
fn view_info_with_a_name_and_hints() {
    assert_golden(
        &FromServer::Notification(ServerNotification::ViewInfo(ViewInfo {
            view: ViewId(1),
            path: None,
            name: Some("results".to_owned()),
            hints: vec![ViewHint::NoLineNumbers, ViewHint::Wrap, ViewHint::CellGrid],
        })),
        "81ac4e6f74696669636174696f6e81a856696577496e666f9401c0a7726573756c747393ad4e6f4c696e654e756d62657273a457726170a843656c6c47726964",
    );
}

#[test]
fn dim_and_reverse_style() {
    let style = Style {
        attrs: 3,
        ..Style::default()
    };
    assert!(style.dim() && style.reverse());
    assert_golden(
        &FromServer::Notification(ServerNotification::StyleTable(StyleTableUpdate {
            entries: vec![(StyleId(4), style)],
        })),
        "81ac4e6f74696669636174696f6e81aa5374796c655461626c659191920498c0c0c2c2c0c0c203",
    );
}

const SCROLLED: Place = Place {
    top_line: 4,
    placement: 2,
    following: false,
    report: 9,
    lines: 300,
};

#[test]
fn view_snapshot_carries_its_place() {
    assert_golden(
        &FromServer::Notification(ServerNotification::ViewSnapshot(ViewSnapshot {
            view: ViewId(0),
            version: 1,
            place: SCROLLED,
            lines: Vec::new(),
            cursors: Vec::new(),
        })),
        "81ac4e6f74696669636174696f6e81ac56696577536e617073686f74950001950402c209cd012c9090",
    );
}

#[test]
fn view_delta_carries_its_place() {
    assert_golden(
        &FromServer::Notification(ServerNotification::ViewDelta(ViewDelta {
            view: ViewId(0),
            version: 1,
            place: SCROLLED,
            truncate: None,
            lines: Vec::new(),
            cursors: Vec::new(),
        })),
        "81ac4e6f74696669636174696f6e81a95669657744656c7461960001950402c209cd012cc09090",
    );
}

#[test]
fn panel_click_notification() {
    assert_golden(
        &FromClient::Notification(ClientNotification::PanelClick {
            view: ViewId(1),
            serial: 6,
            row: 2,
            col: 5,
            kind: MouseKind::Press(MouseButton::Left),
            modifiers: Modifiers::NONE,
        }),
        "81ac4e6f74696669636174696f6e81aa50616e656c436c69636b960106020581a55072657373a44c65667494c2c2c2c2",
    );
}

// ── Error responses ──────────────────────────────────────────────────

#[test]
fn bad_request_error_response() {
    assert_golden(
        &FromServer::Response {
            id: RequestId(1),
            result: Err(ProtocolError::BadRequest("nope".to_owned())),
        },
        "81a8526573706f6e7365920181a345727281aa42616452657175657374a46e6f7065",
    );
}

#[test]
fn incompatible_version_error_response() {
    assert_golden(
        &FromServer::Response {
            id: RequestId(1),
            result: Err(ProtocolError::IncompatibleVersion {
                server: PROTOCOL_VERSION,
                client: ProtocolVersion::new(1, 0),
            }),
        },
        "81a8526573706f6e7365920181a345727281b3496e636f6d70617469626c6556657273696f6e92920300920100",
    );
}

// ── Corpus digest (G5-5) ─────────────────────────────────────────────

/// Self-scans this file for the pinned hex literals and checks their FNV-1a
/// 64 digest against [`iota_protocol::GOLDEN_CORPUS_DIGEST`].
///
/// This is what arms the corpus: without it, an edited pin and a broken
/// codec both just look like a failing `cargo test`, indistinguishable from
/// each other and from an intentional pre-freeze update. With it, any pin
/// edit — deliberate or accidental — also fails *this* test, and the only
/// way to make it pass again is to update `GOLDEN_CORPUS_DIGEST` in
/// `version.rs`, the file that states the freeze policy and whose
/// `PROTOCOL_VERSION` the change must justify.
#[test]
fn corpus_digest_is_pinned_beside_the_version() {
    const SOURCE: &str = include_str!("golden.rs");

    // Pins are the only string literals here that are hex-only, even length,
    // and at least 16 characters — test names and message strings all fail
    // one of those tests. Splitting on '"' works because no pin (or any
    // other string literal in this file) contains an escaped quote.
    let pins: Vec<&str> = SOURCE
        .split('"')
        .enumerate()
        .filter_map(|(i, segment)| (i % 2 == 1).then_some(segment))
        .filter(|segment| {
            segment.len() >= 16
                && segment.len() % 2 == 0
                && segment
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
        .collect();

    assert!(
        pins.len() > 30,
        "expected to find the golden corpus's pins (>30), found {} — the \
         extraction filter is broken",
        pins.len()
    );

    let mut digest: u64 = 0xcbf29ce484222325;
    for pin in &pins {
        for byte in pin.bytes() {
            digest ^= u64::from(byte);
            digest = digest.wrapping_mul(0x100000001b3);
        }
        digest ^= u64::from(b'\n');
        digest = digest.wrapping_mul(0x100000001b3);
    }

    assert_eq!(
        digest,
        iota_protocol::version::GOLDEN_CORPUS_DIGEST,
        "golden corpus changed (actual digest: 0x{digest:016x}) — if this is \
         an intentional wire change, bump PROTOCOL_VERSION and update \
         GOLDEN_CORPUS_DIGEST in version.rs",
    );
}
