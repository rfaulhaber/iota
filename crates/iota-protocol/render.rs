//! Server → client render messages (DESIGN §6.3).
//!
//! Rendering is **line-based and palette-driven**. A [`ViewDelta`] carries only
//! the lines that changed, styled by index into a server-pushed
//! [`StyleTableUpdate`] rather than inline colors — this keeps a one-character
//! keystroke's delta to a damaged line or two, a few hundred bytes (a tested
//! invariant of the golden-message corpus). Coordinates are logical lines and
//! char-scalar columns — Unicode scalar values counted from the line start,
//! the documented approximation of grapheme-cluster columns (G4-2); nothing
//! assumes a terminal cell grid, so a GUI client maps spans to pixels itself.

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
/// `Line` — the *kind* is presentation vocabulary, never semantics, so a
/// lossy rendering is always acceptable.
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
    /// Further on/off attributes, as bits: [`Style::DIM`], [`Style::REVERSE`].
    /// A client ignores the bits it does not know, so one can be added without
    /// breaking the wire.
    pub attrs: u32,
}

impl Style {
    /// Draw the foreground halfway to the background.
    pub const DIM: u32 = 1;
    /// Swap foreground and background. The client swaps after filling in its
    /// own default colors, which the server does not know.
    pub const REVERSE: u32 = 2;

    pub fn dim(&self) -> bool {
        self.attrs & Self::DIM != 0
    }

    pub fn reverse(&self) -> bool {
        self.attrs & Self::REVERSE != 0
    }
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

/// How a line may be drawn beyond its spans (docs/display.org DV-1). The line
/// stays readable to a client that ignores every hint. Enum arms are
/// name-keyed on the wire, so a later hint is an additive change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LineHint {
    /// Paint this style's background across the whole width, beneath the
    /// spans' own backgrounds.
    Fill(StyleId),
    /// One cell drawn in the gutter beside the line.
    Sign(StyledSpan),
}

/// The full styled content of one logical line, replacing whatever the client
/// had for that line index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LineUpdate {
    /// 0-based logical line index in the buffer.
    pub line: u64,
    pub spans: Vec<StyledSpan>,
    pub hints: Vec<LineHint>,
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

/// Where one window is scrolled to. Carried by every [`ViewSnapshot`] and
/// [`ViewDelta`] (docs/display.org DV-2).
///
/// A bare line number cannot say whether it changed because someone scrolled
/// or because text arrived above it. The other fields let a client tell its
/// own scroll, another client's and an edit apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Place {
    /// Logical index of the topmost visible line.
    pub top_line: u64,
    /// Counts the times the server moved this window.
    pub placement: u64,
    /// Whether the window must show the caret.
    pub following: bool,
    /// The highest `ViewportMoved` serial handled for this view; `0` before
    /// the first.
    pub report: u64,
    /// How many logical lines the whole buffer has at this render's version. A
    /// newline at the end begins one more, which is empty, so a buffer without
    /// text has one line. A client holds only the lines near the window, so
    /// nothing else tells it where the text ends.
    pub lines: u64,
}

/// Incremental update to a view's rendered content (DESIGN §6.3).
///
/// Scoped to the lines of a [`ViewSnapshot`]. Cursors ride in the same message
/// as the content they refer to, so content and caret never tear.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewDelta {
    pub view: ViewId,
    /// The buffer version this delta produces.
    pub version: u64,
    pub place: Place,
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
/// reports a damage gap (DESIGN §6.3). `lines` are the window's, from
/// [`Place::top_line`] on. With [`ViewHint::Wrap`] there are as many again above
/// it and below it, for the client to lay out (docs/display.org DV-14).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewSnapshot {
    pub view: ViewId,
    pub version: u64,
    pub place: Place,
    pub lines: Vec<LineUpdate>,
    pub cursors: Vec<CursorMarker>,
}

/// One row of a server-painted panel: one line of styled spans against the
/// style table, like [`LineUpdate`] without a line index — panel rows are
/// dense and ordered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelRow {
    pub spans: Vec<StyledSpan>,
    pub hints: Vec<LineHint>,
}

/// Where a client places a panel. The anchor is logical — the client owns the
/// logical→screen mapping (it already does for the caret), so it decides
/// above/below flip and clamps to its own geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PanelAnchor {
    /// At a text position: place adjacent to this (line, char-scalar col) —
    /// [`CursorMarker`]'s coordinate vocabulary.
    Text { line: u64, col: u64 },
    /// Adjacent to the client's echo/status area (the commandline completion
    /// site). Pinned from the first panel message: a new anchor variant later
    /// would break clients that match exhaustively.
    EchoArea,
}

/// A server-painted floating panel for a view (docs/completion.org CP-1).
///
/// The server owns the menu entirely — which rows, their order, scrolling,
/// truncation, the selection already styled in. Rows are presentation
/// vocabulary, not semantics: a client that can only blit styled text rows
/// renders them losslessly, and a plain-text rendering (the debug client) is
/// always acceptable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Panel {
    pub view: ViewId,
    /// Which state of the view's panel this is. `PanelClick` echoes it, so a
    /// click on rows that have since been replaced can be told apart.
    pub serial: u64,
    pub anchor: PanelAnchor,
    /// Rows in display order, selection already highlighted.
    pub rows: Vec<PanelRow>,
    /// Which row is selected, for clients that can do better than the baked
    /// highlight (screen readers); `None` = browsing not started.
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
/// content; positions travel in [`ViewDelta`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorStyle {
    pub shape: CursorShape,
    pub blink: bool,
}
