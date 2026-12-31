//! Server → client render messages (DESIGN §6.3).
//!
//! Rendering is **line-based and palette-driven**. A [`ViewDelta`] carries only
//! the lines that changed, styled by index into a server-pushed
//! [`StyleTableUpdate`] rather than inline colors. This keeps a one-character
//! keystroke's delta to a damaged line or two, a few hundred bytes (a tested
//! invariant of the golden-message corpus). Coordinates are logical lines and
//! char-scalar columns (Unicode scalar values counted from the line start, the
//! documented approximation of grapheme-cluster columns, G4-2). The messages
//! assume no terminal cell grid, so a GUI client maps spans to pixels itself.

use serde::{Deserialize, Serialize};

use crate::ids::ViewId;

/// Palette index into the server-pushed style table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StyleId(pub u32);

/// An RGB color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Rgb {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// How a run is underlined (GU-1). `Curl` is the diagnostics squiggle.
///
/// Clients render the closest shape their backend offers, degrading to
/// `Line`. The *kind* only describes presentation and has no semantic meaning,
/// so a lossy rendering is always acceptable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UnderlineKind {
    Line,
    Curl,
    Dotted,
    Dashed,
    Double,
}

/// A resolved visual style — one entry of the client's palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Style {
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub bold: bool,
    pub italic: bool,
    pub underline: Option<UnderlineKind>,
    /// Underline color when it should differ from `fg` — diagnostics paint
    /// severity-colored squiggles under normally-colored text.
    pub underline_color: Option<Rgb>,
    pub strikethrough: bool,
}

/// Replaces or extends the client's style palette (DESIGN §6.3).
///
/// Sent before the deltas that reference new [`StyleId`]s; entries already in
/// the client's palette and not listed here are unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct StyleTableUpdate {
    pub entries: Vec<(StyleId, Style)>,
}

/// A run of text sharing one style.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StyledSpan {
    pub text: String,
    pub style: StyleId,
}

/// The full styled content of one logical line, replacing whatever the client
/// had for that line index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineUpdate {
    /// 0-based logical line index in the buffer.
    pub line: u64,
    pub spans: Vec<StyledSpan>,
}

/// One caret in a view, in logical (line, column) coordinates. `column` counts
/// Unicode scalar values from the line start — the documented approximation of
/// a grapheme column (G4-2); a client turns it into cells or pixels itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorMarker {
    pub line: u64,
    pub column: u64,
    /// Whether this is the view's primary caret.
    pub primary: bool,
}

/// Incremental update to a view's rendered content (DESIGN §6.3).
///
/// Scoped to the client's declared viewport. Cursors ride in the same message
/// as the content they refer to, so content and caret never tear.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewDelta {
    pub view: ViewId,
    /// The buffer version this delta produces.
    pub version: u64,
    /// Viewport shift in lines when the view scrolled (positive = toward the
    /// end of the buffer), or `None` when content changed in place.
    pub scroll: Option<i64>,
    /// Total line count after this delta when the buffer may have shrunk: the
    /// client evicts cached lines at or beyond it. `None` = no eviction
    /// needed. A sparse line cache cannot otherwise learn that a tail line
    /// disappeared (DESIGN §6.3).
    pub truncate: Option<u64>,
    /// Damaged lines, by logical index — only the lines that changed.
    pub lines: Vec<LineUpdate>,
    /// The view's full cursor set after this delta is applied.
    pub cursors: Vec<CursorMarker>,
}

/// A full-viewport snapshot for attach, resize, or recovery after a client
/// reports a damage gap (DESIGN §6.3).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewSnapshot {
    pub view: ViewId,
    pub version: u64,
    /// Logical index of the topmost visible line.
    pub top_line: u64,
    pub lines: Vec<LineUpdate>,
    pub cursors: Vec<CursorMarker>,
}

/// One row of a server-painted panel: one line of styled spans against the
/// style table, like [`LineUpdate`] without a line index, since panel rows are
/// dense and ordered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelRow {
    pub spans: Vec<StyledSpan>,
}

/// Where a client places a panel. The anchor is logical. The client does the
/// logical-to-screen mapping (as it already does for the caret), so it decides
/// whether to flip the panel above or below, and clamps it to its own geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PanelAnchor {
    /// At a text position: place adjacent to this (line, char-scalar col) —
    /// [`CursorMarker`]'s coordinate vocabulary.
    Text { line: u64, col: u64 },
    /// Adjacent to the client's echo/status area (the commandline completion
    /// site). Included from the first panel message, because adding an anchor
    /// variant later would break clients that match exhaustively.
    EchoArea,
}

/// A server-painted floating panel for a view (docs/completion.org CP-1).
///
/// The server controls the whole menu: which rows, their order, scrolling,
/// truncation, and the selection, which is already styled in. Rows only
/// describe presentation and carry no semantic meaning. A client that can only
/// blit styled text rows renders them losslessly, and a plain-text rendering
/// (as in the debug client) is always acceptable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Panel {
    pub view: ViewId,
    pub anchor: PanelAnchor,
    /// Rows in display order, selection already highlighted.
    pub rows: Vec<PanelRow>,
    /// Which row is selected, for clients that can do better than the highlight
    /// baked into the rows (screen readers); `None` = browsing not started.
    pub selected: Option<u32>,
}

/// The shape a client should render the caret as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CursorShape {
    Block,
    Bar,
    Underline,
}

/// Caret appearance for a view (DESIGN §6.2 `CursorStyle`). Sent separately from
/// content; positions are sent in [`ViewDelta`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorStyle {
    pub shape: CursorShape,
    pub blink: bool,
}
