//! Crude input → edit mapping (PLACEHOLDER for the Lua dispatcher, D7).
//!
//! The real design routes every keystroke through the Lua keybinding layer
//! (DESIGN §8) running as a coroutine (§4.2). None of that exists yet. To make
//! the walking skeleton *usable*, this module hardcodes a minimal editing model
//! in Rust: printable input inserts, `Backspace`/`Delete` remove a character,
//! and the arrow/Home/End keys move the primary caret. Every text change goes
//! through [`Editor::edit`] so undo (D6) records it; movement adjusts the
//! cursor's marks directly. When the dispatcher lands, this file goes away.

use camino::Utf8PathBuf;
use iota_core::edit::EditOp;
use iota_core::editor::Editor;
use iota_core::encoding;
use iota_core::view::ViewId;
use iota_protocol::{KeyCode, KeyEvent};

/// Apply a key to the focused view.
pub(crate) fn key(editor: &mut Editor, view: ViewId, key: KeyEvent) {
    match key.code {
        KeyCode::Char(c) if !key.modifiers.ctrl && !key.modifiers.meta => {
            insert_text(editor, view, c.encode_utf8(&mut [0; 4]));
        }
        KeyCode::Enter => insert_text(editor, view, "\n"),
        KeyCode::Tab => insert_text(editor, view, "\t"),
        KeyCode::Backspace => backspace(editor, view),
        KeyCode::Delete => delete_forward(editor, view),
        KeyCode::Left => move_caret(editor, view, Motion::Left),
        KeyCode::Right => move_caret(editor, view, Motion::Right),
        KeyCode::Up => move_caret(editor, view, Motion::Up),
        KeyCode::Down => move_caret(editor, view, Motion::Down),
        KeyCode::Home => move_caret(editor, view, Motion::Home),
        KeyCode::End => move_caret(editor, view, Motion::End),
        _ => {}
    }
}

/// Insert committed text at the primary caret.
pub(crate) fn insert_text(editor: &mut Editor, view: ViewId, text: &str) {
    if text.is_empty() {
        return;
    }
    let Some(at) = caret(editor, view) else {
        return;
    };
    if let Err(err) = editor.edit(
        view,
        &[EditOp::Insert {
            at,
            text: text.to_owned(),
        }],
    ) {
        log::warn!("insert failed: {err}");
    }
}

/// Save the focused view's buffer; returns a human-readable status line.
pub(crate) fn save(editor: &mut Editor, view: ViewId, args: &[String]) -> String {
    let Some(buffer_id) = editor.view(view).map(|v| v.buffer_id()) else {
        return "no view to save".to_owned();
    };
    if let Some(path) = args.first()
        && let Some(buffer) = editor.buffer_mut(buffer_id)
    {
        buffer.set_file_path(Some(Utf8PathBuf::from(path)));
    }
    let Some(buffer) = editor.buffer(buffer_id) else {
        return "no buffer to save".to_owned();
    };
    if buffer.is_lossy_load() {
        return "refusing to save a lossy-loaded buffer".to_owned();
    }
    let Some(path) = buffer.file_path().map(|p| p.to_owned()) else {
        return "no file path (use :w <path>)".to_owned();
    };
    let bytes = encoding::encode(&buffer.text(), buffer.encoding());
    // Crude non-atomic write; the async atomic path (iota_core::io) lands when
    // the server loop goes async (Phase 4/5).
    match fs_err::write(&path, bytes) {
        Ok(()) => {
            if let Some(buffer) = editor.buffer_mut(buffer_id) {
                buffer.set_modified(false);
            }
            format!("wrote {path}")
        }
        Err(err) => format!("save failed: {err}"),
    }
}

// ── Internals ────────────────────────────────────────────────────

enum Motion {
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
}

fn backspace(editor: &mut Editor, view: ViewId) {
    let Some(caret) = caret(editor, view) else {
        return;
    };
    let Some(prev) = prev_boundary(editor, view, caret) else {
        return;
    };
    if let Err(err) = editor.edit(view, &[EditOp::Delete { range: prev..caret }]) {
        log::warn!("backspace failed: {err}");
    }
}

fn delete_forward(editor: &mut Editor, view: ViewId) {
    let Some(caret) = caret(editor, view) else {
        return;
    };
    let Some(next) = next_boundary(editor, view, caret) else {
        return;
    };
    if let Err(err) = editor.edit(view, &[EditOp::Delete { range: caret..next }]) {
        log::warn!("delete failed: {err}");
    }
}

fn move_caret(editor: &mut Editor, view: ViewId, motion: Motion) {
    let Some(target) = target_offset(editor, view, motion) else {
        return;
    };
    if let Some((view, buffer)) = editor.view_and_buffer_mut(view)
        && let Err(err) = view.primary().move_to(buffer, target)
    {
        log::warn!("cursor move failed: {err}");
    }
}

fn target_offset(editor: &Editor, view: ViewId, motion: Motion) -> Option<usize> {
    let caret = caret(editor, view)?;
    let v = editor.view(view)?;
    let buffer = editor.buffer(v.buffer_id())?;
    match motion {
        Motion::Left => prev_boundary(editor, view, caret),
        Motion::Right => next_boundary(editor, view, caret),
        Motion::Home => {
            let line = buffer.byte_to_line(caret).ok()?;
            buffer.line_to_byte(line).ok()
        }
        Motion::End => {
            let line = buffer.byte_to_line(caret).ok()?;
            let start = buffer.line_to_byte(line).ok()?;
            let len = buffer.line_content_len_bytes(line).ok()?;
            Some(start + len)
        }
        Motion::Up => vertical(buffer, caret, false),
        Motion::Down => vertical(buffer, caret, true),
    }
}

/// Resolve the primary caret's byte offset.
fn caret(editor: &Editor, view: ViewId) -> Option<usize> {
    let v = editor.view(view)?;
    let buffer = editor.buffer(v.buffer_id())?;
    v.primary().head_offset(buffer)
}

/// Vertical motion that preserves byte column, clamped to the target line and
/// snapped down to a character boundary.
fn vertical(buffer: &iota_core::buffer::Buffer, caret: usize, down: bool) -> Option<usize> {
    let (line, col) = buffer.byte_to_line_col(caret).ok()?;
    let target_line = if down {
        if line + 1 < buffer.len_lines() {
            line + 1
        } else {
            return None;
        }
    } else {
        line.checked_sub(1)?
    };
    let content = buffer.line_content_len_bytes(target_line).ok()?;
    let mut col = col.min(content);
    loop {
        match buffer.line_col_to_byte(target_line, col) {
            Ok(offset) => return Some(offset),
            Err(_) if col > 0 => col -= 1,
            Err(_) => return None,
        }
    }
}

/// The previous character boundary before `offset`, or `None` at the start.
///
/// Crudeness: at a line start this steps back one byte, assuming a single-byte
/// `\n`; a `\r\n` file would leave a stray `\r`. Good enough for the skeleton.
fn prev_boundary(editor: &Editor, view: ViewId, offset: usize) -> Option<usize> {
    if offset == 0 {
        return None;
    }
    let v = editor.view(view)?;
    let buffer = editor.buffer(v.buffer_id())?;
    let line = buffer.byte_to_line(offset).ok()?;
    let line_start = buffer.line_to_byte(line).ok()?;
    if offset == line_start {
        return Some(offset - 1);
    }
    let prefix = buffer.slice(line_start, offset).ok()?;
    let last = prefix.chars().next_back()?;
    Some(offset - last.len_utf8())
}

/// The next character boundary after `offset`, or `None` at the end.
fn next_boundary(editor: &Editor, view: ViewId, offset: usize) -> Option<usize> {
    let v = editor.view(view)?;
    let buffer = editor.buffer(v.buffer_id())?;
    if offset >= buffer.len_bytes() {
        return None;
    }
    match buffer.char_at(offset) {
        Ok(c) => Some(offset + c.len_utf8()),
        // `offset` is a newline (or other boundary char_at can't classify):
        // step one byte so Delete still makes progress.
        Err(_) => Some(offset + 1),
    }
}
