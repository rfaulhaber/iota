//! Paint the client's cached state with ratatui: either a single full-frame
//! view (pre-handshake, before any `Layout` has been cached) or, once a
//! `Layout` has arrived, every window it names into its own rect, each with
//! its own status row when the layout is a real split (G3-6). Pure over its
//! inputs so a `TestBackend` can assert the result.

use iota_client::{Client, ViewState};
use iota_protocol::{Layout, Panel, PanelAnchor, Rgb, Style as ProtoStyle, StyleId, Window};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use unicode_segmentation::UnicodeSegmentation;

use crate::width;

/// Draw the client's current state. The status line shows `message` when set
/// (errors), else `status` (mode indicator / `:` command line / command result).
///
/// Once the server has announced a `Layout` (G3-3), it is authoritative:
/// every window it names gets painted, not just the focused one. Before the
/// first `LayoutUpdate` arrives — or in the degenerate case of a layout with
/// no windows — this falls back to the single full-frame view, unchanged
/// from before splits existed.
pub fn draw(frame: &mut Frame, client: &Client) {
    let area = frame.area();
    let status = if client.message().is_empty() {
        client.status()
    } else {
        client.message()
    };
    match client.layout().filter(|layout| !layout.windows.is_empty()) {
        Some(layout) => draw_layout(frame, area, client, layout, status),
        None => match client.primary_view() {
            Some((id, view)) => draw_view(
                frame,
                area,
                view,
                |id| client.style(id),
                status,
                client.panel(id),
            ),
            None => {
                let status_area = Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1);
                frame.render_widget(Paragraph::new(status), status_area);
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
/// it stamps a never-split connection's `viewport_height` at the full
/// drawable height and only subtracts the status row for real splits, and
/// every connection gets a one-window `LayoutUpdate` at Hello — a solo status
/// row would hide the last text line the server renders.
fn draw_layout(frame: &mut Frame, area: Rect, client: &Client, layout: &Layout, status: &str) {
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
        let cursor = draw_window(
            frame,
            rect,
            view,
            |id| client.style(id),
            focused,
            split,
            client.panel(window.view),
        );
        if focused {
            focused_cursor = cursor;
        }
    }

    let status_area = Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1);
    frame.render_widget(Paragraph::new(status.to_owned()), status_area);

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
    view: &ViewState,
    style_of: impl Fn(StyleId) -> ProtoStyle,
    focused: bool,
    split: bool,
    panel: Option<&Panel>,
) -> Option<Position> {
    let text_height = if split {
        rect.height.saturating_sub(1)
    } else {
        rect.height
    };
    let text_area = Rect::new(rect.x, rect.y, rect.width, text_height);

    render_text(frame, text_area, view, &style_of);
    if let Some(panel) = panel {
        draw_panel(frame, text_area, view, panel, &style_of);
    }

    if split {
        let status_area = Rect::new(rect.x, rect.y + text_height, rect.width, 1);
        let mut status_style = Style::default();
        if focused {
            status_style = status_style.add_modifier(Modifier::REVERSED);
        }
        frame.render_widget(
            Paragraph::new(window_status_label(view.path.as_deref())).style(status_style),
            status_area,
        );
    }

    cursor_position(view, text_area)
}

/// The label painted on a window's status row (G3-6): the buffer's basename —
/// its final `/`-separated path component (G5-3) — or `[scratch]` when the
/// view has no path. `path` is the view's cached [`ViewState::path`], a read
/// model over `ServerNotification::ViewInfo`; how to display buffer identity
/// is client policy (a GUI could show the full path in a title bar instead).
fn window_status_label(path: Option<&str>) -> String {
    let basename = path
        .and_then(|p| p.rsplit('/').next())
        .filter(|name| !name.is_empty());
    basename.unwrap_or("[scratch]").to_owned()
}

/// Render `view` into `area`: text in all rows but the last, `status` on the
/// last, and the primary caret. `style_of` resolves a span's palette id.
pub fn draw_view(
    frame: &mut Frame,
    area: Rect,
    view: &ViewState,
    style_of: impl Fn(StyleId) -> ProtoStyle,
    status: &str,
    panel: Option<&Panel>,
) {
    let text_height = area.height.saturating_sub(1);
    let text_area = Rect::new(area.x, area.y, area.width, text_height);
    let status_area = Rect::new(area.x, area.y + text_height, area.width, 1);

    render_text(frame, text_area, view, &style_of);
    if let Some(panel) = panel {
        draw_panel(frame, text_area, view, panel, &style_of);
    }
    frame.render_widget(Paragraph::new(status.to_owned()), status_area);

    if let Some(position) = cursor_position(view, text_area) {
        frame.set_cursor_position(position);
    }
}

/// Paint `view`'s buffer text into `text_area`, one row per screen line
/// starting at `view.top_line`, behind a line-number gutter (G4-3). A row
/// whose line is present in the cache gets its 1-based number, right-aligned
/// and dimmed, plus one trailing pad column; a row absent from the cache is
/// past the buffer's end — the server's snapshot sends a `LineUpdate` for
/// every existing line in the viewport, including empty ones, so within the
/// rendered viewport an absent row can only mean past-EOF — and gets a dim
/// `~` at the gutter's left edge instead, with no text after it. A window too
/// narrow for the gutter plus one text cell drops the gutter entirely rather
/// than squeezing text into nothing. Shared by the single-view fallback
/// (`draw_view`) and per-window painting (`draw_window`, G3-6) so both stay
/// pixel-identical over the same inputs.
fn render_text(
    frame: &mut Frame,
    text_area: Rect,
    view: &ViewState,
    style_of: impl Fn(StyleId) -> ProtoStyle,
) {
    let full_gutter = gutter_width(view, text_area.height);
    let gutter = if text_area.width > full_gutter {
        full_gutter
    } else {
        0
    };

    let mut lines: Vec<Line> = Vec::with_capacity(text_area.height as usize);
    for row in 0..u64::from(text_area.height) {
        let index = view.top_line + row;
        let present = view.lines.get(&index);
        let mut spans: Vec<Span> = Vec::new();
        if gutter > 0 {
            spans.push(gutter_span(index, present.is_some(), gutter));
        }
        if let Some(line_spans) = present {
            spans.extend(
                cluster_aligned(line_spans)
                    .into_iter()
                    .map(|(text, style)| Span::styled(text, to_ratatui(style_of(style)))),
            );
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), text_area);
}

/// A line's spans with every edge on a grapheme-cluster boundary. A style run
/// that ends inside a cluster — a search match on the base of a composed
/// character, a highlight ending between an emoji and its skin tone — is
/// extended to the cluster's end and the run after it shortened (or dropped):
/// a cell holds one symbol in one style, and `Paragraph` segments each span on
/// its own, so a split cluster would paint as two symbols where `width.rs`
/// counts one (docs/text-units.org TU-7). Spans already on boundaries pass
/// through unchanged.
fn cluster_aligned(line_spans: &[iota_protocol::StyledSpan]) -> Vec<(String, StyleId)> {
    let full: String = line_spans.iter().map(|span| span.text.as_str()).collect();
    let mut starts: Vec<usize> = full.grapheme_indices(true).map(|(byte, _)| byte).collect();
    starts.push(full.len());
    let mut out = Vec::with_capacity(line_spans.len());
    let mut taken = 0usize;
    let mut span_end = 0usize;
    for span in line_spans {
        span_end += span.text.len();
        let end = match starts.binary_search(&span_end) {
            Ok(_) => span_end,
            Err(next) => starts[next],
        };
        if end > taken {
            out.push((full[taken..end].to_owned(), span.style));
            taken = end;
        }
    }
    out
}

/// The gutter's width in cells (G4-3): a right-aligned 1-based line number
/// plus one trailing pad column, floored at 4 (vim's `numberwidth=4` look).
/// Widens only when the largest line number actually visible in
/// `[top_line, top_line + text_height)` needs more digits than the floor
/// allows; an empty range (nothing present, or zero height) keeps the floor.
/// The one function both `render_text` and `cursor_position` call, so the
/// gutter painted and the gutter the caret is offset by can never disagree
/// (contract 5).
pub(crate) fn gutter_width(view: &ViewState, text_height: u16) -> u16 {
    let end = view.top_line.saturating_add(u64::from(text_height));
    let last_present = view
        .lines
        .range(view.top_line..end)
        .next_back()
        .map(|(&line, _)| line);
    match last_present {
        Some(line) => (digit_count(line + 1) + 1).max(4),
        None => 4,
    }
}

/// The number of decimal digits in `n` (`n >= 1`: line numbers are 1-based).
fn digit_count(mut n: u64) -> u16 {
    let mut digits = 1u16;
    while n >= 10 {
        n /= 10;
        digits += 1;
    }
    digits
}

/// One gutter cell (G4-3): the 1-based line number right-aligned into
/// `width - 1` columns plus a trailing space when `present`, else a `~` at
/// the left edge padded out to `width` — vim's past-EOF marker. Both forms
/// paint dim, matching the gutter's fixed v1 style.
fn gutter_span(index: u64, present: bool, width: u16) -> Span<'static> {
    let text = if present {
        format!(
            "{:>pad$} ",
            index + 1,
            pad = usize::from(width.saturating_sub(1))
        )
    } else {
        format!("{:<pad$}", "~", pad = usize::from(width))
    };
    Span::styled(text, Style::default().fg(Color::DarkGray))
}

/// Paint `panel` over `text_area` (CP-1): the client's half is placement
/// only — map the logical anchor to a screen cell the way `cursor_position`
/// does, open below when the rows fit, flip above when they don't, and clamp
/// to the window's own rect (a panel that fits nowhere renders truncated —
/// lossy is legal). Rows arrive pre-paged and pre-styled; trailing pad
/// inherits each row's last span style so the panel reads as a solid block.
fn draw_panel(
    frame: &mut Frame,
    text_area: Rect,
    view: &ViewState,
    panel: &Panel,
    style_of: &impl Fn(StyleId) -> ProtoStyle,
) {
    if panel.rows.is_empty() || text_area.height == 0 {
        return;
    }
    let (anchor_x, anchor_row) = match panel.anchor {
        PanelAnchor::Text { line, col } => {
            let Some(row) = line.checked_sub(view.top_line) else {
                return;
            };
            if row >= u64::from(text_area.height) {
                return;
            }
            let full_gutter = gutter_width(view, text_area.height);
            let gutter = if text_area.width > full_gutter {
                full_gutter
            } else {
                0
            };
            let line_text = view.line_text(line);
            let column = width::display_column(&line_text, col);
            let max_col = text_area.width.saturating_sub(gutter).saturating_sub(1);
            (text_area.x + gutter + column.min(max_col), row as u16)
        }
        // The commandline site (CS-4): adjacent to the echo/status area,
        // which sits below the text — so the panel opens upward from the
        // bottom row.
        PanelAnchor::EchoArea => (text_area.x, text_area.height.saturating_sub(1)),
    };

    let width = panel
        .rows
        .iter()
        .map(|row| {
            row.spans
                .iter()
                .map(|span| width::display_column(&span.text, u64::MAX))
                .sum::<u16>()
        })
        .max()
        .unwrap_or(0)
        .clamp(1, text_area.width);
    let x = anchor_x.min(text_area.right().saturating_sub(width));

    let below = text_area.height - anchor_row - 1;
    let height = (panel.rows.len() as u16).min(text_area.height);
    let (y, height) = if height <= below {
        (text_area.y + anchor_row + 1, height)
    } else if height <= anchor_row {
        (text_area.y + anchor_row - height, height)
    } else if below >= anchor_row {
        (text_area.y + anchor_row + 1, below.max(1).min(height))
    } else {
        let clipped = height.min(anchor_row);
        (text_area.y + anchor_row - clipped, clipped.max(1))
    };
    if height == 0 {
        return;
    }

    let lines: Vec<Line> = panel
        .rows
        .iter()
        .take(usize::from(height))
        .map(|row| {
            let mut spans: Vec<Span> = Vec::with_capacity(row.spans.len() + 1);
            let mut used = 0u16;
            let mut last_style = Style::default();
            for span in &row.spans {
                used = used.saturating_add(width::display_column(&span.text, u64::MAX));
                last_style = to_ratatui(style_of(span.style));
                spans.push(Span::styled(span.text.clone(), last_style));
            }
            if used < width {
                spans.push(Span::styled(
                    " ".repeat(usize::from(width - used)),
                    last_style,
                ));
            }
            Line::from(spans)
        })
        .collect();

    let rect = Rect::new(x, y, width, height);
    frame.render_widget(Clear, rect);
    frame.render_widget(Paragraph::new(lines), rect);
}

/// The screen position of the primary caret within `text_area`, or `None`
/// when it is scrolled out of the vertical viewport. The column converts the
/// wire's char-scalar cursor column to an actual display column (G4-2) over
/// the caret line's cached text, then offsets by the gutter (contract 5) —
/// `gutter_width` is the same function `render_text` painted with, so the
/// two can never disagree. Clamped to the text area's right edge so an
/// over-long line cannot push the caret off-screen.
fn cursor_position(view: &ViewState, text_area: Rect) -> Option<Position> {
    let cursor = view.primary_cursor()?;
    let row = cursor.line.checked_sub(view.top_line)?;
    if row >= u64::from(text_area.height) {
        return None;
    }

    let full_gutter = gutter_width(view, text_area.height);
    let gutter = if text_area.width > full_gutter {
        full_gutter
    } else {
        0
    };

    let line_text = view.line_text(cursor.line);
    let column = width::display_column(&line_text, cursor.column);
    let max_col = text_area.width.saturating_sub(gutter).saturating_sub(1);

    let x = u64::from(text_area.x) + u64::from(gutter) + u64::from(column.min(max_col));
    let y = u64::from(text_area.y) + row;
    Some(Position::new(x as u16, y as u16))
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
        PROTOCOL_VERSION, PanelRow, ServerNotification, ServerResponse, StyledSpan, ViewId,
        ViewInfo, ViewSnapshot, WindowId, in_process,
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
            top_line,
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
            top_line,
            lines,
            cursors: vec![CursorMarker {
                line: cursor_line,
                column: cursor_col,
                primary: true,
            }],
            ..Default::default()
        }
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
                    &view,
                    |_| ProtoStyle::default(),
                    "-- INSERT --",
                    None,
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
        let pos = cursor_position(&view("abc", 0, 2), text_area).unwrap();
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
        assert!(cursor_position(&view, Rect::new(0, 0, 12, 2)).is_none());
    }

    #[test]
    fn cursor_column_is_clamped_into_the_area() {
        // A line long enough that its display width outruns the area (12
        // wide, minus a 4-wide gutter leaves 8 text cells) clamps the caret
        // to the last cell rather than rendering off-screen.
        let pos = cursor_position(&view("abcdefghij", 0, 999), Rect::new(0, 0, 12, 2)).unwrap();
        assert_eq!(pos, Position::new(11, 0));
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
            top_line: 0,
            lines: texts
                .iter()
                .enumerate()
                .map(|(i, text)| LineUpdate {
                    line: i as u64,
                    spans: vec![StyledSpan {
                        text: (*text).to_owned(),
                        style: StyleId(0),
                    }],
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
                }),
            ],
            Some(layout),
        );

        // 24 layout rows (12 + 12) plus one more for the global message/status
        // line, which the layout area itself excludes (G3-6).
        let mut terminal = Terminal::new(TestBackend::new(80, 25)).unwrap();
        terminal.draw(|frame| draw(frame, &client)).unwrap();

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
        terminal.draw(|frame| draw(frame, &client)).unwrap();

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
        terminal.draw(|frame| draw(frame, &client)).unwrap();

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
        terminal.draw(|frame| draw(frame, &client)).unwrap();

        assert_eq!(
            row_text(terminal.backend(), 0, 20).trim_end(),
            "  1 clamped"
        );
    }

    // ── Window status labels (G5-3) ─────────────────────────────────────

    #[test]
    fn window_status_label_is_the_path_basename_or_scratch() {
        assert_eq!(window_status_label(Some("/tmp/example.txt")), "example.txt");
        assert_eq!(window_status_label(Some("relative/name.lua")), "name.lua");
        assert_eq!(window_status_label(Some("no_slashes.rs")), "no_slashes.rs");
        assert_eq!(window_status_label(None), "[scratch]");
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
                    &view,
                    |_| ProtoStyle::default(),
                    "",
                    None,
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
                    &view,
                    |_| ProtoStyle::default(),
                    "",
                    None,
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
            top_line: 0,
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
                    &view,
                    |_| ProtoStyle::default(),
                    "",
                    None,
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
                    &view,
                    |_| ProtoStyle::default(),
                    "",
                    None,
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
            anchor: PanelAnchor::Text { line: 0, col: 11 },
            rows: vec![
                PanelRow {
                    spans: vec![iota_protocol::StyledSpan {
                        text: "hello".to_owned(),
                        style: StyleId(0),
                    }],
                },
                PanelRow {
                    spans: vec![iota_protocol::StyledSpan {
                        text: "help".to_owned(),
                        style: StyleId(0),
                    }],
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
                    &view,
                    |_| ProtoStyle::default(),
                    "",
                    Some(&panel),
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
    fn panel_flips_above_when_below_does_not_fit() {
        let view = multi_line_view(&["a", "b", "c he"], 0, 2, 4);
        let panel = Panel {
            view: iota_protocol::ViewId(0),
            anchor: PanelAnchor::Text { line: 2, col: 2 },
            rows: vec![
                PanelRow {
                    spans: vec![iota_protocol::StyledSpan {
                        text: "x1".to_owned(),
                        style: StyleId(0),
                    }],
                },
                PanelRow {
                    spans: vec![iota_protocol::StyledSpan {
                        text: "x2".to_owned(),
                        style: StyleId(0),
                    }],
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
                    &view,
                    |_| ProtoStyle::default(),
                    "",
                    Some(&panel),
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
    fn gutter_width_grows_with_large_line_numbers() {
        // Baseline: a low line number stays at the vim numberwidth=4 floor.
        let low = multi_line_view(&["x"], 0, 0, 0);
        assert_eq!(gutter_width(&low, 1), 4);

        // Line number 1000 (4 digits) needs one more column than the floor.
        let high = multi_line_view(&["x"], 999, 0, 0);
        assert_eq!(gutter_width(&high, 1), 5);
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
                    &view,
                    |_| ProtoStyle::default(),
                    "",
                    None,
                )
            })
            .unwrap();

        // No gutter: the text paints from the area's left edge, as before
        // G4-3, clipped to the 4-cell-wide area.
        assert_eq!(row_text(terminal.backend(), 0, 4).trim_end(), "abcd");
    }
}
