//! Mark-backed diagnostic storage and paint (docs/lsp.org L-6/§6, slice
//! LS-3).
//!
//! One [`DiagnosticStore`] app-data map beside the syntax store: each
//! buffer's current diagnostic set, every range a before/after-bias mark
//! pair minted in the buffer's own [`MarkStore`](iota_core::mark::MarkStore)
//! — so ranges remap across edits for free and squiggles never go stale
//! between publishes. A publish replaces the buffer's set wholesale (LSP
//! semantics: each publish is the complete set): free the old marks, mint
//! new ones, resolve severity styles through Lua once, bump the epoch.
//!
//! The render path reads back through [`merge_spans`] — diagnostics paint
//! after syntax/injections and before view overlays, so search highlights
//! win over squiggles (HL-6 later-paint-wins, by call order) — and through
//! [`epoch`], the repaint trigger for windows whose buffer took a publish
//! without any text damage (the overlay-epoch shape, buffer-scoped).

use std::collections::{HashMap, HashSet};

use iota_core::buffer::{Buffer, BufferId};
use iota_core::editor::Editor;
use iota_core::mark::{Bias, MarkId};
use mlua::{Lua, Table};
use serde_json::Value;

use crate::highlight::{self, LineSpan};
use crate::lsp::position_to_offset;

/// Per-buffer diagnostic cap (`MATCH_CAP` lineage): beyond it,
/// highest-severity-first wins and the counts surface says clipped.
pub const DIAGNOSTIC_CAP: usize = 5000;

/// LSP severity, ordered most severe first so the cap's stable sort keeps
/// errors when it clips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Severity {
    Error,
    Warning,
    Info,
    Hint,
}

impl Severity {
    /// Unknown or absent severities read as errors — the conservative paint.
    fn from_lsp(n: Option<i64>) -> Self {
        match n {
            Some(2) => Severity::Warning,
            Some(3) => Severity::Info,
            Some(4) => Severity::Hint,
            _ => Severity::Error,
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
            Severity::Info => "info",
            Severity::Hint => "hint",
        }
    }
}

/// One live diagnostic: a mark pair plus what the publish said about it.
/// `style` is `None` when the theme has no entry for its severity group —
/// the diagnostic still counts and navigates, it just paints nothing.
struct Entry {
    start: MarkId,
    end: MarkId,
    severity: Severity,
    message: String,
    code: Option<String>,
    style: Option<u32>,
}

#[derive(Default)]
struct BufferDiagnostics {
    entries: Vec<Entry>,
    clipped: bool,
    /// Bumped on every install and clear; [`RenderState`]s compare it to
    /// notice a repaint that produced no buffer damage (the overlay-epoch
    /// shape, buffer-scoped so every window and mirror notices on its own).
    epoch: u64,
}

#[derive(Default)]
struct DiagnosticStore {
    map: HashMap<BufferId, BufferDiagnostics>,
    /// Buffers whose diagnostics changed since the last drain — the server
    /// renders their windows (the `syntax_jobs::install_ready` shape).
    repaint: HashSet<BufferId>,
}

fn with_store<R>(lua: &Lua, f: impl FnOnce(&mut DiagnosticStore) -> R) -> R {
    if let Some(mut store) = lua.app_data_mut::<DiagnosticStore>() {
        return f(&mut store);
    }
    let mut store = DiagnosticStore::default();
    let result = f(&mut store);
    lua.set_app_data(store);
    result
}

/// A resolved, paintable range for one entry: current mark offsets,
/// normalized. `None` for entries whose marks vanished.
fn resolve(buffer: &Buffer, entry: &Entry) -> Option<(usize, usize)> {
    let a = buffer.mark_offset(entry.start)?;
    let b = buffer.mark_offset(entry.end)?;
    Some((a.min(b), a.max(b)))
}

// ── Publish / clear ──────────────────────────────────────────────────

/// A diagnostic as parsed off the wire, positions still (line, character).
struct Parsed {
    start: (u64, u64),
    end: (u64, u64),
    severity: Severity,
    message: String,
    code: Option<String>,
}

fn parse_wire(diagnostics: &Value) -> Vec<Parsed> {
    let Some(list) = diagnostics.as_array() else {
        return Vec::new();
    };
    let position = |v: &Value| {
        (
            v["line"].as_u64().unwrap_or(0),
            v["character"].as_u64().unwrap_or(0),
        )
    };
    list.iter()
        .filter_map(|d| {
            let range = d.get("range")?;
            Some(Parsed {
                start: position(&range["start"]),
                end: position(&range["end"]),
                severity: Severity::from_lsp(d["severity"].as_i64()),
                message: d["message"].as_str().unwrap_or("").to_owned(),
                code: match &d["code"] {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                },
            })
        })
        .collect()
}

/// Severity → interned style id, through Lua policy resolved once per
/// publish: `iota.lsp.diagnostic_groups` names the theme group (canonical
/// `diagnostic.*` fallbacks when policy is absent), `style_for_group` does
/// the interning. A missing theme entry leaves the severity unpainted.
fn resolve_styles(lua: &Lua) -> [Option<u32>; 4] {
    let groups: Option<Table> = lua
        .globals()
        .get::<Table>("iota")
        .and_then(|iota| iota.get::<Table>("lsp"))
        .and_then(|lsp| lsp.get::<Table>("diagnostic_groups"))
        .ok();
    let mut out = [None; 4];
    for severity in [
        Severity::Error,
        Severity::Warning,
        Severity::Info,
        Severity::Hint,
    ] {
        let group = groups
            .as_ref()
            .and_then(|g| g.get::<Option<String>>(severity.name()).ok().flatten())
            .unwrap_or_else(|| format!("diagnostic.{}", severity.name()));
        out[severity as usize] = highlight::style_for_group(lua, &group).unwrap_or(None);
    }
    out
}

/// Install a publish for `id`: replace the buffer's set wholesale — free
/// the old marks, mint new ones (start marks right-gravity, end marks
/// left-gravity, so typing at a squiggle's edges neither absorbs the new
/// text nor extends the range), bump the epoch, queue the repaint. Returns
/// `false` when the buffer no longer exists (the publish drops silently).
///
/// `diagnostics` is the wire `params.diagnostics` array; version gating
/// against the sync ledger is the caller's job (`lsp::pump`).
pub fn publish(lua: &Lua, id: BufferId, diagnostics: &Value, utf16: bool) -> bool {
    let mut parsed = parse_wire(diagnostics);
    let clipped = parsed.len() > DIAGNOSTIC_CAP;
    if clipped {
        parsed.sort_by_key(|d| d.severity);
        parsed.truncate(DIAGNOSTIC_CAP);
    }
    // The Lua crossing happens before any editor borrow: theme policy is
    // arbitrary Lua and must not observe a held borrow.
    let styles = resolve_styles(lua);

    let old = with_store(lua, |store| store.map.remove(&id));
    let Some(mut editor) = lua.app_data_mut::<Editor>() else {
        return false;
    };
    let Some(buffer) = editor.buffer_mut(id) else {
        if let Some(old) = old {
            with_store(lua, |store| {
                store.map.insert(id, old);
            });
        }
        return false;
    };
    if let Some(old) = old {
        for entry in old.entries {
            buffer.remove_mark(entry.start);
            buffer.remove_mark(entry.end);
        }
    }

    let mut entries = Vec::with_capacity(parsed.len());
    for d in parsed {
        let a = position_to_offset(buffer, d.start, utf16);
        let b = position_to_offset(buffer, d.end, utf16);
        let (from, mut to) = if a <= b { (a, b) } else { (b, a) };
        if from == to && from < buffer.len_bytes() {
            // A zero-width diagnostic covers the character at its position
            // (the common client convention); at EOF it stays a point.
            to = match buffer.char_at(from) {
                Ok(c) => from + c.len_utf8(),
                Err(_) => from + 1,
            };
        }
        let (Ok(start), Ok(end)) = (
            buffer.create_mark(from, Bias::After),
            buffer.create_mark(to, Bias::Before),
        ) else {
            continue;
        };
        entries.push(Entry {
            start,
            end,
            severity: d.severity,
            message: d.message,
            code: d.code,
            style: styles[d.severity as usize],
        });
    }
    drop(editor);

    with_store(lua, |store| {
        let record = store.map.entry(id).or_default();
        record.entries = entries;
        record.clipped = clipped;
        record.epoch += 1;
        store.repaint.insert(id);
    });
    true
}

/// Drop `id`'s diagnostics and free their marks — server exit, detach, or
/// `:lsp-restart` (L-10: a server-less buffer shows no squiggles). Returns
/// whether anything was cleared; a clear bumps the epoch and queues the
/// repaint. The editor is passed in because every caller already holds it.
pub(crate) fn clear(lua: &Lua, editor: &mut Editor, id: BufferId) -> bool {
    let Some(record) = with_store(lua, |store| store.map.remove(&id)) else {
        return false;
    };
    let had_any = !record.entries.is_empty();
    if let Some(buffer) = editor.buffer_mut(id) {
        for entry in record.entries {
            buffer.remove_mark(entry.start);
            buffer.remove_mark(entry.end);
        }
    }
    if !had_any {
        return false;
    }
    with_store(lua, |store| {
        let refreshed = store.map.entry(id).or_default();
        refreshed.epoch = record.epoch + 1;
        store.repaint.insert(id);
    });
    true
}

/// Forget a vanished buffer's record entirely (its marks died with it).
pub(crate) fn remove(lua: &Lua, id: BufferId) {
    with_store(lua, |store| {
        store.map.remove(&id);
        store.repaint.remove(&id);
    });
}

/// Buffers whose diagnostics changed since the last call — the server
/// renders their windows after each `lsp::drain`.
pub fn take_repaint(lua: &Lua) -> Vec<BufferId> {
    with_store(lua, |store| store.repaint.drain().collect())
}

/// The buffer's diagnostics epoch (0 when it never had any) — compared by
/// [`RenderState`] to trigger the no-damage repaint.
pub fn epoch(lua: &Lua, id: BufferId) -> u64 {
    with_store(lua, |store| store.map.get(&id).map_or(0, |r| r.epoch))
}

// ── Read surfaces ────────────────────────────────────────────────────

/// One diagnostic as Lua sees it: current offsets plus the wire fields.
pub(crate) struct Row {
    pub from: usize,
    pub to: usize,
    pub severity: Severity,
    pub message: String,
    pub code: Option<String>,
}

/// Bulk read for `buffer:diagnostics([range])`: current-offset rows sorted
/// by start, optionally clipped to `[from, to)` (any overlap qualifies).
pub(crate) fn rows(
    lua: &Lua,
    buffer: &Buffer,
    id: BufferId,
    range: Option<(usize, usize)>,
) -> Vec<Row> {
    let mut out = with_store(lua, |store| {
        let Some(record) = store.map.get(&id) else {
            return Vec::new();
        };
        record
            .entries
            .iter()
            .filter_map(|entry| {
                let (from, to) = resolve(buffer, entry)?;
                if let Some((lo, hi)) = range {
                    let overlaps = from < hi && to > lo;
                    // A zero-width diagnostic (EOF point) qualifies when its
                    // position falls inside the window.
                    let point_inside = from == to && from >= lo && from < hi;
                    if !overlaps && !point_inside {
                        return None;
                    }
                }
                Some(Row {
                    from,
                    to,
                    severity: entry.severity,
                    message: entry.message.clone(),
                    code: entry.code.clone(),
                })
            })
            .collect::<Vec<_>>()
    });
    out.sort_by_key(|row| (row.from, row.to, row.severity));
    out
}

/// Per-severity totals for `buffer:diagnostic_counts()` plus the clipped
/// flag (§6: past the cap, the counts surface says so).
pub(crate) fn counts(lua: &Lua, id: BufferId) -> ([usize; 4], bool) {
    with_store(lua, |store| {
        let Some(record) = store.map.get(&id) else {
            return ([0; 4], false);
        };
        let mut counts = [0usize; 4];
        for entry in &record.entries {
            counts[entry.severity as usize] += 1;
        }
        (counts, record.clipped)
    })
}

/// Every buffer holding diagnostics — the `lsp-diagnostics` list walks
/// these through the editor for paths and positions.
pub(crate) fn buffers(lua: &Lua) -> Vec<BufferId> {
    with_store(lua, |store| {
        store
            .map
            .iter()
            .filter(|(_, record)| !record.entries.is_empty())
            .map(|(&id, _)| id)
            .collect()
    })
}

// ── Paint ────────────────────────────────────────────────────────────

/// Merge `id`'s diagnostics into the span map for `indices` — the paint
/// source between syntax/injections and view overlays (§6): the render
/// path calls this after `highlight::line_spans` and before its overlay
/// merge, so overlays win over squiggles by later-paint order. Ranges
/// resolve mark→offset here, at paint time — the marks are current by
/// definition. `None` in and no diagnostics out preserves the caller's
/// "no highlighter" default rendering.
pub fn merge_spans(
    lua: &Lua,
    buffer: &Buffer,
    id: BufferId,
    spans: Option<HashMap<usize, Vec<LineSpan>>>,
    indices: &[usize],
) -> Option<HashMap<usize, Vec<LineSpan>>> {
    let mut ranges: Vec<(std::ops::Range<usize>, u32)> = with_store(lua, |store| {
        let Some(record) = store.map.get(&id) else {
            return Vec::new();
        };
        record
            .entries
            .iter()
            .filter_map(|entry| {
                let style = entry.style?;
                let (from, to) = resolve(buffer, entry)?;
                (from < to).then_some((from..to, style))
            })
            .collect()
    });
    if ranges.is_empty() {
        return spans;
    }
    ranges.sort_by_key(|(range, _)| range.start);

    // Line extents + the forward-only walk, the overlay merge's shape.
    let mut map = spans.unwrap_or_default();
    let mut base = 0;
    for &line in indices {
        let Ok(start) = buffer.line_to_byte(line) else {
            continue;
        };
        let content = buffer
            .line(line)
            .map(|text| text.trim_end_matches(['\n', '\r']).len())
            .unwrap_or(0);
        let end = start + content;
        while base < ranges.len() && ranges[base].0.end <= start {
            base += 1;
        }
        for (range, style) in &ranges[base..] {
            if range.start >= end {
                break;
            }
            if range.end <= start {
                continue;
            }
            let spans = map.entry(line).or_default();
            highlight::paint(
                spans,
                LineSpan {
                    start: range.start.max(start) - start,
                    end: range.end.min(end) - start,
                    style: *style,
                },
            );
        }
    }
    for spans in map.values_mut() {
        spans.sort_by_key(|span| span.start);
    }
    Some(map)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use tokio::runtime::Handle;

    use super::*;
    use crate::buffer::BufferHandle;
    use crate::command::Dispatcher;
    use crate::runtime::LuaRuntime;
    use crate::scheduler::Scheduler;
    use crate::ui;

    /// A runtime with the full core policy layer (theme included) and one
    /// buffer, exposed to Lua as the global `buf` — the highlight setup.
    fn setup(text: &str) -> (LuaRuntime, BufferId) {
        let mut editor = Editor::new();
        let id = editor.create_buffer_from_text(text);
        let runtime = LuaRuntime::new(editor).unwrap();
        ui::install(runtime.lua()).unwrap();
        crate::register::install(runtime.lua()).unwrap();
        let dispatcher = Dispatcher::new(Arc::new(Scheduler::new(Handle::current())));
        dispatcher.install(runtime.lua()).unwrap();
        crate::keymap::install(runtime.lua()).unwrap();
        runtime
            .lua()
            .globals()
            .set("buf", BufferHandle::new(id))
            .unwrap();
        (runtime, id)
    }

    fn diag(range: (u64, u64, u64, u64), severity: i64, message: &str) -> Value {
        json!({
            "range": {
                "start": { "line": range.0, "character": range.1 },
                "end": { "line": range.2, "character": range.3 },
            },
            "severity": severity,
            "message": message,
        })
    }

    fn row_offsets(runtime: &LuaRuntime, id: BufferId) -> Vec<(usize, usize)> {
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        let buffer = editor.buffer(id).unwrap();
        rows(runtime.lua(), buffer, id, None)
            .iter()
            .map(|row| (row.from, row.to))
            .collect()
    }

    fn mark_count(runtime: &LuaRuntime, id: BufferId) -> usize {
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        editor.buffer(id).unwrap().mark_count()
    }

    #[tokio::test]
    async fn publish_installs_styled_rows_and_bumps_the_epoch() {
        let (runtime, id) = setup("fn main() {}\n");
        assert_eq!(epoch(runtime.lua(), id), 0);

        let installed = publish(
            runtime.lua(),
            id,
            &json!([diag((0, 3, 0, 7), 1, "unused function")]),
            true,
        );
        assert!(installed);
        assert_eq!(epoch(runtime.lua(), id), 1);
        assert_eq!(take_repaint(runtime.lua()), vec![id]);
        assert!(take_repaint(runtime.lua()).is_empty(), "drained once");

        runtime
            .exec(
                r#"
                local d = buf:diagnostics()
                assert(#d == 1, #d)
                assert(d[1].from == 3 and d[1].to == 7, d[1].from .. ":" .. d[1].to)
                assert(d[1].severity == "error", d[1].severity)
                assert(d[1].message == "unused function")
                local c = buf:diagnostic_counts()
                assert(c.error == 1 and c.warning == 0 and not c.clipped)
                "#,
            )
            .unwrap();

        // The severity resolved through the theme into an underline style,
        // and the paint carries it (§6: severity → group → interned id).
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        let buffer = editor.buffer(id).unwrap();
        let map = merge_spans(runtime.lua(), buffer, id, None, &[0]).expect("painted");
        assert_eq!(map[&0].len(), 1);
        let span = map[&0][0];
        assert_eq!((span.start, span.end), (3, 7));
        drop(editor);
        let styles = highlight::styles_since(runtime.lua(), 0).0;
        let def = styles
            .iter()
            .find(|(sid, _)| *sid == span.style)
            .map(|(_, def)| *def)
            .expect("diagnostic style interned");
        assert!(def.underline.is_some(), "theme default underlines: {def:?}");
    }

    #[tokio::test]
    async fn positions_convert_per_encoding_and_clamp() {
        // "αβx": α and β are 2 bytes / 1 UTF-16 unit each.
        let (runtime, id) = setup("αβx\n");

        // UTF-16 characters 2..3 are the `x`: bytes 4..5.
        publish(
            runtime.lua(),
            id,
            &json!([diag((0, 2, 0, 3), 1, "sixteen")]),
            true,
        );
        assert_eq!(row_offsets(&runtime, id), vec![(4, 5)]);

        // UTF-8 characters are byte offsets: 2..4 is β exactly.
        publish(
            runtime.lua(),
            id,
            &json!([diag((0, 2, 0, 4), 1, "eight")]),
            false,
        );
        assert_eq!(row_offsets(&runtime, id), vec![(2, 4)]);

        // A mid-codepoint byte column snaps down (start 1 → 0), making a
        // zero-width range that widens over the character at its position.
        publish(
            runtime.lua(),
            id,
            &json!([diag((0, 1, 0, 1), 1, "split")]),
            false,
        );
        assert_eq!(row_offsets(&runtime, id), vec![(0, 2)]);

        // Line and column past the end clamp: EOF stays a point row.
        publish(
            runtime.lua(),
            id,
            &json!([diag((9, 0, 9, 5), 1, "past")]),
            true,
        );
        let len = {
            let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
            editor.buffer(id).unwrap().len_bytes()
        };
        assert_eq!(row_offsets(&runtime, id), vec![(len, len)]);
    }

    #[tokio::test]
    async fn republish_replaces_wholesale_and_frees_the_old_marks() {
        let (runtime, id) = setup("fn main() {}\n");
        let baseline = mark_count(&runtime, id);
        publish(
            runtime.lua(),
            id,
            &json!([diag((0, 0, 0, 2), 1, "one")]),
            true,
        );
        assert_eq!(mark_count(&runtime, id), baseline + 2);
        publish(
            runtime.lua(),
            id,
            &json!([diag((0, 3, 0, 7), 2, "two"), diag((0, 8, 0, 9), 3, "three"),]),
            true,
        );
        // Two entries now — and exactly four marks: the old pair was freed.
        assert_eq!(mark_count(&runtime, id), baseline + 4);
        runtime
            .exec(
                r#"
                local d = buf:diagnostics()
                assert(#d == 2, #d)
                assert(d[1].severity == "warning" and d[2].severity == "info")
                "#,
            )
            .unwrap();
    }

    #[tokio::test]
    async fn ranges_remap_across_edits_between_publishes() {
        let (runtime, id) = setup("fn main() {}\n");
        publish(
            runtime.lua(),
            id,
            &json!([diag((0, 3, 0, 7), 1, "name")]),
            true,
        );
        assert_eq!(row_offsets(&runtime, id), vec![(3, 7)]);

        // An edit above shifts the range; no new publish involved.
        runtime.exec(r#"buf:insert(0, "//")"#).unwrap();
        assert_eq!(row_offsets(&runtime, id), vec![(5, 9)]);

        // Typing at the start edge: the start mark's right gravity keeps
        // the new text out of the squiggle...
        runtime.exec(r#"buf:insert(5, "_")"#).unwrap();
        assert_eq!(row_offsets(&runtime, id), vec![(6, 10)]);
        // ...and at the end edge, left gravity refuses to extend it.
        runtime.exec(r#"buf:insert(10, "_")"#).unwrap();
        assert_eq!(row_offsets(&runtime, id), vec![(6, 10)]);
    }

    #[tokio::test]
    async fn the_cap_keeps_the_most_severe_and_reports_clipping() {
        let (runtime, id) = setup(&"x\n".repeat(64));
        let mut list: Vec<Value> = (0..DIAGNOSTIC_CAP)
            .map(|i| diag(((i % 64) as u64, 0, (i % 64) as u64, 1), 4, "hint"))
            .collect();
        list.push(diag((0, 0, 0, 1), 1, "the error"));
        publish(runtime.lua(), id, &Value::Array(list), true);
        runtime
            .exec(&format!(
                r#"
                local c = buf:diagnostic_counts()
                assert(c.clipped, "must report clipping")
                assert(c.error == 1, "the error survives the clip: " .. c.error)
                assert(c.error + c.hint == {DIAGNOSTIC_CAP}, c.hint)
                "#
            ))
            .unwrap();
    }

    #[tokio::test]
    async fn range_reads_clip_to_overlap() {
        let (runtime, id) = setup("abcdefghij\n");
        publish(
            runtime.lua(),
            id,
            &json!([
                diag((0, 0, 0, 2), 1, "left"),
                diag((0, 4, 0, 6), 1, "mid"),
                diag((0, 8, 0, 10), 1, "right"),
            ]),
            true,
        );
        runtime
            .exec(
                r#"
                local d = buf:diagnostics({ from = 2, to = 8 })
                assert(#d == 1, #d)
                assert(d[1].message == "mid")
                "#,
            )
            .unwrap();
    }

    #[tokio::test]
    async fn diagnostics_paint_over_syntax_spans() {
        let (runtime, id) = setup("fn main() {}\n");
        runtime.exec(r#"buf:set_language("rust")"#).unwrap();
        let damage = {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            editor.buffer_mut(id).unwrap().take_damage()
        };
        highlight::refresh(runtime.lua(), id, &damage);
        let before = highlight::line_spans(runtime.lua(), id, &[0]).unwrap();
        let keyword = before[&0].iter().find(|s| s.start == 0).unwrap().style;

        publish(
            runtime.lua(),
            id,
            &json!([diag((0, 0, 0, 2), 1, "over the keyword")]),
            true,
        );
        let spans = highlight::line_spans(runtime.lua(), id, &[0]);
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        let buffer = editor.buffer(id).unwrap();
        let map = merge_spans(runtime.lua(), buffer, id, spans, &[0]).unwrap();
        let over = map[&0].iter().find(|s| s.start == 0 && s.end == 2).unwrap();
        assert_ne!(
            over.style, keyword,
            "later paint wins: the squiggle replaces the keyword span"
        );
    }

    #[tokio::test]
    async fn clear_frees_marks_bumps_the_epoch_and_reports_once() {
        let (runtime, id) = setup("fn main() {}\n");
        let baseline = mark_count(&runtime, id);
        publish(
            runtime.lua(),
            id,
            &json!([diag((0, 0, 0, 2), 1, "gone soon")]),
            true,
        );
        let after_publish = epoch(runtime.lua(), id);
        let _ = take_repaint(runtime.lua());

        let cleared = {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            clear(runtime.lua(), &mut editor, id)
        };
        assert!(cleared);
        assert_eq!(mark_count(&runtime, id), baseline);
        assert!(epoch(runtime.lua(), id) > after_publish);
        assert_eq!(take_repaint(runtime.lua()), vec![id]);
        runtime.exec("assert(#buf:diagnostics() == 0)").unwrap();

        // Clearing a clean buffer is a no-op: no epoch churn, no repaint.
        let cleared = {
            let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
            clear(runtime.lua(), &mut editor, id)
        };
        assert!(!cleared);
        assert!(take_repaint(runtime.lua()).is_empty());
    }

    // ── RR-5: the measure_marks D4 corner is reachable today ────────────

    /// The `measure_marks` (buffer.rs) worst corner — MATCH_CAP changes
    /// against a mark set near DIAGNOSTIC_CAP — is not a hypothetical: a
    /// `:replace` command and a full LSP diagnostic set land on the same
    /// buffer through this file's own `publish` (two marks per diagnostic,
    /// DIAGNOSTIC_CAP-truncated) and `Buffer::replace_all`, with nothing
    /// gating the two apart. This pins that the compound cost is real,
    /// against the same DESIGN §4.3 evidence base. Run:
    /// `cargo test -p iota-lua --release measure_replace_all_with_diagnostics -- --ignored --nocapture`
    #[tokio::test]
    #[ignore]
    #[allow(clippy::print_stdout)]
    async fn measure_replace_all_with_diagnostics() {
        // 4900 lines x two "cat" each = 9800 matches, under MATCH_CAP.
        const LINES: usize = 4900;
        let text: String = "let cat = cat_value(0);\n".repeat(LINES);

        // Control: the same replace with no diagnostics attached.
        let (runtime, _id) = setup(&text);
        let t = std::time::Instant::now();
        let n: usize = runtime
            .eval(r#"return buf:replace_all({ pattern = "cat" }, "bird")"#)
            .unwrap();
        let control = t.elapsed();

        // The reachable compound case: a full diagnostic set (two marks per
        // diagnostic, this file's `publish`) on the same buffer, then the
        // same user-facing replace.
        let (runtime2, id2) = setup(&text);
        let list: Vec<Value> = (0..LINES)
            .map(|i| diag((i as u64, 0, i as u64, 1), 1, "e"))
            .collect();
        assert!(publish(runtime2.lua(), id2, &Value::Array(list), true));
        let marks = mark_count(&runtime2, id2);
        assert_eq!(marks, LINES * 2);

        let t = std::time::Instant::now();
        let n2: usize = runtime2
            .eval(r#"return buf:replace_all({ pattern = "cat" }, "bird")"#)
            .unwrap();
        let with_diags = t.elapsed();
        assert_eq!((n, n2), (LINES * 2, LINES * 2));

        println!("matches={n}/{n2}  marks with diagnostics = {marks}");
        println!("replace_all, no diagnostics   : {:?}", control);
        println!("replace_all, full diagnostics : {:?}", with_diags);
        println!(
            "16ms frame budget exceeded: {}",
            with_diags.as_millis() > 16
        );
    }
}
