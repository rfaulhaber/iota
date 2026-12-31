//! Paint the client's cached state with ratatui: either a single full-frame
//! view (pre-handshake, before any `Layout` has been cached) or, once a
//! `Layout` has arrived, every window it names into its own rect, each with
//! its own status row when the layout is a real split (G3-6). Pure over its
//! inputs so a `TestBackend` can assert the result.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use iota_client::gutter::{fill_of, gutter_cells, has_line_numbers, sign_of, view_label};
use iota_client::layout::{Geometry, RowRef, unwrapped, wraps};
use iota_client::panel::{PanelSpot, place_panel};
use iota_client::{Client, ViewState};
use iota_protocol::{
    Layout, LineHint, Panel, PanelAnchor, Rgb, Style as ProtoStyle, StyleId, StyledSpan, ViewId,
    Window,
};
use ratatui::Frame;
use ratatui::layout::{Position, Rect, Size};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation};

use crate::width::{self, Row, RowStart};

/// Client-local display state (docs/documentation_and_polish.org DP-15,
/// DP-16): the tab width the flag set, the horizontal scroll of every view
/// this client paints, where its panel was painted, and where the rows of its
/// wrapped lines start (docs/display.org DV-8). All are client geometry the
/// server never learns — the wire's columns are char scalars, and a terminal's
/// tab stops and width are the painter's business (TU-7); mirrors of one view
/// scroll independently. `draw` settles them as it paints each frame and the
/// mouse mapping reads the same values for that frame.
#[derive(Debug, Clone)]
pub struct Display {
    tab_width: u16,
    left_cols: HashMap<ViewId, u16>,
    panels: HashMap<ViewId, PaintedPanel>,
    /// By view, width of the text and line. In a cell because laying a window
    /// out only reads, and that is when lines are broken.
    broken: RefCell<HashMap<(ViewId, u16, u64), BrokenLine>>,
}

/// A line that was broken into rows, a count worth keeping: a window is laid
/// out several times for every frame.
#[derive(Debug, Clone)]
struct BrokenLine {
    /// What the line held then. An edit changes it, and so does whatever
    /// brings another line to this number.
    spans: Vec<StyledSpan>,
    starts: Rc<[RowStart]>,
    /// Whether anything asked for it since the last frame.
    used: bool,
}

/// A panel as the last frame painted it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaintedPanel {
    /// The screen cells it covers.
    pub rect: Rect,
    /// Which state of the view's panel those cells show.
    pub serial: u64,
}

impl Display {
    pub fn new(tab_width: u16) -> Self {
        Display {
            tab_width,
            left_cols: HashMap::new(),
            panels: HashMap::new(),
            broken: RefCell::default(),
        }
    }

    /// Cells per tab stop.
    pub fn tab_width(&self) -> u16 {
        self.tab_width
    }

    /// The first display column `view`'s text area paints — 0 until a caret
    /// has scrolled it.
    pub fn left_col(&self, view: ViewId) -> u16 {
        self.left_cols.get(&view).copied().unwrap_or(0)
    }

    /// `view`'s panel, if the last frame painted one.
    pub fn panel(&self, view: ViewId) -> Option<PaintedPanel> {
        self.panels.get(&view).copied()
    }

    /// Settle `view`'s scroll so the primary caret, at display column
    /// `column`, lies inside a text area `width` cells wide, and return it.
    /// A caret already inside leaves the scroll alone; one outside re-centres
    /// the view on it (vim's `sidescroll=0`), so typing past the edge jumps
    /// half a width and `<home>` lands back at 0. A zero-width area (the
    /// gutter ate it all) changes nothing.
    fn ensure_visible(&mut self, view: ViewId, column: u16, width: u16) -> u16 {
        let current = self.left_col(view);
        let settled = settle(current, column, width);
        if settled != current {
            self.left_cols.insert(view, settled);
        }
        settled
    }

    /// Where the rows of `spans`, line `line` of `view`, start when they are
    /// `width` cells wide.
    fn row_starts(
        &self,
        view: ViewId,
        width: u16,
        line: u64,
        spans: &[StyledSpan],
    ) -> Rc<[RowStart]> {
        let key = (view, width, line);
        let mut broken = self.broken.borrow_mut();
        if let Some(known) = broken.get_mut(&key).filter(|known| known.spans == spans) {
            known.used = true;
            return Rc::clone(&known.starts);
        }
        let text: String = spans.iter().map(|span| span.text.as_str()).collect();
        let starts: Rc<[RowStart]> = width::row_starts(&text, width, self.tab_width).into();
        let line = BrokenLine {
            spans: spans.to_vec(),
            starts: Rc::clone(&starts),
            used: true,
        };
        broken.insert(key, line);
        starts
    }

    /// Drop the scroll of every view not in `live` — views this frame did
    /// not paint — so a closed view's entry does not outlive it, and the rows
    /// of every line that nothing asked for since the last frame.
    fn retain(&mut self, live: &[ViewId]) {
        self.left_cols.retain(|view, _| live.contains(view));
        self.broken
            .get_mut()
            .retain(|_, line| std::mem::take(&mut line.used));
    }

    /// A display that scrolled `view` to `left_col`.
    #[cfg(test)]
    pub(crate) fn scrolled(tab_width: u16, view: ViewId, left_col: u16) -> Self {
        let mut display = Display::new(tab_width);
        display.left_cols.insert(view, left_col);
        display
    }
}

/// The scroll that keeps display column `column` inside `[left, left +
/// width)`: `current` when it already does, else the caret's column less half
/// the width, floored at 0.
fn settle(current: u16, column: u16, width: u16) -> u16 {
    if width == 0 || (column >= current && column < current.saturating_add(width)) {
        current
    } else {
        column.saturating_sub(width / 2)
    }
}

/// Call `act` with what a window of `size` showing `view` looks like laid out,
/// with the gutter it has when line `first_line` is on top.
pub(crate) fn lay_out<R>(
    view_id: ViewId,
    view: &ViewState,
    first_line: u64,
    size: Size,
    display: &Display,
    act: impl FnOnce(&Geometry) -> R,
) -> R {
    let rows = u32::from(size.height);
    if !wraps(view) {
        return unwrapped(view, rows, act);
    }
    let width = size.width - gutter_in(view, first_line, size);
    let starts = |line| {
        let spans = view.lines.get(&line)?;
        Some(display.row_starts(view_id, width, line, spans))
    };
    let caret = view.primary_cursor().map(|caret| {
        let row = starts(caret.line).map_or(0, |starts| width::row_of(&starts, caret.column));
        (caret.line, row as u32)
    });
    act(&Geometry {
        rows,
        row_count: &|line| starts(line).map(|starts| starts.len() as u32),
        caret,
        reports: true,
    })
}

/// What each row of `view_id`'s window shows in a text area of `size`. Past the
/// end of the text the lines are counted on, one to a row.
pub(crate) fn shown_rows(
    client: &Client,
    view_id: ViewId,
    view: &ViewState,
    size: Size,
    display: &Display,
) -> Vec<RowRef> {
    let first = client.top_row(view_id).line;
    let layout = client.layout_of(view_id).filter(|_| wraps(view));
    let mut rows = layout.map_or_else(Vec::new, |layout| {
        lay_out(view_id, view, first, size, display, |g| layout.visible(g))
    });
    let next = rows.last().map_or(first, |last| last.line + 1);
    let past_end = (next..).map(|line| RowRef { line, row: 0 });
    rows.extend(past_end.take(usize::from(size.height) - rows.len()));
    rows
}

/// The part of `rect` that shows text: all of it, less the status row on its
/// last if it `has_status`.
pub(crate) fn text_area_of(rect: Rect, has_status: bool) -> Rect {
    Rect {
        height: rect.height.saturating_sub(u16::from(has_status)),
        ..rect
    }
}

/// One window's text as it is laid out. The text, the caret, a panel's anchor
/// and the mouse all go by it, so that they cannot disagree.
pub(crate) struct TextWindow<'a> {
    view_id: ViewId,
    view: &'a ViewState,
    area: Rect,
    /// The cells of `area` the gutter takes (`iota_client::gutter`).
    gutter: u16,
    /// What each row of `area` shows, from [`shown_rows`].
    rows: &'a [RowRef],
}

impl<'a> TextWindow<'a> {
    pub fn new(view_id: ViewId, view: &'a ViewState, rows: &'a [RowRef], area: Rect) -> Self {
        let rows = &rows[..rows.len().min(usize::from(area.height))];
        let first_line = rows.first().map_or(0, |first| first.line);
        TextWindow {
            view_id,
            view,
            area,
            gutter: gutter_in(view, first_line, area.as_size()),
            rows,
        }
    }

    fn text_width(&self) -> u16 {
        self.area.width - self.gutter
    }

    /// The part of the area beside the gutter.
    fn beside_gutter(&self) -> Rect {
        Rect {
            x: self.area.x + self.gutter,
            width: self.text_width(),
            ..self.area
        }
    }

    /// Where the rows of `line` start; `None` if they are not broken, and for a
    /// line that is not there.
    fn starts(&self, line: u64, display: &Display) -> Option<Rc<[RowStart]>> {
        let spans = self.view.lines.get(&line).filter(|_| wraps(self.view))?;
        Some(display.row_starts(self.view_id, self.text_width(), line, spans))
    }

    /// The char column `char_col` of `line` as a display column of its row, and
    /// that row, counted from the window's first; `None` when it is out of sight.
    fn cell_of(&self, line: u64, char_col: u64, display: &Display) -> Option<(u16, u16)> {
        let starts = self.starts(line, display);
        let row = starts.as_ref().map_or(0, |s| width::row_of(s, char_col));
        let at = RowRef {
            line,
            row: row as u32,
        };
        let shown = self.rows.iter().position(|&shown| shown == at)?;
        let text = self.view.line_text(line);
        let row = row_in(&text, starts.as_deref(), at);
        Some((row.cell_of(char_col, display.tab_width()), shown as u16))
    }

    /// [`cell_of`](Self::cell_of) as a cell of the area, with the text scrolled
    /// to `left_col`. A column past the right edge is held at the last cell: a
    /// blank that a row breaks at can lie there, and so does the end of a full
    /// row.
    fn cell_in_area(
        &self,
        line: u64,
        char_col: u64,
        left_col: u16,
        display: &Display,
    ) -> Option<(u16, u16)> {
        let (column, row) = self.cell_of(line, char_col, display)?;
        let last = self.text_width().saturating_sub(1);
        Some((self.gutter + column.saturating_sub(left_col).min(last), row))
    }

    /// The line and char column a click on cell `(x, y)` of the area means. The
    /// gutter is the start of the row beside it — vim's own convention for a
    /// line's first — and a row past the end of the text the start of the line
    /// that would be there.
    pub fn position_at(&self, x: u16, y: u16, display: &Display) -> Option<(u64, u64)> {
        if x >= self.area.width {
            return None;
        }
        let at = *self.rows.get(usize::from(y))?;
        let starts = self.starts(at.line, display);
        let text = self.view.line_text(at.line);
        let row = row_in(&text, starts.as_deref(), at);
        let char_col = match x.checked_sub(self.gutter) {
            Some(cell) => {
                let cell = cell.saturating_add(display.left_col(self.view_id));
                row.char_col_at(cell, display.tab_width())
            }
            None => row.start.char_col,
        };
        Some((at.line, char_col))
    }
}

/// Row `at` of its line, whose text is `text` and whose rows begin at `starts`
/// if it is broken into any.
fn row_in<'t>(text: &'t str, starts: Option<&[RowStart]>, at: RowRef) -> Row<'t> {
    starts.map_or(Row::whole(text), |starts| {
        Row::nth(text, starts, at.row as usize)
    })
}

/// Draw the client's current state. The status line shows `message` when set
/// (errors), else `status` (mode indicator / `:` command line / command result).
///
/// Once the server has announced a `Layout` (G3-3), it is authoritative:
/// every window it names gets painted, not just the focused one. Before the
/// first `LayoutUpdate` arrives — or in the degenerate case of a layout with
/// no windows — this falls back to the single full-frame view, unchanged
/// from before splits existed.
pub fn draw(frame: &mut Frame, client: &Client, display: &mut Display) {
    display.panels.clear();
    let area = frame.area();
    let status = if client.message().is_empty() {
        client.status()
    } else {
        client.message()
    };
    match client.layout().filter(|layout| !layout.windows.is_empty()) {
        Some(layout) => {
            draw_layout(frame, area, client, layout, status, display);
            let live: Vec<ViewId> = layout.windows.iter().map(|window| window.view).collect();
            display.retain(&live);
        }
        None => match client.primary_view() {
            Some((id, view)) => {
                let size = text_area_of(area, true).as_size();
                let rows = shown_rows(client, id, view, size, display);
                draw_view(
                    frame,
                    area,
                    id,
                    view,
                    &rows,
                    |id| client.style(id),
                    status,
                    client.panel(id),
                    display,
                );
                display.retain(&[id]);
            }
            None => {
                let status_area = Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1)
                    .intersection(area);
                frame.render_widget(chrome(status, display.tab_width()), status_area);
            }
        },
    }
}

/// Paint every window in `layout` into its cell rect, then the terminal's own
/// last row for the global message/status line (G3-6). The layout area
/// itself already excludes that row: the TUI reports `rows - 1` as its
/// drawable height (G1-5), so the server never places a window there.
///
/// Per-window status rows appear only in a real split (two or more windows) —
/// vim's `laststatus=1`. This is a contract with the server, not just taste:
/// it takes a never-split connection's window to have the full
/// drawable height and only subtracts the status row for real splits, and
/// every connection gets a one-window `LayoutUpdate` at Hello — a solo status
/// row would hide the last text line the server renders.
fn draw_layout(
    frame: &mut Frame,
    area: Rect,
    client: &Client,
    layout: &Layout,
    status: &str,
    display: &mut Display,
) {
    let split = layout.windows.len() >= 2;
    let mut focused_cursor = None;
    for window in &layout.windows {
        let Some(rect) = clamp_to_frame(window, area) else {
            continue;
        };
        // A `LayoutUpdate` can name a window before that window's first
        // `ViewSnapshot` arrives (G3-3 sends the layout, then renders
        // newly-visible views) — nothing cached to paint yet.
        let Some(view) = client.view(window.view) else {
            continue;
        };
        let focused = window.view == layout.focused;
        let size = text_area_of(rect, split).as_size();
        let rows = shown_rows(client, window.view, view, size, display);
        let cursor = draw_window(
            frame,
            rect,
            window.view,
            view,
            &rows,
            |id| client.style(id),
            focused,
            split,
            client.panel(window.view),
            display,
        );
        // Several windows can show the focused view, and not all of them its
        // caret.
        if focused {
            focused_cursor = cursor.or(focused_cursor);
        }
    }

    let status_area =
        Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1).intersection(area);
    frame.render_widget(chrome(status, display.tab_width()), status_area);

    // Hardware cursor: the focused window's caret only (G3-6) — other
    // windows' carets are never visible, even when in range.
    if let Some(position) = focused_cursor {
        frame.set_cursor_position(position);
    }
}

/// Intersect `window`'s server-computed cell rect with the frame ratatui
/// actually has this paint. The server derives rects from the last size it
/// was told (G3-3); a resize racing an in-flight `LayoutUpdate` can hand back
/// a rect the current frame no longer covers. `Rect::intersection` clamps
/// that down to what's real instead of handing an out-of-bounds rect to
/// `Frame::render_widget`, which indexes the backend buffer directly and
/// panics rather than clipping.
fn clamp_to_frame(window: &Window, frame_area: Rect) -> Option<Rect> {
    let cell = |v: u32| u16::try_from(v).unwrap_or(u16::MAX);
    let rect = Rect::new(
        cell(window.x),
        cell(window.y),
        cell(window.width),
        cell(window.height),
    )
    .intersection(frame_area);
    (!rect.is_empty()).then_some(rect)
}

/// Paint one window of a layout (G3-6): buffer text, and — only when the
/// layout is a real `split` — that window's own status row on the last row: a
/// left-aligned label, reversed video when `focused`. A solo window's text
/// covers its whole rect instead (see `draw_layout`). Returns the window's
/// caret screen position (if visible), leaving it to the caller to apply it
/// only for the layout's focused window.
#[allow(clippy::too_many_arguments)]
fn draw_window(
    frame: &mut Frame,
    rect: Rect,
    view_id: ViewId,
    view: &ViewState,
    rows: &[RowRef],
    style_of: impl Fn(StyleId) -> ProtoStyle,
    focused: bool,
    split: bool,
    panel: Option<&Panel>,
    display: &mut Display,
) -> Option<Position> {
    let text_area = text_area_of(rect, split);
    let window = TextWindow::new(view_id, view, rows, text_area);
    let caret = paint_text_area(frame, &window, &style_of, panel, display);

    if split {
        let status_area = Rect::new(rect.x, text_area.bottom(), rect.width, 1);
        let mut status_style = Style::default();
        if focused {
            status_style = status_style.add_modifier(Modifier::REVERSED);
        }
        frame.render_widget(
            chrome(&view_label(view), display.tab_width()).style(status_style),
            status_area,
        );
    }

    caret
}

/// A status line, message or window label as a widget, on the one row it has:
/// tabs expanded, line breaks blank and control characters spelled out.
fn chrome(text: &str, tab_width: u16) -> Paragraph<'static> {
    Paragraph::new(Line::from(width::painted_line(text, tab_width)))
}

/// Render `view` into `area`: text in all rows but the last, `status` on the
/// last, and the primary caret. `rows` is what each text row shows, `style_of`
/// resolves a span's palette id.
#[allow(clippy::too_many_arguments)]
pub fn draw_view(
    frame: &mut Frame,
    area: Rect,
    view_id: ViewId,
    view: &ViewState,
    rows: &[RowRef],
    style_of: impl Fn(StyleId) -> ProtoStyle,
    status: &str,
    panel: Option<&Panel>,
    display: &mut Display,
) {
    let text_area = text_area_of(area, true);
    let status_area = Rect::new(area.x, text_area.bottom(), area.width, 1).intersection(area);

    let window = TextWindow::new(view_id, view, rows, text_area);
    let caret = paint_text_area(frame, &window, &style_of, panel, display);
    frame.render_widget(chrome(status, display.tab_width()), status_area);

    if let Some(position) = caret {
        frame.set_cursor_position(position);
    }
}

/// Paint one window's text area — the part `draw_view` and `draw_window`
/// share: settle the view's horizontal scroll on the primary caret (DP-16),
/// then the text from that scroll, the panel over it, and return the caret's
/// screen position. The scroll settles before anything paints so the text, the
/// panel anchor and the caret all read the one value this frame. A view that
/// wraps has none, and forgets the one it had.
fn paint_text_area(
    frame: &mut Frame,
    window: &TextWindow,
    style_of: &impl Fn(StyleId) -> ProtoStyle,
    panel: Option<&Panel>,
    display: &mut Display,
) -> Option<Position> {
    let left_col = if wraps(window.view) {
        display.left_cols.remove(&window.view_id);
        0
    } else if let Some(caret) = window.view.primary_cursor()
        && let Some((column, _)) = window.cell_of(caret.line, caret.column, display)
    {
        display.ensure_visible(window.view_id, column, window.text_width())
    } else {
        display.left_col(window.view_id)
    };

    render_text(frame, window, style_of, left_col, display);
    if let Some(panel) = panel
        && let Some(rect) = draw_panel(frame, window, panel, style_of, left_col, display)
    {
        let serial = panel.serial;
        display
            .panels
            .insert(window.view_id, PaintedPanel { rect, serial });
    }
    cursor_position(window, left_col, display)
}

/// The gutter of a text area of `size` with line `first_line` on top. It leaves
/// room for the numbers of as many lines as there are rows, however many rows
/// they take, so that it does not depend on where they break.
fn gutter_in(view: &ViewState, first_line: u64, size: Size) -> u16 {
    gutter_cells(view, first_line, size.height, size.width)
}

/// Paint the text of `window`, behind a line-number gutter (G4-3). The first
/// row of a line that is present in the cache gets its 1-based number,
/// right-aligned and dimmed, and its sign in the gutter's last column; beside
/// the rows it goes on in, the gutter is blank. A line absent from the cache is
/// past the buffer's end — the server's snapshot sends a `LineUpdate` for every
/// existing line in the viewport, including empty ones, so within the rendered
/// viewport an absent row can only mean past-EOF — and gets a dim `~` at the
/// gutter's left edge instead, with no text after it. A view without line
/// numbers has neither, only the signs' column. A window too narrow for the
/// gutter plus one text cell drops the gutter entirely rather than squeezing
/// text into nothing. Text paints from display column `left_col` to the
/// window's right edge with tabs at stops of the display's width
/// (`visible_spans`), a filled line's over its fill, which reaches that edge on
/// every row. Shared by the single-view fallback (`draw_view`) and per-window
/// painting (`draw_window`, G3-6) so both stay pixel-identical over the same
/// inputs.
fn render_text(
    frame: &mut Frame,
    window: &TextWindow,
    style_of: impl Fn(StyleId) -> ProtoStyle,
    left_col: u16,
    display: &Display,
) {
    let (view, gutter) = (window.view, window.gutter);
    let (tab_width, text_width) = (display.tab_width(), window.text_width());

    let mut lines: Vec<Line> = Vec::with_capacity(window.rows.len());
    let mut fills: Vec<Option<Style>> = Vec::with_capacity(window.rows.len());
    for of_line in window
        .rows
        .chunk_by(|above, below| above.line == below.line)
    {
        let index = of_line[0].line;
        let present = view.lines.get(&index);
        let hints = view.line_hints.get(&index).map_or(&[][..], Vec::as_slice);
        let fill = fill_style(hints, &style_of);
        let text = view.line_text(index);
        let starts = window.starts(index, display);
        for &at in of_line {
            fills.push(fill);
            let mut spans: Vec<Span> = Vec::new();
            if gutter > 0 && at.row > 0 {
                spans.push(Span::styled(" ".repeat(usize::from(gutter)), GUTTER));
            } else if gutter > 0 {
                if has_line_numbers(view) {
                    spans.push(gutter_span(index, present.is_some(), gutter - 1));
                }
                spans.push(match sign_of(hints) {
                    Some(sign) => sign_span(sign, &style_of, tab_width),
                    None => Span::styled(" ", GUTTER),
                });
            }
            if let Some(line_spans) = present {
                let row = row_in(&text, starts.as_deref(), at);
                spans.extend(
                    visible_spans(line_spans, row, tab_width, left_col, text_width)
                        .into_iter()
                        .map(|(text, style)| Span::styled(text, on_fill(style_of(style), fill))),
                );
            }
            lines.push(Line::from(spans));
        }
    }
    paint_fills(frame, window.beside_gutter(), &fills);
    frame.render_widget(Paragraph::new(lines), window.area);
}

/// The spans of `row` of a line as the painter must see them: cluster-aligned,
/// every cluster as `width::painted` writes it — tabs expanded to the spaces
/// that reach their next stop of `tab_width`, control characters spelled out —
/// and only the `cells` display cells from the row's `left_col` on. `Paragraph`
/// would otherwise write a raw `\t` as one cell while the terminal jumps to its
/// own stop and the next repositioned write lands on top of the shifted text —
/// the garble the DP-15 live check recorded — and would pass an escape sequence
/// in a file straight to the terminal. A cluster straddling the left cut — an
/// expanded tab, a wide char — contributes blank cells for the part past it,
/// the tail a terminal shows of a tab that began off-screen. Nothing starting
/// past the right edge is built, so a long line costs a frame little more than
/// what shows of it, and a blank that a row breaks at is not painted there.
fn visible_spans(
    line_spans: &[StyledSpan],
    row: Row,
    tab_width: u16,
    left_col: u16,
    cells: u16,
) -> Vec<(String, StyleId)> {
    let mut col = row.start.display_col;
    let cut = col + usize::from(left_col);
    let edge = cut + usize::from(cells);
    let mut out = Vec::new();
    for (text, style) in cluster_aligned(row, line_spans) {
        if col >= edge {
            break;
        }
        let mut kept = String::new();
        for cluster in text.graphemes(true) {
            let start = col;
            if start >= edge {
                break;
            }
            let width = width::cluster_width(cluster, start, tab_width);
            col += width;
            if col <= cut {
                continue;
            }
            if start < cut {
                kept.extend(std::iter::repeat_n(' ', col - cut));
            } else {
                kept.push_str(&width::painted(cluster, width));
            }
        }
        if !kept.is_empty() {
            out.push((kept, style));
        }
    }
    out
}

/// The spans of `row` of a line with every edge on a grapheme-cluster boundary.
/// A style run that ends inside a cluster — a search match on the base of a
/// composed character, a highlight ending between an emoji and its skin tone —
/// is extended to the cluster's end and the run after it shortened (or
/// dropped): a cell holds one symbol in one style, and `Paragraph` segments
/// each span on its own, so a split cluster would paint as two symbols where
/// `width.rs` counts one (docs/text-units.org TU-7). Spans already on
/// boundaries pass through unchanged.
fn cluster_aligned<'a>(
    row: Row<'a>,
    line_spans: &'a [StyledSpan],
) -> impl Iterator<Item = (&'a str, StyleId)> {
    let mut taken = 0usize;
    let mut span_end = 0usize;
    line_spans.iter().filter_map(move |span| {
        span_end += span.text.len();
        // Rows start and end between clusters, so the text of one tells where
        // its own are.
        let end = span_end.saturating_sub(row.start.byte).min(row.text.len());
        if end <= taken {
            return None;
        }
        let run = taken..boundary_from(row.text, end);
        taken = run.end;
        Some((&row.text[run], span.style))
    })
}

/// The first grapheme-cluster boundary of `text` at or after the char boundary
/// `at`, found from its neighborhood: segmenting the whole of a long line
/// would cost more than painting what shows of it.
fn boundary_from(text: &str, at: usize) -> usize {
    let cursor = || GraphemeCursor::new(at, text.len(), true);
    if matches!(cursor().is_boundary(text, 0), Ok(true)) {
        return at;
    }
    match cursor().next_boundary(text, 0) {
        Ok(Some(next)) => next,
        _ => text.len(),
    }
}

/// The gutter's fixed v1 style: dim, so the numbers recede behind the text.
const GUTTER: Style = Style::new().fg(Color::DarkGray);

/// A row's gutter but for its last cell, the sign's (G4-3): the 1-based line
/// number right-aligned into `width` columns when `present`, else a `~` at the
/// left edge padded out to them, vim's past-EOF marker.
fn gutter_span(index: u64, present: bool, width: u16) -> Span<'static> {
    let pad = usize::from(width);
    let text = if present {
        format!("{:>pad$}", index + 1)
    } else {
        format!("{:<pad$}", "~")
    };
    Span::styled(text, GUTTER)
}

/// `sign` cut to its first cell. A character wider than one leaves the cell
/// blank: painted whole it would cover the text beside it.
fn sign_span(
    sign: &StyledSpan,
    style_of: impl Fn(StyleId) -> ProtoStyle,
    tab_width: u16,
) -> Span<'static> {
    let painted = width::painted_line(&sign.text, tab_width);
    let first = painted
        .graphemes(true)
        .next()
        .filter(|cluster| width::cluster_width(cluster, 0, tab_width) == 1)
        .unwrap_or(" ");
    Span::styled(first.to_owned(), to_ratatui(style_of(sign.style)))
}

/// Paint `panel` over `text_area` (CP-1) and return the screen cells it
/// covers. The client's half is placement only — map the logical anchor to a
/// cell, on the row that shows it, the way `cursor_position` does and let
/// `place_panel` say where the rows go. Rows arrive pre-paged and pre-styled; a
/// filled row takes its fill to the panel's edge, and trailing pad inherits any
/// other row's last span style, so the panel reads as a solid block. A text
/// anchor shifts by the window's horizontal scroll like the caret does; rows
/// paint the way text does, so their widths are measured on what is painted.
fn draw_panel(
    frame: &mut Frame,
    window: &TextWindow,
    panel: &Panel,
    style_of: &impl Fn(StyleId) -> ProtoStyle,
    left_col: u16,
    display: &Display,
) -> Option<Rect> {
    let (text_area, tab_width) = (window.area, display.tab_width());
    if panel.rows.is_empty() || text_area.is_empty() {
        return None;
    }
    let spot = match panel.anchor {
        PanelAnchor::Text { line, col } => {
            let (col, row) = window.cell_in_area(line, col, left_col, display)?;
            PanelSpot::Cell { col, row }
        }
        // The commandline site (CS-4): adjacent to the echo/status area,
        // which sits below the text.
        PanelAnchor::EchoArea => PanelSpot::Echo,
    };

    let rows: Vec<Vec<(String, StyleId)>> = panel
        .rows
        .iter()
        .map(|row| {
            let text: String = row.spans.iter().map(|span| span.text.as_str()).collect();
            let whole = Row::whole(&text);
            visible_spans(&row.spans, whole, tab_width, 0, text_area.width)
        })
        .collect();
    let width = rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|(text, _)| width::display_column(text, u64::MAX, tab_width))
                .sum::<u16>()
        })
        .max()
        .unwrap_or(0);
    let placed = place_panel(
        spot,
        width,
        u16::try_from(rows.len()).unwrap_or(u16::MAX),
        (text_area.width, text_area.height),
    )?;

    let fills: Vec<Option<Style>> = panel
        .rows
        .iter()
        .map(|row| fill_style(&row.hints, style_of))
        .collect();
    let lines: Vec<Line> = rows
        .into_iter()
        .zip(&fills)
        .take(usize::from(placed.height))
        .map(|(row, &fill)| {
            let mut spans: Vec<Span> = Vec::with_capacity(row.len() + 1);
            let mut used = 0u16;
            let mut last_style = Style::default();
            for (text, style) in row {
                used = used.saturating_add(width::display_column(&text, u64::MAX, tab_width));
                last_style = on_fill(style_of(style), fill);
                spans.push(Span::styled(text, last_style));
            }
            if used < placed.width && fill.is_none() {
                spans.push(Span::styled(
                    " ".repeat(usize::from(placed.width - used)),
                    last_style,
                ));
            }
            Line::from(spans)
        })
        .collect();

    // `Clear` indexes the buffer directly and panics outside it.
    let rect = Rect::new(
        text_area.x + placed.x,
        text_area.y + placed.y,
        placed.width,
        placed.height,
    )
    .intersection(frame.area());
    frame.render_widget(Clear, rect);
    paint_fills(frame, rect, &fills);
    frame.render_widget(Paragraph::new(lines), rect);
    Some(rect)
}

/// What `hints` fill a row with, if anything: a background, or for a reversed
/// style its colors swapped, which is all a terminal has for a default
/// foreground behind the text.
fn fill_style(hints: &[LineHint], style_of: impl Fn(StyleId) -> ProtoStyle) -> Option<Style> {
    let of = style_of(fill_of(hints)?);
    let fill = to_ratatui(ProtoStyle {
        fg: of.fg.filter(|_| of.reverse()),
        bg: of.bg,
        attrs: of.attrs & ProtoStyle::REVERSE,
        ..ProtoStyle::default()
    });
    (of.reverse() || of.bg.is_some()).then_some(fill)
}

/// Fill the rows of `area`, top to bottom, with `fills`. The text is painted
/// after: a span without a background leaves the cell's as it is, so it stands
/// on the fill, and cells no text reaches keep it too.
fn paint_fills(frame: &mut Frame, area: Rect, fills: &[Option<Style>]) {
    for (row, fill) in area.rows().zip(fills) {
        if let Some(fill) = fill {
            frame.buffer_mut().set_style(row, *fill);
        }
    }
}

/// How text in `style` is painted in a row filled with `fill`. In the cells of
/// a reversed fill foreground and background are swapped, so text that has no
/// background of its own is colored by its cell's.
fn on_fill(style: ProtoStyle, fill: Option<Style>) -> Style {
    let mut text = to_ratatui(style);
    if fill.is_some_and(|fill| fill.add_modifier.contains(Modifier::REVERSED)) {
        if style.reverse() || style.bg.is_some() {
            return Style::reset().patch(text);
        }
        text.bg = text.fg.take();
    }
    text
}

/// The screen position of the primary caret of `window`, or `None` when it is
/// scrolled out of the vertical viewport: the wire's char-scalar cursor column
/// as an actual display column (G4-2) of its row, less the horizontal scroll and
/// past the gutter `render_text` painted (contract 5), so the two can never
/// disagree.
fn cursor_position(window: &TextWindow, left_col: u16, display: &Display) -> Option<Position> {
    let caret = window.view.primary_cursor()?;
    let (x, y) = window.cell_in_area(caret.line, caret.column, left_col, display)?;
    Some(Position::new(window.area.x + x, window.area.y + y))
}

fn to_ratatui(style: ProtoStyle) -> Style {
    let mut out = Style::default();
    if let Some(Rgb { r, g, b }) = style.fg {
        out = out.fg(Color::Rgb(r, g, b));
    }
    if let Some(Rgb { r, g, b }) = style.bg {
        out = out.bg(Color::Rgb(r, g, b));
    }
    if style.bold {
        out = out.add_modifier(Modifier::BOLD);
    }
    if style.italic {
        out = out.add_modifier(Modifier::ITALIC);
    }
    // ratatui's cell model carries no underline *kind*, so every kind
    // degrades to a plain underline (GU-1's sanctioned fallback); the color
    // survives via `underline_color`.
    if style.underline.is_some() {
        out = out.add_modifier(Modifier::UNDERLINED);
    }
    if let Some(Rgb { r, g, b }) = style.underline_color {
        out = out.underline_color(Color::Rgb(r, g, b));
    }
    if style.strikethrough {
        out = out.add_modifier(Modifier::CROSSED_OUT);
    }
    if style.dim() {
        out = out.add_modifier(Modifier::DIM);
    }
    // What a reversed style swaps in is its own background, the terminal's when
    // it has none, and not that of a fill beneath it.
    if style.reverse() {
        out = out
            .bg(out.bg.unwrap_or(Color::Reset))
            .add_modifier(Modifier::REVERSED);
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::collections::BTreeMap;
    use std::thread;

    use super::*;
    use iota_protocol::{
        ClientRequest, CursorMarker, FromClient, FromServer, HelloResult, LineUpdate,
        PROTOCOL_VERSION, PanelRow, Place, ServerNotification, ServerResponse, StyledSpan,
        ViewHint, ViewId, ViewInfo, ViewSnapshot, WindowId, in_process,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn view(text: &str, top_line: u64, cursor_col: u64) -> ViewState {
        let mut lines = BTreeMap::new();
        lines.insert(
            top_line,
            vec![StyledSpan {
                text: text.to_owned(),
                style: StyleId(0),
            }],
        );
        ViewState {
            place: Place {
                top_line,
                ..Default::default()
            },
            lines,
            cursors: vec![CursorMarker {
                line: top_line,
                column: cursor_col,
                primary: true,
            }],
            ..Default::default()
        }
    }

    /// Like `view`, but with consecutive present lines starting at `top_line`
    /// — for gutter tests (G4-3) that need more than one row of cache.
    fn multi_line_view(
        texts: &[&str],
        top_line: u64,
        cursor_line: u64,
        cursor_col: u64,
    ) -> ViewState {
        let mut lines = BTreeMap::new();
        for (offset, text) in texts.iter().enumerate() {
            lines.insert(
                top_line + offset as u64,
                vec![StyledSpan {
                    text: (*text).to_owned(),
                    style: StyleId(0),
                }],
            );
        }
        ViewState {
            place: Place {
                top_line,
                ..Default::default()
            },
            lines,
            cursors: vec![CursorMarker {
                line: cursor_line,
                column: cursor_col,
                primary: true,
            }],
            ..Default::default()
        }
    }

    /// The rows of a window that starts at line `top` and does not wrap.
    fn from_line(top: u64) -> Vec<RowRef> {
        (top..top + 100)
            .map(|line| RowRef { line, row: 0 })
            .collect()
    }

    fn concat(spans: &[StyledSpan]) -> String {
        spans.iter().map(|span| span.text.as_str()).collect()
    }

    /// Where the caret of `view` is in a text area at `area`, tabs being 8 wide.
    fn caret_in(view: &ViewState, area: Rect) -> Option<Position> {
        let rows = from_line(view.place.top_line);
        let window = TextWindow::new(ViewId(1), view, &rows, area);
        cursor_position(&window, 0, &Display::new(8))
    }

    fn row_text(backend: &TestBackend, y: u16, width: u16) -> String {
        let buffer = backend.buffer();
        (0..width).map(|x| buffer[(x, y)].symbol()).collect()
    }

    #[test]
    fn paints_the_line_and_status() {
        let mut terminal = Terminal::new(TestBackend::new(12, 3)).unwrap();
        let view = view("abc", 0, 2);
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view,
                    &from_line(view.place.top_line),
                    |_| ProtoStyle::default(),
                    "-- INSERT --",
                    None,
                    &mut Display::new(8),
                )
            })
            .unwrap();
        // Text rows fill all but the last; the buffer line lands on row 0,
        // behind a 4-wide gutter ("  1 ") since only line 0 is present (G4-3).
        assert_eq!(row_text(terminal.backend(), 0, 12).trim_end(), "  1 abc");
        // The last row is the status line.
        assert_eq!(
            row_text(terminal.backend(), 2, 12).trim_end(),
            "-- INSERT --"
        );
    }

    #[test]
    fn cursor_lands_at_the_caret_column() {
        // 12x3 area → text_area height 2. Caret at (line 0, col 2), top_line 0.
        // Gutter width 4 (only line 0 present); display column of "ab" is 2.
        let text_area = Rect::new(0, 0, 12, 2);
        let pos = caret_in(&view("abc", 0, 2), text_area).unwrap();
        assert_eq!(pos, Position::new(6, 0));
    }

    #[test]
    fn cursor_scrolled_above_the_viewport_is_hidden() {
        // Caret on line 0 but the viewport starts at line 5: not visible.
        let mut view = view("abc", 5, 0);
        view.cursors = vec![CursorMarker {
            line: 0,
            column: 0,
            primary: true,
        }];
        assert!(caret_in(&view, Rect::new(0, 0, 12, 2)).is_none());
    }

    #[test]
    fn cursor_column_is_clamped_into_the_area() {
        // A line long enough that its display width outruns the area (12
        // wide, minus a 4-wide gutter leaves 8 text cells) clamps the caret
        // to the last cell rather than rendering off-screen.
        let pos = caret_in(&view("abcdefghij", 0, 999), Rect::new(0, 0, 12, 2)).unwrap();
        assert_eq!(pos, Position::new(11, 0));
    }

    // ── Slices RS-4 / RS-5: tabs and horizontal scroll (DP-15, DP-16) ──

    /// Paint `view` through `draw_view` into a `width`×`height` backend with
    /// `display`, returning the terminal (its buffer and caret to assert on).
    fn paint(
        view: &ViewState,
        width: u16,
        height: u16,
        display: &mut Display,
    ) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    view,
                    &from_line(view.place.top_line),
                    |_| ProtoStyle::default(),
                    "",
                    None,
                    display,
                )
            })
            .unwrap();
        terminal
    }

    #[test]
    fn a_tab_paints_as_spaces_to_the_next_stop() {
        // The DP-15 live check: a raw `\t` through `Paragraph` moved the
        // terminal to its own stop and the next write garbled the line.
        // Expanded, "\ta" is eight blank cells then "a", behind the gutter;
        // the caret after the tab sits where "a" does.
        let mut terminal = paint(&view("\ta", 0, 1), 20, 3, &mut Display::new(8));
        assert_eq!(row_text(terminal.backend(), 0, 20), "  1         a       ");
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(12, 0)
        );
    }

    #[test]
    fn tab_stops_count_from_the_line_start_not_the_gutter() {
        // "ab\tc": the tab starts at column 2 and reaches column 8 — six
        // cells — whatever the gutter's width is.
        let mut terminal = paint(&view("ab\tc", 0, 3), 20, 3, &mut Display::new(8));
        assert_eq!(row_text(terminal.backend(), 0, 20), "  1 ab      c       ");
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(12, 0)
        );
    }

    #[test]
    fn the_tab_width_option_moves_the_stops() {
        let mut terminal = paint(&view("\ta\tb", 0, 3), 20, 3, &mut Display::new(4));
        assert_eq!(row_text(terminal.backend(), 0, 20), "  1     a   b       ");
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(12, 0)
        );
    }

    #[test]
    fn a_tab_keeps_its_span_style() {
        // The expansion inherits the tab's span style, so a highlighted
        // tab paints as highlighted blanks — a search match on whitespace
        // stays visible.
        let mut lines = BTreeMap::new();
        lines.insert(
            0,
            vec![
                StyledSpan {
                    text: "\t".to_owned(),
                    style: StyleId(1),
                },
                StyledSpan {
                    text: "x".to_owned(),
                    style: StyleId(0),
                },
            ],
        );
        let view = ViewState {
            lines,
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view,
                    &from_line(view.place.top_line),
                    |id| ProtoStyle {
                        bold: id == StyleId(1),
                        ..ProtoStyle::default()
                    },
                    "",
                    None,
                    &mut Display::new(8),
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        for x in 4..12 {
            assert!(
                buffer[(x, 0)].modifier.contains(Modifier::BOLD),
                "cell {x} carries the tab's style"
            );
        }
        assert!(!buffer[(12, 0)].modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn settle_keeps_the_caret_inside_the_width() {
        // Inside: unchanged. Past the right edge: the caret lands mid-width.
        // Left of the scroll: the same rule, floored at 0.
        assert_eq!(settle(0, 5, 8), 0);
        assert_eq!(settle(0, 7, 8), 0);
        assert_eq!(settle(0, 8, 8), 4);
        assert_eq!(settle(6, 20, 8), 16);
        assert_eq!(settle(4, 3, 8), 0);
        assert_eq!(settle(10, 5, 8), 1);
        assert_eq!(settle(10, 0, 8), 0);
        // A zero-width text area (the gutter ate it) changes nothing.
        assert_eq!(settle(3, 1, 0), 3);
        assert_eq!(settle(3, 10, 0), 3);
    }

    #[test]
    fn typing_past_the_right_edge_scrolls_the_caret_into_view() {
        // 12 wide, a 4-wide gutter: 8 text cells. A caret at display column
        // 10 is past them, so the view scrolls to put it mid-width — left
        // column 6 — and the text paints from there.
        let mut display = Display::new(8);
        let mut terminal = paint(&view("abcdefghijklmnop", 0, 10), 12, 3, &mut display);
        assert_eq!(display.left_col(ViewId(1)), 6);
        assert_eq!(row_text(terminal.backend(), 0, 12), "  1 ghijklmn");
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(8, 0));

        // The caret moves within the scrolled window: nothing jumps.
        let mut terminal = paint(&view("abcdefghijklmnop", 0, 13), 12, 3, &mut display);
        assert_eq!(display.left_col(ViewId(1)), 6);
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(11, 0)
        );

        // `<home>`: column 0 is left of the scroll, so the view jumps back.
        let mut terminal = paint(&view("abcdefghijklmnop", 0, 0), 12, 3, &mut display);
        assert_eq!(display.left_col(ViewId(1)), 0);
        assert_eq!(row_text(terminal.backend(), 0, 12), "  1 abcdefgh");
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(4, 0));
    }

    #[test]
    fn a_caret_off_the_vertical_viewport_leaves_the_scroll_alone() {
        let mut display = Display::new(8);
        paint(&view("abcdefghijklmnop", 0, 12), 12, 3, &mut display);
        assert_eq!(display.left_col(ViewId(1)), 8);
        let mut scrolled_away = view("abcdefghijklmnop", 5, 0);
        scrolled_away.cursors[0].line = 0;
        let mut terminal = paint(&scrolled_away, 12, 3, &mut display);
        assert_eq!(display.left_col(ViewId(1)), 8);
        // Line 5 paints from the kept scroll; no caret is placed.
        assert_eq!(row_text(terminal.backend(), 0, 12), "  6 ijklmnop");
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(0, 0));
    }

    #[test]
    fn a_tab_cut_by_the_scroll_pads_its_tail() {
        // "ab\tcdefghijk": the tab fills columns 2..8. A caret on "c"
        // (display column 8) in 8 text cells scrolls to column 4 — inside
        // the tab — so the row opens with the tab's remaining four blanks.
        let mut display = Display::new(8);
        let mut terminal = paint(&view("ab\tcdefghijk", 0, 3), 12, 3, &mut display);
        assert_eq!(display.left_col(ViewId(1)), 4);
        assert_eq!(row_text(terminal.backend(), 0, 12), "  1     cdef");
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(8, 0));
    }

    #[test]
    fn a_wide_cluster_cut_by_the_scroll_pads_its_remainder() {
        // "日本語abcdefgh": 語 spans cells 4..6. A caret on "d" (cell 9)
        // scrolls to column 5, cutting 語 in half: one blank for its
        // second cell, then "abcdefg".
        let mut display = Display::new(8);
        let mut terminal = paint(&view("日本語abcdefgh", 0, 6), 12, 3, &mut display);
        assert_eq!(display.left_col(ViewId(1)), 5);
        assert_eq!(row_text(terminal.backend(), 0, 12), "  1  abcdefg");
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(8, 0));
    }

    #[test]
    fn tabs_and_scroll_compose() {
        // Tab width 4: "\tabcdefghijklmnop" puts "a" at column 4 and the
        // caret after "k" at column 15; 8 text cells scroll to 11, which is
        // "h".
        let mut display = Display::new(4);
        let mut terminal = paint(&view("\tabcdefghijklmnop", 0, 12), 12, 3, &mut display);
        assert_eq!(display.left_col(ViewId(1)), 11);
        assert_eq!(row_text(terminal.backend(), 0, 12), "  1 hijklmno");
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(8, 0));
    }

    #[test]
    fn the_panel_anchor_shifts_with_the_scroll() {
        // The caret at column 12 scrolls the 8-cell text area to column 8;
        // a panel anchored at column 10 opens at screen column 4 + 2.
        let view = multi_line_view(&["abcdefghijklmnop", "second"], 0, 0, 12);
        let panel = Panel {
            view: ViewId(1),
            serial: 0,
            anchor: PanelAnchor::Text { line: 0, col: 10 },
            rows: vec![PanelRow {
                spans: vec![StyledSpan {
                    text: "hi".to_owned(),
                    style: StyleId(0),
                }],
                hints: vec![],
            }],
            selected: None,
        };
        let mut display = Display::new(8);
        let mut terminal = Terminal::new(TestBackend::new(12, 4)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view,
                    &from_line(view.place.top_line),
                    |_| ProtoStyle::default(),
                    "",
                    Some(&panel),
                    &mut display,
                )
            })
            .unwrap();
        assert_eq!(display.left_col(ViewId(1)), 8);
        assert_eq!(&row_text(terminal.backend(), 1, 12)[6..8], "hi");
    }

    #[test]
    fn a_views_scroll_is_forgotten_when_it_leaves_the_layout() {
        let mut display = Display::new(8);
        let wide = "abcdefghijklmnopqrstuvwxyz";
        let two = client_with(
            vec![snapshot(ViewId(1), wide, 20), snapshot(ViewId(2), wide, 20)],
            Some(Layout {
                windows: vec![
                    window(1, ViewId(1), 0, 0, 12, 3),
                    window(2, ViewId(2), 0, 3, 12, 3),
                ],
                focused: ViewId(1),
            }),
        );
        let mut terminal = Terminal::new(TestBackend::new(12, 7)).unwrap();
        terminal
            .draw(|frame| draw(frame, &two, &mut display))
            .unwrap();
        assert_eq!(display.left_col(ViewId(1)), 16);
        assert_eq!(display.left_col(ViewId(2)), 16);

        let one = client_with(
            vec![snapshot(ViewId(1), wide, 20)],
            Some(Layout {
                windows: vec![window(1, ViewId(1), 0, 0, 12, 6)],
                focused: ViewId(1),
            }),
        );
        terminal
            .draw(|frame| draw(frame, &one, &mut display))
            .unwrap();
        assert_eq!(display.left_col(ViewId(1)), 16);
        assert_eq!(display.left_col(ViewId(2)), 0);
    }

    // ── Control characters ─────────────────────────────────────────────

    /// No cell holds a control character, so none reaches the terminal.
    fn assert_no_control_cells(backend: &TestBackend) {
        for cell in backend.buffer().content() {
            assert!(
                !cell.symbol().chars().any(char::is_control),
                "raw control in a cell: {:?}",
                cell.symbol()
            );
        }
    }

    #[test]
    fn control_characters_are_spelled_out_on_every_painted_surface() {
        let hostile = "\x1b]52;c;x\x07\u{9b}";
        let shown = "^[]52;c;x^G<9b>";
        let client = client_with(
            vec![
                snapshot(ViewId(1), hostile, 0),
                snapshot(ViewId(2), hostile, 0),
                ServerNotification::ViewInfo(ViewInfo {
                    view: ViewId(1),
                    path: Some(format!("/tmp/{hostile}")),
                    name: None,
                    hints: vec![],
                }),
                ServerNotification::MessageArea {
                    text: format!("{hostile}\r\t."),
                },
                ServerNotification::PanelUpdate(Panel {
                    view: ViewId(2),
                    serial: 0,
                    anchor: PanelAnchor::Text { line: 0, col: 0 },
                    rows: vec![PanelRow {
                        spans: vec![StyledSpan {
                            text: format!("{hostile}\r\n\n"),
                            style: StyleId(0),
                        }],
                        hints: vec![],
                    }],
                    selected: None,
                }),
            ],
            Some(Layout {
                windows: vec![
                    window(1, ViewId(1), 0, 0, 40, 3),
                    window(2, ViewId(2), 0, 3, 40, 3),
                ],
                focused: ViewId(1),
            }),
        );
        let mut terminal = Terminal::new(TestBackend::new(40, 7)).unwrap();
        terminal
            .draw(|frame| draw(frame, &client, &mut Display::new(8)))
            .unwrap();

        let backend = terminal.backend();
        assert_no_control_cells(backend);
        let row = |y| row_text(backend, y, 40).trim_end().to_owned();
        assert_eq!(row(0), format!("  1 {shown}"), "buffer text");
        assert_eq!(row(2), shown, "window label");
        assert_eq!(row(4), format!("~   {shown}"), "panel row");
        // The tab after `^M` reaches column 24.
        assert_eq!(row(6), format!("{shown}^M       ."), "message");
    }

    #[test]
    fn a_status_line_spells_out_controls_in_the_single_view_too() {
        let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view("x", 0, 0),
                    &from_line(0),
                    |_| ProtoStyle::default(),
                    "a\x1b[2Jb",
                    None,
                    &mut Display::new(8),
                )
            })
            .unwrap();
        assert_no_control_cells(terminal.backend());
        assert_eq!(row_text(terminal.backend(), 2, 20).trim_end(), "a^[[2Jb");
    }

    #[test]
    fn a_status_with_a_line_break_shows_the_rest_on_its_row() {
        let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view("text", 0, 0),
                    &from_line(0),
                    |_| ProtoStyle::default(),
                    "closed one\n  7 two",
                    None,
                    &mut Display::new(8),
                )
            })
            .unwrap();
        let backend = terminal.backend();
        assert_eq!(row_text(backend, 2, 20).trim_end(), "closed one   7 two");
    }

    #[test]
    fn the_caret_and_scroll_follow_a_spelled_control() {
        // "ab\x1bcdefgh": ESC paints as `^[` over columns 2..4, so "c" is at
        // column 4.
        let mut terminal = paint(&view("ab\x1bc", 0, 3), 20, 3, &mut Display::new(8));
        assert_eq!(row_text(terminal.backend(), 0, 20).trim_end(), "  1 ab^[c");
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(8, 0));

        // Scrolled to column 3, inside the spelling: one blank for its second
        // cell, then the text.
        let mut display = Display::new(8);
        display.left_cols.insert(ViewId(1), 3);
        let terminal = paint(&view("ab\x1bcdefgh", 0, 3), 12, 3, &mut display);
        assert_eq!(display.left_col(ViewId(1)), 3);
        assert_eq!(row_text(terminal.backend(), 0, 12), "  1  cdefgh ");
    }

    #[test]
    fn visible_spans_stop_at_the_right_edge() {
        let line: Vec<StyledSpan> = (0..100)
            .map(|i| StyledSpan {
                text: "abcdefghij".to_owned(),
                style: StyleId(i),
            })
            .collect();
        assert_eq!(
            visible_spans(&line, Row::whole(&concat(&line)), 8, 4, 8),
            vec![
                ("efghij".to_owned(), StyleId(0)),
                ("ab".to_owned(), StyleId(1)),
            ]
        );
        assert!(visible_spans(&line, Row::whole(&concat(&line)), 8, 0, 0).is_empty());
        // A wide cluster straddling the edge is kept for `Paragraph` to cut.
        let wide = [StyledSpan {
            text: "a日本".to_owned(),
            style: StyleId(0),
        }];
        assert_eq!(
            visible_spans(&wide, Row::whole(&concat(&wide)), 8, 0, 2),
            vec![("a日".to_owned(), StyleId(0))]
        );
    }

    #[test]
    fn boundary_from_agrees_with_segmenting_the_whole_text() {
        let text = "a e\u{301}\u{323} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} \
                    \u{1F1FA}\u{1F1F8}\u{1F1EF}\u{1F1F5}\u{1F1FA} \u{915}\u{94D}\u{937} \
                    \u{1100}\u{1161}\u{11A8} \r\n \u{600}1 \u{1b}\u{301}";
        let mut ends: Vec<usize> = text.grapheme_indices(true).map(|(byte, _)| byte).collect();
        ends.push(text.len());
        for at in (0..=text.len()).filter(|&at| text.is_char_boundary(at)) {
            let expected = ends.iter().copied().find(|&end| end >= at);
            assert_eq!(Some(boundary_from(text, at)), expected, "at byte {at}");
        }
    }

    #[test]
    fn a_wrapped_row_is_the_part_of_its_line_between_two_breaks() {
        let spans = |texts: &[&str]| -> Vec<StyledSpan> {
            (0..)
                .zip(texts)
                .map(|(style, text)| StyledSpan {
                    text: (*text).to_owned(),
                    style: StyleId(style),
                })
                .collect()
        };
        let rows = |line: &[StyledSpan], width| -> Vec<Vec<(String, StyleId)>> {
            let text = concat(line);
            let starts = width::row_starts(&text, width, 8);
            (0..starts.len())
                .map(|row| visible_spans(line, Row::nth(&text, &starts, row), 8, 0, width))
                .collect()
        };
        let painted = |text: &str, style| (text.to_owned(), StyleId(style));

        // A span that crosses a break is painted on both rows, and one that
        // ends at it on the first alone.
        let line = spans(&["ab ", "cd", "ef gh"]);
        assert_eq!(
            rows(&line, 5),
            [
                vec![painted("ab ", 0)],
                vec![painted("cd", 1), painted("ef ", 2)],
                vec![painted("gh", 2)],
            ]
        );
        // The blank a row breaks at has no cell in a row that is full.
        let line = spans(&["abc ", "d"]);
        assert_eq!(
            rows(&line, 3),
            [vec![painted("abc", 0)], vec![painted("d", 1)]]
        );
        // The tab's stop is counted from the start of the line: it is at column
        // 8, five cells from the start of the second row.
        let line = spans(&["ab cd\tx"]);
        assert_eq!(
            rows(&line, 4),
            [
                vec![painted("ab ", 0)],
                vec![painted("cd   ", 0)],
                vec![painted("x", 0)],
            ]
        );
    }

    #[test]
    fn a_wrapped_line_is_broken_again_when_anything_about_it_changes() {
        let spans = |text: &str, style| {
            vec![StyledSpan {
                text: text.to_owned(),
                style: StyleId(style),
            }]
        };
        let mut display = Display::new(8);
        let rows = |display: &Display, width, spans: &[StyledSpan]| {
            display.row_starts(ViewId(1), width, 0, spans)
        };
        let first = rows(&display, 4, &spans("abc def", 0));
        assert_eq!(first.len(), 2);
        let again = rows(&display, 4, &spans("abc def", 0));
        assert!(Rc::ptr_eq(&first, &again), "kept");

        assert_eq!(rows(&display, 4, &spans("abc defg hi", 0)).len(), 3);
        assert_eq!(rows(&display, 4, &spans("abc def", 0)).len(), 2);
        assert_eq!(rows(&display, 2, &spans("abc def", 0)).len(), 4);
        assert_eq!(rows(&display, 9, &spans("abc def", 0)).len(), 1);
        let bold = rows(&display, 4, &spans("abc def", 1));
        assert_eq!((&bold, Rc::ptr_eq(&first, &bold)), (&first, false));
        assert_eq!(rows(&display, 9, &spans("\tabc", 0)).len(), 2);
        assert_eq!(rows(&Display::new(2), 9, &spans("\tabc", 0)).len(), 1);

        // What a frame does not ask for is gone after it.
        display.retain(&[ViewId(1)]);
        rows(&display, 4, &spans("abc def", 1));
        display.retain(&[ViewId(1)]);
        let kept: Vec<_> = display.broken.borrow().keys().copied().collect();
        assert_eq!(kept, [(ViewId(1), 4, 0)]);
        display.retain(&[ViewId(1)]);
        assert!(display.broken.borrow().is_empty());
    }

    // ── Small terminals ────────────────────────────────────────────────

    #[test]
    fn a_one_row_text_area_has_no_room_for_a_panel() {
        // The anchor's row is the only one: a panel below it would land on the
        // status row, and past the frame in a window without one.
        let panel = Panel {
            view: ViewId(1),
            serial: 0,
            anchor: PanelAnchor::Text { line: 0, col: 0 },
            rows: vec![PanelRow {
                spans: vec![StyledSpan {
                    text: "completion".to_owned(),
                    style: StyleId(0),
                }],
                hints: vec![],
            }],
            selected: None,
        };
        let mut terminal = Terminal::new(TestBackend::new(20, 2)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view("abc", 0, 0),
                    &from_line(0),
                    |_| ProtoStyle::default(),
                    "ok",
                    Some(&panel),
                    &mut Display::new(8),
                )
            })
            .unwrap();
        assert_eq!(row_text(terminal.backend(), 0, 20).trim_end(), "  1 abc");
        assert_eq!(row_text(terminal.backend(), 1, 20).trim_end(), "ok");
    }

    #[test]
    fn no_terminal_size_panics_with_a_panel_a_split_and_a_message() {
        let row = |text: &str| PanelRow {
            spans: vec![StyledSpan {
                text: text.to_owned(),
                style: StyleId(0),
            }],
            hints: vec![],
        };
        let anchors = [
            PanelAnchor::Text { line: 0, col: 2 },
            PanelAnchor::Text { line: 2, col: 0 },
            PanelAnchor::EchoArea,
        ];
        // A server gone before its first render leaves only a status line.
        let no_view = client_with(
            vec![
                ServerNotification::MessageArea {
                    text: "saved".to_owned(),
                },
                ServerNotification::Shutdown,
            ],
            None,
        );
        for anchor in anchors {
            for width in 0..=6u16 {
                for height in 0..=6u16 {
                    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                    terminal
                        .draw(|frame| draw(frame, &no_view, &mut Display::new(8)))
                        .unwrap();
                    let rows = u32::from(height.saturating_sub(1));
                    let top = rows.div_ceil(2);
                    let layouts = [
                        None,
                        Some(Layout {
                            windows: vec![
                                window(1, ViewId(1), 0, 0, width.into(), top),
                                window(2, ViewId(2), 0, top, width.into(), rows - top),
                            ],
                            focused: ViewId(1),
                        }),
                        // The server's last answer, for a larger terminal.
                        Some(Layout {
                            windows: vec![window(1, ViewId(1), 0, 0, 80, 23)],
                            focused: ViewId(1),
                        }),
                    ];
                    for layout in layouts {
                        let client = client_with(
                            vec![
                                snapshot_lines(ViewId(1), &["one", "two", "three"], 1),
                                snapshot(ViewId(2), "other", 0),
                                ServerNotification::MessageArea {
                                    text: "saved".to_owned(),
                                },
                                ServerNotification::PanelUpdate(Panel {
                                    view: ViewId(1),
                                    serial: 0,
                                    anchor,
                                    rows: vec![row("hello"), row("help"), row("held")],
                                    selected: Some(0),
                                }),
                            ],
                            layout,
                        );
                        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                        terminal
                            .draw(|frame| draw(frame, &client, &mut Display::new(8)))
                            .unwrap();
                    }
                }
            }
        }
    }

    // ── Layout-driven multi-window painting (G3-6) ─────────────────────

    /// Connects a `Client` over an in-process transport whose fake server
    /// sends `snapshots` (each populating a cached `ViewState`) and then, if
    /// given, a `LayoutUpdate` — enough cached state to exercise `draw`'s
    /// layout path without a real server.
    fn client_with(snapshots: Vec<ServerNotification>, layout: Option<Layout>) -> Client {
        let (client_t, server_t) = in_process();
        let fake_server = thread::spawn(move || {
            let FromClient::Request {
                id,
                request: ClientRequest::Hello { .. },
            } = server_t.recv().unwrap()
            else {
                unreachable!("expected Hello");
            };
            server_t
                .send(FromServer::Response {
                    id,
                    result: Ok(ServerResponse::Hello(HelloResult {
                        server_name: "test".to_owned(),
                        version: PROTOCOL_VERSION,
                    })),
                })
                .unwrap();
            for snapshot in snapshots {
                server_t.send(FromServer::Notification(snapshot)).unwrap();
            }
            if let Some(layout) = layout {
                server_t
                    .send(FromServer::Notification(ServerNotification::LayoutUpdate(
                        layout,
                    )))
                    .unwrap();
            }
        });

        // `connect` blocks only for the first ViewSnapshot; joining the fake
        // server (whose unbounded sends never block) first guarantees every
        // later message it queued — remaining snapshots, the layout — is
        // already sitting in the channel for `drain` to pick up.
        let mut client = Client::connect(client_t, "test").unwrap();
        fake_server.join().unwrap();
        // The fake server drops its sender right after this script, so
        // draining to empty always surfaces `Disconnected` here once
        // everything scripted has been applied — expected in this harness,
        // unlike a real server hanging up mid-conversation.
        let _ = client.drain();
        client
    }

    fn snapshot(view: ViewId, text: &str, cursor_col: u64) -> ServerNotification {
        snapshot_lines(view, &[text], cursor_col)
    }

    fn snapshot_lines(view: ViewId, texts: &[&str], cursor_col: u64) -> ServerNotification {
        ServerNotification::ViewSnapshot(ViewSnapshot {
            view,
            version: 1,
            place: Place {
                lines: texts.len() as u64,
                ..Place::default()
            },
            lines: texts
                .iter()
                .enumerate()
                .map(|(i, text)| LineUpdate {
                    line: i as u64,
                    spans: vec![StyledSpan {
                        text: (*text).to_owned(),
                        style: StyleId(0),
                    }],
                    hints: vec![],
                })
                .collect(),
            cursors: vec![CursorMarker {
                line: 0,
                column: cursor_col,
                primary: true,
            }],
        })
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

    #[test]
    fn layout_paints_each_window_with_its_own_status_row_and_focus() {
        let layout = Layout {
            windows: vec![
                window(1, ViewId(1), 0, 0, 80, 12),
                window(2, ViewId(2), 0, 12, 80, 12),
            ],
            focused: ViewId(2),
        };
        let client = client_with(
            vec![
                snapshot(ViewId(1), "top window", 0),
                snapshot(ViewId(2), "bottom window", 3),
                ServerNotification::ViewInfo(ViewInfo {
                    view: ViewId(1),
                    path: Some("/tmp/top.txt".to_owned()),
                    name: None,
                    hints: vec![],
                }),
            ],
            Some(layout),
        );

        // 24 layout rows (12 + 12) plus one more for the global message/status
        // line, which the layout area itself excludes (G3-6).
        let mut terminal = Terminal::new(TestBackend::new(80, 25)).unwrap();
        terminal
            .draw(|frame| draw(frame, &client, &mut Display::new(8)))
            .unwrap();

        // Each window's single present line gets a 4-wide gutter ("  1 ").
        // The top window's label is its path's basename (G5-3); the bottom
        // window never got a `ViewInfo`, so it falls back to `[scratch]`.
        let backend = terminal.backend();
        assert_eq!(row_text(backend, 0, 80).trim_end(), "  1 top window");
        assert_eq!(row_text(backend, 11, 80).trim_end(), "top.txt");
        assert_eq!(row_text(backend, 12, 80).trim_end(), "  1 bottom window");
        assert_eq!(row_text(backend, 23, 80).trim_end(), "[scratch]");

        // Only the focused (second) window's status row is reversed.
        let buffer = backend.buffer();
        assert!(!buffer[(0, 11)].modifier.contains(Modifier::REVERSED));
        assert!(buffer[(0, 23)].modifier.contains(Modifier::REVERSED));

        // The hardware cursor lands in the second window's text area: its
        // first text row (y=12) at column 3, offset by that window's own
        // 4-wide gutter.
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(7, 12)
        );
    }

    #[test]
    fn single_window_layout_paints_text_over_the_full_rect_without_a_status_row() {
        // Every connection gets a one-window LayoutUpdate at Hello, and the
        // server stamps a never-split connection's viewport at the full
        // drawable height — a per-window status row here would swallow the
        // last text line the server renders (vim's `laststatus=1`).
        let layout = Layout {
            windows: vec![window(1, ViewId(1), 0, 0, 20, 5)],
            focused: ViewId(1),
        };
        let client = client_with(
            vec![snapshot_lines(
                ViewId(1),
                &["one", "two", "three", "four", "five"],
                2,
            )],
            Some(layout),
        );

        // 5 window rows plus the global message/status row.
        let mut terminal = Terminal::new(TestBackend::new(20, 6)).unwrap();
        terminal
            .draw(|frame| draw(frame, &client, &mut Display::new(8)))
            .unwrap();

        // Text occupies every row of the rect, including the last, which a
        // split layout would have spent on the window status row. All 5
        // lines are present, so every row gets a 4-wide numbered gutter.
        let backend = terminal.backend();
        for (y, expected) in ["  1 one", "  2 two", "  3 three", "  4 four", "  5 five"]
            .iter()
            .enumerate()
        {
            assert_eq!(row_text(backend, y as u16, 20).trim_end(), *expected);
        }

        // No window status row anywhere in the window area: no label, no
        // reversed video.
        let buffer = backend.buffer();
        for y in 0..5 {
            assert!(!row_text(backend, y, 20).contains("[view"));
            assert!(!buffer[(0, y)].modifier.contains(Modifier::REVERSED));
        }

        // Caret at (line 0, col 2) offset by the 4-wide gutter.
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(6, 0));
    }

    #[test]
    fn draw_falls_back_to_the_single_view_when_no_layout_is_cached() {
        // Pre-handshake, before any `LayoutUpdate` (G3-6): `draw` must still
        // paint the one cached view across the whole frame, unchanged from
        // before splits existed.
        let client = client_with(vec![snapshot(ViewId(1), "solo", 2)], None);

        let mut terminal = Terminal::new(TestBackend::new(12, 3)).unwrap();
        terminal
            .draw(|frame| draw(frame, &client, &mut Display::new(8)))
            .unwrap();

        // Gutter width 4 (only line 0 present); caret at col 2 offsets by it.
        assert_eq!(row_text(terminal.backend(), 0, 12).trim_end(), "  1 solo");
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(6, 0));
    }

    #[test]
    fn a_window_rect_exceeding_the_frame_clamps_instead_of_panicking() {
        // A resize racing an in-flight `LayoutUpdate` (G3-3) can hand the TUI
        // a rect the server computed against a larger size than the frame it
        // is actually painting now. `clamp_to_frame` must keep this from
        // panicking ratatui's buffer indexing.
        let layout = Layout {
            windows: vec![
                window(1, ViewId(1), 0, 0, 200, 100),
                window(2, ViewId(2), 0, 100, 200, 100),
            ],
            focused: ViewId(1),
        };
        let client = client_with(
            vec![
                snapshot(ViewId(1), "clamped", 0),
                snapshot(ViewId(2), "below", 0),
            ],
            Some(layout),
        );

        let mut terminal = Terminal::new(TestBackend::new(20, 6)).unwrap();
        // Must not panic, even though the first rect overflows the frame and
        // the second lies entirely outside it.
        terminal
            .draw(|frame| draw(frame, &client, &mut Display::new(8)))
            .unwrap();

        assert_eq!(
            row_text(terminal.backend(), 0, 20).trim_end(),
            "  1 clamped"
        );
    }

    // ── Window status labels (G5-3) ─────────────────────────────────────

    #[test]
    fn a_window_of_a_split_is_labeled_by_its_name() {
        let named = |view, name: &str| {
            ServerNotification::ViewInfo(ViewInfo {
                view,
                path: Some("/tmp/a.txt".to_owned()),
                name: Some(name.to_owned()),
                hints: vec![],
            })
        };
        let client = client_with(
            vec![
                snapshot(ViewId(1), "one", 0),
                snapshot(ViewId(2), "two", 0),
                named(ViewId(1), "log: src/lib.rs"),
                named(ViewId(2), "a\nb\u{1b}"),
            ],
            Some(Layout {
                windows: vec![
                    window(1, ViewId(1), 0, 0, 20, 3),
                    window(2, ViewId(2), 0, 3, 20, 3),
                ],
                focused: ViewId(1),
            }),
        );
        let mut terminal = Terminal::new(TestBackend::new(20, 7)).unwrap();
        terminal
            .draw(|frame| draw(frame, &client, &mut Display::new(8)))
            .unwrap();
        let row = |y| row_text(terminal.backend(), y, 20).trim_end().to_owned();
        assert_eq!(row(2), "log: src/lib.rs");
        assert_eq!(row(5), "a b^[");
    }

    // ── Line-number gutter and past-EOF markers (G4-3) ─────────────────

    #[test]
    fn numbered_gutter_prefixes_present_lines_and_is_dim() {
        let view = multi_line_view(&["one", "two", "three"], 0, 0, 0);
        // Area height 4 → text_area height 3, one row per buffer line.
        let mut terminal = Terminal::new(TestBackend::new(20, 4)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view,
                    &from_line(view.place.top_line),
                    |_| ProtoStyle::default(),
                    "",
                    None,
                    &mut Display::new(8),
                )
            })
            .unwrap();

        let backend = terminal.backend();
        assert_eq!(row_text(backend, 0, 20).trim_end(), "  1 one");
        assert_eq!(row_text(backend, 1, 20).trim_end(), "  2 two");
        assert_eq!(row_text(backend, 2, 20).trim_end(), "  3 three");

        // The gutter cells paint dim (DarkGray), distinct from the default
        // (unstyled) text cells.
        let buffer = backend.buffer();
        assert_eq!(buffer[(0, 0)].fg, Color::DarkGray);
        assert_eq!(buffer[(3, 0)].fg, Color::DarkGray);
        assert_eq!(buffer[(4, 0)].fg, Color::Reset);
    }

    #[test]
    fn rows_past_eof_paint_tilde_and_nothing_else() {
        // A single-line buffer in a 3-text-row area: row 0 is present, rows
        // 1 and 2 are past EOF — an absent row within the rendered viewport
        // can only mean past-EOF (the server snapshots every existing line,
        // including empty ones).
        let view = multi_line_view(&["only"], 0, 0, 0);
        let mut terminal = Terminal::new(TestBackend::new(20, 4)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view,
                    &from_line(view.place.top_line),
                    |_| ProtoStyle::default(),
                    "",
                    None,
                    &mut Display::new(8),
                )
            })
            .unwrap();

        let backend = terminal.backend();
        assert_eq!(row_text(backend, 0, 20).trim_end(), "  1 only");
        assert_eq!(row_text(backend, 1, 20).trim_end(), "~");
        assert_eq!(row_text(backend, 2, 20).trim_end(), "~");
    }

    #[test]
    fn a_style_edge_inside_a_cluster_paints_one_symbol_where_the_caret_math_says() {
        // "👍" | "🏻" | "x": the first span ends between an emoji and its skin
        // tone. Painted per span the modifier would be a second two-cell
        // symbol and "x" would sit at cell 8; aligned, the cluster is one
        // symbol and "x" follows it at cell 6 — where a caret at column 2
        // (before "x") is placed.
        let mut lines = BTreeMap::new();
        lines.insert(
            0,
            vec![
                StyledSpan {
                    text: "\u{1F44D}".to_owned(),
                    style: StyleId(0),
                },
                StyledSpan {
                    text: "\u{1F3FB}".to_owned(),
                    style: StyleId(1),
                },
                StyledSpan {
                    text: "x".to_owned(),
                    style: StyleId(0),
                },
            ],
        );
        let view = ViewState {
            lines,
            cursors: vec![CursorMarker {
                line: 0,
                column: 2,
                primary: true,
            }],
            ..Default::default()
        };
        let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view,
                    &from_line(view.place.top_line),
                    |_| ProtoStyle::default(),
                    "",
                    None,
                    &mut Display::new(8),
                )
            })
            .unwrap();
        // Gutter width 4, the cluster at cells 4..6, then "x".
        assert_eq!(
            terminal.backend().buffer()[(4, 0)].symbol(),
            "\u{1F44D}\u{1F3FB}"
        );
        assert_eq!(terminal.backend().buffer()[(6, 0)].symbol(), "x");
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(6, 0));
    }

    #[test]
    fn wide_grapheme_cursor_lands_on_the_doubled_display_column() {
        // "日本" — each char is 2 cells wide. Cursor at char-column 1 (after
        // the first char) must land at display column 2, not 1.
        let view = multi_line_view(&["日本"], 0, 0, 1);
        let mut terminal = Terminal::new(TestBackend::new(20, 3)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view,
                    &from_line(view.place.top_line),
                    |_| ProtoStyle::default(),
                    "",
                    None,
                    &mut Display::new(8),
                )
            })
            .unwrap();

        // Gutter width 4 (only line 0 present) + display column 2.
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(6, 0));
    }

    #[test]
    fn panel_paints_below_its_anchor_and_pads_to_width() {
        let view = multi_line_view(&["hello help he", "second", "third"], 0, 0, 13);
        let panel = Panel {
            view: iota_protocol::ViewId(0),
            serial: 0,
            anchor: PanelAnchor::Text { line: 0, col: 11 },
            rows: vec![
                PanelRow {
                    spans: vec![iota_protocol::StyledSpan {
                        text: "hello".to_owned(),
                        style: StyleId(0),
                    }],
                    hints: vec![],
                },
                PanelRow {
                    spans: vec![iota_protocol::StyledSpan {
                        text: "help".to_owned(),
                        style: StyleId(0),
                    }],
                    hints: vec![],
                },
            ],
            selected: None,
        };
        let mut terminal = Terminal::new(TestBackend::new(30, 6)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view,
                    &from_line(view.place.top_line),
                    |_| ProtoStyle::default(),
                    "",
                    Some(&panel),
                    &mut Display::new(8),
                )
            })
            .unwrap();

        // Anchor col 11 + gutter 4 = screen column 15; the panel opens on
        // the rows below the anchor line, over the buffer text, padded to
        // its widest row.
        assert_eq!(&row_text(terminal.backend(), 1, 30)[15..20], "hello");
        assert_eq!(&row_text(terminal.backend(), 2, 30)[15..20], "help ");
    }

    #[test]
    fn a_filled_panel_row_is_covered_to_its_width_beneath_its_spans() {
        let span = |text: &str, style| StyledSpan {
            text: text.to_owned(),
            style: StyleId(style),
        };
        let row = |spans, hints| PanelRow { spans, hints };
        let fill = |style| vec![LineHint::Fill(StyleId(style))];
        let panel = Panel {
            view: ViewId(1),
            serial: 0,
            anchor: PanelAnchor::Text { line: 0, col: 0 },
            rows: vec![
                row(vec![span("ab", 0), span("cd", 1)], fill(2)),
                // A style with no background fills nothing.
                row(vec![span("abcd", 1)], fill(0)),
                row(vec![], fill(2)),
                row(vec![span("widest", 0)], vec![]),
            ],
            selected: None,
        };
        let bg = |r| Color::Rgb(r, 0, 0);
        let mut terminal = Terminal::new(TestBackend::new(20, 6)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view("", 0, 0),
                    &from_line(0),
                    |id| ProtoStyle {
                        bg: (id.0 != 0).then_some(Rgb {
                            r: id.0 as u8,
                            g: 0,
                            b: 0,
                        }),
                        ..ProtoStyle::default()
                    },
                    "",
                    Some(&panel),
                    &mut Display::new(8),
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y| -> Vec<Color> { (3..11).map(|x| buffer[(x, y)].bg).collect() };
        let (none, one, two) = (Color::Reset, bg(1), bg(2));
        assert_eq!(row(1), [none, two, two, one, one, two, two, none]);
        assert_eq!(row(2), [none, one, one, one, one, one, one, none]);
        assert_eq!(row(3), [none, two, two, two, two, two, two, none]);
        assert_eq!(row(4), [none; 8]);
    }

    #[test]
    fn dim_and_reverse_are_the_terminals_attributes() {
        let attrs = |attrs| {
            to_ratatui(ProtoStyle {
                attrs,
                ..ProtoStyle::default()
            })
        };
        assert_eq!(attrs(0), Style::default());
        assert_eq!(
            attrs(ProtoStyle::DIM),
            Style::default().add_modifier(Modifier::DIM)
        );
        // The background it swaps in is its own, not one it stands on.
        let reversed = Style::default()
            .bg(Color::Reset)
            .add_modifier(Modifier::REVERSED);
        assert_eq!(attrs(ProtoStyle::REVERSE), reversed);
        assert_eq!(
            attrs(ProtoStyle::DIM | ProtoStyle::REVERSE),
            reversed.add_modifier(Modifier::DIM)
        );
    }

    /// The styles of [`a_reversed_fill_swaps_the_colors_of_what_stands_on_it`]:
    /// a background, a foreground, both reversed, and a foreground reversed.
    fn reversing(id: StyleId) -> ProtoStyle {
        let rgb = |r| Some(Rgb { r, g: 0, b: 0 });
        let (fg, bg, attrs) = match id.0 {
            1 => (None, rgb(1), 0),
            2 => (rgb(2), None, 0),
            3 => (None, None, ProtoStyle::REVERSE),
            4 => (rgb(4), None, ProtoStyle::REVERSE),
            _ => (None, None, 0),
        };
        ProtoStyle {
            fg,
            bg,
            attrs,
            ..ProtoStyle::default()
        }
    }

    #[test]
    fn a_reversed_fill_swaps_the_colors_of_what_stands_on_it() {
        let span = |text: &str, style| StyledSpan {
            text: text.to_owned(),
            style: StyleId(style),
        };
        let spans = vec![
            span("a", 0),
            span("b", 1),
            span("c", 2),
            span("d", 3),
            span("e", 4),
        ];
        let hints = vec![LineHint::Fill(StyleId(3))];
        let mut view = view("", 0, 0);
        view.hints = vec![ViewHint::CellGrid];
        view.lines.insert(0, spans.clone());
        view.line_hints.insert(0, hints.clone());
        let panel = Panel {
            view: ViewId(1),
            serial: 0,
            anchor: PanelAnchor::Text { line: 0, col: 0 },
            rows: vec![PanelRow { spans, hints }],
            selected: None,
        };
        let mut terminal = Terminal::new(TestBackend::new(7, 4)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view,
                    &from_line(0),
                    reversing,
                    "",
                    Some(&panel),
                    &mut Display::new(8),
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer();
        // The colors on screen: the text's, then what is behind it.
        let shown = |x, y| {
            let cell = &buffer[(x, y)];
            if cell.modifier.contains(Modifier::REVERSED) {
                (cell.bg, cell.fg, true)
            } else {
                (cell.fg, cell.bg, false)
            }
        };
        let red = |r| Color::Rgb(r, 0, 0);
        // A default color that is swapped is the other default, which only the
        // terminal knows.
        let swapped = (Color::Reset, Color::Reset, true);
        for y in [0, 1] {
            let row: Vec<_> = (0..5).map(|x| shown(x, y)).collect();
            assert_eq!(
                row,
                [
                    swapped,
                    (Color::Reset, red(1), false),
                    (red(2), Color::Reset, true),
                    swapped,
                    (Color::Reset, red(4), true),
                ],
                "row {y}"
            );
        }
        let rest: Vec<_> = (5..7).map(|x| shown(x, 0)).collect();
        assert_eq!(rest, [swapped; 2], "to the window's edge");
        assert_eq!(shown(5, 1), (Color::Reset, Color::Reset, false));
    }

    #[test]
    fn panel_flips_above_when_below_does_not_fit() {
        let view = multi_line_view(&["a", "b", "c he"], 0, 2, 4);
        let panel = Panel {
            view: iota_protocol::ViewId(0),
            serial: 0,
            anchor: PanelAnchor::Text { line: 2, col: 2 },
            rows: vec![
                PanelRow {
                    spans: vec![iota_protocol::StyledSpan {
                        text: "x1".to_owned(),
                        style: StyleId(0),
                    }],
                    hints: vec![],
                },
                PanelRow {
                    spans: vec![iota_protocol::StyledSpan {
                        text: "x2".to_owned(),
                        style: StyleId(0),
                    }],
                    hints: vec![],
                },
            ],
            selected: None,
        };
        // 4 rows total: 3 text + status. The anchor sits on the last text
        // row, so the two panel rows flip above it.
        let mut terminal = Terminal::new(TestBackend::new(20, 4)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view,
                    &from_line(view.place.top_line),
                    |_| ProtoStyle::default(),
                    "",
                    Some(&panel),
                    &mut Display::new(8),
                )
            })
            .unwrap();

        // Anchor col 2 + gutter 4 = column 6; rows 0 and 1 carry the panel.
        assert_eq!(&row_text(terminal.backend(), 0, 20)[6..8], "x1");
        assert_eq!(&row_text(terminal.backend(), 1, 20)[6..8], "x2");
        // The anchor row itself is untouched.
        assert_eq!(row_text(terminal.backend(), 2, 20).trim_end(), "  3 c he");
    }

    #[test]
    fn narrow_window_drops_the_gutter() {
        // Gutter width would be 4; an area only 4 cells wide leaves no room
        // for the gutter plus at least one text cell, so the gutter is
        // dropped entirely rather than squeezed to nothing (G4-3).
        let view = multi_line_view(&["abcdef"], 0, 0, 0);
        let mut terminal = Terminal::new(TestBackend::new(4, 3)).unwrap();
        terminal
            .draw(|frame| {
                draw_view(
                    frame,
                    frame.area(),
                    ViewId(1),
                    &view,
                    &from_line(view.place.top_line),
                    |_| ProtoStyle::default(),
                    "",
                    None,
                    &mut Display::new(8),
                )
            })
            .unwrap();

        // No gutter: the text paints from the area's left edge, as before
        // G4-3, clipped to the 4-cell-wide area.
        assert_eq!(row_text(terminal.backend(), 0, 4).trim_end(), "abcd");
    }
}
