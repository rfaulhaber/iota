//! Scene-building helpers: the per-line shaped-layout cache (§4 of
//! `docs/gui.org`) and the glyph-walk math that keeps paint, caret, and
//! hit-testing on one layout (GU-4/GU-7 — the three can never disagree
//! because they all read the same shaped line).

use std::borrow::Cow;
use std::collections::HashMap;

use iota_client::ViewState;
use iota_client::gutter::{fill_of, gutter_cells, sign_of};
use iota_client::panel::{PanelSpot, place_panel};
use iota_protocol::{
    CursorShape, Layout, LineHint, Panel, PanelAnchor, PanelRow, Rgb, Style as ProtoStyle, StyleId,
    StyledSpan, ViewId,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::gfx::{DEFAULT_FG, Quad, base_attrs, lin};
use crate::metrics::CellMetrics;
use crate::{PROMPT_BG, PROMPT_BORDER};

/// Shaped-layout cache: one entry per (view, absolute buffer line), keyed by
/// the span vector that produced it. Staleness is a key comparison at lookup time —
/// measured adequate at GC-0 (warm-cache prep ~330 µs for a full screen,
/// comparisons included) and simpler to keep correct than delta-driven
/// eviction: presence never has to be trusted. Callers `clear` on anything
/// that changes shaping globally (font size, scale, style-table redefinition)
/// and `evict_distant` to bound growth over long scrolls.
///
/// Generic over the cached value so invalidation is unit-testable without a
/// font system (`T = ()` in tests, a shaped `glyphon::Buffer` in production).
pub(crate) struct LineCache<T> {
    entries: HashMap<(ViewId, u64), Entry<T>>,
}

struct Entry<T> {
    key: Vec<StyledSpan>,
    value: T,
}

impl<T> LineCache<T> {
    pub fn new() -> Self {
        LineCache {
            entries: HashMap::new(),
        }
    }

    /// The cached value for `view`'s `line`, only if it was shaped from
    /// exactly `spans` — a changed span vector (text or style ids) is a miss.
    /// The view is part of the key (GC-4): two split windows over different
    /// buffers reuse line numbers freely.
    pub fn get(&self, view: ViewId, line: u64, spans: &[StyledSpan]) -> Option<&T> {
        self.entries
            .get(&(view, line))
            .filter(|entry| entry.key.as_slice() == spans)
            .map(|entry| &entry.value)
    }

    pub fn insert(&mut self, view: ViewId, line: u64, key: Vec<StyledSpan>, value: T) {
        self.entries.insert((view, line), Entry { key, value });
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Bound the cache to the painted viewports' neighborhoods once it
    /// outgrows a multiple of the visible row count: entries far from every
    /// anchor — and entries for views no anchor names (their window closed) —
    /// are dropped. Purely a memory bound — `ViewState` owns the data, so an
    /// evicted line reshapes on its next visit (~37 µs, the GC-0 number).
    /// `anchors` is each painted window's `(view, top_line)`.
    pub fn evict_distant(&mut self, anchors: &[(ViewId, u64)], rows: u64) {
        let cap = (rows.saturating_mul(8)).max(256) as usize * anchors.len().max(1);
        if self.entries.len() <= cap {
            return;
        }
        self.entries.retain(|(view, line), _| {
            anchors.iter().any(|(anchor_view, top)| {
                let low = top.saturating_sub(rows.saturating_mul(3));
                let high = top.saturating_add(rows.saturating_mul(4));
                anchor_view == view && (low..high).contains(line)
            })
        });
    }
}

/// A span's `fg`, or the window default.
pub(crate) fn span_color(style: &ProtoStyle) -> glyphon::Color {
    style
        .fg
        .map_or(DEFAULT_FG, |Rgb { r, g, b }| glyphon::Color::rgb(r, g, b))
}

/// `text` with the characters the shaper would start another row at replaced.
/// It splits text at every bidi paragraph separator, while an editor line ends
/// only at LF, CRLF or a lone CR and may hold the rest, and a panel row or a
/// message may hold any of them. Each stand-in is a blank of the same byte length, so
/// glyph offsets still index the line.
fn one_row(text: &str) -> Cow<'_, str> {
    let stand_in = |c: char| match c {
        '\n' | '\r' | '\u{1c}'..='\u{1e}' => Some(' '),
        '\u{85}' => Some('\u{a0}'),
        '\u{2029}' => Some('\u{2002}'),
        _ => None,
    };
    if text.chars().all(|c| stand_in(c).is_none()) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(text.chars().map(|c| stand_in(c).unwrap_or(c)).collect())
}

/// Shape one logical line: a single shaping run over the concatenated span
/// texts (GU-7 — span boundaries color glyphs, never split the shaping
/// input, so ligatures survive a highlighter's span cuts), colored per span
/// at shape time. Width is unbounded (`set_size` width `None`): lines never
/// wrap, the paint bounds clip instead — which also keeps resizes from
/// invalidating shaped lines. Tabs shape to the next stop of `tab_width`
/// (DP-15): the tab glyph's advance is the distance to its stop, so every
/// reader of the layout — caret, click, accessibility — sees it.
pub(crate) fn shape_line(
    font_system: &mut glyphon::FontSystem,
    family: Option<&str>,
    font_size: f32,
    line_h: f32,
    tab_width: u16,
    spans: &[StyledSpan],
    style_of: impl Fn(StyleId) -> ProtoStyle,
) -> glyphon::Buffer {
    let mut buffer = glyphon::Buffer::new(font_system, glyphon::Metrics::new(font_size, line_h));
    buffer.set_size(None, Some(line_h));
    buffer.set_tab_width(tab_width);
    let texts: Vec<Cow<'_, str>> = spans.iter().map(|span| one_row(&span.text)).collect();
    let rich: Vec<(&str, glyphon::Attrs)> = spans
        .iter()
        .zip(&texts)
        .map(|(span, text)| {
            let style = style_of(span.style);
            let mut attrs = base_attrs(family).color(span_color(&style));
            if style.bold {
                attrs = attrs.weight(glyphon::Weight::BOLD);
            }
            if style.italic {
                attrs = attrs.style(glyphon::Style::Italic);
            }
            (text.as_ref(), attrs)
        })
        .collect();
    buffer.set_rich_text(rich, &base_attrs(family), glyphon::Shaping::Advanced, None);
    buffer.shape_until_scroll(font_system, false);
    buffer
}

/// Shape a single-color line of chrome text (status bar, prompt question),
/// kept to its one row whatever it holds.
pub(crate) fn shape_plain(
    font_system: &mut glyphon::FontSystem,
    family: Option<&str>,
    font_size: f32,
    line_h: f32,
    tab_width: u16,
    text: &str,
    color: glyphon::Color,
) -> glyphon::Buffer {
    let mut buffer = glyphon::Buffer::new(font_system, glyphon::Metrics::new(font_size, line_h));
    buffer.set_size(None, Some(line_h));
    buffer.set_tab_width(tab_width);
    buffer.set_text(
        &one_row(text),
        &base_attrs(family).color(color),
        glyphon::Shaping::Advanced,
        None,
    );
    buffer.shape_until_scroll(font_system, false);
    buffer
}

// ── IME composition splice (GC-3) ───────────────────────────────────────

/// Preedit backdrop (GU-3): distinguishable from the document without
/// claiming a palette entry.
const PREEDIT_BG: Rgb = Rgb {
    r: 0x3A,
    g: 0x44,
    b: 0x66,
};

/// The converter's active segment backdrop — brighter than [`PREEDIT_BG`].
const PREEDIT_ACTIVE_BG: Rgb = Rgb {
    r: 0x52,
    g: 0x60,
    b: 0x90,
};

const PREEDIT_FG: Rgb = Rgb {
    r: 0xFF,
    g: 0xFF,
    b: 0xFF,
};

fn preedit_style() -> ProtoStyle {
    ProtoStyle {
        fg: Some(PREEDIT_FG),
        bg: Some(PREEDIT_BG),
        underline: Some(iota_protocol::UnderlineKind::Line),
        ..ProtoStyle::default()
    }
}

/// `Double` so the segment upgrades for free if kind-faithful decorations
/// ever land; today the backdrop alone distinguishes it (kinds degrade).
fn preedit_active_style() -> ProtoStyle {
    ProtoStyle {
        fg: Some(PREEDIT_FG),
        bg: Some(PREEDIT_ACTIVE_BG),
        underline: Some(iota_protocol::UnderlineKind::Double),
        ..ProtoStyle::default()
    }
}

/// A line reshaped with live IME composition spliced in at the caret (GU-3,
/// GC-3): synthetic spans whose `StyleId`s index [`styles`](Self::styles)
/// rather than the server's palette — shaping and quad-building resolve
/// through that table, so the composition never claims a real palette entry,
/// and everything downstream (span quads, caret x, GU-7's one-layout
/// invariant) works unchanged over the spliced buffer.
pub(crate) struct SplicedLine {
    pub spans: Vec<StyledSpan>,
    pub styles: Vec<ProtoStyle>,
    /// Byte offset of the composition within the spliced text (the caret
    /// byte, clamped to the line length).
    pub preedit_start: usize,
    preedit_len: usize,
}

impl SplicedLine {
    fn push(&mut self, text: &str, style: ProtoStyle) {
        if text.is_empty() {
            return;
        }
        self.styles.push(style);
        self.spans.push(StyledSpan {
            text: text.to_owned(),
            style: StyleId(self.styles.len() as u32 - 1),
        });
    }

    /// The style for one of this line's synthetic ids; out-of-table ids (which
    /// would indicate a construction bug) degrade to the default style rather
    /// than failing.
    pub fn style(&self, id: StyleId) -> ProtoStyle {
        self.styles.get(id.0 as usize).copied().unwrap_or_default()
    }

    /// Map a document byte offset into the spliced text: offsets at or past
    /// the insertion point shift right by the composition's length (a
    /// secondary caret sitting after the primary on the same line).
    pub fn map_byte(&self, byte: usize) -> usize {
        if byte >= self.preedit_start {
            byte + self.preedit_len
        } else {
            byte
        }
    }
}

/// Clamp `i` to a char boundary in `s`, rounding down. winit documents the
/// preedit cursor byte-wise; a misbehaving platform must degrade to a
/// shifted caret, not a slicing panic.
fn snap_boundary(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// The composition caret's byte offset within the spliced text, or `None`
/// when the platform asked for a hidden caret (`cursor: None`).
pub(crate) fn preedit_caret_byte(
    spliced: &SplicedLine,
    preedit: &str,
    cursor: Option<(usize, usize)>,
) -> Option<usize> {
    cursor.map(|(begin, _)| spliced.preedit_start + snap_boundary(preedit, begin))
}

/// Splice `preedit` into a line's span vector at `caret_byte` (GU-3). The
/// composition renders as its own span(s): base style, plus a brighter
/// active-segment style when the winit cursor marks a range (`begin != end` —
/// the converter's currently-selected segment). `caret_byte` clamps to the
/// line length; span cuts inherit the cut span's style on both sides.
pub(crate) fn splice_preedit(
    spans: &[StyledSpan],
    style_of: impl Fn(StyleId) -> ProtoStyle,
    caret_byte: usize,
    preedit: &str,
    cursor: Option<(usize, usize)>,
) -> SplicedLine {
    let mut out = SplicedLine {
        spans: Vec::new(),
        styles: Vec::new(),
        preedit_start: 0,
        preedit_len: preedit.len(),
    };
    let push_preedit = |out: &mut SplicedLine| {
        out.preedit_start = out.spans.iter().map(|s| s.text.len()).sum();
        let (begin, end) = match cursor {
            Some((begin, end)) => {
                let (begin, end) = (snap_boundary(preedit, begin), snap_boundary(preedit, end));
                (begin.min(end), begin.max(end))
            }
            None => (0, 0),
        };
        out.push(&preedit[..begin], preedit_style());
        out.push(&preedit[begin..end], preedit_active_style());
        out.push(&preedit[end..], preedit_style());
    };

    let total: usize = spans.iter().map(|s| s.text.len()).sum();
    let at = caret_byte.min(total);
    let mut pos = 0;
    let mut inserted = false;
    for span in spans {
        let end = pos + span.text.len();
        let style = style_of(span.style);
        if !inserted && at <= end {
            let cut = at - pos;
            out.push(&span.text[..cut], style);
            push_preedit(&mut out);
            inserted = true;
            out.push(&span.text[cut..], style);
        } else {
            out.push(&span.text, style);
        }
        pos = end;
    }
    if !inserted {
        push_preedit(&mut out);
    }
    out
}

// ── Glyph-walk math (GU-4) ──────────────────────────────────────────────
//
// Everything below reads the shaped layout's glyph list — byte ranges and
// pixel extents — never `column × cell_w`, so wide graphemes and ligatures
// position identically for paint, caret, and click.

/// The byte offset of char-scalar column `col` in `text` (its length when the
/// column is at or past the end).
pub(crate) fn byte_of_char_column(text: &str, col: u64) -> usize {
    let col = usize::try_from(col).unwrap_or(usize::MAX);
    text.char_indices()
        .nth(col)
        .map_or(text.len(), |(byte, _)| byte)
}

/// The char-scalar column of byte offset `byte` in `text`.
fn char_column_of_byte(text: &str, byte: usize) -> u64 {
    text[..byte.min(text.len())].chars().count() as u64
}

/// The caret x position for `byte`: the left edge of the glyph cluster
/// covering it, or the line's advance width past the last glyph. A column
/// inside a multi-char cluster (a ligature) sits at the cluster's left edge —
/// the cluster is one glyph; there is no interior position to point at.
pub(crate) fn x_of_byte(buffer: &glyphon::Buffer, byte: usize) -> f32 {
    let mut end_x = 0.0f32;
    for run in buffer.layout_runs() {
        for glyph in run.glyphs.iter() {
            if byte >= glyph.start && byte < glyph.end {
                return glyph.x;
            }
            end_x = end_x.max(glyph.x + glyph.w);
        }
    }
    end_x
}

/// The advance width of the glyph cluster covering `byte` — the block caret's
/// width, so the block spans the whole glyph on a double-width char. `None`
/// past the end of the line.
pub(crate) fn advance_at_byte(buffer: &glyphon::Buffer, byte: usize) -> Option<f32> {
    for run in buffer.layout_runs() {
        for glyph in run.glyphs.iter() {
            if byte >= glyph.start && byte < glyph.end {
                return Some(glyph.w);
            }
        }
    }
    None
}

/// The byte range of the glyph cluster covering `byte`, or `None` past the
/// end of the line — the text a block caret covers, for repainting it in the
/// background color over the caret (a terminal's reverse-video cursor, done
/// with paint).
pub(crate) fn cluster_at_byte(buffer: &glyphon::Buffer, byte: usize) -> Option<(usize, usize)> {
    for run in buffer.layout_runs() {
        for glyph in run.glyphs.iter() {
            if byte >= glyph.start && byte < glyph.end {
                return Some((glyph.start, glyph.end));
            }
        }
    }
    None
}

/// The inverse: the char column whose glyph's pixel span contains `x` — the
/// TUI's containment convention (G4-2/G4-6: clicking either half of a wide
/// glyph targets that char), resolved through the shaped layout instead of
/// cell division. Past the last glyph, the end-of-line column.
pub(crate) fn char_column_at_x(buffer: &glyphon::Buffer, text: &str, x: f32) -> u64 {
    for run in buffer.layout_runs() {
        for glyph in run.glyphs.iter() {
            if x >= glyph.x && x < glyph.x + glyph.w {
                return char_column_of_byte(text, glyph.start);
            }
        }
    }
    text.chars().count() as u64
}

/// The pixel extent `[x0, x1)` of the span starting at byte `start` with byte
/// length `len` — for background and decoration quads over exactly the glyphs
/// the span colored.
pub(crate) fn span_extent(buffer: &glyphon::Buffer, start: usize, len: usize) -> (f32, f32) {
    (x_of_byte(buffer, start), x_of_byte(buffer, start + len))
}

/// Per-character (x, advance) for the accessibility tree (GC-5): one walk
/// over the shaped layout, distributing each glyph cluster's extent evenly
/// across the characters it covers — a ligature's chars split it, a wide
/// glyph's one char takes it all. Positions are line-origin-relative,
/// `x_of_byte`'s frame. Complex clusters shaped as several glyphs over one
/// byte range keep the last glyph's share (approximate, accepted); RTL runs
/// break the LTR monotonicity the AT assumes (value and caret stay correct,
/// geometry is approximate — recorded in the GC-5 shape).
pub(crate) fn char_geometry(buffer: &glyphon::Buffer, text: &str) -> Vec<(f32, f32)> {
    let bytes: Vec<usize> = text.char_indices().map(|(byte, _)| byte).collect();
    let mut out = vec![(0.0f32, 0.0f32); bytes.len()];
    for run in buffer.layout_runs() {
        for glyph in run.glyphs.iter() {
            let lo = bytes.partition_point(|&byte| byte < glyph.start);
            let hi = bytes.partition_point(|&byte| byte < glyph.end);
            if hi > lo {
                let each = glyph.w / (hi - lo) as f32;
                for (k, slot) in out[lo..hi].iter_mut().enumerate() {
                    *slot = (glyph.x + each * k as f32, each);
                }
            }
        }
    }
    out
}

// ── Horizontal scroll (DP-16) ───────────────────────────────────────────

/// The scroll that keeps a caret at line-relative `x` with `advance` wide
/// inside a window `width` px wide: `current` when it already does, else the
/// caret's x less half the width, floored at 0 — the TUI's `settle`, in
/// pixels. A window too narrow for one caret changes nothing.
pub(crate) fn settle_px(current: f32, x: f32, advance: f32, width: f32) -> f32 {
    if width <= advance || (x >= current && x + advance <= current + width) {
        current
    } else {
        (x - width / 2.0).max(0.0)
    }
}

// ── Animation-frame geometry (GC-2) ─────────────────────────────────────

/// The row indices (relative to `top_line`, possibly negative) whose line box
/// `[i·line_h + offset, i·line_h + offset + line_h)` intersects the text
/// region `[0, region_h)`. With a zero offset this is exactly `0..rows`;
/// mid-animation it extends one edge past the grid so sliding lines enter and
/// leave smoothly.
pub(crate) fn visible_range(offset: f32, line_h: f32, region_h: f32) -> std::ops::Range<i64> {
    let first = (-offset / line_h).floor() as i64;
    let last = ((region_h - offset) / line_h).ceil() as i64;
    first..last
}

/// Clip a content quad to a window's text rect (GC-4). Quads riding an
/// animation offset would otherwise bleed into a neighboring split or the
/// status rows (backgrounds and carets are drawn as quads, which no
/// `TextBounds` clips).
pub(crate) fn clip_quad_rect(
    quad: Quad,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
) -> Option<Quad> {
    let x0 = quad.pos[0].max(left);
    let x1 = (quad.pos[0] + quad.size[0]).min(right);
    let y0 = quad.pos[1].max(top);
    let y1 = (quad.pos[1] + quad.size[1]).min(bottom);
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some(Quad {
        pos: [x0, y0],
        size: [x1 - x0, y1 - y0],
        color: quad.color,
    })
}

/// Clip a quad to `[left, right)` horizontally — the prompt overlay's input
/// row scrolls to keep its caret visible, so composition backdrops and the
/// caret can extend past the box and must be trimmed to it (GC-3).
pub(crate) fn clip_quad_h(quad: Quad, left: f32, right: f32) -> Option<Quad> {
    let x0 = quad.pos[0].max(left);
    let x1 = (quad.pos[0] + quad.size[0]).min(right);
    if x1 <= x0 {
        return None;
    }
    Some(Quad {
        pos: [x0, quad.pos[1]],
        size: [x1 - x0, quad.size[1]],
        color: quad.color,
    })
}

// ── Layout windows (GC-4) ───────────────────────────────────────────────

/// One layout window resolved to physical pixels: the paint target, click
/// hit-test region, and wheel routing target all read this one struct so the
/// three can never disagree about where a window is.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct WinRect {
    /// The layout window's id; `None` for the pre-layout fallback window.
    pub id: Option<u64>,
    pub view: ViewId,
    /// The first line of the text.
    pub top_line: u64,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    /// Height of the text region: the full rect, minus one row for the
    /// per-window status row in a real split (G3-6).
    pub text_h: f32,
    /// Width of the gutter at the window's left edge, whose last cell is the
    /// signs'.
    pub gutter_w: f32,
    /// Where the window's backgrounds end. That is `x + w`, a whole number of
    /// cells, except in the rightmost windows: they go on to the edge of the
    /// surface, which may be part of a cell further.
    pub edge: f32,
    pub focused: bool,
}

impl WinRect {
    /// This window over `view` from its line `top_line` on, with the gutter that
    /// needs, in the TUI's cells.
    fn showing(self, view: Option<(&ViewState, u64)>, m: CellMetrics) -> Self {
        let Some((view, top_line)) = view else {
            return self;
        };
        let (columns, rows) = text_cells(&self, m);
        let cells = gutter_cells(view, top_line, rows, columns);
        WinRect {
            top_line,
            gutter_w: f32::from(cells) * m.cell_w,
            ..self
        }
    }

    /// The left edge of the text, right of the gutter.
    pub fn text_x(&self) -> f32 {
        self.x + self.gutter_w
    }

    pub fn text_w(&self) -> f32 {
        self.w - self.gutter_w
    }

    /// x, y, width and height of the text.
    pub fn text_rect(&self) -> (f32, f32, f32, f32) {
        (self.text_x(), self.y, self.text_w(), self.text_h)
    }

    /// Where a line's column 0 sits when the text is scrolled `left` px.
    pub fn origin_x(&self, left: f32) -> f32 {
        self.text_x() - left
    }

    /// Cut a quad of the text to the text's rect.
    pub fn clip_to_text(&self, quad: Quad) -> Option<Quad> {
        let (x, y, w, h) = self.text_rect();
        clip_quad_rect(quad, x, y, x + w, y + h)
    }

    /// Cut a quad of a line's fill to the text's rows, between the gutter and
    /// the window's edge.
    fn clip_to_fill(&self, quad: Quad) -> Option<Quad> {
        let bottom = self.y + self.text_h;
        clip_quad_rect(quad, self.text_x(), self.y, self.edge, bottom)
    }

    /// Cut a quad of the gutter to the gutter.
    pub fn clip_to_gutter(&self, quad: Quad) -> Option<Quad> {
        let bottom = self.y + self.text_h;
        clip_quad_rect(quad, self.x, self.y, self.text_x(), bottom)
    }

    /// The glyph clip for a row at `y` between `left` and `right`. Its left
    /// edge rounds as a quad's does, so glyphs scrolled past it stop where the
    /// backgrounds under them do.
    pub fn row_bounds(&self, left: f32, right: f32, y: f32, line_h: f32) -> glyphon::TextBounds {
        glyphon::TextBounds {
            left: left.round() as i32,
            top: y.max(self.y) as i32,
            right: right as i32,
            bottom: (y + line_h).min(self.y + self.text_h) as i32,
        }
    }

    /// [`row_bounds`](Self::row_bounds) of the text.
    pub fn text_bounds(&self, y: f32, line_h: f32) -> glyphon::TextBounds {
        self.row_bounds(self.text_x(), self.x + self.w, y, line_h)
    }
}

/// Resolve the cached `Layout` to clamped pixel window rects — or, before the
/// first `LayoutUpdate` (or a degenerate empty one), a single full-area
/// window over `fallback` (the primary view), unchanged from pre-split
/// painting. `layout_h` is the drawable height above the global status row;
/// server rects are cells from the last size it was told, so a resize racing
/// an in-flight `LayoutUpdate` can hand back rects past the current surface —
/// clamp, never trust (the TUI's `clamp_to_frame`). Per-window status rows
/// exist only in a real split (`windows.len() >= 2`): a never-split
/// connection's viewport is stamped at full drawable height, so a solo
/// status row would cover the last text line the server renders. `view_of` is
/// asked for each window's view and its first line, whose numbers size the
/// gutter.
pub(crate) fn layout_win_rects<'a>(
    layout: Option<&Layout>,
    fallback: Option<ViewId>,
    m: CellMetrics,
    width: f32,
    layout_h: f32,
    view_of: impl Fn(ViewId) -> Option<(&'a ViewState, u64)>,
) -> Vec<WinRect> {
    let Some(layout) = layout.filter(|layout| !layout.windows.is_empty()) else {
        return fallback.map_or_else(Vec::new, |view| {
            let win = WinRect {
                id: None,
                view,
                top_line: 0,
                x: 0.0,
                y: 0.0,
                w: width,
                h: layout_h,
                text_h: layout_h,
                gutter_w: 0.0,
                edge: width,
                focused: true,
            };
            vec![win.showing(view_of(view), m)]
        });
    };
    let split = layout.windows.len() >= 2;
    let right = |window: &iota_protocol::Window| window.x.saturating_add(window.width);
    let rightmost = layout.windows.iter().map(right).max();
    layout
        .windows
        .iter()
        .filter_map(|window| {
            let x = (window.x as f32 * m.cell_w).min(width);
            let y = (window.y as f32 * m.line_h).min(layout_h);
            let w = (window.width as f32 * m.cell_w).min(width - x);
            let h = (window.height as f32 * m.line_h).min(layout_h - y);
            if w <= 0.0 || h <= 0.0 {
                return None;
            }
            let text_h = if split { (h - m.line_h).max(0.0) } else { h };
            let win = WinRect {
                id: Some(window.id.0),
                view: window.view,
                top_line: 0,
                x,
                y,
                w,
                h,
                text_h,
                gutter_w: 0.0,
                edge: if rightmost == Some(right(window)) {
                    width
                } else {
                    x + w
                },
                focused: window.view == layout.focused,
            };
            Some(win.showing(view_of(window.view), m))
        })
        .collect()
}

/// The rows of text in the window showing `view`: the smaller one's when two
/// show it, because they have one position. `None` when none does.
pub(crate) fn rows_of(wins: &[WinRect], view: ViewId, m: CellMetrics) -> Option<u32> {
    let shown = wins.iter().filter(|win| win.view == view);
    shown.map(|win| u32::from(text_cells(win, m).1)).min()
}

/// The window whose rect contains pixel `(px, py)`, or `None` outside every
/// window (e.g. the global status row). The whole rect counts, per-window
/// status row included — hover wheel routing scrolls from anywhere over the
/// window (G4-6); click translation then drops status-row hits itself.
pub(crate) fn win_at(wins: &[WinRect], px: f32, py: f32) -> Option<&WinRect> {
    wins.iter()
        .find(|win| px >= win.x && px < win.x + win.w && py >= win.y && py < win.y + win.h)
}

// ── Panels (docs/display.org DV-11) ─────────────────────────────────────

/// A floating panel as one frame paints it. The last frame's are kept, so the
/// mouse is answered by what is on screen rather than by what the client has
/// been told since.
pub(crate) struct PaintedPanel {
    pub view: ViewId,
    /// Which state of the view's panel this is.
    pub serial: u64,
    /// x, y, width and height of the box in px, its border not included.
    pub rect: [f32; 4],
    /// The box with its border, as far as the window shows it.
    pub frame: [f32; 4],
    /// The height of a row, which the scale may have changed since.
    pub line_h: f32,
    /// Where the rows' text starts, right of the box's own left edge.
    pub text_x: f32,
    /// The rows that fit, and each one shaped.
    pub rows: Vec<PanelRow>,
    pub buffers: Vec<glyphon::Buffer>,
}

impl PaintedPanel {
    /// Lay `panel` out in `win`: `anchor_x` maps the anchor's line and column to px from the text's left
    /// edge, `shape` shapes one row. `None` when the anchor is off screen
    /// or there is no room for a row.
    pub fn lay_out(
        panel: &Panel,
        win: &WinRect,
        m: CellMetrics,
        anchor_x: impl FnOnce(u64, u64) -> f32,
        shape: impl FnMut(&[StyledSpan]) -> glyphon::Buffer,
    ) -> Option<Self> {
        let spot = panel_spot(panel.anchor, win, m, anchor_x)?;
        let mut rows = panel.rows.clone();
        let spans = rows.iter().map(|row| row.spans.as_slice());
        let mut buffers: Vec<glyphon::Buffer> = spans.map(shape).collect();
        let width = buffers
            .iter()
            .map(|buffer| x_of_byte(buffer, usize::MAX))
            .fold(0.0, f32::max);
        let mut rect = panel_rect(win, m, spot, width, rows.len())?;
        if spot == PanelSpot::Echo {
            // In line with the status text below it, which is not on a cell.
            let room = (win.w - rect[2]).max(0.0);
            rect[0] += (m.cell_w * 0.5).min(room);
        }
        let shown = (rect[3] / m.line_h).round() as usize;
        let text_x = rect[0];
        rows.truncate(shown);
        buffers.truncate(shown);
        let rect = pad(rect, win, m.cell_w);
        Some(PaintedPanel {
            view: panel.view,
            serial: panel.serial,
            rect,
            frame: bordered(rect, win),
            line_h: m.line_h,
            text_x,
            rows,
            buffers,
        })
    }

    /// The row under pixel `(px, py)`, which is inside the panel, and the char
    /// column of its text there. `None` on the border above and below the rows.
    pub fn cell_at(&self, px: f32, py: f32) -> Option<(usize, u64)> {
        let down = py - self.rect[1];
        if down < 0.0 {
            return None;
        }
        let row = (down / self.line_h) as usize;
        let text: String = self
            .rows
            .get(row)?
            .spans
            .iter()
            .map(|span| span.text.as_str())
            .collect();
        // The padding before the text belongs to its first character.
        let x = (px - self.text_x).max(0.0);
        Some((row, char_column_at_x(self.buffers.get(row)?, &text, x)))
    }

    /// The px extent of every span, row by row, from the box's left edge.
    pub fn extents(&self) -> Vec<Vec<(f32, f32)>> {
        let inset = self.text_x - self.rect[0];
        self.rows
            .iter()
            .zip(&self.buffers)
            .map(|(row, buffer)| {
                let mut byte = 0;
                row.spans
                    .iter()
                    .map(|span| {
                        let start = byte;
                        byte += span.text.len();
                        let (x0, x1) = span_extent(buffer, start, span.text.len());
                        (x0 + inset, x1 + inset)
                    })
                    .collect()
            })
            .collect()
    }
}

/// The panel whose box or border covers pixel `(px, py)`.
pub(crate) fn panel_at(panels: &[PaintedPanel], px: f32, py: f32) -> Option<&PaintedPanel> {
    panels.iter().find(|panel| {
        let [x, y, w, h] = panel.frame;
        px >= x && px < x + w && py >= y && py < y + h
    })
}

/// Whether `panel` has a place in `win`, for a reader that needs no geometry.
pub(crate) fn panel_shows(panel: &Panel, win: &WinRect, m: CellMetrics) -> bool {
    panel_spot(panel.anchor, win, m, |_, _| 0.0)
        .and_then(|spot| panel_rect(win, m, spot, 0.0, panel.rows.len()))
        .is_some()
}

/// `win` above its status row in whole cells, its gutter included. A window's
/// px size is a cell count times a fractional cell width, so the division may
/// land just under the count.
fn text_cells(win: &WinRect, m: CellMetrics) -> (u16, u16) {
    let cells = |px: f32, cell: f32| (px / cell + 0.01) as u16;
    (cells(win.w, m.cell_w), cells(win.text_h, m.line_h))
}

/// The cell of `win` a panel is placed next to, or `None` when its anchor
/// line is not on screen. An anchor scrolled out sideways holds to the text's
/// edge.
fn panel_spot(
    anchor: PanelAnchor,
    win: &WinRect,
    m: CellMetrics,
    anchor_x: impl FnOnce(u64, u64) -> f32,
) -> Option<PanelSpot> {
    let PanelAnchor::Text { line, col } = anchor else {
        return Some(PanelSpot::Echo);
    };
    let (columns, rows) = text_cells(win, m);
    let row = u16::try_from(line.checked_sub(win.top_line)?).ok()?;
    if row >= rows {
        return None;
    }
    let gutter = (win.gutter_w / m.cell_w).round() as u16;
    let col = (anchor_x(line, col) / m.cell_w).round() as u16;
    Some(PanelSpot::Cell {
        col: gutter.saturating_add(col).min(columns.saturating_sub(1)),
        row,
    })
}

/// The px rect of a panel's text, `rows` rows of which the widest is `width`
/// px: the shared placement rule in cells, scaled to the window.
fn panel_rect(
    win: &WinRect,
    m: CellMetrics,
    spot: PanelSpot,
    width: f32,
    rows: usize,
) -> Option<[f32; 4]> {
    let columns = (width / m.cell_w - 0.01).ceil() as u16;
    let rows = u16::try_from(rows).unwrap_or(u16::MAX);
    let placed = place_panel(spot, columns, rows, text_cells(win, m))?;
    Some([
        win.x + f32::from(placed.x) * m.cell_w,
        win.y + f32::from(placed.y) * m.line_h,
        f32::from(placed.width) * m.cell_w,
        f32::from(placed.height) * m.line_h,
    ])
}

/// `rect` with `by` px more on either side where `win` has them. The text
/// keeps to its cells, under the anchor it belongs to; the box around it hides
/// a whole cell of the text beneath instead of touching it.
fn pad([x, y, w, h]: [f32; 4], win: &WinRect, by: f32) -> [f32; 4] {
    let left = (x - by).max(win.x);
    let right = (x + w + by).min(win.x + win.w);
    [left, y, right - left, h]
}

/// How thick the border around a panel's box is, in px.
const PANEL_BORDER: f32 = 1.0;

/// `rect` with its border around it, cut off where `win`'s text area ends.
fn bordered([x, y, w, h]: [f32; 4], win: &WinRect) -> [f32; 4] {
    let left = (x - PANEL_BORDER).max(win.x);
    let top = (y - PANEL_BORDER).max(win.y);
    let right = (x + w + PANEL_BORDER).min(win.x + win.w);
    let bottom = (y + h + PANEL_BORDER).min(win.y + win.text_h);
    [left, top, right - left, bottom - top]
}

/// Everything of a panel but its glyphs, back to front: its `frame`, the box
/// `rect` in it, then each row's fill, span backgrounds and decorations.
/// `extents` are the spans' px extents from the box's left edge. In a row
/// without a fill the outer spans' backgrounds run on to the edges, so that it
/// reads as one bar too.
pub(crate) fn panel_quads(
    panel: &PaintedPanel,
    extents: &[Vec<(f32, f32)>],
    style_of: impl Fn(StyleId) -> ProtoStyle,
) -> Vec<Quad> {
    let [x, y, w, h] = panel.rect;
    let [frame_x, frame_y, frame_w, frame_h] = panel.frame;
    let line_h = panel.line_h;
    let mut quads = vec![
        solid(frame_x, frame_y, frame_w, frame_h, PROMPT_BORDER),
        solid(x, y, w, h, PROMPT_BG),
    ];
    for (r, (row, extents)) in panel.rows.iter().zip(extents).enumerate() {
        let row_y = y + r as f32 * line_h;
        let spans = &row.spans;
        let fill = fill_of(&row.hints).and_then(|style| style_of(style).bg);
        if let Some(fill) = fill {
            quads.push(solid(x, row_y, w, line_h, fill));
        }
        for (i, (span, &(x0, x1))) in spans.iter().zip(extents).enumerate() {
            let style = style_of(span.style);
            if let Some(bg) = style.bg {
                let runs_on = fill.is_none();
                let start = if runs_on && i == 0 { 0.0 } else { x0 };
                let end = if runs_on && i + 1 == spans.len() {
                    w
                } else {
                    x1.min(w)
                };
                if end > start {
                    quads.push(solid(x + start, row_y, end - start, line_h, bg));
                }
            }
            decoration_quads(&style, x + x0, x + x1.min(w), row_y, line_h, &mut quads);
        }
    }
    quads
}

// ── Quad builders ───────────────────────────────────────────────────────

/// Decoration thickness scaled to the line, kept visible at small sizes.
fn rule_thickness(line_h: f32) -> f32 {
    (line_h * 0.08).clamp(1.0, 3.0)
}

/// An opaque quad from an sRGB color (linearized — see `gfx::BG`).
pub(crate) fn solid(x: f32, y: f32, w: f32, h: f32, color: Rgb) -> Quad {
    Quad {
        pos: [x, y],
        size: [w, h],
        color: [lin(color.r), lin(color.g), lin(color.b), 1.0],
    }
}

/// The quads under a window's text to start from: a line's fill in one
/// rectangle from the gutter to the window's right edge (docs/display.org
/// DV-5), for each of `rows`, a y and its line's hints, cut to the window.
/// What spans paint is added after, so it lies on the fill.
pub(crate) fn fill_quads<'a>(
    win: &WinRect,
    rows: impl IntoIterator<Item = (f32, &'a [LineHint])>,
    style_of: impl Fn(StyleId) -> ProtoStyle,
    line_h: f32,
) -> Vec<Quad> {
    rows.into_iter()
        .filter_map(|(y, hints)| {
            let bg = style_of(fill_of(hints)?).bg?;
            let x = win.text_x();
            win.clip_to_fill(solid(x, y, win.edge - x, line_h, bg))
        })
        .collect()
}

/// Where a line number `width` px wide starts, right-aligned before the signs'
/// cell. `None` when the gutter has no room for all of its digits, since a part
/// of a number would name another line: it is as wide as the lines at rest
/// need, and one with more may be sliding out of the window. Without line
/// numbers it has room for none.
pub(crate) fn number_x(win: &WinRect, m: CellMetrics, width: f32) -> Option<f32> {
    let x = win.text_x() - m.cell_w - width;
    (x > win.x - 0.5).then_some(x)
}

/// The sign beside `line`, cut to its first grapheme cluster. A cluster that
/// is not one cell wide leaves the cell blank, as in the TUI: half of it says
/// nothing.
pub(crate) fn sign_cell(view: &ViewState, line: u64) -> Option<StyledSpan> {
    let sign = sign_of(view.line_hints.get(&line)?)?;
    let first = sign.text.graphemes(true).next()?;
    (first.width() == 1).then(|| StyledSpan {
        text: first.to_owned(),
        style: sign.style,
    })
}

/// The background and decorations of a sign over its whole cell.
pub(crate) fn sign_quads(
    win: &WinRect,
    y: f32,
    m: CellMetrics,
    style: &ProtoStyle,
    under: &mut Vec<Quad>,
    over: &mut Vec<Quad>,
) {
    let x = win.text_x() - m.cell_w;
    if let Some(bg) = style.bg {
        under.push(solid(x, y, m.cell_w, m.line_h, bg));
    }
    decoration_quads(style, x, win.text_x(), y, m.line_h, over);
}

/// The px x and advance of a caret in `win`, its text scrolled `left` px: at a
/// byte of its shaped line, or by `column` alone when the line is not at hand.
pub(crate) fn caret_extent(
    win: &WinRect,
    left: f32,
    line: Option<(&glyphon::Buffer, usize)>,
    column: u64,
    cell_w: f32,
) -> (f32, f32) {
    let (x, advance) = match line {
        Some((buffer, byte)) => (x_of_byte(buffer, byte), advance_at_byte(buffer, byte)),
        None => (column as f32 * cell_w, None),
    };
    (win.origin_x(left) + x, advance.unwrap_or(cell_w))
}

/// The rect an input method keeps clear for a caret at `x`, `y`, in the window
/// system's whole px: x, y, width and height.
pub(crate) fn ime_area(x: f32, y: f32, advance: f32, line_h: f32) -> (i32, i32, u32, u32) {
    let (w, h) = (advance.max(1.0).ceil(), line_h.ceil());
    (x as i32, y as i32, w as u32, h as u32)
}

/// Underline and strikethrough quads for one span extent, painted over the
/// glyphs. Every `UnderlineKind` degrades to a plain line in GC-1 (the
/// sanctioned lossy rendering — kind-faithful curls and dashes are later
/// polish); `underline_color` is honored, defaulting to the span's own color.
pub(crate) fn decoration_quads(
    style: &ProtoStyle,
    x0: f32,
    x1: f32,
    y: f32,
    line_h: f32,
    out: &mut Vec<Quad>,
) {
    let width = x1 - x0;
    if width <= 0.0 {
        return;
    }
    let th = rule_thickness(line_h);
    if style.underline.is_some() {
        let color = style.underline_color.or(style.fg).unwrap_or(Rgb {
            r: 0xD8,
            g: 0xDE,
            b: 0xE9,
        });
        out.push(solid(x0, y + line_h - th, width, th, color));
    }
    if style.strikethrough {
        let color = style.fg.unwrap_or(Rgb {
            r: 0xD8,
            g: 0xDE,
            b: 0xE9,
        });
        out.push(solid(x0, y + (line_h * 0.5 - th * 0.5), width, th, color));
    }
}

/// The caret quad for one cursor (P4-25 shapes): `x`/`advance` come from the
/// shaped layout, `alpha` distinguishes the primary caret from secondaries.
/// The block form paints *under* the glyphs (the pass draws it in the
/// under-text range) so the covered glyph stays legible; bar and underline
/// paint over.
pub(crate) fn caret_quad(
    shape: CursorShape,
    x: f32,
    y: f32,
    advance: f32,
    line_h: f32,
    alpha: f32,
) -> Quad {
    let fg = [lin(0xD8), lin(0xDE), lin(0xE9), alpha];
    let th = rule_thickness(line_h).max(2.0);
    match shape {
        CursorShape::Block => Quad {
            pos: [x, y],
            size: [advance, line_h],
            color: fg,
        },
        CursorShape::Bar => Quad {
            pos: [x, y],
            size: [th, line_h],
            color: fg,
        },
        CursorShape::Underline => Quad {
            pos: [x, y + line_h - th],
            size: [advance, th],
            color: fg,
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use iota_client::gallery;
    use iota_protocol::ServerNotification;

    fn span(text: &str, style: u32) -> StyledSpan {
        StyledSpan {
            text: text.to_owned(),
            style: StyleId(style),
        }
    }

    fn row(spans: Vec<StyledSpan>, hints: Vec<LineHint>) -> PanelRow {
        PanelRow { spans, hints }
    }

    // ── Separators inside a line ────────────────────────────────────────────

    #[test]
    fn a_separator_inside_a_line_starts_no_second_row() {
        let text = "a\u{1c}b\u{1d}c\u{1e}d\u{85}e\u{2029}f\u{2028}g\u{c}h";
        let row = one_row(text);
        let starts = |s: &str| s.char_indices().map(|(byte, _)| byte).collect::<Vec<_>>();
        assert_eq!(starts(&row), starts(text));
        assert!(matches!(one_row("plain\ttext"), Cow::Borrowed(_)));

        let mut fonts = crate::gfx::load_font_system();
        if fonts.db().is_empty() {
            return; // no fonts to shape with on this host
        }
        let shaped = shape_line(&mut fonts, None, 14.0, 18.0, 8, &[span(text, 0)], |_| {
            ProtoStyle::default()
        });
        assert_eq!(shaped.lines.len(), 1);
        assert_eq!(shaped.lines[0].text().len(), text.len());
    }

    #[test]
    fn a_panel_row_with_an_escape_and_a_newline_stays_on_one_row() {
        let text = "a\nb\rc\r\nd\u{1b}[2J";
        assert_eq!(one_row(text), "a b c  d\u{1b}[2J");
        let mut fonts = crate::gfx::load_font_system();
        if fonts.db().is_empty() {
            return; // no fonts to shape with on this host
        }
        let shaped = shape_line(&mut fonts, None, 14.0, 18.0, 8, &[span(text, 0)], |_| {
            ProtoStyle::default()
        });
        assert_eq!(shaped.lines.len(), 1);
        assert_eq!(shaped.layout_runs().count(), 1);
        assert_eq!(char_column_at_x(&shaped, text, f32::MAX), 12);

        // A status, a label and a prompt's question are one row too.
        let color = glyphon::Color::rgb(0, 0, 0);
        let shaped = shape_plain(&mut fonts, None, 14.0, 18.0, 8, text, color);
        assert_eq!(shaped.lines.len(), 1);
        assert_eq!(char_column_at_x(&shaped, text, f32::MAX), 12);
    }

    // ── LineCache invalidation (§6: the wrong-line-invalidation bug class) ──

    const V1: ViewId = ViewId(1);
    const V2: ViewId = ViewId(2);

    #[test]
    fn cache_hits_only_on_an_identical_span_vector() {
        let mut cache: LineCache<u32> = LineCache::new();
        cache.insert(V1, 5, vec![span("hello", 0)], 42);
        assert_eq!(cache.get(V1, 5, &[span("hello", 0)]), Some(&42));
        // Same text, different style id: a highlight change must reshape.
        assert_eq!(cache.get(V1, 5, &[span("hello", 1)]), None);
        // Different text on the same line.
        assert_eq!(cache.get(V1, 5, &[span("hellp", 0)]), None);
        // Same content on a different line.
        assert_eq!(cache.get(V1, 6, &[span("hello", 0)]), None);
        // Same line number in a different view (GC-4: split windows over
        // different buffers reuse line numbers).
        assert_eq!(cache.get(V2, 5, &[span("hello", 0)]), None);
    }

    #[test]
    fn cache_keys_views_independently() {
        let mut cache: LineCache<u32> = LineCache::new();
        cache.insert(V1, 0, vec![span("one", 0)], 1);
        cache.insert(V2, 0, vec![span("two", 0)], 2);
        assert_eq!(cache.get(V1, 0, &[span("one", 0)]), Some(&1));
        assert_eq!(cache.get(V2, 0, &[span("two", 0)]), Some(&2));
    }

    #[test]
    fn cache_survives_scroll_and_clear_empties_it() {
        let mut cache: LineCache<u32> = LineCache::new();
        cache.insert(V1, 100, vec![span("x", 0)], 1);
        // A scroll changes which lines are *read*, never entry validity.
        assert_eq!(cache.get(V1, 100, &[span("x", 0)]), Some(&1));
        cache.clear();
        assert_eq!(cache.get(V1, 100, &[span("x", 0)]), None);
    }

    #[test]
    fn eviction_keeps_the_viewport_neighborhood() {
        let mut cache: LineCache<u32> = LineCache::new();
        for line in 0..2000 {
            cache.insert(V1, line, vec![span("x", 0)], 0);
        }
        // 40 visible rows: the cap ((rows*8).max(256)) is exceeded, so only
        // the neighborhood [top - 3*rows, top + 4*rows) survives.
        cache.evict_distant(&[(V1, 1000)], 40);
        assert_eq!(cache.get(V1, 1000, &[span("x", 0)]), Some(&0));
        assert_eq!(cache.get(V1, 880, &[span("x", 0)]), Some(&0));
        assert_eq!(cache.get(V1, 500, &[span("x", 0)]), None);
        assert_eq!(cache.get(V1, 1500, &[span("x", 0)]), None);
    }

    #[test]
    fn eviction_drops_views_no_anchor_names() {
        let mut cache: LineCache<u32> = LineCache::new();
        for line in 0..600 {
            cache.insert(V1, line, vec![span("x", 0)], 0);
            cache.insert(V2, line, vec![span("x", 0)], 0);
        }
        // Only V1 is still on screen: V2's entries (its window closed) age
        // out entirely once the cap trips.
        cache.evict_distant(&[(V1, 0)], 40);
        assert_eq!(cache.get(V1, 0, &[span("x", 0)]), Some(&0));
        assert_eq!(cache.get(V2, 0, &[span("x", 0)]), None);
    }

    #[test]
    fn eviction_below_cap_is_a_no_op() {
        let mut cache: LineCache<u32> = LineCache::new();
        for line in 0..100 {
            cache.insert(V1, line, vec![span("x", 0)], 0);
        }
        cache.evict_distant(&[(V1, 5000)], 10);
        assert_eq!(cache.get(V1, 0, &[span("x", 0)]), Some(&0));
    }

    // ── animation-frame geometry (GC-2) ─────────────────────────────────

    #[test]
    fn visible_range_at_rest_is_the_grid() {
        // 101 rows of 20 px: exactly the GC-1 loop.
        assert_eq!(visible_range(0.0, 20.0, 2020.0), 0..101);
    }

    #[test]
    fn visible_range_extends_past_the_scrolled_edge() {
        // Content shifted down 10 px: half a row above the top is showing.
        assert_eq!(visible_range(10.0, 20.0, 2020.0), -1..101);
        // Shifted up 10 px: half a row past the bottom is showing.
        assert_eq!(visible_range(-10.0, 20.0, 2020.0), 0..102);
        // A whole-line offset includes the fully-revealed line above and
        // excludes the fully-hidden one below.
        assert_eq!(visible_range(20.0, 20.0, 2020.0), -1..100);
    }

    #[test]
    fn settle_px_keeps_the_caret_inside_the_window() {
        // Inside: unchanged (the caret's whole advance must fit).
        assert_eq!(settle_px(0.0, 50.0, 10.0, 200.0), 0.0);
        assert_eq!(settle_px(0.0, 190.0, 10.0, 200.0), 0.0);
        // Its right edge past the window: re-centred.
        assert_eq!(settle_px(0.0, 195.0, 10.0, 200.0), 95.0);
        assert_eq!(settle_px(100.0, 400.0, 10.0, 200.0), 300.0);
        // Left of the scroll: the same rule, floored at 0.
        assert_eq!(settle_px(100.0, 50.0, 10.0, 200.0), 0.0);
        assert_eq!(settle_px(300.0, 250.0, 10.0, 200.0), 150.0);
        // A window narrower than one caret changes nothing.
        assert_eq!(settle_px(30.0, 100.0, 10.0, 8.0), 30.0);
    }

    #[test]
    fn clip_quad_h_trims_to_the_box() {
        let quad = |x: f32, w: f32| Quad {
            pos: [x, 5.0],
            size: [w, 20.0],
            color: [0.0; 4],
        };
        let q = clip_quad_h(quad(100.0, 50.0), 90.0, 200.0).unwrap();
        assert_eq!((q.pos[0], q.size[0]), (100.0, 50.0));
        let q = clip_quad_h(quad(80.0, 50.0), 90.0, 200.0).unwrap();
        assert_eq!((q.pos[0], q.size[0]), (90.0, 40.0));
        let q = clip_quad_h(quad(180.0, 50.0), 90.0, 200.0).unwrap();
        assert_eq!((q.pos[0], q.size[0]), (180.0, 20.0));
        assert!(clip_quad_h(quad(10.0, 50.0), 90.0, 200.0).is_none());
        assert!(clip_quad_h(quad(210.0, 50.0), 90.0, 200.0).is_none());
    }

    #[test]
    fn clip_quad_rect_trims_to_the_window_text_rect() {
        let quad = |x: f32, y: f32, w: f32, h: f32| Quad {
            pos: [x, y],
            size: [w, h],
            color: [0.0; 4],
        };
        // Fully inside: untouched.
        let q = clip_quad_rect(quad(105.0, 100.0, 50.0, 20.0), 100.0, 0.0, 300.0, 2020.0).unwrap();
        assert_eq!((q.pos, q.size), ([105.0, 100.0], [50.0, 20.0]));
        // Straddling the window's top edge (a line sliding in mid-animation):
        // trimmed to start at the window top, not the screen top.
        let q = clip_quad_rect(quad(105.0, 92.0, 50.0, 20.0), 100.0, 100.0, 300.0, 2020.0).unwrap();
        assert_eq!((q.pos[1], q.size[1]), (100.0, 12.0));
        // Straddling the window's bottom (its status row): trimmed to end at it.
        let q = clip_quad_rect(quad(105.0, 2010.0, 50.0, 20.0), 100.0, 0.0, 300.0, 2020.0).unwrap();
        assert_eq!((q.pos[1], q.size[1]), (2010.0, 10.0));
        // Straddling a vertical-split boundary: trimmed horizontally too.
        let q = clip_quad_rect(quad(280.0, 100.0, 50.0, 20.0), 100.0, 0.0, 300.0, 2020.0).unwrap();
        assert_eq!((q.pos[0], q.size[0]), (280.0, 20.0));
        // Entirely outside any edge: dropped.
        assert!(
            clip_quad_rect(quad(105.0, 2020.0, 50.0, 20.0), 100.0, 0.0, 300.0, 2020.0).is_none()
        );
        assert!(
            clip_quad_rect(quad(310.0, 100.0, 50.0, 20.0), 100.0, 0.0, 300.0, 2020.0).is_none()
        );
        assert!(clip_quad_rect(quad(10.0, 100.0, 50.0, 20.0), 100.0, 0.0, 300.0, 2020.0).is_none());
    }

    // ── Layout window rects and hit-testing (GC-4) ──────────────────────

    use iota_protocol::{Place, Window, WindowId};

    const M: CellMetrics = CellMetrics {
        cell_w: 10.0,
        line_h: 20.0,
    };

    fn layout(windows: Vec<Window>, focused: ViewId) -> Layout {
        Layout { windows, focused }
    }

    fn window(id: u64, view: ViewId, x: u32, y: u32, width: u32, height: u32) -> Window {
        Window {
            id: WindowId(id),
            view,
            x,
            y,
            width,
            height,
        }
    }

    /// Windows whose views have not been sent yet.
    fn unsent(_: ViewId) -> Option<(&'static ViewState, u64)> {
        None
    }

    #[test]
    fn win_rects_map_cells_to_pixels_with_split_status_rows() {
        // Two stacked windows in a 100×51-cell grid (1000×1020 px of layout
        // area): a real split, so each loses one row to its status row.
        let l = layout(
            vec![window(1, V1, 0, 0, 100, 25), window(2, V2, 0, 25, 100, 26)],
            V2,
        );
        let wins = layout_win_rects(Some(&l), Some(V1), M, 1000.0, 1020.0, unsent);
        assert_eq!(wins.len(), 2);
        assert_eq!(
            (wins[0].x, wins[0].y, wins[0].w, wins[0].h),
            (0.0, 0.0, 1000.0, 500.0)
        );
        assert_eq!(wins[0].text_h, 480.0);
        assert!(!wins[0].focused);
        assert_eq!(
            (wins[1].y, wins[1].h, wins[1].text_h),
            (500.0, 520.0, 500.0)
        );
        assert!(wins[1].focused);
    }

    #[test]
    fn solo_window_keeps_its_full_rect_for_text() {
        // One window: no per-window status row (G3-6 — the server stamped
        // this connection's viewport at full drawable height).
        let l = layout(vec![window(1, V1, 0, 0, 100, 51)], V1);
        let wins = layout_win_rects(Some(&l), Some(V1), M, 1000.0, 1020.0, unsent);
        assert_eq!(wins.len(), 1);
        assert_eq!(wins[0].text_h, wins[0].h);
        assert!(wins[0].focused);
    }

    #[test]
    fn no_layout_falls_back_to_one_full_area_window() {
        let wins = layout_win_rects(None, Some(V1), M, 1000.0, 1020.0, unsent);
        assert_eq!(wins.len(), 1);
        assert_eq!(
            (wins[0].x, wins[0].y, wins[0].w, wins[0].h, wins[0].text_h),
            (0.0, 0.0, 1000.0, 1020.0, 1020.0)
        );
        assert_eq!(wins[0].id, None);
        assert!(wins[0].focused);
        // No fallback view either (pre-handshake): nothing to paint.
        assert!(layout_win_rects(None, None, M, 1000.0, 1020.0, unsent).is_empty());
    }

    #[test]
    fn oversized_rects_clamp_and_offscreen_windows_drop() {
        // A resize raced the layout: the server's rects outrun the surface.
        let l = layout(
            vec![
                window(1, V1, 0, 0, 200, 100),
                window(2, V2, 0, 100, 200, 100),
            ],
            V1,
        );
        let wins = layout_win_rects(Some(&l), Some(V1), M, 1000.0, 1020.0, unsent);
        // The first clamps to the drawable area; the second lies entirely
        // below it and drops.
        assert_eq!(wins.len(), 1);
        assert_eq!((wins[0].w, wins[0].h), (1000.0, 1020.0));
    }

    #[test]
    fn win_at_picks_the_window_under_the_pointer() {
        let l = layout(
            vec![window(1, V1, 0, 0, 100, 25), window(2, V2, 0, 25, 100, 26)],
            V1,
        );
        let wins = layout_win_rects(Some(&l), Some(V1), M, 1000.0, 1020.0, unsent);
        assert_eq!(win_at(&wins, 50.0, 50.0).map(|w| w.view), Some(V1));
        assert_eq!(win_at(&wins, 50.0, 600.0).map(|w| w.view), Some(V2));
        // The first window's status row still belongs to it (hover wheel
        // routing scrolls from anywhere over the window, G4-6).
        assert_eq!(win_at(&wins, 50.0, 490.0).map(|w| w.view), Some(V1));
        // Outside every window: the global status row's territory.
        assert!(win_at(&wins, 50.0, 1021.0).is_none());
        assert!(win_at(&wins, 1001.0, 50.0).is_none());
    }

    #[test]
    fn two_windows_of_a_view_are_laid_out_for_the_smaller() {
        let l = layout(
            vec![window(1, V1, 0, 0, 50, 12), window(2, V1, 0, 12, 50, 8)],
            V1,
        );
        let wins = layout_win_rects(Some(&l), None, M, 500.0, 400.0, unsent);
        assert_eq!(rows_of(&wins, V1, M), Some(7));
        assert_eq!(rows_of(&wins, V2, M), None);
    }

    // ── The gutter, fills and signs (docs/display.org DV-5, DV-6) ───────

    /// A view of the last lines of a buffer of `lines`, `rows` of them.
    fn end_of(lines: u64, rows: u64) -> ViewState {
        let top_line = lines.saturating_sub(rows);
        ViewState {
            place: Place {
                top_line,
                ..Place::default()
            },
            lines: (top_line..lines).map(|line| (line, vec![])).collect(),
            ..ViewState::default()
        }
    }

    /// The only window of a client `width` px wide and 12 rows high.
    fn solo(view: &ViewState, width: f32) -> WinRect {
        layout_win_rects(None, Some(V1), M, width, 240.0, |_| {
            Some((view, view.place.top_line))
        })[0]
    }

    #[test]
    fn the_gutter_is_the_same_width_in_both_clients() {
        for (lines, cells) in [(9, 4), (999, 4), (10_000, 6)] {
            let view = end_of(lines, 12);
            assert_eq!(gutter_cells(&view, view.place.top_line, 12, 80), cells);
            let win = solo(&view, 800.0);
            assert_eq!(win.gutter_w, f32::from(cells) * M.cell_w, "{lines} lines");
            assert_eq!((win.x, win.w), (0.0, 800.0));
            assert_eq!(win.text_x(), win.gutter_w);
            assert_eq!(win.text_w(), 800.0 - win.gutter_w);
        }
        // Room for the gutter and one cell of text, and for less than that.
        let view = end_of(9, 12);
        assert_eq!(solo(&view, 50.0).gutter_w, 40.0);
        assert_eq!(solo(&view, 49.0).gutter_w, 0.0);
        // A window whose view has not arrived has none, and neither has one
        // with no width at all.
        assert_eq!(
            layout_win_rects(None, Some(V1), M, 800.0, 240.0, unsent)[0].gutter_w,
            0.0
        );
        assert_eq!(solo(&view, 0.0).gutter_w, 0.0);
    }

    #[test]
    fn each_window_of_a_split_has_its_own_gutter() {
        let l = layout(
            vec![window(1, V1, 0, 0, 50, 12), window(2, V2, 50, 0, 50, 12)],
            V1,
        );
        // Eleven rows, above the status row.
        let (short, long) = (end_of(9, 11), end_of(10_000, 11));
        let view_of = |view| {
            let state = if view == V1 { &short } else { &long };
            Some((state, state.place.top_line))
        };
        let wins = layout_win_rects(Some(&l), None, M, 1000.0, 240.0, view_of);
        assert_eq!((wins[0].text_x(), wins[0].text_w()), (40.0, 460.0));
        assert_eq!((wins[1].text_x(), wins[1].text_w()), (560.0, 440.0));
        assert_eq!(wins[1].text_rect(), (560.0, 0.0, 440.0, 220.0));
    }

    #[test]
    fn scrolled_text_is_cut_at_the_gutter() {
        let mut win = solo(&end_of(9, 12), 800.0);
        assert_eq!(win.origin_x(95.0), -55.0);
        let color = Rgb { r: 1, g: 2, b: 3 };
        // A span from the third column on, scrolled so that its start is gone.
        let span = win.clip_to_text(solid(-25.0, 20.0, 100.0, 20.0, color));
        let span = span.unwrap();
        assert_eq!((span.pos, span.size), ([40.0, 20.0], [35.0, 20.0]));
        assert!(
            win.clip_to_text(solid(0.0, 20.0, 40.0, 20.0, color))
                .is_none()
        );
        let bounds = win.text_bounds(20.0, 20.0);
        assert_eq!((bounds.left, bounds.right), (40, 800));
        // Between two pixels a quad starts at the nearer one, and so do glyphs.
        win.gutter_w = 38.6;
        assert_eq!(win.text_bounds(20.0, 20.0).left, 39);
        // A row half above the window and one half below.
        assert_eq!(win.text_bounds(-10.0, 20.0).top, 0);
        assert_eq!(win.text_bounds(230.0, 20.0).bottom, 240);
    }

    #[test]
    fn a_fill_is_one_rectangle_from_the_gutter_to_the_right_edge() {
        let win = solo(&end_of(9, 12), 800.0);
        let bg = Rgb { r: 9, g: 0, b: 0 };
        let style_of = |id: StyleId| ProtoStyle {
            bg: (id.0 == 1).then_some(bg),
            ..ProtoStyle::default()
        };
        let filled = [LineHint::Fill(StyleId(1))];
        let only_a_sign = [LineHint::Sign(span("+", 1))];
        // A style with no background fills nothing.
        let colorless = [LineHint::Fill(StyleId(2))];
        let rows: [(f32, &[LineHint]); 4] = [
            (0.0, &[]),
            (20.0, &filled),
            (40.0, &only_a_sign),
            (60.0, &colorless),
        ];
        let quads = fill_quads(&win, rows, style_of, M.line_h);
        let expected = solid(40.0, 20.0, 760.0, 20.0, bg);
        assert_eq!(quads.len(), 1);
        assert_eq!(
            (quads[0].pos, quads[0].size, quads[0].color),
            (expected.pos, expected.size, expected.color)
        );
    }

    #[test]
    fn fills_reach_the_edge_past_the_last_whole_cell() {
        let l = layout(
            vec![window(1, V1, 0, 0, 50, 12), window(2, V2, 50, 0, 50, 12)],
            V1,
        );
        let view = end_of(9, 11);
        // 100 cells and 7 px, and 10 rows of the next window's height.
        let wins = layout_win_rects(Some(&l), None, M, 1007.0, 240.0, |_| Some((&view, 0)));
        assert_eq!((wins[0].edge, wins[1].edge), (500.0, 1007.0));
        // The text keeps to its cells.
        assert_eq!((wins[1].w, wins[1].text_w()), (500.0, 460.0));
        assert_eq!(wins[1].text_bounds(0.0, 20.0).right, 1000);

        let bg = Rgb { r: 9, g: 0, b: 0 };
        let style_of = |_| ProtoStyle {
            bg: Some(bg),
            ..ProtoStyle::default()
        };
        let filled = [LineHint::Fill(StyleId(1))];
        // At rest, and half scrolled out above and below.
        let rows = [(20.0, &filled[..]), (-10.0, &filled), (210.0, &filled)];
        let quads = |win| -> Vec<_> {
            let quads = fill_quads(win, rows, style_of, M.line_h);
            quads.iter().map(|quad| (quad.pos, quad.size)).collect()
        };
        let expected = |x, w| {
            [
                ([x, 20.0], [w, 20.0]),
                ([x, 0.0], [w, 10.0]),
                ([x, 210.0], [w, 10.0]),
            ]
        };
        assert_eq!(quads(&wins[0]), expected(40.0, 460.0));
        assert_eq!(quads(&wins[1]), expected(540.0, 467.0));

        let solo = solo(&view, 807.0);
        assert_eq!(solo.edge, 807.0);
    }

    #[test]
    fn a_number_wider_than_its_gutter_is_not_drawn() {
        // The gutter fits the lines at rest; a line above them may still be on
        // its way out.
        let win = solo(&end_of(999, 12), 800.0);
        assert_eq!(number_x(&win, M, 30.0), Some(0.0));
        assert_eq!(number_x(&win, M, 10.0), Some(20.0));
        assert_eq!(number_x(&win, M, 40.0), None);
        // Three advances need not add up to three cells exactly.
        assert!(number_x(&win, M, 30.001).is_some());
    }

    #[test]
    fn a_sign_covers_the_gutters_last_cell() {
        let win = solo(&end_of(9, 12), 800.0);
        let bg = Rgb { r: 9, g: 0, b: 0 };
        let style = ProtoStyle {
            bg: Some(bg),
            strikethrough: true,
            ..ProtoStyle::default()
        };
        let (mut under, mut over) = (Vec::new(), Vec::new());
        sign_quads(&win, 20.0, M, &style, &mut under, &mut over);
        assert_eq!((under.len(), over.len()), (1, 1));
        assert_eq!(
            (under[0].pos, under[0].size),
            ([30.0, 20.0], [10.0, M.line_h])
        );
        assert_eq!((over[0].pos[0], over[0].size[0]), (30.0, 10.0));
        assert!(win.clip_to_gutter(under[0]).is_some());
        assert!(win.clip_to_text(under[0]).is_none());
    }

    #[test]
    fn a_sign_is_cut_to_its_first_cluster() {
        let mut view = end_of(9, 12);
        for (text, shown) in [
            ("~>", Some("~")),
            ("e\u{301}x", Some("e\u{301}")),
            ("\u{1b}[", Some("\u{1b}")),
            ("", None),
            // Wider than the cell there is for it.
            ("漢", None),
            ("\u{1f44d}\u{1f3fb}", None),
        ] {
            view.line_hints
                .insert(3, vec![LineHint::Sign(span(text, 1))]);
            assert_eq!(
                sign_cell(&view, 3),
                shown.map(|text| span(text, 1)),
                "{text:?}"
            );
        }
        assert_eq!(sign_cell(&view, 4), None);
    }

    #[test]
    fn the_caret_and_the_ime_rectangle_start_after_the_gutter() {
        let win = solo(&end_of(10_000, 12), 800.0);
        let (x, advance) = caret_extent(&win, 0.0, None, 0, M.cell_w);
        assert_eq!((x, advance), (60.0, 10.0));
        assert_eq!(ime_area(x, 40.0, advance, M.line_h), (60, 40, 10, 20));
        // Scrolled so that column 30 is the first one shown.
        assert_eq!(caret_extent(&win, 300.0, None, 30, M.cell_w).0, 60.0);

        let mut fonts = crate::gfx::load_font_system();
        if fonts.db().is_empty() {
            return; // no fonts to shape with on this host
        }
        let shaped = shape_line(&mut fonts, None, 14.0, 18.0, 8, &[span("ab", 0)], |_| {
            ProtoStyle::default()
        });
        let at = |byte| caret_extent(&win, 0.0, Some((&shaped, byte)), 0, M.cell_w);
        assert_eq!(at(0).0, 60.0);
        assert_eq!(at(1).0, 60.0 + at(0).1);
        // Past the text there is no glyph to be as wide as.
        assert_eq!(at(2).1, M.cell_w);
    }

    // ── Panels (docs/display.org DV-11) ─────────────────────────────────

    /// A panel painted at `rect` in rows `line_h` high, away from its window's
    /// edges and with no glyphs.
    fn painted(
        view: ViewId,
        rect @ [x, y, w, h]: [f32; 4],
        line_h: f32,
        rows: Vec<PanelRow>,
    ) -> PaintedPanel {
        let blank = glyphon::Buffer::new_empty(glyphon::Metrics::new(16.0, line_h));
        PaintedPanel {
            view,
            serial: 1,
            rect,
            frame: [x - 1.0, y - 1.0, w + 2.0, h + 2.0],
            line_h,
            text_x: x,
            buffers: vec![blank; rows.len()],
            rows,
        }
    }

    /// The gallery fixture's panel, and its window in cells of 10 by 20 px.
    fn gallery_panel() -> (Panel, WinRect) {
        let mut layout = None;
        let mut panel = None;
        for message in gallery::numbered_messages() {
            match message {
                ServerNotification::LayoutUpdate(update) => layout = Some(update),
                ServerNotification::PanelUpdate(update) => panel = Some(update),
                _ => {}
            }
        }
        let (columns, rows) = gallery::SIZE;
        let (width, height) = (columns as f32 * M.cell_w, rows as f32 * M.line_h);
        // No line of the gallery has a number too wide for the least gutter.
        let view = ViewState::default();
        let wins = layout_win_rects(layout.as_ref(), None, M, width, height, |_| {
            Some((&view, 0))
        });
        (panel.unwrap(), wins[0])
    }

    #[test]
    fn the_gallery_panel_sits_where_the_tui_puts_it() {
        let (panel, win) = gallery_panel();
        let spot = panel_spot(panel.anchor, &win, M, |_, col| col as f32 * M.cell_w).unwrap();
        let width = panel
            .rows
            .iter()
            .map(|row| {
                row.spans
                    .iter()
                    .map(|s| s.text.chars().count())
                    .sum::<usize>()
            })
            .max()
            .unwrap();
        // The terminal's cells 29,3 and 43 by 4.
        assert_eq!(
            panel_rect(&win, M, spot, width as f32 * M.cell_w, panel.rows.len()),
            Some([290.0, 60.0, 430.0, 80.0])
        );
    }

    #[test]
    fn an_echo_panel_starts_where_the_status_text_does() {
        let (mut panel, win) = gallery_panel();
        panel.anchor = PanelAnchor::EchoArea;
        let unshaped =
            |_: &[StyledSpan]| glyphon::Buffer::new_empty(glyphon::Metrics::new(16.0, M.line_h));
        let painted = PaintedPanel::lay_out(&panel, &win, M, |_, _| 0.0, unshaped).unwrap();
        assert_eq!(painted.text_x, 5.0);
        assert_eq!(painted.rect, [0.0, 140.0, 25.0, 80.0]);
    }

    #[test]
    fn a_panels_border_ends_where_its_window_does() {
        let (mut panel, win) = gallery_panel();
        let unshaped =
            |_: &[StyledSpan]| glyphon::Buffer::new_empty(glyphon::Metrics::new(16.0, M.line_h));
        let at = |x| move |_, _| x;
        let inside = PaintedPanel::lay_out(&panel, &win, M, at(250.0), unshaped).unwrap();
        let [x, y, w, h] = inside.rect;
        assert_eq!(inside.frame, [x - 1.0, y - 1.0, w + 2.0, h + 2.0]);
        panel.anchor = PanelAnchor::EchoArea;
        let edge = PaintedPanel::lay_out(&panel, &win, M, at(0.0), unshaped).unwrap();
        let [x, y, w, h] = edge.rect;
        assert_eq!(x, win.x);
        assert_eq!(edge.frame, [x, y - 1.0, w + 1.0, h + 2.0]);
    }

    #[test]
    fn a_panel_follows_its_anchor_in_a_scrolled_offset_window() {
        let win = WinRect {
            id: Some(2),
            view: V2,
            top_line: 10,
            x: 200.0,
            y: 100.0,
            w: 200.0,
            h: 120.0,
            text_h: 100.0,
            gutter_w: 40.0,
            edge: 400.0,
            focused: false,
        };
        let text = |line| PanelAnchor::Text { line, col: 9 };
        let spot = |line, x: f32| panel_spot(text(line), &win, M, |_, _| x);
        assert_eq!(spot(11, 50.0), Some(PanelSpot::Cell { col: 9, row: 1 }));
        // Left of the scrolled text and past the right edge.
        assert_eq!(spot(11, -30.0), Some(PanelSpot::Cell { col: 4, row: 1 }));
        assert_eq!(spot(11, 900.0), Some(PanelSpot::Cell { col: 19, row: 1 }));
        // Above and below the window's lines there is nothing to show it at.
        assert_eq!(spot(9, 50.0), None);
        assert_eq!(spot(15, 50.0), None);

        let below = spot(11, 50.0).unwrap();
        assert_eq!(
            panel_rect(&win, M, below, 42.0, 2),
            Some([290.0, 140.0, 50.0, 40.0])
        );
        assert_eq!(
            panel_rect(&win, M, PanelSpot::Echo, 42.0, 2),
            Some([200.0, 140.0, 50.0, 40.0])
        );
    }

    #[test]
    fn the_box_is_a_cell_wider_than_its_text_where_the_window_is() {
        let win = WinRect {
            id: None,
            view: V1,
            top_line: 0,
            x: 200.0,
            y: 0.0,
            w: 100.0,
            h: 100.0,
            text_h: 100.0,
            gutter_w: 0.0,
            edge: 300.0,
            focused: true,
        };
        let padded = |x, w| pad([x, 20.0, w, 40.0], &win, 10.0);
        assert_eq!(padded(230.0, 40.0), [220.0, 20.0, 60.0, 40.0]);
        assert_eq!(padded(200.0, 40.0), [200.0, 20.0, 50.0, 40.0]);
        assert_eq!(padded(200.0, 100.0), [200.0, 20.0, 100.0, 40.0]);
    }

    #[test]
    fn a_row_without_a_fill_runs_its_outer_spans_to_the_edges() {
        let bg = |r| Rgb { r, g: 0, b: 0 };
        let style_of = |id: StyleId| ProtoStyle {
            bg: (id.0 != 0).then_some(bg(id.0 as u8)),
            ..ProtoStyle::default()
        };
        let rows = [
            row(vec![span("plain", 0), span("tail", 1)], vec![]),
            row(vec![span("key", 1), span("selected", 2)], vec![]),
        ];
        let extents = [
            vec![(0.0, 50.0), (50.0, 90.0)],
            vec![(10.0, 30.0), (30.0, 110.0)],
        ];
        let panel = painted(V1, [100.0, 40.0, 200.0, 40.0], 20.0, rows.to_vec());
        let quads = panel_quads(&panel, &extents, style_of);
        let of = |color: Rgb| -> Vec<([f32; 2], [f32; 2])> {
            let color = solid(0.0, 0.0, 0.0, 0.0, color).color;
            quads
                .iter()
                .filter(|quad| quad.color == color)
                .map(|quad| (quad.pos, quad.size))
                .collect()
        };
        assert_eq!(of(bg(2)), [([130.0, 60.0], [170.0, 20.0])]);
        // The first span's reaches the left edge; between spans each keeps to
        // its own glyphs.
        assert_eq!(
            of(bg(1)),
            [
                ([150.0, 40.0], [150.0, 20.0]),
                ([100.0, 60.0], [30.0, 20.0])
            ]
        );
        // The box is painted first, a pixel of border around it, so a span
        // without a background shows the box and not the text beneath.
        assert_eq!((quads[0].pos, quads[0].size), ([99.0, 39.0], [202.0, 42.0]));
        assert_eq!(
            (quads[1].pos, quads[1].size),
            ([100.0, 40.0], [200.0, 40.0])
        );
    }

    #[test]
    fn a_filled_panel_row_is_covered_to_its_edges_beneath_its_spans() {
        let bg = |r| Rgb { r, g: 0, b: 0 };
        let style_of = |id: StyleId| ProtoStyle {
            bg: (id.0 != 0).then_some(bg(id.0 as u8)),
            ..ProtoStyle::default()
        };
        let fill = |style| vec![LineHint::Fill(StyleId(style))];
        let rows = [
            row(vec![span("ab", 1)], fill(2)),
            // A style with no background fills nothing.
            row(vec![span("ab", 1)], fill(0)),
            row(vec![], fill(2)),
        ];
        let extents = [vec![(10.0, 30.0)], vec![(10.0, 30.0)], vec![]];
        let panel = painted(V1, [100.0, 40.0, 200.0, 60.0], 20.0, rows.to_vec());
        let quads = panel_quads(&panel, &extents, style_of);
        let expected = [
            solid(100.0, 40.0, 200.0, 20.0, bg(2)),
            solid(110.0, 40.0, 20.0, 20.0, bg(1)),
            solid(100.0, 60.0, 200.0, 20.0, bg(1)),
            solid(100.0, 80.0, 200.0, 20.0, bg(2)),
        ];
        let parts = |quads: &[Quad]| -> Vec<([f32; 2], [f32; 2], [f32; 4])> {
            quads.iter().map(|q| (q.pos, q.size, q.color)).collect()
        };
        assert_eq!(parts(&quads[2..]), parts(&expected));
    }

    #[test]
    fn a_painted_panel_answers_for_the_rows_it_shows() {
        let rows = || vec![row(vec![span("abc", 0)], vec![]); 2];
        // The second was painted at another scale than the first.
        let panels = [
            painted(V1, [0.0, 0.0, 50.0, 40.0], 20.0, rows()),
            painted(V2, [100.0, 40.0, 50.0, 60.0], 30.0, rows()),
        ];
        let at = |px, py| panel_at(&panels, px, py).map(|panel| panel.view);
        assert_eq!(at(100.0, 40.0), Some(V2));
        assert_eq!(at(150.9, 100.9), Some(V2));
        assert_eq!(at(120.0, 39.0), Some(V2));
        assert_eq!(at(49.0, 39.0), Some(V1));
        assert_eq!(at(99.0, 50.0), Some(V2));
        for (px, py) in [(98.9, 50.0), (151.0, 50.0), (120.0, 38.9), (120.0, 101.0)] {
            assert_eq!(at(px, py), None, "pixel {px},{py}");
        }
        assert_eq!(panels[1].cell_at(120.0, 69.0), Some((0, 3)));
        assert_eq!(panels[1].cell_at(120.0, 70.0), Some((1, 3)));
        // The border above and below is the panel's and no row's.
        assert_eq!(panels[1].cell_at(120.0, 39.5), None);
        assert_eq!(panels[1].cell_at(120.0, 100.0), None);
    }

    // ── byte/char column conversion (pure halves of the glyph walk) ─────

    #[test]
    fn byte_of_char_column_handles_multibyte() {
        assert_eq!(byte_of_char_column("hello", 3), 3);
        // Each CJK char is 3 UTF-8 bytes.
        assert_eq!(byte_of_char_column("日本語", 1), 3);
        assert_eq!(byte_of_char_column("日本語", 3), 9);
        // Past the end clamps to the length (end-of-line caret).
        assert_eq!(byte_of_char_column("abc", 100), 3);
        assert_eq!(byte_of_char_column("", 0), 0);
    }

    #[test]
    fn char_column_of_byte_inverts() {
        assert_eq!(char_column_of_byte("日本語", 3), 1);
        assert_eq!(char_column_of_byte("日本語", 9), 3);
        assert_eq!(char_column_of_byte("abc", 100), 3);
    }

    /// The shared grapheme fixture (docs/text-units.org TU-8): every cluster
    /// start the server can now land a caret on maps to a byte and back
    /// through the pure halves of the glyph walk. The glyph walk itself is
    /// the shaper's — a font-defined cluster this test cannot pin headlessly.
    #[test]
    fn fixture_cluster_starts_round_trip_through_the_column_halves() {
        let rows: Vec<(String, String, Vec<u64>)> =
            include_str!("../../tests/fixtures/graphemes.tsv")
                .lines()
                .map(|line| line.trim_end_matches('\r'))
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .map(|line| {
                    let mut fields = line.split('\t');
                    let label = fields.next().unwrap().to_owned();
                    let text = fields
                        .next()
                        .unwrap()
                        .split_whitespace()
                        .map(|hex| char::from_u32(u32::from_str_radix(hex, 16).unwrap()).unwrap())
                        .collect();
                    let boundaries = fields
                        .next()
                        .unwrap()
                        .split_whitespace()
                        .map(|n| n.parse().unwrap())
                        .collect();
                    (label, text, boundaries)
                })
                .collect();
        assert!(rows.len() > 15, "fixture loaded");
        for (label, text, boundaries) in &rows {
            for col in boundaries {
                let byte = byte_of_char_column(text, *col);
                assert!(text.is_char_boundary(byte), "{label}: column {col}");
                assert_eq!(
                    char_column_of_byte(text, byte),
                    *col,
                    "{label}: column {col}"
                );
            }
            let total = *boundaries.last().unwrap();
            assert_eq!(byte_of_char_column(text, total), text.len(), "{label}: end");
        }
    }

    // ── IME composition splice (GC-3) ───────────────────────────────────

    /// The spliced text re-concatenated — must always equal
    /// `before ++ preedit ++ after`.
    fn spliced_text(s: &SplicedLine) -> String {
        s.spans.iter().map(|sp| sp.text.as_str()).collect()
    }

    /// Resolve a synthetic span's style through the side table.
    fn style_at(s: &SplicedLine, i: usize) -> ProtoStyle {
        s.style(s.spans[i].style)
    }

    fn doc_style(id: u32) -> ProtoStyle {
        ProtoStyle {
            bold: id == 1,
            ..ProtoStyle::default()
        }
    }

    #[test]
    fn splice_mid_span_keeps_the_cut_spans_style() {
        let spans = [span("hello", 1)];
        let s = splice_preedit(&spans, |id| doc_style(id.0), 2, "あ", Some((0, 0)));
        assert_eq!(spliced_text(&s), "heあllo");
        assert_eq!(s.preedit_start, 2);
        // he / あ / llo — both document halves keep the bold style.
        assert_eq!(s.spans.len(), 3);
        assert!(style_at(&s, 0).bold);
        assert!(!style_at(&s, 1).bold);
        assert!(style_at(&s, 2).bold);
        // The preedit span's style is client-local: backdrop + underline.
        assert!(style_at(&s, 1).bg.is_some());
        assert!(style_at(&s, 1).underline.is_some());
    }

    #[test]
    fn splice_at_span_boundary_and_line_ends() {
        let spans = [span("ab", 0), span("cd", 1)];
        // Exactly between the spans.
        let s = splice_preedit(&spans, |id| doc_style(id.0), 2, "ん", None);
        assert_eq!(spliced_text(&s), "abんcd");
        assert_eq!(s.preedit_start, 2);
        // At the very start.
        let s = splice_preedit(&spans, |id| doc_style(id.0), 0, "ん", None);
        assert_eq!(spliced_text(&s), "んabcd");
        assert_eq!(s.preedit_start, 0);
        // At the very end.
        let s = splice_preedit(&spans, |id| doc_style(id.0), 4, "ん", None);
        assert_eq!(spliced_text(&s), "abcdん");
        assert_eq!(s.preedit_start, 4);
    }

    #[test]
    fn splice_clamps_past_the_end_and_handles_empty_lines() {
        let spans = [span("ab", 0)];
        let s = splice_preedit(&spans, |_| ProtoStyle::default(), 100, "x", None);
        assert_eq!(spliced_text(&s), "abx");
        assert_eq!(s.preedit_start, 2);
        // An empty line splices to just the composition.
        let s = splice_preedit(&[], |_| ProtoStyle::default(), 0, "字", None);
        assert_eq!(spliced_text(&s), "字");
        assert_eq!(s.preedit_start, 0);
        assert_eq!(s.spans.len(), 1);
    }

    #[test]
    fn splice_active_segment_splits_three_ways() {
        // "にほんご" with the converter's active segment on ほん (bytes 3..9).
        let s = splice_preedit(
            &[span("x", 0)],
            |_| ProtoStyle::default(),
            1,
            "にほんご",
            Some((3, 9)),
        );
        assert_eq!(spliced_text(&s), "xにほんご");
        // x / に / ほん / ご
        assert_eq!(s.spans.len(), 4);
        assert_eq!(s.spans[2].text, "ほん");
        assert_ne!(style_at(&s, 1).bg, style_at(&s, 2).bg);
        assert_eq!(style_at(&s, 1).bg, style_at(&s, 3).bg);
        // A reversed range is normalized, not panicked on.
        let r = splice_preedit(&[], |_| ProtoStyle::default(), 0, "にほんご", Some((9, 3)));
        assert_eq!(spliced_text(&r), "にほんご");
        assert_eq!(r.spans[1].text, "ほん");
    }

    #[test]
    fn splice_snaps_non_boundary_cursor_offsets() {
        // Byte 1 is inside に (3 bytes): snap down to 0 instead of panicking.
        let s = splice_preedit(&[], |_| ProtoStyle::default(), 0, "にほ", Some((1, 4)));
        assert_eq!(spliced_text(&s), "にほ");
        assert_eq!(s.spans[0].text, "に");
        assert_eq!(preedit_caret_byte(&s, "にほ", Some((1, 4))), Some(0));
        assert_eq!(preedit_caret_byte(&s, "にほ", None), None);
    }

    #[test]
    fn spliced_byte_mapping_shifts_the_tail() {
        let spans = [span("abcd", 0)];
        let s = splice_preedit(&spans, |_| ProtoStyle::default(), 2, "んん", None);
        // Before the insertion point: unchanged.
        assert_eq!(s.map_byte(1), 1);
        // At and after: shifted by the composition's byte length.
        assert_eq!(s.map_byte(2), 8);
        assert_eq!(s.map_byte(4), 10);
    }
}
