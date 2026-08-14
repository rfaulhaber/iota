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
}
