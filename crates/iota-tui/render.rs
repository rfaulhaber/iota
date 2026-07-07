//! Paint the client's cached view with ratatui: buffer text, a status line, and
//! the caret. Pure over its inputs so a `TestBackend` can assert the result.

use iota_client::{Client, ViewState};
use iota_protocol::{Rgb, Style as ProtoStyle, StyleId};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

/// Draw the client's primary view. The status line shows `message` when set
/// (errors), else `status` (mode indicator / `:` command line / command result).
pub fn draw(frame: &mut Frame, client: &Client) {
    let area = frame.area();
    let status = if client.message().is_empty() {
        client.status()
    } else {
        client.message()
    };
    match client.primary_view() {
        Some((_, view)) => draw_view(frame, area, view, |id| client.style(id), status),
        None => {
            let status_area = Rect::new(area.x, area.bottom().saturating_sub(1), area.width, 1);
            frame.render_widget(Paragraph::new(status), status_area);
        }
    }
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

    let mut lines: Vec<Line> = Vec::with_capacity(text_height as usize);
    for row in 0..u64::from(text_height) {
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
    frame.render_widget(Paragraph::new(status.to_owned()), status_area);

    if let Some(position) = cursor_position(view, text_area) {
        frame.set_cursor_position(position);
    }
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

    use super::*;
    use iota_protocol::{CursorMarker, StyledSpan};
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
}
