//! Completion sessions and the server-painted panel (docs/completion.org).
//!
//! A session is per-view state anchored by a mark at the prefix start (CP-3):
//! the prefix is re-read as `anchor..primary-head` text on every post-segment
//! sweep, so candidates gathered before an edit re-filter against the current
//! prefix instead of going stale. Candidates live in the Rust-side
//! [`CandidateStore`] (CP-4) and cross to Lua only at policy moments — the
//! popup-open keystroke path never enters Lua.
//!
//! CS-2 scope: the store-backed engine (fuzzy rank, match-position
//! highlighting, kind/detail columns, the `(clipped)` footer), panel geometry
//! from the `completion.max_*` settings snapshotted at open, the
//! state-transition death condition, and the auto-trigger consult (CP-5) —
//! gated on an engine-cached flag so an unconfigured editor's sweep stays one
//! map check and one bool.
//!
//! The panel epoch is the `diag_epoch` shape, view-scoped: bumped on every
//! visible change — including close, so a connection's `RenderState` notices
//! a panel it must erase.

use std::collections::{HashMap, HashSet};

use iota_core::buffer::BufferId;
use iota_core::completion::{Candidate, CandidateStore};
use iota_core::editor::Editor;
use iota_core::mark::{Bias, MarkId};
use iota_core::view::ViewId;
use mlua::{Function, Lua, Table, UserDataRef};

use crate::view::ViewHandle;

/// Engine fallbacks when `__open` receives no geometry — the same numbers as
/// the `completion.max_height` / `completion.max_width` setting defaults.
const DEFAULT_PANEL_HEIGHT: usize = 10;
const DEFAULT_PANEL_WIDTH: usize = 60;

/// Interned style ids for the panel's paint groups, resolved once at open
/// (the diagnostics-publish shape).
struct PanelStyles {
    label: u32,
    selected: u32,
    matched: u32,
    kind: u32,
    detail: u32,
}

struct Session {
    buffer: BufferId,
    /// Prefix start. Left gravity: text typed at an empty prefix lands after
    /// the mark, growing the prefix.
    anchor: MarkId,
    store: CandidateStore,
    /// Index into the store's ranked view. `None` = browsing not started
    /// (CP-6: `<cr>` falls through to newline until a row is explicitly
    /// selected).
    selected: Option<usize>,
    last_prefix: String,
    /// The view's editing state at open: a transition kills the session
    /// (CP-3 — leaving insert means the user stopped completing).
    state_name: String,
    /// S-12 supersession (CP-2/CS-3): a parked source's batch installs only
    /// while its generation matches — a batch gathered for a session that
    /// died or was replaced is dropped at this seam.
    generation: u64,
    /// Some source's last batch said `isIncomplete` (CP-9): a prefix change
    /// asks the Lua policy layer to re-query instead of trusting the local
    /// re-filter.
    incomplete: bool,
    /// Panel geometry, snapshotted from the `completion.max_*` settings at
    /// open; a mid-session settings change applies from the next session.
    max_height: usize,
    max_width: usize,
    styles: PanelStyles,
}

#[derive(Default)]
struct CompletionState {
    sessions: HashMap<ViewId, Session>,
    /// Session generation mint — never reused, so a stale install can never
    /// collide with a successor session on the same view.
    next_generation: u64,
    /// Per-view panel epoch. Survives its session so the close repaints.
    epochs: HashMap<ViewId, u64>,
    /// Whether `completion.auto` is enabled at *any* settings scope — the
    /// Lua-maintained cache (`__set_auto`) that keeps the per-keystroke auto
    /// gate out of Lua. A coarse superset: the consult re-resolves the
    /// setting at the acting buffer.
    auto_enabled: bool,
    /// Last observed `(buffer, version, len)` per view, tracked only while
    /// auto is enabled: "this segment self-inserted" is approximated as the
    /// version advancing while the text grew.
    auto_seen: HashMap<ViewId, (BufferId, u64, usize)>,
    /// Views whose session was explicitly closed this segment (accept,
    /// dismiss): the closing edit must not instantly re-open the menu.
    auto_suppressed: HashSet<ViewId>,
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

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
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

/// Append `text` to the row within the char budget, merging into the
/// previous span when the style repeats.
fn push_span(spans: &mut Vec<(String, u32)>, text: &str, style: u32, budget: &mut usize) {
    if *budget == 0 || text.is_empty() {
        return;
    }
    let clipped: String = text.chars().take(*budget).collect();
    *budget -= clipped.chars().count();
    match spans.last_mut() {
        Some((last, last_style)) if *last_style == style => last.push_str(&clipped),
        _ => spans.push((clipped, style)),
    }
}

/// One panel row: the label with matched characters styled apart (the bold
/// run), then the kind and detail columns when the candidate carries them.
/// A selected row is painted whole in the selection style — the baked
/// highlight (CP-1), with `PanelData::selected` for clients that can do
/// better.
fn build_row(
    candidate: &Candidate,
    positions: &[u32],
    selected: bool,
    styles: &PanelStyles,
    max_width: usize,
) -> Vec<(String, u32)> {
    let (label_style, matched_style, kind_style, detail_style) = if selected {
        (
            styles.selected,
            styles.selected,
            styles.selected,
            styles.selected,
        )
    } else {
        (styles.label, styles.matched, styles.kind, styles.detail)
    };
    let mut spans = Vec::new();
    let mut budget = max_width;
    let mut run = String::new();
    let mut run_matched = false;
    for (i, c) in candidate.label.chars().enumerate() {
        let matched = positions.binary_search(&(i as u32)).is_ok();
        if matched != run_matched && !run.is_empty() {
            let style = if run_matched {
                matched_style
            } else {
                label_style
            };
            push_span(&mut spans, &run, style, &mut budget);
            run.clear();
        }
        run_matched = matched;
        run.push(c);
    }
    if !run.is_empty() {
        let style = if run_matched {
            matched_style
        } else {
            label_style
        };
        push_span(&mut spans, &run, style, &mut budget);
    }
    if let Some(kind) = &candidate.kind {
        push_span(&mut spans, &format!(" {kind}"), kind_style, &mut budget);
    }
    if let Some(detail) = &candidate.detail {
        push_span(&mut spans, &format!(" {detail}"), detail_style, &mut budget);
    }
    spans
}

/// Build `view`'s panel, or `None` when no session is open or the filter
/// currently matches nothing (§9: zero candidates close the panel while the
/// session stays alive). The selection is scrolled into the page and styled
/// in; `selected` is page-relative for clients that can do better than the
/// baked highlight. Takes the state borrow mutably because match positions
/// for the visible rows are extracted on demand (the CP-4 split: score per
/// keystroke, indices per repaint).
pub fn panel(lua: &Lua, view: ViewId) -> Option<PanelData> {
    let mut state = lua.app_data_mut::<CompletionState>()?;
    let session = state.sessions.get_mut(&view)?;
    let total = session.store.ranked().len();
    if total == 0 {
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
    let height = session.max_height.min(total);
    let page_start = match session.selected {
        Some(selected) if selected >= height => selected + 1 - height,
        _ => 0,
    }
    .min(total - height);
    let page: Vec<(usize, bool)> = session.store.ranked()[page_start..page_start + height]
        .iter()
        .enumerate()
        .map(|(row, entry)| (entry.item, session.selected == Some(page_start + row)))
        .collect();
    let mut rows = Vec::with_capacity(height + 1);
    for (item, selected) in page {
        // The baked highlight replaces the bold run on the selected row, so
        // its positions are never needed.
        let positions = if selected {
            Vec::new()
        } else {
            session.store.match_positions(item)
        };
        let candidate = session.store.candidate(item)?;
        rows.push(build_row(
            candidate,
            &positions,
            selected,
            &session.styles,
            session.max_width,
        ));
    }
    if session.store.clipped() {
        // §9 cap overflow: the footer says so — a silently partial menu
        // would be a lie (the DIAGNOSTIC_CAP convention).
        rows.push(vec![("(clipped)".to_owned(), session.styles.detail)]);
    }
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

/// One live session's identity, snapshotted out of the state borrow so the
/// verdict pass can hold the editor instead.
struct SessionProbe {
    view: ViewId,
    buffer: BufferId,
    anchor: MarkId,
    last_prefix: String,
    state_name: String,
}

/// The session-liveness sweep (CP-3), run at the end of every attributed
/// segment beside `lsp::note_edits`. `acting` is the view the segment's
/// input went to, when the server knows one — the only view the CP-5 auto
/// consult may fire for. With no session and auto off this is one map check
/// and one bool — the entire keystroke cost of an unused completion
/// framework.
///
/// A session dies when its anchor mark vanished, the caret left the anchor's
/// line or moved before the anchor, the view's editing state changed, or the
/// anchor..head text stopped being a word prefix (a motion, a deletion past
/// the anchor, an edit through the span). Otherwise a changed prefix
/// re-filters and resets the selection.
pub fn sweep(lua: &Lua, acting: Option<ViewId>) {
    let (probes, auto_enabled) = {
        let Some(state) = lua.app_data_ref::<CompletionState>() else {
            return;
        };
        if state.sessions.is_empty() && !state.auto_enabled {
            return;
        }
        let probes: Vec<SessionProbe> = state
            .sessions
            .iter()
            .map(|(&view, s)| SessionProbe {
                view,
                buffer: s.buffer,
                anchor: s.anchor,
                last_prefix: s.last_prefix.clone(),
                state_name: s.state_name.clone(),
            })
            .collect();
        (probes, state.auto_enabled)
    };

    if !probes.is_empty() {
        let mut verdicts: Vec<(ViewId, Verdict)> = Vec::with_capacity(probes.len());
        {
            let Some(mut editor) = lua.app_data_mut::<Editor>() else {
                return;
            };
            for probe in probes {
                let verdict = session_verdict(&editor, &probe);
                if matches!(verdict, Verdict::Close)
                    && let Some(buffer) = editor.buffer_mut(probe.buffer)
                {
                    buffer.remove_mark(probe.anchor);
                }
                verdicts.push((probe.view, verdict));
            }
        }

        let requery: Vec<ViewId> = with_state(lua, |state| {
            let mut requery = Vec::new();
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
                            let incomplete = session.incomplete;
                            bump_epoch(state, view);
                            if incomplete {
                                requery.push(view);
                            }
                        }
                    }
                }
            }
            requery
        });
        // An isIncomplete source cannot be trusted to local re-filtering
        // (CP-9): one bounded policy call per moved prefix asks Lua to
        // re-consult it. Error-isolated like the auto consult (E-1).
        for view_id in requery {
            let func = lua
                .globals()
                .get::<Table>("iota")
                .and_then(|iota| iota.get::<Table>("completion"))
                .and_then(|completion| completion.get::<Function>("__requery"));
            if let Ok(func) = func
                && let Err(err) = func.call::<()>(ViewHandle::new(view_id))
            {
                log::warn!("completion: requery failed: {err}");
            }
        }
    }

    // The auto-trigger consult (CP-5): at most one bounded policy call into
    // Lua, only for the acting view, only on a segment that grew its buffer.
    if auto_enabled
        && let Some(view_id) = acting
        && auto_should_consult(lua, view_id)
    {
        auto_consult(lua, view_id);
    }
}

/// The Lua-free half of the CP-5 auto gate: track the acting view's buffer
/// `(identity, version, len)` and report whether this segment looks like
/// self-insertion — the version advanced while the text grew — on a view
/// with no session and no explicit close this segment. The first observation
/// of a view is baseline only, so enabling auto mid-flight never fires on a
/// stale delta.
fn auto_should_consult(lua: &Lua, view_id: ViewId) -> bool {
    let now = {
        let Some(editor) = lua.app_data_ref::<Editor>() else {
            return false;
        };
        editor.view(view_id).and_then(|view| {
            let buffer_id = view.buffer_id();
            editor
                .buffer(buffer_id)
                .map(|buffer| (buffer_id, buffer.version(), buffer.len_bytes()))
        })
    };
    with_state(lua, |state| {
        let suppressed = state.auto_suppressed.remove(&view_id);
        let Some(now) = now else {
            state.auto_seen.remove(&view_id);
            return false;
        };
        let before = state.auto_seen.insert(view_id, now);
        if suppressed || state.sessions.contains_key(&view_id) {
            return false;
        }
        matches!(
            before,
            Some((buffer, version, len))
                if buffer == now.0 && version != now.1 && len < now.2
        )
    })
}

/// The bounded policy call (CP-5): `iota.completion.__auto_consult` resolves
/// `completion.auto` / `auto_min_chars` / source trigger characters at the
/// acting buffer and calls `trigger` when they say so. Error-isolated like a
/// hook (E-1); absent policy (a bare runtime) is a no-op.
fn auto_consult(lua: &Lua, view_id: ViewId) {
    let func = lua
        .globals()
        .get::<Table>("iota")
        .and_then(|iota| iota.get::<Table>("completion"))
        .and_then(|completion| completion.get::<Function>("__auto_consult"));
    if let Ok(func) = func
        && let Err(err) = func.call::<()>(ViewHandle::new(view_id))
    {
        log::warn!("completion: auto consult failed: {err}");
    }
}

fn session_verdict(editor: &Editor, probe: &SessionProbe) -> Verdict {
    let Some(view) = editor.view(probe.view) else {
        return Verdict::Close;
    };
    // `:e` swaps the view's buffer wholesale; the session dies with the old one.
    if view.buffer_id() != probe.buffer {
        return Verdict::Close;
    }
    // A state transition means the user left the editing posture the session
    // opened in (CP-3) — modal packages exit insert, the session follows.
    if view.state() != probe.state_name {
        return Verdict::Close;
    }
    let Some(buffer) = editor.buffer(probe.buffer) else {
        return Verdict::Close;
    };
    let Some(anchor_offset) = buffer.mark_offset(probe.anchor) else {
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
    if !prefix.chars().all(is_word_char) {
        return Verdict::Close;
    }
    if prefix == probe.last_prefix {
        Verdict::Unchanged
    } else {
        Verdict::Refilter(prefix)
    }
}

/// Re-rank against the moved prefix (the engine loop, CP-4). Selection
/// resets — the rows under it changed identity.
fn refilter(session: &mut Session, prefix: &str) {
    session.store.set_query(prefix);
    session.selected = None;
    prefix.clone_into(&mut session.last_prefix);
}

// ── Session operations (the Lua-facing privates) ─────────────────────

/// Free the replaced session's anchor and mint the new one, reading the
/// prefix and the view's editing state under the same borrow. `None` on any
/// failure (dead view, offset past the head, out-of-bounds anchor).
fn mint(
    editor: &mut Editor,
    view_id: ViewId,
    anchor_offset: usize,
    old: Option<&Session>,
) -> Option<(BufferId, MarkId, String, String)> {
    if let Some(old) = old
        && let Some(buffer) = editor.buffer_mut(old.buffer)
    {
        buffer.remove_mark(old.anchor);
    }
    let view = editor.view(view_id)?;
    let buffer_id = view.buffer_id();
    let state_name = view.state().to_owned();
    let head = {
        let buffer = editor.buffer(buffer_id)?;
        view.primary().head_offset(buffer)?
    };
    if anchor_offset > head {
        return None;
    }
    let buffer = editor.buffer_mut(buffer_id)?;
    let prefix = buffer.slice(anchor_offset, head).ok()?;
    let anchor = buffer.create_mark(anchor_offset, Bias::Before).ok()?;
    Some((buffer_id, anchor, prefix, state_name))
}

/// Panel geometry as `__open` received it (from the `completion.max_*`
/// settings, resolved by the Lua trigger policy at the acting buffer).
struct Geometry {
    max_height: usize,
    max_width: usize,
    /// Open even when no candidate matches yet: parked sources are still
    /// gathering and their batches will install into this session (CS-3).
    /// Without it a zero-match trigger opens nothing (the CS-1 rule).
    allow_empty: bool,
    /// A synchronous source's opening batch already said `isIncomplete`
    /// (CP-9) — rare, but the re-query consult must arm from the start.
    incomplete: bool,
}

/// Returns the new session's generation — the handle a parked gather's
/// install must present (S-12) — or `None` when nothing opened.
fn open(
    lua: &Lua,
    view_id: ViewId,
    anchor_offset: usize,
    items: Vec<Candidate>,
    geometry: Geometry,
) -> Option<u64> {
    // Theme policy is arbitrary Lua and must not observe a held borrow:
    // resolve styles before touching editor or state.
    let style = |group: &str| {
        crate::highlight::style_for_group(lua, group)
            .unwrap_or(None)
            .unwrap_or(0)
    };
    let styles = PanelStyles {
        label: style("completion.label"),
        selected: style("completion.selected"),
        matched: style("completion.matched"),
        kind: style("completion.kind"),
        detail: style("completion.detail"),
    };

    // At most one session per view (CP-3): a re-trigger replaces, freeing the
    // old anchor before minting the new one.
    let (old, generation) = with_state(lua, |state| {
        let generation = state.next_generation;
        state.next_generation += 1;
        (state.sessions.remove(&view_id), generation)
    });
    let had_old = old.is_some();

    let minted = lua
        .app_data_mut::<Editor>()
        .and_then(|mut editor| mint(&mut editor, view_id, anchor_offset, old.as_ref()));

    let opened = minted.and_then(|(buffer_id, anchor, prefix, state_name)| {
        let mut session = Session {
            buffer: buffer_id,
            anchor,
            store: CandidateStore::new(),
            selected: None,
            last_prefix: String::new(),
            state_name,
            generation,
            incomplete: geometry.incomplete,
            max_height: geometry.max_height.max(1),
            max_width: geometry.max_width.max(1),
            styles,
        };
        session.store.push_batch(items);
        refilter(&mut session, &prefix);
        if session.store.ranked().is_empty() && !geometry.allow_empty {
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
    opened_some.then_some(generation)
}

fn close(lua: &Lua, view_id: ViewId) -> bool {
    let (removed, auto_enabled) = with_state(lua, |state| {
        (state.sessions.remove(&view_id), state.auto_enabled)
    });
    let Some(session) = removed else {
        return false;
    };
    if let Some(mut editor) = lua.app_data_mut::<Editor>()
        && let Some(buffer) = editor.buffer_mut(session.buffer)
    {
        buffer.remove_mark(session.anchor);
    }
    with_state(lua, |state| {
        bump_epoch(state, view_id);
        if auto_enabled {
            // An explicit close's own edit (accept's insertion) must not
            // re-open the menu at this segment's sweep.
            state.auto_suppressed.insert(view_id);
        }
    });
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
        let len = session.store.ranked().len() as i64;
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

fn candidate_from_value(value: mlua::Value) -> mlua::Result<Option<Candidate>> {
    match value {
        mlua::Value::String(label) => Ok(Some(Candidate {
            label: label.to_string_lossy(),
            ..Candidate::default()
        })),
        mlua::Value::Table(table) => {
            let Some(label) = table.get::<Option<String>>("label")? else {
                return Ok(None);
            };
            let data = match (
                table.get::<Option<u64>>("data_batch")?,
                table.get::<Option<u32>>("data_item")?,
            ) {
                (Some(batch), Some(item)) => Some((batch, item)),
                _ => None,
            };
            Ok(Some(Candidate {
                label,
                kind: table.get("kind")?,
                detail: table.get("detail")?,
                source: table.get("source")?,
                sort_text: table.get("sort_text")?,
                filter_text: table.get("filter_text")?,
                priority: table.get::<Option<i64>>("priority")?.unwrap_or(0),
                insert_text: table.get("insert_text")?,
                extend_left: table.get::<Option<u32>>("replace_before")?.unwrap_or(0),
                caret_offset: table.get("caret_offset")?,
                data,
            }))
        }
        _ => Ok(None),
    }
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
            |lua,
             (view, anchor_offset, items, opts): (
                UserDataRef<ViewHandle>,
                usize,
                Table,
                Option<Table>,
            )| {
                let view_id = view.view_id();
                drop(view);
                let mut candidates = Vec::new();
                for entry in items.sequence_values::<mlua::Value>() {
                    if let Some(candidate) = candidate_from_value(entry?)? {
                        candidates.push(candidate);
                    }
                }
                let geometry = match &opts {
                    Some(opts) => Geometry {
                        max_height: opts
                            .get::<Option<usize>>("max_height")?
                            .unwrap_or(DEFAULT_PANEL_HEIGHT),
                        max_width: opts
                            .get::<Option<usize>>("max_width")?
                            .unwrap_or(DEFAULT_PANEL_WIDTH),
                        allow_empty: opts.get::<Option<bool>>("allow_empty")?.unwrap_or(false),
                        incomplete: opts.get::<Option<bool>>("incomplete")?.unwrap_or(false),
                    },
                    None => Geometry {
                        max_height: DEFAULT_PANEL_HEIGHT,
                        max_width: DEFAULT_PANEL_WIDTH,
                        allow_empty: false,
                        incomplete: false,
                    },
                };
                // The generation (truthy) doubles as "opened"; parked
                // gathers present it at `__install` (S-12).
                Ok(open(lua, view_id, anchor_offset, candidates, geometry))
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

    // A parked source's batch landing (CS-3): install into the session's
    // store *if* `generation` still names the live session (S-12 — a batch
    // for a dead or replaced session drops here), re-ranked against the
    // current prefix by construction (the query is already set; this is
    // the point of the mark-anchored design). Returns the store's total
    // candidate count, or nil when superseded. `opts.replace` swaps the
    // source's previous batch (the isIncomplete re-query); `opts.incomplete`
    // arms the re-query-on-prefix-change consult (CP-9).
    completion.set(
        "__install",
        lua.create_function(
            |lua,
             (view, generation, items, opts): (
                UserDataRef<ViewHandle>,
                u64,
                Table,
                Option<Table>,
            )| {
                let view_id = view.view_id();
                drop(view);
                let mut candidates = Vec::new();
                for entry in items.sequence_values::<mlua::Value>() {
                    if let Some(candidate) = candidate_from_value(entry?)? {
                        candidates.push(candidate);
                    }
                }
                let (source, incomplete, replace) = match &opts {
                    Some(opts) => (
                        opts.get::<Option<String>>("source")?,
                        opts.get::<Option<bool>>("incomplete")?.unwrap_or(false),
                        opts.get::<Option<bool>>("replace")?.unwrap_or(false),
                    ),
                    None => (None, false, false),
                };
                Ok(with_state(lua, |state| {
                    let session = state.sessions.get_mut(&view_id)?;
                    if session.generation != generation {
                        return None;
                    }
                    let installed = !candidates.is_empty();
                    match (&source, replace) {
                        (Some(source), true) => session.store.replace_batch(source, candidates),
                        _ => session.store.push_batch(candidates),
                    }
                    session.incomplete = incomplete;
                    let total = session.store.total();
                    if installed || replace {
                        // The rows changed identity under any selection
                        // (the refilter rule); an install that changed
                        // nothing repaints nothing.
                        session.selected = None;
                        bump_epoch(state, view_id);
                    }
                    Some(total)
                }))
            },
        )?,
    )?;

    // Total stored candidates for `view`'s session (not the matched
    // count) — how a gather learns "every source reported, nothing came"
    // and closes the invisible session it opened with `allow_empty`.
    completion.set(
        "__total",
        lua.create_function(|lua, view: UserDataRef<ViewHandle>| {
            let total = lua
                .app_data_ref::<CompletionState>()
                .and_then(|state| Some(state.sessions.get(&view.view_id())?.store.total()));
            Ok(total)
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

    // The word-prefix boundary (CP-3's predicate, Unicode-correct): the byte
    // offset where the prefix before the primary head starts. Replaces the
    // CS-1 Lua byte-pattern scan, so the trigger anchors exactly where the
    // sweep's liveness check expects.
    completion.set(
        "__prefix_start",
        lua.create_function(|lua, view: UserDataRef<ViewHandle>| {
            let view_id = view.view_id();
            drop(view);
            let Some(editor) = lua.app_data_ref::<Editor>() else {
                return Ok(None);
            };
            let Some(view) = editor.view(view_id) else {
                return Ok(None);
            };
            let Some(buffer) = editor.buffer(view.buffer_id()) else {
                return Ok(None);
            };
            let Some(head) = view.primary().head_offset(buffer) else {
                return Ok(None);
            };
            let Ok(line) = buffer.byte_to_line(head) else {
                return Ok(None);
            };
            let Ok(line_start) = buffer.line_to_byte(line) else {
                return Ok(None);
            };
            let Ok(before) = buffer.slice(line_start, head) else {
                return Ok(None);
            };
            let mut start = head;
            for c in before.chars().rev() {
                if is_word_char(c) {
                    start -= c.len_utf8();
                } else {
                    break;
                }
            }
            Ok(Some(start))
        })?,
    )?;

    // The auto-gate cache (CP-5): Lua policy pushes "is completion.auto
    // enabled anywhere" down so the sweep's check never enters Lua.
    completion.set(
        "__set_auto",
        lua.create_function(|lua, enabled: bool| {
            with_state(lua, |state| {
                state.auto_enabled = enabled;
                if !enabled {
                    state.auto_seen.clear();
                    state.auto_suppressed.clear();
                }
            });
            Ok(())
        })?,
    )?;

    // The accept handoff (CP-7/CP-9): what to insert, the current prefix
    // (read through the anchor mark so it is current by construction), any
    // pre-anchor text the candidate's edit also covers (`before`, the
    // engine form of the server textEdit range winning over the anchor),
    // the stripped-snippet caret, and the resolve back-reference. The edit
    // itself is Lua policy (`iota.completion.accept`).
    completion.set(
        "__accept_info",
        lua.create_function(|lua, view: UserDataRef<ViewHandle>| {
            let view_id = view.view_id();
            drop(view);
            let (candidate, buffer_id, anchor) = {
                let Some(state) = lua.app_data_ref::<CompletionState>() else {
                    return Ok(mlua::Value::Nil);
                };
                let Some(session) = state.sessions.get(&view_id) else {
                    return Ok(mlua::Value::Nil);
                };
                let Some(selected) = session.selected else {
                    return Ok(mlua::Value::Nil);
                };
                let Some(entry) = session.store.ranked().get(selected) else {
                    return Ok(mlua::Value::Nil);
                };
                let Some(candidate) = session.store.candidate(entry.item) else {
                    return Ok(mlua::Value::Nil);
                };
                (candidate.clone(), session.buffer, session.anchor)
            };
            let (prefix, before) = {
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
                let Ok(prefix) = buffer.slice(anchor_offset, head) else {
                    return Ok(mlua::Value::Nil);
                };
                // The pre-anchor span the edit extends over, re-anchored
                // through the mark: a count pinned at install stays valid
                // because CP-3 kills the session on edits before the anchor.
                let extend = (candidate.extend_left as usize).min(anchor_offset);
                let before = if extend > 0 {
                    buffer
                        .slice(anchor_offset - extend, anchor_offset)
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                (prefix, before)
            };
            let info = lua.create_table()?;
            info.set("text", candidate.insert_text.unwrap_or(candidate.label))?;
            info.set("prefix", prefix)?;
            if !before.is_empty() {
                info.set("before", before)?;
            }
            if let Some(caret) = candidate.caret_offset {
                info.set("caret_offset", caret)?;
            }
            if let Some((batch, item)) = candidate.data {
                info.set("data_batch", batch)?;
                info.set("data_item", item)?;
            }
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
        sweep(runtime.lua(), None);
        assert_eq!(panel_labels(runtime.lua(), view), ["hello", "help"]);
        runtime
            .exec("assert(iota.completion.selected(view) == nil)")
            .unwrap();

        // A prefix matching nothing closes the panel but not the session
        // (§9: typing more may match again).
        runtime.exec("view:insert('q')").unwrap();
        sweep(runtime.lua(), None);
        assert!(panel(runtime.lua(), view).is_none());
        runtime
            .exec("assert(iota.completion.active(view))")
            .unwrap();

        // Deleting back re-derives the prefix through the anchor mark.
        runtime.exec("view:delete_backward()").unwrap();
        sweep(runtime.lua(), None);
        assert_eq!(panel_labels(runtime.lua(), view), ["hello", "help"]);

        // The caret leaving the anchor..head span kills the session.
        runtime.exec("view:move('line_start')").unwrap();
        sweep(runtime.lua(), None);
        runtime
            .exec("assert(not iota.completion.active(view))")
            .unwrap();
        assert!(panel(runtime.lua(), view).is_none());
    }

    #[tokio::test]
    async fn sweep_costs_one_map_check_without_a_session() {
        let (runtime, _, view) = setup("hello he");
        // No session: the sweep must not conjure state or bump epochs.
        sweep(runtime.lua(), None);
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

    // ── CS-2: the candidate engine ───────────────────────────────────

    #[tokio::test]
    async fn fuzzy_matching_ranks_tighter_matches_first() {
        // "spl" is not a prefix of either word: CS-1's starts_with would show
        // nothing. The engine matches both and ranks the tighter run first.
        let (runtime, _, view) = setup("spawn_local split spl");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec("assert(iota.completion.trigger(view))")
            .unwrap();
        assert_eq!(panel_labels(runtime.lua(), view), ["split", "spawn_local"]);
    }

    #[tokio::test]
    async fn state_transition_kills_the_session() {
        let (runtime, _, view) = setup("hello help he");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec("assert(iota.completion.trigger(view))")
            .unwrap();
        // Leaving the editing state the session opened in (insert → normal,
        // the modal-package escape) is a CP-3 death condition.
        runtime.exec("view:set_state('normal')").unwrap();
        sweep(runtime.lua(), None);
        runtime
            .exec("assert(not iota.completion.active(view))")
            .unwrap();
        assert!(panel(runtime.lua(), view).is_none());
    }

    #[tokio::test]
    async fn rich_candidates_rank_by_priority_and_sort_text_with_columns() {
        let (runtime, _, view) = setup("zz ");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        // Empty prefix (caret after a space): legal per §9, sources decide.
        runtime
            .exec(
                r#"
                iota.completion.register{
                  name = "test-rich",
                  priority = 5,
                  complete = function(ctx)
                    return {
                      { label = "task_two", kind = "fn", detail = "a detail" },
                      { label = "task_one", sort_text = "0" },
                    }
                  end,
                }
                assert(iota.completion.trigger(view))
                "#,
            )
            .unwrap();
        // Equal scores (empty query), equal priority: sort_text "0" beats the
        // label fallback "task_two".
        assert_eq!(
            panel_labels(runtime.lua(), view),
            ["task_one", "task_two fn a detail"]
        );
        // The columns are separate spans in their own styles.
        let data = panel(runtime.lua(), view).unwrap();
        let row = &data.rows[1];
        assert_eq!(row.len(), 3, "{row:?}");
        assert_eq!(row[0].0, "task_two");
        assert_eq!(row[1].0, " fn");
        assert_eq!(row[2].0, " a detail");
        assert_ne!(row[0].1, row[1].1);
        assert_ne!(row[1].1, row[2].1);
    }

    #[tokio::test]
    async fn panel_bolds_matched_characters() {
        let (runtime, _, view) = setup("foo_bar fb");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec("assert(iota.completion.trigger(view))")
            .unwrap();
        let data = panel(runtime.lua(), view).unwrap();
        let row = &data.rows[0];
        let texts: Vec<&str> = row.iter().map(|(text, _)| text.as_str()).collect();
        assert_eq!(texts, ["f", "oo_", "b", "ar"]);
        // Matched runs share one style, unmatched runs another.
        assert_eq!(row[0].1, row[2].1);
        assert_eq!(row[1].1, row[3].1);
        assert_ne!(row[0].1, row[1].1);
    }

    #[tokio::test]
    async fn panel_geometry_follows_the_settings() {
        let (runtime, _, view) = setup("alpha1 alpha2 alpha3 alpha4 al");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(
                r#"
                iota.settings.set("completion.max_height", 2)
                iota.settings.set("completion.max_width", 5)
                assert(iota.completion.trigger(view))
                "#,
            )
            .unwrap();
        // Two rows despite four matches; labels clipped at five cells.
        assert_eq!(panel_labels(runtime.lua(), view), ["alpha", "alpha"]);
        let data = panel(runtime.lua(), view).unwrap();
        assert_eq!(data.rows.len(), 2);
    }

    #[tokio::test]
    async fn cap_overflow_reports_a_clipped_footer() {
        let (runtime, _, view) = setup("zz ");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(
                r#"
                iota.completion.register{
                  name = "test-flood",
                  complete = function(ctx)
                    local t = {}
                    for i = 1, 10001 do t[i] = string.format("w%05d", i) end
                    return t
                  end,
                }
                assert(iota.completion.trigger(view))
                "#,
            )
            .unwrap();
        let labels = panel_labels(runtime.lua(), view);
        // A full page plus the §9 footer.
        assert_eq!(labels.len(), 11);
        assert_eq!(labels.last().unwrap(), "(clipped)");
    }

    #[tokio::test]
    async fn prefix_anchor_is_unicode_aware() {
        let (runtime, _, view) = setup("h\u{e9}llo h\u{e9}");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(
                r#"
                -- "hé" is three bytes; the anchor scan must not stop at the
                -- multi-byte boundary the CS-1 byte patterns tripped on.
                assert(iota.completion.__prefix_start(view) == buf:len_bytes() - 3)
                iota.completion.register{
                  name = "test-unicode",
                  complete = function(ctx) return { "h\u{e9}llo" } end,
                }
                assert(iota.completion.trigger(view))
                "#,
            )
            .unwrap();
        assert_eq!(panel_labels(runtime.lua(), view), ["h\u{e9}llo"]);
    }

    // ── CS-2: the auto trigger (CP-5) ────────────────────────────────

    #[tokio::test]
    async fn auto_off_never_consults() {
        let (runtime, _, view) = setup("hello help\n");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime.exec("view:insert('he')").unwrap();
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(not iota.completion.active(view))")
            .unwrap();
    }

    #[tokio::test]
    async fn auto_trigger_opens_at_the_threshold() {
        let (runtime, _, view) = setup("hello help\n");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(r#"iota.settings.set("completion.auto", true)"#)
            .unwrap();
        // First auto-on sweep records a baseline only — enabling auto must
        // not fire on a stale delta.
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(not iota.completion.active(view))")
            .unwrap();

        // One word char: below auto_min_chars (2), the consult declines.
        runtime.exec("view:insert('h')").unwrap();
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(not iota.completion.active(view))")
            .unwrap();

        // The second char reaches the threshold: the session opens itself.
        runtime.exec("view:insert('e')").unwrap();
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(iota.completion.active(view))")
            .unwrap();
        assert_eq!(panel_labels(runtime.lua(), view), ["hello", "help"]);
    }

    #[tokio::test]
    async fn accept_suppresses_the_auto_reopen() {
        let (runtime, _, view) = setup("hello help he");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(r#"iota.settings.set("completion.auto", true)"#)
            .unwrap();
        sweep(runtime.lua(), Some(view));
        runtime
            .exec(
                r#"
                assert(iota.completion.trigger(view))
                iota.completion.select(view, 1)
                assert(iota.completion.accept(view))
                "#,
            )
            .unwrap();
        // Accept's own insertion grew the buffer, but the explicit close
        // suppresses this segment's consult: no instant re-open.
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(not iota.completion.active(view))")
            .unwrap();

        // The suppression is one segment deep: typing afterwards auto-opens.
        runtime.exec("view:insert(' he')").unwrap();
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(iota.completion.active(view))")
            .unwrap();
    }

    #[tokio::test]
    async fn auto_trigger_chars_fire_on_an_empty_prefix() {
        let (runtime, _, view) = setup("zz");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(
                r#"
                iota.completion.register{
                  name = "test-dot",
                  trigger_chars = { "." },
                  complete = function(ctx) return { "dotted_one" } end,
                }
                iota.settings.set("completion.auto", true)
                "#,
            )
            .unwrap();
        sweep(runtime.lua(), Some(view));
        // A trigger character self-inserted with an empty prefix consults
        // the sources even though the threshold path has nothing to measure.
        runtime.exec("view:insert('.')").unwrap();
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(iota.completion.active(view))")
            .unwrap();
        assert_eq!(panel_labels(runtime.lua(), view), ["dotted_one"]);
    }

    // ── CS-3: generations, installs, rich accepts ────────────────────

    #[tokio::test]
    async fn install_respects_generation_and_lands_against_the_current_prefix() {
        let (runtime, _, view) = setup("hello he");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(
                r#"
                -- An allow_empty open: parked sources are "still out there".
                gen = iota.completion.__open(view, buf:len_bytes() - 2, {}, { allow_empty = true })
                assert(gen ~= nil)
                -- A batch presenting a dead generation drops at the seam (S-12).
                assert(iota.completion.__install(view, gen + 1, { "hedge" },
                  { source = "x", replace = true }) == nil)
                assert(iota.completion.__total(view) == 0)
                "#,
            )
            .unwrap();
        assert!(panel(runtime.lua(), view).is_none());

        // The prefix moves before the batch lands…
        runtime.exec("view:insert('l')").unwrap();
        sweep(runtime.lua(), None);
        runtime
            .exec(
                r#"
                assert(iota.completion.active(view))
                -- …and the late batch re-filters against "hel", not "he"
                -- (CP-3: the point of the mark-anchored design).
                assert(iota.completion.__install(view, gen, { "helper", "hectic" },
                  { source = "x", replace = true }) == 2)
                "#,
            )
            .unwrap();
        assert_eq!(panel_labels(runtime.lua(), view), ["helper"]);
    }

    #[tokio::test]
    async fn accept_extends_left_of_the_anchor_when_the_candidate_says_so() {
        // The dot-file shape: the anchor sits after the "." (not a word
        // char), the candidate replaces through it (CP-9's textEdit form).
        let (runtime, _, _view) = setup("x .gi");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(
                r#"
                iota.completion.register{
                  name = "test-dotfile",
                  complete = function(ctx)
                    return { { label = ".gitignore", replace_before = 1 } }
                  end,
                }
                assert(iota.completion.trigger(view))
                iota.completion.select(view, 1)
                assert(iota.completion.accept(view))
                assert(buf:text() == "x .gitignore", buf:text())
                "#,
            )
            .unwrap();
    }

    #[tokio::test]
    async fn accept_places_the_caret_at_the_candidate_stop_in_one_undo_node() {
        let (runtime, _, _view) = setup("se");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(
                r#"
                iota.completion.register{
                  name = "test-caret",
                  complete = function(ctx)
                    return { { label = "seq", insert_text = "seq()", caret_offset = 4 } }
                  end,
                }
                assert(iota.completion.trigger(view))
                iota.completion.select(view, 1)
                assert(iota.completion.accept(view))
                assert(buf:text() == "seq()", buf:text())
                -- CP-8: the caret pulled back inside the inserted text…
                local head = view:cursors()[1].head
                assert(head == 4, tostring(head))
                -- …and the pullback did not split the accept's undo node.
                view:undo()
                assert(buf:text() == "se", buf:text())
                "#,
            )
            .unwrap();
    }
}
