use std::ops::RangeInclusive;
use std::time::Instant;

use camino::{Utf8Path, Utf8PathBuf};
use slotmap::new_key_type;

use crate::anchor::{AnchorId, ScrollAnchors};
use crate::cursor::CursorSnapshot;
use crate::damage::Damage;
use crate::edit::{AppliedEdits, ByteRange, Edit, EditOp};
use crate::encoding::Encoding;
use crate::error::{Error, Result};
use crate::io::FileIdentity;
use crate::line_anchor::{LineAnchorId, LineAnchors};
use crate::mark::{Bias, MarkId, MarkStore};
use crate::search::{MATCH_CAP, Matches, SearchQuery, SearchSpec};
use crate::syntax::{EditPoint, SyntaxDrain, SyntaxEdit, SyntaxLog};
use crate::textstore::{RopeyStore, TextStore};
use crate::undo::{Provenance, UndoCursors, UndoStep, UndoTree};
use crate::unit::{self, Direction, TextUnit};
use crate::view::ViewId;

new_key_type! {
    /// Stable identifier for a buffer within the editor.
    pub struct BufferId;
}

/// One line of a rectangle ([`Buffer::row_spans`]): byte offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowSpan {
    /// The left and right columns on this line.
    pub from: usize,
    pub to: usize,
    /// Where the line's content ends.
    pub end: usize,
}

/// How the file at a buffer's path compares with what the buffer last read
/// or wrote there (WS-16, WS-17). Set by the file watcher; every fresh
/// [`disk_identity`](Buffer::disk_identity) starts over at `InSync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiskState {
    /// The file matches what the buffer last read or wrote.
    #[default]
    InSync,
    /// The file has changed on disk since the buffer read or wrote it.
    Changed,
    /// The file no longer exists.
    Removed,
}

/// A text buffer: UTF-8 text behind a [`TextStore`], plus undo-relevant
/// metadata and a version counter.
///
/// All public positions are **byte offsets** on UTF-8 character boundaries
/// (DESIGN §2.2). Mutations go through [`apply`](Buffer::apply), which is the
/// single code path that normalizes a batch, bumps the version once, and
/// reports the applied changes. Undo, mark remapping, tree-sitter, and
/// protocol deltas are all fed from that report.
#[derive(Debug)]
pub struct Buffer {
    store: Box<dyn TextStore>,
    /// Monotonically increasing version, bumped once per applied batch (§2.3).
    version: u64,
    /// Marks remapped on every applied batch; the foundation for cursors and
    /// saved positions (§4.3).
    marks: MarkStore,
    /// The top lines of the views on this buffer, stepped through every
    /// change beside the marks.
    scroll_anchors: ScrollAnchors,
    /// Lines that something is attached to, stepped in the same way.
    line_anchors: LineAnchors,
    /// Tree-structured edit history (§7). [`apply`](Buffer::apply) records into
    /// its pending group; callers form undo steps via
    /// [`commit_undo`](Buffer::commit_undo) (the [`Editor`](crate::editor::Editor)
    /// does this per command, or less often when coalescing).
    undo: UndoTree,
    /// When the pending undo group last received an edit; feeds the lazy
    /// coalescing idle check (§7). Meaningless while nothing is pending.
    undo_pending_at: Option<Instant>,
    /// Damaged lines accumulated since the last [`take_damage`](Buffer::take_damage)
    /// (DESIGN §6.3); recorded on the single mutation path, so undo and redo
    /// mark damage the same way forward edits do.
    damage: Damage,
    /// Bounded log of changes for the syntax layer (docs/treesitter.org §3),
    /// recorded alongside damage and drained via
    /// [`take_syntax_edits`](Buffer::take_syntax_edits).
    syntax_edits: SyntaxLog,
    file_path: Option<Utf8PathBuf>,
    /// What to call the buffer when its path does not say it. Never empty.
    display_name: Option<String>,
    /// Whether its text is laid out in cells, like a terminal's screen.
    cell_grid: bool,
    modified: bool,
    /// The encoding the buffer saves in, and whether its text was loaded from
    /// a file holding byte sequences that are invalid in that encoding. Saving
    /// such a buffer is refused, so we don't silently round-trip lossy
    /// transformations.
    provenance: Provenance,
    /// What was on disk at `file_path` when the buffer was read or last
    /// written; `None` when no file is expected there (docs/async-loop.org
    /// §8.5, F1-1). A save compares against it before replacing the file.
    disk_identity: Option<FileIdentity>,
    /// Whether the file has changed since `disk_identity` was recorded
    /// (WS-17).
    disk_state: DiskState,
}

impl Default for Buffer {
    fn default() -> Self {
        Self {
            store: Box::new(RopeyStore::new()),
            version: 0,
            marks: MarkStore::new(),
            scroll_anchors: ScrollAnchors::default(),
            line_anchors: LineAnchors::default(),
            undo: UndoTree::new(),
            undo_pending_at: None,
            damage: Damage::default(),
            syntax_edits: SyntaxLog::default(),
            file_path: None,
            display_name: None,
            cell_grid: false,
            modified: false,
            provenance: Provenance {
                encoding: Encoding::default(),
                lossy: false,
            },
            disk_identity: None,
            disk_state: DiskState::InSync,
        }
    }
}

impl From<&str> for Buffer {
    fn from(text: &str) -> Self {
        Self {
            store: Box::new(RopeyStore::from_text(text)),
            version: 0,
            marks: MarkStore::new(),
            scroll_anchors: ScrollAnchors::default(),
            line_anchors: LineAnchors::default(),
            undo: UndoTree::new(),
            undo_pending_at: None,
            damage: Damage::default(),
            syntax_edits: SyntaxLog::default(),
            file_path: None,
            display_name: None,
            cell_grid: false,
            modified: false,
            provenance: Provenance {
                encoding: Encoding::default(),
                lossy: false,
            },
            disk_identity: None,
            disk_state: DiskState::InSync,
        }
    }
}

impl Buffer {
    pub fn new() -> Self {
        Self::default()
    }

    // ── Editing ──────────────────────────────────────────────────────

    /// Apply a batch of edit intentions atomically.
    ///
    /// The whole batch is validated first; if any edit is out of bounds, has
    /// an inverted range, or lands off a character boundary, nothing is applied
    /// and the error is returned. Valid edits are then normalized into
    /// reverse-positional order (highest offset first, so lower offsets stay
    /// valid as edits apply) and applied. When two edits in the same batch
    /// overlap, the lower one is dropped (the conservative rule of §3.4) and
    /// reported in [`AppliedEdits::dropped`]. Empty edits (zero-width deletes,
    /// empty inserts) are skipped.
    ///
    /// The version is incremented once iff at least one edit was applied.
    pub fn apply(&mut self, ops: &[EditOp]) -> Result<AppliedEdits> {
        for op in ops {
            self.validate_op(op)?;
        }

        // Highest start first; a stable sort preserves input order for ties
        // (e.g. two cursors inserting at the same offset).
        let mut order: Vec<usize> = (0..ops.len()).collect();
        order.sort_by(|&a, &b| ops[b].start().cmp(&ops[a].start()));

        // Decide the recorded changes against the *pristine* store (no mutation
        // yet). Edits are non-overlapping after the drop rule, so slicing at
        // original offsets is valid regardless of order.
        let mut changes = Vec::new();
        let mut dropped = Vec::new();
        let mut min_applied_start = usize::MAX;

        for &i in &order {
            let op = &ops[i];
            if op.is_noop() {
                continue;
            }
            let (start, end) = op.span();
            if end > min_applied_start {
                dropped.push(op.clone());
                continue;
            }
            match op {
                EditOp::Insert { at, text } => changes.push(Edit::Insert {
                    pos: *at,
                    text: text.clone(),
                }),
                EditOp::Delete { range } => changes.push(Edit::Delete {
                    pos: range.start,
                    text: self.store.slice(range.clone()),
                }),
            }
            min_applied_start = min_applied_start.min(start);
        }

        if !dropped.is_empty() {
            log::warn!(
                "buffer apply: dropped {} overlapping edit(s) from a batch of {}",
                dropped.len(),
                ops.len()
            );
        }

        // `changes` is in reverse-positional order (highest offset first), so
        // applying it left-to-right keeps lower offsets valid throughout.
        self.commit_changes_to_store(&changes);
        for change in &changes {
            self.undo.record(change.clone());
        }
        if !changes.is_empty() {
            self.undo_pending_at = Some(Instant::now());
        }

        Ok(AppliedEdits {
            version: self.version,
            changes,
            dropped,
        })
    }

    /// Mutate the store by `changes` (in the given order), remap marks and
    /// anchors, and bump the version once — without recording undo.
    ///
    /// Shared by [`apply`](Buffer::apply) (after normalization) and by
    /// [`undo`](Buffer::undo)/[`redo`](Buffer::redo), which replay recorded
    /// changes that must not themselves be recorded again. `changes` must be in
    /// application order (highest offset first) so lower offsets stay valid.
    fn commit_changes_to_store(&mut self, changes: &[Edit]) {
        for (i, change) in changes.iter().enumerate() {
            // The start's line and point come from before the mutation, the
            // only store the offset is guaranteed valid in.
            let line = self.store.byte_to_line(change.pos());
            let lines_before = self.store.len_lines();
            if self.syntax_edits.is_recording() {
                let (row, col) = self.store.row_col(change.pos());
                let point = EditPoint { row, col };
                self.syntax_edits.record(match change {
                    Edit::Insert { pos, text } => SyntaxEdit::insert(*pos, point, text),
                    Edit::Delete { pos, text } => SyntaxEdit::delete(*pos, point, text),
                });
            }
            match change {
                Edit::Insert { pos, text } => {
                    self.store.insert(*pos, text);
                    let replacing = i.checked_sub(1).is_some_and(|before| {
                        matches!(&changes[before], Edit::Delete { pos: cut, .. } if cut == pos)
                    });
                    self.scroll_anchors
                        .after_insert(&*self.store, *pos, text.len(), replacing);
                    self.line_anchors
                        .after_insert(&*self.store, *pos, text.len());
                }
                Edit::Delete { pos, text } => {
                    self.scroll_anchors
                        .before_delete(&*self.store, *pos, text.len());
                    self.line_anchors
                        .before_delete(&*self.store, *pos, text.len());
                    self.store.remove(*pos..*pos + text.len());
                    self.line_anchors.after_delete(&*self.store, *pos);
                }
            }
            if self.store.len_lines() == lines_before {
                // Joining or splitting a CRLF moves the start to a neighboring
                // line while the count stays the same, so the line it lands on
                // changed as well.
                self.damage.line(line);
                self.damage.line(self.store.byte_to_line(change.pos()));
            } else {
                self.damage.structural(line);
            }
        }
        if !changes.is_empty() {
            self.marks.remap(changes);
            self.version += 1;
            self.modified = true;
        }
    }

    /// Insert `text` at byte offset `at` (valid offsets are `0..=len_bytes()`).
    ///
    /// Convenience wrapper over [`apply`](Buffer::apply) for the single-edit
    /// case.
    pub fn insert(&mut self, at: usize, text: &str) -> Result<()> {
        self.apply(&[EditOp::Insert {
            at,
            text: text.to_owned(),
        }])?;
        Ok(())
    }

    /// Delete the byte range `start..end` (an empty range is a no-op).
    ///
    /// Convenience wrapper over [`apply`](Buffer::apply) for the single-edit
    /// case.
    pub fn delete(&mut self, start: usize, end: usize) -> Result<()> {
        self.apply(&[EditOp::Delete { range: start..end }])?;
        Ok(())
    }

    /// Validate one edit against the current text without mutating anything.
    fn validate_op(&self, op: &EditOp) -> Result<()> {
        let len = self.store.len_bytes();
        match op {
            EditOp::Insert { at, .. } => {
                if *at > len {
                    return Err(Error::OffsetOutOfBounds { offset: *at, len });
                }
                if !self.store.is_char_boundary(*at) {
                    return Err(Error::NotCharBoundary { offset: *at });
                }
            }
            EditOp::Delete { range } => {
                if range.start > range.end {
                    return Err(Error::InvalidRange {
                        start: range.start,
                        end: range.end,
                    });
                }
                if range.end > len {
                    return Err(Error::OffsetOutOfBounds {
                        offset: range.end,
                        len,
                    });
                }
                if !self.store.is_char_boundary(range.start) {
                    return Err(Error::NotCharBoundary {
                        offset: range.start,
                    });
                }
                if !self.store.is_char_boundary(range.end) {
                    return Err(Error::NotCharBoundary { offset: range.end });
                }
            }
        }
        Ok(())
    }

    // ── Text Retrieval ───────────────────────────────────────────────

    /// Return the entire buffer contents as a `String`.
    pub fn text(&self) -> String {
        self.store.slice(0..self.store.len_bytes())
    }

    /// Return the byte range `start..end` as a `String`.
    pub fn slice(&self, start: usize, end: usize) -> Result<String> {
        self.check_range(start, end)?;
        Ok(self.store.slice(start..end))
    }

    /// Whether `start..end` names text: the errors [`slice`](Buffer::slice)
    /// gives, without building the text.
    pub fn check_range(&self, start: usize, end: usize) -> Result<()> {
        if start > end {
            return Err(Error::InvalidRange { start, end });
        }
        let len = self.store.len_bytes();
        if end > len {
            return Err(Error::OffsetOutOfBounds { offset: end, len });
        }
        if !self.store.is_char_boundary(start) {
            return Err(Error::NotCharBoundary { offset: start });
        }
        if !self.store.is_char_boundary(end) {
            return Err(Error::NotCharBoundary { offset: end });
        }
        Ok(())
    }

    // ── Search (docs/search.org §3–4) ─────────────────────────────────

    /// Enumerate matches of `spec` in `range` (default: the whole buffer),
    /// capped at [`MATCH_CAP`](crate::search::MATCH_CAP).
    pub fn find_all(&self, spec: &SearchSpec, range: Option<ByteRange>) -> Result<Matches> {
        let query = SearchQuery::compile(spec)?;
        let range = self.validate_search_range(range)?;
        let (text, base) = self.search_context(&query, &range)?;
        let within = range.start - base..range.end - base;
        Ok(query.find_all_within(&text, base, within, MATCH_CAP))
    }

    /// The first match of `spec` at or after byte offset `from`. The whole
    /// buffer is the haystack, so boundary assertions (`\b`) see their
    /// context before `from`, unlike a search over a slice starting there.
    pub fn find(&self, spec: &SearchSpec, from: usize) -> Result<Option<ByteRange>> {
        let len = self.store.len_bytes();
        if from > len {
            return Err(Error::OffsetOutOfBounds { offset: from, len });
        }
        if !self.store.is_char_boundary(from) {
            return Err(Error::NotCharBoundary { offset: from });
        }
        let query = SearchQuery::compile(spec)?;
        Ok(query.find_first(&self.text(), 0, from))
    }

    /// Replace every match of `spec` in `range` (default: the whole buffer)
    /// with `replacement`, as **one** applied batch: one version bump, one
    /// mark remap and one undo record (DESIGN §15 invariant 3). Returns the
    /// replacement count. A match set over the cap is an error, so a clipped
    /// prefix is never silently replaced (docs/search.org §8.1).
    pub fn replace_all(
        &mut self,
        spec: &SearchSpec,
        replacement: &str,
        range: Option<ByteRange>,
    ) -> Result<usize> {
        let query = SearchQuery::compile(spec)?;
        let range = self.validate_search_range(range)?;
        let (text, base) = self.search_context(&query, &range)?;
        let within = range.start - base..range.end - base;
        let (ops, count) = query.replace_ops_within(&text, base, within, replacement, MATCH_CAP)?;
        let applied = self.apply(&ops)?;
        // Match ranges never overlap (find_iter semantics), so the
        // conservative drop rule is unreachable for a replace batch; a unit
        // test pins this for adjacent and empty matches.
        if !applied.dropped.is_empty() {
            log::error!(
                "replace_all dropped {} op(s) from a batch believed non-overlapping",
                applied.dropped.len()
            );
        }
        Ok(count)
    }

    /// The text `query` must see to search `range`, and its buffer offset.
    fn search_context(&self, query: &SearchQuery, range: &ByteRange) -> Result<(String, usize)> {
        let context = query.context(
            range,
            self.store.len_bytes(),
            |at| self.line_to_byte(self.byte_to_line(at)?),
            |at| {
                let next = self.byte_to_line(at)? + 1;
                if next < self.len_lines() {
                    self.line_to_byte(next)
                } else {
                    Ok(self.store.len_bytes())
                }
            },
        )?;
        let base = context.start;
        Ok((self.store.slice(context), base))
    }

    fn validate_search_range(&self, range: Option<ByteRange>) -> Result<ByteRange> {
        let len = self.store.len_bytes();
        let range = range.unwrap_or(0..len);
        if range.start > range.end {
            return Err(Error::InvalidRange {
                start: range.start,
                end: range.end,
            });
        }
        if range.end > len {
            return Err(Error::OffsetOutOfBounds {
                offset: range.end,
                len,
            });
        }
        if !self.store.is_char_boundary(range.start) {
            return Err(Error::NotCharBoundary {
                offset: range.start,
            });
        }
        if !self.store.is_char_boundary(range.end) {
            return Err(Error::NotCharBoundary { offset: range.end });
        }
        Ok(range)
    }

    /// Whether `byte` lies on a UTF-8 character boundary (or at the end).
    pub fn is_char_boundary(&self, byte: usize) -> bool {
        self.store.is_char_boundary(byte)
    }

    /// Whether the `text.len()` bytes ending at `offset` are exactly `text`.
    ///
    /// A predicate, not a fallible read: an offset past the end, a span that
    /// underflows the buffer start, and either end landing inside a
    /// multi-byte character all answer `false`. Callers probing speculative
    /// positions — testing what precedes each of a view's cursors — need
    /// "no" for a position that cannot match, not an error to catch per
    /// cursor.
    pub fn matches_before(&self, offset: usize, text: &str) -> bool {
        match offset.checked_sub(text.len()) {
            Some(start) => self.matches_span(start, offset, text),
            None => false,
        }
    }

    /// Whether the `text.len()` bytes starting at `offset` are exactly
    /// `text` — [`matches_before`](Buffer::matches_before) mirrored forward,
    /// under the same non-raising contract.
    pub fn matches_after(&self, offset: usize, text: &str) -> bool {
        match offset.checked_add(text.len()) {
            Some(end) => self.matches_span(offset, end, text),
            None => false,
        }
    }

    fn matches_span(&self, start: usize, end: usize, text: &str) -> bool {
        end <= self.store.len_bytes()
            && self.store.is_char_boundary(start)
            && self.store.is_char_boundary(end)
            && self.store.slice(start..end) == text
    }

    /// Return the character whose first byte is at `byte`.
    pub fn char_at(&self, byte: usize) -> Result<char> {
        let len = self.store.len_bytes();
        if byte >= len {
            return Err(Error::OffsetOutOfBounds { offset: byte, len });
        }
        if !self.store.is_char_boundary(byte) {
            return Err(Error::NotCharBoundary { offset: byte });
        }
        Ok(self.store.char_at(byte))
    }

    /// Return the contents of the given line (including its line ending, if any).
    ///
    /// Lines are 0-indexed.
    pub fn line(&self, line_idx: usize) -> Result<String> {
        let count = self.store.len_lines();
        if line_idx >= count {
            return Err(Error::LineIndexOutOfBounds {
                index: line_idx,
                count,
            });
        }
        Ok(self.store.line_text(line_idx))
    }

    // ── Measurements ─────────────────────────────────────────────────

    pub fn len_bytes(&self) -> usize {
        self.store.len_bytes()
    }

    pub fn len_lines(&self) -> usize {
        self.store.len_lines()
    }

    pub fn is_empty(&self) -> bool {
        self.store.len_bytes() == 0
    }

    /// Byte length of the line's content, excluding its line ending.
    ///
    /// This is the maximum valid column value for `line_col_to_byte`.
    pub fn line_content_len_bytes(&self, line_idx: usize) -> Result<usize> {
        let count = self.store.len_lines();
        if line_idx >= count {
            return Err(Error::LineIndexOutOfBounds {
                index: line_idx,
                count,
            });
        }
        Ok(self.store.line_content_len_bytes(line_idx))
    }

    // ── Position Conversion ──────────────────────────────────────────

    /// Return the 0-indexed line number for the given byte offset.
    ///
    /// Accepts `0..=len_bytes()` (the end-of-buffer position returns the last
    /// line).
    pub fn byte_to_line(&self, byte: usize) -> Result<usize> {
        let len = self.store.len_bytes();
        if byte > len {
            return Err(Error::OffsetOutOfBounds { offset: byte, len });
        }
        Ok(self.store.byte_to_line(byte))
    }

    /// Convert a byte offset to a (line, col) pair, both 0-indexed.
    ///
    /// The column is measured in bytes from the start of the line.
    pub fn byte_to_line_col(&self, byte: usize) -> Result<(usize, usize)> {
        let len = self.store.len_bytes();
        if byte > len {
            return Err(Error::OffsetOutOfBounds { offset: byte, len });
        }
        let line = self.store.byte_to_line(byte);
        let line_start = self.store.line_to_byte(line);
        Ok((line, byte - line_start))
    }

    /// Convert a (line, col) pair to a byte offset, both 0-indexed.
    ///
    /// The column is a byte column. Columns beyond the line's content length
    /// are rejected with `ColumnOutOfBounds`; a column that lands mid-codepoint
    /// is rejected with `NotCharBoundary`.
    pub fn line_col_to_byte(&self, line: usize, col: usize) -> Result<usize> {
        let line_count = self.store.len_lines();
        if line >= line_count {
            return Err(Error::LineIndexOutOfBounds {
                index: line,
                count: line_count,
            });
        }
        let line_start = self.store.line_to_byte(line);
        let content_len = self.store.line_content_len_bytes(line);
        if col > content_len {
            return Err(Error::ColumnOutOfBounds {
                line,
                col,
                line_len: content_len,
            });
        }
        let byte = line_start + col;
        if !self.store.is_char_boundary(byte) {
            return Err(Error::NotCharBoundary { offset: byte });
        }
        Ok(byte)
    }

    /// Convert a (line, col) pair to a byte offset, clamping instead of
    /// failing on out-of-range input.
    ///
    /// `line` clamps to the last line and `col` (a char-scalar column, unlike
    /// `line_col_to_byte`'s byte column) clamps to the line's content length
    /// (excluding its line ending). Always returns a valid char boundary.
    ///
    /// Unlike `line_col_to_byte`, this never fails: it exists for gestures
    /// like a mouse click, which name a position the user aimed at rather
    /// than one a caller computed and should be trusted. `line_col_to_byte`
    /// stays strict because an out-of-range position there is a programmer
    /// error that should be reported, not a UI event to accommodate.
    pub fn position_to_offset(&self, line: usize, col: usize) -> usize {
        let line_count = self.store.len_lines();
        let line = line.min(line_count.saturating_sub(1));
        let line_start = self.store.line_to_byte(line);
        let content_len = self.store.line_content_len_bytes(line);
        let text = self.store.line_text(line);
        let content = &text[..content_len];
        let consumed: usize = content
            .char_indices()
            .take(col)
            .last()
            .map_or(0, |(i, ch)| i + ch.len_utf8());
        line_start + consumed
    }

    /// Return the byte offset of the start of the given line.
    pub fn line_to_byte(&self, line_idx: usize) -> Result<usize> {
        let count = self.store.len_lines();
        if line_idx >= count {
            return Err(Error::LineIndexOutOfBounds {
                index: line_idx,
                count,
            });
        }
        Ok(self.store.line_to_byte(line_idx))
    }

    // ── Metadata ─────────────────────────────────────────────────────

    /// The current buffer version (incremented once per applied edit batch).
    pub fn version(&self) -> u64 {
        self.version
    }

    // ── Damage (DESIGN §6.3) ─────────────────────────────────────────

    /// Damaged lines accumulated since the last [`take_damage`](Buffer::take_damage).
    pub fn damage(&self) -> &Damage {
        &self.damage
    }

    /// Drain the accumulated damage, leaving the buffer clean.
    ///
    /// One renderer per buffer for now: taking the damage consumes it for
    /// everyone. Per-consumer damage cursors are a Phase 4 (multi-client)
    /// concern.
    pub fn take_damage(&mut self) -> Damage {
        std::mem::take(&mut self.damage)
    }

    /// Drain the syntax-edit log accumulated since the last drain
    /// (docs/treesitter.org §3). Like damage, records come from the single
    /// mutation path, so undo/redo feed the syntax layer like forward edits.
    pub fn take_syntax_edits(&mut self) -> SyntaxDrain {
        self.syntax_edits.take()
    }

    /// The contiguous text chunk containing byte offset `byte`, with the
    /// chunk's starting offset. Lets zero-copy consumers (the tree-sitter
    /// parse callback) stream the text without materializing it.
    pub fn chunk_at_byte(&self, byte: usize) -> (&str, usize) {
        self.store.chunk_at_byte(byte)
    }

    /// The live text store, for reads that serve a buffer and a retained
    /// [`snapshot_store`](Buffer::snapshot_store) alike.
    pub fn store(&self) -> &dyn TextStore {
        &*self.store
    }

    // ── Text units (docs/text-units.org) ─────────────────────────────

    /// The first boundary in `unit` strictly after `offset`, or `None` at the
    /// end. Total over any offset: inside a scalar it steps to the enclosing
    /// scalar's (or cluster's) end.
    pub fn next_boundary(&self, offset: usize, unit: TextUnit) -> Option<usize> {
        unit::next_boundary(&*self.store, offset, unit)
    }

    /// The last boundary in `unit` strictly before `offset`, or `None` at 0.
    pub fn prev_boundary(&self, offset: usize, unit: TextUnit) -> Option<usize> {
        unit::prev_boundary(&*self.store, offset, unit)
    }

    /// Whether `offset` is a boundary in `unit`; both ends are.
    pub fn is_boundary(&self, offset: usize, unit: TextUnit) -> bool {
        unit::is_boundary(&*self.store, offset, unit)
    }

    /// The nearest boundary in `unit` at or before `offset`. A motion that
    /// preserved a byte column lands there, so it never rests inside a
    /// cluster.
    pub fn snap_to_boundary(&self, offset: usize, unit: TextUnit) -> usize {
        unit::snap_to_boundary(&*self.store, offset, unit)
    }

    /// Where the byte columns `left` and `right` fall on each of the lines
    /// `first..=last`, floored to a boundary in `unit` and clamped to the
    /// line's content: the rows of a rectangle, in one call.
    pub fn row_spans(
        &self,
        lines: RangeInclusive<usize>,
        left: usize,
        right: usize,
        unit: TextUnit,
    ) -> Result<Vec<RowSpan>> {
        lines
            .map(|line| {
                let start = self.line_to_byte(line)?;
                let len = self.line_content_len_bytes(line)?;
                let at = |col: usize| self.snap_to_boundary(start + col.min(len), unit);
                Ok(RowSpan {
                    from: at(left),
                    to: at(right),
                    end: start + len,
                })
            })
            .collect()
    }

    /// The delimiter left unmatched on one side of `from`, counting nested
    /// `open`/`close` pairs: going [`Forward`](Direction::Forward) the first
    /// such `close` after `from`, [`Backward`](Direction::Backward) the first
    /// such `open` before it. A character at `from` itself is never counted.
    /// A delimiter counts only if it begins a cluster in `unit`.
    pub fn find_unmatched(
        &self,
        open: char,
        close: char,
        from: usize,
        direction: Direction,
        unit: TextUnit,
    ) -> Option<usize> {
        let (nests, wanted) = match direction {
            Direction::Forward => (open, close),
            Direction::Backward => (close, open),
        };
        let mut depth = 0usize;
        unit::find_char(&*self.store, from, direction, |at, c| {
            if (c != nests && c != wanted) || !self.is_boundary(at, unit) {
                return false;
            }
            if c == nests {
                depth += 1;
                return false;
            }
            if depth == 0 {
                return true;
            }
            depth -= 1;
            false
        })
    }

    /// A cheap snapshot of the store for a background consumer (background
    /// parsing, `docs/async-loop.org` AL1-6). Edits applied to this buffer
    /// after the snapshot is taken are invisible to it; pair with
    /// [`take_syntax_edits`](Buffer::take_syntax_edits) draining at snapshot
    /// time and replaying against it later to catch up.
    pub fn snapshot_store(&self) -> Box<dyn TextStore> {
        self.store.clone_box()
    }

    // ── Undo ─────────────────────────────────────────────────────────

    /// Finalize the edits recorded since the last commit as a single undo step,
    /// stamped with the pending group's cursor metadata.
    ///
    /// Returns `true` if a node was created (i.e. there were pending edits).
    /// The [`Editor`](crate::editor::Editor) decides when to call this — per
    /// command by default, less often when coalescing (DESIGN §7).
    pub fn commit_undo(&mut self) -> bool {
        self.undo.commit()
    }

    /// Merge one transaction's acting view and before/after cursor snapshots
    /// into the pending undo group (DESIGN §7). No-op when nothing is pending,
    /// since a transaction that edited nothing has no edits to restore cursors
    /// around.
    pub fn merge_pending_undo_cursors(
        &mut self,
        view: ViewId,
        before: CursorSnapshot,
        after: CursorSnapshot,
    ) {
        if self.undo.has_pending() {
            self.undo.merge_pending_cursors(UndoCursors {
                view,
                before,
                after,
            });
        }
    }

    /// Whether the undo tree has uncommitted pending edits.
    pub fn has_pending_undo(&self) -> bool {
        self.undo.has_pending()
    }

    /// The view that drove the pending undo group, if one was stamped.
    pub fn undo_pending_view(&self) -> Option<ViewId> {
        self.undo.pending_view()
    }

    /// When the pending undo group last received an edit, if anything is
    /// pending. Consulted lazily by the coalescing idle rule (DESIGN §7),
    /// since there are no timers.
    pub fn undo_pending_since(&self) -> Option<Instant> {
        if self.undo.has_pending() {
            self.undo_pending_at
        } else {
            None
        }
    }

    /// Undo the current edit group: apply its inverse to the text and report the
    /// changes plus the cursor state to restore, or `None` at the root.
    ///
    /// Restoring the acting view's cursors from [`UndoStep::cursors`] is the
    /// caller's responsibility (cursors belong to views).
    pub fn undo(&mut self) -> Option<UndoStep> {
        // Commit before reading: with a still-open coalesced group, the node
        // being undone is the one this commit creates.
        self.undo.commit();
        let cursors = self.undo.current_cursors().cloned();
        self.undo.cross(&mut self.provenance);
        let edits = self.undo.undo()?;
        self.replay_changes(&edits);
        Some(UndoStep { edits, cursors })
    }

    /// Redo the preferred branch: re-apply its changes and report them plus the
    /// cursor state to restore, or `None` if there is nothing to redo.
    pub fn redo(&mut self) -> Option<UndoStep> {
        // Commit before reading: committing pending edits creates a new leaf,
        // which changes (empties) the redo target.
        self.undo.commit();
        let cursors = self.undo.redo_target_cursors().cloned();
        let edits = self.undo.redo()?;
        self.undo.cross(&mut self.provenance);
        self.replay_changes(&edits);
        Some(UndoStep { edits, cursors })
    }

    /// Apply changes the undo tree recorded, which the scroll anchors may have
    /// a deletion to take back for.
    fn replay_changes(&mut self, changes: &[Edit]) {
        self.scroll_anchors.set_replaying(true);
        self.commit_changes_to_store(changes);
        self.scroll_anchors.set_replaying(false);
    }

    /// Whether an undo is possible (pending edits or a non-root position).
    pub fn can_undo(&self) -> bool {
        self.undo.can_undo()
    }

    /// Whether any edit was ever recorded: a committed node or a pending one.
    pub fn has_undo_history(&self) -> bool {
        !self.undo.is_empty()
    }

    /// Forget the undo history, so the text as it stands becomes the base
    /// state that undo cannot go past. A file loaded into a fresh buffer is
    /// where editing starts, not an edit to the empty buffer before it.
    pub fn clear_undo_history(&mut self) {
        self.undo = UndoTree::new();
        self.undo_pending_at = None;
    }

    /// Whether a redo is possible (the current node has children).
    pub fn can_redo(&self) -> bool {
        self.undo.can_redo()
    }

    // ── Marks ────────────────────────────────────────────────────────

    /// Create a mark at byte offset `offset` with the given gravity.
    ///
    /// The mark's offset is then maintained automatically across every applied
    /// edit batch (§4.3). The offset must be in bounds and on a character
    /// boundary.
    pub fn create_mark(&mut self, offset: usize, bias: Bias) -> Result<MarkId> {
        self.validate_offset(offset)?;
        Ok(self.marks.insert(offset, bias))
    }

    /// Create a mark at each offset, or none if one of them is not usable.
    ///
    /// Neighboring offsets are checked against the same piece of the text, so
    /// a sorted set costs far less than [`create_mark`](Buffer::create_mark)
    /// for each.
    pub fn create_marks(
        &mut self,
        marks: impl Iterator<Item = (usize, Bias)> + Clone,
    ) -> Result<Vec<MarkId>> {
        let (mut chunk, mut start) = ("", 0);
        let mut count = 0;
        for (offset, _) in marks.clone() {
            if offset > self.store.len_bytes() {
                self.validate_offset(offset)?;
            }
            if !(start..=start + chunk.len()).contains(&offset) {
                (chunk, start) = self.store.chunk_at_byte(offset);
            }
            if !chunk.is_char_boundary(offset - start) {
                return Err(Error::NotCharBoundary { offset });
            }
            count += 1;
        }
        self.marks.reserve(count);
        let mut created = Vec::with_capacity(count);
        created.extend(marks.map(|(offset, bias)| self.marks.insert(offset, bias)));
        Ok(created)
    }

    /// Resolve a mark to its current byte offset, or `None` if it was removed.
    pub fn mark_offset(&self, id: MarkId) -> Option<usize> {
        self.marks.offset(id)
    }

    /// The gravity of a mark, or `None` if it was removed.
    pub fn mark_bias(&self, id: MarkId) -> Option<Bias> {
        self.marks.bias(id)
    }

    /// Move a mark to a new offset (validated as for [`create_mark`](Buffer::create_mark)).
    ///
    /// Returns `Ok(false)` if the mark was already removed.
    pub fn set_mark(&mut self, id: MarkId, offset: usize) -> Result<bool> {
        self.validate_offset(offset)?;
        Ok(self.marks.set_offset(id, offset))
    }

    /// Remove a mark, returning its last offset.
    pub fn remove_mark(&mut self, id: MarkId) -> Option<usize> {
        self.marks.remove(id)
    }

    /// Number of live marks in this buffer.
    pub fn mark_count(&self) -> usize {
        self.marks.len()
    }

    // ── Scroll anchors ───────────────────────────────────────────────

    /// Create an anchor for a top line of `view`, at the start of the text.
    /// Like a mark it is freed explicitly: the view's own by the view
    /// ([`View::release`](crate::view::View::release)), any other by whoever
    /// created it.
    pub fn create_scroll_anchor(&mut self, view: ViewId) -> AnchorId {
        self.scroll_anchors.insert(view, 0)
    }

    /// The anchored offset, or `None` if the anchor was removed.
    pub fn scroll_anchor(&self, id: AnchorId) -> Option<usize> {
        self.scroll_anchors.offset(id)
    }

    /// Move an anchor to `offset`, clamped into the text.
    pub fn set_scroll_anchor(&mut self, id: AnchorId, offset: usize) {
        let offset = self.snap_to_boundary(offset, TextUnit::Char);
        self.scroll_anchors.set_offset(id, offset);
    }

    pub fn remove_scroll_anchor(&mut self, id: AnchorId) {
        self.scroll_anchors.remove(id);
    }

    /// Number of live scroll anchors.
    pub fn scroll_anchor_count(&self) -> usize {
        self.scroll_anchors.len()
    }

    /// Name the view whose edits follow; `None` once they are done. A line
    /// opened at the top of a window of the acting view shows there, where in
    /// any other window it goes above the top line.
    pub(crate) fn set_acting_view(&mut self, view: Option<ViewId>) {
        self.scroll_anchors.set_acting(view);
    }

    // ── Line anchors ─────────────────────────────────────────────────

    /// Anchor each of `lines`, or none if one of them does not exist.
    ///
    /// An anchor dies with its line, at which point its id finds nothing.
    /// Until then it is freed explicitly, like a mark.
    pub fn create_line_anchors(&mut self, lines: &[usize]) -> Result<Vec<LineAnchorId>> {
        let offsets = lines
            .iter()
            .map(|&line| self.line_to_byte(line))
            .collect::<Result<Vec<usize>>>()?;
        Ok(self.line_anchors.insert(&offsets))
    }

    /// The offset the anchored line starts at, or `None` once it is gone.
    pub fn line_anchor(&self, id: LineAnchorId) -> Option<usize> {
        self.line_anchors.offset(id)
    }

    /// The anchors whose lines start at `offsets`, in text order, each with
    /// its own offset.
    pub fn line_anchors_within(
        &self,
        offsets: RangeInclusive<usize>,
    ) -> impl Iterator<Item = (usize, LineAnchorId)> {
        self.line_anchors.within(offsets)
    }

    /// Free `ids`; those whose line is gone already are passed over.
    pub fn remove_line_anchors(&mut self, ids: impl IntoIterator<Item = LineAnchorId>) {
        self.line_anchors.remove(ids);
    }

    /// Number of live line anchors in this buffer.
    pub fn line_anchor_count(&self) -> usize {
        self.line_anchors.len()
    }

    /// Validate that `offset` is a usable mark/position: in bounds and on a
    /// character boundary.
    fn validate_offset(&self, offset: usize) -> Result<()> {
        let len = self.store.len_bytes();
        if offset > len {
            return Err(Error::OffsetOutOfBounds { offset, len });
        }
        if !self.store.is_char_boundary(offset) {
            return Err(Error::NotCharBoundary { offset });
        }
        Ok(())
    }

    pub fn file_path(&self) -> Option<&Utf8Path> {
        self.file_path.as_deref()
    }

    /// Bind the buffer to `path`. The disk identity describes the file the
    /// buffer was read from, so binding to a *different* path drops it: the
    /// next save expects nothing there. This is the save-as rule (F1-1).
    pub fn set_file_path(&mut self, path: Option<Utf8PathBuf>) {
        if self.file_path != path {
            self.disk_identity = None;
            self.disk_state = DiskState::InSync;
        }
        self.file_path = path;
    }

    /// The name given to the buffer, for one whose content is not simply a
    /// file (docs/display.org DV-19). It is only ever shown: it may hold any
    /// text, and two buffers may share one.
    pub fn display_name(&self) -> Option<&str> {
        self.display_name.as_deref()
    }

    /// Name the buffer. An empty name is none.
    pub fn set_display_name(&mut self, name: Option<String>) {
        self.display_name = name.filter(|name| !name.is_empty());
    }

    /// Whether every character is to be drawn at the cell the widths before
    /// it add up to (docs/display.org DV-9), as whatever filled the buffer
    /// laid it out.
    pub fn cell_grid(&self) -> bool {
        self.cell_grid
    }

    pub fn set_cell_grid(&mut self, on: bool) {
        self.cell_grid = on;
    }

    pub fn is_modified(&self) -> bool {
        self.modified
    }

    pub fn set_modified(&mut self, modified: bool) {
        self.modified = modified;
    }

    pub fn encoding(&self) -> Encoding {
        self.provenance.encoding
    }

    /// Override the buffer's encoding (e.g. user picks "save as UTF-8").
    pub fn set_encoding(&mut self, encoding: Encoding) {
        self.provenance.encoding = encoding;
    }

    /// Whether the buffer was loaded with lossy decoding.
    ///
    /// Save will refuse while this is true. Call
    /// [`acknowledge_lossy_load`](Self::acknowledge_lossy_load) once the
    /// user has accepted that saving will not preserve the original bytes.
    pub fn is_lossy_load(&self) -> bool {
        self.provenance.lossy
    }

    /// Record that the text just applied was read from bytes in `encoding`,
    /// cleanly or not. Belongs in the same transaction as the edits that
    /// install the text: undoing them brings back the earlier text's encoding
    /// and lossy flag, and redoing them these.
    pub fn record_load(&mut self, encoding: Encoding, lossy: bool) {
        let loaded = Provenance { encoding, lossy };
        // Two lossy texts are told apart even though their flags are equal:
        // acknowledging one says nothing about the other.
        if self.undo.has_pending() || loaded != self.provenance {
            self.undo.record_load(self.provenance);
        }
        self.provenance = loaded;
    }

    /// Set the `lossy_load` flag of the text as it stands.
    pub fn set_lossy_load(&mut self, lossy: bool) {
        self.provenance.lossy = lossy;
    }

    /// Clear the `lossy_load` flag, allowing save to proceed. This covers the
    /// text the load installed and its edits, not a text that an undo or a
    /// redo reaches past a load.
    pub fn acknowledge_lossy_load(&mut self) {
        self.provenance.lossy = false;
    }

    /// The identity of the file the buffer expects at
    /// [`file_path`](Self::file_path): `None` when none is expected (a new
    /// file, a scratch buffer).
    pub fn disk_identity(&self) -> Option<FileIdentity> {
        self.disk_identity
    }

    /// Record what the load read or the save wrote (F1-1). The buffer takes
    /// the new identity as what is on disk, so any recorded drift is cleared.
    pub fn set_disk_identity(&mut self, identity: Option<FileIdentity>) {
        self.disk_identity = identity;
        self.disk_state = DiskState::InSync;
    }

    /// How the file on disk compares with [`disk_identity`](Self::disk_identity)
    /// (WS-16).
    pub fn disk_state(&self) -> DiskState {
        self.disk_state
    }

    /// Record what the watcher found on disk (WS-16).
    pub fn set_disk_state(&mut self, state: DiskState) {
        self.disk_state = state;
    }

    /// Construct a freshly loaded buffer.
    ///
    /// Used by `io::load_buffer`; not intended for general callers. Sets
    /// `modified = false` because newly loaded content matches disk.
    pub fn from_loaded(
        text: &str,
        file_path: Option<Utf8PathBuf>,
        encoding: Encoding,
        lossy_load: bool,
    ) -> Self {
        Self {
            store: Box::new(RopeyStore::from_text(text)),
            version: 0,
            marks: MarkStore::new(),
            scroll_anchors: ScrollAnchors::default(),
            line_anchors: LineAnchors::default(),
            undo: UndoTree::new(),
            undo_pending_at: None,
            damage: Damage::default(),
            syntax_edits: SyntaxLog::default(),
            file_path,
            display_name: None,
            cell_grid: false,
            modified: false,
            provenance: Provenance {
                encoding,
                lossy: lossy_load,
            },
            disk_identity: None,
            disk_state: DiskState::InSync,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    // ── Construction ─────────────────────────────────────────────────

    #[test]
    fn new_buffer_is_empty() {
        let buf = Buffer::new();
        assert!(buf.is_empty());
        assert_eq!(buf.len_bytes(), 0);
        assert_eq!(buf.len_lines(), 1);
        assert!(!buf.is_modified());
        assert_eq!(buf.version(), 0);
    }

    #[test]
    fn from_str_preserves_content() {
        let buf = Buffer::from("hello\nworld");
        assert_eq!(buf.text(), "hello\nworld");
        assert_eq!(buf.len_bytes(), 11);
        assert_eq!(buf.len_lines(), 2);
        assert!(!buf.is_modified());
    }

    // ── Insert ───────────────────────────────────────────────────────

    #[test]
    fn insert_at_beginning() {
        let mut buf = Buffer::from("world");
        buf.insert(0, "hello ").ok();
        assert_eq!(buf.text(), "hello world");
        assert!(buf.is_modified());
    }

    #[test]
    fn insert_at_end() {
        let mut buf = Buffer::from("hello");
        buf.insert(5, " world").ok();
        assert_eq!(buf.text(), "hello world");
    }

    #[test]
    fn insert_in_middle() {
        let mut buf = Buffer::from("hllo");
        buf.insert(1, "e").ok();
        assert_eq!(buf.text(), "hello");
    }

    #[test]
    fn insert_out_of_bounds() {
        let mut buf = Buffer::from("hi");
        let err = buf.insert(10, "x").unwrap_err();
        assert!(matches!(
            err,
            Error::OffsetOutOfBounds { offset: 10, len: 2 }
        ));
    }

    #[test]
    fn insert_into_empty_buffer() {
        let mut buf = Buffer::new();
        buf.insert(0, "hello").ok();
        assert_eq!(buf.text(), "hello");
    }

    #[test]
    fn insert_off_char_boundary_errors() {
        // "café" bytes: c0 a1 f2 é(3..5). Offset 4 is mid-'é'.
        let mut buf = Buffer::from("café");
        let err = buf.insert(4, "x").unwrap_err();
        assert!(matches!(err, Error::NotCharBoundary { offset: 4 }));
        assert_eq!(buf.text(), "café");
    }

    // ── Delete ───────────────────────────────────────────────────────

    #[test]
    fn delete_range() {
        let mut buf = Buffer::from("hello world");
        buf.delete(5, 11).ok();
        assert_eq!(buf.text(), "hello");
        assert!(buf.is_modified());
    }

    #[test]
    fn delete_empty_range_is_noop() {
        let mut buf = Buffer::from("hello");
        buf.delete(2, 2).ok();
        assert_eq!(buf.text(), "hello");
        assert!(!buf.is_modified());
        assert_eq!(buf.version(), 0);
    }

    #[test]
    fn delete_invalid_range() {
        let mut buf = Buffer::from("hello");
        let err = buf.delete(3, 1).unwrap_err();
        assert!(matches!(err, Error::InvalidRange { start: 3, end: 1 }));
    }

    #[test]
    fn delete_out_of_bounds() {
        let mut buf = Buffer::from("hi");
        let err = buf.delete(0, 10).unwrap_err();
        assert!(matches!(
            err,
            Error::OffsetOutOfBounds { offset: 10, len: 2 }
        ));
    }

    // ── Damage (DESIGN §6.3) ─────────────────────────────────────────

    #[test]
    fn non_structural_edit_damages_only_its_line() {
        let mut buf = Buffer::from("one\ntwo\nthree");
        buf.insert(4, "X").unwrap(); // start of "two"
        let damage = buf.take_damage();
        assert!(damage.contains(1));
        assert!(!damage.contains(0));
        assert!(!damage.contains(2));
        assert!(buf.damage().is_empty()); // drained
    }

    #[test]
    fn structural_edit_damages_from_its_line_to_the_end() {
        let mut buf = Buffer::from("one\ntwo\nthree");
        buf.insert(4, "new\n").unwrap(); // adds a line before "two"
        let damage = buf.take_damage();
        assert!(!damage.contains(0));
        assert!(damage.contains(1));
        assert!(damage.contains(2));
        assert!(damage.contains(99)); // open tail
    }

    #[test]
    fn delete_spanning_a_newline_damages_the_tail() {
        let mut buf = Buffer::from("one\ntwo\nthree");
        buf.delete(2, 6).unwrap(); // "e\ntw" — joins lines 0 and 1
        let damage = buf.take_damage();
        assert!(damage.contains(0));
        assert!(damage.contains(5));
    }

    #[test]
    fn multi_cursor_batch_damages_each_touched_line() {
        let mut buf = Buffer::from("one\ntwo\nthree");
        buf.apply(&[
            EditOp::Insert {
                at: 0,
                text: "X".into(),
            }, // line 0
            EditOp::Insert {
                at: 8,
                text: "Y".into(),
            }, // line 2
        ])
        .unwrap();
        let damage = buf.take_damage();
        assert!(damage.contains(0));
        assert!(damage.contains(2));
        assert!(!damage.contains(1));
    }

    #[test]
    fn undo_and_redo_damage_like_forward_edits() {
        let mut buf = Buffer::from("one\ntwo");
        buf.insert(4, "X").unwrap();
        buf.commit_undo();
        buf.take_damage();

        buf.undo().unwrap();
        let damage = buf.take_damage();
        assert!(damage.contains(1));
        assert!(!damage.contains(0));

        buf.redo().unwrap();
        let damage = buf.take_damage();
        assert!(damage.contains(1));
    }

    // ── Search & replace (docs/search.org §3–4, §8.1) ─────────────────

    fn literal(pattern: &str) -> SearchSpec {
        SearchSpec {
            pattern: pattern.to_owned(),
            ..SearchSpec::default()
        }
    }

    #[test]
    fn find_all_reports_buffer_coordinates_within_a_range() {
        let buf = Buffer::from("cat dog cat dog cat");
        let m = buf.find_all(&literal("cat"), Some(4..16)).unwrap();
        assert_eq!(m.ranges, vec![8..11]);
        assert!(!m.clipped);
    }

    #[test]
    fn find_returns_the_first_match_at_or_after_from() {
        let buf = Buffer::from("cat dog cat");
        assert_eq!(buf.find(&literal("cat"), 0).unwrap(), Some(0..3));
        assert_eq!(buf.find(&literal("cat"), 1).unwrap(), Some(8..11));
        assert_eq!(buf.find(&literal("fox"), 0).unwrap(), None);
    }

    #[test]
    fn search_range_is_validated_like_slice() {
        let buf = Buffer::from("café");
        assert!(matches!(
            buf.find_all(&literal("x"), Some(0..99)),
            Err(Error::OffsetOutOfBounds { .. })
        ));
        // Offset 4 splits the two-byte 'é'.
        assert!(matches!(
            buf.find_all(&literal("x"), Some(0..4)),
            Err(Error::NotCharBoundary { .. })
        ));
    }

    #[test]
    fn invalid_pattern_surfaces_from_the_buffer_api() {
        let buf = Buffer::from("text");
        let spec = SearchSpec {
            pattern: "(".into(),
            regex: true,
            ..SearchSpec::default()
        };
        assert!(matches!(
            buf.find_all(&spec, None),
            Err(Error::InvalidPattern { .. })
        ));
    }

    #[test]
    fn replace_all_is_one_version_bump_and_one_undo_step() {
        let mut buf = Buffer::from("cat dog cat dog cat");
        let v0 = buf.version();
        let count = buf.replace_all(&literal("cat"), "bird", None).unwrap();
        assert_eq!(count, 3);
        assert_eq!(buf.text(), "bird dog bird dog bird");
        assert_eq!(buf.version(), v0 + 1);

        buf.commit_undo();
        buf.undo().unwrap();
        assert_eq!(buf.text(), "cat dog cat dog cat");
    }

    #[test]
    fn replace_all_expands_captures_in_regex_mode() {
        let mut buf = Buffer::from("a@b c@d");
        let spec = SearchSpec {
            pattern: r"(\w)@(\w)".into(),
            regex: true,
            ..SearchSpec::default()
        };
        buf.replace_all(&spec, "$2@$1", None).unwrap();
        assert_eq!(buf.text(), "b@a d@c");
    }

    #[test]
    fn replace_all_remaps_marks_across_the_batch() {
        let mut buf = Buffer::from("cat dog");
        let mark = buf.create_mark(4, Bias::Before).unwrap();
        buf.replace_all(&literal("cat"), "canary", None).unwrap();
        assert_eq!(buf.mark_offset(mark), Some(7));
    }

    #[test]
    fn replace_batches_never_hit_the_overlap_drop_rule() {
        // Empty and adjacent matches are the cases most likely to hit the
        // conservative drop rule. The way find_iter advances keeps the batch
        // non-overlapping.
        let mut buf = Buffer::from("baab");
        let spec = SearchSpec {
            pattern: "a*".into(),
            regex: true,
            ..SearchSpec::default()
        };
        let query = SearchQuery::compile(&spec).unwrap();
        let (ops, _) = query.replace_ops(&buf.text(), 0, "X", MATCH_CAP).unwrap();
        let applied = buf.apply(&ops).unwrap();
        assert!(applied.dropped.is_empty());
        assert_eq!(buf.text(), "XbXbX");
    }

    #[test]
    fn replace_all_scoped_to_a_range_leaves_the_rest_alone() {
        let mut buf = Buffer::from("cat cat cat");
        let count = buf.replace_all(&literal("cat"), "dog", Some(4..7)).unwrap();
        assert_eq!(count, 1);
        assert_eq!(buf.text(), "cat dog cat");
    }

    // ── Syntax-edit log (docs/treesitter.org §3) ──────────────────────

    fn drained_edits(buf: &mut Buffer) -> Vec<SyntaxEdit> {
        match buf.take_syntax_edits() {
            SyntaxDrain::Edits(edits) => edits,
            SyntaxDrain::Overflowed => Vec::new(),
        }
    }

    #[test]
    fn syntax_edit_records_points_across_lines_and_multibyte_text() {
        let mut buf = Buffer::from("αβ\nγδ");
        buf.take_syntax_edits();

        // Insert on line 1: start column is a byte column (γ is 2 bytes).
        buf.insert(7, "x\ny").unwrap(); // after γ on line 1
        let edits = drained_edits(&mut buf);
        assert_eq!(edits.len(), 1);
        let e = &edits[0];
        assert_eq!((e.start_byte, e.old_end_byte, e.new_end_byte), (7, 7, 10));
        assert_eq!(e.start_point, EditPoint { row: 1, col: 2 });
        assert_eq!(e.old_end_point, e.start_point);
        assert_eq!(e.new_end_point, EditPoint { row: 2, col: 1 });

        // Delete spanning the inserted newline: end point re-derived from the
        // removed text itself.
        buf.delete(7, 10).unwrap();
        let edits = drained_edits(&mut buf);
        let e = &edits[0];
        assert_eq!((e.start_byte, e.old_end_byte, e.new_end_byte), (7, 10, 7));
        assert_eq!(e.old_end_point, EditPoint { row: 2, col: 1 });
        assert_eq!(e.new_end_point, EditPoint { row: 1, col: 2 });
    }

    #[test]
    fn syntax_edits_flow_from_undo_and_redo_replay() {
        let mut buf = Buffer::from("one");
        buf.insert(3, "!").unwrap();
        buf.commit_undo();
        buf.take_syntax_edits();

        buf.undo().unwrap();
        let edits = drained_edits(&mut buf);
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].old_end_byte, 4); // the undo deletes "!"
        assert_eq!(edits[0].new_end_byte, 3);

        buf.redo().unwrap();
        let edits = drained_edits(&mut buf);
        assert_eq!(edits[0].new_end_byte, 4); // the redo re-inserts it
    }

    #[test]
    fn syntax_log_overflow_reports_wholesale() {
        let mut buf = Buffer::from("");
        for _ in 0..600 {
            buf.insert(0, "a").unwrap();
        }
        assert_eq!(buf.take_syntax_edits(), SyntaxDrain::Overflowed);
        // The drain resets the log: the next edit records incrementally again.
        buf.insert(0, "b").unwrap();
        assert!(matches!(
            buf.take_syntax_edits(),
            SyntaxDrain::Edits(edits) if edits.len() == 1
        ));
    }

    // ── Batch apply / versioning ─────────────────────────────────────

    #[test]
    fn version_increments_once_per_applied_batch() {
        let mut buf = Buffer::from("hello");
        assert_eq!(buf.version(), 0);
        buf.insert(0, "X").ok();
        assert_eq!(buf.version(), 1);
        buf.insert(0, "Y").ok();
        assert_eq!(buf.version(), 2);
    }

    #[test]
    fn empty_batch_does_not_bump_version() {
        let mut buf = Buffer::from("hello");
        let applied = buf.apply(&[]).unwrap();
        assert_eq!(applied.version, 0);
        assert_eq!(buf.version(), 0);
        assert!(!buf.is_modified());
    }

    #[test]
    fn apply_multiple_edits_reverse_positional() {
        let mut buf = Buffer::from("hello");
        let applied = buf
            .apply(&[
                EditOp::Insert {
                    at: 0,
                    text: "A".into(),
                },
                EditOp::Insert {
                    at: 5,
                    text: "Z".into(),
                },
            ])
            .unwrap();
        assert_eq!(buf.text(), "AhelloZ");
        assert_eq!(applied.version, 1);
        // Applied highest-offset-first, so the offset-0 insert was not shifted.
        assert_eq!(
            applied.changes,
            vec![
                Edit::Insert {
                    pos: 5,
                    text: "Z".into()
                },
                Edit::Insert {
                    pos: 0,
                    text: "A".into()
                },
            ]
        );
        assert!(applied.dropped.is_empty());
    }

    #[test]
    fn apply_drops_overlapping_edit() {
        let mut buf = Buffer::from("hello world");
        let applied = buf
            .apply(&[
                EditOp::Delete { range: 0..5 },
                EditOp::Delete { range: 3..8 },
            ])
            .unwrap();
        // 3..8 applied first ("lo wo" removed); 0..5 overlaps it and is dropped.
        assert_eq!(buf.text(), "helrld");
        assert_eq!(
            applied.changes,
            vec![Edit::Delete {
                pos: 3,
                text: "lo wo".into()
            }]
        );
        assert_eq!(applied.dropped, vec![EditOp::Delete { range: 0..5 }]);
    }

    #[test]
    fn apply_validates_whole_batch_before_mutating() {
        let mut buf = Buffer::from("hello");
        // Second edit is out of bounds; nothing should be applied.
        let err = buf
            .apply(&[
                EditOp::Insert {
                    at: 0,
                    text: "X".into(),
                },
                EditOp::Delete { range: 0..99 },
            ])
            .unwrap_err();
        assert!(matches!(err, Error::OffsetOutOfBounds { .. }));
        assert_eq!(buf.text(), "hello");
        assert_eq!(buf.version(), 0);
    }

    // ── Text Retrieval ───────────────────────────────────────────────

    #[test]
    fn slice_returns_substring() {
        let buf = Buffer::from("hello world");
        assert_eq!(buf.slice(0, 5).ok(), Some("hello".into()));
        assert_eq!(buf.slice(6, 11).ok(), Some("world".into()));
    }

    #[test]
    fn slice_empty_range() {
        let buf = Buffer::from("hello");
        assert_eq!(buf.slice(2, 2).ok(), Some(String::new()));
    }

    #[test]
    fn char_at_returns_correct_char() {
        // "héllo" bytes: h0 é(1..3) l3 l4 o5
        let buf = Buffer::from("héllo");
        assert_eq!(buf.char_at(0).ok(), Some('h'));
        assert_eq!(buf.char_at(1).ok(), Some('é'));
        assert_eq!(buf.char_at(3).ok(), Some('l'));
    }

    #[test]
    fn char_at_off_boundary_errors() {
        let buf = Buffer::from("héllo");
        // Byte 2 is the second byte of 'é'.
        assert!(matches!(
            buf.char_at(2).unwrap_err(),
            Error::NotCharBoundary { offset: 2 }
        ));
    }

    #[test]
    fn char_at_out_of_bounds() {
        let buf = Buffer::from("hi");
        assert!(buf.char_at(2).is_err());
    }

    #[test]
    fn is_char_boundary_covers_the_ends_and_the_interior_of_a_scalar() {
        // "héllo" bytes: h0 é(1..3) l3 l4 o5
        let buf = Buffer::from("héllo");
        assert!(buf.is_char_boundary(0));
        assert!(buf.is_char_boundary(1));
        assert!(!buf.is_char_boundary(2));
        assert!(buf.is_char_boundary(3));
        assert!(buf.is_char_boundary(buf.len_bytes()));
        assert!(!buf.is_char_boundary(buf.len_bytes() + 1));
    }

    #[test]
    fn matches_before_and_after_answer_false_instead_of_failing() {
        // "a é" bytes: a0 ' '1 é(2..4) — offset 3 splits 'é'.
        let buf = Buffer::from("a é");
        assert!(buf.matches_before(1, "a"));
        assert!(buf.matches_after(0, "a "));
        assert!(buf.matches_after(2, "é"));
        assert!(buf.matches_before(4, "é"));
        // Mismatch, underflow, past the end, and mid-scalar on either end
        // are all just "no".
        assert!(!buf.matches_before(1, "z"));
        assert!(!buf.matches_before(0, "a"));
        assert!(!buf.matches_after(4, "x"));
        assert!(!buf.matches_before(3, "?"));
        assert!(!buf.matches_after(3, "?"));
        // The span the completion accept's B5 case probes: one byte back
        // from the buffer end lands inside 'é'.
        assert!(!buf.matches_before(buf.len_bytes(), "a"));
    }

    #[test]
    fn line_returns_content_with_ending() {
        let buf = Buffer::from("hello\nworld\n");
        assert_eq!(buf.line(0).ok(), Some("hello\n".into()));
        assert_eq!(buf.line(1).ok(), Some("world\n".into()));
        // ropey reports a trailing empty line after the final \n
        assert_eq!(buf.line(2).ok(), Some(String::new()));
    }

    #[test]
    fn line_out_of_bounds() {
        let buf = Buffer::from("hello");
        assert!(buf.line(1).is_err());
    }

    // ── Line Content Length ──────────────────────────────────────────

    #[test]
    fn line_content_len_strips_lf() {
        let buf = Buffer::from("hello\nworld\n");
        assert_eq!(buf.line_content_len_bytes(0).ok(), Some(5));
        assert_eq!(buf.line_content_len_bytes(1).ok(), Some(5));
        assert_eq!(buf.line_content_len_bytes(2).ok(), Some(0));
    }

    #[test]
    fn line_content_len_strips_crlf() {
        let buf = Buffer::from("hello\r\nworld\r\n");
        assert_eq!(buf.line_content_len_bytes(0).ok(), Some(5));
        assert_eq!(buf.line_content_len_bytes(1).ok(), Some(5));
    }

    #[test]
    fn line_content_len_no_ending() {
        let buf = Buffer::from("hello");
        assert_eq!(buf.line_content_len_bytes(0).ok(), Some(5));
    }

    // ── Position Conversion ──────────────────────────────────────────

    #[test]
    fn byte_to_line_basic() {
        let buf = Buffer::from("hello\nworld\nfoo");
        assert_eq!(buf.byte_to_line(0).ok(), Some(0)); // 'h'
        assert_eq!(buf.byte_to_line(5).ok(), Some(0)); // '\n'
        assert_eq!(buf.byte_to_line(6).ok(), Some(1)); // 'w'
        assert_eq!(buf.byte_to_line(12).ok(), Some(2)); // 'f'
    }

    #[test]
    fn byte_to_line_at_end_of_buffer() {
        let buf = Buffer::from("hello\n");
        // byte offset 6 == len_bytes(), should be the trailing empty line
        assert_eq!(buf.byte_to_line(6).ok(), Some(1));
    }

    #[test]
    fn byte_to_line_col_basic() {
        let buf = Buffer::from("hello\nworld");
        assert_eq!(buf.byte_to_line_col(0).ok(), Some((0, 0)));
        assert_eq!(buf.byte_to_line_col(4).ok(), Some((0, 4)));
        assert_eq!(buf.byte_to_line_col(6).ok(), Some((1, 0)));
        assert_eq!(buf.byte_to_line_col(10).ok(), Some((1, 4)));
    }

    #[test]
    fn byte_to_line_col_at_end_of_buffer() {
        let buf = Buffer::from("hello\nworld");
        // len_bytes() = 11, should be (1, 5) — end of "world"
        assert_eq!(buf.byte_to_line_col(11).ok(), Some((1, 5)));
    }

    #[test]
    fn line_col_to_byte_basic() {
        let buf = Buffer::from("hello\nworld");
        assert_eq!(buf.line_col_to_byte(0, 0).ok(), Some(0));
        assert_eq!(buf.line_col_to_byte(0, 5).ok(), Some(5)); // end of "hello"
        assert_eq!(buf.line_col_to_byte(1, 0).ok(), Some(6));
        assert_eq!(buf.line_col_to_byte(1, 5).ok(), Some(11)); // end of "world"
    }

    #[test]
    fn line_col_to_byte_column_out_of_bounds() {
        let buf = Buffer::from("hello\nworld");
        // line 0 has content_len=5, col=6 is out of bounds
        let err = buf.line_col_to_byte(0, 6).unwrap_err();
        assert!(matches!(
            err,
            Error::ColumnOutOfBounds {
                line: 0,
                col: 6,
                line_len: 5
            }
        ));
    }

    #[test]
    fn line_col_to_byte_line_out_of_bounds() {
        let buf = Buffer::from("hello");
        assert!(buf.line_col_to_byte(1, 0).is_err());
    }

    #[test]
    fn line_col_round_trip() {
        let buf = Buffer::from("hello\nworld\nfoo bar\n");
        for offset in 0..buf.len_bytes() {
            let (line, col) = buf.byte_to_line_col(offset).ok().unwrap();
            let round_tripped = buf.line_col_to_byte(line, col).ok().unwrap();
            assert_eq!(
                offset, round_tripped,
                "round trip failed at offset {offset}"
            );
        }
    }

    #[test]
    fn line_col_round_trip_at_end() {
        let buf = Buffer::from("hello");
        let (line, col) = buf.byte_to_line_col(5).ok().unwrap(); // end of buffer
        assert_eq!(buf.line_col_to_byte(line, col).ok(), Some(5));
    }

    #[test]
    fn position_to_offset_basic() {
        let buf = Buffer::from("hello\nworld");
        assert_eq!(buf.position_to_offset(0, 0), 0);
        assert_eq!(buf.position_to_offset(0, 5), 5); // end of "hello"
        assert_eq!(buf.position_to_offset(1, 0), 6);
        assert_eq!(buf.position_to_offset(1, 5), 11); // end of "world"
    }

    #[test]
    fn position_to_offset_clamps_line_past_eof() {
        let buf = Buffer::from("hello\nworld");
        // Line 100 doesn't exist; clamp to the last line (1, "world").
        assert_eq!(buf.position_to_offset(100, 0), 6);
        assert_eq!(buf.position_to_offset(100, 0), buf.position_to_offset(1, 0));
    }

    #[test]
    fn position_to_offset_clamps_col_past_line_end() {
        let buf = Buffer::from("hello\nworld");
        // Col 100 on line 0 clamps to end-of-content (before the newline),
        // not into the next line.
        assert_eq!(buf.position_to_offset(0, 100), 5);
    }

    #[test]
    fn position_to_offset_multibyte_lands_on_char_boundary() {
        let buf = Buffer::from("h\u{e9}llo\n\u{65e5}\u{672c}\u{8a9e}");
        // "héllo": h, é, l, l, o — col 2 is after 'é', a 2-byte codepoint.
        assert_eq!(buf.position_to_offset(0, 2), 3);
        // "日本語": each char is 3 bytes — col 2 is after the first two.
        assert_eq!(
            buf.position_to_offset(1, 2),
            buf.line_to_byte(1).unwrap() + 6
        );
        // Every returned offset is a valid char boundary.
        assert!(buf.char_at(buf.position_to_offset(0, 2)).is_ok());
        assert!(buf.char_at(buf.position_to_offset(1, 2)).is_ok());
    }

    #[test]
    fn position_to_offset_empty_buffer() {
        let buf = Buffer::new();
        assert_eq!(buf.position_to_offset(0, 0), 0);
        assert_eq!(buf.position_to_offset(5, 5), 0);
    }

    // ── Position Conversion: edge cases ──────────────────────────────

    #[test]
    fn empty_buffer_position_conversion() {
        let buf = Buffer::new();
        assert_eq!(buf.byte_to_line(0).ok(), Some(0));
        assert_eq!(buf.byte_to_line_col(0).ok(), Some((0, 0)));
        assert_eq!(buf.line_col_to_byte(0, 0).ok(), Some(0));
    }

    #[test]
    fn trailing_newline_creates_empty_line() {
        let buf = Buffer::from("hello\n");
        assert_eq!(buf.len_lines(), 2);
        assert_eq!(buf.line_content_len_bytes(0).ok(), Some(5));
        assert_eq!(buf.line_content_len_bytes(1).ok(), Some(0));
        assert_eq!(buf.line_col_to_byte(1, 0).ok(), Some(6));
    }

    #[test]
    fn multibyte_chars_counted_in_bytes() {
        // "café" = 5 bytes (é is two bytes)
        let buf = Buffer::from("café");
        assert_eq!(buf.len_bytes(), 5);
        assert_eq!(buf.char_at(3).ok(), Some('é'));
        assert_eq!(buf.line_content_len_bytes(0).ok(), Some(5));
    }

    #[test]
    fn unicode_characters_counted_in_bytes() {
        // Four CJK characters, three bytes each.
        let buf = Buffer::from("我喜欢猫");
        assert_eq!(buf.len_bytes(), 12);
        assert_eq!(buf.line_content_len_bytes(0).ok(), Some(12));
        assert_eq!(buf.char_at(0).ok(), Some('我'));
        assert_eq!(buf.char_at(3).ok(), Some('喜'));
    }

    // ── Metadata ─────────────────────────────────────────────────────

    #[test]
    fn file_path_default_is_none() {
        let buf = Buffer::new();
        assert!(buf.file_path().is_none());
    }

    #[test]
    fn set_and_get_file_path() {
        let mut buf = Buffer::new();
        buf.set_file_path(Some(Utf8PathBuf::from("/tmp/test.txt")));
        assert_eq!(buf.file_path(), Some(Utf8Path::new("/tmp/test.txt")));
    }

    #[test]
    fn modified_tracks_edits() {
        let mut buf = Buffer::from("hello");
        assert!(!buf.is_modified());
        buf.insert(0, "x").ok();
        assert!(buf.is_modified());
        buf.set_modified(false);
        assert!(!buf.is_modified());
    }

    #[test]
    fn default_encoding_is_utf8() {
        let buf = Buffer::new();
        assert_eq!(buf.encoding(), Encoding::Utf8);
        assert!(!buf.is_lossy_load());
    }

    #[test]
    fn set_encoding_changes_value() {
        let mut buf = Buffer::new();
        buf.set_encoding(Encoding::Utf8Bom);
        assert_eq!(buf.encoding(), Encoding::Utf8Bom);
    }

    #[test]
    fn from_loaded_sets_metadata_and_clean_modified() {
        let buf = Buffer::from_loaded(
            "hello",
            Some(Utf8PathBuf::from("/tmp/x.txt")),
            Encoding::Utf8Bom,
            true,
        );
        assert_eq!(buf.text(), "hello");
        assert_eq!(buf.encoding(), Encoding::Utf8Bom);
        assert_eq!(buf.file_path(), Some(Utf8Path::new("/tmp/x.txt")));
        assert!(buf.is_lossy_load());
        assert!(!buf.is_modified());
    }

    fn some_identity() -> FileIdentity {
        let dir = tempfile::tempdir().unwrap();
        FileIdentity::from_metadata(&fs_err::metadata(dir.path()).unwrap())
    }

    #[test]
    fn a_display_name_is_kept_apart_from_the_path() {
        let mut buf = Buffer::new();
        assert_eq!(buf.display_name(), None);
        buf.set_display_name(Some("git: iota".to_owned()));
        assert_eq!(buf.display_name(), Some("git: iota"));
        assert_eq!(buf.file_path(), None);
        buf.set_display_name(None);
        assert_eq!(buf.display_name(), None);
    }

    #[test]
    fn an_empty_display_name_is_none() {
        let mut buf = Buffer::new();
        buf.set_display_name(Some("notes".to_owned()));
        buf.set_display_name(Some(String::new()));
        assert_eq!(buf.display_name(), None);
    }

    #[test]
    fn set_file_path_to_another_path_drops_the_disk_identity() {
        let mut buf = Buffer::from("x");
        buf.set_file_path(Some(Utf8PathBuf::from("/tmp/a.txt")));
        buf.set_disk_identity(Some(some_identity()));

        buf.set_file_path(Some(Utf8PathBuf::from("/tmp/b.txt")));

        assert_eq!(buf.disk_identity(), None);
    }

    #[test]
    fn set_file_path_to_the_same_path_keeps_the_disk_identity() {
        let mut buf = Buffer::from("x");
        buf.set_file_path(Some(Utf8PathBuf::from("/tmp/a.txt")));
        let id = some_identity();
        buf.set_disk_identity(Some(id));

        buf.set_file_path(Some(Utf8PathBuf::from("/tmp/a.txt")));

        assert_eq!(buf.disk_identity(), Some(id));
    }

    #[test]
    fn a_new_disk_identity_resets_the_disk_state() {
        let mut buf = Buffer::from("x");
        assert_eq!(buf.disk_state(), DiskState::InSync);
        buf.set_disk_state(DiskState::Changed);
        assert_eq!(buf.disk_state(), DiskState::Changed);

        buf.set_disk_identity(Some(some_identity()));

        assert_eq!(buf.disk_state(), DiskState::InSync);
    }

    #[test]
    fn set_file_path_to_another_path_resets_the_disk_state() {
        let mut buf = Buffer::from("x");
        buf.set_file_path(Some(Utf8PathBuf::from("/tmp/a.txt")));
        buf.set_disk_state(DiskState::Removed);

        buf.set_file_path(Some(Utf8PathBuf::from("/tmp/b.txt")));

        assert_eq!(buf.disk_state(), DiskState::InSync);
    }

    #[test]
    fn set_file_path_to_the_same_path_keeps_the_disk_state() {
        let mut buf = Buffer::from("x");
        buf.set_file_path(Some(Utf8PathBuf::from("/tmp/a.txt")));
        buf.set_disk_state(DiskState::Changed);

        buf.set_file_path(Some(Utf8PathBuf::from("/tmp/a.txt")));

        assert_eq!(buf.disk_state(), DiskState::Changed);
    }

    #[test]
    fn acknowledge_lossy_load_clears_flag() {
        let mut buf = Buffer::from_loaded("x", None, Encoding::Utf8, true);
        assert!(buf.is_lossy_load());
        buf.acknowledge_lossy_load();
        assert!(!buf.is_lossy_load());
    }

    /// Replace the whole text with what a reload read, as one undo step.
    fn reload(buf: &mut Buffer, text: &str, encoding: Encoding, lossy: bool) {
        buf.commit_undo();
        buf.apply(&[
            EditOp::Delete {
                range: 0..buf.len_bytes(),
            },
            EditOp::Insert {
                at: 0,
                text: text.to_owned(),
            },
        ])
        .unwrap();
        buf.record_load(encoding, lossy);
        buf.commit_undo();
    }

    #[test]
    fn undo_and_redo_carry_the_lossy_flag_with_the_text() {
        let mut buf = Buffer::from_loaded("caf\u{fffd}", None, Encoding::Utf8, true);
        reload(&mut buf, "café", Encoding::Utf8, false);
        assert!(!buf.is_lossy_load());

        buf.undo();
        assert_eq!(buf.text(), "caf\u{fffd}");
        assert!(buf.is_lossy_load(), "the lossy text is back");

        buf.redo();
        assert_eq!(buf.text(), "café");
        assert!(!buf.is_lossy_load());

        buf.undo();
        assert!(buf.is_lossy_load(), "and again");
    }

    #[test]
    fn undo_past_an_edit_leaves_the_lossy_flag_alone() {
        let mut buf = Buffer::from_loaded("caf\u{fffd}", None, Encoding::Utf8, true);
        buf.insert(0, "a ").unwrap();
        buf.commit_undo();
        buf.acknowledge_lossy_load();

        buf.undo();

        assert!(!buf.is_lossy_load(), "the same load, acknowledged");
    }

    #[test]
    fn an_acknowledgment_covers_only_the_text_it_was_given_for() {
        let mut buf = Buffer::from_loaded("caf\u{fffd}", None, Encoding::Utf8, true);
        reload(&mut buf, "th\u{fffd}", Encoding::Utf8, true);
        buf.acknowledge_lossy_load();

        buf.undo();
        assert!(buf.is_lossy_load(), "nobody accepted losing this one");
        buf.redo();
        assert!(!buf.is_lossy_load(), "accepted before");
    }

    #[test]
    fn undo_and_redo_carry_the_encoding_with_the_text() {
        let mut buf = Buffer::from_loaded("one", None, Encoding::Utf8Bom, false);
        reload(&mut buf, "two", Encoding::Utf8, false);

        buf.undo();
        assert_eq!(buf.encoding(), Encoding::Utf8Bom);
        buf.redo();
        assert_eq!(buf.encoding(), Encoding::Utf8);
    }

    /// The bytes a text was loaded from can change while the text stays equal,
    /// because U+FFFD itself is valid UTF-8.
    #[test]
    fn a_load_of_equal_text_is_a_step_when_it_changes_the_flag() {
        let mut buf = Buffer::from_loaded("caf\u{fffd}", None, Encoding::Utf8, true);
        buf.record_load(Encoding::Utf8, false);
        buf.commit_undo();
        assert!(!buf.is_lossy_load());

        assert!(buf.undo().is_some());
        assert!(buf.is_lossy_load());

        let mut buf = Buffer::from_loaded("same", None, Encoding::Utf8, false);
        buf.record_load(Encoding::Utf8, false);
        buf.commit_undo();
        assert!(buf.undo().is_none(), "nothing changed, nothing to undo");
    }

    #[test]
    fn a_branch_away_from_a_load_keeps_the_flag_of_its_own_text() {
        let mut buf = Buffer::from_loaded("caf\u{fffd}", None, Encoding::Utf8, true);
        reload(&mut buf, "café", Encoding::Utf8, false);
        buf.undo();
        buf.insert(0, "a ").unwrap();
        buf.commit_undo();
        assert!(buf.is_lossy_load());

        buf.undo();
        buf.redo();

        assert_eq!(buf.text(), "a caf\u{fffd}");
        assert!(buf.is_lossy_load());
    }

    #[test]
    fn line_to_byte_basic() {
        let buf = Buffer::from("hello\nworld\nfoo");
        assert_eq!(buf.line_to_byte(0).ok(), Some(0));
        assert_eq!(buf.line_to_byte(1).ok(), Some(6));
        assert_eq!(buf.line_to_byte(2).ok(), Some(12));
    }

    #[test]
    fn line_to_byte_out_of_bounds() {
        let buf = Buffer::from("hello");
        assert!(buf.line_to_byte(1).is_err());
    }

    // ── Marks ────────────────────────────────────────────────────────

    #[test]
    fn create_mark_validates() {
        let mut buf = Buffer::from("café"); // len_bytes 5
        assert!(matches!(
            buf.create_mark(9, Bias::Before).unwrap_err(),
            Error::OffsetOutOfBounds { offset: 9, len: 5 }
        ));
        // byte 4 is mid-'é'
        assert!(matches!(
            buf.create_mark(4, Bias::Before).unwrap_err(),
            Error::NotCharBoundary { offset: 4 }
        ));
        assert_eq!(buf.mark_count(), 0);
    }

    #[test]
    fn create_marks_makes_all_or_none() {
        // Long enough for the store to keep it in several pieces, with a
        // character of two bytes at every third.
        let text = "a\u{f6}".repeat(5000);
        let mut buf = Buffer::from(text.as_str());
        let offsets: Vec<usize> = (0..=text.len()).filter(|at| at % 3 != 2).collect();
        let wanted: Vec<(usize, Bias)> = offsets.iter().map(|&at| (at, Bias::After)).collect();
        for bad in [text.len() + 1, 2, 9002] {
            let mut wanted = wanted.clone();
            wanted.push((bad, Bias::Before));
            assert_eq!(
                buf.create_marks(wanted.iter().copied())
                    .unwrap_err()
                    .to_string(),
                buf.create_mark(bad, Bias::Before).unwrap_err().to_string()
            );
            assert_eq!(buf.mark_count(), 0);
        }
        let marks = buf.create_marks(wanted.iter().copied()).unwrap();
        let held: Vec<usize> = marks
            .iter()
            .map(|&mark| buf.mark_offset(mark).unwrap())
            .collect();
        assert_eq!(held, offsets);
        assert_eq!(buf.mark_bias(marks[0]), Some(Bias::After));
    }

    #[test]
    fn mark_remaps_through_insert() {
        let mut buf = Buffer::from("hello world");
        let m = buf.create_mark(6, Bias::Before).unwrap(); // start of "world"
        buf.insert(0, ">>").unwrap();
        assert_eq!(buf.mark_offset(m), Some(8));
        assert_eq!(buf.text(), ">>hello world");
    }

    #[test]
    fn mark_remaps_through_delete() {
        let mut buf = Buffer::from("hello world");
        let m = buf.create_mark(6, Bias::Before).unwrap();
        buf.delete(0, 6).unwrap(); // remove "hello "
        assert_eq!(buf.mark_offset(m), Some(0));
        assert_eq!(buf.text(), "world");
    }

    #[test]
    fn mark_bias_at_insertion_point() {
        let mut buf = Buffer::from("ab");
        let before = buf.create_mark(1, Bias::Before).unwrap();
        let after = buf.create_mark(1, Bias::After).unwrap();
        buf.insert(1, "XY").unwrap();
        assert_eq!(buf.mark_offset(before), Some(1)); // stays left
        assert_eq!(buf.mark_offset(after), Some(3)); // moves right
    }

    #[test]
    fn mark_clamps_into_deletion() {
        let mut buf = Buffer::from("hello world");
        let m = buf.create_mark(8, Bias::Before).unwrap(); // inside "world"
        buf.delete(6, 11).unwrap(); // remove "world"
        assert_eq!(buf.mark_offset(m), Some(6));
    }

    #[test]
    fn removed_mark_resolves_to_none() {
        let mut buf = Buffer::from("hello");
        let m = buf.create_mark(2, Bias::Before).unwrap();
        assert_eq!(buf.remove_mark(m), Some(2));
        assert_eq!(buf.mark_offset(m), None);
        assert_eq!(buf.mark_count(), 0);
    }

    // ── Undo (text layer) ────────────────────────────────────────────

    #[test]
    fn apply_records_undo_step() {
        let mut buf = Buffer::from("hello");
        assert!(!buf.can_undo());
        buf.insert(5, " world").unwrap();
        buf.commit_undo();
        assert!(buf.can_undo());
        assert!(!buf.can_redo());

        let step = buf.undo().unwrap();
        assert_eq!(buf.text(), "hello");
        assert_eq!(step.edits.len(), 1);
        assert!(buf.can_redo());

        buf.redo().unwrap();
        assert_eq!(buf.text(), "hello world");
    }

    #[test]
    fn uncommitted_edits_coalesce_into_one_step() {
        let mut buf = Buffer::from("");
        buf.insert(0, "a").unwrap();
        buf.insert(1, "b").unwrap();
        buf.insert(2, "c").unwrap();
        // No commit between inserts: one undo reverses the whole group.
        buf.commit_undo();
        buf.undo().unwrap();
        assert_eq!(buf.text(), "");
    }

    #[test]
    fn undo_replay_remaps_marks_and_bumps_version() {
        let mut buf = Buffer::from("hello world");
        // Right gravity: on undo the mark moves back to 6, after the
        // re-inserted text.
        let m = buf.create_mark(6, Bias::After).unwrap(); // start of "world"
        buf.delete(0, 6).unwrap(); // remove "hello "
        buf.commit_undo();
        assert_eq!(buf.mark_offset(m), Some(0));
        let v = buf.version();

        buf.undo().unwrap();
        assert_eq!(buf.text(), "hello world");
        // Re-inserting "hello " pushes the After-biased mark back to 6.
        assert_eq!(buf.mark_offset(m), Some(6));
        assert!(buf.version() > v);
    }

    #[test]
    fn undo_at_root_is_none() {
        let mut buf = Buffer::from("hi");
        assert!(buf.undo().is_none());
    }

    /// Invariant #5: after an arbitrary sequence of edits, every mark resolves
    /// to a valid in-bounds offset on a character boundary.
    #[test]
    fn marks_never_dangle_under_random_edits() {
        // Deterministic LCG keeps this reproducible across CI runs.
        fn next(seed: &mut u64) -> usize {
            *seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (*seed >> 33) as usize
        }
        // Snap a byte index down to the nearest character boundary.
        fn snap(text: &str, b: usize) -> usize {
            let mut b = b.min(text.len());
            while !text.is_char_boundary(b) {
                b -= 1;
            }
            b
        }

        let mut seed = 0x1234_5678_9abc_def0u64;
        let mut buf = Buffer::from("the quick brown fox\njumps over\nthe café\n");

        let mut ids = Vec::new();
        {
            let text = buf.text();
            for k in 0..16usize {
                let off = snap(&text, next(&mut seed) % (text.len() + 1));
                let bias = if k.is_multiple_of(2) {
                    Bias::Before
                } else {
                    Bias::After
                };
                ids.push(buf.create_mark(off, bias).unwrap());
            }
        }

        for _ in 0..500 {
            let text = buf.text();
            let len = text.len();
            if len > 0 && next(&mut seed).is_multiple_of(2) {
                let a = snap(&text, next(&mut seed) % (len + 1));
                let b = snap(&text, next(&mut seed) % (len + 1));
                let (start, end) = if a <= b { (a, b) } else { (b, a) };
                buf.delete(start, end).unwrap();
            } else {
                let at = snap(&text, next(&mut seed) % (len + 1));
                // Mix in a multibyte char to exercise boundary handling.
                buf.insert(at, "xé").unwrap();
            }

            let text = buf.text();
            let len = text.len();
            for &id in &ids {
                let off = buf.mark_offset(id).unwrap();
                assert!(off <= len, "mark {off} past end {len}");
                assert!(
                    text.is_char_boundary(off),
                    "mark {off} not on a char boundary"
                );
            }
        }
    }

    // ── RR-5: the measure_marks harness (P3) ───────────────────────────

    /// The P3 scaling harness: `MarkStore::remap` is `O(marks × changes)`
    /// (mark.rs), so the two axes are swept together against a third, cursor
    /// count, because a cursor's anchor and head are themselves marks
    /// (view.rs), and a multi-cursor session grows the mark set the same way a
    /// pile of LSP-diagnostic marks would. `changes` is applied as one batch
    /// the way a multi-cursor command or a `replace_all` would
    /// (`Buffer::apply`), evenly spaced so that the overlap rule drops no batch
    /// member. "Total" times the whole `apply` (store mutation, damage, syntax
    /// log, undo record, remap). "remap" isolates `MarkStore::remap` alone
    /// against an equal-sized store built from `MarkStore`'s own public API, so
    /// production code needs nothing added to separate the two. Every mark in
    /// that parallel store sits at offset 0 rather than the buffer's real
    /// distribution. This is sound only because the cost of `remap` depends
    /// on mark and change *counts*, not positions. "Total" minus a markless
    /// floor tracks "remap" at every corner, which checks that the
    /// substitution holds. These numbers are the evidence for the D4
    /// offset-ordered-index question (docs/divergences.org). The worst corner
    /// (10 000 marks x 10 000 changes) is reachable today:
    /// `iota-lua/diagnostics.rs`'s `measure_replace_all_with_diagnostics`
    /// drives it through `:replace` on a buffer holding a full diagnostic
    /// set. Results are recorded in DESIGN §4.3. Run:
    /// `cargo test -p iota-core --release measure_marks -- --ignored --nocapture`
    #[test]
    #[ignore]
    #[allow(clippy::print_stdout)]
    fn measure_marks() {
        use crate::editor::Editor;
        use crate::mark::MarkStore;

        let unit = "fn frobnicate(registry: &mut Registry, plan: &DamagePlan) -> Result<Vec<Span>, Error> {\n    registry.apply(plan)\n}\n";
        let mut text = String::new();
        while text.len() < 1024 * 1024 {
            text.push_str(unit);
        }
        let len = text.len();

        println!(
            "{:>6}  {:>7}  {:>7}  {:>11}  {:>12}  {:>12}",
            "marks", "cursors", "changes", "total-marks", "apply p50us", "remap p50us"
        );

        // 10 000 = MATCH_CAP, the worst single-batch `replace_all` permits;
        // 10 000 marks = two per diagnostic at DIAGNOSTIC_CAP 5000.
        for &extra_marks in &[0usize, 2000, 10_000] {
            for &cursor_count in &[1usize, 50, 500] {
                let mut editor = Editor::new();
                let id = editor.create_buffer_from_text(&text);
                let view_id = editor.open_view(id).unwrap();

                let buffer = editor.buffer_mut(id).unwrap();
                for i in 0..extra_marks {
                    buffer.create_mark(i % len, Bias::Before).unwrap();
                }
                // The view opens with one cursor already; top up to the
                // target count.
                let (view, buffer) = editor.view_and_buffer_mut(view_id).unwrap();
                for i in 1..cursor_count {
                    view.add_cursor(buffer, i % len).unwrap();
                }
                let total_marks = editor.buffer(id).unwrap().mark_count();

                for &n_changes in &[1usize, 100, 1000, MATCH_CAP] {
                    let spacing = len / (n_changes + 1);
                    let offsets: Vec<usize> = (0..n_changes).map(|i| (i + 1) * spacing).collect();
                    let insert_ops: Vec<EditOp> = offsets
                        .iter()
                        .map(|&at| EditOp::Insert {
                            at,
                            text: "x".to_owned(),
                        })
                        .collect();
                    // These ranges mirror where each inserted byte lands after
                    // the batch shifts everything at a lower offset, so the
                    // delete batch restores the buffer exactly and every
                    // iteration starts from the same text.
                    let delete_ops: Vec<EditOp> = offsets
                        .iter()
                        .enumerate()
                        .map(|(i, &at)| EditOp::Delete {
                            range: (at + i)..(at + i + 1),
                        })
                        .collect();

                    // The worst corner (11 000 marks × 10 000 changes) is
                    // ~100M remap steps per apply; fewer runs there still
                    // pins a p50 without a multi-minute sweep.
                    let runs = if n_changes >= 1000 { 5 } else { 15 };

                    let mut apply_us = Vec::with_capacity(runs);
                    let mut remap_us = Vec::with_capacity(runs);
                    for _ in 0..runs {
                        let buffer = editor.buffer_mut(id).unwrap();
                        let t = Instant::now();
                        let applied = buffer.apply(&insert_ops).unwrap();
                        apply_us.push(t.elapsed().as_micros());

                        let mut parallel = MarkStore::new();
                        for _ in 0..total_marks {
                            parallel.insert(0, Bias::Before);
                        }
                        let t = Instant::now();
                        parallel.remap(&applied.changes);
                        remap_us.push(t.elapsed().as_micros());

                        buffer.apply(&delete_ops).unwrap();
                    }
                    apply_us.sort_unstable();
                    remap_us.sort_unstable();
                    println!(
                        "{extra_marks:>6}  {cursor_count:>7}  {n_changes:>7}  {total_marks:>11}  {:>12}  {:>12}",
                        apply_us[apply_us.len() / 2],
                        remap_us[remap_us.len() / 2],
                    );
                }
            }
        }
    }

    #[test]
    fn damage_covers_every_line_an_edit_changed_whatever_ends_it() {
        fn contents(buf: &Buffer) -> Vec<String> {
            (0..buf.len_lines())
                .map(|line| {
                    let len = buf.line_content_len_bytes(line).unwrap();
                    buf.line(line).unwrap()[..len].to_owned()
                })
                .collect()
        }
        let texts = [
            "\r", "\n", "\r\n", "x", "\nx", "x\r", "\u{c}", "\u{2028}", "\r\n\r",
        ];
        let mut seed: u64 = 11;
        let mut step = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 33) as usize
        };
        let mut buf = Buffer::from("a\r\nb\rc\nd");
        for _ in 0..4000 {
            if buf.len_bytes() > 60 {
                buf.delete(0, buf.len_bytes()).unwrap();
                buf.take_damage();
            }
            let before = contents(&buf);
            let text = buf.text();
            let ops: Vec<EditOp> = (0..1 + step() % 3)
                .filter_map(|_| {
                    let start = step() % (text.len() + 1);
                    let end = (start + step() % 4).min(text.len());
                    if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
                        None
                    } else if step() % 2 == 0 {
                        Some(EditOp::Delete { range: start..end })
                    } else {
                        Some(EditOp::Insert {
                            at: start,
                            text: texts[step() % texts.len()].to_owned(),
                        })
                    }
                })
                .collect();
            buf.apply(&ops).unwrap();
            let damage = buf.take_damage();
            let after = contents(&buf);
            for line in 0..before.len().max(after.len()) {
                assert!(
                    before.get(line) == after.get(line) || damage.contains(line),
                    "line {line} changed undamaged: {text:?} {ops:?} {damage:?}"
                );
            }
        }
    }

    #[test]
    fn a_lone_cr_is_structural_and_a_form_feed_is_not() {
        let mut buf = Buffer::from("one\ntwo\nthree\n");
        buf.insert(1, "\u{c}").unwrap();
        let damage = buf.take_damage();
        assert!(damage.contains(0) && !damage.contains(1));
        buf.insert(1, "\r").unwrap();
        assert!(buf.take_damage().contains(4), "every later line moved down");
        // Completing the CRLF ends no other line, so nothing below moves.
        buf.insert(2, "\n").unwrap();
        assert!(!buf.take_damage().contains(3));
        buf.delete(1, 3).unwrap();
        assert!(buf.take_damage().contains(3), "every later line moved up");
    }

    #[test]
    fn syntax_edit_points_count_rows_at_lf_alone() {
        // The lone CR ends a line but no tree-sitter row.
        let mut buf = Buffer::from("a\rb\ncd\re");
        assert_eq!(buf.byte_to_line(7).unwrap(), 3);
        buf.take_syntax_edits();
        buf.insert(7, "x\r\ny").unwrap();
        let e = &drained_edits(&mut buf)[0];
        assert_eq!(e.start_point, EditPoint { row: 1, col: 3 });
        assert_eq!(e.new_end_point, EditPoint { row: 2, col: 1 });
    }
}
