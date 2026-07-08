//! Paint the client's cached state with ratatui: either a single full-frame
//! view (pre-handshake, before any `Layout` has been cached) or, once a
//! `Layout` has arrived, every window it names into its own rect, each with
//! its own status row when the layout is a real split (G3-6). Pure over its
//! inputs so a `TestBackend` can assert the result.

use iota_client::{Client, ViewState};
use iota_protocol::{Layout, Rgb, Style as ProtoStyle, StyleId, ViewId, Window};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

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
            Some((_, view)) => draw_view(frame, area, view, |id| client.style(id), status),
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
            window.view,
            view,
            |id| client.style(id),
            focused,
            split,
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
fn draw_window(
    frame: &mut Frame,
    rect: Rect,
    view_id: ViewId,
    view: &ViewState,
    style_of: impl Fn(StyleId) -> ProtoStyle,
    focused: bool,
    split: bool,
) -> Option<Position> {
    let text_height = if split {
        rect.height.saturating_sub(1)
    } else {
        rect.height
    };
    let text_area = Rect::new(rect.x, rect.y, rect.width, text_height);

    render_text(frame, text_area, view, style_of);

    if split {
        let status_area = Rect::new(rect.x, rect.y + text_height, rect.width, 1);
        let mut status_style = Style::default();
        if focused {
            status_style = status_style.add_modifier(Modifier::REVERSED);
        }
        frame.render_widget(
            Paragraph::new(window_status_label(view_id)).style(status_style),
            status_area,
        );
    }

    cursor_position(view, text_area)
}

/// The label painted on a window's status row (G3-6). v1 has no buffer names
/// on the wire yet, so it's just the view id; kept in its own function so
/// that growing it later (buffer name, modified marker) touches only this.
fn window_status_label(view: ViewId) -> String {
    format!("[view {}]", view.0)
}

/// Render `view` into `area`: text in all rows but the last, `status` on the
/// last, and the primary caret. `style_of` resolves a span's palette id.
pub fn draw_view(
    frame: &mut Frame,
    area: Rect,
    view: &ViewState,
    style_of: impl Fn(StyleId) -> ProtoStyle,
    status: &str,
) {
    let text_height = area.height.saturating_sub(1);
    let text_area = Rect::new(area.x, area.y, area.width, text_height);
    let status_area = Rect::new(area.x, area.y + text_height, area.width, 1);

    render_text(frame, text_area, view, style_of);
    frame.render_widget(Paragraph::new(status.to_owned()), status_area);

    if let Some(position) = cursor_position(view, text_area) {
        frame.set_cursor_position(position);
    }
}

/// Paint `view`'s buffer text into `text_area`, one row per screen line
/// starting at `view.top_line`. Shared by the single-view fallback
/// (`draw_view`) and per-window painting (`draw_window`, G3-6) so both stay
/// pixel-identical over the same inputs.
fn render_text(
    frame: &mut Frame,
    text_area: Rect,
    view: &ViewState,
    style_of: impl Fn(StyleId) -> ProtoStyle,
) {
    let mut lines: Vec<Line> = Vec::with_capacity(text_area.height as usize);
    for row in 0..u64::from(text_area.height) {
        let index = view.top_line + row;
        let spans = view
            .lines
            .get(&index)
            .map(|spans| {
                spans
                    .iter()
                    .map(|span| Span::styled(span.text.clone(), to_ratatui(style_of(span.style))))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        lines.push(Line::from(spans));
    }
    frame.render_widget(Paragraph::new(lines), text_area);
}

/// The screen position of the primary caret within `text_area`, or `None` when
/// it is scrolled out of the vertical viewport. The column is clamped to the
/// last cell so an over-long line cannot push the caret off-screen (v1 treats a
/// grapheme-column as a display column — wide graphemes are a known gap).
fn cursor_position(view: &ViewState, text_area: Rect) -> Option<Position> {
    let cursor = view.primary_cursor()?;
    let row = cursor.line.checked_sub(view.top_line)?;
    if row >= u64::from(text_area.height) {
        return None;
    }
    let max_col = u64::from(text_area.right().saturating_sub(1));
    let x = u64::from(text_area.x) + cursor.column.min(max_col);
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
    if style.underline {
        out = out.add_modifier(Modifier::UNDERLINED);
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
        PROTOCOL_VERSION, ServerNotification, ServerResponse, StyledSpan, ViewSnapshot, WindowId,
        in_process,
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
                )
            })
            .unwrap();
        // Text rows fill all but the last; the buffer line lands on row 0.
        assert_eq!(row_text(terminal.backend(), 0, 12).trim_end(), "abc");
        // The last row is the status line.
        assert_eq!(
            row_text(terminal.backend(), 2, 12).trim_end(),
            "-- INSERT --"
        );
    }

    #[test]
    fn cursor_lands_at_the_caret_column() {
        // 12x3 area → text_area height 2. Caret at (line 0, col 2), top_line 0.
        let text_area = Rect::new(0, 0, 12, 2);
        let pos = cursor_position(&view("abc", 0, 2), text_area).unwrap();
        assert_eq!(pos, Position::new(2, 0));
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
        // A caret past the right edge clamps to the last cell rather than
        // rendering off-screen.
        let pos = cursor_position(&view("abc", 0, 999), Rect::new(0, 0, 12, 2)).unwrap();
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
            ],
            Some(layout),
        );

        // 24 layout rows (12 + 12) plus one more for the global message/status
        // line, which the layout area itself excludes (G3-6).
        let mut terminal = Terminal::new(TestBackend::new(80, 25)).unwrap();
        terminal.draw(|frame| draw(frame, &client)).unwrap();

        let backend = terminal.backend();
        assert_eq!(row_text(backend, 0, 80).trim_end(), "top window");
        assert_eq!(row_text(backend, 11, 80).trim_end(), "[view 1]");
        assert_eq!(row_text(backend, 12, 80).trim_end(), "bottom window");
        assert_eq!(row_text(backend, 23, 80).trim_end(), "[view 2]");

        // Only the focused (second) window's status row is reversed.
        let buffer = backend.buffer();
        assert!(!buffer[(0, 11)].modifier.contains(Modifier::REVERSED));
        assert!(buffer[(0, 23)].modifier.contains(Modifier::REVERSED));

        // The hardware cursor lands in the second window's text area: its
        // first text row (y=12) at column 3.
        assert_eq!(
            terminal.get_cursor_position().unwrap(),
            Position::new(3, 12)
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
        // split layout would have spent on the window status row.
        let backend = terminal.backend();
        for (y, expected) in ["one", "two", "three", "four", "five"].iter().enumerate() {
            assert_eq!(row_text(backend, y as u16, 20).trim_end(), *expected);
        }

        // No window status row anywhere in the window area: no label, no
        // reversed video.
        let buffer = backend.buffer();
        for y in 0..5 {
            assert!(!row_text(backend, y, 20).contains("[view"));
            assert!(!buffer[(0, y)].modifier.contains(Modifier::REVERSED));
        }

        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(2, 0));
    }

    #[test]
    fn draw_falls_back_to_the_single_view_when_no_layout_is_cached() {
        // Pre-handshake, before any `LayoutUpdate` (G3-6): `draw` must still
        // paint the one cached view across the whole frame, unchanged from
        // before splits existed.
        let client = client_with(vec![snapshot(ViewId(1), "solo", 2)], None);

        let mut terminal = Terminal::new(TestBackend::new(12, 3)).unwrap();
        terminal.draw(|frame| draw(frame, &client)).unwrap();

        assert_eq!(row_text(terminal.backend(), 0, 12).trim_end(), "solo");
        assert_eq!(terminal.get_cursor_position().unwrap(), Position::new(2, 0));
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

        assert_eq!(row_text(terminal.backend(), 0, 20).trim_end(), "clamped");
    }
}
