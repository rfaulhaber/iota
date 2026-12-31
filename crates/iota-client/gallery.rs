//! The display gallery as protocol messages (docs/display.org §9): one buffer
//! and one panel that show everything a client draws beyond plain text, for
//! the tests of every client.
//!
//! `examples/display_gallery/init.lua` shows the same content in a running
//! editor. Keep the two in the same order, so that they can be compared side
//! by side.

use iota_protocol::{
    CursorMarker, Layout, LineHint, LineUpdate, Panel, PanelAnchor, PanelRow, Place, Rgb,
    ServerNotification, Style, StyleId, StyleTableUpdate, StyledSpan, ViewId, ViewInfo,
    ViewSnapshot, Window, WindowId,
};

/// The view that shows the gallery, in one window that fills the client.
pub const VIEW: ViewId = ViewId(1);

/// The cells of that window: columns, then rows.
pub const SIZE: (u32, u32) = (80, 12);

const PLAIN: StyleId = StyleId(0);
const PANEL_TEXT: StyleId = StyleId(1);
const PANEL_KEY: StyleId = StyleId(2);
const PANEL_SELECTED: StyleId = StyleId(3);

const LINES: &[&str] = &[
    "The display gallery",
    "",
    "A panel opens below this word and covers the text under it.",
    "covered covered covered covered covered covered covered covered covered",
    "covered covered covered covered covered covered covered covered covered",
    "covered covered covered covered covered covered covered covered covered",
    "covered covered covered covered covered covered covered covered covered",
    "This line is not covered.",
];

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
    vec![
        (PLAIN, Style::default()),
        (PANEL_TEXT, colors(0xabb2bf, 0x3e4452)),
        (PANEL_KEY, colors(0xc678dd, 0x3e4452)),
        (PANEL_SELECTED, colors(0x282c34, 0x61afef)),
    ]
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
            name: None,
            hints: vec![],
        }),
        ServerNotification::ViewSnapshot(ViewSnapshot {
            view: VIEW,
            version: 1,
            place: Place::default(),
            lines: (0..)
                .zip(LINES)
                .map(|(line, text)| LineUpdate {
                    line,
                    spans: vec![span(text, PLAIN)],
                    hints: vec![],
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

fn span(text: &str, style: StyleId) -> StyledSpan {
    StyledSpan {
        text: text.to_owned(),
        style,
    }
}
