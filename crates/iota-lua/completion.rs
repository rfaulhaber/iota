//! Completion sessions and the server-painted panel (docs/completion.org).
//!
//! A session is per-view state anchored by a mark at the prefix start:
//! the prefix is re-read as `anchor..primary-head` text on every post-segment
//! sweep, so candidates gathered before an edit re-filter against the current
//! prefix instead of going stale. Candidates are held in the Rust-side
//! [`CandidateStore`] and cross to Lua only at the points where policy
//! runs. The popup-open keystroke path never enters Lua.
//!
//! The store-backed engine covers fuzzy ranking, match-position
//! highlighting, kind/detail columns, the `(clipped)` footer, panel geometry
//! from the `completion.max_*` settings snapshotted at open, the
//! state-transition death condition, and the auto-trigger consult.
//! The consult is gated on an engine-cached flag, so an unconfigured editor's
//! sweep stays one map check and one bool.
//!
//! The panel epoch works like `diag_epoch`, scoped to a view. It is bumped on
//! every visible change, including close, so that a connection's
//! `RenderState` notices a panel it must erase.

use std::collections::{HashMap, HashSet};

use iota_core::buffer::BufferId;
use iota_core::completion::{
    CANDIDATE_CAP, Candidate, CandidateStore, WORD_CANDIDATE_LIMIT, collect_words, is_word_char,
};
use iota_core::editor::Editor;
use iota_core::mark::{Bias, MarkId};
use iota_core::unit::TextUnit;
use iota_core::view::ViewId;
use mlua::{Function, Lua, Table, UserDataRef};

use crate::buffer::BufferHandle;
use crate::panel::push_span;
pub use crate::panel::{PanelData, PanelDataAnchor};
use crate::view::ViewHandle;

/// Engine fallbacks when `__open` receives no geometry — the same numbers as
/// the `completion.max_height` / `completion.max_width` setting defaults.
const DEFAULT_PANEL_HEIGHT: usize = 10;
const DEFAULT_PANEL_WIDTH: usize = 60;

/// Furthest `__prefix_start` scans back from the caret, in bytes. A
/// word-char run this long is a minified blob or a single giant token, not
/// a completion prefix, and without a cap the scan's cost would grow with
/// line length, with no bound.
const PREFIX_SCAN_MAX: usize = 512;

/// Interned style ids for the panel's paint groups, resolved once at open,
/// as diagnostics publishing does.
struct PanelStyles {
    label: u32,
    selected: u32,
    matched: u32,
    kind: u32,
    detail: u32,
}

/// Where a session completes: a buffer position anchored by a
/// mark and swept for liveness, or the per-view command line, whose
/// prefix is pushed in by the commandline policy (`__update_query`)
/// because every commandline keystroke already runs Lua, so there is no
/// hot path for an engine sweep to protect.
enum SessionSite {
    Buffer {
        buffer: BufferId,
        /// Prefix start. Left gravity: text typed at an empty prefix
        /// lands after the mark, growing the prefix.
        anchor: MarkId,
        /// The character before the prefix start, or `None` at the start of
        /// the buffer. A deletion that reaches behind the prefix takes this
        /// mark and the anchor to one offset. The anchor alone cannot tell it
        /// from a deletion further up, since both move it back.
        behind: Option<MarkId>,
    },
    CommandLine,
}

struct Session {
    site: SessionSite,
    store: CandidateStore,
    /// Index into the store's ranked view. `None` = browsing not started
    /// (`<cr>` falls through to newline until a row is explicitly
    /// selected).
    selected: Option<usize>,
    last_prefix: String,
    /// The view's editing state at open: a transition kills the session
    /// (leaving insert means the user stopped completing).
    state_name: String,
    /// Supersession: a parked source's batch installs only while its
    /// generation matches, so a batch gathered for a session that has since
    /// died or been replaced is dropped.
    generation: u64,
    /// Some source's last batch said `isIncomplete`: a prefix change
    /// asks the Lua policy layer to re-query instead of trusting the local
    /// re-filter.
    incomplete: bool,
    /// Panel geometry, snapshotted from the `completion.max_*` settings at
    /// open; a mid-session settings change applies from the next session.
    max_height: usize,
    max_width: usize,
    styles: PanelStyles,
}

impl Session {
    /// The candidate rows the panel's page holds.
    fn page_rows(&self) -> usize {
        self.max_height.min(self.store.ranked().len())
    }
}

#[derive(Default)]
struct CompletionState {
    sessions: HashMap<ViewId, Session>,
    /// The source of session generations. None is reused, so a stale install
    /// can never collide with a successor session on the same view.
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

/// Tell the policy layer that `view`'s session is over, so it can drop the
/// per-view gather bookkeeping it opened the session with. The engine
/// controls a session's lifetime and ends most sessions itself (a sweep
/// decision, a supersession, the C-g clear). Without this call Lua would
/// only hear about the closes it asked for, and its table would grow for
/// the life of the process.
///
/// Error-isolated like the auto consult, and never called under an
/// `app_data` borrow: the callee is arbitrary Lua.
fn notify_session_end(lua: &Lua, view_id: ViewId) {
    let func = lua
        .globals()
        .get::<Table>("iota")
        .and_then(|iota| iota.get::<Table>("completion"))
        .and_then(|completion| completion.get::<Function>("__session_ended"));
    if let Ok(func) = func
        && let Err(err) = func.call::<()>(ViewHandle::new(view_id))
    {
        log::warn!("completion: session-end notification failed: {err}");
    }
}

/// Drop every trace of `view`: the session (through [`close`], so the
/// policy layer hears about it), the panel epoch, and the auto-trigger
/// bookkeeping. One leg of the server's `forget_view_state` seam, which
/// fires the `view-closed` hook itself once every leg has run.
///
/// Must not run under an `Editor` or `CompletionState` borrow: the close
/// calls Lua.
pub fn forget_view(lua: &Lua, view_id: ViewId) {
    close(lua, view_id);
    with_state(lua, |state| {
        // `close` bumps the epoch and may arm the auto suppression, so the
        // per-view rows go after it, not before.
        state.epochs.remove(&view_id);
        state.auto_seen.remove(&view_id);
        state.auto_suppressed.remove(&view_id);
    });
}

/// Whether any per-view completion state survives for `view`, the leak
/// check that the view-destruction tests use.
#[cfg(test)]
fn has_view_state(lua: &Lua, view_id: ViewId) -> bool {
    lua.app_data_ref::<CompletionState>().is_some_and(|state| {
        state.sessions.contains_key(&view_id)
            || state.epochs.contains_key(&view_id)
            || state.auto_seen.contains_key(&view_id)
            || state.auto_suppressed.contains(&view_id)
    })
}

/// The view's panel epoch, compared by `RenderState`s to notice a panel
/// change that produced no buffer damage, as `diagnostics::epoch` is.
pub fn epoch(lua: &Lua, view: ViewId) -> u64 {
    lua.app_data_ref::<CompletionState>()
        .and_then(|state| state.epochs.get(&view).copied())
        .unwrap_or(0)
}

/// Whether [`panel`] would return rows for `view`. The generic panel store
/// uses this to check priority (`docs/help.org`). It
/// builds no rows, so a per-keystroke `when` predicate does not render the
/// page.
pub(crate) fn has_panel(lua: &Lua, view: ViewId) -> bool {
    lua.app_data_ref::<CompletionState>()
        .and_then(|state| {
            state
                .sessions
                .get(&view)
                .map(|session| !session.store.ranked().is_empty())
        })
        .unwrap_or(false)
}

/// How many of [`panel`]'s rows are candidates, which the `(clipped)` footer
/// that can follow them is not.
pub(crate) fn page_rows(lua: &Lua, view: ViewId) -> usize {
    lua.app_data_ref::<CompletionState>()
        .and_then(|state| state.sessions.get(&view).map(Session::page_rows))
        .unwrap_or(0)
}

/// Whether `view` has a live session — the Lua `when`-predicate backing.
fn is_active(lua: &Lua, view: ViewId) -> bool {
    lua.app_data_ref::<CompletionState>()
        .is_some_and(|state| state.sessions.contains_key(&view))
}

// ── Panel data for the render pass ───────────────────────────────────

/// One panel row: the label with matched characters styled apart (the bold
/// run), then the kind and detail columns when the candidate carries them.
/// A selected row is painted whole in the selection style (the baked
/// highlight), and `PanelData::selected` lets a client draw something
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
/// currently matches nothing (zero candidates close the panel while the
/// session stays alive). The selection is scrolled into the page and styled
/// in; `selected` is page-relative for clients that can do better than the
/// baked highlight. Takes the state borrow mutably because match positions
/// for the visible rows are extracted on demand (score per keystroke,
/// indices per repaint).
pub fn panel(lua: &Lua, view: ViewId) -> Option<PanelData> {
    let mut state = lua.app_data_mut::<CompletionState>()?;
    let session = state.sessions.get_mut(&view)?;
    let total = session.store.ranked().len();
    if total == 0 {
        return None;
    }
    let anchor = match session.site {
        SessionSite::Buffer { buffer, anchor, .. } => {
            let editor = lua.app_data_ref::<Editor>()?;
            let buffer = editor.buffer(buffer)?;
            let offset = buffer.mark_offset(anchor)?;
            let line = buffer.byte_to_line(offset).ok()?;
            let line_start = buffer.line_to_byte(line).ok()?;
            // Grapheme columns approximated by scalar count, as cursor
            // markers do.
            let col = buffer.slice(line_start, offset).ok()?.chars().count() as u64;
            PanelDataAnchor::Text {
                line: line as u64,
                col,
            }
        }
        SessionSite::CommandLine => PanelDataAnchor::EchoArea,
    };

    // Scroll the selection into the page window server-side (the client
    // does placement only, never menu scrolling).
    let height = session.page_rows();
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
        // Cap overflow: the footer says so, and a partial menu is not
        // presented as complete (the DIAGNOSTIC_CAP convention).
        rows.push(vec![("(clipped)".to_owned(), session.styles.detail)]);
    }
    Some(PanelData {
        anchor,
        rows,
        selected: session
            .selected
            .map(|selected| (selected - page_start) as u32),
        selected_style: session.styles.selected,
        offset: page_start,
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
    site: ProbeSite,
    last_prefix: String,
    state_name: String,
}

/// The site half of a probe. Commandline sessions have no buffer tie: the
/// sweep only checks that the view still exists in the state the session
/// opened in — prefix movement is Lua-driven (`__update_query`).
enum ProbeSite {
    Buffer {
        buffer: BufferId,
        anchor: MarkId,
        behind: Option<MarkId>,
    },
    CommandLine,
}

/// The session-liveness sweep, run at the end of every attributed
/// segment beside `lsp::note_edits`. `acting` is the view the segment's
/// input went to, when the server knows one, and it is the only view the
/// auto consult may fire for. With no session and auto off, an unused
/// completion framework costs one map check and one bool per keystroke.
///
/// A session dies when its view is gone or the view's editing state
/// changed. A buffer session also dies when the view shows another buffer,
/// its anchor mark vanished, a deletion reached behind the prefix start, the
/// caret is before the anchor or on another line, or the anchor..head text
/// holds a non-word character or is longer than `PREFIX_SCAN_MAX` bytes.
/// Otherwise a changed prefix re-filters and resets the selection.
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
                site: match s.site {
                    SessionSite::Buffer {
                        buffer,
                        anchor,
                        behind,
                    } => ProbeSite::Buffer {
                        buffer,
                        anchor,
                        behind,
                    },
                    SessionSite::CommandLine => ProbeSite::CommandLine,
                },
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
                    && let ProbeSite::Buffer {
                        buffer,
                        anchor,
                        behind,
                    } = probe.site
                {
                    free_marks(&mut editor, buffer, anchor, behind);
                }
                verdicts.push((probe.view, verdict));
            }
        }

        let (requery, ended): (Vec<ViewId>, Vec<ViewId>) = with_state(lua, |state| {
            let (mut requery, mut ended) = (Vec::new(), Vec::new());
            for (view, verdict) in verdicts {
                match verdict {
                    Verdict::Unchanged => {}
                    Verdict::Close => {
                        if state.sessions.remove(&view).is_some() {
                            ended.push(view);
                        }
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
            (requery, ended)
        });
        // Most sessions die here in the sweep, and these are the only
        // deaths the policy layer cannot see coming, so tell it.
        for view_id in ended {
            notify_session_end(lua, view_id);
        }
        // Local re-filtering is not enough for an isIncomplete source:
        // one bounded policy call per moved prefix asks Lua to re-consult it.
        // Error-isolated like the auto consult.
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

    // The auto-trigger consult: at most one bounded policy call into
    // Lua, only for the acting view, only on a segment that grew its buffer.
    if auto_enabled
        && let Some(view_id) = acting
        && auto_should_consult(lua, view_id)
    {
        auto_consult(lua, view_id);
    }
}

/// The Lua-free half of the auto gate: track the acting view's buffer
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

/// The bounded policy call: `iota.completion.__auto_consult` resolves
/// `completion.auto` / `auto_min_chars` / source trigger characters at the
/// acting buffer and calls `trigger` when they say so. Error-isolated like a
/// hook; absent policy (a bare runtime) is a no-op.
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
    // A state transition means the user left the editing state the session
    // opened in. When a modal package exits insert, the session closes
    // with it.
    if view.state() != probe.state_name {
        return Verdict::Close;
    }
    // A commandline session has nothing else the engine can check: its
    // prefix changes through `__update_query`, and it ends through dismiss or
    // the state check above (submit/cancel leave `command-line`).
    let ProbeSite::Buffer {
        buffer: buffer_id,
        anchor,
        behind,
    } = probe.site
    else {
        return Verdict::Unchanged;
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
    if behind.is_some_and(|mark| buffer.mark_offset(mark) == Some(anchor_offset)) {
        return Verdict::Close;
    }
    let Some(head) = view.primary().head_offset(buffer) else {
        return Verdict::Close;
    };
    if head < anchor_offset {
        return Verdict::Close;
    }
    // A bracketed paste arrives as one TextInput (DESIGN §5) and can land an
    // arbitrarily long word-char run at the head; bound it the same way
    // `bounded_prefix_start` does rather than slicing out the whole run to
    // find out it isn't a prefix.
    if head - anchor_offset > PREFIX_SCAN_MAX {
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

/// Re-rank against the moved prefix (the engine loop). Selection
/// resets because the rows under it have changed.
fn refilter(session: &mut Session, prefix: &str) {
    session.store.set_query(prefix);
    session.selected = None;
    prefix.clone_into(&mut session.last_prefix);
}

// ── Session operations (the Lua-facing privates) ─────────────────────

/// Free the marks of a buffer site.
fn free_marks(editor: &mut Editor, buffer: BufferId, anchor: MarkId, behind: Option<MarkId>) {
    if let Some(buffer) = editor.buffer_mut(buffer) {
        buffer.remove_mark(anchor);
        if let Some(behind) = behind {
            buffer.remove_mark(behind);
        }
    }
}

/// Free a replaced session's buffer-site marks (a commandline session
/// holds none).
fn free_anchor(editor: &mut Editor, old: &Session) {
    if let SessionSite::Buffer {
        buffer,
        anchor,
        behind,
    } = old.site
    {
        free_marks(editor, buffer, anchor, behind);
    }
}

/// Mint a buffer site, reading the prefix and the view's editing
/// state under the same borrow. `None` on any failure (dead view, offset
/// past the head, out-of-bounds anchor).
fn mint(
    editor: &mut Editor,
    view_id: ViewId,
    anchor_offset: usize,
) -> Option<(SessionSite, String, String)> {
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
    let before = buffer.prev_boundary(anchor_offset, TextUnit::Char);
    let anchor = buffer.create_mark(anchor_offset, Bias::Before).ok()?;
    let behind = before.and_then(|at| buffer.create_mark(at, Bias::Before).ok());
    let site = SessionSite::Buffer {
        buffer: buffer_id,
        anchor,
        behind,
    };
    Some((site, prefix, state_name))
}

/// Panel geometry as `__open` received it (from the `completion.max_*`
/// settings, resolved by the Lua trigger policy at the acting buffer).
struct Geometry {
    max_height: usize,
    max_width: usize,
    /// Open even when no candidate matches yet: parked sources are still
    /// gathering and their batches will install into this session.
    /// Without it a zero-match trigger opens nothing.
    allow_empty: bool,
    /// A synchronous source's opening batch already said `isIncomplete`.
    /// That is rare, but the re-query consult must arm from the start.
    incomplete: bool,
}

/// What a batch lost before the store could ever see it. The `(clipped)`
/// footer needs this too, and the store cannot know it on its own.
#[derive(Default)]
struct ClipReport {
    /// Sources serving less than they had (a scan that bounded itself).
    /// Named, so that source's own next `replace_batch` retracts the claim.
    sources: Vec<String>,
    /// The batch overran [`CANDIDATE_CAP`] on the way across the boundary.
    /// It cannot be attributed to a source, because an opening batch is
    /// already merged across sources. It cannot be retracted either, and that
    /// is accurate: nothing re-serves a merged batch.
    truncated: bool,
}

impl ClipReport {
    /// Record the losses against `store`, after the batch that had them went
    /// in: a replacing batch retracts its source's previous claim on the way,
    /// and would otherwise retract this one too.
    fn apply(&self, store: &mut CandidateStore) {
        for source in &self.sources {
            store.mark_clipped(Some(source));
        }
        if self.truncated {
            store.mark_clipped(None);
        }
    }
}

/// Convert a Lua candidate list, taking at most [`CANDIDATE_CAP`] rows across
/// the boundary. The store could not hold more under any admission rule (a
/// batch larger than the cap gets at most the whole store), and the cost of
/// crossing row by row must not scale with how much a source offers.
fn candidates_from(items: &Table) -> mlua::Result<(Vec<Candidate>, bool)> {
    let mut candidates = Vec::new();
    for entry in items.sequence_values::<mlua::Value>() {
        if candidates.len() == CANDIDATE_CAP {
            // Reached only with a row still unread, so the loss is real.
            return Ok((candidates, true));
        }
        if let Some(candidate) = candidate_from_value(entry?)? {
            candidates.push(candidate);
        }
    }
    Ok((candidates, false))
}

/// What `__open` anchors the session to: a buffer offset (the
/// mark-anchored site) or the command line, whose prefix arrives by value.
enum OpenTarget {
    Buffer { anchor_offset: usize },
    CommandLine { prefix: String },
}

/// Returns the new session's generation — the handle a parked gather's
/// install must present — or `None` when nothing opened.
fn open(
    lua: &Lua,
    view_id: ViewId,
    target: OpenTarget,
    items: Vec<Candidate>,
    clipped: &ClipReport,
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

    // At most one session per view: a re-trigger replaces, freeing the
    // old anchor before minting the new one.
    let (old, generation) = with_state(lua, |state| {
        let generation = state.next_generation;
        state.next_generation += 1;
        (state.sessions.remove(&view_id), generation)
    });
    let had_old = old.is_some();
    if had_old {
        // The superseded session is dead before the successor exists: this
        // runs inside `__open`, so the policy layer clears the old view
        // entry here and writes the new one when `__open` returns. Reversing
        // the order would have the notification erase the successor's own
        // bookkeeping.
        notify_session_end(lua, view_id);
    }

    let minted: Option<(SessionSite, String, String)> = match lua.app_data_mut::<Editor>() {
        Some(mut editor) => {
            if let Some(old) = &old {
                free_anchor(&mut editor, old);
            }
            match target {
                OpenTarget::Buffer { anchor_offset } => mint(&mut editor, view_id, anchor_offset),
                OpenTarget::CommandLine { prefix } => editor
                    .view(view_id)
                    .map(|view| (SessionSite::CommandLine, prefix, view.state().to_owned())),
            }
        }
        None => None,
    };

    let opened = minted.and_then(|(site, prefix, state_name)| {
        let mut session = Session {
            site,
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
        clipped.apply(&mut session.store);
        refilter(&mut session, &prefix);
        if session.store.ranked().is_empty() && !geometry.allow_empty {
            // Nothing to show: free any mark and report failure rather than
            // opening an invisible session.
            if let Some(mut editor) = lua.app_data_mut::<Editor>() {
                free_anchor(&mut editor, &session);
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
    if let Some(mut editor) = lua.app_data_mut::<Editor>() {
        free_anchor(&mut editor, &session);
    }
    with_state(lua, |state| {
        bump_epoch(state, view_id);
        if auto_enabled {
            // An explicit close's own edit (accept's insertion) must not
            // re-open the menu at this segment's sweep.
            state.auto_suppressed.insert(view_id);
        }
    });
    notify_session_end(lua, view_id);
    true
}

/// The C-g sweep's completion leg: close every session. The sweep runs
/// after `cancel_all` has killed any parked gather trampolines, so a
/// surviving session would wait forever for installs that are no longer
/// coming (an `allow_empty` one invisibly, holding its mark and the keymap
/// `when` predicate, since only its last returning gather ever closes it).
/// Anchors free and epochs bump through the ordinary close, so every
/// client's panel erases on this segment's render; a batch racing past the
/// sweep hits the missing session at `__install` and drops.
pub fn clear(lua: &Lua) {
    let views: Vec<ViewId> = lua
        .app_data_ref::<CompletionState>()
        .map(|state| state.sessions.keys().copied().collect())
        .unwrap_or_default();
    for view in views {
        close(lua, view);
    }
}

/// Cycle the selection by `delta`, passing through "nothing selected" at
/// either end (`None` is a real position, and it is how `<cr>` gets
/// back to meaning newline).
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

/// Select candidate `row` (0-based), wherever the selection was. `false`,
/// with nothing moved, when there is no such candidate.
fn select_row(lua: &Lua, view_id: ViewId, row: usize) -> bool {
    with_state(lua, |state| {
        let Some(session) = state.sessions.get_mut(&view_id) else {
            return false;
        };
        if row >= session.store.ranked().len() {
            return false;
        }
        session.selected = Some(row);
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
                extend_right: table.get::<Option<u32>>("replace_after")?.unwrap_or(0),
                caret_offset: table.get("caret_offset")?,
                data,
            }))
        }
        _ => Ok(None),
    }
}

/// Minimum length of a word the buffer-word source offers, when its options
/// table does not say: two-character words are noise next to the prefix that
/// selected them.
const DEFAULT_WORD_MIN_LEN: usize = 3;

/// Read a `__scan_words` / `__stage_words` options table. `limit` is clamped
/// to [`WORD_CANDIDATE_LIMIT`]: the engine sets the bound, so no caller can
/// ask a scan to cost more than the source is allowed to serve.
fn scan_options(opts: Option<&Table>) -> mlua::Result<(usize, Option<String>, usize)> {
    let Some(opts) = opts else {
        return Ok((DEFAULT_WORD_MIN_LEN, None, WORD_CANDIDATE_LIMIT));
    };
    Ok((
        opts.get::<Option<usize>>("min_len")?
            .unwrap_or(DEFAULT_WORD_MIN_LEN),
        opts.get::<Option<String>>("exclude")?,
        opts.get::<Option<usize>>("limit")?
            .unwrap_or(WORD_CANDIDATE_LIMIT)
            .min(WORD_CANDIDATE_LIMIT),
    ))
}

/// The bounded scan behind `iota.completion.__prefix_start`: word
/// characters immediately before `head`. Looks back at most
/// `PREFIX_SCAN_MAX + 4` bytes (4 = the longest UTF-8 scalar) so the window
/// always has enough content to tell a run that merely reaches the cap from
/// one that exceeds it, without scanning further than that to find out. A
/// run longer than the cap is reported as no prefix rather than truncated to
/// a partial, possibly-misleading one; a run of exactly the cap length is
/// still found whole. The in-loop cap check, not a window-exhausted guard,
/// is what enforces this: whenever the window was clamped by the `+4`
/// padding rather than by `line_start`, it is already wide enough that an
/// all-word run trips the cap before the loop can run out of window, so
/// falling through to the end always means the window reached `line_start`.
fn bounded_prefix_start(buffer: &iota_core::buffer::Buffer, head: usize) -> Option<usize> {
    let line = buffer.byte_to_line(head).ok()?;
    let line_start = buffer.line_to_byte(line).ok()?;
    let mut window_start = head.saturating_sub(PREFIX_SCAN_MAX + 4).max(line_start);
    while window_start < head && !buffer.is_char_boundary(window_start) {
        window_start += 1;
    }
    let before = buffer.slice(window_start, head).ok()?;
    let mut start = head;
    let mut scanned = 0usize;
    for c in before.chars().rev() {
        if !is_word_char(c) {
            return Some(start);
        }
        scanned += c.len_utf8();
        if scanned > PREFIX_SCAN_MAX {
            return None;
        }
        start -= c.len_utf8();
    }
    Some(start)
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
                let (candidates, truncated) = candidates_from(&items)?;
                // `opts.clipped_sources` names sources whose synchronous
                // batch is already short of what they had, because a scan
                // bounded itself. The merged batch does not record this: it
                // arrives with every source's rows in it.
                let clipped = ClipReport {
                    sources: match &opts {
                        Some(opts) => opts
                            .get::<Option<Vec<String>>>("clipped_sources")?
                            .unwrap_or_default(),
                        None => Vec::new(),
                    },
                    truncated,
                };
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
                // The commandline site: `opts.site = "commandline"` anchors to
                // the echo area with the prefix passed by value; the buffer
                // site reads `anchor_offset`.
                let commandline = match &opts {
                    Some(opts) => {
                        opts.get::<Option<String>>("site")?.as_deref() == Some("commandline")
                    }
                    None => false,
                };
                let target = if commandline {
                    let prefix = match &opts {
                        Some(opts) => opts.get::<Option<String>>("prefix")?.unwrap_or_default(),
                        None => String::new(),
                    };
                    OpenTarget::CommandLine { prefix }
                } else {
                    OpenTarget::Buffer { anchor_offset }
                };
                // The generation (truthy) doubles as "opened"; parked
                // gathers present it at `__install`.
                Ok(open(lua, view_id, target, candidates, &clipped, geometry))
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

    // A parked source's batch landing: install into the session's
    // store *if* `generation` still names the live session (a batch
    // for a dead or replaced session drops here). The query is already set,
    // so the batch is ranked against the current prefix, which is the goal of
    // the mark-anchored design. Returns the store's total
    // candidate count, or nil when superseded. `opts.replace` swaps the
    // source's previous batch (the isIncomplete re-query); `opts.incomplete`
    // arms the re-query-on-prefix-change consult; `opts.clipped`
    // says the source is serving less than it had (the `(clipped)` footer).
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
                let (candidates, truncated) = candidates_from(&items)?;
                let (source, incomplete, replace, clipped) = match &opts {
                    Some(opts) => (
                        opts.get::<Option<String>>("source")?,
                        opts.get::<Option<bool>>("incomplete")?.unwrap_or(false),
                        opts.get::<Option<bool>>("replace")?.unwrap_or(false),
                        opts.get::<Option<bool>>("clipped")?.unwrap_or(false),
                    ),
                    None => (None, false, false, false),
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
                    if clipped || truncated {
                        // The source lost candidates before the engine saw
                        // them: a response truncated ahead of conversion, a
                        // scan that bounded itself, or a batch too long to
                        // cross. This is one source's batch, so the loss is
                        // attributed to it. Marked after the install, since a
                        // replace retracts the source's previous claim on the
                        // way in.
                        session.store.mark_clipped(source.as_deref());
                    }
                    session.incomplete = incomplete;
                    let total = session.store.total();
                    if installed || replace {
                        // The rows under any selection have changed (the
                        // refilter rule); an install that changed nothing
                        // repaints nothing.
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

    // The commandline site's prefix push: the line handlers call
    // this on every change instead of the engine sweeping, because a
    // commandline keystroke already runs Lua and there is no hot path to
    // protect. Buffer sessions refuse it: the sweep derives their prefix.
    completion.set(
        "__update_query",
        lua.create_function(|lua, (view, prefix): (UserDataRef<ViewHandle>, String)| {
            let view_id = view.view_id();
            drop(view);
            Ok(with_state(lua, |state| {
                let Some(session) = state.sessions.get_mut(&view_id) else {
                    return false;
                };
                if !matches!(session.site, SessionSite::CommandLine) {
                    return false;
                }
                if session.last_prefix != prefix {
                    refilter(session, &prefix);
                    bump_epoch(state, view_id);
                }
                true
            }))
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
        "__select_row",
        lua.create_function(|lua, (view, row): (UserDataRef<ViewHandle>, usize)| {
            let view_id = view.view_id();
            drop(view);
            Ok(select_row(lua, view_id, row))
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

    // The word-prefix boundary (Unicode-correct): the byte
    // offset where the prefix before the primary head starts. It uses the
    // same predicate as the sweep, so the trigger anchors exactly where the
    // sweep's liveness check expects. Bounded to PREFIX_SCAN_MAX bytes:
    // a run longer than the cap is not reported as a prefix at all, rather
    // than truncated to a partial, possibly-misleading one; a run of exactly
    // the cap length is still found whole.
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
            Ok(bounded_prefix_start(buffer, head))
        })?,
    )?;

    // The buffer-word scan: one pass over the rope in Rust, with the
    // dedup, the length filter and the typed-prefix exclusion done before
    // anything crosses. `opts` = `{ min_len, exclude, limit }`. Returns the
    // words and whether the limit cut the scan short — the source hands that
    // flag on as its batch's `clipped`.
    completion.set(
        "__scan_words",
        lua.create_function(
            |lua, (buffer, opts): (UserDataRef<BufferHandle>, Option<Table>)| {
                let buffer_id = buffer.id();
                drop(buffer);
                let (min_len, exclude, limit) = scan_options(opts.as_ref())?;
                let Some(editor) = lua.app_data_ref::<Editor>() else {
                    return Ok((Vec::new(), false));
                };
                let Some(buffer) = editor.buffer(buffer_id) else {
                    return Ok((Vec::new(), false));
                };
                Ok(collect_words(
                    &buffer.text(),
                    min_len,
                    exclude.as_deref(),
                    limit,
                ))
            },
        )?,
    )?;

    // The parked half of the same scan: snapshot the buffer's store
    // under the editor borrow, stage it after the borrow drops, and hand
    // back the token the source yields a `word_scan` effect with.
    completion.set(
        "__stage_words",
        lua.create_function(
            |lua, (buffer, opts): (UserDataRef<BufferHandle>, Option<Table>)| {
                let buffer_id = buffer.id();
                drop(buffer);
                let (min_len, exclude, limit) = scan_options(opts.as_ref())?;
                let store = {
                    let editor = lua
                        .app_data_ref::<Editor>()
                        .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
                    let buffer = editor
                        .buffer(buffer_id)
                        .ok_or_else(|| mlua::Error::external("buffer closed"))?;
                    buffer.snapshot_store()
                };
                crate::word_jobs::stage(lua, store, min_len, exclude, limit)
            },
        )?,
    )?;

    // Consume a landed word scan on the resumed segment. `words` is nil when
    // the token names no completed scan — swept by C-g, or canceled with
    // the gather — which the source reports as a cancellation rather than an
    // empty batch.
    completion.set(
        "__take_words",
        lua.create_function(|lua, token: u64| {
            Ok(match crate::word_jobs::take_result(lua, token) {
                Some((words, clipped)) => (Some(words), clipped),
                None => (None, false),
            })
        })?,
    )?;

    // The auto-gate cache: Lua policy pushes "is completion.auto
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

    // The accept handoff: what to insert, the current prefix
    // (read through the anchor mark so it is current by construction), the
    // text either side of it the candidate's edit also covers (`before` and
    // `after`, which is how the engine expresses a server textEdit range that
    // takes precedence over the session's own span), the stripped-snippet
    // caret, and the resolve back-reference. The edit itself is Lua policy
    // (`iota.completion.accept`).
    completion.set(
        "__accept_info",
        lua.create_function(|lua, view: UserDataRef<ViewHandle>| {
            let view_id = view.view_id();
            drop(view);
            let (candidate, site, last_prefix) = {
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
                let site = match session.site {
                    SessionSite::Buffer { buffer, anchor, .. } => Some((buffer, anchor)),
                    SessionSite::CommandLine => None,
                };
                (candidate.clone(), site, session.last_prefix.clone())
            };
            // The session's live offsets, read before the accept mutates
            // anything: the reference an LSP item's eager extras are
            // remapped onto.
            let mut offsets: Option<(usize, usize)> = None;
            let (site_name, prefix, before, after) = match site {
                Some((buffer_id, anchor)) => {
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
                    // The spans either side of the prefix that the edit
                    // extends over, re-anchored through live positions: the
                    // left count from the anchor mark, the right count from
                    // the head. Both are read as *text* so accept can test
                    // each cursor against them rather than trusting a byte
                    // count at a position it has not looked at.
                    let left = (candidate.extend_left as usize).min(anchor_offset);
                    let before = buffer
                        .slice(anchor_offset - left, anchor_offset)
                        .unwrap_or_default();
                    let right = (candidate.extend_right as usize)
                        .min(buffer.len_bytes().saturating_sub(head));
                    let after = buffer.slice(head, head + right).unwrap_or_default();
                    offsets = Some((anchor_offset, head));
                    ("buffer", prefix, before, after)
                }
                // Commandline: the prefix is whatever the policy layer last
                // pushed in (`__update_query`), and that layer edits the line
                // with its `ctx.replace`, so no offsets cross here.
                None => ("commandline", last_prefix, String::new(), String::new()),
            };
            let info = lua.create_table()?;
            info.set("site", site_name)?;
            info.set("text", candidate.insert_text.unwrap_or(candidate.label))?;
            info.set("prefix", prefix)?;
            if !before.is_empty() {
                info.set("before", before)?;
            }
            if !after.is_empty() {
                info.set("after", after)?;
            }
            if let Some(caret) = candidate.caret_offset {
                info.set("caret_offset", caret)?;
            }
            if let Some((anchor_offset, head)) = offsets {
                info.set("anchor", anchor_offset)?;
                info.set("head", head)?;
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

    use std::time::Duration;

    use super::*;
    use crate::buffer::BufferHandle;
    use crate::command::Dispatcher;
    use crate::runtime::LuaRuntime;
    use crate::scheduler::Scheduler;
    use crate::ui;

    /// A runtime with the full core policy layer, one buffer, and one view,
    /// exposed to Lua as `buf` / `view` (like the diagnostics fixture, plus
    /// the view that sessions are keyed on).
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
        assert!(matches!(
            data.anchor,
            PanelDataAnchor::Text { line: 0, col: 18 }
        ));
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

        // Typing narrows the prefix; the selection resets because the rows
        // under it changed.
        runtime.exec("view:insert('l')").unwrap();
        sweep(runtime.lua(), None);
        assert_eq!(panel_labels(runtime.lua(), view), ["hello", "help"]);
        runtime
            .exec("assert(iota.completion.selected(view) == nil)")
            .unwrap();

        // A prefix matching nothing closes the panel but not the session
        // (typing more may match again).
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
        // No session: the sweep must not create state or bump epochs.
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

    // ── The candidate engine ─────────────────────────────────────────

    #[tokio::test]
    async fn fuzzy_matching_ranks_tighter_matches_first() {
        // "spl" is a prefix of "split" only, so a starts_with filter would not
        // show "spawn_local". The engine matches both and ranks the tighter
        // run first.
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
        // the modal-package escape) ends the session.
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
        // Empty prefix (caret after a space): legal, sources decide.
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
        // A full page plus the `(clipped)` footer.
        assert_eq!(labels.len(), 11);
        assert_eq!(labels.last().unwrap(), "(clipped)");
    }

    /// A session over 10 001 words, more than a page and more than the store
    /// keeps, with the selection on the 12th: the page starts at the third.
    fn flooded_session() -> (LuaRuntime, ViewId) {
        let (runtime, _, view) = setup("zz ");
        runtime
            .exec(
                r#"
                view:apply_operator({}, { buf:len_bytes() })
                iota.completion.register{
                  name = "test-flood",
                  complete = function(ctx)
                    local t = {}
                    for i = 1, 10001 do t[i] = string.format("w%05d", i) end
                    return t
                  end,
                }
                assert(iota.completion.trigger(view))
                iota.completion.select(view, 12)
                assert(iota.completion.selected(view) == 12)
                "#,
            )
            .unwrap();
        (runtime, view)
    }

    #[tokio::test]
    async fn clicking_a_candidate_accepts_it() {
        let (runtime, view) = flooded_session();
        assert_eq!(panel_labels(runtime.lua(), view)[1], "w00004");
        let serial = crate::panel::epoch(runtime.lua(), view);
        let target = crate::panel::click_target(runtime.lua(), view, serial, 1).unwrap();
        assert_eq!((target.producer.as_str(), target.row), ("completion", 3));
        runtime
            .exec(
                r#"
                iota.command.run({ view = view, buffer = buf }, "panel-click",
                                 { "completion", "3", "0" })
                assert(buf:text() == "zz w00004", buf:text())
                assert(not iota.completion.active(view))
                -- With the session gone there is nothing to click.
                assert(not iota.completion.click(view, 0))
                assert(buf:text() == "zz w00004", buf:text())
                "#,
            )
            .unwrap();
    }

    #[tokio::test]
    async fn clicking_the_clipped_footer_does_nothing() {
        let (runtime, view) = flooded_session();
        assert_eq!(
            panel_labels(runtime.lua(), view).last().unwrap(),
            "(clipped)"
        );
        let serial = crate::panel::epoch(runtime.lua(), view);
        let target = |row| crate::panel::click_target(runtime.lua(), view, serial, row);
        assert_eq!(target(9).map(|target| target.row), Some(11));
        // The 13th candidate exists, but the row after the page is the footer.
        assert_eq!(target(10), None);
        assert_eq!(target(11), None);
        // A row past the candidates moves nothing.
        runtime
            .exec(
                r#"
                assert(not iota.completion.click(view, 1000000))
                assert(iota.completion.selected(view) == 12)
                assert(buf:text() == "zz ")
                "#,
            )
            .unwrap();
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
                -- multi-byte boundary, as a byte pattern would.
                assert(iota.completion.__prefix_start(view) == buf:len_bytes() - 3)
                iota.completion.register{
                  name = "test-unicode",
                  complete = function(ctx) return { "h\u{e9}llo" } end,
                }
                assert(iota.completion.trigger(view))
                "#,
            )
            .unwrap();
        // The buffer-word source offers the buffer's own `héllo` beside the
        // test source's (one word class for scan and anchor); sources
        // are not deduplicated against each other.
        let labels = panel_labels(runtime.lua(), view);
        assert!(!labels.is_empty());
        assert!(labels.iter().all(|l| l == "h\u{e9}llo"), "{labels:?}");
    }

    #[tokio::test]
    async fn prefix_scan_is_bounded() {
        // A run longer than PREFIX_SCAN_MAX (512) is rejected, not reported
        // as a partial prefix.
        let (runtime, _, _view) = setup(&"a".repeat(600));
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec("assert(iota.completion.__prefix_start(view) == nil)")
            .unwrap();

        // A run under the cap, with non-word content before it on the same
        // line (so the scan stops on that boundary, not by exhausting the
        // window), is reported whole.
        let mut text = "#".repeat(200);
        text.push_str(&"a".repeat(500));
        let (runtime, _, _view) = setup(&text);
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec("assert(iota.completion.__prefix_start(view) == 200)")
            .unwrap();
    }

    #[tokio::test]
    async fn prefix_scan_accepts_a_run_of_exactly_the_cap_length() {
        // A run of exactly PREFIX_SCAN_MAX (512) bytes is not longer than
        // the cap, so it must still be found whole: the scan has to tell
        // "exactly at cap" apart from "over cap".
        let mut text = "#".repeat(200);
        text.push_str(&"a".repeat(512));
        let (runtime, _, _view) = setup(&text);
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec("assert(iota.completion.__prefix_start(view) == 200)")
            .unwrap();
    }

    #[tokio::test]
    async fn prefix_scan_window_snaps_off_a_split_scalar() {
        // The 4-byte scalar at bytes [0, 4) is what the raw window start
        // (head - (512 + 4) = 518 - 516 = 2) lands inside. The scan must
        // snap forward to a boundary rather than fail to slice there, and
        // the split character sits well outside the real prefix so the
        // 512-byte word run at the end is still found whole.
        let mut text = String::from("\u{1F600}");
        text.push_str("##");
        text.push_str(&"a".repeat(512));
        assert_eq!(text.len(), 518);

        let (runtime, _, _view) = setup(&text);
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec("assert(iota.completion.__prefix_start(view) == 6)")
            .unwrap();
    }

    #[tokio::test]
    async fn paste_of_an_over_cap_word_run_closes_the_session_without_a_re_slice() {
        // A bracketed paste lands as one TextInput (DESIGN §5), so a session
        // left open must handle the pasted run arriving whole, not char by
        // char. Without the bound in session_verdict, an all-word run of any
        // length would be re-sliced from anchor..head and pass
        // `is_word_char`: the session would stay open and the cost of the next
        // sweep would scale with the paste. Closing here (rather than
        // refiltering, slowly, on a still valid word-char prefix) shows that
        // the cap fired ahead of the slice.
        let (runtime, _, view) = setup("hello help he");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec("assert(iota.completion.trigger(view))")
            .unwrap();
        assert!(is_active(runtime.lua(), view));

        runtime.exec("view:insert(string.rep('a', 600))").unwrap();
        sweep(runtime.lua(), None);
        assert!(!is_active(runtime.lua(), view));
        assert!(panel(runtime.lua(), view).is_none());
    }

    // ── The auto trigger ─────────────────────────────────────────────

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

        // The suppression lasts one segment: typing afterward auto-opens.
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

    #[tokio::test]
    async fn mode_carried_auto_arms_on_definition_alone() {
        let (runtime, _, view) = setup("alpha other\n");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        // No `iota.settings.set` anywhere in this test: a mode's own
        // `settings` table is the only place `completion.auto` is written.
        // The mode must also be active on the buffer for its `settings` to
        // resolve at all. Drive that through `buffer-open`, the real
        // detection/enter path, rather than poking `__active` directly.
        runtime
            .exec(
                r#"
                iota.mode.define("test-lang", {
                  activate = { extensions = { "tl" } },
                  settings = { ["completion.auto"] = true },
                })
                iota.hook.run("buffer-open", { buffer = buf, view = view, path = "x.tl" })
                "#,
            )
            .unwrap();
        // First auto-on sweep records a baseline only — defining the mode
        // must not fire on a stale delta.
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(not iota.completion.active(view))")
            .unwrap();

        // Below auto_min_chars (2): the consult declines.
        runtime.exec("view:insert('a')").unwrap();
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(not iota.completion.active(view))")
            .unwrap();

        // The second char reaches the threshold: the mode-defined event
        // armed the cache at definition time, with no setting-changed event
        // ever firing.
        runtime.exec("view:insert('l')").unwrap();
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(iota.completion.active(view))")
            .unwrap();
        assert_eq!(panel_labels(runtime.lua(), view), ["alpha"]);
    }

    #[tokio::test]
    async fn mode_redefinition_without_the_setting_disarms_it() {
        let (runtime, _, view) = setup("alpha almost\n");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(
                r#"
                iota.mode.define("test-lang", {
                  activate = { extensions = { "tl" } },
                  settings = { ["completion.auto"] = true },
                })
                iota.hook.run("buffer-open", { buffer = buf, view = view, path = "x.tl" })
                "#,
            )
            .unwrap();
        // First auto-on sweep records a baseline only.
        sweep(runtime.lua(), Some(view));
        runtime.exec("view:insert('al')").unwrap();
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(iota.completion.active(view))")
            .unwrap();

        // Redefining the same mode without the setting drops the cache back
        // down, because no other scope carries `completion.auto`. Close the
        // session the earlier typing opened so the disarm shows up as "does not
        // reopen" rather than "the old session is still sitting there".
        runtime
            .exec(r#"iota.mode.define("test-lang", {})"#)
            .unwrap();
        runtime.exec("iota.completion.dismiss(view)").unwrap();
        runtime.exec("view:insert('al')").unwrap();
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(not iota.completion.active(view))")
            .unwrap();
    }

    #[tokio::test]
    async fn buffer_scoped_settings_set_still_arms() {
        let (runtime, _, view) = setup("alpha almost\n");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(r#"iota.settings.set("completion.auto", true, { buffer = buf })"#)
            .unwrap();
        // First auto-on sweep records a baseline only.
        sweep(runtime.lua(), Some(view));
        runtime.exec("view:insert('al')").unwrap();
        sweep(runtime.lua(), Some(view));
        runtime
            .exec("assert(iota.completion.active(view))")
            .unwrap();
    }

    // ── Generations, installs, rich accepts ──────────────────────────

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
                -- A batch presenting a dead generation drops at the seam.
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
                -- (the point of the mark-anchored design).
                assert(iota.completion.__install(view, gen, { "helper", "hectic" },
                  { source = "x", replace = true }) == 2)
                "#,
            )
            .unwrap();
        assert_eq!(panel_labels(runtime.lua(), view), ["helper"]);
    }

    #[tokio::test]
    async fn accept_extends_left_of_the_anchor_when_the_candidate_says_so() {
        // The dot-file case: the anchor sits after the "." (not a word char),
        // and the candidate replaces through it (the server textEdit form).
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
    async fn accept_extends_right_of_the_caret_and_projects_each_side_apart() {
        // "ab() ab() ab[] zz()" — the candidate replaces "ab" plus the "()"
        // after the caret. The two sides are projected onto every cursor
        // independently: cursor 3 keeps its "[]" while its "ab" goes, and
        // cursor 4 loses its "()" while its "zz" stays.
        let (runtime, _, _view) = setup("ab() ab() ab[] zz()");
        runtime
            .exec(
                r#"
                view:apply_operator({}, { 2 })
                for _, at in ipairs({ 7, 12, 17 }) do view:add_cursor(at) end
                iota.completion.register{
                  name = "test-call",
                  complete = function(ctx)
                    return { { label = "absolute", replace_after = 2 } }
                  end,
                }
                assert(iota.completion.trigger(view))
                iota.completion.select(view, 1)
                assert(iota.completion.accept(view))
                assert(buf:text() == "absolute absolute absolute[] zzabsolute", buf:text())
                "#,
            )
            .unwrap();
    }

    #[tokio::test]
    async fn a_secondary_cursor_inside_a_multibyte_char_falls_back_to_insertion() {
        // "alpha a é" bytes: a0..a4, ' '5, 'a'6, ' '7, 'é'8..9. The primary
        // completes the "a" at 6..7, so the replaced span is one byte — and
        // one byte back from the second cursor at the buffer end lands
        // *inside* 'é'. That span cannot match; it must not be an error
        // either, or the accept dies at an unrelated cursor.
        let (runtime, _, _view) = setup("alpha a é");
        runtime
            .exec(
                r#"
                view:apply_operator({}, { 7 })
                view:add_cursor(10)
                assert(iota.completion.trigger(view))
                iota.completion.select(view, 1)
                assert(iota.completion.accept(view))
                assert(buf:text() == "alpha alpha éalpha", buf:text())
                "#,
            )
            .unwrap();
    }

    #[tokio::test]
    async fn accept_probes_every_cursor_across_multibyte_neighbours() {
        // One cursor per way the two-byte replaced span "wo" can fail to
        // resolve behind a caret: under the buffer start (0 and 1), inside a
        // CJK scalar (11), on a boundary whose text differs (15, the
        // combining acute), and inside an emoji ZWJ sequence's last scalar
        // (34). Only the primary's own span matches.
        let text = "word 日本 e\u{301} \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F466} wo";
        assert_eq!(text.len(), 37);
        let (runtime, _, _view) = setup(text);
        runtime
            .exec(
                r#"
                view:apply_operator({}, { 37 })
                for _, at in ipairs({ 0, 1, 11, 15, 34 }) do view:add_cursor(at) end
                assert(iota.completion.trigger(view))
                iota.completion.select(view, 1)
                assert(iota.completion.accept(view))
                local acute, zwj = utf8.char(0x301), utf8.char(0x200D)
                local family = utf8.char(0x1F468) .. zwj .. utf8.char(0x1F469)
                  .. zwj .. utf8.char(0x1F466)
                local expected = "wordwwordord 日本" .. "word e" .. acute
                  .. "word " .. family .. "word word"
                assert(buf:text() == expected, buf:text())
                "#,
            )
            .unwrap();
    }

    // ── Sites and the remaining sources ──────────────────────────────

    /// Type into the open command line the way the router would: through
    /// the state's fallback handler.
    fn commandline_type(runtime: &LuaRuntime, text: &str) {
        runtime
            .exec(&format!(
                "iota.state.__defs['command-line'].fallback({{ view = view, text = '{text}' }})"
            ))
            .unwrap();
    }

    #[tokio::test]
    async fn commandline_completion_lists_commands_and_rewrites_the_line() {
        let (runtime, _, view) = setup("");
        runtime
            .exec("iota.commandline.enter({ view = view }, ':')")
            .unwrap();
        commandline_type(&runtime, "comp");
        runtime
            .exec(
                r#"
                assert(iota.commandline.complete(view))
                assert(iota.completion.active(view))
                "#,
            )
            .unwrap();
        // The commandline site anchors to the echo area, and the command
        // source serves registry names against the first token.
        let data = panel(runtime.lua(), view).unwrap();
        assert!(matches!(data.anchor, PanelDataAnchor::EchoArea));
        let labels = panel_labels(runtime.lua(), view);
        assert!(
            labels.iter().any(|l| l.contains("completion-accept")),
            "{labels:?}"
        );

        // Typing refines through the Lua-driven query push, not the sweep.
        commandline_type(&runtime, "letion-di");
        let labels = panel_labels(runtime.lua(), view);
        assert!(
            labels.iter().any(|l| l.contains("completion-dismiss")),
            "{labels:?}"
        );
        assert!(
            !labels.iter().any(|l| l.contains("completion-next")),
            "{labels:?}"
        );

        // Accept rewrites the token in the line and keeps the entry open.
        runtime
            .exec(
                r#"
                iota.completion.select(view, 1)
                assert(iota.completion.accept(view))
                assert(iota.commandline.line(view) == "completion-dismiss",
                       tostring(iota.commandline.line(view)))
                assert(not iota.completion.active(view))
                assert(view:state() == "command-line")
                "#,
            )
            .unwrap();
    }

    #[tokio::test]
    async fn the_command_source_carries_each_description_as_its_detail() {
        let (runtime, _, view) = setup("");
        runtime
            .exec("iota.commandline.enter({ view = view }, ':')")
            .unwrap();
        commandline_type(&runtime, "save");
        runtime
            .exec("assert(iota.commandline.complete(view))")
            .unwrap();
        // The detail is the row's last span, after the label.
        let data = panel(runtime.lua(), view).unwrap();
        let row = data
            .rows
            .iter()
            .find(|row| row.first().is_some_and(|(label, _)| label == "save"))
            .unwrap();
        assert_eq!(
            row.last().unwrap().0,
            " Save the buffer, asking for a path if it has none",
            "{row:?}"
        );
    }

    #[tokio::test]
    async fn commandline_cr_submits_without_a_selection_and_accepts_with_one() {
        let (runtime, _, _view) = setup("");
        runtime
            .exec("iota.commandline.enter({ view = view }, ':')")
            .unwrap();
        commandline_type(&runtime, "comp");
        runtime
            .exec(
                r#"
                assert(iota.commandline.complete(view))
                local cr = iota.state.__defs['command-line'].keymaps['<cr>'].run
                -- No selection: <cr> means submit — the popup dies with the
                -- entry (an unknown command just reports).
                cr({ view = view })
                assert(not iota.completion.active(view))
                assert(view:state() ~= "command-line")
                "#,
            )
            .unwrap();
    }

    #[tokio::test]
    async fn commandline_escape_dismisses_the_popup_before_the_entry() {
        let (runtime, _, _view) = setup("");
        runtime
            .exec("iota.commandline.enter({ view = view }, ':')")
            .unwrap();
        commandline_type(&runtime, "comp");
        runtime
            .exec(
                r#"
                assert(iota.commandline.complete(view))
                local esc = iota.state.__defs['command-line'].keymaps['<esc>'].run
                esc({ view = view })
                assert(not iota.completion.active(view))
                assert(view:state() == "command-line", view:state())
                esc({ view = view })
                assert(view:state() ~= "command-line")
                "#,
            )
            .unwrap();
    }

    #[tokio::test]
    async fn commandline_session_dies_with_the_state() {
        let (runtime, _, view) = setup("");
        runtime
            .exec("iota.commandline.enter({ view = view }, ':')")
            .unwrap();
        commandline_type(&runtime, "comp");
        runtime
            .exec("assert(iota.commandline.complete(view))")
            .unwrap();
        // A state transition (submit, cancel, anything) ends a commandline
        // session, applied by the ordinary sweep.
        runtime.exec("view:set_state('insert')").unwrap();
        sweep(runtime.lua(), None);
        runtime
            .exec("assert(not iota.completion.active(view))")
            .unwrap();
        assert!(panel(runtime.lua(), view).is_none());
    }

    /// A dispatcher wired for the io-effect path (the path source parks on
    /// `list_dir`), a tempdir to complete against, and a buffer whose text
    /// is `{text_prefix}{tempdir}{token_tail}` with the caret at the end.
    fn path_fixture(
        text_prefix: &str,
        token_tail: &str,
    ) -> (LuaRuntime, ViewId, Dispatcher, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let root = camino::Utf8PathBuf::from_path_buf(dir.path().to_path_buf()).unwrap();
        fs_err::write(root.join("alpha.txt").as_std_path(), "").unwrap();
        fs_err::write(root.join("almond.txt").as_std_path(), "").unwrap();
        fs_err::write(root.join(".gitignore").as_std_path(), "").unwrap();
        fs_err::create_dir(root.join("beta").as_std_path()).unwrap();
        let text = format!("{text_prefix}{root}{token_tail}");
        let (runtime, _, view) = setup(&text);
        crate::io_effects::install(runtime.lua()).unwrap();
        let dispatcher = Dispatcher::new(Arc::new(Scheduler::new(Handle::current())));
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        (runtime, view, dispatcher, dir)
    }

    async fn pump_all(runtime: &LuaRuntime, dispatcher: &mut Dispatcher) {
        for _ in 0..400 {
            let _ = dispatcher
                .pump_blocking(runtime.lua(), Duration::from_millis(5))
                .unwrap();
            if dispatcher.parked_count() == 0 {
                return;
            }
        }
        panic!("parked command never resumed");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn path_source_lists_the_directory_and_accepts_an_entry() {
        let (runtime, view, mut dispatcher, dir) = path_fixture("see ", "/al");
        runtime
            .exec(
                "iota.command.define('t-trig', function() ok = iota.completion.trigger(view) end)",
            )
            .unwrap();
        dispatcher.dispatch(runtime.lua(), "t-trig").unwrap();
        runtime.exec("assert(ok == true)").unwrap();
        // The path source parked on the list_dir effect; the trampoline
        // dispatches from the spawn queue and installs on resume.
        dispatcher.drain_spawns(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 1);
        pump_all(&runtime, &mut dispatcher).await;

        let labels = panel_labels(runtime.lua(), view);
        assert!(labels.iter().any(|l| l.contains("alpha.txt")), "{labels:?}");
        assert!(
            labels.iter().any(|l| l.contains("almond.txt")),
            "{labels:?}"
        );
        // Query "al": the dir and the dot-file filter out; hidden stays
        // hidden by default anyway (completion.path_hidden).
        assert!(!labels.iter().any(|l| l.contains("beta")), "{labels:?}");
        assert!(
            !labels.iter().any(|l| l.contains(".gitignore")),
            "{labels:?}"
        );

        runtime
            .exec(
                r#"
                iota.completion.select(view, 1)
                assert(iota.completion.accept(view))
                assert(buf:text():match("/almond%.txt$"), buf:text())
                "#,
            )
            .unwrap();
        drop(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn path_source_extends_over_a_dot_basename() {
        // "{dir}/.gi" — the engine prefix is "gi"; the source's
        // `replace_before` covers the dot, so accept produces
        // "{dir}/.gitignore" (typing the dot also reveals hidden entries).
        let (runtime, view, mut dispatcher, dir) = path_fixture("", "/.gi");
        runtime
            .exec(
                "iota.command.define('t-trig', function() ok = iota.completion.trigger(view) end)",
            )
            .unwrap();
        dispatcher.dispatch(runtime.lua(), "t-trig").unwrap();
        dispatcher.drain_spawns(runtime.lua());
        pump_all(&runtime, &mut dispatcher).await;
        let labels = panel_labels(runtime.lua(), view);
        assert!(
            labels.iter().any(|l| l.contains(".gitignore")),
            "{labels:?}"
        );
        runtime
            .exec(
                r#"
                iota.completion.select(view, 1)
                assert(iota.completion.accept(view))
                assert(buf:text():match("/%.gitignore$"), buf:text())
                "#,
            )
            .unwrap();
        drop(dir);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_mid_list_park_leaves_nothing_behind() {
        let (runtime, view, mut dispatcher, dir) = path_fixture("see ", "/al");
        runtime
            .exec("iota.command.define('t-trig', function() iota.completion.trigger(view) end)")
            .unwrap();
        dispatcher.dispatch(runtime.lua(), "t-trig").unwrap();
        dispatcher.drain_spawns(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 1);
        // The C-g sweep, mid-park: the trampoline dies, the staged listing
        // is swept, a late stash is dropped, and the session keeps
        // only its synchronous half.
        dispatcher.cancel_all();
        Dispatcher::clear_spawns(runtime.lua());
        crate::io_effects::clear(runtime.lua());
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = dispatcher
            .pump_blocking(runtime.lua(), Duration::from_millis(20))
            .unwrap();
        let labels = panel_labels(runtime.lua(), view);
        assert!(
            !labels.iter().any(|l| l.contains("alpha.txt")),
            "{labels:?}"
        );
        drop(dir);
    }

    // ── The bounded word scan ────────────────────────────────────────

    /// A buffer whose distinct-word count is one past what a scan may serve,
    /// with the caret on a `wor` prefix every one of them matches.
    fn over_limit_word_buffer() -> String {
        let mut text = String::new();
        for i in 0..=WORD_CANDIDATE_LIMIT {
            text.push_str(&format!("word{i:05} "));
        }
        text.push_str("wor");
        text
    }

    #[tokio::test]
    async fn the_word_scan_item_limit_shows_the_clipped_footer() {
        let (runtime, _, view) = setup(&over_limit_word_buffer());
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        // The bound is the source's own: the scan stops itself rather than
        // building rows for the store to drop after they have crossed.
        let (served, clipped): (usize, bool) = runtime
            .lua()
            .load(
                r#"
                local words, clipped =
                  iota.completion.__scan_words(buf, { min_len = 3, exclude = "wor" })
                return #words, clipped
                "#,
            )
            .eval()
            .unwrap();
        assert_eq!(served, WORD_CANDIDATE_LIMIT);
        assert!(clipped, "one more distinct word was there to serve");

        runtime
            .exec("assert(iota.completion.trigger(view))")
            .unwrap();
        let total: usize = runtime
            .lua()
            .load("return iota.completion.__total(view)")
            .eval()
            .unwrap();
        assert_eq!(
            total, WORD_CANDIDATE_LIMIT,
            "nothing was refused at the store: the batch already fitted"
        );
        let labels = panel_labels(runtime.lua(), view);
        assert_eq!(labels.len(), 11, "{labels:?}");
        assert_eq!(
            labels.last().unwrap(),
            "(clipped)",
            "a source that bounded its own scan owes the footer the truth"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_high_priority_source_lands_after_a_full_word_batch() {
        // A regression case end to end in Lua: a cheap local source fills the
        // store in the trigger segment while the source the user is waiting
        // for is still parked on a round trip.
        let (runtime, _, view) = setup("zz wan");
        let mut dispatcher = Dispatcher::new(Arc::new(Scheduler::new(Handle::current())));
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(&format!(
                r#"
                iota.completion.register{{
                  name = "flood",
                  complete = function()
                    local t = {{}}
                    for i = 1, {cap} do t[i] = string.format("w%05d", i) end
                    return t
                  end,
                }}
                iota.completion.register{{
                  name = "late", priority = 5,
                  complete = function()
                    iota.async.sleep(1)
                    return {{ "wanted_completion" }}
                  end,
                }}
                iota.command.define('t-trig', function()
                  ok = iota.completion.trigger(view)
                end)
                "#,
                cap = CANDIDATE_CAP,
            ))
            .unwrap();
        dispatcher.dispatch(runtime.lua(), "t-trig").unwrap();
        runtime.exec("assert(ok == true)").unwrap();
        let total: usize = runtime
            .lua()
            .load("return iota.completion.__total(view)")
            .eval()
            .unwrap();
        assert_eq!(total, CANDIDATE_CAP, "the store is full before the park");
        assert!(
            panel_labels(runtime.lua(), view).is_empty(),
            "nothing in the flood matches the prefix yet"
        );

        dispatcher.drain_spawns(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 1);
        pump_all(&runtime, &mut dispatcher).await;

        assert_eq!(
            panel_labels(runtime.lua(), view),
            ["wanted_completion", "(clipped)"],
            "the ranked source must not be locked out by the cheap one"
        );
    }

    // ── The parked word-scan tier ────────────────────────────────────

    /// A threshold small enough that a word or two of fixture text takes the
    /// background path (the `search_jobs::TINY` convention).
    const WORD_TINY: usize = 8;

    /// A runtime whose buffer-word source is tiered at `threshold`, with a
    /// dispatcher to drive the park and the caret at the end of the text.
    fn word_fixture(text: &str, threshold: usize) -> (LuaRuntime, ViewId, Dispatcher) {
        let (runtime, _, view) = setup(text);
        crate::word_jobs::install_with_threshold(runtime.lua(), threshold).unwrap();
        let dispatcher = Dispatcher::new(Arc::new(Scheduler::new(Handle::current())));
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec(
                "iota.command.define('t-trig', function() ok = iota.completion.trigger(view) end)",
            )
            .unwrap();
        (runtime, view, dispatcher)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn word_source_parks_over_the_threshold_and_installs_its_batch() {
        let (runtime, view, mut dispatcher) = word_fixture("alpha almond beta al", WORD_TINY);
        dispatcher.dispatch(runtime.lua(), "t-trig").unwrap();
        runtime.exec("assert(ok == true)").unwrap();
        // buffer-word is the only source with anything to offer and it parked,
        // so the trigger's own segment opens an empty session.
        assert!(panel_labels(runtime.lua(), view).is_empty());

        dispatcher.drain_spawns(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 1);
        pump_all(&runtime, &mut dispatcher).await;

        let labels = panel_labels(runtime.lua(), view);
        assert!(labels.iter().any(|l| l == "alpha"), "{labels:?}");
        assert!(labels.iter().any(|l| l == "almond"), "{labels:?}");
        assert!(!labels.iter().any(|l| l == "beta"), "{labels:?}");
        assert!(
            !crate::word_jobs::has_pending(runtime.lua()),
            "the landed scan was consumed"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn word_source_stays_synchronous_under_the_threshold() {
        let (runtime, view, mut dispatcher) = word_fixture("alpha almond beta al", 64 * 1024);
        dispatcher.dispatch(runtime.lua(), "t-trig").unwrap();
        runtime.exec("assert(ok == true)").unwrap();
        let labels = panel_labels(runtime.lua(), view);
        assert!(labels.iter().any(|l| l == "alpha"), "{labels:?}");
        dispatcher.drain_spawns(runtime.lua());
        assert_eq!(
            dispatcher.parked_count(),
            0,
            "a buffer inside the threshold never leaves the trigger segment"
        );
        assert!(!crate::word_jobs::has_pending(runtime.lua()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cancel_mid_word_scan_leaves_nothing_behind() {
        let (runtime, view, mut dispatcher) = word_fixture("alpha almond beta al", WORD_TINY);
        dispatcher.dispatch(runtime.lua(), "t-trig").unwrap();
        dispatcher.drain_spawns(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 1);
        // The C-g sweep, mid-scan: the gather dies, the staged snapshot is
        // swept, and the stash of a job that outran the sweep is dropped.
        dispatcher.cancel_all();
        Dispatcher::clear_spawns(runtime.lua());
        crate::word_jobs::clear(runtime.lua());
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = dispatcher
            .pump_blocking(runtime.lua(), Duration::from_millis(20))
            .unwrap();
        assert!(panel_labels(runtime.lua(), view).is_empty());
        assert!(!crate::word_jobs::has_pending(runtime.lua()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_stale_word_scan_does_not_install() {
        let (runtime, view, mut dispatcher) = word_fixture("alpha almond beta al", WORD_TINY);
        dispatcher.dispatch(runtime.lua(), "t-trig").unwrap();
        dispatcher.drain_spawns(runtime.lua());
        assert_eq!(dispatcher.parked_count(), 1);
        // The session dies while the scan is out: by the time its words
        // arrive there is no session to take them.
        runtime.exec("iota.completion.dismiss(view)").unwrap();
        pump_all(&runtime, &mut dispatcher).await;

        runtime
            .exec("assert(not iota.completion.active(view))")
            .unwrap();
        let total: Option<usize> = runtime
            .lua()
            .load("return iota.completion.__total(view)")
            .eval()
            .unwrap();
        assert_eq!(total, None, "no session was resurrected to install into");
        assert!(panel_labels(runtime.lua(), view).is_empty());
        assert!(!crate::word_jobs::has_pending(runtime.lua()));
    }

    // ── Session-state ownership ──────────────────────────────────────

    /// Live per-view gather metas on the Lua side.
    fn meta_count(runtime: &LuaRuntime) -> usize {
        runtime
            .lua()
            .load("return iota.completion.__meta_count()")
            .eval()
            .unwrap()
    }

    #[tokio::test]
    async fn dismiss_forgets_the_session_meta() {
        let (runtime, _, _view) = setup("hello help he");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec("assert(iota.completion.trigger(view))")
            .unwrap();
        assert_eq!(meta_count(&runtime), 1);
        runtime.exec("iota.completion.dismiss(view)").unwrap();
        assert_eq!(meta_count(&runtime), 0);
    }

    #[tokio::test]
    async fn a_swept_close_forgets_the_session_meta() {
        let (runtime, _, view) = setup("hello help he");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec("assert(iota.completion.trigger(view))")
            .unwrap();
        assert_eq!(meta_count(&runtime), 1);
        // The caret moves behind the anchor: a death the policy layer
        // never asked for and cannot observe from Lua.
        runtime.exec("view:move('line_start')").unwrap();
        sweep(runtime.lua(), None);
        assert!(!is_active(runtime.lua(), view));
        assert_eq!(meta_count(&runtime), 0);
    }

    #[tokio::test]
    async fn a_retrigger_leaves_one_meta_behind() {
        let (runtime, _, _view) = setup("hello help he");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        // The superseded session's notification fires inside `__open`, so
        // it cannot erase the successor's entry.
        runtime
            .exec(
                r#"
                assert(iota.completion.trigger(view))
                assert(iota.completion.trigger(view))
                assert(iota.completion.active(view))
                "#,
            )
            .unwrap();
        assert_eq!(meta_count(&runtime), 1);
    }

    #[tokio::test]
    async fn view_destruction_forgets_completion_state() {
        let (runtime, id, view) = setup("hello help he");
        runtime
            .exec("view:apply_operator({}, { buf:len_bytes() })")
            .unwrap();
        runtime
            .exec("assert(iota.completion.trigger(view))")
            .unwrap();
        assert_eq!(meta_count(&runtime), 1);
        assert!(has_view_state(runtime.lua(), view));
        // The server's teardown order: the core view is removed under the
        // editor borrow, and the state attached to it is removed after the
        // borrow has dropped.
        {
            let lua = runtime.lua();
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            editor.close_view(view).unwrap();
        }
        forget_view(runtime.lua(), view);
        assert_eq!(meta_count(&runtime), 0);
        assert!(!has_view_state(runtime.lua(), view));
        // The view released its own cursors; the session's marks are the ones
        // `close_view` does not know about, so they are freed here.
        assert_eq!(mark_count(&runtime, id), 0);
    }

    // ── The C-g sweep leg and the interleaving property ──────────────

    fn mark_count(runtime: &LuaRuntime, id: BufferId) -> usize {
        let lua = runtime.lua();
        let editor = lua.app_data_ref::<Editor>().unwrap();
        editor.buffer(id).unwrap().mark_count()
    }

    #[tokio::test]
    async fn cg_clear_closes_buffer_and_commandline_sessions_alike() {
        let (runtime, id, view) = setup("hello help he");
        let view2 = {
            let lua = runtime.lua();
            let mut editor = lua.app_data_mut::<Editor>().unwrap();
            editor.open_view(id).unwrap()
        };
        runtime
            .lua()
            .globals()
            .set("view2", ViewHandle::new(view2))
            .unwrap();
        let marks_before = mark_count(&runtime, id);
        runtime
            .exec(
                r#"
                view:apply_operator({}, { buf:len_bytes() })
                assert(iota.completion.trigger(view))
                iota.commandline.enter({ view = view2 }, ':')
                iota.state.__defs['command-line'].fallback({ view = view2, text = 'comp' })
                assert(iota.commandline.complete(view2))
                assert(iota.completion.active(view))
                assert(iota.completion.active(view2))
                "#,
            )
            .unwrap();
        let epoch_v1 = epoch(runtime.lua(), view);
        let epoch_v2 = epoch(runtime.lua(), view2);
        assert_eq!(meta_count(&runtime), 2);

        clear(runtime.lua());

        // Both sites close through the one path: anchors freed, epochs
        // bumped so every client's panel erases on the next render.
        runtime
            .exec(
                r#"
                assert(not iota.completion.active(view))
                assert(not iota.completion.active(view2))
                "#,
            )
            .unwrap();
        assert!(panel(runtime.lua(), view).is_none());
        assert!(panel(runtime.lua(), view2).is_none());
        assert!(epoch(runtime.lua(), view) > epoch_v1);
        assert!(epoch(runtime.lua(), view2) > epoch_v2);
        assert_eq!(mark_count(&runtime, id), marks_before);
        // Both sites' gather bookkeeping goes with them: the C-g sweep
        // kills sessions the policy layer never hears about otherwise.
        assert_eq!(meta_count(&runtime), 0);
    }

    /// How many marks the session of `view` holds.
    fn session_marks(runtime: &LuaRuntime, view: ViewId) -> usize {
        with_state(runtime.lua(), |state| {
            match state.sessions.get(&view).map(|s| &s.site) {
                Some(SessionSite::Buffer { behind, .. }) => 1 + usize::from(behind.is_some()),
                _ => 0,
            }
        })
    }

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// The session/edit property under churn: arbitrary interleavings of
    /// keystrokes, motions, triggers, dismissals, accepts, C-g sweeps, and a
    /// straggler's late batch (`__install` against a possibly-dead generation)
    /// never leave a live mark, a panel, or a session behind its own
    /// bookkeeping. The post-segment sweep runs after every op, as the server
    /// would; the invariant is exactly the marks of the live buffer session,
    /// if there is one.
    #[tokio::test]
    async fn random_interleavings_leave_no_session_residue() {
        // The second seed text is deliberately multibyte: a random walk
        // over it puts cursors and prefixes either side of scalars wider
        // than the replaced span, which is where an accept probing raw byte
        // ranges would raise where it should find no match.
        for (seed, text) in [
            (0x9e37_79b9_7f4a_7c15_u64, "hello help hero herd he"),
            (
                0xdead_beef_cafe_f00d,
                "h\u{e9}llo help \u{65e5}\u{672c}\u{8a9e} herd h\u{e9}",
            ),
            (0x0123_4567_89ab_cdef, "hello help hero herd he"),
        ] {
            let (runtime, id, view) = setup(text);
            runtime
                .exec("view:apply_operator({}, { buf:len_bytes() })")
                .unwrap();
            let baseline = mark_count(&runtime, id);
            let mut rng = seed;
            for step in 0..250 {
                let r = xorshift(&mut rng);
                let chunk = match r % 12 {
                    0..=2 => {
                        let c = char::from(b'a' + (r / 12 % 26) as u8);
                        format!("pcall(function() view:insert('{c}') end)")
                    }
                    3 => "pcall(function() view:insert(' ') end)".to_owned(),
                    4 => "pcall(function() view:delete_backward() end)".to_owned(),
                    5 => "pcall(function() view:move('line_start') end)".to_owned(),
                    6 => "pcall(function() iota.completion.trigger(view) end)".to_owned(),
                    7 => "iota.completion.dismiss(view)".to_owned(),
                    8 => "iota.completion.select(view, 1)".to_owned(),
                    // Accept is the one op held to "never raises": every
                    // cursor probe it makes is a predicate, so a cursor it
                    // cannot serve degrades to a literal insert.
                    9 => "local ok, err = pcall(iota.completion.accept, view) \
                          assert(ok, tostring(err))"
                        .to_owned(),
                    10 => "last_gen = iota.completion.__open(view, \
                           iota.completion.__prefix_start(view) or 0, {}, \
                           { allow_empty = true })"
                        .to_owned(),
                    _ => "if last_gen then iota.completion.__install(view, last_gen, \
                          { 'helped', 'hemmed' }, { source = 'late', replace = true }) end"
                        .to_owned(),
                };
                runtime
                    .exec(&chunk)
                    .unwrap_or_else(|err| panic!("seed {seed:#x} step {step}: {err}"));
                if r.is_multiple_of(17) {
                    clear(runtime.lua());
                }
                sweep(runtime.lua(), None);
                let active = is_active(runtime.lua(), view);
                assert_eq!(
                    mark_count(&runtime, id),
                    baseline + session_marks(&runtime, view),
                    "seed {seed:#x} step {step}: mark residue"
                );
                if !active {
                    assert!(
                        panel(runtime.lua(), view).is_none(),
                        "seed {seed:#x} step {step}: panel for a dead session"
                    );
                }
                // The Lua half of the same invariant: a meta outlives no
                // session, and a session opened straight through `__open`
                // (op 10) has none at all.
                assert!(
                    meta_count(&runtime) <= usize::from(active),
                    "seed {seed:#x} step {step}: meta residue"
                );
            }
            clear(runtime.lua());
            assert_eq!(mark_count(&runtime, id), baseline, "seed {seed:#x}: final");
            assert_eq!(meta_count(&runtime), 0, "seed {seed:#x}: final metas");
        }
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
                -- The caret pulled back inside the inserted text…
                local head = view:cursors()[1].head
                assert(head == 4, tostring(head))
                -- …and the pullback did not split the accept's undo node.
                view:undo()
                assert(buf:text() == "se", buf:text())
                "#,
            )
            .unwrap();
    }

    // ── The measure_long_line_prefix_scan harness ───────────────────────

    /// The naive comparison baseline: scans back to the line start
    /// unconditionally, with no window and no cap, so the harness can show what
    /// bounding the scan saves.
    fn unbounded_prefix_start(buffer: &iota_core::buffer::Buffer, head: usize) -> Option<usize> {
        let line = buffer.byte_to_line(head).ok()?;
        let line_start = buffer.line_to_byte(line).ok()?;
        let before = buffer.slice(line_start, head).ok()?;
        let mut start = head;
        for c in before.chars().rev() {
            if is_word_char(c) {
                start -= c.len_utf8();
            } else {
                break;
            }
        }
        Some(start)
    }

    /// Times `__prefix_start` with the caret at the end of one unbroken
    /// word-char run (the minified-line case `PREFIX_SCAN_MAX` bounds) versus
    /// the same characters wrapped at 80 columns, where every line is short
    /// enough that the unbounded scan costs nothing extra. Both scans are
    /// bounded by the line start regardless of overall buffer size, so only
    /// line *length* moves this number. Nanosecond resolution: the bounded scan
    /// never reads more than `PREFIX_SCAN_MAX + 4` bytes, so on a short line
    /// its p50 can land under a microsecond. Truncating to microseconds would
    /// make it read no faster (or, once rounding ties, slower) than the
    /// unbounded scan it exists to beat. Run:
    /// `cargo test -p iota-lua --release measure_long_line_prefix_scan -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    #[allow(clippy::print_stdout)]
    async fn measure_long_line_prefix_scan() {
        fn word_run(bytes: usize, wrap: Option<usize>) -> String {
            let mut out = String::with_capacity(bytes);
            let mut col = 0usize;
            let mut n = 0u8;
            while out.len() < bytes {
                out.push(char::from(b'a' + n % 26));
                n = n.wrapping_add(1);
                col += 1;
                if let Some(w) = wrap
                    && col >= w
                {
                    out.push('\n');
                    col = 0;
                }
            }
            out
        }

        let p50 = |v: &mut Vec<u128>| {
            v.sort_unstable();
            v[v.len() / 2]
        };

        println!(
            "{:>15}  {:>10}  {:>14}  {:>16}",
            "shape", "bytes", "bounded p50ns", "unbounded p50ns"
        );

        for &(label, bytes, wrap) in &[
            ("64KiB one-line", 64 * 1024, None),
            ("64KiB wrapped", 64 * 1024, Some(80usize)),
            ("1MiB one-line", 1024 * 1024, None),
            ("1MiB wrapped", 1024 * 1024, Some(80usize)),
        ] {
            let text = word_run(bytes, wrap);
            let (runtime, id, view) = setup(&text);
            runtime
                .exec("view:apply_operator({}, { buf:len_bytes() })")
                .unwrap();

            // Both variants are timed as direct Rust calls against the same
            // buffer and head, `bounded_prefix_start` being the exact
            // function `__prefix_start` calls. Driving one side through
            // `LuaRuntime::exec` (which recompiles the chunk every
            // iteration) and the other through raw Rust would measure chunk
            // compilation, not the scan.
            let mut bounded_ns = Vec::new();
            for _ in 0..30 {
                let head = {
                    let lua = runtime.lua();
                    let editor = lua.app_data_ref::<Editor>().unwrap();
                    let buffer = editor.buffer(id).unwrap();
                    let core_view = editor.view(view).unwrap();
                    core_view.primary().head_offset(buffer).unwrap()
                };
                let lua = runtime.lua();
                let editor = lua.app_data_ref::<Editor>().unwrap();
                let buffer = editor.buffer(id).unwrap();
                let t = std::time::Instant::now();
                let _ = bounded_prefix_start(buffer, head);
                bounded_ns.push(t.elapsed().as_nanos());
            }

            let mut unbounded_ns = Vec::new();
            for _ in 0..30 {
                let head = {
                    let lua = runtime.lua();
                    let editor = lua.app_data_ref::<Editor>().unwrap();
                    let buffer = editor.buffer(id).unwrap();
                    let core_view = editor.view(view).unwrap();
                    core_view.primary().head_offset(buffer).unwrap()
                };
                let lua = runtime.lua();
                let editor = lua.app_data_ref::<Editor>().unwrap();
                let buffer = editor.buffer(id).unwrap();
                let t = std::time::Instant::now();
                let _ = unbounded_prefix_start(buffer, head);
                unbounded_ns.push(t.elapsed().as_nanos());
            }

            println!(
                "{label:>15}  {:>10}  {:>14}  {:>16}",
                text.len(),
                p50(&mut bounded_ns),
                p50(&mut unbounded_ns),
            );
        }
    }

    /// A cua runtime driven key by key, with the sweep and the wake cycle
    /// run after each key as the server runs them after each input segment.
    struct Cua {
        rt: LuaRuntime,
        d: Dispatcher,
        r: crate::keymap::InputRouter,
        v: ViewId,
    }

    impl Cua {
        fn new() -> Self {
            let (rt, d, r, v) = crate::test_support::setup_cua();
            crate::io_effects::install(rt.lua()).unwrap();
            rt.lua().globals().set("view", ViewHandle::new(v)).unwrap();
            sweep(rt.lua(), Some(v));
            Self { rt, d, r, v }
        }

        fn press(&mut self, token: &str) {
            let text = (token.chars().count() == 1).then_some(token);
            self.r
                .feed_key(
                    self.rt.lua(),
                    &mut self.d,
                    crate::test_support::TEST_CLIENT,
                    self.v,
                    token,
                    text,
                )
                .unwrap();
            sweep(self.rt.lua(), Some(self.v));
            self.d.drain_spawns(self.rt.lua());
            for _ in 0..400 {
                if self.d.parked_count() == 0 {
                    break;
                }
                let _ = self
                    .d
                    .pump_blocking(self.rt.lua(), Duration::from_millis(5))
                    .unwrap();
            }
            sweep(self.rt.lua(), Some(self.v));
        }

        fn type_str(&mut self, s: &str) {
            for c in s.chars() {
                self.press(&c.to_string());
            }
        }

        fn rows(&self) -> Vec<String> {
            panel_labels(self.rt.lua(), self.v)
        }

        /// The rows of the path source. A path typed into the buffer is buffer
        /// words too, and the random name of a temporary directory can match
        /// the query, so the whole menu is not the same in every run.
        fn path_rows(&self) -> Vec<String> {
            let mut rows = self.rows();
            rows.retain(|row| row.ends_with(" file") || row.ends_with(" dir"));
            rows
        }

        fn active(&self) -> bool {
            is_active(self.rt.lua(), self.v)
        }

        fn text(&self) -> String {
            crate::test_support::view_text(&self.rt, self.v)
        }

        fn messages(&self) -> Vec<String> {
            crate::test_support::ui_effects(&self.rt)
                .into_iter()
                .filter_map(|e| match e {
                    ui::UiEffect::Message(s) | ui::UiEffect::Status(s) => Some(s),
                    _ => None,
                })
                .collect()
        }
    }

    fn temp_root() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap().to_owned();
        (dir, root)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_requery_replaces_candidates_that_name_a_source() {
        let mut e = Cua::new();
        e.rt.exec(
            r#"iota.completion.register{ name = "mine", complete = function()
                 return { incomplete = true,
                          { label = "hello_own", source = "elsewhere" },
                          { label = "hello_plain" } }
               end }"#,
        )
        .unwrap();
        e.type_str("he");
        e.press("C-n");
        assert_eq!(e.rows(), ["hello_own", "hello_plain"], "control");
        e.press("l");
        e.press("l");
        assert_eq!(
            e.rows(),
            ["hello_own", "hello_plain"],
            "after two re-queries"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn path_source_reads_a_non_ascii_directory() {
        let (_dir, root) = temp_root();
        fs_err::create_dir(format!("{root}/plain")).unwrap();
        fs_err::write(format!("{root}/plain/filling.txt"), "").unwrap();
        fs_err::create_dir(format!("{root}/café")).unwrap();
        fs_err::write(format!("{root}/café/filling.txt"), "").unwrap();

        let mut ok = Cua::new();
        ok.type_str(&format!("{root}/plain/fil"));
        ok.press("C-n");
        assert_eq!(ok.path_rows(), ["filling.txt file"], "control");

        let mut bare = Cua::new();
        bare.type_str(&format!("{root}/café/"));
        bare.press("C-n");
        let listed = bare.rows();

        let mut e = Cua::new();
        e.type_str(&format!("{root}/café/fil"));
        e.press("C-n");
        assert_eq!(
            e.path_rows(),
            ["filling.txt file"],
            "messages {:?}; with nothing typed after the slash the menu listed {listed:?}",
            e.messages()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn path_source_reads_a_directory_with_a_space() {
        let (_dir, root) = temp_root();
        fs_err::create_dir(format!("{root}/My Docs")).unwrap();
        fs_err::write(format!("{root}/My Docs/filling.txt"), "").unwrap();
        let mut e = Cua::new();
        e.type_str(&format!("{root}/My Docs/fil"));
        e.press("C-n");
        let messages = e.messages();
        assert_eq!(e.path_rows(), ["filling.txt file"], "messages {messages:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_slash_in_prose_is_no_path_error() {
        let mut e = Cua::new();
        e.type_str("this and/");
        let before = e.messages();
        e.press("C-n");
        let after = e.messages();
        assert!(
            !after.iter().any(|m| m.contains("completion: path")),
            "before the trigger {before:?}, after it {after:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_slash_in_prose_is_no_path_error_with_auto_on() {
        let mut e = Cua::new();
        e.rt.exec("iota.settings.set('completion.auto', true)")
            .unwrap();
        e.type_str("this and");
        e.messages();
        e.press("/");
        let slash = e.messages();
        e.type_str("or so");
        let rest = e.messages();
        assert!(
            !slash
                .iter()
                .chain(&rest)
                .any(|m| m.contains("completion: path")),
            "on '/': {slash:?}; while typing on: {rest:?}"
        );
    }

    /// Text right before a path is no part of it, unless the two together name
    /// a directory.
    #[tokio::test(flavor = "multi_thread")]
    async fn path_source_starts_after_text_that_is_no_path() {
        let (_dir, root) = temp_root();
        fs_err::write(format!("{root}/filling.txt"), "").unwrap();
        for lead in [
            "“",
            "見て",
            "either/or ",
            "a/b c/d e/f g/h i/j ",
            "(",
            "see ",
        ] {
            let mut e = Cua::new();
            e.type_str(&format!("{lead}{root}/fil"));
            e.press("C-n");
            assert_eq!(e.path_rows(), ["filling.txt file"], "{lead:?}");
        }
    }

    impl Cua {
        /// Type at a prompt, whose command stays parked, and give the listing
        /// time to land.
        fn complete_at_prompt(&mut self, text: &str) {
            let keys = text.chars().map(String::from).chain(["<tab>".to_owned()]);
            for key in keys {
                let text = (key != "<tab>").then_some(key.as_str());
                self.r
                    .feed_key(
                        self.rt.lua(),
                        &mut self.d,
                        crate::test_support::TEST_CLIENT,
                        self.v,
                        &key,
                        text,
                    )
                    .unwrap();
            }
            for _ in 0..200 {
                self.d.drain_spawns(self.rt.lua());
                self.d
                    .pump_blocking(self.rt.lua(), Duration::from_millis(5))
                    .unwrap();
                if !self.rows().is_empty() {
                    return;
                }
            }
        }

        fn line(&self) -> String {
            self.rt
                .lua()
                .load("return iota.commandline.line(view)")
                .eval()
                .unwrap()
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_path_prompt_reads_the_whole_line_as_one_path() {
        let (_dir, root) = temp_root();
        for sub in ["café", "My Docs"] {
            fs_err::create_dir(format!("{root}/{sub}")).unwrap();
            fs_err::write(format!("{root}/{sub}/my filling.txt"), "").unwrap();
            for typed in ["my fil", "fil"] {
                let mut e = Cua::new();
                e.press("C-o");
                e.complete_at_prompt(&format!("{root}/{sub}/{typed}"));
                assert_eq!(e.rows(), ["my filling.txt file"], "{sub} {typed}");
                e.press("<tab>");
                e.press("<cr>");
                assert_eq!(e.line(), format!("{root}/{sub}/my filling.txt"));
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_command_that_takes_a_path_completes_it_with_its_spaces() {
        let (_dir, root) = temp_root();
        fs_err::create_dir(format!("{root}/My Docs")).unwrap();
        fs_err::write(format!("{root}/My Docs/my filling.txt"), "").unwrap();
        let mut e = Cua::new();
        e.rt.exec("iota.commandline.enter({ view = view, client = 0 })")
            .unwrap();
        e.complete_at_prompt(&format!("edit {root}/My Docs/my fil"));
        assert_eq!(e.rows(), ["my filling.txt file"]);
        e.press("<tab>");
        e.press("<cr>");
        assert_eq!(e.line(), format!("edit {root}/My Docs/my filling.txt"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_past_the_prefix_start_closes_the_menu() {
        let mut e = Cua::new();
        e.type_str("hello help");
        e.press("<cr>");
        e.type_str("x he");
        e.press("C-n");
        assert!(e.active(), "control: the menu opened");
        assert_eq!(e.rows(), ["hello", "help"], "control");
        e.press("<bs>");
        e.press("<bs>");
        assert!(e.active(), "control: deleted to exactly the prefix start");
        e.press("<bs>");
        assert_eq!(e.text(), "hello help\nx");
        let after_one = (e.active(), e.rows());
        e.press("<bs>");
        e.press("<bs>");
        let after_line = (e.active(), e.rows(), e.text());
        assert!(
            !after_one.0,
            "menu still open one char past the prefix: rows {:?}; after deleting the whole second line: {after_line:?}",
            after_one.1
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_past_the_prefix_start_closes_an_automatic_menu() {
        let mut e = Cua::new();
        e.rt.exec("iota.settings.set('completion.auto', true)")
            .unwrap();
        e.type_str("hello help");
        e.press("<cr>");
        e.type_str("x he");
        assert!(e.active(), "control: the menu opened by itself");
        for _ in 0..3 {
            e.press("<bs>");
        }
        assert_eq!(e.text(), "hello help\nx");
        assert!(!e.active(), "auto menu still open: rows {:?}", e.rows());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn accepting_after_deleting_past_a_dot_keeps_the_directory() {
        let (_dir, root) = temp_root();
        fs_err::write(format!("{root}/.gitignore"), "").unwrap();
        let mut e = Cua::new();
        e.type_str(&format!("{root}/.gi"));
        e.press("C-n");
        assert_eq!(
            e.path_rows(),
            [".gitignore file"],
            "control: {:?}",
            e.messages()
        );
        for _ in 0..3 {
            e.press("<bs>");
        }
        assert_eq!(e.text(), format!("{root}/"), "control");
        e.press("C-n");
        e.press("<cr>");
        assert!(
            e.text().starts_with(&format!("{root}/")),
            "accept destroyed the path separator: {:?} (root {root:?})",
            e.text()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn accepting_after_deleting_past_a_hyphen_keeps_the_directory() {
        let (_dir, root) = temp_root();
        fs_err::write(format!("{root}/multiple-cursor.org"), "").unwrap();
        let mut e = Cua::new();
        e.type_str(&format!("{root}/multiple-cur"));
        e.press("C-n");
        assert_eq!(
            e.path_rows(),
            ["multiple-cursor.org file"],
            "control: {:?}",
            e.messages()
        );
        // "cur" and the hyphen: one past the prefix start.
        for _ in 0..4 {
            e.press("<bs>");
        }
        assert_eq!(e.text(), format!("{root}/multiple"), "control");
        e.press("C-n");
        e.press("<cr>");
        assert!(
            e.text().starts_with(&format!("{root}/")),
            "accept destroyed the path separator: {:?} (root {root:?})",
            e.text()
        );
    }

    /// Deletions that do not reach behind the prefix leave the menu open,
    /// whether they are further up or the prefix begins the buffer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deletion_elsewhere_leaves_the_menu_open() {
        let mut e = Cua::new();
        e.type_str("hello help");
        e.press("<cr>");
        e.type_str("x he");
        e.press("C-n");
        assert!(e.active(), "control: the menu opened");
        // Up to the space, which stays: it is the character before the prefix.
        e.rt.exec("view:buffer():delete(6, 12)").unwrap();
        sweep(e.rt.lua(), Some(e.v));
        assert_eq!(e.text(), "hello  he");
        assert!(e.active(), "a deletion before the prefix");

        let mut e = Cua::new();
        e.type_str(" hello");
        e.press("C-<home>");
        e.type_str("he");
        e.press("C-n");
        assert!(e.active(), "control: the menu opened");
        e.press("<bs>");
        e.press("<bs>");
        assert_eq!(e.text(), " hello");
        assert!(e.active(), "nothing lies behind the start of the buffer");
    }
}
