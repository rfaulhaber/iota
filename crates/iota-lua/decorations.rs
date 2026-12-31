//! Decorations: styled ranges, line fills and gutter signs that belong to a
//! buffer (docs/display.org DV-17).
//!
//! One [`DecorationStore`] app-data map beside the diagnostic store: each
//! buffer's items by namespace, every item held by marks in the buffer's own
//! [`MarkStore`](iota_core::mark::MarkStore), so it moves with its text. An
//! item starts at a mark that rides past text inserted there and ends at one
//! that does not, so nothing typed at its edges joins it. Once the two meet
//! the item is dead, and no edit can part them again: whatever is inserted
//! between them moves the start past the end.
//!
//! The render path reads back through [`merge_spans`] and [`line_marks`], and
//! through [`epoch`], which tells a window that a buffer was decorated
//! without an edit. [`settle`] frees what an edit killed.

use std::collections::{BTreeMap, HashMap};

use iota_core::buffer::{Buffer, BufferId};
use iota_core::damage::Damage;
use iota_core::editor::Editor;
use iota_core::error::Error;
use iota_core::mark::{Bias, MarkId};
use mlua::{ErrorContext, Lua, Table};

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
    /// Where the line started. It stays behind when text is typed at the
    /// line's start, so text of another line between it and `start` means
    /// that the item's line was joined onto that one.
    above: MarkId,
    /// The first of the line's own text.
    start: MarkId,
    /// Just past the line's newline, or its text on a last line without one.
    end: MarkId,
    /// The line was the empty last one: `start` to `end` is the newline
    /// before it, and the line is the one after `end`.
    held_by_newline: bool,
    /// The line was the last one and had no newline.
    open: bool,
    /// Bytes from `above` to `end` when they were last fitted to the line; 0
    /// when an edit can call for fitting them again without changing that.
    len: usize,
    mark: LineMark,
    seq: u64,
}

/// One namespace's items. Both lists are sorted by start, which no edit
/// disturbs: marks of one bias keep their order.
#[derive(Default)]
struct Namespace {
    ranges: Vec<StyledRange>,
    lines: Vec<LineItem>,
    next_seq: u64,
    /// How many items were left when all of them were last settled.
    settled: usize,
}

#[derive(Default)]
struct BufferDecorations {
    /// Namespaces paint in name order. An empty one is not kept.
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

impl LineItem {
    /// Where an item on `line` has its `start` and `end`, and the item, its
    /// marks yet to be made. `None` in an empty buffer, where nothing could
    /// hold it.
    fn place(
        buffer: &Buffer,
        line: usize,
        (start, end, terminated): (usize, usize, bool),
        mark: LineMark,
        seq: u64,
    ) -> Option<(usize, usize, Self)> {
        let held_by_newline = start == end;
        let start = if held_by_newline {
            let before = line.checked_sub(1)?;
            let content = buffer.line_content_len_bytes(before).ok()?;
            buffer.line_to_byte(before).ok()? + content
        } else {
            start
        };
        let item = Self {
            above: MarkId::default(),
            start: MarkId::default(),
            end: MarkId::default(),
            held_by_newline,
            open: !terminated,
            len: if terminated { end - start } else { 0 },
            mark,
            seq,
        };
        Some((start, end, item))
    }

    fn is_dead(&self, buffer: &Buffer) -> bool {
        at(buffer, self.start) >= at(buffer, self.end)
    }

    fn free(&self, buffer: &mut Buffer) {
        for mark in [self.above, self.start, self.end] {
            buffer.remove_mark(mark);
        }
    }

    /// The line the item is on; `None` once it is dead, and while its line
    /// is joined onto the end of another.
    fn line(&self, buffer: &Buffer) -> Option<usize> {
        if self.is_dead(buffer) {
            return None;
        }
        if self.held_by_newline {
            return buffer.byte_to_line(at(buffer, self.end)).ok();
        }
        let line = buffer.byte_to_line(at(buffer, self.start)).ok()?;
        (buffer.line_to_byte(line).ok()? >= at(buffer, self.above)).then_some(line)
    }

    /// Fit the marks to the line as it is after an edit. A newline typed in
    /// the line ends it sooner than `end` says, and deleting what is left of
    /// it must not leave the item on the text that followed. Returns whether
    /// `start` moved.
    fn fit(&mut self, buffer: &mut Buffer) -> bool {
        if self.len != 0 && at(buffer, self.end) - at(buffer, self.above) == self.len {
            return false;
        }
        let Some((start, end, terminated)) = self
            .line(buffer)
            .and_then(|line| line_bounds(buffer, line).ok())
        else {
            return false;
        };
        let was_held_by_newline = self.held_by_newline;
        if was_held_by_newline {
            if !terminated {
                return false;
            }
            self.held_by_newline = false;
            let _ = buffer.set_mark(self.start, start);
        }
        // What follows `end` on the line is another line's text, joined to
        // this one, unless it is this line's newline or was typed at the end
        // of the buffer.
        let reach = at(buffer, self.end);
        let own = was_held_by_newline
            || self.open
            || reach >= end
            || matches!(buffer.char_at(reach), Ok('\n' | '\r'));
        let reach = if own { end } else { reach };
        let _ = buffer.set_mark(self.above, start);
        let _ = buffer.set_mark(self.end, reach);
        self.open = own && !terminated;
        self.len = if own && terminated { end - start } else { 0 };
        was_held_by_newline
    }
}

/// Where `line` starts and ends, its newline included, and whether it has
/// one.
fn line_bounds(buffer: &Buffer, line: usize) -> Result<(usize, usize, bool), Error> {
    let start = buffer.line_to_byte(line)?;
    let (end, terminated) = line_end(buffer, line)?;
    Ok((start, end, terminated))
}

fn line_end(buffer: &Buffer, line: usize) -> Result<(usize, bool), Error> {
    if line + 1 < buffer.len_lines() {
        Ok((buffer.line_to_byte(line + 1)?, true))
    } else {
        Ok((buffer.len_bytes(), false))
    }
}

impl Namespace {
    fn len(&self) -> usize {
        self.ranges.len() + self.lines.len()
    }

    fn free(&self, buffer: &mut Buffer) {
        self.ranges.iter().for_each(|range| range.free(buffer));
        self.lines.iter().for_each(|item| item.free(buffer));
    }

    /// Take in `new`, whose items count as later than the ones here. Items
    /// that start past those cost only themselves; others cost a sort.
    fn append(&mut self, buffer: &Buffer, mut new: Namespace) {
        if self.len() == 0 {
            *self = new;
            self.index_ends(buffer, 0);
            return;
        }
        for range in &mut new.ranges {
            range.seq += self.next_seq;
        }
        for item in &mut new.lines {
            item.seq += self.next_seq;
        }
        self.next_seq += new.next_seq;

        let follow = |last: Option<MarkId>, first: Option<MarkId>| match (last, first) {
            (Some(last), Some(first)) => at(buffer, last) <= at(buffer, first),
            _ => true,
        };
        let from = self.ranges.len();
        let sorted = follow(
            self.ranges.last().map(|range| range.start),
            new.ranges.first().map(|range| range.start),
        );
        self.ranges.append(&mut new.ranges);
        if sorted {
            self.index_ends(buffer, from);
        } else {
            self.ranges
                .sort_by_cached_key(|range| at(buffer, range.start));
            self.index_ends(buffer, 0);
        }

        let sorted = follow(
            self.lines.last().map(|item| item.start),
            new.lines.first().map(|item| item.start),
        );
        self.lines.append(&mut new.lines);
        if !sorted {
            self.lines.sort_by_cached_key(|item| at(buffer, item.start));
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

    /// Free the dead items that start at or after `from`, and fit the line
    /// items there to their lines.
    fn settle(&mut self, buffer: &mut Buffer, from: usize) {
        let first = self
            .ranges
            .partition_point(|range| at(buffer, range.start) < from);
        let mut dead = false;
        for range in &self.ranges[first..] {
            if range.is_dead(buffer) {
                range.free(buffer);
                dead = true;
            }
        }
        if dead {
            self.ranges
                .retain(|range| buffer.mark_offset(range.end).is_some());
            self.index_ends(buffer, first);
        }

        let first = self
            .lines
            .partition_point(|item| at(buffer, item.start) < from);
        let (mut dead, mut moved) = (false, false);
        for item in &mut self.lines[first..] {
            if item.is_dead(buffer) {
                item.free(buffer);
                dead = true;
            } else {
                moved |= item.fit(buffer);
            }
        }
        if dead {
            self.lines
                .retain(|item| buffer.mark_offset(item.end).is_some());
        }
        if moved {
            self.lines.sort_by_cached_key(|item| at(buffer, item.start));
        }
    }

    /// Whether so many items came since the last full settling that another
    /// costs no more than they did. A buffer no window shows is settled by
    /// nothing else.
    fn is_overgrown(&self) -> bool {
        const SMALL: usize = 1024;
        self.len() > 2 * self.settled.max(SMALL)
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
        let from: Option<usize> = item.raw_get(&from_key)?;
        if let Some(from) = from {
            new.ranges.push(NewRange {
                from,
                to: item.raw_get(&to_key)?,
                style: style_of(item.raw_get(&group_key)?)?,
                seq,
            });
            return Ok(());
        }
        let line: Option<usize> = item.raw_get(&line_key)?;
        let line = line.ok_or_else(|| mlua::Error::external("neither a range nor a line item"))?;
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

/// Hold `items` by marks. An item that names no place in the text raises and
/// leaves no mark behind.
fn hold(buffer: &mut Buffer, items: NewItems) -> mlua::Result<Namespace> {
    let next_seq = items.len() as u64;
    let NewItems { mut ranges, lines } = items;
    let paints = |range: &NewRange| range.style.is_some() && range.from < range.to;
    for range in ranges.iter().filter(|range| !paints(range)) {
        buffer
            .slice(range.from, range.to)
            .to_lua()
            .with_context(|_| nth(range.seq))?;
    }
    ranges.retain(paints);
    if !ranges.is_sorted_by_key(|range| range.from) {
        ranges.sort_by_key(|range| range.from);
    }

    // `(start, end, item)`, the item without its marks.
    let mut placed = Vec::with_capacity(lines.len());
    // Items mostly come line by line, and where one ends the next starts.
    let mut next = (0, 0);
    for NewLine { line, mark, seq } in lines {
        let bounds = if line == next.0 && line < buffer.len_lines() {
            line_end(buffer, line).map(|(end, terminated)| (next.1, end, terminated))
        } else {
            line_bounds(buffer, line)
        };
        let bounds = bounds.to_lua().with_context(|_| nth(seq))?;
        next = (line + 1, bounds.1);
        if let Some(mark) = mark {
            placed.extend(LineItem::place(buffer, line, bounds, mark, seq));
        }
    }
    if !placed.is_sorted_by_key(|&(start, ..)| start) {
        placed.sort_by_key(|&(start, ..)| start);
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

    // Every offset here is one the buffer gave for a line, so creating these
    // cannot fail.
    let wanted = placed.iter().flat_map(|&(start, end, ref item)| {
        let above = if item.held_by_newline { end } else { start };
        [
            (above, Bias::Before),
            (start, Bias::After),
            (end, Bias::Before),
        ]
    });
    let marks = buffer.create_marks(wanted).to_lua()?;
    let lines = placed
        .into_iter()
        .zip(marks.as_chunks().0)
        .map(|((_, _, item), &[above, start, end])| LineItem {
            above,
            start,
            end,
            ..item
        })
        .collect();
    Ok(Namespace {
        ranges,
        lines,
        next_seq,
        settled: 0,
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
/// namespace holds, at a cost in proportion to them.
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
        if new.len() > 0 {
            let namespace = record.namespaces.entry(name).or_default();
            namespace.append(buffer, new);
            if namespace.is_overgrown() {
                namespace.settle(buffer, 0);
                namespace.settled = namespace.len();
            }
        } else if old.is_none() {
            return;
        }
        record.epoch += 1;
    });
    Ok(())
}

/// Forget a closed buffer's decorations. Their marks went with it.
pub(crate) fn remove(lua: &Lua, id: BufferId) {
    with_store(lua, |store| store.map.remove(&id));
}

/// Bring `id`'s decorations up to date with the edits that caused `damage`:
/// free the dead ones and fit line items to their lines. Items before the
/// damaged text are not touched. The renderer calls this with each damage it
/// drains, so an item is fitted between one key and the next.
pub fn settle(lua: &Lua, id: BufferId, damage: &Damage) {
    let Some(line) = damage
        .lines
        .first()
        .copied()
        .into_iter()
        .chain(damage.from)
        .min()
    else {
        return;
    };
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
    // One line sooner, where the newline that holds an empty last line is.
    let from = buffer.line_to_byte(line.saturating_sub(1)).unwrap_or(0);
    record.namespaces.retain(|_, namespace| {
        namespace.settle(buffer, from);
        namespace.len() > 0
    });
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
    let Some(record) = store.map.get(&id).filter(|r| !r.namespaces.is_empty()) else {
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
    // One line sooner, where the newline that holds an empty last line is.
    let lo = buffer.line_to_byte(first.saturating_sub(1)).unwrap_or(0);
    let hi = line_bounds(buffer, last).map_or(buffer.len_bytes(), |(_, end, _)| end);
    for Namespace { lines, .. } in record.namespaces.values() {
        let from = lines.partition_point(|item| at(buffer, item.start) < lo);
        let mut found: Vec<(u64, usize, &LineMark)> = lines[from..]
            .iter()
            .take_while(|item| at(buffer, item.start) < hi)
            .filter_map(|item| Some((item.seq, item.line(buffer)?, &item.mark)))
            .filter(|(_, line, _)| indices.binary_search(line).is_ok())
            .collect();
        found.sort_unstable_by_key(|&(seq, ..)| seq);
        for (_, line, mark) in found {
            out.entry(line).or_default().push(mark.clone());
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
        settle(runtime.lua(), id, &damage);
    }

    fn mark_count(runtime: &LuaRuntime, id: BufferId) -> usize {
        with_buffer(runtime, id, Buffer::mark_count)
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
        let baseline = mark_count(&runtime, id);
        runtime
            .exec("buf:set_decorations('n', { { from = 4, to = 7, group = '1' } })")
            .unwrap();
        runtime.exec("buf:delete(3, 8)").unwrap();
        assert!(styled(&runtime, id, &[0]).is_empty());
        runtime.exec("buf:insert(3, ' two ')").unwrap();
        assert!(styled(&runtime, id, &[0]).is_empty());
        assert_eq!(mark_count(&runtime, id), baseline + 2);
        rendered(&runtime, id);
        assert_eq!(mark_count(&runtime, id), baseline);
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
        rendered(&runtime, id);
        runtime.exec("buf:delete(2, 3)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "a\ncd");
        assert_eq!(signs(&runtime, id), [sign(1, "b")]);
        // Once it has a newline, that is enough to hold them.
        runtime.exec("buf:insert(4, '\\n')").unwrap();
        rendered(&runtime, id);
        runtime.exec("buf:delete(2, 4)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "a\n\n");
        assert_eq!(signs(&runtime, id), [sign(1, "b")]);
    }

    #[tokio::test]
    async fn an_undo_does_not_bring_a_dropped_item_back() {
        for settled in [false, true] {
            let (runtime, id) = setup("a\nb\nc\n");
            put_signs(&runtime, &[(1, "b")]);
            runtime
                .exec("buf:add_decorations('n', { { from = 4, to = 5, group = '1' } })")
                .unwrap();
            edit(&runtime, id, |buffer| buffer.delete(2, 6).unwrap());
            if settled {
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
        let baseline = mark_count(&runtime, id);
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
        assert_eq!(mark_count(&runtime, id), baseline);
    }

    /// The line's own newline is on the line below by the time the line is
    /// deleted.
    #[tokio::test]
    async fn a_line_opened_below_does_not_inherit_a_deleted_lines_items() {
        let (runtime, id) = setup("a\nb\nc\n");
        put_signs(&runtime, &[(1, "b")]);
        runtime.exec("buf:insert(3, '\\nbelow')").unwrap();
        rendered(&runtime, id);
        assert_eq!(signs(&runtime, id), [sign(1, "b")]);
        runtime.exec("buf:delete(2, 4)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "a\nbelow\nc\n");
        assert_eq!(signs(&runtime, id), []);
    }

    #[tokio::test]
    async fn a_line_joined_onto_another_does_not_mark_it() {
        let (runtime, id) = setup("a\nb\nc\n");
        put_signs(&runtime, &[(0, "a"), (1, "b")]);
        runtime.exec("buf:delete(1, 2)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "ab\nc\n");
        assert_eq!(signs(&runtime, id), [sign(0, "a")]);
        rendered(&runtime, id);
        // Neither line was deleted, so splitting the two again shows both.
        edit(&runtime, id, |buffer| buffer.undo().unwrap());
        assert_eq!(signs(&runtime, id), [sign(0, "a"), sign(1, "b")]);
        // The first has its newline back, which holds it once it is emptied.
        rendered(&runtime, id);
        runtime.exec("buf:delete(0, 1)").unwrap();
        assert_eq!(signs(&runtime, id), [sign(0, "a"), sign(1, "b")]);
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
        rendered(&runtime, id);
        // With a newline of its own it is a line like any other.
        runtime.exec("buf:insert(8, '\\nlast')").unwrap();
        rendered(&runtime, id);
        assert_eq!(signs(&runtime, id), [sign(2, "end")]);
        runtime.exec("buf:delete(4, 9)").unwrap();
        assert_eq!(with_buffer(&runtime, id, Buffer::text), "a\nb\nlast");
        assert_eq!(signs(&runtime, id), []);

        let (runtime, id) = setup("");
        let baseline = mark_count(&runtime, id);
        put_signs(&runtime, &[(0, "x")]);
        assert_eq!(signs(&runtime, id), []);
        assert_eq!(mark_count(&runtime, id), baseline);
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
            .exec("buf:add_decorations('a', { { from = 3, to = 5, group = '3' } })")
            .unwrap();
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
        let (marks, before) = (mark_count(&runtime, id), epoch(runtime.lua(), id));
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
                assert_eq!(mark_count(&runtime, id), marks, "{bad}");
            }
        }
        assert_eq!(epoch(runtime.lua(), id), before);
    }

    #[tokio::test]
    async fn an_unknown_group_paints_nothing() {
        let (runtime, id) = setup("one\n");
        let baseline = mark_count(&runtime, id);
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
        assert_eq!(mark_count(&runtime, id), baseline);
    }

    #[tokio::test]
    async fn every_change_moves_the_epoch_and_clearing_nothing_does_not() {
        let (runtime, id) = setup("one\n");
        let lua = runtime.lua();
        let baseline = mark_count(&runtime, id);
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
        assert_eq!(mark_count(&runtime, id), baseline);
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
        let marks = mark_count(&runtime, id);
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

    /// A character of the model text: its index in the first text, if it was
    /// there, and the first lines and the ranges it is part of, as text typed
    /// inside one is.
    #[derive(Clone)]
    struct Cell {
        ch: char,
        id: Option<usize>,
        lines: Vec<usize>,
        ranges: Vec<usize>,
    }

    struct Model {
        cells: Vec<Cell>,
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

        /// Text joins a range or a line only between two characters of it.
        fn step(&mut self, change: &Edit) {
            let at = self.cell_at(change.pos());
            match change {
                Edit::Insert { text, .. } => {
                    let around = at
                        .checked_sub(1)
                        .and_then(|before| Some((&self.cells[before], self.cells.get(at)?)));
                    let shared = |of: fn(&Cell) -> &Vec<usize>| -> Vec<usize> {
                        let Some((before, after)) = around else {
                            return Vec::new();
                        };
                        let both = of(before).iter().filter(|&id| of(after).contains(id));
                        both.copied().collect()
                    };
                    let (lines, ranges) = (shared(|cell| &cell.lines), shared(|cell| &cell.ranges));
                    self.cells.splice(
                        at..at,
                        text.chars().map(|ch| Cell {
                            ch,
                            id: None,
                            lines: lines.clone(),
                            ranges: ranges.clone(),
                        }),
                    );
                }
                Edit::Delete { text, .. } => {
                    self.cells.drain(at..at + text.chars().count());
                }
            }
        }

        fn text(&self) -> String {
            self.cells.iter().map(|cell| cell.ch).collect()
        }

        fn lines(&self) -> Vec<&[Cell]> {
            let mut lines: Vec<&[Cell]> =
                self.cells.split_inclusive(|cell| cell.ch == '\n').collect();
            if self.cells.last().is_none_or(|cell| cell.ch == '\n') {
                lines.push(&[]);
            }
            lines
        }
    }

    /// Both lists sorted, and every entry's `furthest` the one it claims.
    fn assert_ordered(runtime: &LuaRuntime, id: BufferId, context: &str) {
        let store = runtime.lua().app_data_ref::<DecorationStore>().unwrap();
        with_buffer(runtime, id, |buffer| {
            for namespace in store.map[&id].namespaces.values() {
                let ranges = &namespace.ranges;
                assert!(
                    ranges.is_sorted_by_key(|range| at(buffer, range.start)),
                    "{context}"
                );
                assert!(
                    namespace
                        .lines
                        .is_sorted_by_key(|item| at(buffer, item.start)),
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

    /// Random edits, undos and additions against a model that knows where
    /// every character came from. A range covers exactly what it covered at
    /// first and what was typed inside it. A line item is on its own line or
    /// on none, and on it for as long as the line starts with the character
    /// it started with. Half the runs settle after each edit, as a window
    /// does; the other half never do.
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
            let baseline = mark_count(&runtime, id);
            let mut line = 0;
            let mut model = Model {
                cells: text
                    .chars()
                    .enumerate()
                    .map(|(id, ch)| {
                        let cell = Cell {
                            ch,
                            id: Some(id),
                            lines: vec![line],
                            ranges: Vec::new(),
                        };
                        line += usize::from(ch == '\n');
                        cell
                    })
                    .collect(),
                namespaces: Vec::new(),
            };
            let first_lines = line + 1;
            let first_of: Vec<Option<usize>> = (0..first_lines)
                .map(|line| {
                    let first = model.cells.iter().find(|cell| cell.lines == [line]);
                    first.and_then(|cell| cell.id)
                })
                .collect();
            let all: Vec<(usize, String)> = (0..first_lines)
                .map(|line| (line, line.to_string()))
                .collect();
            let borrowed: Vec<(usize, &str)> = all.iter().map(|(n, s)| (*n, s.as_str())).collect();
            put_signs(&runtime, &borrowed);
            assert_eq!(signs(&runtime, id), all, "seed {seed}");

            for _ in 0..8 {
                add_range(&runtime, &mut model, &mut roll);
            }
            let settles = seed % 2 == 0;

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
                if settles {
                    rendered(&runtime, id);
                }
                if roll(10) == 0 {
                    add_range(&runtime, &mut model, &mut roll);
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

                let shown = signs(&runtime, id);
                for (line, item) in &shown {
                    let first = lines[*line].iter().find(|cell| !cell.lines.is_empty());
                    let own: usize = item.parse().unwrap();
                    assert!(
                        first.is_none_or(|first| first.lines.contains(&own)),
                        "{context}: {shown:?}"
                    );
                }
                for (own, first) in first_of.iter().enumerate() {
                    let count = shown.iter().filter(|(_, s)| *s == own.to_string()).count();
                    assert!(count <= 1, "{context}: {shown:?}");
                    let Some(first) = *first else { continue };
                    let cells = &model.cells;
                    let Some(at) = cells.iter().position(|cell| cell.id == Some(first)) else {
                        continue;
                    };
                    let starts_a_line = at == 0 || cells[at - 1].ch == '\n';
                    let line = cells[..at].iter().filter(|cell| cell.ch == '\n').count();
                    assert!(
                        !starts_a_line || shown.contains(&(line, own.to_string())),
                        "{context}: {own} is missing from {shown:?}"
                    );
                }
            }

            edit(&runtime, id, |buffer| {
                buffer.delete(0, buffer.len_bytes()).unwrap();
            });
            rendered(&runtime, id);
            assert_eq!(mark_count(&runtime, id), baseline, "seed {seed}");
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
