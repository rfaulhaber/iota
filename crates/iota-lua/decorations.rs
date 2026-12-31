//! Decorations: styled ranges, line fills and gutter signs that belong to a
//! buffer (docs/display.org DV-17).
//!
//! One [`DecorationStore`] app-data map beside the diagnostic store: each
//! buffer's items by namespace, all held by the buffer, so they move with its
//! text.
//!
//! A styled range has two marks in the buffer's own
//! [`MarkStore`](iota_core::mark::MarkStore): it starts at one that rides past
//! text inserted there and ends at one that does not, so nothing typed at its
//! edges joins it. Once the two meet the range is dead, and no edit can part
//! them again: whatever is inserted between them moves the start past the end.
//! A fill or a sign has a [line anchor](iota_core::line_anchor), which dies
//! with its line.
//!
//! The render path reads back through [`merge_spans`] and [`line_marks`], and
//! through [`epoch`], which tells a window that a buffer was decorated
//! without an edit. [`prune`] frees the marks of dead ranges.

use std::collections::{BTreeMap, HashMap};

use iota_core::buffer::{Buffer, BufferId};
use iota_core::damage::Damage;
use iota_core::editor::Editor;
use iota_core::line_anchor::LineAnchorId;
use iota_core::mark::{Bias, MarkId};
use mlua::{ErrorContext, FromLua, Lua, Table, Value};
use slotmap::SparseSecondaryMap;

use crate::error::LuaResultExt;
use crate::highlight::{self, LineSpan, Paint};
use crate::stale;

/// What a decoration does to a whole line. Styles are interned ids.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineMark {
    /// The style's background across the line's full width.
    Fill(u32),
    /// Text for the gutter beside the line.
    Sign(String, u32),
}

/// A styled run of text.
struct StyledRange {
    start: MarkId,
    end: MarkId,
    style: u32,
    /// Its place in the order the namespace was given its items.
    seq: u64,
    /// The index of the entry reaching furthest, among this one and those
    /// before it. Ends share a bias, so no edit changes which that is.
    furthest: usize,
}

/// A fill or a sign on one line.
struct LineItem {
    mark: LineMark,
    seq: u64,
}

/// One namespace's items.
#[derive(Default)]
struct Namespace {
    /// Sorted by start, which no edit disturbs: marks of one bias keep their
    /// order.
    ranges: Vec<StyledRange>,
    /// One anchor per item. An item whose line is gone is not found any more,
    /// and a later one takes its slot. Sparse, because the ids are the
    /// buffer's: a namespace of one item must not cost what the others hold.
    lines: SparseSecondaryMap<LineAnchorId, LineItem>,
    next_seq: u64,
    /// How many ranges were left when all of them were last pruned.
    pruned: usize,
}

/// Items the buffer holds, yet to be put in their namespace.
struct Held {
    ranges: Vec<StyledRange>,
    lines: Vec<(LineAnchorId, LineItem)>,
    /// How many were given, those that paint nothing included.
    given: u64,
}

#[derive(Default)]
struct BufferDecorations {
    /// Namespaces paint in name order.
    namespaces: BTreeMap<String, Namespace>,
    epoch: u64,
}

#[derive(Default)]
struct DecorationStore {
    map: HashMap<BufferId, BufferDecorations>,
}

fn with_store<R>(lua: &Lua, f: impl FnOnce(&mut DecorationStore) -> R) -> R {
    if let Some(mut store) = lua.app_data_mut::<DecorationStore>() {
        return f(&mut store);
    }
    let mut store = DecorationStore::default();
    let result = f(&mut store);
    lua.set_app_data(store);
    result
}

/// A mark's offset. The store frees its marks together with their items, so
/// one that is held is always there.
fn at(buffer: &Buffer, mark: MarkId) -> usize {
    buffer.mark_offset(mark).unwrap_or_default()
}

impl StyledRange {
    fn is_dead(&self, buffer: &Buffer) -> bool {
        at(buffer, self.start) >= at(buffer, self.end)
    }

    fn free(&self, buffer: &mut Buffer) {
        buffer.remove_mark(self.start);
        buffer.remove_mark(self.end);
    }
}

impl Held {
    fn is_empty(&self) -> bool {
        self.ranges.is_empty() && self.lines.is_empty()
    }
}

impl Namespace {
    fn free(&self, buffer: &mut Buffer) {
        self.ranges.iter().for_each(|range| range.free(buffer));
        buffer.remove_line_anchors(self.lines.keys());
    }

    /// Take in `new`, whose items count as later than the ones here. Ranges
    /// that start past those cost only themselves; others cost a sort.
    fn append(&mut self, buffer: &Buffer, mut new: Held) {
        self.lines.reserve(new.lines.len());
        for (id, mut item) in new.lines {
            item.seq += self.next_seq;
            self.lines.insert(id, item);
        }
        for range in &mut new.ranges {
            range.seq += self.next_seq;
        }
        self.next_seq += new.given;

        let from = self.ranges.len();
        let sorted = match (self.ranges.last(), new.ranges.first()) {
            (Some(last), Some(first)) => at(buffer, last.start) <= at(buffer, first.start),
            _ => true,
        };
        self.ranges.append(&mut new.ranges);
        if sorted {
            self.index_ends(buffer, from);
        } else {
            self.ranges
                .sort_by_cached_key(|range| at(buffer, range.start));
            self.index_ends(buffer, 0);
        }
    }

    /// Recompute `furthest` from index `from` on.
    fn index_ends(&mut self, buffer: &Buffer, from: usize) {
        let mut best = from
            .checked_sub(1)
            .and_then(|index| self.ranges.get(index))
            .map(|range| range.furthest);
        let mut reach = best.map_or(0, |index| at(buffer, self.ranges[index].end));
        for index in from..self.ranges.len() {
            let end = at(buffer, self.ranges[index].end);
            if best.is_none() || end >= reach {
                (best, reach) = (Some(index), end);
            }
            self.ranges[index].furthest = best.unwrap_or(index);
        }
    }

    /// Free the dead among the ranges that start in one of `spans`, each
    /// `(from, to)` with both included, ascending.
    fn prune(&mut self, buffer: &mut Buffer, spans: &[(usize, usize)]) {
        // Found before any is freed: the search needs the marks of all.
        let mut dead = Vec::new();
        let mut index = 0;
        for &(from, to) in spans {
            index = index.max(
                self.ranges
                    .partition_point(|range| at(buffer, range.start) < from),
            );
            while let Some(range) = self.ranges.get(index)
                && at(buffer, range.start) <= to
            {
                if range.is_dead(buffer) {
                    dead.push(index);
                }
                index += 1;
            }
        }
        let Some(&first) = dead.first() else {
            return;
        };
        for index in dead {
            self.ranges[index].free(buffer);
        }
        self.ranges
            .retain(|range| buffer.mark_offset(range.end).is_some());
        self.index_ends(buffer, first);
    }

    /// Whether so many ranges came since the last full pruning that another
    /// costs no more than they did. A buffer no window shows is pruned by
    /// nothing else.
    fn is_overgrown(&self) -> bool {
        const SMALL: usize = 1024;
        self.ranges.len() > 2 * self.pruned.max(SMALL)
    }
}

// ── Set / add / clear ────────────────────────────────────────────────

/// A range as Lua gave it. The style is `None` for a group the theme does not
/// have: such an item is checked like any other and then paints nothing.
struct NewRange {
    from: usize,
    to: usize,
    style: Option<u32>,
    seq: u64,
}

/// A fill or a sign as Lua gave it.
struct NewLine {
    line: usize,
    mark: Option<LineMark>,
    seq: u64,
}

#[derive(Default)]
struct NewItems {
    ranges: Vec<NewRange>,
    lines: Vec<NewLine>,
}

impl NewItems {
    fn len(&self) -> usize {
        self.ranges.len() + self.lines.len()
    }
}

/// An offset or a line of an item. mlua's own conversion drops a fraction.
struct Whole(usize);

impl FromLua for Whole {
    fn from_lua(value: Value, lua: &Lua) -> mlua::Result<Self> {
        if !value.is_integer()
            && let Some(number) = lua.coerce_number(value.clone())?
            && number.fract() != 0.0
        {
            // Lua's words for it.
            return Err(mlua::Error::external(
                "number has no integer representation",
            ));
        }
        usize::from_lua(value, lua).map(Self)
    }
}

/// Read `items`. This calls Lua to resolve theme groups, so no app data may
/// be borrowed.
fn parse(lua: &Lua, items: &Table) -> mlua::Result<NewItems> {
    let mut styles: BTreeMap<String, Option<u32>> = BTreeMap::new();
    let mut style_of = |group: String| -> mlua::Result<Option<u32>> {
        if let Some(&style) = styles.get(&group) {
            return Ok(style);
        }
        let style = highlight::style_for_group(lua, &group)?;
        styles.insert(group, style);
        Ok(style)
    };
    // Made once: a key given as text is copied into Lua at every lookup.
    let key = |name: &str| lua.create_string(name);
    let (line_key, from_key, to_key) = (key("line")?, key("from")?, key("to")?);
    let (group_key, fill_key, sign_key) = (key("group")?, key("fill")?, key("sign")?);
    let mut new = NewItems {
        ranges: Vec::with_capacity(items.raw_len()),
        lines: Vec::new(),
    };
    let mut parse_one = |item: Table, seq: u64| -> mlua::Result<()> {
        if let Some(Whole(from)) = item.raw_get(&from_key)? {
            let Whole(to) = item.raw_get(&to_key)?;
            new.ranges.push(NewRange {
                from,
                to,
                style: style_of(item.raw_get(&group_key)?)?,
                seq,
            });
            return Ok(());
        }
        let line: Option<Whole> = item.raw_get(&line_key)?;
        let Whole(line) =
            line.ok_or_else(|| mlua::Error::external("neither a range nor a line item"))?;
        let fill: Option<String> = item.raw_get(&fill_key)?;
        let sign: Option<Table> = item.raw_get(&sign_key)?;
        let mark = match (fill, sign) {
            (Some(group), None) => style_of(group)?.map(LineMark::Fill),
            (None, Some(sign)) => {
                let text: String = sign.raw_get(1)?;
                style_of(sign.raw_get(2)?)?.map(|style| LineMark::Sign(text, style))
            }
            _ => {
                return Err(mlua::Error::external(
                    "a line takes either a fill or a sign",
                ));
            }
        };
        new.lines.push(NewLine { line, mark, seq });
        Ok(())
    };
    for (index, item) in items.sequence_values::<Table>().enumerate() {
        let seq = index as u64;
        item.and_then(|item| parse_one(item, seq))
            .with_context(|_| nth(seq))?;
    }
    Ok(new)
}

/// Hold `items` in the buffer. An item that names no place in the text raises and
/// leaves nothing behind.
fn hold(buffer: &mut Buffer, items: NewItems) -> mlua::Result<Held> {
    let given = items.len() as u64;
    let NewItems { mut ranges, lines } = items;
    let paints = |range: &NewRange| range.style.is_some() && range.from < range.to;
    for range in ranges.iter().filter(|range| !paints(range)) {
        buffer
            .check_range(range.from, range.to)
            .to_lua()
            .with_context(|_| nth(range.seq))?;
    }
    ranges.retain(paints);
    if !ranges.is_sorted_by_key(|range| range.from) {
        ranges.sort_by_key(|range| range.from);
    }

    for new in &lines {
        buffer
            .line_to_byte(new.line)
            .to_lua()
            .with_context(|_| nth(new.seq))?;
    }

    let wanted = ranges
        .iter()
        .flat_map(|range| [(range.from, Bias::After), (range.to, Bias::Before)]);
    let marks = buffer.create_marks(wanted).to_lua().map_err(|err| {
        let is_bad = |range: &&NewRange| {
            !buffer.is_char_boundary(range.from) || !buffer.is_char_boundary(range.to)
        };
        match ranges.iter().filter(is_bad).map(|range| range.seq).min() {
            Some(seq) => err.context(nth(seq)),
            None => err,
        }
    })?;
    let ranges = ranges
        .iter()
        .zip(marks.as_chunks().0)
        .map(|(range, &[start, end])| StyledRange {
            start,
            end,
            style: range.style.unwrap_or_default(),
            seq: range.seq,
            furthest: 0,
        })
        .collect();

    // An empty buffer has nothing to hold a line.
    let lines: Vec<(usize, LineItem)> = lines
        .into_iter()
        .filter(|_| !buffer.is_empty())
        .filter_map(|NewLine { line, mark, seq }| Some((line, LineItem { mark: mark?, seq })))
        .collect();
    let numbers: Vec<usize> = lines.iter().map(|&(line, _)| line).collect();
    let anchors = buffer.create_line_anchors(&numbers).to_lua()?;
    let items = lines.into_iter().map(|(_, item)| item);
    Ok(Held {
        ranges,
        lines: anchors.into_iter().zip(items).collect(),
        given,
    })
}

/// Names an item in an error, counting as Lua does.
fn nth(seq: u64) -> String {
    format!("decoration {}", seq + 1)
}

/// `buffer:set_decorations(namespace, items)`: replace what the namespace
/// holds.
pub(crate) fn set(lua: &Lua, id: BufferId, namespace: String, items: &Table) -> mlua::Result<()> {
    let items = parse(lua, items)?;
    install(lua, id, namespace, items, true)
}

/// `buffer:add_decorations(namespace, items)`: put items after what the
/// namespace holds, at a cost in proportion to them. Ranges that start before
/// one it holds are the exception: all of the namespace's are sorted again.
pub(crate) fn add(lua: &Lua, id: BufferId, namespace: String, items: &Table) -> mlua::Result<()> {
    let items = parse(lua, items)?;
    install(lua, id, namespace, items, false)
}

/// `buffer:clear_decorations(namespace)`.
pub(crate) fn clear(lua: &Lua, id: BufferId, namespace: String) -> mlua::Result<()> {
    install(lua, id, namespace, NewItems::default(), true)
}

fn install(
    lua: &Lua,
    id: BufferId,
    name: String,
    items: NewItems,
    replace: bool,
) -> mlua::Result<()> {
    // The store has to exist before the editor is borrowed: creating app data
    // panics while any is.
    with_store(lua, |_| ());
    let mut editor = lua
        .app_data_mut::<Editor>()
        .ok_or_else(|| mlua::Error::external("editor not initialized"))?;
    let buffer = editor
        .buffer_mut(id)
        .ok_or_else(|| mlua::Error::external("buffer closed"))?;
    if items.len() > 0 {
        stale::check(lua, id, buffer.version())?;
    }
    let new = hold(buffer, items)?;
    with_store(lua, |store| {
        let record = store.map.entry(id).or_default();
        let old = if replace {
            record.namespaces.remove(&name)
        } else {
            None
        };
        if let Some(old) = &old {
            old.free(buffer);
        }
        if !new.is_empty() {
            let namespace = record.namespaces.entry(name).or_default();
            namespace.append(buffer, new);
            if namespace.is_overgrown() {
                namespace.prune(buffer, &[(0, usize::MAX)]);
                namespace.pruned = namespace.ranges.len();
            }
        } else if old.is_none() {
            return;
        }
        record.epoch += 1;
    });
    Ok(())
}

/// Forget a closed buffer's decorations. What held them went with it.
pub(crate) fn remove(lua: &Lua, id: BufferId) {
    with_store(lua, |store| store.map.remove(&id));
}

/// Free the ranges that the edits behind `damage` killed. Nothing shows them
/// already, but their marks cost every later edit. A dead range lies where the
/// text it covered was, so only damaged lines are searched.
pub fn prune(lua: &Lua, id: BufferId, damage: &Damage) {
    let Some(mut store) = lua.app_data_mut::<DecorationStore>() else {
        return;
    };
    let Some(record) = store.map.get_mut(&id) else {
        return;
    };
    let Some(mut editor) = lua.app_data_mut::<Editor>() else {
        return;
    };
    let Some(buffer) = editor.buffer_mut(id) else {
        return;
    };
    // Each stretch of damaged lines, up to where the line after it starts. One
    // line sooner, where the end of a CRLF that lost its text is.
    let tail = damage.from.map(|from| (from, usize::MAX));
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (line, next) in damage
        .lines
        .iter()
        .take_while(|&&line| damage.from.is_none_or(|from| line < from))
        .map(|&line| (line, line + 1))
        .chain(tail)
    {
        let line = line.saturating_sub(1);
        match runs.last_mut() {
            Some((_, end)) if line <= *end => *end = next,
            _ => runs.push((line, next)),
        }
    }
    let spans: Vec<(usize, usize)> = runs
        .into_iter()
        .filter_map(|(line, next)| {
            let end = buffer.line_to_byte(next).unwrap_or(usize::MAX);
            Some((buffer.line_to_byte(line).ok()?, end))
        })
        .collect();
    for namespace in record.namespaces.values_mut() {
        namespace.prune(buffer, &spans);
    }
}

/// A counter that moves whenever `id`'s decorations change without an edit.
/// The buffer version stands still then, so this is what tells a window to
/// redraw.
pub fn epoch(lua: &Lua, id: BufferId) -> u64 {
    lua.app_data_ref::<DecorationStore>()
        .and_then(|store| store.map.get(&id).map(|record| record.epoch))
        .unwrap_or(0)
}

// ── Paint ────────────────────────────────────────────────────────────

/// Paint `id`'s styled ranges onto the span map for `indices` (ascending),
/// between syntax and diagnostics. `None` in and nothing to paint preserves
/// the caller's "no highlighter" default rendering.
pub fn merge_spans(
    lua: &Lua,
    buffer: &Buffer,
    id: BufferId,
    spans: Option<HashMap<usize, Vec<LineSpan>>>,
    indices: &[usize],
) -> Option<HashMap<usize, Vec<LineSpan>>> {
    let Some(store) = lua.app_data_ref::<DecorationStore>() else {
        return spans;
    };
    let Some(record) = store.map.get(&id) else {
        return spans;
    };
    let lines = highlight::line_extents(buffer, indices);
    let (Some(&(_, lo, _)), Some(&(.., hi))) = (lines.first(), lines.last()) else {
        return spans;
    };

    let mut paints: Vec<Vec<Paint>> = vec![Vec::new(); lines.len()];
    for Namespace { ranges, .. } in record.namespaces.values() {
        let mut found = Vec::new();
        let mut index = ranges.partition_point(|range| at(buffer, range.start) < hi);
        while let Some(range) = index.checked_sub(1).map(|last| &ranges[last]) {
            if at(buffer, ranges[range.furthest].end) <= lo {
                break;
            }
            index -= 1;
            let (from, to) = (at(buffer, range.start), at(buffer, range.end));
            if from < to && to > lo {
                found.push((range.seq, from, to, range.style));
            }
        }
        found.sort_unstable_by_key(|&(seq, ..)| seq);
        for (_, from, to, style) in found {
            let first = lines.partition_point(|&(.., end)| end <= from);
            for (&(_, start, end), paints) in lines[first..].iter().zip(&mut paints[first..]) {
                if start >= to {
                    break;
                }
                paints.push(Paint {
                    start: from.max(start) - start,
                    end: to.min(end) - start,
                    style: Some(style),
                });
            }
        }
    }
    if paints.iter().all(Vec::is_empty) {
        return spans;
    }
    let mut map = spans.unwrap_or_default();
    for (&(line, ..), paints) in lines.iter().zip(&paints) {
        if !paints.is_empty() {
            highlight::paint_all(map.entry(line).or_default(), paints);
        }
    }
    Some(map)
}

/// The fills and signs on the lines of `indices` (ascending), each line's in
/// paint order: a later one covers an earlier one of its kind.
pub fn line_marks(
    lua: &Lua,
    buffer: &Buffer,
    id: BufferId,
    indices: &[usize],
) -> HashMap<usize, Vec<LineMark>> {
    let mut out: HashMap<usize, Vec<LineMark>> = HashMap::new();
    let Some(store) = lua.app_data_ref::<DecorationStore>() else {
        return out;
    };
    let Some(record) = store.map.get(&id) else {
        return out;
    };
    let (Some(&first), Some(&last)) = (indices.first(), indices.last()) else {
        return out;
    };
    let (Ok(lo), Ok(hi)) = (buffer.line_to_byte(first), buffer.line_to_byte(last)) else {
        return out;
    };
    let anchored: Vec<(usize, LineAnchorId)> = buffer
        .line_anchors_within(lo..=hi)
        .filter_map(|(offset, anchor)| Some((buffer.byte_to_line(offset).ok()?, anchor)))
        .filter(|(line, _)| indices.binary_search(line).is_ok())
        .collect();
    for Namespace { lines, .. } in record.namespaces.values() {
        let mut found: Vec<(usize, &LineItem)> = anchored
            .iter()
            .filter_map(|&(line, anchor)| Some((line, lines.get(anchor)?)))
            .collect();
        found.sort_unstable_by_key(|(_, item)| item.seq);
        for (line, item) in found {
            out.entry(line).or_default().push(item.mark.clone());
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use iota_core::edit::{Edit, EditOp};

    use super::*;
    use crate::buffer::BufferHandle;
    use crate::runtime::LuaRuntime;

    /// A runtime with the core policy layer (theme included) and one buffer,
    /// exposed to Lua as the global `buf`.
    fn setup(text: &str) -> (LuaRuntime, BufferId) {
        let mut editor = Editor::new();
        let id = editor.create_buffer_from_text(text);
        let runtime = LuaRuntime::new(editor).unwrap();
        crate::ui::install(runtime.lua()).unwrap();
        crate::register::install(runtime.lua()).unwrap();
        crate::command::Dispatcher::new(std::sync::Arc::new(crate::scheduler::Scheduler::new(
            tokio::runtime::Handle::current(),
        )))
        .install(runtime.lua())
        .unwrap();
        crate::keymap::install(runtime.lua()).unwrap();
        // One group per number: `style("n")` is the color #00000n.
        runtime
            .exec(
                r##"for n = 1, 9 do
                      iota.syntax.theme[tostring(n)] = { fg = "#00000" .. n }
                    end"##,
            )
            .unwrap();
        expose(&runtime, id);
        (runtime, id)
    }

    fn expose(runtime: &LuaRuntime, id: BufferId) {
        let globals = runtime.lua().globals();
        globals.set("buf", BufferHandle::new(id)).unwrap();
    }

    fn style(runtime: &LuaRuntime, group: &str) -> u32 {
        highlight::style_for_group(runtime.lua(), group)
            .unwrap()
            .unwrap()
    }

    fn with_buffer<R>(runtime: &LuaRuntime, id: BufferId, f: impl FnOnce(&Buffer) -> R) -> R {
        let editor = runtime.lua().app_data_ref::<Editor>().unwrap();
        f(editor.buffer(id).unwrap())
    }

    fn edit<R>(runtime: &LuaRuntime, id: BufferId, f: impl FnOnce(&mut Buffer) -> R) -> R {
        let mut editor = runtime.lua().app_data_mut::<Editor>().unwrap();
        f(editor.buffer_mut(id).unwrap())
    }

    /// What a render does with the damage of the edits before it.
    fn rendered(runtime: &LuaRuntime, id: BufferId) {
        let damage = edit(runtime, id, Buffer::take_damage);
        prune(runtime.lua(), id, &damage);
    }

    /// Marks and line anchors in the buffer.
    fn held(runtime: &LuaRuntime, id: BufferId) -> usize {
        with_buffer(runtime, id, |buffer| {
            buffer.mark_count() + buffer.line_anchor_count()
        })
    }

    /// The styled text of `lines`, in order: `(line, text, style)`.
    fn styled(runtime: &LuaRuntime, id: BufferId, lines: &[usize]) -> Vec<(usize, String, u32)> {
        with_buffer(runtime, id, |buffer| {
            let map = merge_spans(runtime.lua(), buffer, id, None, lines).unwrap_or_default();
            let mut out = Vec::new();
            for &line in lines {
                let text = buffer.line(line).unwrap();
                for span in map.get(&line).into_iter().flatten() {
                    out.push((line, text[span.start..span.end].to_owned(), span.style));
                }
            }
            out
        })
    }

    /// The signs of the whole buffer as `(line, text)`, in line order.
    fn signs(runtime: &LuaRuntime, id: BufferId) -> Vec<(usize, String)> {
        with_buffer(runtime, id, |buffer| {
            let lines: Vec<usize> = (0..buffer.len_lines()).collect();
            let mut out: Vec<(usize, String)> = line_marks(runtime.lua(), buffer, id, &lines)
                .into_iter()
                .flat_map(|(line, marks)| marks.into_iter().map(move |mark| (line, mark)))
                .filter_map(|(line, mark)| match mark {
                    LineMark::Sign(text, _) => Some((line, text)),
                    LineMark::Fill(_) => None,
                })
                .collect();
            out.sort();
            out
        })
    }

    fn sign(line: usize, text: &str) -> (usize, String) {
        (line, text.to_owned())
    }

    /// Put sign `text` on each `(line, text)`.
    fn put_signs(runtime: &LuaRuntime, items: &[(usize, &str)]) {
        let items: String = items
            .iter()
            .map(|(line, text)| format!("{{ line = {line}, sign = {{ '{text}', '1' }} }},"))
            .collect();
        runtime
            .exec(&format!("buf:set_decorations('signs', {{ {items} }})"))
            .unwrap();
    }

    // ── Ranges ───────────────────────────────────────────────────────

    #[tokio::test]
    async fn text_typed_at_either_edge_is_not_styled() {
        let (runtime, id) = setup("one two three\n");
        runtime
            .exec("buf:set_decorations('n', { { from = 4, to = 7, group = '1' } })")
            .unwrap();
        let one = style(&runtime, "1");
        assert_eq!(
            styled(&runtime, id, &[0]),
            [(0, "two".into(), one)],
            "as set"
        );
        runtime
            .exec("buf:insert(7, 'B') buf:insert(4, 'A')")
            .unwrap();
        assert_eq!(styled(&runtime, id, &[0]), [(0, "two".into(), one)]);
        runtime.exec("buf:insert(6, '-')").unwrap();
        assert_eq!(
            styled(&runtime, id, &[0]),
            [(0, "t-wo".into(), one)],
            "text typed inside a range is part of it"
        );
    }

    #[tokio::test]
    async fn a_range_over_several_lines_is_found_from_its_middle() {
        let (runtime, id) = setup(&"line\n".repeat(12));
        // Short ranges start between the long one and the line asked for, and
        // none of them reaches it.
        runtime
            .exec(
                r#"local items = { { from = 0, to = 50, group = "1" } }
                   for line = 1, 4 do
                     items[#items + 1] = { from = line * 5, to = line * 5 + 1, group = "2" }
                   end
                   buf:set_decorations("n", items)"#,
            )
            .unwrap();
        let one = style(&runtime, "1");
        assert_eq!(styled(&runtime, id, &[5]), [(5, "line".into(), one)]);
        assert_eq!(styled(&runtime, id, &[9]), [(9, "line".into(), one)]);
        assert!(styled(&runtime, id, &[10]).is_empty());
    }

    #[tokio::test]
    async fn an_emptied_range_is_dropped_and_its_marks_are_freed() {
        let (runtime, id) = setup("one two three\n");
        let baseline = held(&runtime, id);
        runtime
            .exec("buf:set_decorations('n', { { from = 4, to = 7, group = '1' } })")
            .unwrap();
        runtime.exec("buf:delete(3, 8)").unwrap();
        assert!(styled(&runtime, id, &[0]).is_empty());
        runtime.exec("buf:insert(3, ' two ')").unwrap();
        assert!(styled(&runtime, id, &[0]).is_empty());
        assert_eq!(held(&runtime, id), baseline + 2);
        rendered(&runtime, id);
        assert_eq!(held(&runtime, id), baseline);
    }

    #[tokio::test]
    async fn one_edit_on_many_lines_frees_the_dead_ranges_of_all() {
        // The word is on three lines in a row and on two further down.
        let text = "old b\nold b\nold b\na b\na b\na b\nold b\na b\na b\nold b\n";
        let (runtime, id) = setup(text);
        runtime
            .exec(
                r#"local items = {}
                   for line = 0, 9 do
                     local at = buf:line_to_byte(line)
                     local word = #buf:line(line) - 3
                     items[#items + 1] = { from = at, to = at + word, group = "1" }
                     items[#items + 1] = { from = at + word + 1, to = at + word + 2, group = "2" }
                   end
                   buf:set_decorations("n", items)"#,
            )
            .unwrap();
        rendered(&runtime, id);
        let before = held(&runtime, id);
        runtime
            .exec("buf:replace_all({ pattern = 'old' }, 'new')")
            .unwrap();
        rendered(&runtime, id);
        assert_eq!(held(&runtime, id), before - 5 * 2);
        let (one, two) = (style(&runtime, "1"), style(&runtime, "2"));
        assert_eq!(
            styled(&runtime, id, &[2, 3, 9]),
            [
                (2, "b".into(), two),
                (3, "a".into(), one),
                (3, "b".into(), two),
                (9, "b".into(), two),
            ]
        );
    }

    /// The deletion leaves a CRLF, so the marks are on the line before the
    /// one that was damaged.
    #[tokio::test]
    async fn a_range_that_dies_at_the_end_of_a_crlf_is_freed() {
        let (runtime, id) = setup("\rX\nY\n");
        let baseline = held(&runtime, id);
        runtime
            .exec("buf:set_decorations('n', { { from = 1, to = 2, group = '1' } })")
            .unwrap();
        rendered(&runtime, id);
        runtime.exec("buf:delete(1, 4)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "\r\n");
        rendered(&runtime, id);
        assert_eq!(held(&runtime, id), baseline);
    }

    // ── Line items ───────────────────────────────────────────────────

    #[tokio::test]
    async fn a_line_item_follows_its_line() {
        let (runtime, id) = setup("a\nb\nc\n");
        put_signs(&runtime, &[(1, "b")]);
        runtime.exec("buf:insert(0, 'x\\ny\\n')").unwrap();
        assert_eq!(signs(&runtime, id), [sign(3, "b")]);
        // Enter at its column 0: the line's text moves down, and the item
        // with it.
        runtime
            .exec("buf:insert(buf:line_to_byte(3), '\\n')")
            .unwrap();
        assert_eq!(signs(&runtime, id), [sign(4, "b")]);
        // Text typed at its column 0 is on the line like any other.
        runtime
            .exec("buf:insert(buf:line_to_byte(4), '  ')")
            .unwrap();
        assert_eq!(signs(&runtime, id), [sign(4, "b")]);
        // Enter within the line leaves the item with the first part.
        runtime
            .exec("buf:insert(buf:line_to_byte(4) + 3, '\\n')")
            .unwrap();
        assert_eq!(signs(&runtime, id), [sign(4, "b")]);
    }

    #[tokio::test]
    async fn deleting_the_line_drops_its_items() {
        let (runtime, id) = setup("a\nb\nc\nd");
        put_signs(&runtime, &[(1, "b"), (3, "d")]);
        runtime.exec("buf:delete(2, 4)").unwrap();
        assert_eq!(signs(&runtime, id), [sign(2, "d")]);
        // A last line without a newline goes together with the one before it.
        runtime.exec("buf:delete(3, 5)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "a\nc");
        assert_eq!(signs(&runtime, id), []);
    }

    #[tokio::test]
    async fn emptying_a_line_keeps_its_items() {
        let (runtime, id) = setup("a\nbbb\nc");
        put_signs(&runtime, &[(1, "b"), (2, "c")]);
        runtime.exec("buf:delete(2, 5)").unwrap();
        assert_eq!(signs(&runtime, id), [sign(1, "b"), sign(2, "c")]);
        runtime.exec("buf:insert(2, 'new')").unwrap();
        assert_eq!(signs(&runtime, id), [sign(1, "b"), sign(2, "c")]);
        // A last line without a newline is held by its text alone.
        runtime.exec("buf:delete(6, 7)").unwrap();
        assert_eq!(signs(&runtime, id), [sign(1, "b")]);
    }

    #[tokio::test]
    async fn a_last_line_that_grows_keeps_its_items() {
        let (runtime, id) = setup("a\nb");
        put_signs(&runtime, &[(1, "b")]);
        runtime.exec("buf:insert(3, 'cd')").unwrap();
        runtime.exec("buf:delete(2, 3)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "a\ncd");
        assert_eq!(signs(&runtime, id), [sign(1, "b")]);
        // Once it has a newline, that is enough to hold them.
        runtime.exec("buf:insert(4, '\\n')").unwrap();
        runtime.exec("buf:delete(2, 4)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "a\n\n");
        assert_eq!(signs(&runtime, id), [sign(1, "b")]);
    }

    #[tokio::test]
    async fn an_undo_does_not_bring_a_dropped_item_back() {
        for drawn in [false, true] {
            let (runtime, id) = setup("a\nb\nc\n");
            put_signs(&runtime, &[(1, "b")]);
            runtime
                .exec("buf:add_decorations('n', { { from = 4, to = 5, group = '1' } })")
                .unwrap();
            edit(&runtime, id, |buffer| buffer.delete(2, 6).unwrap());
            if drawn {
                rendered(&runtime, id);
            }
            edit(&runtime, id, |buffer| buffer.undo().unwrap());
            assert_eq!(with_buffer(&runtime, id, Buffer::text), "a\nb\nc\n");
            assert_eq!(signs(&runtime, id), []);
            assert!(styled(&runtime, id, &[0, 1, 2]).is_empty());
        }
    }

    #[tokio::test]
    async fn replacing_the_whole_text_drops_every_item() {
        let (runtime, id) = setup("a\nb\n");
        let baseline = held(&runtime, id);
        put_signs(&runtime, &[(0, "a"), (1, "b"), (2, "end")]);
        edit(&runtime, id, |buffer| {
            let len = buffer.len_bytes();
            buffer
                .apply(&[
                    EditOp::Delete { range: 0..len },
                    EditOp::Insert {
                        at: 0,
                        text: "a\nb\n".into(),
                    },
                ])
                .unwrap()
        });
        assert_eq!(signs(&runtime, id), []);
        rendered(&runtime, id);
        assert_eq!(held(&runtime, id), baseline);
    }

    #[tokio::test]
    async fn a_line_joined_onto_another_loses_its_items() {
        let (runtime, id) = setup("a\nb\nc\n");
        put_signs(&runtime, &[(0, "a"), (1, "b")]);
        runtime.exec("buf:delete(1, 2)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "ab\nc\n");
        assert_eq!(signs(&runtime, id), [sign(0, "a")]);
        // As for a deleted line, splitting the two again does not return it.
        edit(&runtime, id, |buffer| buffer.undo().unwrap());
        assert_eq!(signs(&runtime, id), [sign(0, "a")]);
        // At the start of a line the deleted text leaves nothing to join.
        put_signs(&runtime, &[(1, "b")]);
        runtime.exec("buf:delete(0, 2)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "b\nc\n");
        assert_eq!(signs(&runtime, id), [sign(0, "b")]);
    }

    #[tokio::test]
    async fn deleting_the_first_half_of_a_split_line_drops_its_items() {
        let (runtime, id) = setup("a\nfoo bar\nc\n");
        put_signs(&runtime, &[(1, "foo")]);
        runtime
            .exec("buf:delete(5, 6) buf:insert(5, '\\n')")
            .unwrap();
        assert_eq!(signs(&runtime, id), [sign(1, "foo")]);
        runtime.exec("buf:delete(2, 6)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "a\nbar\nc\n");
        assert_eq!(signs(&runtime, id), []);
    }

    #[tokio::test]
    async fn a_line_opened_below_does_not_inherit_a_deleted_lines_items() {
        let (runtime, id) = setup("a\nb\nc\n");
        put_signs(&runtime, &[(1, "b")]);
        runtime
            .exec("buf:insert(3, '\\nbelow') buf:delete(2, 4)")
            .unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "a\nbelow\nc\n");
        assert_eq!(signs(&runtime, id), []);
    }

    #[tokio::test]
    async fn text_typed_on_an_empty_last_line_keeps_its_items() {
        let (runtime, id) = setup("out\n");
        put_signs(&runtime, &[(1, "end")]);
        runtime.exec("buf:insert(4, 'typed')").unwrap();
        runtime.exec("buf:delete(0, 4)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "typed");
        assert_eq!(signs(&runtime, id), [sign(0, "end")]);
    }

    #[tokio::test]
    async fn text_typed_before_a_last_line_keeps_its_items() {
        let (runtime, id) = setup("a\nb");
        put_signs(&runtime, &[(1, "b")]);
        runtime.exec("buf:insert(2, 'xyz')").unwrap();
        runtime.exec("buf:delete(5, 6)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "a\nxyz");
        assert_eq!(signs(&runtime, id), [sign(1, "b")]);
    }

    #[tokio::test]
    async fn an_empty_last_line_and_an_empty_buffer() {
        let (runtime, id) = setup("a\n");
        put_signs(&runtime, &[(1, "end")]);
        assert_eq!(signs(&runtime, id), [sign(1, "end")]);
        runtime.exec("buf:insert(1, '\\nb')").unwrap();
        assert_eq!(signs(&runtime, id), [sign(2, "end")]);
        runtime.exec("buf:insert(4, 'text')").unwrap();
        assert_eq!(signs(&runtime, id), [sign(2, "end")]);
        // With a newline of its own it is a line like any other.
        runtime.exec("buf:insert(8, '\\nlast')").unwrap();
        assert_eq!(signs(&runtime, id), [sign(2, "end")]);
        runtime.exec("buf:delete(4, 9)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "a\nb\nlast");
        assert_eq!(signs(&runtime, id), []);

        let (runtime, id) = setup("");
        let baseline = held(&runtime, id);
        put_signs(&runtime, &[(0, "x")]);
        assert_eq!(signs(&runtime, id), []);
        assert_eq!(held(&runtime, id), baseline);
    }

    // ── Order, errors, bookkeeping ───────────────────────────────────

    #[tokio::test]
    async fn later_namespaces_and_later_items_win() {
        let (runtime, id) = setup("abcdefgh\n");
        runtime
            .exec(
                r#"buf:set_decorations("b", {
                     { line = 0, fill = "3" }, { line = 0, sign = { "3", "3" } },
                   })
                   buf:set_decorations("a", {
                     { line = 0, fill = "1" }, { line = 0, sign = { "1", "1" } },
                     { line = 0, fill = "2" }, { line = 0, sign = { "2", "2" } },
                     { from = 2, to = 6, group = "1" },
                     { from = 0, to = 4, group = "2" },
                   })"#,
            )
            .unwrap();
        let [one, two, three] = ["1", "2", "3"].map(|group| style(&runtime, group));
        let marks = |runtime: &LuaRuntime| {
            with_buffer(runtime, id, |buffer| {
                line_marks(runtime.lua(), buffer, id, &[0])
                    .remove(&0)
                    .unwrap_or_default()
            })
        };
        let pair =
            |style: u32, text: &str| [LineMark::Fill(style), LineMark::Sign(text.into(), style)];
        assert_eq!(
            marks(&runtime),
            [pair(one, "1"), pair(two, "2"), pair(three, "3")].concat()
        );
        // The later item wins where it overlaps an earlier one, though it
        // starts sooner in the text.
        assert_eq!(
            styled(&runtime, id, &[0]),
            [(0, "abcd".into(), two), (0, "ef".into(), one)]
        );
        // An added item is later than all there are.
        runtime
            .exec(
                r#"buf:add_decorations("a", {
                     { from = 3, to = 5, group = "3" }, { line = 0, fill = "3" },
                   })"#,
            )
            .unwrap();
        let added = vec![LineMark::Fill(three)];
        assert_eq!(
            marks(&runtime),
            [
                pair(one, "1").to_vec(),
                pair(two, "2").to_vec(),
                added,
                pair(three, "3").to_vec()
            ]
            .concat()
        );
        assert_eq!(
            styled(&runtime, id, &[0]),
            [
                (0, "abc".into(), two),
                (0, "de".into(), three),
                (0, "f".into(), one)
            ]
        );
    }

    #[tokio::test]
    async fn a_malformed_item_raises_and_changes_nothing() {
        let (runtime, id) = setup("one\ntw\u{f6}\n");
        put_signs(&runtime, &[(0, "kept")]);
        let (marks, before) = (held(&runtime, id), epoch(runtime.lua(), id));
        for bad in [
            "{}",
            "'text'",
            "{ from = 0, to = 2 }",
            "{ from = 0, group = '1' }",
            "{ from = 2, to = 1, group = '1' }",
            "{ from = 0, to = 99, group = '1' }",
            "{ from = 0, to = 7, group = '1' }",
            "{ from = 0, to = 99, group = 'no such group' }",
            "{ from = -1, to = 2, group = '1' }",
            "{ from = 0.5, to = 2, group = '1' }",
            "{ from = 0, to = 2.5, group = '1' }",
            "{ from = 0, to = '2.5', group = '1' }",
            "{ line = 0.5, fill = '1' }",
            "{ line = 3, fill = '1' }",
            "{ line = 3, fill = 'no such group' }",
            "{ line = 0 }",
            "{ line = 0, fill = '1', sign = { '+', '1' } }",
            "{ line = 0, sign = '+' }",
            "{ line = 0, sign = { '+' } }",
        ] {
            for method in ["set", "add"] {
                let err = runtime
                    .exec(&format!(
                        "buf:{method}_decorations('signs', \
                           {{ {{ line = 1, sign = {{ 'first', '1' }} }}, {bad} }})"
                    ))
                    .expect_err(bad)
                    .to_string();
                assert!(
                    bad == "'text'" || err.contains("decoration 2"),
                    "{bad}: {err}"
                );
                assert_eq!(signs(&runtime, id), [sign(0, "kept")], "{bad}");
                assert_eq!(held(&runtime, id), marks, "{bad}");
            }
        }
        assert_eq!(epoch(runtime.lua(), id), before);
    }

    #[tokio::test]
    async fn an_unknown_group_paints_nothing() {
        let (runtime, id) = setup("one\n");
        let baseline = held(&runtime, id);
        runtime
            .exec(
                r#"buf:set_decorations("n", {
                     { from = 0, to = 3, group = "nope" },
                     { line = 0, fill = "nope" },
                     { line = 0, sign = { "+", "nope" } },
                   })"#,
            )
            .unwrap();
        assert!(styled(&runtime, id, &[0]).is_empty());
        assert_eq!(signs(&runtime, id), []);
        assert_eq!(held(&runtime, id), baseline);
    }

    #[tokio::test]
    async fn every_change_moves_the_epoch_and_clearing_nothing_does_not() {
        let (runtime, id) = setup("one\n");
        let lua = runtime.lua();
        let baseline = held(&runtime, id);
        let mut last = epoch(lua, id);
        for (code, moves) in [
            ("buf:clear_decorations('n')", false),
            ("buf:set_decorations('n', {})", false),
            ("buf:add_decorations('n', {})", false),
            (
                "buf:set_decorations('n', { { line = 0, fill = '1' } })",
                true,
            ),
            (
                "buf:add_decorations('n', { { line = 0, fill = '2' } })",
                true,
            ),
            ("buf:clear_decorations('other')", false),
            (
                "buf:set_decorations('n', { { line = 0, fill = '3' } })",
                true,
            ),
            ("buf:clear_decorations('n')", true),
            ("buf:clear_decorations('n')", false),
        ] {
            runtime.exec(code).unwrap();
            let after = epoch(lua, id);
            assert_eq!(after > last, moves, "{code}");
            last = after;
        }
        assert_eq!(held(&runtime, id), baseline);
        put_signs(&runtime, &[(0, "x")]);
        runtime.exec("buf:close()").unwrap();
        assert_eq!(epoch(lua, id), 0, "a closed buffer is forgotten");
    }

    /// Output that is appended and trimmed in a buffer no window shows.
    #[tokio::test]
    async fn a_buffer_no_window_shows_does_not_pile_up_dead_items() {
        let (runtime, id) = setup("");
        runtime
            .exec(
                r#"for _ = 1, 5000 do
                     buf:delete(0, buf:len_bytes())
                     buf:insert(0, "out\n")
                     buf:add_decorations("n", {
                       { from = 0, to = 3, group = "1" }, { line = 0, fill = "1" },
                     })
                   end"#,
            )
            .unwrap();
        let marks = held(&runtime, id);
        assert!(marks < 6000, "{marks} marks for one line");
    }

    // ── Random edits ─────────────────────────────────────────────────

    /// The generator of `completion.rs`'s random walk.
    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    /// A character of the model text, with what covers it: the line items of
    /// its line and the ranges it is part of. A line's items are on each of
    /// its characters, the newline included, so what is left of the line after
    /// an edit says which line it is.
    #[derive(Clone)]
    struct Cell {
        ch: char,
        lines: Vec<usize>,
        ranges: Vec<usize>,
    }

    struct Model {
        cells: Vec<Cell>,
        /// The items of an empty last line, which has no characters.
        end: Vec<usize>,
        /// How many line items there were.
        items: usize,
        /// The namespace of each range, by its number, which is also the
        /// order they were given in.
        namespaces: Vec<usize>,
    }

    impl Model {
        /// The index of the cell at byte `offset`.
        fn cell_at(&self, offset: usize) -> usize {
            let mut at = 0;
            for (index, cell) in self.cells.iter().enumerate() {
                if at == offset {
                    return index;
                }
                at += cell.ch.len_utf8();
            }
            assert_eq!(at, offset);
            self.cells.len()
        }

        fn offset_of(&self, index: usize) -> usize {
            self.cells[..index].iter().map(|c| c.ch.len_utf8()).sum()
        }

        fn starts_line(&self, at: usize) -> bool {
            at == 0 || self.cells[at - 1].ch == '\n'
        }

        /// The cells from `at` to the end of its line, newline included.
        fn rest_of_line(&mut self, at: usize) -> &mut [Cell] {
            let rest = &mut self.cells[at..];
            let len = rest.iter().position(|cell| cell.ch == '\n');
            let len = len.map_or(rest.len(), |newline| newline + 1);
            &mut rest[..len]
        }

        fn step(&mut self, change: &Edit) {
            let at = self.cell_at(change.pos());
            match change {
                Edit::Insert { text, .. } => self.insert(at, text),
                Edit::Delete { text, .. } => self.delete(at, text.chars().count()),
            }
        }

        fn insert(&mut self, at: usize, text: &str) {
            // Text joins a range only between two characters of it.
            let ranges: Vec<usize> = match (at.checked_sub(1), self.cells.get(at)) {
                (Some(before), Some(after)) => {
                    let before = self.cells[before].ranges.iter();
                    let both = before.filter(|range| after.ranges.contains(range));
                    both.copied().collect()
                }
                _ => Vec::new(),
            };
            let starts_line = self.starts_line(at);
            let owned = match self.cells.get(at) {
                Some(cell) => cell.lines.clone(),
                None if starts_line => std::mem::take(&mut self.end),
                None => self.cells[at - 1].lines.clone(),
            };
            // An inserted newline ends the line: what follows it is another
            // one. Only at the start of a line with text is it the text before
            // the newline that is another line's.
            let parts: Vec<&str> = text.split_inclusive('\n').collect();
            let pushes_down = starts_line && at < self.cells.len();
            let own = match pushes_down {
                true if text.ends_with('\n') => None,
                true => Some(parts.len() - 1),
                false => Some(0),
            };
            if !pushes_down && text.contains('\n') {
                for cell in self.rest_of_line(at) {
                    cell.lines.clear();
                }
            }
            let cells: Vec<Cell> = parts
                .iter()
                .enumerate()
                .flat_map(|(part, text)| text.chars().map(move |ch| (part, ch)))
                .map(|(part, ch)| Cell {
                    ch,
                    lines: match own == Some(part) {
                        true => owned.clone(),
                        false => Vec::new(),
                    },
                    ranges: ranges.clone(),
                })
                .collect();
            self.cells.splice(at..at, cells);
        }

        fn delete(&mut self, at: usize, len: usize) {
            self.cells.drain(at..at + len);
            // An empty last line stays when the lines above it go. It is
            // joined onto text like any other, and an empty buffer holds none.
            if at == self.cells.len() && (at == 0 || !self.starts_line(at)) {
                self.end.clear();
            }
            // What is left of the last line joins the text before the cut.
            if !self.starts_line(at) {
                let onto = self.cells[at - 1].lines.clone();
                for cell in self.rest_of_line(at) {
                    cell.lines.clone_from(&onto);
                }
            }
        }

        fn text(&self) -> String {
            self.cells.iter().map(|cell| cell.ch).collect()
        }

        fn lines(&self) -> Vec<&[Cell]> {
            let mut lines: Vec<&[Cell]> =
                self.cells.split_inclusive(|cell| cell.ch == '\n').collect();
            if self.starts_line(self.cells.len()) {
                lines.push(&[]);
            }
            lines
        }

        /// What [`signs`] should say.
        fn signs(&self) -> Vec<(usize, String)> {
            let mut out: Vec<(usize, String)> = Vec::new();
            for (line, cells) in self.lines().into_iter().enumerate() {
                let items = cells.first().map_or(&self.end, |cell| &cell.lines);
                out.extend(items.iter().map(|item| (line, item.to_string())));
            }
            out.sort();
            out
        }
    }

    fn dead_ranges(runtime: &LuaRuntime, id: BufferId) -> usize {
        let store = runtime.lua().app_data_ref::<DecorationStore>().unwrap();
        with_buffer(runtime, id, |buffer| {
            let ranges = store.map[&id].namespaces.values().flat_map(|n| &n.ranges);
            ranges.filter(|range| range.is_dead(buffer)).count()
        })
    }

    /// The ranges sorted, and every entry's `furthest` the one it claims.
    fn assert_ordered(runtime: &LuaRuntime, id: BufferId, context: &str) {
        let store = runtime.lua().app_data_ref::<DecorationStore>().unwrap();
        with_buffer(runtime, id, |buffer| {
            for Namespace { ranges, .. } in store.map[&id].namespaces.values() {
                assert!(
                    ranges.is_sorted_by_key(|range| at(buffer, range.start)),
                    "{context}"
                );
                let mut reach = 0;
                for range in ranges {
                    reach = reach.max(at(buffer, range.end));
                    assert_eq!(at(buffer, ranges[range.furthest].end), reach, "{context}");
                }
            }
        });
    }

    /// Random edits, undos and additions against a model that knows what every
    /// character belongs to. A range covers exactly what it covered at first
    /// and what was typed inside it. A line item is on the line that has
    /// something of its own line left, and on no other. Half the runs prune
    /// after each edit, as a window does; the other half never do.
    #[tokio::test]
    async fn random_edits_never_grow_or_move_an_item() {
        const TEXTS: [&str; 6] = ["x", "\n", "\u{e9}", "a\nb", "\n\n", "word"];
        let (runtime, _) = setup("");
        let styles: Vec<u32> = (1..=9).map(|n| style(&runtime, &n.to_string())).collect();
        for seed in 1..=200_u64 {
            let mut rng = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut roll = |n: usize| (xorshift(&mut rng) % n as u64) as usize;
            let mut text: String = (0..2 + roll(6))
                .map(|_| ["\n", "a\n", "one\n", "tw\u{f6} three\n"][roll(4)])
                .collect();
            if roll(2) == 0 {
                text.push_str("last");
            }
            let id = edit_editor(&runtime, |editor| editor.create_buffer_from_text(&text));
            expose(&runtime, id);
            let baseline = held(&runtime, id);
            let mut model = Model {
                cells: text
                    .chars()
                    .map(|ch| Cell {
                        ch,
                        lines: Vec::new(),
                        ranges: Vec::new(),
                    })
                    .collect(),
                end: Vec::new(),
                items: 0,
                namespaces: Vec::new(),
            };
            for line in 0..model.lines().len() {
                add_sign(&runtime, &mut model, line);
            }
            for _ in 0..8 {
                add_range(&runtime, &mut model, &mut roll);
            }
            let draws = seed % 2 == 0;

            for step in 0..60 {
                let context = format!("seed {seed}, step {step}");
                let changes = edit(&runtime, id, |buffer| {
                    let len = model.cells.len();
                    let from = roll(len + 1);
                    let to = match roll(8) {
                        0 => len,
                        _ => (from + roll(6)).min(len),
                    };
                    let insert = EditOp::Insert {
                        at: model.offset_of(from),
                        text: TEXTS[roll(TEXTS.len())].into(),
                    };
                    let delete = EditOp::Delete {
                        range: model.offset_of(from)..model.offset_of(to),
                    };
                    let ops = match roll(10) {
                        0..=3 => vec![insert],
                        4..=6 => vec![delete],
                        7 => vec![delete, insert],
                        _ => {
                            return buffer.undo().map(|step| step.edits).unwrap_or_default();
                        }
                    };
                    let changes = buffer.apply(&ops).unwrap().changes;
                    buffer.commit_undo();
                    changes
                });
                changes.iter().for_each(|change| model.step(change));
                assert_eq!(with_buffer(&runtime, id, Buffer::text), model.text());
                if draws {
                    rendered(&runtime, id);
                    assert_eq!(dead_ranges(&runtime, id), 0, "{context}");
                }
                if roll(10) == 0 {
                    add_range(&runtime, &mut model, &mut roll);
                }
                if roll(10) == 0 {
                    let line = roll(model.lines().len());
                    add_sign(&runtime, &mut model, line);
                }
                assert_ordered(&runtime, id, &context);

                let lines = model.lines();
                let (a, b) = (roll(lines.len()), roll(lines.len()));
                let asked: Vec<usize> = (a.min(b)..=a.max(b)).collect();
                let painted: Vec<(usize, char, u32)> = styled(&runtime, id, &asked)
                    .into_iter()
                    .flat_map(|(line, text, style)| {
                        let chars: Vec<char> = text.chars().collect();
                        chars.into_iter().map(move |ch| (line, ch, style))
                    })
                    .collect();
                let expected: Vec<(usize, char, u32)> = asked
                    .iter()
                    .flat_map(|&line| lines[line].iter().map(move |cell| (line, cell)))
                    .filter(|(_, cell)| cell.ch != '\n')
                    .filter_map(|(line, cell)| {
                        let top = cell
                            .ranges
                            .iter()
                            .max_by_key(|&&range| (model.namespaces[range], range))?;
                        Some((line, cell.ch, styles[top % styles.len()]))
                    })
                    .collect();
                assert_eq!(painted, expected, "{context}");

                assert_eq!(signs(&runtime, id), model.signs(), "{context}");
            }

            edit(&runtime, id, |buffer| {
                buffer.delete(0, buffer.len_bytes()).unwrap();
            });
            rendered(&runtime, id);
            assert_eq!(held(&runtime, id), baseline, "seed {seed}");
        }
    }

    /// Put a sign on `line`, and on the model's.
    fn add_sign(runtime: &LuaRuntime, model: &mut Model, line: usize) {
        let item = model.items;
        model.items += 1;
        runtime
            .exec(&format!(
                "buf:add_decorations('signs', {{ {{ line = {line}, sign = {{ '{item}', '1' }} }} }})"
            ))
            .unwrap();
        let before: usize = model.lines()[..line].iter().map(|cells| cells.len()).sum();
        if before == model.cells.len() {
            // An empty buffer takes no line item.
            if before > 0 {
                model.end.push(item);
            }
            return;
        }
        for cell in model.rest_of_line(before) {
            cell.lines.push(item);
        }
    }

    /// Decorate a stretch of the text, and the model's.
    fn add_range(runtime: &LuaRuntime, model: &mut Model, roll: &mut impl FnMut(usize) -> usize) {
        if model.cells.is_empty() {
            return;
        }
        let (a, b) = (roll(model.cells.len()), roll(model.cells.len()));
        let (a, b) = (a.min(b), a.max(b) + 1);
        let (range, namespace) = (model.namespaces.len(), roll(2));
        runtime
            .exec(&format!(
                "buf:add_decorations('r{namespace}', {{ {{ from = {}, to = {}, group = '{}' }} }})",
                model.offset_of(a),
                model.offset_of(b),
                range % 9 + 1
            ))
            .unwrap();
        model.namespaces.push(namespace);
        for cell in &mut model.cells[a..b] {
            cell.ranges.push(range);
        }
    }

    fn edit_editor<R>(runtime: &LuaRuntime, f: impl FnOnce(&mut Editor) -> R) -> R {
        f(&mut runtime.lua().app_data_mut::<Editor>().unwrap())
    }
}
