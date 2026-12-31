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

use std::collections::HashMap;
use std::time::Duration;

use camino::{Utf8Path, Utf8PathBuf};
use iota_core::buffer::{Buffer, BufferId};
use iota_core::cursor::{CursorKind, CursorSnapshot, ResolvedCursor};
use iota_core::edit::EditOp;
use iota_core::editor::{DEFAULT_COALESCE_IDLE, Editor};
use iota_core::io::{Expected, FileIdentity};
use iota_core::unit::TextUnit;
use iota_core::view::{Overlay, View, ViewId};
use mlua::{IntoLuaMulti, MultiValue, Table, UserData, Value};
use slotmap::Key;

use crate::buffer::parse_unit;
use crate::io_effects;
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

        // The view's buffer as a handle (W1-5). Rust owns the view→buffer
        // mapping, so layout save reads it live instead of caching a pairing
        // in Lua that could rot if views are ever re-pointed.
        methods.add_method("buffer", |lua, this, ()| {
            Self::with_editor(lua, |editor| {
                let view = editor.view(this.id).ok_or_else(view_closed)?;
                Ok(crate::buffer::BufferHandle::new(view.buffer_id()))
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

        // ── Overlays (docs/search.org §5) ─────────────────────────────
        // `spans` is an array of `{ from, to, group }`. Theme groups resolve
        // to interned style ids now, at set time (an unknown group degrades
        // to unpainted, like an unmapped capture); offsets validate against
        // the buffer now; and the overlay is stamped with the buffer version
        // so the render path drops it wholesale once the text moves on.
        methods.add_method(
            "set_overlay",
            |lua, this, (namespace, spans): (String, Table)| {
                let mut entries: Vec<(usize, usize, String)> = Vec::new();
                for value in spans.sequence_values::<Table>() {
                    let t = value?;
                    entries.push((t.get("from")?, t.get("to")?, t.get("group")?));
                }
                // Resolve styles before borrowing the editor: resolution
                // calls Lua policy, which must never run under an app-data
                // borrow (no re-entrant `app_data_mut`).
                let mut styles: HashMap<String, Option<u32>> = HashMap::new();
                let mut resolved = Vec::with_capacity(entries.len());
                for (from, to, group) in entries {
                    let style = match styles.get(&group) {
                        Some(&style) => style,
                        None => {
                            let style = crate::highlight::style_for_group(lua, &group)?;
                            styles.insert(group, style);
                            style
                        }
                    };
                    if let Some(style) = style {
                        resolved.push((from, to, style));
                    }
                }
                Self::with_editor_mut(lua, |editor| {
                    let view = editor.view(this.id).ok_or_else(view_closed)?;
                    let buffer_id = view.buffer_id();
                    let buffer = editor.buffer(buffer_id).ok_or_else(view_closed)?;
                    stale::check(lua, buffer_id, buffer.version())?;
                    let len = buffer.len_bytes();
                    let version = buffer.version();
                    let mut overlay_spans = Vec::with_capacity(resolved.len());
                    for (from, to, style) in resolved {
                        if from > to || to > len {
                            return Err(mlua::Error::external(format!(
                                "overlay span {from}..{to} is invalid (buffer length {len})"
                            )));
                        }
                        if !buffer.is_char_boundary(from) || !buffer.is_char_boundary(to) {
                            return Err(mlua::Error::external(format!(
                                "overlay span {from}..{to} splits a UTF-8 character"
                            )));
                        }
                        overlay_spans.push((from..to, style));
                    }
                    let view = editor.view_mut(this.id).ok_or_else(view_closed)?;
                    view.set_overlay(
                        namespace,
                        Overlay {
                            version,
                            spans: overlay_spans,
                        },
                    );
                    Ok(())
                })
            },
        );

        methods.add_method("clear_overlay", |lua, this, namespace: String| {
            Self::with_editor_mut(lua, |editor| {
                let view = editor.view_mut(this.id).ok_or_else(view_closed)?;
                view.clear_overlay(&namespace);
                Ok(())
            })
        });

        // ── Background scans (docs/search.org §7, SR-5) ───────────────
        // Spawn (or supersede) the whole-buffer background scan for this
        // view's search session; the result lands through
        // `iota.search.__install` and the count echo routes to `client`
        // (the session's `ctx.client`, `nil` for ownerless embeddings).
        // `true` on spawn; a pattern typo is environmental (`nil, err`,
        // like `find_all`); calling without the machinery installed —
        // `iota.search.__sync_max` unset — is a programmer error and
        // raises.
        methods.add_method(
            "search_scan",
            |lua, this, (spec, client): (Table, Option<u64>)| {
                let (spec, range) = crate::buffer::parse_search_spec(&spec)?;
                if range.is_some() {
                    return Err(mlua::Error::external(
                        "in_range is not supported by search_scan (scans are whole-buffer)",
                    ));
                }
                match crate::search_jobs::scan(lua, this.id, spec, client)? {
                    Ok(()) => true.into_lua_multi(lua),
                    Err(err) => crate::buffer::search_failure(lua, err),
                }
            },
        );

        // Drop any in-flight scan: the session left, or a keystroke fell
        // back to the sync path. Harmless when nothing is pending.
        methods.add_method("search_scan_cancel", |lua, this, ()| {
            crate::search_jobs::cancel(lua, this.id);
            Ok(())
        });

        // Insert `text` at *every* caret as one batch / undo node. Right-gravity
        // marks ride each caret to the end of its own inserted text
        // (multiple-cursor-semantics.org §5.2); a single cursor is the len==1 case.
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

        // Delete one unit — a grapheme cluster unless `opts.unit` is "char"
        // (docs/text-units.org TU-2) — before every caret as one batch. Each
        // caret collapses to its deletion start (§5.2); coincident carets merge.
        methods.add_method("delete_backward", |lua, this, opts: Option<Table>| {
            let unit = unit_opt(opts.as_ref())?;
            Self::with_editor_mut(lua, |editor| {
                editor
                    .transact(this.id, |view, buffer| {
                        let ops: Vec<EditOp> = view
                            .cursors()
                            .iter()
                            .filter_map(|c| c.head_offset(buffer))
                            .filter_map(|head| {
                                buffer
                                    .prev_boundary(head, unit)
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

        // Delete one unit at every caret as one batch (the same `opts.unit`).
        methods.add_method("delete_forward", |lua, this, opts: Option<Table>| {
            let unit = unit_opt(opts.as_ref())?;
            Self::with_editor_mut(lua, |editor| {
                editor
                    .transact(this.id, |view, buffer| {
                        let ops: Vec<EditOp> = view
                            .cursors()
                            .iter()
                            .filter_map(|c| c.head_offset(buffer))
                            .filter_map(|head| {
                                buffer
                                    .next_boundary(head, unit)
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

        // Delete the primary caret's whole line, including its terminating
        // newline (or, on the last line, the preceding one) so the line count
        // drops: the line-delete primitive for a package without operators.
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
            let cursors = cursor_rows(lua, &view.resolved_cursors(buffer), view.primary_index())?;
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

        // ── Selection API (keymap-state-mode.org §13.2/§13.3) ─────────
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

        // The operator primitive (multiple-cursor-semantics.org §4.1, §5.2):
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

        // What is on screen (docs/display.org DV-16), in the window of the
        // client whose input is running: its 0-based first line and how many
        // lines it shows. Page motions and any package's paging policy are
        // built from this. `wraps` says whether a line can take several rows,
        // so that the last line shown can be cut off. `next_top_line` is the
        // first line there will be, which differs from `top_line` once a command
        // has moved the caret away or asked for a line since the last render. It
        // can also differ when the line count is from before a page, and is then
        // a guess at where the layout will put the window. A macro's next key
        // finds both where a render would have put them.
        methods.add_method("viewport", |lua, this, ()| {
            let buffer = Self::with_editor(lua, |editor| {
                let view = editor.view(this.id).ok_or_else(view_closed)?;
                Ok(view.buffer_id())
            })?;
            // This can run Lua, so it comes before the editor is borrowed.
            let wraps = crate::display::hints(lua, buffer).wrap;
            Self::with_editor(lua, |editor| {
                let view = editor.view(this.id).ok_or_else(view_closed)?;
                let buffer = editor.buffer(view.buffer_id()).ok_or_else(view_closed)?;
                let top_line = view.top_line(buffer).unwrap_or(0);
                let out = lua.create_table()?;
                out.set("top_line", top_line)?;
                let next = view.next_top_line(buffer).unwrap_or(top_line);
                out.set("next_top_line", next)?;
                out.set("height", view.viewport_height())?;
                out.set("wraps", wraps)?;
                Ok(out)
            })
        });

        // Ask every window on the view to begin at `line`, 0-based and clamped
        // to the lines there are, when it is next drawn. The caret has to be in
        // sight, so from there a window goes on by the least distance that shows
        // it: line 0 with a caret further down puts the caret at the bottom,
        // whatever the window's height (docs/display.org DV-13).
        methods.add_method("show_from", |lua, this, line: i64| {
            Self::with_editor_mut(lua, |editor| {
                let (view, buffer) = editor
                    .view_and_buffer_mut(this.id)
                    .ok_or_else(view_closed)?;
                let line = usize::try_from(line).unwrap_or(0);
                view.show_from(buffer, line).map_err(mlua::Error::external)
            })
        });

        // Move the primary caret one step in `direction`; `opts.unit` picks the
        // horizontal step and the boundary a vertical step floors to
        // (docs/text-units.org TU-2, TU-3). Returns whether the caret moved,
        // which is what ends a counted loop at the edge of the text.
        methods.add_method(
            "move",
            |lua, this, (direction, opts): (String, Option<Table>)| {
                let motion = Motion::parse(&direction)
                    .ok_or_else(|| mlua::Error::external(format!("unknown motion: {direction}")))?;
                let unit = unit_opt(opts.as_ref())?;
                Self::with_editor_mut(lua, |editor| {
                    // `move` on a closed view is silently a no-op (below), so a
                    // failed motion-break is ignored rather than propagated.
                    let _ = editor.undo_break_on_motion(this.id);
                    let Some(target) = target_offset(editor, this.id, motion, unit) else {
                        return Ok(false);
                    };
                    let Some((view, buffer)) = editor.view_and_buffer_mut(this.id) else {
                        return Ok(false);
                    };
                    let moved = view.primary().head_offset(buffer) != Some(target);
                    view.primary()
                        .move_to(buffer, target)
                        .map_err(mlua::Error::external)?;
                    Ok(moved)
                })
            },
        );

        // ── File IO primitives (async-loop.org §8) ────────────────────
        // Granular, synchronous, main-thread halves of the save/open effects.
        // Lua's `iota.io.*` shims stage here, yield the `io` effect, and apply
        // here on resume; the atomic write / read runs in between, off-thread.

        // Stage a save (AL2-3) to the buffer's own file, or to `path` when
        // that names another: see `prepare_save`. Returns the token, or
        // `nil, { code, message }` on refusal.
        //
        // `opts` relaxes the changed-on-disk and read-only checks
        // (docs/async-loop.org §8.5, `parse_consent`); without it the write
        // expects the file the buffer recorded, or none where it recorded none
        // (F1-1).
        methods.add_method(
            "stage_save",
            |lua, this, (path, opts): (Option<String>, Option<Table>)| {
                let consent = parse_consent(opts.as_ref())?;
                let prepared = Self::with_editor(lua, |editor| {
                    let id = editor
                        .view(this.id)
                        .map(|v| v.buffer_id())
                        .ok_or_else(view_closed)?;
                    let buffer = editor.buffer(id).ok_or_else(view_closed)?;
                    Ok(prepare_save(id, buffer, path.as_deref(), consent))
                })?;
                stage_prepared(lua, prepared)
            },
        );

        // `_this` is unused: the token names its own buffer.
        methods.add_method("commit_save", |lua, _this, token: u64| {
            commit_save(lua, token)
        });

        // Register intent to open `path` (AL2-4). The only failure a closed view.
        methods.add_method("stage_read", |lua, this, path: String| {
            Self::with_editor(lua, |editor| {
                editor.view(this.id).map(|_| ()).ok_or_else(view_closed)
            })?;
            io_effects::stage_read(lua, Utf8PathBuf::from(path))
        });

        // Apply a completed open (AL2-4): replace the buffer content in one undo
        // node, adopt path/encoding/lossy, clear `modified`, and return the open
        // status. Mirrors the old synchronous `edit` free fn's tail verbatim.
        methods.add_method("apply_load", |lua, this, token: u64| {
            let Some(loaded) = io_effects::consume_loaded(lua, token) else {
                return io_refusal(
                    lua,
                    "stale_token",
                    "no loaded file for this token".to_owned(),
                );
            };
            let io_effects::LoadedFile {
                path,
                text,
                encoding: file_encoding,
                lossy,
                identity,
                new_file,
            } = loaded;
            let outcome = Self::with_editor_mut(lua, |editor| {
                let Some(buffer_id) = editor.view(this.id).map(|v| v.buffer_id()) else {
                    return Ok(Err(("no_view", "no view to edit".to_owned())));
                };
                let fresh = editor
                    .buffer(buffer_id)
                    .is_some_and(|b| b.len_bytes() == 0 && !b.has_undo_history());
                // Replace the whole buffer content as one undo node.
                let replaced = editor.transact(this.id, |view, buffer| {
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
                    buffer.record_load(file_encoding, lossy);
                    view.normalize(buffer);
                    Ok(())
                });
                if let Err(err) = replaced {
                    return Ok(Err(("io_apply", format!("open failed: {err}"))));
                }
                // The rest is about the file, not the text, so no undo touches
                // it: the file becomes the save target, and
                // a freshly loaded buffer is unmodified. A missing file loaded
                // empty still adopts its path so the first save creates it (G5-2).
                if let Some(buffer) = editor.buffer_mut(buffer_id) {
                    // A load into a fresh buffer — empty and never edited:
                    // the scratch buffer the editor starts with, or one an
                    // open just created — is the base state, not an undo
                    // step, so `u` has nothing to undo rather than emptying
                    // the file (vim's rule). A load over history — a
                    // reload, a recovery, an open over typed text — stays
                    // the one undo node docs/workspaces_sessions.org
                    // promises, so undo returns the previous text.
                    if fresh {
                        buffer.clear_undo_history();
                    }
                    buffer.set_file_path(Some(path.clone()));
                    buffer.set_disk_identity(identity);
                    buffer.set_modified(false);
                }
                let status = if new_file {
                    format!("\"{path}\" [new file]")
                } else {
                    format!("opened {path}")
                };
                Ok(Ok(status))
            })?;
            match outcome {
                Ok(status) => status.into_lua_multi(lua),
                Err((code, message)) => io_refusal(lua, code, message),
            }
        });
    }
}

/// What the user has agreed a save may replace, beyond the file the buffer
/// recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Consent {
    /// Nothing: a file that changed, or that is read-only, is refused.
    None,
    /// `opts.seen`: the file an earlier attempt was refused over. A question
    /// waits as long as a person does, so the answer covers that file and not
    /// one written since.
    Seen(FileIdentity),
    /// `opts.force`: whatever is there (F1-5).
    Any,
}

/// The [`Consent`] in a `stage_save`'s options.
pub(crate) fn parse_consent(opts: Option<&Table>) -> mlua::Result<Consent> {
    let Some(opts) = opts else {
        return Ok(Consent::None);
    };
    if opts.get::<Option<bool>>("force")?.unwrap_or(false) {
        return Ok(Consent::Any);
    }
    match opts.get::<Option<String>>("seen")? {
        None => Ok(Consent::None),
        Some(seen) => FileIdentity::from_header(&seen)
            .map(Consent::Seen)
            .ok_or_else(|| {
                mlua::Error::external("save: opts.seen must be the `seen` of a refused save")
            }),
    }
}

/// Whether `path` is a re-spelling of the file `buffer` already names —
/// `./a.txt` for `a.txt`, or a way there through a symlinked directory — rather
/// than a save-as. Only a different target is expected to be absent (F1-1) and
/// rebinds the buffer. A link to the file is a different target: the two are
/// separate directory entries, and a save to either says which it means.
fn names_the_same_file(buffer: &Buffer, path: &str) -> bool {
    buffer.file_path().is_some_and(|current| {
        let (own, given) = (
            io_effects::resolve_path(current.as_str()),
            io_effects::resolve_path(path),
        );
        own == given || io_effects::same_entry(&own, &given)
    })
}

/// A save of `buffer` to its own file, or to `target` when that names another
/// one, ready to stage; or the refusal's code and message. The buffer is only
/// read: a save-as changes its path in [`commit_save`], so a save that is
/// refused, fails or is declined leaves it as it was.
///
/// The snapshot and version are read under one borrow so they describe the
/// same instant: the commit compares `version`, not bytes, so the version at
/// snapshot time is the whole staleness contract. Materializing and encoding
/// the snapshot happens in the background job, off the keystroke path (AL2-3).
pub(crate) fn prepare_save(
    id: BufferId,
    buffer: &Buffer,
    target: Option<&str>,
    consent: Consent,
) -> Result<io_effects::SaveRequest, (&'static str, String)> {
    if buffer.is_lossy_load() {
        return Err((
            "lossy_load",
            "refusing to save a lossy-loaded buffer".to_owned(),
        ));
    }
    let own = buffer.file_path().map(Utf8Path::to_owned);
    let elsewhere = target.filter(|target| !names_the_same_file(buffer, target));
    let (path, binding, recorded) = match (elsewhere, own) {
        // The recorded identity is the old file's, so a save-as expects
        // nothing at its target: a file there is a conflict.
        (Some(target), from) => (
            Utf8PathBuf::from(target),
            io_effects::Binding::Adopt { from },
            None,
        ),
        (None, Some(own)) => (own, io_effects::Binding::Own, buffer.disk_identity()),
        (None, None) => return Err(("no_path", "buffer has no file path".to_owned())),
    };
    Ok(io_effects::SaveRequest {
        buffer: id,
        path,
        binding,
        version: buffer.version(),
        content: io_effects::PendingContent::Snapshot {
            store: buffer.snapshot_store(),
            encoding: buffer.encoding(),
        },
        expected: match consent {
            Consent::None => Expected::of(recorded),
            Consent::Seen(file) => Expected::Agreed(file),
            Consent::Any => Expected::Any,
        },
    })
}

/// Register a prepared save: its token, or the refusal.
pub(crate) fn stage_prepared(
    lua: &mlua::Lua,
    prepared: Result<io_effects::SaveRequest, (&'static str, String)>,
) -> mlua::Result<MultiValue> {
    match prepared {
        Err((code, message)) => io_refusal(lua, code, message),
        Ok(request) => match io_effects::stage_save(lua, request)? {
            Some(token) => token.into_lua_multi(lua),
            None => io_refusal(
                lua,
                "save_in_flight",
                "a save to this path is already in progress".to_owned(),
            ),
        },
    }
}

/// Commit a completed save (AL2-3) on the resumed segment, and return its
/// status.
pub(crate) fn commit_save(lua: &mlua::Lua, token: u64) -> mlua::Result<MultiValue> {
    let Some(staged) = io_effects::consume_write(lua, token) else {
        return io_refusal(
            lua,
            "stale_token",
            "no staged write for this token".to_owned(),
        );
    };
    let mut editor = lua
        .app_data_mut::<Editor>()
        .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
    let Some(buffer) = editor.buffer_mut(staged.buffer) else {
        return io_refusal(lua, "no_buffer", "buffer closed".to_owned());
    };
    settle_landed(buffer, &staged);
    format!("wrote {}", staged.path).into_lua_multi(lua)
}

/// What a landed write means for its buffer. `modified` clears only if the
/// version is the one that was staged: an edit since leaves the disk behind
/// the buffer. A save-as adopts its path here, unless the buffer was bound to
/// yet another file meanwhile; then the write was a copy, and says nothing
/// about the file the buffer names now.
fn settle_landed(buffer: &mut Buffer, staged: &io_effects::StagedWrite) {
    let current = buffer.version() == staged.version;
    if let io_effects::Binding::Adopt { from } = &staged.binding {
        if buffer.file_path() != from.as_deref() {
            return;
        }
        buffer.set_file_path(Some(staged.path.clone()));
        // A reload of the old file mid-write leaves the buffer clean against
        // that file, not against this one.
        if !current {
            buffer.set_modified(true);
        }
    }
    if buffer.file_path() != Some(staged.path.as_path()) {
        return;
    }
    record_landed(buffer, staged);
    if current {
        buffer.set_modified(false);
    }
}

/// Record on `buffer` what a completed write landed (F1-1) — whether or not
/// the version gate clears `modified`, since the disk now holds it. A buffer
/// re-bound to another path mid-write keeps describing its own file.
pub(crate) fn record_landed(buffer: &mut Buffer, staged: &io_effects::StagedWrite) {
    if let Some(identity) = staged.identity
        && buffer.file_path() == Some(staged.path.as_path())
    {
        buffer.set_disk_identity(Some(identity));
    }
}

/// Build the `nil, { code, message }` environmental-failure return (DESIGN §9)
/// shared by the file-IO primitives.
pub(crate) fn io_refusal(lua: &mlua::Lua, code: &str, message: String) -> mlua::Result<MultiValue> {
    let table = lua.create_table()?;
    table.set("code", code)?;
    table.set("message", message)?;
    (Value::Nil, table).into_lua_multi(lua)
}

/// What a view was showing when the server destroyed it: its buffer's path
/// and its resolved cursors, read before [`Editor::close_view`] frees the
/// marks they hang on (workspaces_sessions.org WS-11).
#[derive(Debug, Clone)]
pub struct ViewSnapshot {
    path: Option<String>,
    cursors: Vec<ResolvedCursor>,
    primary: usize,
}

impl ViewSnapshot {
    /// Capture `view` from `editor`. `None` for a view that is already gone,
    /// whose buffer is gone, or that has no resolvable cursor: there is no
    /// position to remember.
    pub fn capture(editor: &Editor, view: ViewId) -> Option<Self> {
        let view = editor.view(view)?;
        let buffer = editor.buffer(view.buffer_id())?;
        let cursors = view.resolved_cursors(buffer);
        if cursors.is_empty() {
            return None;
        }
        Some(Self {
            path: buffer.file_path().map(|path| path.to_string()),
            cursors,
            primary: view.primary_index(),
        })
    }

    fn to_table(&self, lua: &mlua::Lua) -> mlua::Result<Table> {
        let table = lua.create_table()?;
        table.set("path", self.path.as_deref())?;
        table.set("cursors", cursor_rows(lua, &self.cursors, self.primary)?)?;
        Ok(table)
    }
}

/// Fire the typed `view-closed` event for a view the editor has just
/// destroyed. A view id is a table key all over the Lua layer — command-line
/// entries, per-view session bookkeeping — and `Editor::close_view` is
/// invisible from up there, so this is the seam that lets those tables
/// shrink. Hook policy being absent (headless embeddings) is fine, and a
/// broken subscriber must not take the teardown down with it.
///
/// Runs Lua: the caller must hold no `app_data` borrow.
pub fn notify_view_closed(lua: &mlua::Lua, view: ViewId) {
    notify_view_closed_with(lua, view, None);
}

/// Tell the window module that the server put `client` in front of `view` alone
/// (`iota.window.__seed`).
pub fn seed_windows(lua: &mlua::Lua, client: u64, view: ViewId) {
    let seeded = lua
        .load("iota.window.__seed(...)")
        .set_name("=seed-windows")
        .call::<()>((client, ViewHandle::new(view)));
    if let Err(err) = seeded {
        log::warn!("cannot seed the windows of client {client}: {err}");
    }
}

/// Have the windows that show `buffer`, which is about to close, show something
/// else (`iota.window.__closing`). A runtime without the window module has none.
///
/// Runs Lua: the caller must hold no `app_data` borrow.
pub(crate) fn leave_buffer(lua: &mlua::Lua, buffer: BufferId) -> mlua::Result<()> {
    let window = lua
        .globals()
        .get::<Table>("iota")
        .and_then(|iota| iota.get::<Table>("window"));
    let Ok(window) = window else {
        return Ok(());
    };
    let Some(leave) = window.get::<Option<mlua::Function>>("__closing")? else {
        return Ok(());
    };
    leave.call(crate::buffer::BufferHandle::new(buffer))
}

/// [`notify_view_closed`] with the view's last position as `payload.snapshot`
/// (`{ path, cursors }`, the cursors in `view:cursors()`'s row shape). The
/// field is absent for `None`.
pub fn notify_view_closed_with(lua: &mlua::Lua, view: ViewId, snapshot: Option<ViewSnapshot>) {
    let run = lua
        .globals()
        .get::<Table>("iota")
        .and_then(|iota| iota.get::<Table>("hook"))
        .and_then(|hook| hook.get::<mlua::Function>("run"));
    let Ok(run) = run else {
        return;
    };
    let fired = lua.create_table().and_then(|payload| {
        payload.set("view", lua.create_userdata(ViewHandle::new(view))?)?;
        if let Some(snapshot) = &snapshot {
            payload.set("snapshot", snapshot.to_table(lua)?)?;
        }
        run.call::<()>(("view-closed", payload))
    });
    if let Err(err) = fired {
        log::warn!("view-closed hook failed: {err}");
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

/// The cursor rows `view:cursors()` returns and a `view-closed` snapshot
/// carries: `{ anchor, head, kind, primary }` each, `primary` marking the row
/// at index `primary`.
fn cursor_rows(lua: &mlua::Lua, cursors: &[ResolvedCursor], primary: usize) -> mlua::Result<Table> {
    let rows = lua.create_table()?;
    for (i, resolved) in cursors.iter().enumerate() {
        let entry = lua.create_table()?;
        entry.set("anchor", resolved.anchor)?;
        entry.set("head", resolved.head)?;
        entry.set("kind", kind_str(resolved.kind))?;
        entry.set("primary", i == primary)?;
        rows.set(i + 1, entry)?;
    }
    Ok(rows)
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

fn target_offset(editor: &Editor, view: ViewId, motion: Motion, unit: TextUnit) -> Option<usize> {
    let caret = caret(editor, view)?;
    let v = editor.view(view)?;
    let buffer = editor.buffer(v.buffer_id())?;
    match motion {
        Motion::Left => buffer.prev_boundary(caret, unit),
        Motion::Right => buffer.next_boundary(caret, unit),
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
        Motion::Up => vertical(buffer, caret, false, unit),
        Motion::Down => vertical(buffer, caret, true, unit),
    }
}

/// Parse the optional `{ unit = "grapheme" | "char" }` motion/delete option
/// (docs/text-units.org TU-2); absent means the grapheme cluster.
fn unit_opt(opts: Option<&Table>) -> mlua::Result<TextUnit> {
    let Some(opts) = opts else {
        return Ok(TextUnit::default());
    };
    let unit: Option<String> = opts.get("unit")?;
    parse_unit(unit.as_deref())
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

/// Vertical motion that preserves the byte column, clamped to the target
/// line's content and floored to a boundary in `unit` (docs/text-units.org
/// TU-3) so the caret never rests inside a scalar or a cluster. The line start
/// and its content end are always boundaries, so the floor stays on the line.
fn vertical(buffer: &Buffer, caret: usize, down: bool, unit: TextUnit) -> Option<usize> {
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
    let start = buffer.line_to_byte(target_line).ok()?;
    let content = buffer.line_content_len_bytes(target_line).ok()?;
    Some(buffer.snap_to_boundary(start + col.min(content), unit))
}
