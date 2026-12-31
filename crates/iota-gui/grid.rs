//! A line as it is painted, and the cell grid (docs/display.org DV-9), where
//! every character has the cells a terminal gives it whatever font draws it.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use glyphon::cosmic_text::fontdb;
use glyphon::cosmic_text::skrifa::FontRef;
use glyphon::cosmic_text::skrifa::raw::TableProvider;
use iota_client::width::{cluster_width, painted};
use iota_protocol::{Rgb, Style as ProtoStyle, StyleId, StyledSpan};
use unicode_segmentation::UnicodeSegmentation;

use crate::gfx::base_attrs;
use crate::metrics::CellMetrics;
use crate::paint::{glyph_color, one_row, own_color, rows};

/// A line as it is painted: shaped in one run, or every cluster in its cells.
pub(crate) enum Shaped {
    Text(glyphon::Buffer),
    Grid(GridLine),
}

impl Shaped {
    /// Add what there is to draw of the line at `(x, y)` within `bounds`, text
    /// without a color of its own in `color`.
    pub fn draw<'a>(
        &'a self,
        (x, y): (f32, f32),
        bounds: glyphon::TextBounds,
        color: glyphon::Color,
        areas: &mut Vec<glyphon::TextArea<'a>>,
    ) {
        let area = |buffer, left, top, default_color| glyphon::TextArea {
            buffer,
            left,
            top,
            scale: 1.0,
            bounds,
            default_color,
            custom_glyphs: &[],
        };
        let line = match self {
            Shaped::Text(buffer) => return areas.push(area(buffer, x, y, color)),
            Shaped::Grid(line) => line,
        };
        let mut end = 0;
        for (&width, glyph) in line.widths.iter().zip(&line.glyphs) {
            let start = end;
            end += u32::from(width);
            let left = x + start as f32 * line.cell_w;
            if left >= bounds.right as f32 {
                break;
            }
            let in_sight = x + end as f32 * line.cell_w > bounds.left as f32;
            if let Some(glyph) = glyph.as_ref().filter(|_| in_sight) {
                let Cluster { buffer, dx, dy, .. } = &*glyph.cluster;
                let color = glyph.color.unwrap_or(color);
                areas.push(area(buffer, left + dx, y + dy, color));
            }
        }
    }
}

/// A [`Shaped`] line, or a buffer that is one, for the readers of a layout.
#[derive(Clone, Copy)]
pub(crate) enum Laid<'a> {
    Text(&'a glyphon::Buffer),
    Grid(&'a GridLine),
}

impl<'a> From<&'a Shaped> for Laid<'a> {
    fn from(line: &'a Shaped) -> Self {
        match line {
            Shaped::Text(buffer) => Laid::Text(buffer),
            Shaped::Grid(line) => Laid::Grid(line),
        }
    }
}

impl<'a> From<&'a glyphon::Buffer> for Laid<'a> {
    fn from(buffer: &'a glyphon::Buffer) -> Self {
        Laid::Text(buffer)
    }
}

/// A line of a cell grid, on one row.
pub(crate) struct GridLine {
    /// The byte each cluster starts at.
    pub starts: Vec<usize>,
    /// The bytes in the line.
    len: usize,
    /// The cells of each cluster.
    pub widths: Vec<u16>,
    /// What is drawn in them, `None` where that is nothing.
    glyphs: Vec<Option<GridGlyph>>,
    pub cell_w: f32,
}

struct GridGlyph {
    cluster: Rc<Cluster>,
    /// `None` for the color of the row's text.
    color: Option<glyphon::Color>,
}

/// Where cluster `k` of `clusters`, their widths in cells, starts. A product
/// and not a sum of advances, which would add up to something else.
pub(crate) fn grid_x(clusters: &[u16], k: usize, cell_w: f32) -> f32 {
    let before = clusters.iter().take(k).map(|&width| u32::from(width));
    before.sum::<u32>() as f32 * cell_w
}

impl GridLine {
    /// The cluster covering `byte`, or `None` past the end of the line.
    pub fn cluster_at(&self, byte: usize) -> Option<usize> {
        let begun = self.starts.partition_point(|&start| start <= byte);
        begun.checked_sub(1).filter(|_| byte < self.len)
    }

    /// Where cluster `k` starts, or the line ends if there is none.
    pub fn x(&self, k: usize) -> f32 {
        grid_x(&self.widths, k, self.cell_w)
    }

    /// The bytes cluster `k` covers.
    pub fn bytes(&self, k: usize) -> std::ops::Range<usize> {
        let at = |k: usize| self.starts.get(k).copied().unwrap_or(self.len);
        at(k)..at(k + 1)
    }

    /// The cluster whose cells contain `x`.
    pub fn cluster_at_x(&self, x: f32) -> Option<usize> {
        let mut end = 0;
        self.widths.iter().position(|&width| {
            end += u32::from(width);
            x < end as f32 * self.cell_w
        })
    }
}

/// One cluster shaped by itself, to be drawn wherever it occurs.
pub(crate) struct Cluster {
    buffer: glyphon::Buffer,
    /// The px it is moved right to begin at its cell's edge. Text that reads from
    /// the right is laid out from the end of its row, which need not be a whole
    /// number of advances away.
    dx: f32,
    /// The px it is moved down to stand on the baseline of the grid's own font: a
    /// row is centered by the metrics of the font it is shaped in, and this may
    /// be another.
    dy: f32,
    /// The cache's clock when it was last laid out.
    used: Cell<u64>,
}

/// The clusters of the grids on screen, by their text and whether it is bold
/// and italic: all of a style that matters to a shape. Callers `clear` it with
/// the size of the font.
pub(crate) struct ClusterCache {
    faces: [HashMap<Box<str>, Rc<Cluster>>; 4],
    /// The baseline of the grid's own font, once something was shaped.
    baseline: Option<f32>,
    /// The font that had the last character looked for, where the next one often
    /// is too.
    face: Option<fontdb::ID>,
    /// Ticks for every use.
    clock: u64,
}

impl ClusterCache {
    /// How many clusters stay when some are dropped: as many as two screens of
    /// 200 by 50 cells have that are different in every one, so that going back
    /// and forth between them shapes nothing.
    const KEPT: usize = 20_000;
    /// How many it takes for that. Looking for those to drop goes through them
    /// all, which half a screen of others pays for.
    const CAP: usize = Self::KEPT + 5_000;

    pub fn new() -> Self {
        ClusterCache {
            faces: Default::default(),
            baseline: None,
            face: None,
            clock: 0,
        }
    }

    pub fn clear(&mut self) {
        *self = Self::new();
    }

    pub fn len(&self) -> usize {
        self.faces.iter().map(HashMap::len).sum()
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn get(&mut self, face: usize, text: &str) -> Option<Rc<Cluster>> {
        let now = self.tick();
        let cluster = self.faces[face].get(text)?;
        cluster.used.set(now);
        Some(Rc::clone(cluster))
    }

    fn insert(&mut self, face: usize, text: &str, cluster: Cluster) -> Rc<Cluster> {
        cluster.used.set(self.tick());
        let cluster = Rc::new(cluster);
        self.faces[face].insert(text.into(), Rc::clone(&cluster));
        cluster
    }

    /// Once there are too many clusters to keep, drop those unused for the
    /// longest, but none that a line holds.
    pub fn trim(&mut self) {
        let len = self.len();
        if len <= Self::CAP {
            return;
        }
        let mut unheld = Vec::new();
        for cluster in self.faces.iter().flat_map(HashMap::values) {
            if Rc::strong_count(cluster) > 1 {
                self.clock += 1;
                cluster.used.set(self.clock);
            } else {
                unheld.push(cluster.used.get());
            }
        }
        unheld.sort_unstable();
        unheld.truncate(len - Self::KEPT);
        if let Some(&last) = unheld.last() {
            for face in &mut self.faces {
                face.retain(|_, cluster| cluster.used.get() > last);
            }
        }
    }
}

/// What lines are shaped with, and those of a cell grid laid out.
pub(crate) struct GridFont<'a> {
    pub font_system: &'a mut glyphon::FontSystem,
    pub clusters: &'a mut ClusterCache,
    pub family: Option<&'a str>,
    pub font_size: f32,
    pub m: CellMetrics,
    pub tab_width: u16,
}

impl GridFont<'_> {
    /// `text` shaped alone, by the cache if it was before.
    fn cluster(&mut self, text: &str, bold: bool, italic: bool) -> Rc<Cluster> {
        let face = usize::from(bold) * 2 + usize::from(italic);
        if let Some(cluster) = self.clusters.get(face, text) {
            return cluster;
        }
        let baseline = match self.clusters.baseline {
            Some(baseline) => baseline,
            None => {
                let baseline = baseline(&self.shape("M", false, false));
                *self.clusters.baseline.insert(baseline)
            }
        };
        let buffer = self.shape(text, bold, italic);
        let glyphs = rows(&buffer).first().map_or(&[][..], |row| &row.glyphs);
        let start = glyphs.iter().map(|g| g.x).reduce(f32::min).unwrap_or(0.0);
        let cluster = Cluster {
            dx: -start,
            dy: baseline - self::baseline(&buffer),
            buffer,
            used: Cell::default(),
        };
        self.clusters.insert(face, text, cluster)
    }

    fn shape(&mut self, text: &str, bold: bool, italic: bool) -> glyphon::Buffer {
        let metrics = glyphon::Metrics::new(self.font_size, self.m.line_h);
        let mut buffer = glyphon::Buffer::new(self.font_system, metrics);
        buffer.set_size(None, Some(self.m.line_h));
        buffer.set_monospace_width(Some(self.m.cell_w));
        let mut attrs = base_attrs(self.family);
        if bold {
            attrs = attrs.weight(glyphon::Weight::BOLD);
        }
        if italic {
            attrs = attrs.style(glyphon::Style::Italic);
        }
        // Looking for a glyph that is not there means shaping with every font
        // there is, close to a ms for each cluster, and leads to the same box.
        let shaping = if self.has_glyph(text, attrs.weight) {
            glyphon::Shaping::Advanced
        } else {
            glyphon::Shaping::Basic
        };
        buffer.set_text(&one_row(text), &attrs, shaping, None);
        buffer.shape_until_scroll(self.font_system, false);
        buffer
    }

    /// Whether some font may have a glyph for a character of `text`.
    fn has_glyph(&mut self, text: &str, weight: glyphon::Weight) -> bool {
        let mut faces = Vec::from_iter(self.clusters.face);
        faces.extend(self.font_system.db().faces().map(|face| face.id));
        text.chars().any(|c| {
            let font = faces.iter().copied().find(|&id| {
                let index = self.font_system.db().face(id).map_or(0, |face| face.index);
                let font = self.font_system.get_font(id, weight);
                font.is_some_and(|font| maps(font.data(), index, c))
            });
            self.clusters.face = font.or(self.clusters.face);
            font.is_some() || can_be_replaced(c)
        })
    }
}

/// Whether the font at `index` in `data` gives `c` a glyph, by a map of any format
/// the shaper reads: swash, which draws the glyphs, reads two of those only.
fn maps(data: &[u8], index: u32, c: char) -> bool {
    let font = FontRef::from_index(data, index);
    font.and_then(|font| font.cmap()).is_ok_and(|cmap| {
        let tables = cmap.encoding_records().iter();
        let mut tables = tables.filter_map(|record| record.subtable(cmap.offset_data()).ok());
        tables.any(|table| table.map_codepoint(c).is_some_and(|id| id.to_u32() != 0))
    })
}

/// Whether the shaper has other ways than a glyph to write `c`: it leaves out
/// what is not to be seen, and writes a blank, U+2011 and what has a canonical
/// decomposition with other characters. These are the blocks those are in, which
/// hold others too.
fn can_be_replaced(c: char) -> bool {
    matches!(
        c,
        '\0'..='\u{30ff}'
            | '\u{ac00}'..='\u{d7a3}'
            | '\u{f900}'..='\u{1d1ff}'
            | '\u{2f800}'..='\u{2fa1f}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// How far below its top a line's glyphs stand, in the whole px they are drawn
/// at.
fn baseline(buffer: &glyphon::Buffer) -> f32 {
    let run = buffer.layout_runs().next();
    run.map_or(0.0, |run| run.line_y.round())
}

/// Lay a line of a cell grid out: every grapheme cluster in the cells a terminal
/// gives it, whatever the font makes of it. A cluster takes the style of the
/// span it starts in, as in the TUI.
pub(crate) fn lay_grid(
    font: &mut GridFont,
    spans: &[StyledSpan],
    style_of: impl Fn(StyleId) -> ProtoStyle,
) -> GridLine {
    let text: String = spans.iter().map(|span| span.text.as_str()).collect();
    let mut line = GridLine {
        starts: Vec::with_capacity(text.len()),
        len: text.len(),
        widths: Vec::with_capacity(text.len()),
        glyphs: Vec::with_capacity(text.len()),
        cell_w: font.m.cell_w,
    };
    let mut spans = spans.iter();
    let mut span_end = 0;
    let mut style = ProtoStyle::default();
    let mut col = 0;
    for (start, cluster) in text.grapheme_indices(true) {
        while start >= span_end
            && let Some(span) = spans.next()
        {
            span_end += span.text.len();
            style = style_of(span.style);
        }
        let width = cluster_width(cluster, col, font.tab_width);
        col += width;
        let painted = painted(cluster, width);
        let shows = width > 0 && !painted.bytes().all(|byte| byte == b' ');
        line.starts.push(start);
        line.widths.push(u16::try_from(width).unwrap_or(u16::MAX));
        line.glyphs.push(shows.then(|| GridGlyph {
            cluster: font.cluster(&painted, style.bold, style.italic),
            color: own_color(&style).map(glyph_color),
        }));
    }
    line
}

/// The cluster `text` that a block caret covers, laid out once more to be drawn
/// on it in `color`, in the face of the `style` it has.
pub(crate) fn lay_covered(
    font: &mut GridFont,
    text: &str,
    style: &ProtoStyle,
    color: Rgb,
) -> GridLine {
    let span = StyledSpan {
        text: text.to_owned(),
        style: StyleId(0),
    };
    lay_grid(font, &[span], |_| ProtoStyle {
        fg: Some(color),
        bold: style.bold,
        italic: style.italic,
        ..ProtoStyle::default()
    })
}

/// [`crate::paint::char_geometry`] of a line in cells.
pub(crate) fn grid_geometry(line: &GridLine, text: &str) -> Vec<(usize, f32, f32)> {
    let mut placed = Vec::with_capacity(text.len());
    let mut before = 0;
    for (k, &width) in line.widths.iter().enumerate() {
        let chars = text[line.bytes(k)].chars().count();
        let each = f32::from(width) * line.cell_w / chars.max(1) as f32;
        let x = before as f32 * line.cell_w;
        placed.extend((0..chars).map(|at| (0, x + each * at as f32, each)));
        before += u32::from(width);
    }
    placed
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use iota_client::ViewState;
    use iota_protocol::CursorShape;

    use super::*;
    use crate::paint::tests::{BG, FG, Wrapper, attrs, fixture, solo, span};
    use crate::paint::{
        advance_at_byte, byte_of_char_column, caret_extent, char_column_at_x, char_geometry,
        cluster_under_caret, line_width, on_fill, shape_line, span_extents, text_color, x_of_byte,
    };

    /// Lays lines out in the cells of the host's monospace font.
    struct Grid {
        fonts: glyphon::FontSystem,
        clusters: ClusterCache,
        m: CellMetrics,
    }

    impl Grid {
        /// `None` where there are no fonts to shape with.
        fn new() -> Option<Self> {
            let Wrapper { fonts, cell } = Wrapper::new()?;
            Some(Grid {
                fonts,
                clusters: ClusterCache::new(),
                m: CellMetrics {
                    cell_w: cell,
                    line_h: 20.0,
                },
            })
        }

        fn lay(
            &mut self,
            spans: &[StyledSpan],
            style_of: impl Fn(StyleId) -> ProtoStyle,
        ) -> Shaped {
            Shaped::Grid(lay_grid(&mut self.font(), spans, style_of))
        }

        fn font(&mut self) -> GridFont<'_> {
            GridFont {
                font_system: &mut self.fonts,
                clusters: &mut self.clusters,
                family: None,
                font_size: 14.0,
                m: self.m,
                tab_width: 8,
            }
        }

        fn plain(&mut self, text: &str) -> Shaped {
            self.lay(&[span(text, 0)], |_| ProtoStyle::default())
        }
    }

    const EVERYWHERE: glyphon::TextBounds = glyphon::TextBounds {
        left: 0,
        top: 0,
        right: i32::MAX,
        bottom: i32::MAX,
    };

    /// What of `line` is drawn at x 100 and y 40: the x of each area, its top
    /// and its color.
    fn drawn(line: &Shaped, bounds: glyphon::TextBounds) -> Vec<(f32, f32, glyphon::Color)> {
        let mut areas = Vec::new();
        line.draw((100.0, 40.0), bounds, glyph_color(FG), &mut areas);
        areas
            .iter()
            .map(|area| (area.left, area.top, area.default_color))
            .collect()
    }

    #[test]
    fn a_cluster_starts_after_the_cells_before_it() {
        let widths = [1, 1, 2, 0, 1];
        let at: Vec<f32> = (0..=5).map(|k| grid_x(&widths, k, 8.4)).collect();
        assert_eq!(at, [0.0, 8.4, 2.0 * 8.4, 4.0 * 8.4, 4.0 * 8.4, 5.0 * 8.4]);
        // Far out too, where advances added up would have drifted.
        assert_eq!(grid_x(&[1; 200], 199, 8.4), 199.0 * 8.4);
    }

    #[test]
    fn the_grid_holds_under_a_fallback_font() {
        let Some(mut grid) = Grid::new() else { return };
        let cell = grid.m.cell_w;
        // Three times as wide as the font's, so no advance is right.
        for cell in [cell, cell * 3.0] {
            grid.m.cell_w = cell;
            grid.clusters.clear();
            let text = "ab漢c";
            let style_of = |id: StyleId| ProtoStyle {
                bg: (id.0 == 1).then_some(FG),
                ..ProtoStyle::default()
            };
            let spans = [span("ab", 0), span("漢", 1), span("c", 0)];
            let line = grid.lay(&spans, style_of);
            let x = |cells: f32| cells * cell;

            let areas = drawn(&line, EVERYWHERE);
            let lefts: Vec<f32> = areas.iter().map(|&(left, ..)| left - 100.0).collect();
            let expected: Vec<f32> = [0.0, 1.0, 2.0, 4.0]
                .iter()
                .map(|&cells| 100.0 + x(cells) - 100.0)
                .collect();
            assert_eq!(lefts, expected);

            let c = "ab漢".len();
            assert_eq!(x_of_byte(&line, c), (0, x(4.0)), "the caret");
            assert_eq!(x_of_byte(&line, text.len()), (0, x(5.0)));
            assert_eq!(advance_at_byte(&line, 2), Some(x(2.0)));
            assert_eq!(advance_at_byte(&line, text.len()), None);
            assert_eq!(cluster_under_caret(&line, 2, x(2.0)), Some((2, c, x(2.0))));
            for (at, col) in [(0.5, 0), (2.0, 2), (3.9, 2), (4.0, 3), (4.9, 3), (5.0, 4)] {
                assert_eq!(
                    char_column_at_x(&line, text, 0, x(at)),
                    col,
                    "a click at {at}"
                );
            }
            assert_eq!(span_extents(&line, 2, 3), [(0, x(2.0), x(4.0))]);
            assert_eq!(span_extents(&line, c, 1), [(0, x(4.0), x(5.0))]);
            assert_eq!(line_width(&line), x(5.0));
            let chars = char_geometry(&line, text);
            assert_eq!(chars[2..], [(0, x(2.0), x(2.0)), (0, x(4.0), x(1.0))]);
        }
    }

    #[test]
    fn the_clusters_of_a_line_share_its_baseline() {
        let Some(mut grid) = Grid::new() else { return };
        let line_y = |buffer: &glyphon::Buffer| buffer.layout_runs().next().unwrap().line_y;
        let line = grid.plain("a漢\u{5d0}");
        let mut areas = Vec::new();
        line.draw((0.0, 0.0), EVERYWHERE, glyph_color(FG), &mut areas);
        let on: Vec<f32> = areas
            .iter()
            .map(|area| area.top + line_y(area.buffer).round())
            .collect();
        assert_eq!(on, [on[0]; 3]);
        // Each begins at its own left edge, one that reads from the right too.
        for (area, cells) in areas.iter().zip([0.0, 1.0, 3.0]) {
            let x = area.left + rows(area.buffer)[0].glyphs[0].x;
            assert!((x - cells * grid.m.cell_w).abs() < 0.001, "{x}");
        }
    }

    #[test]
    fn only_clusters_in_sight_that_paint_something_are_drawn() {
        let Some(mut grid) = Grid::new() else { return };
        let cell = grid.m.cell_w;
        let line = grid.plain("a b\t\u{1b}c\u{200b}");
        // The tab ends at cell 8, and the escape is spelled out in two.
        let lefts = |bounds| -> Vec<f32> {
            let areas = drawn(&line, bounds);
            let cells = areas.iter().map(|&(left, ..)| (left - 100.0) / cell);
            cells.map(|cells| (cells * 10.0).round() / 10.0).collect()
        };
        assert_eq!(lefts(EVERYWHERE), [0.0, 2.0, 8.0, 10.0]);
        // Half of the escape is in sight, and so it is drawn and cut.
        let px = |cells: f32| (100.0 + cells * cell) as i32;
        let bounds = glyphon::TextBounds {
            left: px(9.0),
            right: px(10.0),
            ..EVERYWHERE
        };
        assert_eq!(lefts(bounds), [8.0]);
    }

    #[test]
    fn a_cluster_has_the_style_it_starts_in() {
        let Some(mut grid) = Grid::new() else { return };
        let cell = grid.m.cell_w;
        let red = Rgb { r: 9, g: 0, b: 0 };
        let style_of = |id: StyleId| ProtoStyle {
            fg: (id.0 == 1).then_some(red),
            ..ProtoStyle::default()
        };
        // The accent is in the second span, its letter in the first.
        let spans = [span("xe", 1), span("", 0), span("\u{301}y", 0)];
        let line = grid.lay(&spans, style_of);
        let colors: Vec<_> = drawn(&line, EVERYWHERE).iter().map(|area| area.2).collect();
        assert_eq!(
            colors,
            [glyph_color(red), glyph_color(red), glyph_color(FG)]
        );
        assert_eq!(span_extents(&line, 0, 2), [(0, 0.0, 2.0 * cell)]);
        assert_eq!(span_extents(&line, 2, 3), [(0, 2.0 * cell, 3.0 * cell)]);
        assert_eq!(span_extents(&line, 2, 0), []);
    }

    #[test]
    fn a_caret_in_a_grid_takes_at_least_a_cell() {
        let Some(mut grid) = Grid::new() else { return };
        let cell = grid.m.cell_w;
        // A mark with nothing to stand on is a cluster of no cells.
        let line = grid.plain("\u{301}a漢");
        assert_eq!(advance_at_byte(&line, 0), Some(cell));
        assert_eq!(advance_at_byte(&line, 2), Some(cell));
        assert_eq!(advance_at_byte(&line, 3), Some(2.0 * cell));
        // The letter is in the cell the caret takes, and is repainted on it.
        assert_eq!(cluster_under_caret(&line, 0, 0.0), Some((2, 3, 0.0)));
        assert_eq!(cluster_under_caret(&line, 2, 0.0), Some((2, 3, 0.0)));

        // Of a wide one only the half in that cell is.
        let line = grid.plain("\u{301}漢");
        let whole = "\u{301}漢".len();
        assert_eq!(cluster_under_caret(&line, 0, 0.0), Some((2, whole, 0.0)));
        let win = solo(&ViewState::default(), 400.0);
        let covered = |byte| {
            let at = Some((&line, byte));
            let (_, x, advance) = caret_extent(&win, 0.0, CursorShape::Block, at, 0, grid.m);
            let bounds = win.caret_bounds((x, 0.0), advance, 20.0);
            let start = win.text_x();
            [bounds.left, bounds.right].map(|edge| ((edge as f32 - start) / cell).round())
        };
        assert_eq!(covered(0), [0.0, 1.0]);
        assert_eq!(covered(2), [0.0, 2.0]);
    }

    /// Each client-side form of a line has the mixed color in it, while text that
    /// is not dim is left to take its row's when it is drawn.
    #[test]
    fn a_line_is_laid_out_in_the_colors_it_has_on_its_fill() {
        let Some(mut grid) = Grid::new() else { return };
        let red = Rgb { r: 255, g: 0, b: 0 };
        let fill = ProtoStyle {
            fg: Some(red),
            bg: Some(FG),
            ..attrs(ProtoStyle::REVERSE)
        };
        let style_of = |id: StyleId| on_fill(attrs(id.0), Some(&fill));
        let dim = glyph_color(text_color(&attrs(ProtoStyle::DIM), Some(&fill)));
        let spans = [span("a", 0), span("b", ProtoStyle::DIM)];

        let line = shape_line(&mut grid.fonts, None, 14.0, 20.0, 8, None, &spans, style_of);
        let glyphs = &rows(&line)[0].glyphs;
        assert_eq!(glyphs[0].color_opt, None);
        assert_eq!(glyphs[1].color_opt, Some(dim));

        let line = grid.lay(&spans, style_of);
        let colors: Vec<_> = drawn(&line, EVERYWHERE).iter().map(|area| area.2).collect();
        assert_eq!(colors, [glyph_color(FG), dim]);
    }

    #[test]
    fn a_covered_cluster_keeps_its_face() {
        let Some(mut grid) = Grid::new() else { return };
        let style = ProtoStyle {
            bold: true,
            italic: true,
            ..attrs(ProtoStyle::DIM)
        };
        let line = grid.lay(&[span("a", 0)], |_| style);
        let Shaped::Grid(line) = &line else { panic!() };
        let covered = lay_covered(&mut grid.font(), "a", &style, BG);
        let glyph = |line: &GridLine| Rc::clone(&line.glyphs[0].as_ref().unwrap().cluster);
        assert!(Rc::ptr_eq(&glyph(line), &glyph(&covered)));
        let color = covered.glyphs[0].as_ref().unwrap().color;
        assert_eq!(color, Some(glyph_color(BG)));
    }

    #[test]
    fn a_cluster_is_shaped_once_for_every_cell_and_color() {
        let Some(mut grid) = Grid::new() else { return };
        let first = grid.lay(&[span("aab", 0), span("a", 1)], |id| ProtoStyle {
            fg: (id.0 == 1).then_some(BG),
            ..ProtoStyle::default()
        });
        assert_eq!(grid.clusters.len(), 2);
        let bold = grid.lay(&[span("a", 0)], |_| ProtoStyle {
            bold: true,
            ..ProtoStyle::default()
        });
        assert_eq!(grid.clusters.len(), 3);
        drop((first, bold));
        grid.clusters.trim();
        assert_eq!(grid.clusters.len(), 3, "not while it is small");
        grid.clusters.clear();
        assert_eq!(grid.clusters.len(), 0);
    }

    /// Lay out a screen of 200 by 50 cells that are all different, the one for
    /// `page`, and hold it.
    fn screen(clusters: &mut ClusterCache, page: usize) -> Vec<Rc<Cluster>> {
        let empty = || Cluster {
            buffer: glyphon::Buffer::new_empty(glyphon::Metrics::new(14.0, 20.0)),
            dx: 0.0,
            dy: 0.0,
            used: Cell::default(),
        };
        let mut lay = |cell: usize| {
            let text = format!("{page} {cell}");
            let kept = clusters.get(0, &text);
            kept.unwrap_or_else(|| clusters.insert(0, &text, empty()))
        };
        (0..10_000).map(&mut lay).collect()
    }

    #[test]
    fn two_screens_stay_and_the_longest_unused_goes() {
        let mut clusters = ClusterCache::new();
        let kept = |clusters: &ClusterCache| {
            [0, 1, 2, 3].map(|page| {
                let page = page.to_string();
                let texts = clusters.faces[0].keys();
                texts.filter(|text| text.starts_with(&page)).count()
            })
        };
        for page in [0, 1, 0, 1, 0] {
            drop(screen(&mut clusters, page));
            clusters.trim();
        }
        assert_eq!(kept(&clusters), [10_000, 10_000, 0, 0]);
        // The second screen is the one that was laid out longer ago.
        let third = screen(&mut clusters, 2);
        clusters.trim();
        assert_eq!(kept(&clusters), [10_000, 0, 10_000, 0]);
        // What is still on screen stays, though the first was used after it.
        drop(screen(&mut clusters, 0));
        drop(screen(&mut clusters, 3));
        clusters.trim();
        assert_eq!(kept(&clusters), [0, 0, 10_000, 10_000]);
        drop(third);
    }

    /// Skipping the search for a glyph changes nothing that is drawn, whether the
    /// fonts of the host have these characters or not.
    #[test]
    fn a_character_no_font_has_is_drawn_as_the_same_box() {
        let Some(mut grid) = Grid::new() else { return };
        let mut font = grid.font();
        assert!(font.has_glyph("\u{10fffd}a", glyphon::Weight::NORMAL));
        // Private use, not assigned, rare; and one that decomposes, one that is a
        // blank, and two that are not to be seen.
        for c in "\u{10fffd}\u{e123}\u{2ffff}\u{2ceb0}\u{2fa1d}\u{2003}\u{fff0}\u{e01ff}".chars() {
            let c = c.to_string();
            let glyphs = |buffer: &glyphon::Buffer| {
                let glyphs = rows(buffer)[0].glyphs.iter();
                let glyphs = glyphs.map(|glyph| (glyph.font_id, glyph.glyph_id));
                glyphs.collect::<Vec<_>>()
            };
            let spans = [span(&c, 0)];
            let plain = |_| ProtoStyle::default();
            let searched = shape_line(font.font_system, None, 14.0, 20.0, 8, None, &spans, plain);
            let shaped = font.shape(&c, false, false);
            assert_eq!(glyphs(&shaped), glyphs(&searched), "{c:?}");
        }
    }

    /// The bytes of a font of this host with `map` for its character map, or
    /// `None` where there is none in a file of its own.
    fn font_with_map(fonts: &glyphon::FontSystem, map: &[u8]) -> Option<Vec<u8>> {
        let u16_at = |data: &[u8], at: usize| u16::from_be_bytes([data[at], data[at + 1]]);
        let mut ids = fonts.db().faces().map(|face| face.id);
        ids.find_map(|id| {
            let alone = |data: &[u8], _| (!data.starts_with(b"ttcf")).then(|| data.to_vec());
            let mut data = fonts.db().with_face_data(id, alone)??;
            // Where the table is follows its name and its checksum.
            let tables = 0..usize::from(u16_at(&data, 4));
            let mut records = tables.map(|table| 12 + 16 * table);
            let record = records.find(|&at| data[at..].starts_with(b"cmap"))?;
            data.resize(data.len().next_multiple_of(4), 0);
            for (at, value) in [(record + 8, data.len()), (record + 12, map.len())] {
                data[at..at + 4].copy_from_slice(&u32::try_from(value).ok()?.to_be_bytes());
            }
            data.extend(map);
            Some(data)
        })
    }

    /// A font can map its characters in ways that only few do, and the shaper
    /// knows them.
    #[test]
    fn a_character_is_found_whatever_format_its_font_maps_it_in() {
        let Some(grid) = Grid::new() else { return };
        // U+E123 to glyph 5, by a trimmed table and by a range of one glyph.
        let formats: [&[u16]; 3] = [
            &[6, 12, 0, 0xe123, 1, 5],
            &[10, 0, 0, 22, 0, 0, 0, 0xe123, 0, 1, 5],
            &[13, 0, 0, 28, 0, 0, 0, 1, 0, 0xe123, 0, 0xe123, 0, 5],
        ];
        for format in formats {
            // One table, for all of Unicode on Windows, after this header.
            let words = [&[0, 1, 3, 10, 0, 12], format].concat();
            let map: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
            let Some(data) = font_with_map(&grid.fonts, &map) else {
                return;
            };
            let mut db = fontdb::Database::new();
            db.load_font_data(data);
            let mut grid = Grid {
                fonts: glyphon::FontSystem::new_with_locale_and_db("en-US".to_owned(), db),
                clusters: ClusterCache::new(),
                m: grid.m,
            };
            let mut font = grid.font();
            let shaped = font.shape("\u{e123}", false, false);
            assert_eq!(rows(&shaped)[0].glyphs[0].glyph_id, 5, "{format:?}");
            assert!(!font.has_glyph("\u{e124}", glyphon::Weight::NORMAL));
        }
    }

    /// The shared fixture (docs/text-units.org TU-8) in cells: as wide as in
    /// the TUI, and every cell answers with the start of a cluster.
    #[test]
    fn fixture_rows_take_the_cells_of_a_terminal() {
        let Some(mut grid) = Grid::new() else { return };
        for (label, text, boundaries, cells) in &fixture() {
            let line = grid.plain(text);
            let cell = grid.m.cell_w;
            assert_eq!(line_width(&line), f32::from(*cells) * cell, "{label}");
            for x in 0..*cells {
                let col = char_column_at_x(&line, text, 0, (f32::from(x) + 0.5) * cell);
                assert!(boundaries.contains(&col), "{label}: cell {x}, column {col}");
                let (_, back) = x_of_byte(&line, byte_of_char_column(text, col));
                assert!(back <= f32::from(x) * cell, "{label}: cell {x}");
            }
        }
    }
}
