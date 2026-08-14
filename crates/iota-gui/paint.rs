//! Scene-building helpers: the per-line shaped-layout cache (§4 of
//! `docs/gui.md`) and the glyph-walk math that keeps paint, caret, and
//! hit-testing on one layout (GU-4/GU-7 — the three can never disagree
//! because they all read the same shaped line).

use std::collections::HashMap;

use iota_protocol::{CursorShape, Rgb, Style as ProtoStyle, StyleId, StyledSpan};

use crate::gfx::{DEFAULT_FG, Quad, base_attrs, lin};

/// Shaped-layout cache: one entry per absolute buffer line, keyed by the span
/// vector that produced it. Staleness is a key comparison at lookup time —
/// measured adequate at GC-0 (warm-cache prep ~330 µs for a full screen,
/// comparisons included) and simpler to keep correct than delta-driven
/// eviction: presence never has to be trusted. Callers `clear` on anything
/// that changes shaping globally (font size, scale, style-table redefinition)
/// and `evict_distant` to bound growth over long scrolls.
///
/// Generic over the cached value so invalidation is unit-testable without a
/// font system (`T = ()` in tests, a shaped `glyphon::Buffer` in production).
pub(crate) struct LineCache<T> {
    entries: HashMap<u64, Entry<T>>,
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

    /// The cached value for `line`, only if it was shaped from exactly
    /// `spans` — a changed span vector (text or style ids) is a miss.
    pub fn get(&self, line: u64, spans: &[StyledSpan]) -> Option<&T> {
        self.entries
            .get(&line)
            .filter(|entry| entry.key.as_slice() == spans)
            .map(|entry| &entry.value)
    }

    pub fn insert(&mut self, line: u64, key: Vec<StyledSpan>, value: T) {
        self.entries.insert(line, Entry { key, value });
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Bound the cache to the viewport's neighborhood once it outgrows a
    /// multiple of the visible row count: entries far from `top_line` are
    /// dropped. Purely a memory bound — `ViewState` owns the data, so an
    /// evicted line reshapes on its next visit (~37 µs, the GC-0 number).
    pub fn evict_distant(&mut self, top_line: u64, rows: u64) {
        let cap = (rows.saturating_mul(8)).max(256) as usize;
        if self.entries.len() <= cap {
            return;
        }
        let low = top_line.saturating_sub(rows.saturating_mul(3));
        let high = top_line.saturating_add(rows.saturating_mul(4));
        self.entries.retain(|line, _| (low..high).contains(line));
    }
}

/// A span's `fg`, or the window default.
pub(crate) fn span_color(style: &ProtoStyle) -> glyphon::Color {
    style
        .fg
        .map_or(DEFAULT_FG, |Rgb { r, g, b }| glyphon::Color::rgb(r, g, b))
}

/// Shape one logical line: a single shaping run over the concatenated span
/// texts (GU-7 — span boundaries color glyphs, never split the shaping
/// input, so ligatures survive a highlighter's span cuts), colored per span
/// at shape time. Width is unbounded (`set_size` width `None`): lines never
/// wrap, the paint bounds clip instead — which also keeps resizes from
/// invalidating shaped lines.
pub(crate) fn shape_line(
    font_system: &mut glyphon::FontSystem,
    family: Option<&str>,
    font_size: f32,
    line_h: f32,
    spans: &[StyledSpan],
    style_of: impl Fn(StyleId) -> ProtoStyle,
) -> glyphon::Buffer {
    let mut buffer = glyphon::Buffer::new(font_system, glyphon::Metrics::new(font_size, line_h));
    buffer.set_size(None, Some(line_h));
    let rich: Vec<(&str, glyphon::Attrs)> = spans
        .iter()
        .map(|span| {
            let style = style_of(span.style);
            let mut attrs = base_attrs(family).color(span_color(&style));
            if style.bold {
                attrs = attrs.weight(glyphon::Weight::BOLD);
            }
            if style.italic {
                attrs = attrs.style(glyphon::Style::Italic);
            }
            (span.text.as_str(), attrs)
        })
        .collect();
    buffer.set_rich_text(rich, &base_attrs(family), glyphon::Shaping::Advanced, None);
    buffer.shape_until_scroll(font_system, false);
    buffer
}

/// Shape a single-color line of chrome text (status bar, preedit overlay).
pub(crate) fn shape_plain(
    font_system: &mut glyphon::FontSystem,
    family: Option<&str>,
    font_size: f32,
    line_h: f32,
    text: &str,
    color: glyphon::Color,
) -> glyphon::Buffer {
    let mut buffer = glyphon::Buffer::new(font_system, glyphon::Metrics::new(font_size, line_h));
    buffer.set_size(None, Some(line_h));
    buffer.set_text(
        text,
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

/// Clip a content quad to `[0, bottom)` vertically. Quads riding an animation
/// offset would otherwise bleed into the status bar (backgrounds and carets
/// are drawn as quads, which no `TextBounds` clips).
pub(crate) fn clip_quad(quad: Quad, bottom: f32) -> Option<Quad> {
    let y0 = quad.pos[1].max(0.0);
    let y1 = (quad.pos[1] + quad.size[1]).min(bottom);
    if y1 <= y0 {
        return None;
    }
    Some(Quad {
        pos: [quad.pos[0], y0],
        size: [quad.size[0], y1 - y0],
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

    fn span(text: &str, style: u32) -> StyledSpan {
        StyledSpan {
            text: text.to_owned(),
            style: StyleId(style),
        }
    }

    // ── LineCache invalidation (§6: the wrong-line-invalidation bug class) ──

    #[test]
    fn cache_hits_only_on_an_identical_span_vector() {
        let mut cache: LineCache<u32> = LineCache::new();
        cache.insert(5, vec![span("hello", 0)], 42);
        assert_eq!(cache.get(5, &[span("hello", 0)]), Some(&42));
        // Same text, different style id: a highlight change must reshape.
        assert_eq!(cache.get(5, &[span("hello", 1)]), None);
        // Different text on the same line.
        assert_eq!(cache.get(5, &[span("hellp", 0)]), None);
        // Same content on a different line.
        assert_eq!(cache.get(6, &[span("hello", 0)]), None);
    }

    #[test]
    fn cache_survives_scroll_and_clear_empties_it() {
        let mut cache: LineCache<u32> = LineCache::new();
        cache.insert(100, vec![span("x", 0)], 1);
        // A scroll changes which lines are *read*, never entry validity.
        assert_eq!(cache.get(100, &[span("x", 0)]), Some(&1));
        cache.clear();
        assert_eq!(cache.get(100, &[span("x", 0)]), None);
    }

    #[test]
    fn eviction_keeps_the_viewport_neighborhood() {
        let mut cache: LineCache<u32> = LineCache::new();
        for line in 0..2000 {
            cache.insert(line, vec![span("x", 0)], 0);
        }
        // 40 visible rows: the cap ((rows*8).max(256)) is exceeded, so only
        // the neighborhood [top - 3*rows, top + 4*rows) survives.
        cache.evict_distant(1000, 40);
        assert_eq!(cache.get(1000, &[span("x", 0)]), Some(&0));
        assert_eq!(cache.get(880, &[span("x", 0)]), Some(&0));
        assert_eq!(cache.get(500, &[span("x", 0)]), None);
        assert_eq!(cache.get(1500, &[span("x", 0)]), None);
    }

    #[test]
    fn eviction_below_cap_is_a_no_op() {
        let mut cache: LineCache<u32> = LineCache::new();
        for line in 0..100 {
            cache.insert(line, vec![span("x", 0)], 0);
        }
        cache.evict_distant(5000, 10);
        assert_eq!(cache.get(0, &[span("x", 0)]), Some(&0));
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
    fn clip_quad_trims_to_the_text_region() {
        let quad = |y: f32, h: f32| Quad {
            pos: [5.0, y],
            size: [50.0, h],
            color: [0.0; 4],
        };
        // Fully inside: untouched.
        let q = clip_quad(quad(100.0, 20.0), 2020.0).unwrap();
        assert_eq!((q.pos[1], q.size[1]), (100.0, 20.0));
        // Straddling the top edge: trimmed to start at 0.
        let q = clip_quad(quad(-8.0, 20.0), 2020.0).unwrap();
        assert_eq!((q.pos[1], q.size[1]), (0.0, 12.0));
        // Straddling the status bar: trimmed to end at it.
        let q = clip_quad(quad(2010.0, 20.0), 2020.0).unwrap();
        assert_eq!((q.pos[1], q.size[1]), (2010.0, 10.0));
        // Entirely outside either edge: dropped.
        assert!(clip_quad(quad(-30.0, 20.0), 2020.0).is_none());
        assert!(clip_quad(quad(2020.0, 20.0), 2020.0).is_none());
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
