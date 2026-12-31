//! The display gallery as protocol messages (docs/display.org §9): one buffer
//! and one panel that show everything a client draws beyond plain text, and a
//! second buffer in a cell grid, for the tests of every client.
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
const DIM: StyleId = StyleId(9);
const REVERSED: StyleId = StyleId(10);
const DIM_REVERSED: StyleId = StyleId(11);
const COLORED: StyleId = StyleId(12);

const LINES: &[&str] = &[
    "The display gallery",
    "",
    "A panel opens below this word and covers the text under it.",
    "covered covered covered covered covered covered covered covered covered",
    "covered covered covered covered covered covered covered covered covered",
    "covered covered covered covered covered covered covered covered covered",
    "covered covered covered covered covered covered covered covered covered",
    "This line is not covered. Its words are dim, reversed or both.",
    "A removed line, where one old word was changed.",
    "An added line, where one new word is in its place.",
    "",
    "The empty line above is filled too. A longer sign is cut to one cell.",
];

/// Lines filled across the whole text width, one of them empty.
const FILLS: &[(u64, StyleId)] = &[(8, REMOVED), (9, ADDED), (10, CHANGED)];

/// Words in a style of their own. A background wins over the line's.
const WORDS: &[(u64, &str, StyleId)] = &[
    (7, "dim", DIM),
    (7, "reversed", REVERSED),
    (7, "both", DIM_REVERSED),
    (8, "old", REMOVED_WORD),
    (9, "new", ADDED_WORD),
];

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

/// What the window of the cell grid is called.
const GRID_NAME: &str = "Cell grid";

/// Text laid out for a terminal: the box is closed on the right only where every
/// character has its own cells.
const GRID: &[&str] = &[
    "┌───────────────┬───────┐",
    "│ ab漢c é 👍🏻    │ ▁▃▅▇█ │",
    "│ dim  reversed │ both  │",
    "└───────────────┴───────┘",
    " A reversed fill, and a color on it.",
];

const GRID_WORDS: &[(u64, &str, StyleId)] = &[
    (2, "dim", DIM),
    (2, "reversed", REVERSED),
    (2, "both", DIM_REVERSED),
    (4, "color", COLORED),
];

const GRID_FILLS: &[(u64, StyleId)] = &[(4, REVERSED)];

/// The caret of the grid, after the wide character.
const GRID_CARET: (u64, u64) = (1, 5);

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
    let attrs = |attrs| Style {
        attrs,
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
        (DIM, attrs(Style::DIM)),
        (REVERSED, attrs(Style::REVERSE)),
        (DIM_REVERSED, attrs(Style::DIM | Style::REVERSE)),
        (
            COLORED,
            Style {
                fg: rgb(0xa02020),
                ..Style::default()
            },
        ),
    ]
}

/// Line `line` of a buffer with the `words` that have a style cut out of it.
fn line_spans(line: u64, text: &str, words: &[(u64, &str, StyleId)]) -> Vec<StyledSpan> {
    let mut spans = Vec::new();
    let mut rest = text;
    for &(_, word, style) in words.iter().filter(|(on, ..)| *on == line) {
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

/// Where the gallery's window is before the client has said anything.
pub const PLACE: Place = Place {
    top_line: 0,
    placement: 0,
    following: false,
    report: 0,
    lines: LINES.len() as u64,
};

/// The palette, and a layout of one window.
fn opening() -> Vec<ServerNotification> {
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
    ]
}

/// What a server sends a client that opens the gallery, in order.
pub fn messages() -> Vec<ServerNotification> {
    let (line, column) = PANEL_AT;
    let mut messages = opening();
    messages.extend([
        ServerNotification::ViewInfo(ViewInfo {
            view: VIEW,
            path: None,
            name: Some(NAME.to_owned()),
            hints: vec![ViewHint::NoLineNumbers, ViewHint::Wrap],
        }),
        ServerNotification::ViewSnapshot(ViewSnapshot {
            view: VIEW,
            version: 1,
            place: PLACE,
            lines: (0..)
                .zip(LINES)
                .map(|(line, text)| LineUpdate {
                    line,
                    spans: line_spans(line, text, WORDS),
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
    ]);
    messages
}

/// The same for a client that opens the cell grid.
pub fn grid_messages() -> Vec<ServerNotification> {
    let (line, column) = GRID_CARET;
    let filled = |line| GRID_FILLS.iter().filter(move |(on, _)| *on == line);
    let mut messages = opening();
    messages.extend([
        ServerNotification::ViewInfo(ViewInfo {
            view: VIEW,
            path: None,
            name: Some(GRID_NAME.to_owned()),
            hints: vec![ViewHint::CellGrid],
        }),
        ServerNotification::ViewSnapshot(ViewSnapshot {
            view: VIEW,
            version: 1,
            place: Place {
                lines: GRID.len() as u64,
                ..PLACE
            },
            lines: (0..)
                .zip(GRID)
                .map(|(line, text)| LineUpdate {
                    line,
                    spans: line_spans(line, text, GRID_WORDS),
                    hints: filled(line)
                        .map(|&(_, style)| LineHint::Fill(style))
                        .collect(),
                })
                .collect(),
            cursors: vec![CursorMarker {
                line,
                column,
                primary: true,
            }],
        }),
    ]);
    messages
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
