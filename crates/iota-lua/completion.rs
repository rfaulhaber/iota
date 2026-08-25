//! Completion sessions and the server-painted panel (docs/completion.org).
//!
//! A session is per-view state anchored by a mark at the prefix start (CP-3):
//! the prefix is re-read as `anchor..primary-head` text on every post-segment
//! sweep, so candidates gathered before an edit re-filter against the current
//! prefix instead of going stale. Candidates live Rust-side and cross to Lua
//! only at policy moments (CP-4) — the popup-open keystroke path never enters
//! Lua.
//!
//! CS-1 scope: the session state machine, naive prefix filtering (the CS-2
//! candidate engine replaces it), and panel data for the render pass (CP-1).
//! The panel epoch is the `diag_epoch` shape, view-scoped: bumped on every
//! visible change — including close, so a connection's `RenderState` notices
//! a panel it must erase.

use std::collections::HashMap;

use iota_core::buffer::BufferId;
use iota_core::editor::Editor;
use iota_core::mark::{Bias, MarkId};
use iota_core::view::ViewId;
use mlua::{Lua, Table, UserDataRef};

use crate::view::ViewHandle;

/// Page geometry until CS-2 lands `completion.max_height` / `max_width` as
/// settings (CP-5).
const PANEL_MAX_HEIGHT: usize = 10;
const PANEL_MAX_WIDTH: usize = 60;

struct Candidate {
    label: String,
}

struct Session {
    buffer: BufferId,
    /// Prefix start. Left gravity: text typed at an empty prefix lands after
    /// the mark, growing the prefix.
    anchor: MarkId,
    items: Vec<Candidate>,
    /// Indices into `items` after the prefix filter, in rank order (CS-1:
    /// source order).
    filtered: Vec<usize>,
    /// `None` = browsing not started (CP-6: `<cr>` falls through to newline
    /// until a row is explicitly selected).
    selected: Option<usize>,
    last_prefix: String,
    /// Interned style ids, resolved once at open (the diagnostics-publish
    /// shape): rows, and the selected row.
    style_label: u32,
    style_selected: u32,
}

#[derive(Default)]
struct CompletionState {
    sessions: HashMap<ViewId, Session>,
    /// Per-view panel epoch. Survives its session so the close repaints.
    epochs: HashMap<ViewId, u64>,
}

fn with_state<R>(lua: &Lua, f: impl FnOnce(&mut CompletionState) -> R) -> R {
    if let Some(mut state) = lua.app_data_mut::<CompletionState>() {
        return f(&mut state);
    }
    let mut state = CompletionState::default();
    let result = f(&mut state);
    lua.set_app_data(state);
    result
}

fn bump_epoch(state: &mut CompletionState, view: ViewId) {
    *state.epochs.entry(view).or_insert(0) += 1;
}

/// The view's panel epoch, compared by `RenderState`s to notice a panel
/// change that produced no buffer damage (the `diagnostics::epoch` shape).
pub fn epoch(lua: &Lua, view: ViewId) -> u64 {
    lua.app_data_ref::<CompletionState>()
        .and_then(|state| state.epochs.get(&view).copied())
        .unwrap_or(0)
}

/// Whether `view` has a live session — the Lua `when`-predicate backing.
fn is_active(lua: &Lua, view: ViewId) -> bool {
    lua.app_data_ref::<CompletionState>()
        .is_some_and(|state| state.sessions.contains_key(&view))
}

// ── Panel data for the render pass ───────────────────────────────────

/// One panel as the render pass consumes it: rows of `(text, style id)`
/// spans plus a logical anchor. `iota-lua` does not depend on
/// `iota-protocol`, so the server converts this to the wire `Panel`.
pub struct PanelData {
    pub anchor_line: u64,
    pub anchor_col: u64,
    pub rows: Vec<Vec<(String, u32)>>,
    pub selected: Option<u32>,
}

/// Build `view`'s panel, or `None` when no session is open or the filter
/// currently matches nothing (§9: zero candidates close the panel while the
/// session stays alive). The selection is scrolled into the page and styled
/// in; `selected` is page-relative for clients that can do better than the
/// baked highlight.
pub fn panel(lua: &Lua, view: ViewId) -> Option<PanelData> {
    let state = lua.app_data_ref::<CompletionState>()?;
    let session = state.sessions.get(&view)?;
    if session.filtered.is_empty() {
        return None;
    }
    let (anchor_line, anchor_col) = {
        let editor = lua.app_data_ref::<Editor>()?;
        let buffer = editor.buffer(session.buffer)?;
        let offset = buffer.mark_offset(session.anchor)?;
        let line = buffer.byte_to_line(offset).ok()?;
        let line_start = buffer.line_to_byte(line).ok()?;
        // Grapheme columns approximated by scalar count, as cursor markers do.
        let col = buffer.slice(line_start, offset).ok()?.chars().count() as u64;
        (line as u64, col)
    };

    // Scroll the selection into the page window server-side (CP-1: the
    // client does placement only, never menu scrolling).
    let total = session.filtered.len();
    let height = PANEL_MAX_HEIGHT.min(total);
    let page_start = match session.selected {
        Some(selected) if selected >= height => selected + 1 - height,
        _ => 0,
    }
    .min(total - height);
    let rows = session.filtered[page_start..page_start + height]
        .iter()
        .enumerate()
        .map(|(row, &item)| {
            let selected = session.selected == Some(page_start + row);
            let label: String = session.items[item]
                .label
                .chars()
                .take(PANEL_MAX_WIDTH)
                .collect();
            let style = if selected {
                session.style_selected
            } else {
                session.style_label
            };
            vec![(label, style)]
        })
        .collect();
    Some(PanelData {
        anchor_line,
        anchor_col,
        rows,
        selected: session
            .selected
            .map(|selected| (selected - page_start) as u32),
    })
}

// ── The post-segment sweep ───────────────────────────────────────────

/// What the sweep decided about one session, computed under the editor
/// borrow and applied after it drops.
enum Verdict {
    Close,
    Refilter(String),
    Unchanged,
}

/// The session-liveness sweep (CP-3), run at the end of every attributed
/// segment beside `lsp::note_edits`. With no session it is one map check —
/// the entire keystroke cost of an unused completion framework.
///
/// A session dies when its anchor mark vanished, the caret left the anchor's
/// line or moved before the anchor, or the anchor..head text stopped being a
/// word prefix (a motion, a deletion past the anchor, an edit through the
/// span). Otherwise a changed prefix re-filters and resets the selection.
pub fn sweep(lua: &Lua) {
    let snapshot: Vec<(ViewId, BufferId, MarkId, String)> = {
        let Some(state) = lua.app_data_ref::<CompletionState>() else {
            return;
        };
        if state.sessions.is_empty() {
            return;
        }
        state
            .sessions
            .iter()
            .map(|(&view, s)| (view, s.buffer, s.anchor, s.last_prefix.clone()))
            .collect()
    };

    let mut verdicts: Vec<(ViewId, Verdict)> = Vec::with_capacity(snapshot.len());
    {
        let Some(mut editor) = lua.app_data_mut::<Editor>() else {
            return;
        };
        for (view_id, buffer_id, anchor, last_prefix) in snapshot {
            let verdict = session_verdict(&editor, view_id, buffer_id, anchor, &last_prefix);
            if matches!(verdict, Verdict::Close)
                && let Some(buffer) = editor.buffer_mut(buffer_id)
            {
                buffer.remove_mark(anchor);
            }
            verdicts.push((view_id, verdict));
        }
    }

    with_state(lua, |state| {
        for (view, verdict) in verdicts {
            match verdict {
                Verdict::Unchanged => {}
                Verdict::Close => {
                    state.sessions.remove(&view);
                    bump_epoch(state, view);
                }
                Verdict::Refilter(prefix) => {
                    if let Some(session) = state.sessions.get_mut(&view) {
                        refilter(session, &prefix);
                        bump_epoch(state, view);
                    }
                }
            }
        }
    });
}

fn session_verdict(
    editor: &Editor,
    view_id: ViewId,
    buffer_id: BufferId,
    anchor: MarkId,
    last_prefix: &str,
) -> Verdict {
    let Some(view) = editor.view(view_id) else {
        return Verdict::Close;
    };
    // `:e` swaps the view's buffer wholesale; the session dies with the old one.
    if view.buffer_id() != buffer_id {
        return Verdict::Close;
    }
    let Some(buffer) = editor.buffer(buffer_id) else {
        return Verdict::Close;
    };
    let Some(anchor_offset) = buffer.mark_offset(anchor) else {
        return Verdict::Close;
    };
    let Some(head) = view.primary().head_offset(buffer) else {
        return Verdict::Close;
    };
    if head < anchor_offset {
        return Verdict::Close;
    }
    let (Ok(anchor_line), Ok(head_line)) = (
        buffer.byte_to_line(anchor_offset),
        buffer.byte_to_line(head),
    ) else {
        return Verdict::Close;
    };
    if anchor_line != head_line {
        return Verdict::Close;
    }
    let Ok(prefix) = buffer.slice(anchor_offset, head) else {
        return Verdict::Close;
    };
    if !prefix.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Verdict::Close;
    }
    if prefix == last_prefix {
        Verdict::Unchanged
    } else {
        Verdict::Refilter(prefix.to_string())
    }
}

/// The CS-1 filter: plain prefix match, source order preserved. Selection
/// resets — the rows under it changed identity.
fn refilter(session: &mut Session, prefix: &str) {
    session.filtered = session
        .items
        .iter()
        .enumerate()
        .filter(|(_, c)| c.label.starts_with(prefix))
        .map(|(i, _)| i)
        .collect();
    session.selected = None;
    session.last_prefix = prefix.to_owned();
}

// ── Session operations (the Lua-facing privates) ─────────────────────

/// Free the replaced session's anchor and mint the new one, reading the
/// prefix under the same borrow. `None` on any failure (dead view, offset
/// past the head, out-of-bounds anchor).
fn mint(
    editor: &mut Editor,
    view_id: ViewId,
    anchor_offset: usize,
    old: Option<&Session>,
) -> Option<(BufferId, MarkId, String)> {
    if let Some(old) = old
        && let Some(buffer) = editor.buffer_mut(old.buffer)
    {
        buffer.remove_mark(old.anchor);
    }
    let view = editor.view(view_id)?;
    let buffer_id = view.buffer_id();
    let head = {
        let buffer = editor.buffer(buffer_id)?;
        view.primary().head_offset(buffer)?
    };
    if anchor_offset > head {
        return None;
    }
    let buffer = editor.buffer_mut(buffer_id)?;
    let prefix = buffer.slice(anchor_offset, head).ok()?.to_string();
    let anchor = buffer.create_mark(anchor_offset, Bias::Before).ok()?;
    Some((buffer_id, anchor, prefix))
}

fn open(lua: &Lua, view_id: ViewId, anchor_offset: usize, items: Vec<Candidate>) -> bool {
    // Theme policy is arbitrary Lua and must not observe a held borrow:
    // resolve styles before touching editor or state.
    let style_label = crate::highlight::style_for_group(lua, "completion.label")
        .unwrap_or(None)
        .unwrap_or(0);
    let style_selected = crate::highlight::style_for_group(lua, "completion.selected")
        .unwrap_or(None)
        .unwrap_or(0);

    // At most one session per view (CP-3): a re-trigger replaces, freeing the
    // old anchor before minting the new one.
    let old = with_state(lua, |state| state.sessions.remove(&view_id));
    let had_old = old.is_some();

    let minted = lua
        .app_data_mut::<Editor>()
        .and_then(|mut editor| mint(&mut editor, view_id, anchor_offset, old.as_ref()));

    let opened = minted.and_then(|(buffer_id, anchor, prefix)| {
        let mut session = Session {
            buffer: buffer_id,
            anchor,
            items,
            filtered: Vec::new(),
            selected: None,
            last_prefix: String::new(),
            style_label,
            style_selected,
        };
        refilter(&mut session, &prefix);
        if session.filtered.is_empty() {
            // Nothing to show: free the mark and report failure rather than
            // opening an invisible session.
            if let Some(mut editor) = lua.app_data_mut::<Editor>()
                && let Some(buffer) = editor.buffer_mut(buffer_id)
            {
                buffer.remove_mark(session.anchor);
            }
            None
        } else {
            Some(session)
        }
    });

    let opened_some = opened.is_some();
    if opened_some || had_old {
        // A replaced session's panel must be erased even when the new open
        // failed, so the epoch bumps on either transition.
        with_state(lua, |state| {
            if let Some(session) = opened {
                state.sessions.insert(view_id, session);
            }
            bump_epoch(state, view_id);
        });
    }
    opened_some
}

fn close(lua: &Lua, view_id: ViewId) -> bool {
    let Some(session) = with_state(lua, |state| state.sessions.remove(&view_id)) else {
        return false;
    };
    if let Some(mut editor) = lua.app_data_mut::<Editor>()
        && let Some(buffer) = editor.buffer_mut(session.buffer)
    {
        buffer.remove_mark(session.anchor);
    }
    with_state(lua, |state| bump_epoch(state, view_id));
    true
}

/// Cycle the selection by `delta`, passing through "nothing selected" at
/// either end (CP-6: `None` is a real position — it is how `<cr>` gets back
/// to meaning newline).
fn select(lua: &Lua, view_id: ViewId, delta: i64) -> bool {
    with_state(lua, |state| {
        let Some(session) = state.sessions.get_mut(&view_id) else {
            return false;
        };
        let len = session.filtered.len() as i64;
        if len == 0 {
            return false;
        }
        let position = match session.selected {
            None => {
                if delta >= 0 {
                    (delta - 1).rem_euclid(len + 1)
                } else {
                    (len + delta).rem_euclid(len + 1)
                }
            }
            Some(current) => (current as i64 + delta).rem_euclid(len + 1),
        };
        session.selected = (position < len).then_some(position as usize);
        bump_epoch(state, view_id);
        true
    })
}

fn register_bindings_table(lua: &Lua) -> mlua::Result<Table> {
    let iota: Table = lua.globals().get("iota")?;
    match iota.get::<Option<Table>>("completion")? {
        Some(table) => Ok(table),
        None => {
            let table = lua.create_table()?;
            iota.set("completion", &table)?;
            Ok(table)
        }
    }
}

/// Install the `iota.completion.__*` engine privates. Called from
/// `keymap::install` before `runtime/core/completion.lua` wraps them.
pub fn register_bindings(lua: &Lua) -> mlua::Result<()> {
    let completion = register_bindings_table(lua)?;

    completion.set(
        "__open",
        lua.create_function(
            |lua, (view, anchor_offset, items): (UserDataRef<ViewHandle>, usize, Table)| {
                let view_id = view.view_id();
                drop(view);
                let mut candidates = Vec::new();
                for entry in items.sequence_values::<mlua::Value>() {
                    match entry? {
                        mlua::Value::String(label) => candidates.push(Candidate {
                            label: label.to_string_lossy(),
                        }),
                        mlua::Value::Table(table) => {
                            if let Some(label) = table.get::<Option<String>>("label")? {
                                candidates.push(Candidate { label });
                            }
                        }
                        _ => {}
                    }
                }
                Ok(open(lua, view_id, anchor_offset, candidates))
            },
        )?,
    )?;

    completion.set(
        "__close",
        lua.create_function(|lua, view: UserDataRef<ViewHandle>| {
            let view_id = view.view_id();
            drop(view);
            Ok(close(lua, view_id))
        })?,
    )?;

    completion.set(
        "__select",
        lua.create_function(|lua, (view, delta): (UserDataRef<ViewHandle>, i64)| {
            let view_id = view.view_id();
            drop(view);
            Ok(select(lua, view_id, delta))
        })?,
    )?;

    completion.set(
        "__active",
        lua.create_function(|lua, view: UserDataRef<ViewHandle>| {
            Ok(is_active(lua, view.view_id()))
        })?,
    )?;

    completion.set(
        "__selected",
        lua.create_function(|lua, view: UserDataRef<ViewHandle>| {
            let selected = lua
                .app_data_ref::<CompletionState>()
                .and_then(|state| state.sessions.get(&view.view_id())?.selected);
            // 1-based for Lua; nil = browsing not started.
            Ok(selected.map(|i| i + 1))
        })?,
    )?;

    // The accept handoff (CP-7): the selected label plus the current prefix,
    // read through the anchor mark so it is current by construction. The
    // edit itself is Lua policy (`iota.completion.accept`).
    completion.set(
        "__accept_info",
        lua.create_function(|lua, view: UserDataRef<ViewHandle>| {
            let view_id = view.view_id();
            drop(view);
            let (label, buffer_id, anchor) = {
                let Some(state) = lua.app_data_ref::<CompletionState>() else {
                    return Ok(mlua::Value::Nil);
                };
                let Some(session) = state.sessions.get(&view_id) else {
                    return Ok(mlua::Value::Nil);
                };
                let Some(selected) = session.selected else {
                    return Ok(mlua::Value::Nil);
                };
                let Some(&item) = session.filtered.get(selected) else {
                    return Ok(mlua::Value::Nil);
                };
                (
                    session.items[item].label.clone(),
                    session.buffer,
                    session.anchor,
                )
            };
            let prefix = {
                let Some(editor) = lua.app_data_ref::<Editor>() else {
                    return Ok(mlua::Value::Nil);
                };
                let Some(buffer) = editor.buffer(buffer_id) else {
                    return Ok(mlua::Value::Nil);
                };
                let Some(anchor_offset) = buffer.mark_offset(anchor) else {
                    return Ok(mlua::Value::Nil);
                };
                let Some(head) = editor
                    .view(view_id)
                    .and_then(|view| view.primary().head_offset(buffer))
                else {
                    return Ok(mlua::Value::Nil);
                };
                if head < anchor_offset {
                    return Ok(mlua::Value::Nil);
                }
                match buffer.slice(anchor_offset, head) {
                    Ok(text) => text.to_string(),
                    Err(_) => return Ok(mlua::Value::Nil),
                }
            };
            let info = lua.create_table()?;
            info.set("text", label)?;
            info.set("prefix", prefix)?;
            Ok(mlua::Value::Table(info))
        })?,
    )?;

    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::sync::Arc;

    use tokio::runtime::Handle;

    use super::*;
    use crate::buffer::BufferHandle;
    use crate::command::Dispatcher;
    use crate::runtime::LuaRuntime;
    use crate::scheduler::Scheduler;
    use crate::ui;

    /// A runtime with the full core policy layer, one buffer, and one view,
    /// exposed to Lua as `buf` / `view` (the diagnostics-fixture shape plus
    /// the view the session machinery keys on).
    fn setup(text: &str) -> (LuaRuntime, BufferId, ViewId) {
        let mut editor = Editor::new();
        let id = editor.create_buffer_from_text(text);
        let view = editor.open_view(id).unwrap();
        let runtime = LuaRuntime::new(editor).unwrap();
        ui::install(runtime.lua()).unwrap();
        crate::register::install(runtime.lua()).unwrap();
        let dispatcher = Dispatcher::new(Arc::new(Scheduler::new(Handle::current())));
        dispatcher.install(runtime.lua()).unwrap();
        crate::keymap::install(runtime.lua()).unwrap();
        let globals = runtime.lua().globals();
        globals.set("buf", BufferHandle::new(id)).unwrap();
        globals.set("view", ViewHandle::new(view)).unwrap();
        (runtime, id, view)
    }

    fn panel_labels(lua: &Lua, view: ViewId) -> Vec<String> {
        panel(lua, view)
            .map(|data| {
                data.rows
                    .iter()
                    .map(|row| row.iter().map(|(text, _)| text.as_str()).collect())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn trigger_filters_pages_and_anchors() {
        let (runtime, _, view) = setup("hello help hero x he");
        // Caret to end of buffer, on the "he" prefix.
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        assert_eq!(epoch(runtime.lua(), view), 0);
        runtime
            .exec(
                r#"
                assert(iota.completion.trigger(view))
                assert(iota.completion.active(view))
                assert(iota.completion.selected(view) == nil)
                "#,
            )
            .unwrap();
        assert_eq!(panel_labels(runtime.lua(), view), ["hello", "help", "hero"]);
        let data = panel(runtime.lua(), view).unwrap();
        assert_eq!((data.anchor_line, data.anchor_col), (0, 18));
        assert_eq!(data.selected, None);
        assert!(epoch(runtime.lua(), view) > 0);
    }

    #[tokio::test]
    async fn selection_cycles_through_none_at_either_end() {
        let (runtime, _, view) = setup("hello help he");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(
                r#"
                assert(iota.completion.trigger(view))
                local sel = function() return iota.completion.selected(view) end
                iota.completion.select(view, 1)
                assert(sel() == 1, tostring(sel()))
                iota.completion.select(view, 1)
                assert(sel() == 2, tostring(sel()))
                iota.completion.select(view, 1)
                assert(sel() == nil, tostring(sel()))
                iota.completion.select(view, 1)
                assert(sel() == 1, tostring(sel()))
                iota.completion.select(view, -1)
                assert(sel() == nil, tostring(sel()))
                iota.completion.select(view, -1)
                assert(sel() == 2, tostring(sel()))
                "#,
            )
            .unwrap();
        let data = panel(runtime.lua(), view).unwrap();
        assert_eq!(data.selected, Some(1));
    }

    #[tokio::test]
    async fn sweep_refilters_on_typing_and_kills_on_leaving() {
        let (runtime, _, view) = setup("hello help he");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec("assert(iota.completion.trigger(view)); iota.completion.select(view, 1)")
            .unwrap();
        assert_eq!(panel_labels(runtime.lua(), view), ["hello", "help"]);

        // Typing narrows the prefix; the selection resets — the rows under it
        // changed identity (CP-3).
        runtime.exec("view:insert('l')").unwrap();
        sweep(runtime.lua());
        assert_eq!(panel_labels(runtime.lua(), view), ["hello", "help"]);
        runtime
            .exec("assert(iota.completion.selected(view) == nil)")
            .unwrap();

        // A prefix matching nothing closes the panel but not the session
        // (§9: typing more may match again).
        runtime.exec("view:insert('q')").unwrap();
        sweep(runtime.lua());
        assert!(panel(runtime.lua(), view).is_none());
        runtime
            .exec("assert(iota.completion.active(view))")
            .unwrap();

        // Deleting back re-derives the prefix through the anchor mark.
        runtime.exec("view:delete_backward()").unwrap();
        sweep(runtime.lua());
        assert_eq!(panel_labels(runtime.lua(), view), ["hello", "help"]);

        // The caret leaving the anchor..head span kills the session.
        runtime.exec("view:move('line_start')").unwrap();
        sweep(runtime.lua());
        runtime
            .exec("assert(not iota.completion.active(view))")
            .unwrap();
        assert!(panel(runtime.lua(), view).is_none());
    }

    #[tokio::test]
    async fn sweep_costs_one_map_check_without_a_session() {
        let (runtime, _, view) = setup("hello he");
        // No session: the sweep must not conjure state or bump epochs.
        sweep(runtime.lua());
        assert_eq!(epoch(runtime.lua(), view), 0);
    }

    #[tokio::test]
    async fn accept_replaces_the_prefix_at_every_cursor_as_one_undo_node() {
        let (runtime, id, view) = setup("alpha beta\nal al");
        // Primary after the second "al" (byte 16), a second cursor after the
        // first (byte 13).
        runtime
            .exec("view:apply_operator({}, { 16 }); view:add_cursor(13)")
            .unwrap();
        runtime
            .exec(
                r#"
                assert(iota.completion.trigger(view))
                iota.completion.select(view, 1)
                assert(iota.completion.accept(view))
                assert(buf:text() == "alpha beta\nalpha alpha", buf:text())
                assert(not iota.completion.active(view))
                "#,
            )
            .unwrap();
        // No dangling anchor: the session freed its mark on close.
        {
            let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
            assert!(panel(runtime.lua(), view).is_none());
            drop(editor);
        }
        // One undo node for the whole accept (delete + insert, both cursors).
        runtime
            .exec(
                r#"
                view:undo()
                assert(buf:text() == "alpha beta\nal al", buf:text())
                "#,
            )
            .unwrap();
        let _ = id;
    }

    #[tokio::test]
    async fn trigger_with_no_matching_candidates_opens_nothing() {
        let (runtime, _, view) = setup("xy zz\nqq");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(
                r#"
                assert(not iota.completion.trigger(view))
                assert(not iota.completion.active(view))
                "#,
            )
            .unwrap();
        assert!(panel(runtime.lua(), view).is_none());
    }

    #[tokio::test]
    async fn retrigger_replaces_the_session() {
        let (runtime, id, _view) = setup("hello help he");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        let marks_before = {
            let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
            editor.buffer(id).unwrap().mark_count()
        };
        runtime
            .exec(
                r#"
                assert(iota.completion.trigger(view))
                iota.completion.select(view, 1)
                assert(iota.completion.trigger(view))
                -- The replacement is a fresh session: browsing restarts.
                assert(iota.completion.selected(view) == nil)
                iota.completion.dismiss(view)
                "#,
            )
            .unwrap();
        // Session marks are freed on replace and close alike.
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        assert_eq!(editor.buffer(id).unwrap().mark_count(), marks_before);
    }
}
