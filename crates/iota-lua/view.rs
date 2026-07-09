//! `ViewHandle`: the Lua-facing surface for a view's cursor, state, and edits.
//!
//! A view's *behaviour* (which key inserts, which moves) is defined in Lua, but
//! the primitives it calls are here: insert/delete at the caret, caret motion,
//! state transitions, undo, and save. Each method reaches the shared [`Editor`]
//! in the Lua VM's `app_data` and goes through
//! [`Editor::edit`]/[`Editor::transact`], so every text change is one undo step
//! by default; the coalescing and hold primitives (DESIGN §7) let Lua group
//! more than one transaction into a node.
//!
//! The motion and boundary logic is ported verbatim from the old server-side
//! `dispatch.rs` placeholder. It is an interim Rust stand-in: real motions are
//! `(cursor, count) -> region` Lua functions (keymap design §9, Slice C). Until
//! then, a handful of named directions cover the baseline keymap.

use std::time::Duration;

use camino::Utf8PathBuf;
use iota_core::buffer::Buffer;
use iota_core::cursor::{CursorKind, CursorSnapshot, ResolvedCursor};
use iota_core::edit::EditOp;
use iota_core::editor::{DEFAULT_COALESCE_IDLE, Editor};
use iota_core::encoding;
use iota_core::view::{View, ViewId};
use mlua::{Table, UserData};
use slotmap::Key;

use crate::stale;

/// A handle to one view, scoped to the editor in `lua.app_data`.
#[derive(Debug, Clone, Copy)]
pub struct ViewHandle {
    id: ViewId,
}

impl ViewHandle {
    pub(crate) fn new(id: ViewId) -> Self {
        Self { id }
    }

    /// The core [`ViewId`] this handle names, for Rust callers that receive a
    /// handle from Lua (e.g. `iota.cursor_style`).
    pub(crate) fn view_id(&self) -> ViewId {
        self.id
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
            // Record the transition for the router to fire `on_exit`/`on_enter`
            // hooks after the command (§4.1) — never synchronously here.
            let from = Self::with_editor_mut(lua, |editor| {
                let view = editor.view_mut(this.id).ok_or_else(view_closed)?;
                let from = view.state().to_owned();
                view.set_state(name.as_str());
                Ok(from)
            })?;
            if from != name {
                crate::state::record(lua, this.id, from, name);
            }
            Ok(())
        });

        // Insert `text` at *every* caret as one batch / undo node. Right-gravity
        // marks ride each caret to the end of its own inserted text
        // (multiple-cursor-semantics.md §5.2); a single cursor is the len==1 case.
        // `opts.coalesce` joins the buffer's pending undo group instead
        // (DESIGN §7): `true` = the decision-16 default idle break, a number =
        // a custom idle in milliseconds.
        methods.add_method(
            "insert",
            |lua, this, (text, opts): (String, Option<Table>)| {
                if text.is_empty() {
                    return Ok(());
                }
                let coalesce = parse_coalesce(opts.as_ref())?;
                Self::with_editor_mut(lua, |editor| {
                    let body = |view: &mut View, buffer: &mut Buffer| {
                        let ops: Vec<EditOp> = view
                            .cursors()
                            .iter()
                            .filter_map(|c| c.head_offset(buffer))
                            .map(|at| EditOp::Insert {
                                at,
                                text: text.clone(),
                            })
                            .collect();
                        buffer.apply(&ops)?;
                        view.normalize(buffer);
                        Ok(())
                    };
                    match coalesce {
                        None => editor.transact(this.id, body),
                        Some(idle) => editor.transact_coalescing(this.id, idle, body),
                    }
                    .map_err(mlua::Error::external)
                })
            },
        );

        // Delete one character before every caret as one batch. Each caret
        // collapses to its deletion start (§5.2); coincident carets merge.
        methods.add_method("delete_backward", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                editor
                    .transact(this.id, |view, buffer| {
                        let ops: Vec<EditOp> = view
                            .cursors()
                            .iter()
                            .filter_map(|c| c.head_offset(buffer))
                            .filter_map(|head| {
                                prev_boundary_in(buffer, head)
                                    .map(|prev| EditOp::Delete { range: prev..head })
                            })
                            .collect();
                        buffer.apply(&ops)?;
                        view.normalize(buffer);
                        Ok(())
                    })
                    .map_err(mlua::Error::external)
            })
        });

        // Delete one character at every caret as one batch.
        methods.add_method("delete_forward", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                editor
                    .transact(this.id, |view, buffer| {
                        let ops: Vec<EditOp> = view
                            .cursors()
                            .iter()
                            .filter_map(|c| c.head_offset(buffer))
                            .filter_map(|head| {
                                next_boundary_in(buffer, head)
                                    .map(|next| EditOp::Delete { range: head..next })
                            })
                            .collect();
                        buffer.apply(&ops)?;
                        view.normalize(buffer);
                        Ok(())
                    })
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

        // ── Undo (DESIGN §7) ─────────────────────────────────────────
        // Navigation plus the boundary-policy primitives packages build on.
        // None take positional arguments, so like mark-based mutations they
        // neither consult nor re-synchronize the staleness guard (§4.2).

        methods.add_method("undo", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                editor.undo(this.id).map_err(mlua::Error::external)
            })
        });

        methods.add_method("redo", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                editor.redo(this.id).map_err(mlua::Error::external)
            })
        });

        // Force a boundary: commit the pending group now, even under a hold.
        methods.add_method("undo_boundary", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                editor.undo_boundary(this.id).map_err(mlua::Error::external)
            })
        });

        // Hold the buffer's undo group open / release it (one node per
        // begin..end span). Begin under an existing hold and end without one
        // are no-ops, so closures can wrap themselves defensively.
        methods.add_method("begin_undo_group", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                editor
                    .begin_undo_group(this.id)
                    .map_err(mlua::Error::external)
            })
        });

        methods.add_method("end_undo_group", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                editor
                    .end_undo_group(this.id)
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

        // The cursor set in display order, each as `{ anchor, head, kind,
        // primary }` — the logical "before" snapshot motions/operators read (§3).
        // `anchor`/`head` are byte offsets (equal = collapsed caret); `kind` is
        // `"char"|"line"|"block"`; `primary` marks the one primary cursor.
        methods.add_method("cursors", |lua, this, ()| {
            let editor = lua
                .app_data_ref::<Editor>()
                .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
            let view = editor.view(this.id).ok_or_else(view_closed)?;
            let buffer = editor.buffer(view.buffer_id()).ok_or_else(view_closed)?;
            let primary = view.primary_index();
            let cursors = lua.create_table()?;
            for (i, resolved) in view.resolved_cursors(buffer).iter().enumerate() {
                let entry = lua.create_table()?;
                entry.set("anchor", resolved.anchor)?;
                entry.set("head", resolved.head)?;
                entry.set("kind", kind_str(resolved.kind))?;
                entry.set("primary", i == primary)?;
                cursors.set(i + 1, entry)?;
            }
            // Live positions re-synchronize a resumed command's staleness
            // guard (DESIGN §4.2): these offsets are current by construction.
            stale::bless(lua, view.buffer_id(), buffer.version());
            Ok(cursors)
        });

        methods.add_method("add_cursor", |lua, this, offset: usize| {
            Self::with_editor_mut(lua, |editor| {
                check_stale(lua, editor, this.id)?;
                editor
                    .undo_break_on_motion(this.id)
                    .map_err(mlua::Error::external)?;
                let (view, buffer) = editor
                    .view_and_buffer_mut(this.id)
                    .ok_or_else(view_closed)?;
                view.add_cursor(buffer, offset)
                    .map_err(mlua::Error::external)?;
                view.normalize(buffer);
                Ok(())
            })
        });

        methods.add_method("collapse_cursors", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                editor
                    .undo_break_on_motion(this.id)
                    .map_err(mlua::Error::external)?;
                let (view, buffer) = editor
                    .view_and_buffer_mut(this.id)
                    .ok_or_else(view_closed)?;
                view.collapse_to_primary(buffer);
                Ok(())
            })
        });

        // ── Selection API (keymap-state-mode.md §13.2/§13.3) ─────────
        // The neutral surface a selection-first package (kakoune/helix) or a
        // visual mode builds verbs over. A command reads `cursors()`, computes a
        // new selection set, and writes it back here. None of these change text,
        // so none create an undo node — but as cursor motion they commit an
        // in-progress coalesced group (decision 16) unless it is held; the
        // next edit snapshots the resulting set as its "before".

        // Replace the whole cursor set with `selections` (each `{ anchor, head,
        // kind? }`), then normalize (sort by head, merge identical). `primary`
        // (1-based) selects the primary, default 1. Reuses the undo-restore path,
        // so every selection gets fresh marks and the old ones are freed.
        methods.add_method(
            "set_selections",
            |lua, this, (selections, primary): (Table, Option<usize>)| {
                let cursors = parse_selections(&selections)?;
                if cursors.is_empty() {
                    return Err(mlua::Error::external(
                        "set_selections requires at least one selection",
                    ));
                }
                let primary = primary
                    .unwrap_or(1)
                    .saturating_sub(1)
                    .min(cursors.len() - 1);
                let snapshot = CursorSnapshot { cursors, primary };
                Self::with_editor_mut(lua, |editor| {
                    check_stale(lua, editor, this.id)?;
                    editor
                        .undo_break_on_motion(this.id)
                        .map_err(mlua::Error::external)?;
                    let (view, buffer) = editor
                        .view_and_buffer_mut(this.id)
                        .ok_or_else(view_closed)?;
                    view.restore(buffer, &snapshot)
                        .map_err(mlua::Error::external)?;
                    view.normalize(buffer);
                    Ok(())
                })
            },
        );

        // Move each cursor `i`'s head to `heads[i]`, leaving its anchor in place
        // (grows/shrinks the selection) — the visual-mode / selection-extend
        // path. `heads` is positional, one offset per cursor in display order.
        methods.add_method("extend", |lua, this, heads: Table| {
            let targets = parse_offsets(&heads)?;
            Self::with_editor_mut(lua, |editor| {
                check_stale(lua, editor, this.id)?;
                editor
                    .undo_break_on_motion(this.id)
                    .map_err(mlua::Error::external)?;
                let (view, buffer) = editor
                    .view_and_buffer_mut(this.id)
                    .ok_or_else(view_closed)?;
                for (i, &target) in targets.iter().enumerate() {
                    if let Some(cursor) = view.get(i) {
                        cursor
                            .extend_to(buffer, target)
                            .map_err(mlua::Error::external)?;
                    }
                }
                view.normalize(buffer);
                Ok(())
            })
        });

        // Collapse every cursor's selection (anchor follows head), keeping all
        // cursors — visual-mode `<esc>`. Contrast `collapse_cursors`, which drops
        // to a single cursor.
        methods.add_method("collapse_selections", |lua, this, ()| {
            Self::with_editor_mut(lua, |editor| {
                editor
                    .undo_break_on_motion(this.id)
                    .map_err(mlua::Error::external)?;
                let (view, buffer) = editor
                    .view_and_buffer_mut(this.id)
                    .ok_or_else(view_closed)?;
                for i in 0..view.cursor_count() {
                    if let Some(cursor) = view.get(i) {
                        cursor.collapse(buffer).map_err(mlua::Error::external)?;
                    }
                }
                view.normalize(buffer);
                Ok(())
            })
        });

        // Designate cursor `index` (1-based, display order) the primary.
        methods.add_method("set_primary", |lua, this, index: usize| {
            Self::with_editor_mut(lua, |editor| {
                let view = editor.view_mut(this.id).ok_or_else(view_closed)?;
                view.set_primary(index.saturating_sub(1))
                    .map_err(mlua::Error::external)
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
                    check_stale(lua, editor, this.id)?;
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
                        .map_err(mlua::Error::external)?;
                    bless_current(lua, editor, this.id);
                    Ok(())
                })
            },
        );

        // The viewport shape (G1-2): 0-based top line (derived from
        // `scroll_top`, the same conversion the render path uses) and the
        // view's row count. Page motions and any package's paging policy are
        // built from this. No setter — scroll intent flows through motions
        // (the G1-1 follow-caret clamp moves `scroll_top` at render time) or
        // `ViewportMoved`, never a direct Lua write.
        methods.add_method("viewport", |lua, this, ()| {
            Self::with_editor(lua, |editor| {
                let view = editor.view(this.id).ok_or_else(view_closed)?;
                let buffer = editor.buffer(view.buffer_id()).ok_or_else(view_closed)?;
                let top_line = buffer.byte_to_line(view.scroll_top()).unwrap_or(0);
                let out = lua.create_table()?;
                out.set("top_line", top_line)?;
                out.set("height", view.viewport_height())?;
                Ok(out)
            })
        });

        methods.add_method("move", |lua, this, direction: String| {
            let motion = Motion::parse(&direction)
                .ok_or_else(|| mlua::Error::external(format!("unknown motion: {direction}")))?;
            Self::with_editor_mut(lua, |editor| {
                // `move` on a closed view is silently a no-op (below), so a
                // failed motion-break is ignored rather than propagated.
                let _ = editor.undo_break_on_motion(this.id);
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

        // Load `path` into the current view's buffer, replacing its content and
        // adopting the file as the save target. Returns `(status)` on success or
        // `(nil, error)` on an environmental failure (Lua convention, DESIGN §9),
        // so the caller repositions the caret only when the load took. Reads
        // synchronously via `fs_err` like `save` — the async atomic path
        // (`iota_core::io`) waits for the async server loop.
        methods.add_method("edit", |lua, this, path: Option<String>| {
            Self::with_editor_mut(lua, |editor| Ok(edit(editor, this.id, path.as_deref())))
        });
    }
}

fn view_closed() -> mlua::Error {
    mlua::Error::external("view closed")
}

/// Parse the optional `{ coalesce = true | ms }` edit option (DESIGN §7).
/// `None` = boundary transaction; `Some(idle)` = coalescing with the given
/// idle break (`None` = never break on time).
fn parse_coalesce(opts: Option<&Table>) -> mlua::Result<Option<Option<Duration>>> {
    let Some(opts) = opts else {
        return Ok(None);
    };
    match opts.get::<mlua::Value>("coalesce")? {
        mlua::Value::Nil | mlua::Value::Boolean(false) => Ok(None),
        mlua::Value::Boolean(true) => Ok(Some(Some(DEFAULT_COALESCE_IDLE))),
        mlua::Value::Integer(ms) if ms >= 0 => {
            Ok(Some(Some(Duration::from_millis(ms.unsigned_abs()))))
        }
        other => Err(mlua::Error::external(format!(
            "invalid coalesce option (expected true or a non-negative millisecond count, got {})",
            other.type_name()
        ))),
    }
}

/// The staleness check (DESIGN §4.2) for view methods taking raw-offset
/// arguments, against the view's buffer.
fn check_stale(lua: &mlua::Lua, editor: &Editor, view_id: ViewId) -> mlua::Result<()> {
    let view = editor.view(view_id).ok_or_else(view_closed)?;
    let buffer = editor.buffer(view.buffer_id()).ok_or_else(view_closed)?;
    stale::check(lua, view.buffer_id(), buffer.version())
}

/// After a mutation that passed its staleness check, accept the post-edit
/// version on the guard: the buffer was provably clean, so the advance is the
/// command's own edit.
fn bless_current(lua: &mlua::Lua, editor: &Editor, view_id: ViewId) {
    if let Some(view) = editor.view(view_id)
        && let Some(buffer) = editor.buffer(view.buffer_id())
    {
        stale::bless(lua, view.buffer_id(), buffer.version());
    }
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

/// Parse a Lua array of selection tables (`{ anchor, head, kind? }`) into
/// [`ResolvedCursor`]s for [`set_selections`].
fn parse_selections(selections: &Table) -> mlua::Result<Vec<ResolvedCursor>> {
    let mut parsed = Vec::new();
    for entry in selections.clone().sequence_values::<Table>() {
        let entry = entry?;
        parsed.push(ResolvedCursor {
            anchor: entry.get("anchor")?,
            head: entry.get("head")?,
            kind: parse_kind(entry.get::<Option<String>>("kind")?.as_deref()),
        });
    }
    Ok(parsed)
}

/// The Lua string name for a cursor kind.
fn kind_str(kind: CursorKind) -> &'static str {
    match kind {
        CursorKind::CharWise => "char",
        CursorKind::LineWise => "line",
        CursorKind::BlockWise => "block",
    }
}

/// Parse a Lua cursor-kind name; anything unrecognized (incl. `nil`) is char-wise.
fn parse_kind(name: Option<&str>) -> CursorKind {
    match name {
        Some("line") => CursorKind::LineWise,
        Some("block") => CursorKind::BlockWise,
        _ => CursorKind::CharWise,
    }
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

/// Load `path` into `view`'s buffer, replacing its content in one transaction
/// and adopting the file (path, encoding, lossy flag). `(Some(status), None)` on
/// success; `(None, Some(error))` on failure so the caller keeps the caret put.
///
/// A missing file is not a failure (G5-2): vim/emacs `:e newfile` binds an
/// empty buffer to the path so the first save creates it. Every other I/O
/// failure (permission denied, is-a-directory, …) still errors and leaves the
/// buffer untouched.
fn edit(editor: &mut Editor, view: ViewId, path: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(path) = path else {
        return (None, Some("no file path (use :e <path>)".to_owned()));
    };
    let (bytes, new_file) = match fs_err::read(path) {
        Ok(bytes) => (bytes, false),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (Vec::new(), true),
        Err(err) => return (None, Some(format!("open failed: {err}"))),
    };
    let encoding = encoding::detect(&bytes);
    let (text, lossy) = encoding::decode(&bytes, encoding);
    let Some(buffer_id) = editor.view(view).map(|v| v.buffer_id()) else {
        return (None, Some("no view to edit".to_owned()));
    };

    // Replace the whole buffer content as one undo node.
    let replaced = editor.transact(view, |view, buffer| {
        let len = buffer.len_bytes();
        let mut ops = Vec::new();
        if len > 0 {
            ops.push(EditOp::Delete { range: 0..len });
        }
        if !text.is_empty() {
            ops.push(EditOp::Insert {
                at: 0,
                text: text.clone(),
            });
        }
        buffer.apply(&ops)?;
        view.normalize(buffer);
        Ok(())
    });
    if let Err(err) = replaced {
        return (None, Some(format!("open failed: {err}")));
    }

    // Metadata (not undoable): the file becomes the save target, and a freshly
    // loaded buffer is unmodified.
    if let Some(buffer) = editor.buffer_mut(buffer_id) {
        buffer.set_file_path(Some(Utf8PathBuf::from(path)));
        buffer.set_encoding(encoding);
        buffer.set_lossy_load(lossy);
        buffer.set_modified(false);
    }
    let status = if new_file {
        format!("\"{path}\" [new file]")
    } else {
        format!("opened {path}")
    };
    (Some(status), None)
}

fn target_offset(editor: &Editor, view: ViewId, motion: Motion) -> Option<usize> {
    let caret = caret(editor, view)?;
    let v = editor.view(view)?;
    let buffer = editor.buffer(v.buffer_id())?;
    match motion {
        Motion::Left => prev_boundary_in(buffer, caret),
        Motion::Right => next_boundary_in(buffer, caret),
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

/// The previous character boundary before `offset` in `buffer`, or `None` at
/// the start.
///
/// At a line start this steps back one byte, assuming a single-byte `\n`; a
/// `\r\n` file would leave a stray `\r`. Good enough for the baseline keymap.
fn prev_boundary_in(buffer: &Buffer, offset: usize) -> Option<usize> {
    if offset == 0 {
        return None;
    }
    let line = buffer.byte_to_line(offset).ok()?;
    let line_start = buffer.line_to_byte(line).ok()?;
    if offset == line_start {
        return Some(offset - 1);
    }
    let prefix = buffer.slice(line_start, offset).ok()?;
    let last = prefix.chars().next_back()?;
    Some(offset - last.len_utf8())
}

/// The next character boundary after `offset` in `buffer`, or `None` at the end.
fn next_boundary_in(buffer: &Buffer, offset: usize) -> Option<usize> {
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
