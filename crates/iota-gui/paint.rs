//! Scene-building helpers: the per-line shaped-layout cache (§4 of
//! `docs/gui.org`) and the glyph-walk math that keeps paint, caret, and
//! hit-testing on one layout (GU-4/GU-7 — the three can never disagree
//! because they all read the same shaped line).

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use glyphon::cosmic_text::{LayoutGlyph, LayoutLine, fontdb};
use iota_client::ViewState;
use iota_client::gutter::{fill_of, gutter_cells, sign_of};
use iota_client::layout::{RowRef, wraps};
use iota_client::panel::{PanelSpot, place_panel};
use iota_client::width::{cluster_width, painted};
use iota_protocol::{
    CursorShape, Layout, LineHint, Panel, PanelAnchor, PanelRow, Rgb, Style as ProtoStyle, StyleId,
    StyledSpan, ViewId,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::gfx::{BG_SRGB, DEFAULT_FG, Quad, base_attrs, lin};
use crate::metrics::CellMetrics;
use crate::{PROMPT_BG, PROMPT_BORDER};

/// Shaped-layout cache: one entry per (view, wrap width, absolute buffer line),
/// keyed by the span vector that produced it and the fill its colors depend on
/// ([`fill_behind`]). The width is in whole px, `None` where lines are not
/// broken, and tells two windows of one view apart that break its lines at
/// different places. Staleness is a key comparison at lookup time — measured
/// adequate at GC-0 (warm-cache prep ~330 µs for a full screen, comparisons
/// included) and simpler to keep correct than delta-driven eviction: presence
/// never has to be trusted. Callers `clear` on anything that changes shaping
/// globally (font size, scale, style-table redefinition) and `evict_distant` to
/// bound growth over long scrolls.
///
/// Generic over the cached value so invalidation is unit-testable without a
/// font system (`T = ()` in tests, a line in its [`Shaped`] form in production).
pub(crate) struct LineCache<T> {
    entries: HashMap<(ViewId, Option<u32>, u64), Entry<T>>,
}

struct Entry<T> {
    key: Vec<StyledSpan>,
    fill: Option<StyleId>,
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
    pub fn get(
        &self,
        view: ViewId,
        wrap: Option<u32>,
        line: u64,
        spans: &[StyledSpan],
    ) -> Option<&T> {
        self.entries
            .get(&(view, wrap, line))
            .filter(|entry| entry.key.as_slice() == spans)
            .map(|entry| &entry.value)
    }

    /// Whether the entry [`get`](Self::get) answers with has its colors from
    /// `fill` too. They move nothing, so a reader of the layout need not ask.
    pub fn is_painted(
        &self,
        view: ViewId,
        wrap: Option<u32>,
        line: u64,
        spans: &[StyledSpan],
        fill: Option<StyleId>,
    ) -> bool {
        let entry = self.entries.get(&(view, wrap, line));
        entry.is_some_and(|entry| entry.fill == fill && entry.key.as_slice() == spans)
    }

    pub fn insert(
        &mut self,
        view: ViewId,
        wrap: Option<u32>,
        line: u64,
        (key, fill): (Vec<StyledSpan>, Option<StyleId>),
        value: T,
    ) {
        self.entries
            .insert((view, wrap, line), Entry { key, fill, value });
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Bound the cache to the painted viewports' neighborhoods once it
    /// outgrows a multiple of the visible row count: entries far from every
    /// anchor — and entries for views no anchor names (their window closed), or
    /// for a width it no longer has — are dropped. Purely a memory bound —
    /// `ViewState` owns the data, so an evicted line reshapes on its next visit
    /// (~37 µs, the GC-0 number). `anchors` is each painted window's view, wrap
    /// width and first line.
    pub fn evict_distant(&mut self, anchors: &[(ViewId, Option<u32>, u64)], rows: u64) {
        let cap = (rows.saturating_mul(8)).max(256) as usize * anchors.len().max(1);
        if self.entries.len() <= cap {
            return;
        }
        self.entries.retain(|(view, wrap, line), _| {
            anchors.iter().any(|(anchor_view, anchor_wrap, top)| {
                let low = top.saturating_sub(rows.saturating_mul(3));
                let high = top.saturating_add(rows.saturating_mul(4));
                (anchor_view, anchor_wrap) == (view, wrap) && (low..high).contains(line)
            })
        });
    }
}

// ── Colors (docs/display.org DV-4) ──────────────────────────────────────

fn rgb(color: glyphon::Color) -> Rgb {
    Rgb {
        r: color.r(),
        g: color.g(),
        b: color.b(),
    }
}

pub(crate) fn glyph_color(Rgb { r, g, b }: Rgb) -> glyphon::Color {
    glyphon::Color::rgb(r, g, b)
}

/// The colors `style` comes to, background and text: the window's own where it
/// has none, swapped for a reversed style, and then the text of a dim one
/// halfway to what is behind it.
pub(crate) fn resolve(style: &ProtoStyle) -> (Option<Rgb>, Rgb) {
    let (mut bg, mut fg) = (style.bg, style.fg.unwrap_or(rgb(DEFAULT_FG)));
    if style.reverse() {
        (bg, fg) = (Some(fg), bg.unwrap_or(rgb(BG_SRGB)));
    }
    if style.dim() {
        let behind = bg.unwrap_or(rgb(BG_SRGB));
        fg = Rgb {
            r: fg.r.midpoint(behind.r),
            g: fg.g.midpoint(behind.g),
            b: fg.b.midpoint(behind.b),
        };
    }
    (bg, fg)
}

/// The color of text in `style`, or `None` when nothing in it says one and the
/// text takes [`default_color`].
fn own_color(style: &ProtoStyle) -> Option<Rgb> {
    let plain = style.fg.is_none() && style.bg.is_none() && !style.dim() && !style.reverse();
    (!plain).then(|| resolve(style).1)
}

/// The color of text without one of its own in a row filled in the style `fill`:
/// on swapped colors it is swapped too, as it is in a terminal's cells.
pub(crate) fn default_color(fill: Option<&ProtoStyle>) -> Rgb {
    match fill {
        Some(fill) if fill.reverse() => fill.bg.unwrap_or(rgb(BG_SRGB)),
        _ => rgb(DEFAULT_FG),
    }
}

/// Whether text in `style` is dim and fades toward the fill of its row, having
/// no background of its own to fade toward.
fn fades(style: &ProtoStyle) -> bool {
    style.dim() && style.bg.is_none() && !style.reverse()
}

/// `style` as text has it in a row filled in the style `fill`: dim text gets the
/// colors it is mixed from. Other text without a color keeps [`default_color`],
/// which is given to a line when it is drawn.
pub(crate) fn on_fill(style: ProtoStyle, fill: Option<&ProtoStyle>) -> ProtoStyle {
    if !fades(&style) {
        return style;
    }
    ProtoStyle {
        fg: style.fg.or_else(|| Some(default_color(fill))),
        bg: fill.and_then(|fill| resolve(fill).0),
        ..style
    }
}

/// The style in `hints` that a line of `spans` is filled in, if its shaped colors
/// depend on it ([`on_fill`]).
pub(crate) fn fill_behind(
    hints: &[LineHint],
    spans: &[StyledSpan],
    style_of: impl Fn(StyleId) -> ProtoStyle,
) -> Option<StyleId> {
    fill_of(hints).filter(|_| spans.iter().any(|span| fades(&style_of(span.style))))
}

/// The color of text in `style` in a row filled in the style `fill`.
fn text_color(style: &ProtoStyle, fill: Option<&ProtoStyle>) -> Rgb {
    own_color(&on_fill(*style, fill)).unwrap_or_else(|| default_color(fill))
}

/// The colors of a caret over text in `style`, in a row filled in the style
/// `fill`: the caret's own, and that of the glyph a block one covers. They are
/// the window's swapped, and over swapped colors those before the swap. The
/// glyph of dim text fades toward the caret, which is what it stands on.
pub(crate) fn caret_colors(style: &ProtoStyle, fill: Option<&ProtoStyle>) -> (Rgb, Rgb) {
    let swapped_fill = fill.filter(|fill| style.bg.is_none() && fill.reverse());
    let swapped = Some(style).filter(|style| style.reverse()).or(swapped_fill);
    let under = if let Some(swapped) = swapped {
        ProtoStyle {
            attrs: style.attrs & !ProtoStyle::REVERSE,
            ..*swapped
        }
    } else {
        ProtoStyle {
            attrs: style.attrs | ProtoStyle::REVERSE,
            ..ProtoStyle::default()
        }
    };
    let (caret, glyph) = resolve(&under);
    (caret.unwrap_or(rgb(BG_SRGB)), glyph)
}

// ── Shaping ─────────────────────────────────────────────────────────────

/// `text` with the characters the shaper would start another row at replaced.
/// It splits text at every bidi paragraph separator, while an editor line ends
/// only at LF, CRLF or a lone CR and may hold the rest, and a panel row or a
/// message may hold any of them. Each stand-in is a blank of the same byte
/// length, so glyph offsets still index the line.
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
/// texts (GU-7 — span boundaries color glyphs, never split the shaping input,
/// so ligatures survive a highlighter's span cuts), colored per span at shape
/// time, but for text that takes its row's color. Without a `wrap_width` the
/// line is one row however long, and the paint bounds clip it, which also keeps
/// resizes from invalidating it. With one it breaks where it would be wider: at
/// a space, behind a `-` or `/`, or inside a word that no row can hold. Where
/// exactly is for the shaper to say, and another client can break elsewhere
/// (docs/display.org DV-8). Tabs shape to the next stop of `tab_width` (DP-15),
/// counted from the start of the line on every row: the tab glyph's advance is
/// the distance to its stop, so every reader of the layout — caret, click,
/// accessibility — sees it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn shape_line(
    font_system: &mut glyphon::FontSystem,
    family: Option<&str>,
    font_size: f32,
    line_h: f32,
    tab_width: u16,
    wrap_width: Option<f32>,
    spans: &[StyledSpan],
    style_of: impl Fn(StyleId) -> ProtoStyle,
) -> glyphon::Buffer {
    let mut buffer = glyphon::Buffer::new(font_system, glyphon::Metrics::new(font_size, line_h));
    // A height would leave the rows below it unshaped.
    let height = wrap_width.is_none().then_some(line_h);
    buffer.set_size(wrap_width, height);
    buffer.set_wrap(glyphon::Wrap::WordOrGlyph);
    buffer.set_tab_width(tab_width);
    let texts: Vec<Cow<'_, str>> = spans.iter().map(|span| one_row(&span.text)).collect();
    let rich: Vec<(&str, glyphon::Attrs)> = spans
        .iter()
        .zip(&texts)
        .map(|(span, text)| {
            let style = style_of(span.style);
            let mut attrs = base_attrs(family);
            if let Some(color) = own_color(&style) {
                attrs = attrs.color(glyph_color(color));
            }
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

// ── The cell grid (docs/display.org DV-9) ───────────────────────────────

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
    starts: Vec<usize>,
    /// The bytes in the line.
    len: usize,
    /// The cells of each cluster.
    widths: Vec<u16>,
    /// What is drawn in them, `None` where that is nothing.
    glyphs: Vec<Option<GridGlyph>>,
    cell_w: f32,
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
    fn cluster_at(&self, byte: usize) -> Option<usize> {
        let begun = self.starts.partition_point(|&start| start <= byte);
        begun.checked_sub(1).filter(|_| byte < self.len)
    }

    /// Where cluster `k` starts, or the line ends if there is none.
    fn x(&self, k: usize) -> f32 {
        grid_x(&self.widths, k, self.cell_w)
    }

    /// The bytes cluster `k` covers.
    fn bytes(&self, k: usize) -> std::ops::Range<usize> {
        let at = |k: usize| self.starts.get(k).copied().unwrap_or(self.len);
        at(k)..at(k + 1)
    }

    /// The cluster whose cells contain `x`.
    fn cluster_at_x(&self, x: f32) -> Option<usize> {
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

/// What a line of a cell grid is laid out with.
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
                let font = self.font_system.get_font(id, weight);
                font.is_some_and(|font| font.as_swash().charmap().map(c) != 0)
            });
            self.clusters.face = font.or(self.clusters.face);
            font.is_some() || can_be_replaced(c)
        })
    }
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
            byte.saturating_add(self.preedit_len)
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
// position identically for paint, caret, and click. A line of a cell grid has
// its places by the cell instead ([`GridLine`]), and is read the same way.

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

/// The rows a line was shaped into. A blank that a row breaks at has no glyph
/// on either one.
fn rows(buffer: &glyphon::Buffer) -> &[LayoutLine] {
    let line = buffer.lines.first();
    line.and_then(|line| line.layout_opt())
        .map_or(&[], Vec::as_slice)
}

/// Whether every row has text, and after that of the row above it. A line with
/// text that reads from the right can be broken with its end above its start, or
/// with a row that is empty.
fn in_order(buffer: &glyphon::Buffer) -> bool {
    let shaped = buffer.lines.first().and_then(|line| line.shape_opt());
    shaped.is_none_or(|shaped| shaped.spans.iter().all(|run| !run.level.is_rtl()))
}

/// Where a row's text ends.
fn row_end_x(row: &LayoutLine) -> f32 {
    row.glyphs.iter().map(|g| g.x + g.w).fold(0.0, f32::max)
}

/// The row `byte` is on: that of the glyph covering it, or for a blank the line
/// broke at, that of the glyph before. Past the end of the line it is the last
/// row, and for a cluster the line broke in the middle of, its first one.
pub(crate) fn row_of_byte<'a>(line: impl Into<Laid<'a>>, byte: usize) -> usize {
    let buffer = match line.into() {
        Laid::Text(buffer) => buffer,
        Laid::Grid(_) => return 0,
    };
    let rows = rows(buffer);
    let len = buffer.lines.first().map_or(0, |line| line.text().len());
    if rows.len() < 2 || byte >= len {
        return rows.len().saturating_sub(1);
    }
    if in_order(buffer) {
        let begun = rows.partition_point(|row| row.glyphs.first().is_none_or(|g| g.start <= byte));
        let starts = rows[begun.saturating_sub(1)].glyphs.iter().map(|g| g.start);
        let start = starts
            .take_while(|&start| start <= byte)
            .last()
            .unwrap_or(0);
        return rows.partition_point(|row| row.glyphs.last().is_none_or(|g| g.start < start));
    }
    let mut found = (0, None);
    for (at, row) in rows.iter().enumerate() {
        for glyph in row.glyphs.iter().filter(|glyph| glyph.start <= byte) {
            if found.1.is_none_or(|start| glyph.start > start) {
                found = (at, Some(glyph.start));
            }
        }
    }
    found.0
}

/// The glyph cluster covering `byte`.
fn glyph_at_byte(buffer: &glyphon::Buffer, byte: usize) -> Option<&LayoutGlyph> {
    let row = rows(buffer).get(row_of_byte(buffer, byte))?;
    row.glyphs.iter().find(|g| (g.start..g.end).contains(&byte))
}

/// The caret position for `byte`: its row and the left edge of the glyph
/// cluster covering it, or the row's advance width past the last glyph. A
/// column inside a multi-char cluster (a ligature) sits at the cluster's left
/// edge — the cluster is one glyph; there is no interior position to point at.
pub(crate) fn x_of_byte<'a>(line: impl Into<Laid<'a>>, byte: usize) -> (usize, f32) {
    let buffer = match line.into() {
        Laid::Text(buffer) => buffer,
        Laid::Grid(line) => {
            let k = line.cluster_at(byte).unwrap_or(line.widths.len());
            return (0, line.x(k));
        }
    };
    let row = row_of_byte(buffer, byte);
    let end_x = || rows(buffer).get(row).map_or(0.0, row_end_x);
    let x = glyph_at_byte(buffer, byte).map_or_else(end_x, |glyph| glyph.x);
    (row, x)
}

/// The advance width of a line shaped into one row.
pub(crate) fn line_width<'a>(line: impl Into<Laid<'a>>) -> f32 {
    x_of_byte(line, usize::MAX).1
}

/// The advance width of the glyph cluster covering `byte` — the block caret's
/// width, so the block spans the whole glyph on a double-width char. `None`
/// past the end of the line and on a blank it broke at.
pub(crate) fn advance_at_byte<'a>(line: impl Into<Laid<'a>>, byte: usize) -> Option<f32> {
    match line.into() {
        Laid::Text(buffer) => glyph_at_byte(buffer, byte).map(|glyph| glyph.w),
        Laid::Grid(line) => {
            let k = line.cluster_at(byte)?;
            // A caret on a cluster of no cells has to show.
            Some(f32::from(line.widths[k].max(1)) * line.cell_w)
        }
    }
}

/// The byte range and the x of the glyph cluster a block caret for `byte` covers
/// when it is painted at `x`: the text to repaint in the background color over
/// the caret (a terminal's reverse-video cursor, done with paint). That is the
/// one at `byte`, or the last of the row for a caret held inside the window
/// ([`caret_extent`]). `None` where there is no glyph.
pub(crate) fn cluster_under_caret<'a>(
    line: impl Into<Laid<'a>>,
    byte: usize,
    x: f32,
) -> Option<(usize, usize, f32)> {
    let buffer = match line.into() {
        Laid::Text(buffer) => buffer,
        // A line on one row has no caret held at the window's edge.
        Laid::Grid(line) => {
            // On a cluster of no cells it covers the one that comes after.
            let k = line.cluster_at(byte)?;
            let widths = line.widths.iter().skip(k);
            let k = k + widths.take_while(|&&width| width == 0).count();
            let bytes = line.bytes(k);
            return Some((bytes.start, bytes.end, line.x(k)));
        }
    };
    let (row, own_x) = x_of_byte(buffer, byte);
    let glyph = if own_x - x < 0.5 {
        glyph_at_byte(buffer, byte)?
    } else {
        glyph_at_x(rows(buffer).get(row)?, x + 0.5)?
    };
    Some((glyph.start, glyph.end, glyph.x))
}

/// The glyph cluster of `row` whose pixel span contains `x`.
fn glyph_at_x(row: &LayoutLine, x: f32) -> Option<&LayoutGlyph> {
    row.glyphs.iter().find(|g| x >= g.x && x < g.x + g.w)
}

/// The inverse: the char column whose glyph's pixel span on `row` contains `x` —
/// the TUI's containment convention (G4-2/G4-6: clicking either half of a wide
/// glyph targets that char), resolved through the shaped layout instead of
/// cell division. Past the last glyph, the end-of-line column, or on a row that
/// goes on below the last column that is still on it.
pub(crate) fn char_column_at_x<'a>(
    line: impl Into<Laid<'a>>,
    text: &str,
    row: usize,
    x: f32,
) -> u64 {
    let buffer = match line.into() {
        Laid::Text(buffer) => buffer,
        Laid::Grid(line) => {
            let k = line.cluster_at_x(x).unwrap_or(line.widths.len());
            return char_column_of_byte(text, line.bytes(k).start);
        }
    };
    let rows = rows(buffer);
    if let Some(glyph) = rows.get(row).and_then(|row| glyph_at_x(row, x)) {
        return char_column_of_byte(text, glyph.start);
    }
    if row + 1 >= rows.len() {
        return text.chars().count() as u64;
    }
    // A row with no character of its own ends where the text above it does.
    let own_end = |at: usize| {
        let own = |glyph: &&LayoutGlyph| row_of_byte(buffer, glyph.start) == at;
        rows[at].glyphs.iter().filter(own).map(|g| g.end).max()
    };
    let end = (0..=row).rev().find_map(own_end).unwrap_or(0);
    let starts = rows.iter().flat_map(|row| &row.glyphs).map(|g| g.start);
    let next = starts.filter(|&start| start >= end).min();
    char_column_of_byte(text, next.unwrap_or(text.len())).saturating_sub(1)
}

/// The pieces of the span starting at byte `start` with byte length `len`, each a
/// row and the pixel extent `[x0, x1)` on it: for background and decoration quads
/// over exactly the glyphs the span colored. A row can have several where text
/// runs both ways, and has none where the span colors no glyph.
pub(crate) fn span_extents<'a>(
    line: impl Into<Laid<'a>>,
    start: usize,
    len: usize,
) -> Vec<(usize, f32, f32)> {
    let end = start + len;
    let buffer = match line.into() {
        Laid::Text(buffer) => buffer,
        // A cluster belongs to the span it starts in ([`lay_grid`]).
        Laid::Grid(line) => {
            let x = |byte| line.x(line.starts.partition_point(|&start| start < byte));
            let (x0, x1) = (x(start), x(end));
            return Vec::from_iter((x1 > x0).then_some((0, x0, x1)));
        }
    };
    // A cluster cut by a span belongs to the one that has its end.
    let inside = |glyph: &LayoutGlyph| glyph.end > start && glyph.end <= end;
    let within = if in_order(buffer) {
        row_of_byte(buffer, start)..=row_of_byte(buffer, end)
    } else {
        0..=rows(buffer).len().saturating_sub(1)
    };
    let rows = rows(buffer).iter().enumerate();
    rows.take(within.end() + 1)
        .skip(*within.start())
        .flat_map(|(at, row)| {
            let runs = row.glyphs.chunk_by(move |a, b| inside(a) == inside(b));
            let colored = runs.filter(move |run| run.first().is_some_and(inside));
            colored.map(move |run| {
                let x0 = run.iter().map(|g| g.x).fold(f32::INFINITY, f32::min);
                (at, x0, run.iter().map(|g| g.x + g.w).fold(0.0, f32::max))
            })
        })
        .filter(|(_, x0, x1)| x1 > x0)
        .collect()
}

/// Per-character (row, x, advance) for the accessibility tree (GC-5): one walk
/// over the shaped layout, distributing each glyph cluster's extent evenly
/// across the characters it covers — a ligature's chars split it, a wide
/// glyph's one char takes it all. A blank the line broke at has no width, at the
/// end of the row it follows. Positions are line-origin-relative,
/// `x_of_byte`'s frame. Complex clusters shaped as several glyphs over one
/// byte range keep the last glyph's share (approximate, accepted); RTL runs
/// break the LTR monotonicity the AT assumes (value and caret stay correct,
/// geometry is approximate — recorded in the GC-5 shape).
pub(crate) fn char_geometry<'a>(line: impl Into<Laid<'a>>, text: &str) -> Vec<(usize, f32, f32)> {
    let buffer = match line.into() {
        Laid::Text(buffer) => buffer,
        Laid::Grid(line) => return grid_geometry(line, text),
    };
    let bytes: Vec<usize> = text.char_indices().map(|(byte, _)| byte).collect();
    let mut placed: Vec<Option<(usize, f32, f32)>> = vec![None; bytes.len()];
    let rows = rows(buffer);
    for (r, row) in rows.iter().enumerate() {
        for glyph in &row.glyphs {
            let lo = bytes.partition_point(|&byte| byte < glyph.start);
            let hi = bytes.partition_point(|&byte| byte < glyph.end);
            let each = glyph.w / hi.saturating_sub(lo).max(1) as f32;
            for (k, slot) in placed[lo..hi].iter_mut().enumerate() {
                if slot.is_none_or(|(on, ..)| on == r) {
                    *slot = Some((r, glyph.x + each * k as f32, each));
                }
            }
        }
    }
    let ends: Vec<f32> = rows.iter().map(row_end_x).collect();
    let mut on = 0;
    let blank = |on: usize| (on, ends.get(on).copied().unwrap_or(0.0), 0.0);
    let chars = placed.into_iter().map(|at| {
        let at = at.unwrap_or_else(|| blank(on));
        on = at.0;
        at
    });
    chars.collect()
}

/// [`char_geometry`] of a line in cells.
fn grid_geometry(line: &GridLine, text: &str) -> Vec<(usize, f32, f32)> {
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
    /// The first row of the text.
    pub first: RowRef,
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
    /// The px the window's text wraps at, `None` where it does not wrap.
    pub wrap: Option<u32>,
    /// Where the window's backgrounds end. That is `x + w`, a whole number of
    /// cells, except in the rightmost windows: they go on to the edge of the
    /// surface, which may be part of a cell further.
    pub edge: f32,
    pub focused: bool,
}

impl WinRect {
    /// This window over `view` from its row `first` on, with the gutter that
    /// needs, in the TUI's cells. In a view that wraps the gutter fits as many
    /// lines as the window has rows, so its width depends on the first line and
    /// not on where the lines break, which depends on it in turn.
    pub fn showing(self, view: Option<(&ViewState, RowRef)>, m: CellMetrics) -> Self {
        let Some((view, first)) = view else {
            return self;
        };
        let (columns, rows) = text_cells(&self, m);
        let cells = gutter_cells(view, first.line, rows, columns);
        // The advances of a row's glyphs add up to its cells only roughly.
        let text_w = f32::from(columns - cells) * m.cell_w;
        WinRect {
            first,
            gutter_w: f32::from(cells) * m.cell_w,
            wrap: wraps(view).then(|| text_w as u32 + 1),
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

    /// The glyph clip for `h` px of rows at `y` between `left` and `right`. Its
    /// left edge rounds as a quad's does, so glyphs scrolled past it stop where the
    /// backgrounds under them do.
    pub fn row_bounds(&self, left: f32, right: f32, y: f32, h: f32) -> glyphon::TextBounds {
        glyphon::TextBounds {
            left: left.round() as i32,
            top: y.max(self.y) as i32,
            right: right as i32,
            bottom: (y + h).min(self.y + self.text_h) as i32,
        }
    }

    /// [`row_bounds`](Self::row_bounds) of the text.
    pub fn text_bounds(&self, y: f32, h: f32) -> glyphon::TextBounds {
        self.row_bounds(self.text_x(), self.x + self.w, y, h)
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
/// asked for each window's view and its first row; the numbers from there on
/// size the gutter.
pub(crate) fn layout_win_rects<'a>(
    layout: Option<&Layout>,
    fallback: Option<ViewId>,
    m: CellMetrics,
    width: f32,
    layout_h: f32,
    view_of: impl Fn(ViewId) -> Option<(&'a ViewState, RowRef)>,
) -> Vec<WinRect> {
    let Some(layout) = layout.filter(|layout| !layout.windows.is_empty()) else {
        return fallback.map_or_else(Vec::new, |view| {
            let win = WinRect {
                id: None,
                view,
                first: RowRef::default(),
                x: 0.0,
                y: 0.0,
                w: width,
                h: layout_h,
                text_h: layout_h,
                gutter_w: 0.0,
                wrap: None,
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
                first: RowRef::default(),
                x,
                y,
                w,
                h,
                text_h,
                gutter_w: 0.0,
                wrap: None,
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
    shown.map(|win| text_rows(win, m)).min()
}

/// The rows of text in `win`.
pub(crate) fn text_rows(win: &WinRect, m: CellMetrics) -> u32 {
    u32::from(text_cells(win, m).1)
}

/// A line of the text where a window paints it. All of its rows count, those
/// outside the window too.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct LineBox {
    pub line: u64,
    /// The y of its first row.
    pub y: f32,
    pub rows: u32,
}

impl LineBox {
    pub fn row_y(&self, row: usize, line_h: f32) -> f32 {
        self.y + row as f32 * line_h
    }

    pub fn height(&self, line_h: f32) -> f32 {
        self.row_y(self.rows as usize, line_h) - self.y
    }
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
    /// Lay `panel` out in `win`: `anchor_at` maps the anchor's line and column
    /// to the window's row and px from the text's left edge, `shape` shapes one
    /// row. `None` when the
    /// anchor is off screen or there is no room for a row.
    pub fn lay_out(
        panel: &Panel,
        win: &WinRect,
        m: CellMetrics,
        anchor_at: impl FnOnce(u64, u64) -> Option<(usize, f32)>,
        shape: impl FnMut(&PanelRow) -> glyphon::Buffer,
    ) -> Option<Self> {
        let spot = panel_spot(panel.anchor, win, m, anchor_at)?;
        let mut rows = panel.rows.clone();
        let mut buffers: Vec<glyphon::Buffer> = rows.iter().map(shape).collect();
        let width = buffers.iter().map(line_width).fold(0.0, f32::max);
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
        Some((row, char_column_at_x(self.buffers.get(row)?, &text, 0, x)))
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
                        let x = |byte| x_of_byte(buffer, byte).1 + inset;
                        (x(start), x(byte))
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
/// `anchor_at` is that of [`PaintedPanel::lay_out`].
pub(crate) fn panel_shows(
    panel: &Panel,
    win: &WinRect,
    m: CellMetrics,
    anchor_at: impl FnOnce(u64, u64) -> Option<(usize, f32)>,
) -> bool {
    panel_spot(panel.anchor, win, m, anchor_at)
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

/// The cell of `win` a panel is placed next to, or `None` when its anchor is on
/// no row of the window. An anchor scrolled out sideways holds to the text's
/// edge.
fn panel_spot(
    anchor: PanelAnchor,
    win: &WinRect,
    m: CellMetrics,
    anchor_at: impl FnOnce(u64, u64) -> Option<(usize, f32)>,
) -> Option<PanelSpot> {
    let PanelAnchor::Text { line, col } = anchor else {
        return Some(PanelSpot::Echo);
    };
    let (columns, _) = text_cells(win, m);
    let (row, x) = anchor_at(line, col)?;
    let gutter = (win.gutter_w / m.cell_w).round() as u16;
    let col = (x / m.cell_w).round() as u16;
    Some(PanelSpot::Cell {
        col: gutter.saturating_add(col).min(columns.saturating_sub(1)),
        row: u16::try_from(row).ok()?,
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

/// What the text of a panel row with these `hints` stands on: its fill, or the
/// panel's own background where that leaves it as it is.
pub(crate) fn behind_row(
    hints: &[LineHint],
    style_of: impl Fn(StyleId) -> ProtoStyle,
) -> ProtoStyle {
    let fill = fill_of(hints).map_or_else(ProtoStyle::default, style_of);
    ProtoStyle {
        bg: fill.bg.or((!fill.reverse()).then_some(PROMPT_BG)),
        ..fill
    }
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
        let behind = behind_row(&row.hints, &style_of);
        let fill = fill_of(&row.hints).and_then(|id| resolve(&style_of(id)).0);
        if let Some(fill) = fill {
            quads.push(solid(x, row_y, w, line_h, fill));
        }
        for (i, (span, &(x0, x1))) in spans.iter().zip(extents).enumerate() {
            let style = style_of(span.style);
            if let Some(bg) = resolve(&style).0 {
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
            let extent = (x + x0, x + x1.min(w));
            decoration_quads(&style, Some(&behind), extent, row_y, line_h, &mut quads);
        }
    }
    quads
}

// ── Quad builders ───────────────────────────────────────────────────────

/// Decoration thickness scaled to the line, kept visible at small sizes.
fn rule_thickness(line_h: f32) -> f32 {
    (line_h * 0.08).clamp(1.0, 3.0)
}

/// How thick a bar or underline caret is.
fn bar_thickness(line_h: f32) -> f32 {
    rule_thickness(line_h).max(2.0)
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
/// rectangle over all its rows, from the gutter to the window's right edge
/// (docs/display.org DV-5), for each of `lines` and its hints, cut to the
/// window. What spans paint is added after, so it lies on the fill.
pub(crate) fn fill_quads<'a>(
    win: &WinRect,
    lines: impl IntoIterator<Item = (LineBox, &'a [LineHint])>,
    style_of: impl Fn(StyleId) -> ProtoStyle,
    line_h: f32,
) -> Vec<Quad> {
    lines
        .into_iter()
        .filter_map(|(at, hints)| {
            let bg = resolve(&style_of(fill_of(hints)?)).0?;
            let x = win.text_x();
            win.clip_to_fill(solid(x, at.y, win.edge - x, at.height(line_h), bg))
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

/// The sign beside a line with these `hints`, cut to its first grapheme
/// cluster. A cluster that is not one cell wide leaves the cell blank, as in
/// the TUI: half of it says nothing.
pub(crate) fn sign_cell(hints: &[LineHint]) -> Option<StyledSpan> {
    let sign = sign_of(hints)?;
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
    if let Some(bg) = resolve(style).0 {
        under.push(solid(x, y, m.cell_w, m.line_h, bg));
    }
    decoration_quads(style, None, (x, win.text_x()), y, m.line_h, over);
}

/// Where a caret of `shape` stands in `win`, its text scrolled `left` px: the
/// row of its line, and its px x and advance there. At a byte of its shaped line,
/// or by `column` alone when the line is not at hand. Where lines wrap, a caret
/// on or after a blank that hangs past the edge is held inside the window.
pub(crate) fn caret_extent<'a>(
    win: &WinRect,
    left: f32,
    shape: CursorShape,
    line: Option<(impl Into<Laid<'a>>, usize)>,
    column: u64,
    m: CellMetrics,
) -> (usize, f32, f32) {
    let ((row, x), advance) = match line {
        Some((line, byte)) => {
            let line = line.into();
            (x_of_byte(line, byte), advance_at_byte(line, byte))
        }
        None => ((0, column as f32 * m.cell_w), None),
    };
    let (x, advance) = (win.origin_x(left) + x, advance.unwrap_or(m.cell_w));
    if win.wrap.is_none() {
        return (row, x, advance);
    }
    let least = match shape {
        CursorShape::Bar => bar_thickness(m.line_h),
        CursorShape::Block | CursorShape::Underline => m.cell_w,
    };
    let right = win.text_x() + win.text_w();
    let x = x.min(right - least);
    (row, x, advance.min(right - x))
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
/// polish); `underline_color` is honored, defaulting to the color of the text,
/// which can be that of the row's `fill`.
pub(crate) fn decoration_quads(
    style: &ProtoStyle,
    fill: Option<&ProtoStyle>,
    (x0, x1): (f32, f32),
    y: f32,
    line_h: f32,
    out: &mut Vec<Quad>,
) {
    let width = x1 - x0;
    if width <= 0.0 {
        return;
    }
    let th = rule_thickness(line_h);
    let text = text_color(style, fill);
    if style.underline.is_some() {
        let color = style.underline_color.unwrap_or(text);
        out.push(solid(x0, y + line_h - th, width, th, color));
    }
    if style.strikethrough {
        out.push(solid(x0, y + (line_h * 0.5 - th * 0.5), width, th, text));
    }
}

/// The caret quad for one cursor (P4-25 shapes): `x`/`advance` come from the
/// shaped layout, `color` from [`caret_colors`], and `alpha` distinguishes the
/// primary caret from secondaries.
/// The block form paints *under* the glyphs (the pass draws it in the
/// under-text range) so the covered glyph stays legible; bar and underline
/// paint over.
pub(crate) fn caret_quad(
    shape: CursorShape,
    x: f32,
    y: f32,
    advance: f32,
    line_h: f32,
    color: Rgb,
    alpha: f32,
) -> Quad {
    let color = [lin(color.r), lin(color.g), lin(color.b), alpha];
    let th = bar_thickness(line_h);
    match shape {
        CursorShape::Block => Quad {
            pos: [x, y],
            size: [advance, line_h],
            color,
        },
        CursorShape::Bar => Quad {
            pos: [x, y],
            size: [th, line_h],
            color,
        },
        CursorShape::Underline => Quad {
            pos: [x, y + line_h - th],
            size: [advance, th],
            color,
        },
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use iota_client::gallery;
    use iota_protocol::{ServerNotification, ViewHint};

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
        let shaped = shape_line(
            &mut fonts,
            None,
            14.0,
            18.0,
            8,
            None,
            &[span(text, 0)],
            |_| ProtoStyle::default(),
        );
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
        let shaped = shape_line(
            &mut fonts,
            None,
            14.0,
            18.0,
            8,
            None,
            &[span(text, 0)],
            |_| ProtoStyle::default(),
        );
        assert_eq!(shaped.lines.len(), 1);
        assert_eq!(shaped.layout_runs().count(), 1);
        assert_eq!(char_column_at_x(&shaped, text, 0, f32::MAX), 12);

        // A status, a label and a prompt's question are one row too.
        let color = glyphon::Color::rgb(0, 0, 0);
        let shaped = shape_plain(&mut fonts, None, 14.0, 18.0, 8, text, color);
        assert_eq!(shaped.lines.len(), 1);
        assert_eq!(char_column_at_x(&shaped, text, 0, f32::MAX), 12);
    }

    // ── LineCache invalidation (§6: the wrong-line-invalidation bug class) ──

    const V1: ViewId = ViewId(1);
    const V2: ViewId = ViewId(2);

    #[test]
    fn cache_hits_only_on_an_identical_span_vector() {
        let mut cache: LineCache<u32> = LineCache::new();
        cache.insert(V1, None, 5, (vec![span("hello", 0)], None), 42);
        assert_eq!(cache.get(V1, None, 5, &[span("hello", 0)]), Some(&42));
        // Same text, different style id: a highlight change must reshape.
        assert_eq!(cache.get(V1, None, 5, &[span("hello", 1)]), None);
        // Different text on the same line.
        assert_eq!(cache.get(V1, None, 5, &[span("hellp", 0)]), None);
        // Same content on a different line.
        assert_eq!(cache.get(V1, None, 6, &[span("hello", 0)]), None);
        // Same line number in a different view (GC-4: split windows over
        // different buffers reuse line numbers).
        assert_eq!(cache.get(V2, None, 5, &[span("hello", 0)]), None);
    }

    #[test]
    fn cache_keys_views_independently() {
        let mut cache: LineCache<u32> = LineCache::new();
        cache.insert(V1, None, 0, (vec![span("one", 0)], None), 1);
        cache.insert(V2, None, 0, (vec![span("two", 0)], None), 2);
        assert_eq!(cache.get(V1, None, 0, &[span("one", 0)]), Some(&1));
        assert_eq!(cache.get(V2, None, 0, &[span("two", 0)]), Some(&2));
    }

    /// The fill under a line can change and none of its spans.
    #[test]
    fn a_line_on_another_fill_is_painted_anew_and_lies_as_before() {
        let mut cache: LineCache<u32> = LineCache::new();
        let line = [span("x", 0)];
        let fill = Some(StyleId(1));
        cache.insert(V1, None, 0, (line.to_vec(), fill), 7);
        assert!(cache.is_painted(V1, None, 0, &line, fill));
        assert!(!cache.is_painted(V1, None, 0, &line, None));
        assert!(!cache.is_painted(V1, None, 0, &line, Some(StyleId(2))));
        assert!(!cache.is_painted(V1, None, 0, &[span("y", 0)], fill));
        assert!(!cache.is_painted(V2, None, 0, &line, fill));
        assert_eq!(cache.get(V1, None, 0, &line), Some(&7));
    }

    /// Two windows of one view can be of different widths.
    #[test]
    fn cache_keeps_a_wrapped_line_for_each_width() {
        let mut cache: LineCache<u32> = LineCache::new();
        let line = [span("x", 0)];
        for wrap in [None, Some(300), Some(400)] {
            cache.insert(V1, wrap, 0, (line.to_vec(), None), wrap.unwrap_or(0));
        }
        assert_eq!(cache.get(V1, None, 0, &line), Some(&0));
        assert_eq!(cache.get(V1, Some(300), 0, &line), Some(&300));
        assert_eq!(cache.get(V1, Some(400), 0, &line), Some(&400));
        assert_eq!(cache.get(V1, Some(401), 0, &line), None);
        // Those of a width the window no longer has go first.
        for line in 1..600 {
            cache.insert(V1, Some(300), line, (Vec::new(), None), 0);
        }
        cache.evict_distant(&[(V1, Some(400), 0)], 12);
        assert_eq!(cache.get(V1, Some(300), 0, &line), None);
        assert_eq!(cache.get(V1, Some(400), 0, &line), Some(&400));
    }

    #[test]
    fn cache_survives_scroll_and_clear_empties_it() {
        let mut cache: LineCache<u32> = LineCache::new();
        cache.insert(V1, None, 100, (vec![span("x", 0)], None), 1);
        // A scroll changes which lines are *read*, never entry validity.
        assert_eq!(cache.get(V1, None, 100, &[span("x", 0)]), Some(&1));
        cache.clear();
        assert_eq!(cache.get(V1, None, 100, &[span("x", 0)]), None);
    }

    #[test]
    fn eviction_keeps_the_viewport_neighborhood() {
        let mut cache: LineCache<u32> = LineCache::new();
        for line in 0..2000 {
            cache.insert(V1, None, line, (vec![span("x", 0)], None), 0);
        }
        // 40 visible rows: the cap ((rows*8).max(256)) is exceeded, so only
        // the neighborhood [top - 3*rows, top + 4*rows) survives.
        cache.evict_distant(&[(V1, None, 1000)], 40);
        assert_eq!(cache.get(V1, None, 1000, &[span("x", 0)]), Some(&0));
        assert_eq!(cache.get(V1, None, 880, &[span("x", 0)]), Some(&0));
        assert_eq!(cache.get(V1, None, 500, &[span("x", 0)]), None);
        assert_eq!(cache.get(V1, None, 1500, &[span("x", 0)]), None);
    }

    #[test]
    fn eviction_drops_views_no_anchor_names() {
        let mut cache: LineCache<u32> = LineCache::new();
        for line in 0..600 {
            cache.insert(V1, None, line, (vec![span("x", 0)], None), 0);
            cache.insert(V2, None, line, (vec![span("x", 0)], None), 0);
        }
        // Only V1 is still on screen: V2's entries (its window closed) age
        // out entirely once the cap trips.
        cache.evict_distant(&[(V1, None, 0)], 40);
        assert_eq!(cache.get(V1, None, 0, &[span("x", 0)]), Some(&0));
        assert_eq!(cache.get(V2, None, 0, &[span("x", 0)]), None);
    }

    #[test]
    fn eviction_below_cap_is_a_no_op() {
        let mut cache: LineCache<u32> = LineCache::new();
        for line in 0..100 {
            cache.insert(V1, None, line, (vec![span("x", 0)], None), 0);
        }
        cache.evict_distant(&[(V1, None, 5000)], 10);
        assert_eq!(cache.get(V1, None, 0, &[span("x", 0)]), Some(&0));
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
    fn unsent(_: ViewId) -> Option<(&'static ViewState, RowRef)> {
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

    /// `view` and its first row, at the start of a line.
    fn at_top(view: &ViewState) -> Option<(&ViewState, RowRef)> {
        let line = view.place.top_line;
        Some((view, RowRef { line, row: 0 }))
    }

    /// The only window of a client `width` px wide and 12 rows high.
    fn solo(view: &ViewState, width: f32) -> WinRect {
        layout_win_rects(None, Some(V1), M, width, 240.0, |_| at_top(view))[0]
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
        let view_of = |view| at_top(if view == V1 { &short } else { &long });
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

    fn one_row_at(y: f32) -> LineBox {
        LineBox {
            line: 0,
            y,
            rows: 1,
        }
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
        let rows: [(LineBox, &[LineHint]); 4] = [
            (one_row_at(0.0), &[]),
            (one_row_at(20.0), &filled),
            (one_row_at(40.0), &only_a_sign),
            (one_row_at(60.0), &colorless),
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
        let view = end_of(11, 11);
        // 100 cells and 7 px, and 10 rows of the next window's height.
        let wins = layout_win_rects(Some(&l), None, M, 1007.0, 240.0, |_| at_top(&view));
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
        let rows = [20.0, -10.0, 210.0].map(|y| (one_row_at(y), &filled[..]));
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
        for (text, shown) in [
            ("~>", Some("~")),
            ("e\u{301}x", Some("e\u{301}")),
            ("\u{1b}[", Some("\u{1b}")),
            ("", None),
            // Wider than the cell there is for it.
            ("漢", None),
            ("\u{1f44d}\u{1f3fb}", None),
        ] {
            assert_eq!(
                sign_cell(&[LineHint::Sign(span(text, 1))]),
                shown.map(|text| span(text, 1)),
                "{text:?}"
            );
        }
        assert_eq!(sign_cell(&[]), None);
    }

    #[test]
    fn the_caret_and_the_ime_rectangle_start_after_the_gutter() {
        let win = solo(&end_of(10_000, 12), 800.0);
        let block = |left, at, column| caret_extent(&win, left, CursorShape::Block, at, column, M);
        let (row, x, advance) = block(0.0, None, 0);
        assert_eq!((row, x, advance), (0, 60.0, 10.0));
        assert_eq!(ime_area(x, 40.0, advance, M.line_h), (60, 40, 10, 20));
        // Scrolled so that column 30 is the first one shown.
        assert_eq!(block(300.0, None, 30).1, 60.0);

        let mut fonts = crate::gfx::load_font_system();
        if fonts.db().is_empty() {
            return; // no fonts to shape with on this host
        }
        let shaped = shape_line(
            &mut fonts,
            None,
            14.0,
            18.0,
            8,
            None,
            &[span("ab", 0)],
            |_| ProtoStyle::default(),
        );
        let at = |byte| block(0.0, Some((&shaped, byte)), 0);
        assert_eq!(at(0).1, 60.0);
        assert_eq!(at(1).1, 60.0 + at(0).2);
        // Past the text there is no glyph to be as wide as.
        assert_eq!(at(2).2, M.cell_w);
    }

    // ── Lines that wrap (docs/display.org DV-13) ────────────────────────

    /// Shapes lines in cells `cell` px wide.
    struct Wrapper {
        fonts: glyphon::FontSystem,
        cell: f32,
    }

    impl Wrapper {
        /// `None` where there are no fonts to shape with.
        fn new() -> Option<Self> {
            let mut fonts = crate::gfx::load_font_system();
            if fonts.db().is_empty() {
                return None;
            }
            let plain = |_| ProtoStyle::default();
            let x = shape_line(
                &mut fonts,
                None,
                14.0,
                20.0,
                8,
                None,
                &[span("x", 0)],
                plain,
            );
            let cell = line_width(&x);
            Some(Wrapper { fonts, cell })
        }

        /// `text` in a window of `columns`, or in one row.
        fn shape(&mut self, text: &str, columns: impl Into<Option<u16>>) -> glyphon::Buffer {
            self.shape_spans(&[span(text, 0)], columns)
        }

        /// `spans` likewise, those of style 1 bold.
        fn shape_spans(
            &mut self,
            spans: &[StyledSpan],
            columns: impl Into<Option<u16>>,
        ) -> glyphon::Buffer {
            let width = columns.into();
            let width = width.map(|columns| (f32::from(columns) * self.cell).floor() + 1.0);
            let bold = |id: StyleId| ProtoStyle {
                bold: id == StyleId(1),
                ..ProtoStyle::default()
            };
            shape_line(&mut self.fonts, None, 14.0, 20.0, 8, width, spans, bold)
        }

        /// A row and extent in px, as a row and cells.
        fn cells(&self, (row, x0, x1): (usize, f32, f32)) -> (usize, i32, i32) {
            let cells = |px: f32| (px / self.cell).round() as i32;
            (row, cells(x0), cells(x1))
        }
    }

    /// Three rows, a word on each, in a window of six columns.
    const WRAPPED: &str = "aaaa bbbb cccc";

    #[test]
    fn a_wrapped_line_has_a_row_for_every_byte() {
        let Some(mut w) = Wrapper::new() else { return };
        let shaped = w.shape(WRAPPED, 6);
        let rows: Vec<usize> = (0..=WRAPPED.len())
            .map(|byte| row_of_byte(&shaped, byte))
            .collect();
        // A blank is on the row it ends, and the end of the text on the last.
        assert_eq!(rows, [0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 2, 2, 2, 2, 2]);
        assert_eq!(row_of_byte(&shaped, usize::MAX), 2);
        for text in ["", "aaaa", "aaaa "] {
            assert_eq!(row_of_byte(&w.shape(text, 6), usize::MAX), 0, "{text:?}");
        }
    }

    #[test]
    fn the_caret_at_a_wrapped_rows_first_character_is_at_its_start() {
        let Some(mut w) = Wrapper::new() else { return };
        let shaped = w.shape(WRAPPED, 6);
        assert_eq!(x_of_byte(&shaped, 5), (1, 0.0));
        assert_eq!(x_of_byte(&shaped, 10), (2, 0.0));
        // On the blank before it, it is still behind the last word.
        let (row, x) = x_of_byte(&shaped, 4);
        assert_eq!(w.cells((row, x, x)), (0, 4, 4));
        let (row, x) = x_of_byte(&shaped, WRAPPED.len());
        assert_eq!(w.cells((row, x, x)), (2, 4, 4));
    }

    #[test]
    fn a_span_across_a_break_has_a_piece_on_each_wrapped_row() {
        let Some(mut w) = Wrapper::new() else { return };
        let shaped = w.shape(WRAPPED, 6);
        let pieces = |start: usize, len: usize| -> Vec<(usize, i32, i32)> {
            let pieces = span_extents(&shaped, start, len);
            pieces.into_iter().map(|piece| w.cells(piece)).collect()
        };
        assert_eq!(pieces(2, 5), [(0, 2, 4), (1, 0, 2)]);
        assert_eq!(pieces(2, 10), [(0, 2, 4), (1, 0, 4), (2, 0, 2)]);
        assert_eq!(pieces(0, 5), [(0, 0, 4)], "up to the break");
        assert_eq!(pieces(5, 2), [(1, 0, 2)]);
        assert_eq!(pieces(4, 1), [], "only the blank it breaks at");
        assert_eq!(pieces(0, WRAPPED.len()).len(), 3);
        // A character of two parts has the background of the second.
        let shaped = w.shape("e\u{301}x", 6);
        assert_eq!(span_extents(&shaped, 0, 1), []);
        assert_eq!(w.cells(span_extents(&shaped, 1, 2)[0]), (0, 0, 1));
    }

    #[test]
    fn a_click_on_a_wrapped_row_is_the_character_there() {
        let Some(mut w) = Wrapper::new() else { return };
        let shaped = w.shape(WRAPPED, 6);
        let column = |row, cells: f32| char_column_at_x(&shaped, WRAPPED, row, cells * w.cell);
        assert_eq!(column(0, 1.5), 1);
        assert_eq!(column(1, 0.5), 5);
        assert_eq!(column(2, 3.5), 13);
        // Right of a row that goes on, its last column and not the next row's
        // first; right of the last one, the end of the line.
        assert_eq!(column(0, 5.5), 4);
        assert_eq!(column(1, 5.5), 9);
        assert_eq!(column(2, 5.5), 14);
        for (byte, _) in WRAPPED.char_indices().filter(|(_, c)| *c != ' ') {
            let (row, x) = x_of_byte(&shaped, byte);
            assert_eq!(
                char_column_at_x(&shaped, WRAPPED, row, x + 1.0),
                byte as u64
            );
        }
    }

    #[test]
    fn a_reader_gets_each_wrapped_characters_row() {
        let Some(mut w) = Wrapper::new() else { return };
        let text = "aaaa 漢字 bbbb";
        let shaped = w.shape(text, 6);
        let chars: Vec<(usize, i32, i32)> = char_geometry(&shaped, text)
            .into_iter()
            .map(|(row, x, advance)| w.cells((row, x, advance)))
            .collect();
        assert_eq!(chars[3], (0, 3, 1));
        assert_eq!(chars[4], (0, 4, 0), "the blank it breaks at");
        assert_eq!((chars[5].0, chars[5].1), (1, 0));
        assert_eq!(chars[6].0, 1);
        assert_eq!(chars[8..], [(2, 0, 1), (2, 1, 1), (2, 2, 1), (2, 3, 1)]);
    }

    /// What has to hold for every line however it was broken: each character is
    /// on one row, the same for the caret and for a reader, and a click on the
    /// caret is the character it is at.
    fn assert_rows_agree(shaped: &glyphon::Buffer, text: &str, context: &str) {
        let rows = rows(shaped);
        let read = char_geometry(shaped, text);
        assert_eq!(read.len(), text.chars().count(), "{context}");
        for (column, (byte, _)) in text.char_indices().enumerate() {
            let context = format!("{context}, column {column}");
            let (row, x) = x_of_byte(shaped, byte);
            assert_eq!(read[column].0, row, "{context}");
            let covers = |row: &LayoutLine| {
                let mut glyphs = row.glyphs.iter();
                glyphs.any(|glyph| (glyph.start..glyph.end).contains(&byte))
            };
            let first = rows.iter().position(covers);
            assert!(first.is_none_or(|first| first == row), "{context}");
            let clicked = char_column_at_x(shaped, text, row, x + 0.5);
            let clicked = byte_of_char_column(text, clicked);
            assert_eq!(row_of_byte(shaped, clicked), row, "{context}");
            let behind = char_column_at_x(shaped, text, row, f32::MAX);
            let behind = byte_of_char_column(text, behind);
            assert_eq!(row_of_byte(shaped, behind), row, "{context}: behind");
            // A blank the line broke at has no glyph to click on.
            if first.is_some() {
                assert_eq!(x_of_byte(shaped, clicked), (row, x), "{context}");
            }
        }
        assert_eq!(row_of_byte(shaped, text.len()), rows.len().max(1) - 1);
    }

    /// Text that reads from the right and changes style is broken with its end
    /// above its start, and a character that no row can hold can leave one empty.
    #[test]
    fn a_wrapped_lines_rows_can_be_in_any_order() {
        let Some(mut w) = Wrapper::new() else { return };
        let mut rows_of = |spans: &[StyledSpan], columns: u16| -> Vec<usize> {
            let text: String = spans.iter().map(|span| span.text.as_str()).collect();
            let shaped = w.shape_spans(spans, columns);
            assert_rows_agree(&shaped, &text, &text);
            let bytes = text.char_indices().map(|(byte, _)| byte);
            bytes.map(|byte| row_of_byte(&shaped, byte)).collect()
        };
        let one = [span("שלוםעולם", 0)];
        assert_eq!(rows_of(&one, 4), [0, 0, 0, 0, 1, 1, 1, 1]);
        let two = [span("שלום", 0), span("עולם", 1)];
        assert_eq!(rows_of(&two, 4), [1, 1, 1, 1, 0, 0, 0, 0]);
        assert_eq!(rows_of(&[span("ש漢字", 0)], 1), [0, 1, 3]);
        // The parts of a letter with marks can be on two rows. It is on the first.
        let marked = [span("ש", 1), span("שָׁa", 0)];
        assert_eq!(rows_of(&marked, 2), [1, 0, 0, 0, 2]);

        // A background covers a row's part of its span, wherever the row is.
        let shaped = w.shape_spans(&two, 4);
        let pieces = |start, len| -> Vec<(usize, i32, i32)> {
            let pieces = span_extents(&shaped, start, len);
            pieces.into_iter().map(|piece| w.cells(piece)).collect()
        };
        assert_eq!(pieces(0, 16), [(0, 0, 4), (1, 0, 4)]);
        assert_eq!(pieces(0, 8), [(1, 0, 4)]);
        assert_eq!(pieces(8, 4), [(0, 2, 4)]);
    }

    #[test]
    fn wrapped_rows_agree_whatever_the_text() {
        fn xorshift(state: &mut u64) -> u64 {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state
        }
        const PIECES: [&str; 17] = [
            "ש",
            "לום",
            "עולם",
            "שָׁ",
            "a",
            "word",
            "fi->",
            "12",
            " ",
            "  ",
            "-",
            "(",
            ":",
            "]",
            "🙂",
            "👩‍👩‍👧",
            "漢字",
        ];
        let Some(mut w) = Wrapper::new() else { return };
        for seed in 1..=600_u64 {
            let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut roll = |n: usize| (xorshift(&mut rng) % n as u64) as usize;
            let spans: Vec<StyledSpan> = (0..=roll(4))
                .map(|_| {
                    let pieces = (0..=roll(6)).map(|_| PIECES[roll(PIECES.len())]);
                    span(&pieces.collect::<String>(), roll(2) as u32)
                })
                .collect();
            let text: String = spans.iter().map(|span| span.text.as_str()).collect();
            let columns = roll(30) as u16 + 1;
            let shaped = w.shape_spans(&spans, columns);
            let context = format!("seed {seed}: {text:?} in {columns} columns");
            assert_rows_agree(&shaped, &text, &context);
        }
    }

    /// A window whose text is `columns` cells of `wrapper` wide, beside the cell
    /// for the signs.
    fn wrapping(wrapper: &Wrapper, columns: u16) -> (WinRect, CellMetrics) {
        let m = CellMetrics {
            cell_w: wrapper.cell,
            line_h: 20.0,
        };
        let view = ViewState {
            hints: vec![ViewHint::NoLineNumbers, ViewHint::Wrap],
            ..end_of(9, 9)
        };
        let width = f32::from(columns + 1) * m.cell_w;
        let wins = layout_win_rects(None, Some(V1), m, width, 240.0, |_| at_top(&view));
        assert_eq!(wins[0].gutter_w, m.cell_w);
        (wins[0], m)
    }

    /// A blank can hang past the right edge without a row of its own.
    #[test]
    fn a_caret_behind_a_full_wrapped_row_is_in_the_window() {
        let Some(mut w) = Wrapper::new() else { return };
        let (win, m) = wrapping(&w, 4);
        let shaped = w.shape("aaaa bbbb ", 4);
        let right = win.x + win.w;
        for shape in [CursorShape::Block, CursorShape::Bar, CursorShape::Underline] {
            for (byte, on) in [(4, 0), (5, 1), (9, 1), (10, 1)] {
                let at = Some((&shaped, byte));
                let (row, x, advance) = caret_extent(&win, 0.0, shape, at, 0, m);
                assert_eq!(row, on, "{shape:?} at {byte}");
                let quad = caret_quad(shape, x, 0.0, advance, m.line_h, FG, 1.0);
                assert!(quad.pos[0] >= win.text_x(), "{shape:?} at {byte}");
                assert!(
                    quad.pos[0] + quad.size[0] <= right + 0.01,
                    "{shape:?} at {byte}"
                );
                assert!(quad.size[0] >= 1.0, "{shape:?} at {byte}");
            }
        }
        // The block covers the last letter, which is painted again over it.
        let (_, x, _) = caret_extent(&win, 0.0, CursorShape::Block, Some((&shaped, 4)), 0, m);
        let (start, end, _) = cluster_under_caret(&shaped, 4, x - win.text_x()).unwrap();
        assert_eq!((start, end), (3, 4));
        // Where there is room it stands behind the text and covers nothing.
        let shaped = w.shape("aa bbbb", 4);
        let (_, x, _) = caret_extent(&win, 0.0, CursorShape::Block, Some((&shaped, 2)), 0, m);
        assert_eq!(((x - win.text_x()) / m.cell_w).round(), 2.0);
        assert_eq!(cluster_under_caret(&shaped, 2, x - win.text_x()), None);
    }

    #[test]
    fn wide_characters_wrap_in_a_window_one_cell_wide() {
        let Some(mut w) = Wrapper::new() else { return };
        let (win, m) = wrapping(&w, 1);
        let shaped = w.shape("漢字x", 1);
        for (byte, on) in [(0, 0), (3, 1), (6, 2), (7, 2)] {
            let at = Some((&shaped, byte));
            let (row, x, advance) = caret_extent(&win, 0.0, CursorShape::Block, at, 0, m);
            assert_eq!(row, on, "byte {byte}");
            assert!(
                x >= win.text_x() && x + advance <= win.w + 0.01,
                "byte {byte}"
            );
        }
        assert_eq!(row_of_byte(&shaped, usize::MAX), 2);
    }

    /// Text exactly as wide as the window keeps to one row, whatever its glyphs'
    /// advances add up to.
    #[test]
    fn a_line_as_wide_as_the_window_does_not_wrap() {
        let Some(mut w) = Wrapper::new() else { return };
        for columns in [1, 7, 80, 237] {
            let (win, m) = wrapping(&w, columns);
            let width = win.wrap.map(|width| width as f32);
            let plain = |_| ProtoStyle::default();
            let mut last_row = |cells: u16| {
                let spans = [span(&"x".repeat(usize::from(cells)), 0)];
                let line = shape_line(&mut w.fonts, None, 14.0, m.line_h, 8, width, &spans, plain);
                row_of_byte(&line, usize::MAX)
            };
            assert_eq!(last_row(columns), 0, "{columns} columns");
            assert_eq!(last_row(columns + 1), 1, "{columns} columns");
        }
    }

    #[test]
    fn a_wrapped_lines_fill_covers_all_its_rows_in_the_window() {
        let win = solo(&end_of(9, 12), 807.0);
        let bg = Rgb { r: 9, g: 0, b: 0 };
        let style_of = |_| ProtoStyle {
            bg: Some(bg),
            ..ProtoStyle::default()
        };
        let filled = [LineHint::Fill(StyleId(1))];
        let of = |y, rows| {
            let line = LineBox { line: 0, y, rows };
            let quads = fill_quads(&win, [(line, &filled[..])], style_of, M.line_h);
            (quads[0].pos, quads[0].size)
        };
        assert_eq!(of(20.0, 3), ([40.0, 20.0], [767.0, 60.0]));
        // Its first rows are above the window, or its last ones below.
        assert_eq!(of(-40.0, 3), ([40.0, 0.0], [767.0, 20.0]));
        assert_eq!(of(200.0, 5), ([40.0, 200.0], [767.0, 40.0]));
        assert_eq!(of(-400.0, 200), ([40.0, 0.0], [767.0, 240.0]));
    }

    /// Fewer lines fit where they wrap, which would make the gutter narrower,
    /// more of them fit, and so on.
    #[test]
    fn a_wrapped_views_gutter_does_not_depend_on_its_rows() {
        for top in [985, 987, 988, 989, 995, 999] {
            let view = ViewState {
                place: Place {
                    top_line: top,
                    ..Place::default()
                },
                lines: (top - 12..top + 24).map(|line| (line, vec![])).collect(),
                hints: vec![ViewHint::Wrap],
                ..ViewState::default()
            };
            let win = solo(&view, 800.0);
            let cells = if top + 12 >= 1_000 { 5.0 } else { 4.0 };
            assert_eq!(win.gutter_w, cells * M.cell_w, "from line {top}");
            assert_eq!(win.wrap, Some(801 - win.gutter_w as u32));
            let plain = ViewState {
                hints: Vec::new(),
                ..view
            };
            assert_eq!(solo(&plain, 800.0).wrap, None);
            assert_eq!(solo(&plain, 800.0).gutter_w, win.gutter_w);
        }
    }

    /// What a file of one long line costs: the line is shaped whole for every
    /// character typed into it (docs/display.org DV-16). Run with
    /// `cargo test --release -p iota-gui -- --ignored --nocapture measure_wrapped`.
    #[test]
    #[ignore]
    #[allow(clippy::print_stdout)]
    fn measure_wrapped_long_line() {
        let Some(mut w) = Wrapper::new() else { return };
        println!("   bytes    rows   shape ms  typing p50 ms");
        for bytes in [10_000, 100_000, 1_000_000] {
            for columns in [None, Some(100)] {
                let mut text = "lorem ipsum dolor sit amet ".repeat(bytes / 27);
                let start = std::time::Instant::now();
                let rows = rows(&w.shape(&text, columns)).len();
                let first = start.elapsed();
                let mut typed: Vec<_> = (0..10)
                    .map(|_| {
                        text.push('x');
                        let start = std::time::Instant::now();
                        let shaped = w.shape(&text, columns);
                        assert!(x_of_byte(&shaped, text.len()).1 > 0.0);
                        start.elapsed()
                    })
                    .collect();
                typed.sort();
                let ms = |time: std::time::Duration| time.as_secs_f64() * 1e3;
                println!(
                    "{bytes:>8}  {rows:>6}  {:>9.1}  {:>13.1}",
                    ms(first),
                    ms(typed[5])
                );
            }
        }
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
        let wins = layout_win_rects(layout.as_ref(), None, M, width, height, |_| at_top(&view));
        (panel.unwrap(), wins[0])
    }

    /// Every line at one row and every column in one cell, from line 0 on.
    fn in_cells(line: u64, col: u64) -> Option<(usize, f32)> {
        Some((line as usize, col as f32 * M.cell_w))
    }

    #[test]
    fn the_gallery_panel_sits_where_the_tui_puts_it() {
        let (panel, win) = gallery_panel();
        let spot = panel_spot(panel.anchor, &win, M, in_cells).unwrap();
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
            |_: &PanelRow| glyphon::Buffer::new_empty(glyphon::Metrics::new(16.0, M.line_h));
        let painted = PaintedPanel::lay_out(&panel, &win, M, |_, _| None, unshaped).unwrap();
        assert_eq!(painted.text_x, 5.0);
        assert_eq!(painted.rect, [0.0, 140.0, 25.0, 80.0]);
    }

    #[test]
    fn a_panels_border_ends_where_its_window_does() {
        let (mut panel, win) = gallery_panel();
        let unshaped =
            |_: &PanelRow| glyphon::Buffer::new_empty(glyphon::Metrics::new(16.0, M.line_h));
        let at = |x| move |line, _| Some((line as usize, x));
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
            first: RowRef { line: 10, row: 0 },
            x: 200.0,
            y: 100.0,
            w: 200.0,
            h: 120.0,
            text_h: 100.0,
            gutter_w: 40.0,
            wrap: None,
            edge: 400.0,
            focused: false,
        };
        let text = |line| PanelAnchor::Text { line, col: 9 };
        let spot = |line, x: f32| {
            let row = |line: u64| line.checked_sub(10).filter(|&row| row < 5);
            let at = |line, _| Some((row(line)? as usize, x));
            panel_spot(text(line), &win, M, at)
        };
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
            first: RowRef::default(),
            x: 200.0,
            y: 0.0,
            w: 100.0,
            h: 100.0,
            text_h: 100.0,
            gutter_w: 0.0,
            wrap: None,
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

    /// The rows of the shared grapheme fixture (docs/text-units.org TU-8): a
    /// label, the text, the scalar indices where clusters start with the scalar
    /// count after them, and the cells a terminal gives the text.
    fn fixture() -> Vec<(String, String, Vec<u64>, u16)> {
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
                let cells = fields.next().unwrap().parse().unwrap();
                (label, text, boundaries, cells)
            })
            .collect()
    }

    /// The shared grapheme fixture (docs/text-units.org TU-8): every cluster
    /// start the server can now land a caret on maps to a byte and back
    /// through the pure halves of the glyph walk. The glyph walk itself is
    /// the shaper's — a font-defined cluster this test cannot pin headlessly.
    #[test]
    fn fixture_cluster_starts_round_trip_through_the_column_halves() {
        let rows = fixture();
        assert!(rows.len() > 15, "fixture loaded");
        for (label, text, boundaries, _) in &rows {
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

    // ── Colors (docs/display.org DV-4) ──────────────────────────────────

    /// The window's own colors, text and background.
    const FG: Rgb = Rgb {
        r: 0xD8,
        g: 0xDE,
        b: 0xE9,
    };
    const BG: Rgb = Rgb {
        r: 0x1E,
        g: 0x1E,
        b: 0x2E,
    };

    fn attrs(attrs: u32) -> ProtoStyle {
        ProtoStyle {
            attrs,
            ..ProtoStyle::default()
        }
    }

    #[test]
    fn dim_and_reverse_are_colors_here() {
        const DIM: u32 = ProtoStyle::DIM;
        const REVERSE: u32 = ProtoStyle::REVERSE;
        assert_eq!(resolve(&attrs(0)), (None, FG));
        assert_eq!(resolve(&attrs(REVERSE)), (Some(FG), BG));
        // Halfway to what is behind it, rounded down.
        let between = Rgb {
            r: 0x7B,
            g: 0x7E,
            b: 0x8B,
        };
        assert_eq!(resolve(&attrs(DIM)), (None, between));
        assert_eq!(resolve(&attrs(DIM | REVERSE)), (Some(FG), between));

        let rgb = |r, g, b| Rgb { r, g, b };
        let colored = |attrs| {
            resolve(&ProtoStyle {
                fg: Some(rgb(200, 100, 255)),
                bg: Some(rgb(101, 0, 0)),
                attrs,
                ..ProtoStyle::default()
            })
        };
        assert_eq!(colored(0), (Some(rgb(101, 0, 0)), rgb(200, 100, 255)));
        assert_eq!(colored(REVERSE), (Some(rgb(200, 100, 255)), rgb(101, 0, 0)));
        assert_eq!(colored(DIM), (Some(rgb(101, 0, 0)), rgb(150, 50, 127)));
        assert_eq!(
            colored(DIM | REVERSE),
            (Some(rgb(200, 100, 255)), rgb(150, 50, 127))
        );
    }

    #[test]
    fn text_without_a_color_takes_a_reversed_fills() {
        let red = Rgb { r: 9, g: 0, b: 0 };
        let filled = |bg| ProtoStyle {
            bg,
            ..attrs(ProtoStyle::REVERSE)
        };
        let colored = ProtoStyle {
            fg: Some(red),
            ..ProtoStyle::default()
        };
        assert_eq!(text_color(&attrs(0), None), FG);
        assert_eq!(text_color(&attrs(0), Some(&colored)), FG);
        assert_eq!(text_color(&attrs(0), Some(&filled(None))), BG);
        assert_eq!(text_color(&attrs(0), Some(&filled(Some(red)))), red);
        assert_eq!(text_color(&colored, Some(&filled(None))), red);
        // One that is reversed too has its own colors, which are the same.
        let reversed = attrs(ProtoStyle::REVERSE);
        assert_eq!(text_color(&reversed, Some(&filled(None))), BG);
        // On its own background text keeps to the window's color.
        let marked = ProtoStyle {
            bg: Some(red),
            ..ProtoStyle::default()
        };
        assert_eq!(text_color(&marked, Some(&filled(None))), FG);
    }

    #[test]
    fn dim_text_fades_toward_the_fill_it_stands_on() {
        let rgb = |r, g, b| Rgb { r, g, b };
        let (red, yellow) = (rgb(255, 0, 0), rgb(255, 255, 0));
        let filled = |attrs| ProtoStyle {
            fg: Some(red),
            bg: Some(yellow),
            attrs,
            ..ProtoStyle::default()
        };
        let (plain, reversed) = (filled(0), filled(ProtoStyle::REVERSE));
        let dim = attrs(ProtoStyle::DIM);
        // Yellow on red, halfway to the red; the window's text, to the yellow.
        assert_eq!(text_color(&dim, Some(&reversed)), rgb(255, 127, 0));
        assert_eq!(text_color(&dim, Some(&plain)), rgb(0xEB, 0xEE, 0x74));
        // So does a color of its own.
        let blue = ProtoStyle {
            fg: Some(rgb(0, 0, 200)),
            ..dim
        };
        assert_eq!(text_color(&blue, Some(&reversed)), rgb(127, 0, 100));
        assert_eq!(text_color(&blue, Some(&plain)), rgb(127, 127, 100));
        // A fill that is only a color of text leaves the window's background.
        let colored = ProtoStyle { bg: None, ..plain };
        assert_eq!(text_color(&dim, Some(&colored)), resolve(&dim).1);
        // On a background of its own nothing of the fill is behind it.
        for own in [
            ProtoStyle {
                bg: Some(rgb(0, 100, 0)),
                ..dim
            },
            attrs(ProtoStyle::DIM | ProtoStyle::REVERSE),
        ] {
            assert_eq!(text_color(&own, Some(&reversed)), resolve(&own).1);
        }
    }

    #[test]
    fn dim_text_in_a_panel_fades_toward_the_panel() {
        let style_of = |id: StyleId| match id.0 {
            1 => ProtoStyle {
                strikethrough: true,
                ..attrs(ProtoStyle::DIM)
            },
            2 => ProtoStyle {
                fg: Some(BG),
                ..ProtoStyle::default()
            },
            _ => ProtoStyle {
                bg: Some(BG),
                ..ProtoStyle::default()
            },
        };
        let half = |a: Rgb, b: Rgb| Rgb {
            r: a.r.midpoint(b.r),
            g: a.g.midpoint(b.g),
            b: a.b.midpoint(b.b),
        };
        for (hints, behind) in [
            (vec![], PROMPT_BG),
            (vec![LineHint::Fill(StyleId(2))], PROMPT_BG),
            (vec![LineHint::Fill(StyleId(3))], BG),
        ] {
            let rows = vec![row(vec![span("ab", 1)], hints)];
            let panel = painted(V1, [100.0, 40.0, 200.0, 20.0], 20.0, rows);
            let quads = panel_quads(&panel, &[vec![(0.0, 20.0)]], style_of);
            let expected = solid(0.0, 0.0, 0.0, 0.0, half(FG, behind)).color;
            assert_eq!(quads.last().unwrap().color, expected);
        }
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
    fn a_fill_is_behind_a_line_only_where_dim_text_shows_it() {
        let style_of = |id: StyleId| match id.0 {
            3 => ProtoStyle {
                bg: Some(FG),
                ..attrs(ProtoStyle::DIM)
            },
            id => attrs(id),
        };
        let (dim, reversed) = (ProtoStyle::DIM, ProtoStyle::REVERSE);
        let hints = [LineHint::Fill(StyleId(7))];
        let behind = |hints: &[LineHint], ids: &[u32]| {
            let spans: Vec<_> = ids.iter().map(|&id| span("x", id)).collect();
            fill_behind(hints, &spans, style_of)
        };
        assert_eq!(behind(&hints, &[0, dim]), Some(StyleId(7)));
        assert_eq!(behind(&[], &[dim]), None);
        // Reversed or on its own background, text has nothing of the fill.
        assert_eq!(behind(&hints, &[0, reversed, 3]), None);
    }

    #[test]
    fn a_reversed_style_is_a_background_wherever_one_is_painted() {
        let style_of = |id: StyleId| attrs(if id.0 == 1 { ProtoStyle::REVERSE } else { 0 });
        let color = solid(0.0, 0.0, 0.0, 0.0, FG).color;
        let win = solo(&end_of(9, 12), 800.0);
        let hints = [LineHint::Fill(StyleId(1))];
        let at = LineBox {
            line: 0,
            y: 0.0,
            rows: 1,
        };
        let fill = fill_quads(&win, [(at, &hints[..])], style_of, M.line_h);
        assert_eq!((fill.len(), fill[0].color), (1, color));

        let (mut under, mut over) = (Vec::new(), Vec::new());
        sign_quads(&win, 0.0, M, &style_of(StyleId(1)), &mut under, &mut over);
        assert_eq!((under.len(), under[0].color), (1, color));

        let rows = vec![
            row(vec![span("ab", 1)], vec![]),
            row(vec![span("ab", 0)], hints.to_vec()),
        ];
        let panel = painted(V1, [100.0, 40.0, 200.0, 40.0], 20.0, rows);
        let extents = [vec![(0.0, 20.0)], vec![(0.0, 20.0)]];
        let quads = panel_quads(&panel, &extents, style_of);
        let reversed: Vec<_> = quads.iter().filter(|q| q.color == color).collect();
        assert_eq!(
            reversed.iter().map(|q| (q.pos, q.size)).collect::<Vec<_>>(),
            [
                ([100.0, 40.0], [200.0, 20.0]),
                ([100.0, 60.0], [200.0, 20.0])
            ]
        );
    }

    #[test]
    fn a_line_through_text_has_the_texts_color() {
        let ruled = |attrs, fill: Option<&ProtoStyle>| {
            let style = ProtoStyle {
                strikethrough: true,
                underline: Some(iota_protocol::UnderlineKind::Line),
                attrs,
                ..ProtoStyle::default()
            };
            let mut out = Vec::new();
            decoration_quads(&style, fill, (0.0, 10.0), 0.0, 20.0, &mut out);
            assert_eq!((out.len(), out[0].color), (2, out[1].color));
            out[0].color
        };
        let of = |color| solid(0.0, 0.0, 0.0, 0.0, color).color;
        let reversed = attrs(ProtoStyle::REVERSE);
        assert_eq!(ruled(0, None), of(FG));
        assert_eq!(ruled(ProtoStyle::REVERSE, None), of(BG));
        assert_eq!(ruled(0, Some(&reversed)), of(BG));
        let dim = resolve(&attrs(ProtoStyle::DIM)).1;
        assert_eq!(ruled(ProtoStyle::DIM, None), of(dim));
    }

    #[test]
    fn a_caret_stands_out_from_what_it_covers() {
        let (dim, reverse) = (attrs(ProtoStyle::DIM), attrs(ProtoStyle::REVERSE));
        let half = resolve(&dim).1;
        assert_eq!(caret_colors(&attrs(0), None), (FG, BG));
        assert_eq!(caret_colors(&dim, None), (FG, half));
        // On swapped colors a caret in the text's color would not show.
        assert_eq!(caret_colors(&reverse, None), (BG, FG));
        assert_eq!(caret_colors(&attrs(0), Some(&reverse)), (BG, FG));
        assert_eq!(caret_colors(&dim, Some(&reverse)), (BG, half));
        let (dark, light) = (
            Rgb { r: 9, g: 9, b: 9 },
            Rgb {
                r: 200,
                g: 200,
                b: 0,
            },
        );
        let fill = ProtoStyle {
            fg: Some(dark),
            bg: Some(light),
            ..reverse
        };
        assert_eq!(caret_colors(&attrs(0), Some(&fill)), (light, dark));
        let red = Rgb { r: 9, g: 0, b: 0 };
        let marked = ProtoStyle {
            bg: Some(red),
            ..ProtoStyle::default()
        };
        assert_eq!(caret_colors(&marked, Some(&reverse)), (FG, BG));
        let reversed = ProtoStyle {
            attrs: ProtoStyle::REVERSE,
            ..marked
        };
        assert_eq!(caret_colors(&reversed, None), (red, FG));
    }

    // ── The cell grid (docs/display.org DV-9) ───────────────────────────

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
