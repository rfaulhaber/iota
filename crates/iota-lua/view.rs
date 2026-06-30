//! `ViewHandle`: the Lua-facing surface for a view's cursor, state, and edits.
//!
//! A view's *behaviour* (which key inserts, which moves) is defined in Lua, but
//! the primitives it calls are here: insert/delete at the caret, caret motion,
//! state transitions, and save. Each method reaches the shared [`Editor`] in the
//! Lua VM's `app_data` and goes through [`Editor::edit`]/[`Editor::transact`] so
//! every text change is one undo step (D6).
//!
//! The motion and boundary logic is ported verbatim from the old server-side
//! `dispatch.rs` placeholder. It is an interim Rust stand-in: real motions are
//! `(cursor, count) -> region` Lua functions (keymap design §9, Slice C). Until
//! then, a handful of named directions cover the baseline keymap.

use camino::Utf8PathBuf;
use iota_core::buffer::Buffer;
use iota_core::edit::EditOp;
use iota_core::editor::Editor;
use iota_core::encoding;
use iota_core::view::ViewId;
use mlua::{Table, UserData};
use slotmap::Key;

/// A handle to one view, scoped to the editor in `lua.app_data`.
#[derive(Debug, Clone, Copy)]
pub struct ViewHandle {
    id: ViewId,
}

impl ViewHandle {
    pub(crate) fn new(id: ViewId) -> Self {
        Self { id }
    }

    fn with_editor<T>(
        lua: &mlua::Lua,
        f: impl FnOnce(&Editor) -> mlua::Result<T>,
    ) -> mlua::Result<T> {
        let editor = lua
            .app_data_ref::<Editor>()
            .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
        f(&editor)
    }

    fn with_editor_mut<T>(
        lua: &mlua::Lua,
        f: impl FnOnce(&mut Editor) -> mlua::Result<T>,
    ) -> mlua::Result<T> {
        let mut editor = lua
            .app_data_mut::<Editor>()
            .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
        f(&mut editor)
    }
}

impl UserData for ViewHandle {
    fn add_methods<M: mlua::UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("state", |lua, this, ()| {
            Self::with_editor(lua, |editor| {
                let view = editor.view(this.id).ok_or_else(view_closed)?;
                Ok(view.state().to_owned())
            })
        });

        methods.add_method("set_state", |lua, this, name: String| {
            Self::with_editor_mut(lua, |editor| {
                let view = editor.view_mut(this.id).ok_or_else(view_closed)?;
                view.set_state(name);
                Ok(())
            })
        });

        // Insert `text` at the primary caret as one undo step. Multi-cursor
        // self-insert is Slice C; for now the baseline drives the primary caret.
        methods.add_method("insert", |lua, this, text: String| {
            if text.is_empty() {
                return Ok(());
            }
            Self::with_editor_mut(lua, |editor| {
                let at = caret(editor, this.id).ok_or_else(view_closed)?;
                editor
                    .edit(this.id, &[EditOp::Insert { at, text }])
                    .map_err(mlua::Error::external)
            })
        });

        methods.add_method("delete_backward", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                let Some(caret) = caret(editor, this.id) else {
                    return Ok(());
                };
                let Some(prev) = prev_boundary(editor, this.id, caret) else {
                    return Ok(());
                };
                editor
                    .edit(this.id, &[EditOp::Delete { range: prev..caret }])
                    .map_err(mlua::Error::external)
            })
        });

        methods.add_method("delete_forward", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                let Some(caret) = caret(editor, this.id) else {
                    return Ok(());
                };
                let Some(next) = next_boundary(editor, this.id, caret) else {
                    return Ok(());
                };
                editor
                    .edit(this.id, &[EditOp::Delete { range: caret..next }])
                    .map_err(mlua::Error::external)
            })
        });

        // Delete the caret's whole line, including its terminating newline (or,
        // on the last line, the preceding one) so the line count drops. A
        // builtin stand-in for the `dd` operator until operators land (Slice C).
        methods.add_method("delete_line", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                let Some(range) = line_range(editor, this.id) else {
                    return Ok(());
                };
                editor
                    .edit(this.id, &[EditOp::Delete { range }])
                    .map_err(mlua::Error::external)
            })
        });

        // ── Multi-cursor surface (Slice C) ───────────────────────────

        // A stable per-view identity for Lua to key transient state on (e.g.
        // the operator-pending slot). Opaque; only equality/identity matters.
        methods.add_method("id", |_lua, this, ()| Ok(this.id.data().as_ffi()));

        methods.add_method("cursor_count", |lua, this, ()| {
            Self::with_editor(lua, |editor| {
                let view = editor.view(this.id).ok_or_else(view_closed)?;
                Ok(view.cursor_count())
            })
        });

        // The cursor set in display order, each as `{ anchor, head }` byte
        // offsets — the logical "before" snapshot motions/operators read (§3).
        methods.add_method("cursors", |lua, this, ()| {
            let editor = lua
                .app_data_ref::<Editor>()
                .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
            let view = editor.view(this.id).ok_or_else(view_closed)?;
            let buffer = editor.buffer(view.buffer_id()).ok_or_else(view_closed)?;
            let cursors = lua.create_table()?;
            for (i, resolved) in view.resolved_cursors(buffer).iter().enumerate() {
                let entry = lua.create_table()?;
                entry.set("anchor", resolved.anchor)?;
                entry.set("head", resolved.head)?;
                cursors.set(i + 1, entry)?;
            }
            Ok(cursors)
        });

        methods.add_method("add_cursor", |lua, this, offset: usize| {
            Self::with_editor_mut(lua, |editor| {
                let (view, buffer) = editor
                    .view_and_buffer_mut(this.id)
                    .ok_or_else(view_closed)?;
                view.add_cursor(buffer, offset).map_err(mlua::Error::external)?;
                view.normalize(buffer);
                Ok(())
            })
        });

        methods.add_method("collapse_cursors", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                let (view, buffer) = editor
                    .view_and_buffer_mut(this.id)
                    .ok_or_else(view_closed)?;
                view.collapse_to_primary(buffer);
                Ok(())
            })
        });

        // The operator primitive (multiple-cursor-semantics.md §4.1, §5.2):
        // collapse each cursor `i` to `carets[i]` (before-coords), then apply
        // `edits` as one batch — all inside one `transact`, so it is a single
        // undo node and the carets ride the marks to their post-edit positions.
        // Empty `edits` is a pure multi-cursor move (no undo node). `carets`
        // must have one entry per cursor, in display order.
        methods.add_method(
            "apply_operator",
            |lua, this, (edits, carets): (Table, Table)| {
                let ops = parse_edit_ops(&edits)?;
                let targets = parse_offsets(&carets)?;
                Self::with_editor_mut(lua, |editor| {
                    editor
                        .transact(this.id, |view, buffer| {
                            for (i, &target) in targets.iter().enumerate() {
                                if let Some(cursor) = view.get(i) {
                                    cursor.move_to(buffer, target)?;
                                }
                            }
                            if !ops.is_empty() {
                                buffer.apply(&ops)?;
                            }
                            view.normalize(buffer);
                            Ok(())
                        })
                        .map_err(mlua::Error::external)
                })
            },
        );

        methods.add_method("move", |lua, this, direction: String| {
            let motion = Motion::parse(&direction)
                .ok_or_else(|| mlua::Error::external(format!("unknown motion: {direction}")))?;
            Self::with_editor_mut(lua, |editor| {
                let Some(target) = target_offset(editor, this.id, motion) else {
                    return Ok(());
                };
                if let Some((view, buffer)) = editor.view_and_buffer_mut(this.id) {
                    view.primary()
                        .move_to(buffer, target)
                        .map_err(mlua::Error::external)?;
                }
                Ok(())
            })
        });

        // Synchronous, non-atomic write returning a human-readable status. The
        // async atomic path (BufferHandle:save / iota_core::io) is used once the
        // server loop goes async (Phase 4/5); this matches the skeleton's prior
        // crude behaviour so save stays usable on the synchronous loop.
        methods.add_method("save", |lua, this, path: Option<String>| {
            Self::with_editor_mut(lua, |editor| Ok(save(editor, this.id, path.as_deref())))
        });
    }
}

fn view_closed() -> mlua::Error {
    mlua::Error::external("view closed")
}

/// Parse a Lua array of edit tables (`{ op="insert", at, text }` /
/// `{ op="delete", start, end }`) into [`EditOp`]s for [`apply_operator`].
fn parse_edit_ops(edits: &Table) -> mlua::Result<Vec<EditOp>> {
    let mut ops = Vec::new();
    for entry in edits.clone().sequence_values::<Table>() {
        let entry = entry?;
        let op: String = entry.get("op")?;
        match op.as_str() {
            "insert" => ops.push(EditOp::Insert {
                at: entry.get("at")?,
                text: entry.get("text")?,
            }),
            "delete" => ops.push(EditOp::Delete {
                range: entry.get::<usize>("start")?..entry.get::<usize>("end")?,
            }),
            other => {
                return Err(mlua::Error::external(format!("unknown edit op: {other}")));
            }
        }
    }
    Ok(ops)
}

/// Parse a Lua array of byte offsets.
fn parse_offsets(offsets: &Table) -> mlua::Result<Vec<usize>> {
    let mut parsed = Vec::new();
    for offset in offsets.clone().sequence_values::<usize>() {
        parsed.push(offset?);
    }
    Ok(parsed)
}

// ── Motions ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
enum Motion {
    Left,
    Right,
    Up,
    Down,
    LineStart,
    LineEnd,
}

impl Motion {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "left" => Motion::Left,
            "right" => Motion::Right,
            "up" => Motion::Up,
            "down" => Motion::Down,
            "line_start" | "home" => Motion::LineStart,
            "line_end" | "end" => Motion::LineEnd,
            _ => return None,
        })
    }
}

fn save(editor: &mut Editor, view: ViewId, path: Option<&str>) -> String {
    let Some(buffer_id) = editor.view(view).map(|v| v.buffer_id()) else {
        return "no view to save".to_owned();
    };
    if let Some(path) = path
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

fn target_offset(editor: &Editor, view: ViewId, motion: Motion) -> Option<usize> {
    let caret = caret(editor, view)?;
    let v = editor.view(view)?;
    let buffer = editor.buffer(v.buffer_id())?;
    match motion {
        Motion::Left => prev_boundary(editor, view, caret),
        Motion::Right => next_boundary(editor, view, caret),
        Motion::LineStart => {
            let line = buffer.byte_to_line(caret).ok()?;
            buffer.line_to_byte(line).ok()
        }
        Motion::LineEnd => {
            let line = buffer.byte_to_line(caret).ok()?;
            let start = buffer.line_to_byte(line).ok()?;
            let len = buffer.line_content_len_bytes(line).ok()?;
            Some(start + len)
        }
        Motion::Up => vertical(buffer, caret, false),
        Motion::Down => vertical(buffer, caret, true),
    }
}

/// The byte range of the caret's whole line including one newline: the trailing
/// newline normally, or the preceding one on the last line, so deleting it
/// reduces the line count.
fn line_range(editor: &Editor, view: ViewId) -> Option<std::ops::Range<usize>> {
    let caret = caret(editor, view)?;
    let v = editor.view(view)?;
    let buffer = editor.buffer(v.buffer_id())?;
    let line = buffer.byte_to_line(caret).ok()?;
    let start = buffer.line_to_byte(line).ok()?;
    if line + 1 < buffer.len_lines() {
        let end = buffer.line_to_byte(line + 1).ok()?;
        Some(start..end)
    } else if start > 0 {
        // Last line: swallow the newline that precedes it.
        Some(start - 1..buffer.len_bytes())
    } else {
        Some(start..buffer.len_bytes())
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
fn vertical(buffer: &Buffer, caret: usize, down: bool) -> Option<usize> {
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
/// At a line start this steps back one byte, assuming a single-byte `\n`; a
/// `\r\n` file would leave a stray `\r`. Good enough for the baseline keymap.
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
