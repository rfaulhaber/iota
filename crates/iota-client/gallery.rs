//! The display gallery as protocol messages (docs/display.org §9): one buffer
//! and one panel that show everything a client draws beyond plain text, for
//! the tests of every client.
//!
//! `examples/display_gallery/init.lua` shows the same content in a running
//! editor. Keep the two in the same order, so that they can be compared side
//! by side.

use iota_protocol::{
    CursorMarker, Layout, LineHint, LineUpdate, Panel, PanelAnchor, PanelRow, Place, Rgb,
    ServerNotification, Style, StyleId, StyleTableUpdate, StyledSpan, ViewHint, ViewId, ViewInfo,
    ViewSnapshot, Window, WindowId,
};

/// The view that shows the gallery, in one window that fills the client.
pub const VIEW: ViewId = ViewId(1);

/// The cells of that window: columns, then rows.
pub const SIZE: (u32, u32) = (80, 12);

/// What the window is called, a slash and a line break included. The gallery
/// has no line numbers, and in a window narrower than this one its lines wrap.
const NAME: &str = "Display gallery: a/b\nc";

const PLAIN: StyleId = StyleId(0);
const PANEL_TEXT: StyleId = StyleId(1);
const PANEL_KEY: StyleId = StyleId(2);
const PANEL_SELECTED: StyleId = StyleId(3);
const REMOVED: StyleId = StyleId(4);
const ADDED: StyleId = StyleId(5);
const CHANGED: StyleId = StyleId(6);
const REMOVED_WORD: StyleId = StyleId(7);
const ADDED_WORD: StyleId = StyleId(8);

const LINES: &[&str] = &[
    "The display gallery",
    "",
    "A panel opens below this word and covers the text under it.",
    "covered covered covered covered covered covered covered covered covered",
    "covered covered covered covered covered covered covered covered covered",
    "covered covered covered covered covered covered covered covered covered",
    "covered covered covered covered covered covered covered covered covered",
    "This line is not covered.",
    "A removed line, where one old word was changed.",
    "An added line, where one new word is in its place.",
    "",
    "The empty line above is filled too. A longer sign is cut to one cell.",
];

/// Lines filled across the whole text width, one of them empty.
const FILLS: &[(u64, StyleId)] = &[(8, REMOVED), (9, ADDED), (10, CHANGED)];

/// Words with a background of their own, which wins over the line's.
const WORDS: &[(u64, &str, StyleId)] = &[(8, "old", REMOVED_WORD), (9, "new", ADDED_WORD)];

/// Signs in the gutter; the last has more than the one cell there is.
const SIGNS: &[(u64, &str, StyleId)] = &[(8, "-", REMOVED), (9, "+", ADDED), (11, "~>", CHANGED)];

/// Where "word" starts on the third line.
const PANEL_AT: (u64, u64) = (2, 25);

/// The panel's selected row, which the server fills in its style.
const SELECTED: usize = 1;

/// Two columns, keys and what they do. The second row's key is two characters
/// in four cells, and the row is selected; the third holds an escape sequence
/// and a newline, neither of which may act.
const PANEL: &[&[(&str, StyleId)]] = &[
    &[
        ("<cr>", PANEL_KEY),
        ("  ", PANEL_TEXT),
        ("A key and what it does", PANEL_TEXT),
    ],
    &[
        ("漢字", PANEL_SELECTED),
        ("  ", PANEL_SELECTED),
        ("Wide, selected", PANEL_SELECTED),
    ],
    &[
        ("<esc>", PANEL_KEY),
        (" ", PANEL_TEXT),
        ("An escape \u{1b}[2J and a\nnewline", PANEL_TEXT),
    ],
    &[
        ("<tab>", PANEL_KEY),
        (" ", PANEL_TEXT),
        ("The widest row; the others are padded", PANEL_TEXT),
    ],
];

fn rgb(hex: u32) -> Option<Rgb> {
    let [_, r, g, b] = hex.to_be_bytes();
    Some(Rgb { r, g, b })
}

/// The theme's colors for the groups the gallery uses.
fn styles() -> Vec<(StyleId, Style)> {
    let colors = |fg, bg| Style {
        fg: rgb(fg),
        bg: rgb(bg),
        ..Style::default()
    };
    let background = |bg| Style {
        bg: rgb(bg),
        ..Style::default()
    };
    vec![
        (PLAIN, Style::default()),
        (PANEL_TEXT, colors(0xabb2bf, 0x3e4452)),
        (PANEL_KEY, colors(0xc678dd, 0x3e4452)),
        (PANEL_SELECTED, colors(0x282c34, 0x61afef)),
        (REMOVED, colors(0xe06c75, 0x43292e)),
        (ADDED, colors(0x98c379, 0x2c3b2e)),
        (CHANGED, colors(0xe5c07b, 0x3b3727)),
        (REMOVED_WORD, background(0x7a3b43)),
        (ADDED_WORD, background(0x47694b)),
    ]
}

/// The gallery's line `line` with the words that have a style cut out of it.
fn line_spans(line: u64, text: &str) -> Vec<StyledSpan> {
    let mut spans = Vec::new();
    let mut rest = text;
    for &(_, word, style) in WORDS.iter().filter(|(on, ..)| *on == line) {
        if let Some((before, after)) = rest.split_once(word) {
            spans.push(span(before, PLAIN));
            spans.push(span(word, style));
            rest = after;
        }
    }
    if !rest.is_empty() {
        spans.push(span(rest, PLAIN));
    }
    spans
}

/// The hints of line `line`: its fill, then its sign.
fn line_hints(line: u64) -> Vec<LineHint> {
    let fills = FILLS.iter().filter(|(on, _)| *on == line);
    let signs = SIGNS.iter().filter(|(on, ..)| *on == line);
    fills
        .map(|&(_, style)| LineHint::Fill(style))
        .chain(signs.map(|&(_, text, style)| LineHint::Sign(span(text, style))))
        .collect()
}

/// What a server sends a client that opens the gallery, in order.
pub fn messages() -> Vec<ServerNotification> {
    let (line, column) = PANEL_AT;
    vec![
        ServerNotification::StyleTable(StyleTableUpdate { entries: styles() }),
        ServerNotification::LayoutUpdate(Layout {
            windows: vec![Window {
                id: WindowId(1),
                view: VIEW,
                x: 0,
                y: 0,
                width: SIZE.0,
                height: SIZE.1,
            }],
            focused: VIEW,
        }),
        ServerNotification::ViewInfo(ViewInfo {
            view: VIEW,
            path: None,
            name: Some(NAME.to_owned()),
            hints: vec![ViewHint::NoLineNumbers, ViewHint::Wrap],
        }),
        ServerNotification::ViewSnapshot(ViewSnapshot {
            view: VIEW,
            version: 1,
            place: Place::default(),
            lines: (0..)
                .zip(LINES)
                .map(|(line, text)| LineUpdate {
                    line,
                    spans: line_spans(line, text),
                    hints: line_hints(line),
                })
                .collect(),
            cursors: vec![CursorMarker {
                line,
                column,
                primary: true,
            }],
        }),
        ServerNotification::PanelUpdate(Panel {
            view: VIEW,
            serial: 1,
            anchor: PanelAnchor::Text { line, col: column },
            rows: PANEL
                .iter()
                .enumerate()
                .map(|(i, row)| PanelRow {
                    spans: row.iter().map(|&(text, style)| span(text, style)).collect(),
                    hints: if i == SELECTED {
                        vec![LineHint::Fill(PANEL_SELECTED)]
                    } else {
                        vec![]
                    },
                })
                .collect(),
            selected: Some(SELECTED as u32),
        }),
    ]
}

/// The same with line numbers beside the text and no wrapping, as in a file.
pub fn numbered_messages() -> Vec<ServerNotification> {
    let mut messages = messages();
    messages.push(ServerNotification::ViewInfo(ViewInfo {
        view: VIEW,
        path: None,
        name: None,
        hints: vec![],
    }));
    messages
}

fn span(text: &str, style: StyleId) -> StyledSpan {
    StyledSpan {
        text: text.to_owned(),
        style,
    }
}
