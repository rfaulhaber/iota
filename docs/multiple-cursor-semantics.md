# Multiple-Cursor Semantics — Design

> **Status: design draft (opened 2026-06-30).** The authoritative, exhaustive
> treatment promised by `DESIGN.md` §3.4 and decision #7: cursors × operators ×
> counts × registers × undo × LSP × **views × clients**, plus the degenerate
> cases. Grounded in the code that exists today — the cursor/mark model
> (`crates/iota-core/cursor.rs`), batch edit normalization
> (`Buffer::apply`), undo with acting-view cursor snapshots (D6), and the
> keymap resolution layer (`docs/keymap-state-mode.md`, Slices A/B). Where this
> doc and `DESIGN.md` disagree on detail, `DESIGN.md` wins on scope; this doc
> wins on multi-cursor specifics until folded back. Prerequisite for keymap
> **Slice C** (operators/motions/text objects), which evaluates resolved
> operations **per cursor**.
>
> Per the Phase 0 timebox: ~70% right, corrected by Slice C code. Sections
> tagged *(speculative)* name a decision the implementation will likely revise.

## 1. The model: "a list of cursors, usually with one element"

The command model never special-cases a single cursor. A [`View`] owns a
**non-empty, ordered list** of [`Cursor`]s with one designated **primary**
(`crates/iota-core/view.rs`). A single-caret editor is the `len == 1` case of
the same code path; multi-cursor is not a mode.

A cursor is `(anchor: Mark, head: Mark, kind)` where `kind ∈ {CharWise,
LineWise, BlockWise}` and `head == anchor` means no selection (an
[ordinary caret](cursor.rs)). Both ends are **marks**, so every cursor remaps
across every applied edit — including edits driven by *other* views of the same
buffer — without the command doing anything (DESIGN §3.1, §4.3). This is the
single most important property in this document: **multi-cursor correctness is
mostly a consequence of cursors being marks**, not of bespoke per-operation
bookkeeping.

Marks use right gravity (`Bias::After`) so that inserting at a collapsed cursor
pushes the caret along rather than splitting it into a spurious selection
(cursor.rs `Cursor::new`).

## 2. Cursor-set invariants

These hold between commands (a command may transiently break them and must
restore them, via `View::normalize`, before returning):

1. **Non-empty.** A view always has ≥1 cursor. `remove_cursor`/`collapse`
   refuse to drop the last one (`Error::LastCursor`).
2. **Ordered by caret.** Cursors are kept sorted by head offset (display order)
   so render, undo snapshots, and reverse-positional edit ordering are
   deterministic.
3. **Valid primary.** The primary index always points at a live cursor; it is
   preserved by identity across `normalize` (the cursor at/after the previous
   primary's caret).
4. **Disjoint.** No two cursors coincide. After any command that moves or adds
   cursors, `View::normalize` sorts and **merges** cursors with identical
   `(anchor, head)`, freeing the merged-away marks.

**Decision — merge rule (MC-1).** v1 merges only *exactly coincident* cursors
(same anchor and same head), matching `View::normalize` today. Overlapping but
non-identical *selections* are left distinct in v1; merging them into their
union is a later refinement *(speculative)* — it interacts with operator
semantics (§4) and is easy to get subtly wrong (which kind/primary wins).

## 3. Two axes: resolution is per-view, evaluation is per-cursor

The keymap layer (`docs/keymap-state-mode.md`) and this doc meet here.

- **Resolution is per view.** One active state, one pending token sequence, one
  count, one register selection per view (the `InputRouter` keys all of this by
  `ViewId`). The user types `3dw` *once*; it resolves *once*.
- **Evaluation is per cursor.** The resolved operation — a motion, an operator
  + motion, a self-insert — is applied to **every** cursor in the view.

So `3dw` with 5 cursors is **one** resolution (operator `d`, motion `w`, count
3) evaluated five times (each cursor deletes 3 words). Counts apply per cursor
(DESIGN §3.4); they are not divided among cursors.

The dispatch context (`{ view, buffer, count, register, state, key }`) is
view-scoped. A command that wants multi-cursor behaviour iterates the view's
cursors itself, via the Lua cursor API; a command that ignores them operates on
the primary. As of **Slice C-3a**, `view:insert`/`delete_backward`/
`delete_forward` evaluate **per cursor** (gather one edit per caret, apply as one
batch — §4.1, §5.2), so self-insert and basic deletes fan out to every caret;
operators already did (Slice C). A single cursor is just the `len==1` case.

## 4. Operators × cursors

Per DESIGN §8.2, the Slice C primitives are:

- **Motion**: `(cursor, count) -> region`. Pure, no edits. Evaluated per cursor.
- **Operator**: `(region, ctx) -> edits/effects`. Evaluated per cursor.
- **Text object**: `inner`/`around` region constructors. Per cursor.

### 4.1 The per-cursor gather, single batch apply

The execution shape (the multi-cursor form of "gather async, apply sync",
§4.2, and the only safe ordering given `Buffer::apply`):

```
1. Snapshot the view's cursor set (resolved offsets) — the logical "before".
2. For each cursor c (in any order):
     region_c = motion(c, count)         -- or textobject(c)
     edits_c  = operator(region_c, ctx)  -- EditOp intentions, no application yet
3. Concatenate all edits into one batch.
4. Buffer::apply(batch)  -- ONE call: reverse-positional sort, overlap drop,
                            one version bump, one undo node (§6).
5. Reposition each cursor from the AppliedEdits (§5), then View::normalize.
```

Crucially, motions/operators compute against the **same before-snapshot**, not
against a buffer being mutated cursor-by-cursor. If each cursor applied its edit
immediately, cursor *k+1*'s offsets would be invalidated by cursor *k*'s edit.
Gathering first and applying once is what makes per-cursor evaluation
well-defined. (Marks would also remap, but gather-then-apply keeps the *motion*
inputs stable, which marks alone do not guarantee.)

### 4.2 Count composition

`3d2w` = operator count 3 × motion count 2 = 6 words, per cursor (DESIGN §8.2).
The operator-pending state carries the operator count across the transition;
the motion count multiplies in. Carried in `ctx.count`; see keymap §9.

### 4.3 Operator-pending is a state, not a flag

Entering an operator arms the `operator-pending` state (a real per-view state,
keymap §4), which accepts a motion or text object as its next resolution, builds
the region per cursor, and invokes the operator per cursor. Because it is a
view-scoped state, two views can be independently mid-operator. `<esc>` cancels
it (back to `normal`) with no edit.

## 5. Edit normalization, overlap, and post-edit cursor position

### 5.1 Normalization (grounded in `Buffer::apply`)

`Buffer::apply(ops)` is the one place edits become real, and it already
implements DESIGN §3.4:

- **Reverse-positional order.** Ops are sorted highest-start-first (stable, so
  same-offset ties keep input/cursor order). Applying high→low keeps lower
  offsets valid throughout.
- **Overlap drop (conservative).** An op whose span `end` exceeds the lowest
  start applied so far is **dropped** with a `log::warn`, recorded in
  `AppliedEdits.dropped`. "Overlap" = spans intersect; **adjacent (touching)
  edits do not overlap** (`end == start` is fine).
- **One batch → one version bump → one undo node.**

**Decision — keep the conservative drop for v1 (MC-2).** When two cursors'
operator regions overlap (e.g. two carets inside the same word both run `diw`),
the lower-positioned edit is dropped and that cursor becomes a no-op for this
command. This is safe and predictable. *Speculative* refinement: coalesce
overlapping same-kind deletes into their union and drop the redundant cursor
(kakoune-style), instead of dropping the edit. Deferred — it changes cursor
*count*, which complicates undo's before/after snapshots.

### 5.2 Where each cursor lands after its edit (MC-3)

Marks remap mechanically, but "mechanically correct" is not always "what the
user means," so operators set their driving cursor explicitly:

- **Insert / self-insert**: caret rides to the end of inserted text (right
  gravity). Collapsed.
- **Delete (operator or `x`)**: caret collapses to the **start** of the deleted
  region. With right gravity both marks at the deletion start survive the
  delete and coincide → collapsed caret at the edit site. The command sets this
  explicitly rather than relying on gravity alone, so behaviour is independent
  of mark bias.
- **Change (`c`)**: delete then enter `insert`; caret at the deletion start.
- **Replace / case ops**: caret stays at region start (or per the operator's
  vim convention).

After repositioning, `View::normalize` merges any cursors that collapsed onto
the same offset (e.g. two adjacent `x`es). The cursor *count can shrink* across
a command — this is expected and must be reflected in the undo "after" snapshot
(§6).

## 6. Undo interaction

Undo is already multi-cursor-correct in shape (D6, DESIGN §7):

- A node stores the edit batch (with inverses), the **acting `ViewId`**, and the
  acting view's **full cursor set** (the whole `(anchor, head, kind)` list)
  *before* and *after* — `CursorSnapshot`, not just the primary.
- A multi-cursor command is **one** batch → **one** node. Undo restores the
  entire cursor set (all N cursors, the primary index, each kind) on the acting
  view; other views' cursors remap through the inverse edits via marks.
- Because the after-snapshot is captured *after* repositioning + `normalize`,
  undo/redo round-trips a command that **changed the cursor count** (e.g.
  collapsed 3 cursors to 1): redo reproduces the collapse, undo restores all 3.

**Coalescing with multi-cursor (MC-4).** The default boundary is per-command
with self-insert coalescing (decision #16). One self-insert keystroke across N
cursors is already one batch → one node; *consecutive* self-insert keystrokes
coalesce into that node until broken by motion / non-insert / idle. Operators
run as boundary transactions (DESIGN §7) — they commit the pending group
before and after — so a multi-cursor operator is never half-merged with
neighbouring inserts; `.` repeat wraps its replay in an explicit undo group.

**Invariant (test).** N edit-commands then N undos restore the text *and* the
acting view's full cursor set, including count changes — the property test
extends the existing single-cursor invariant #4.

## 7. Registers with multiple cursors

Registers are **server-global** (DESIGN §3.3) — shared across views and clients.
Multi-cursor yank/paste needs a per-cursor shape on top of that.

**Decision — multi-slot registers (MC-5)** *(implemented Slice C-2:
`iota-lua/register.rs` + `runtime/vim`; named-register selection landed
Slice D-4, 2026-07-05)*:

- **Yank with N cursors** stores N slots (a `Vec<String>`, in cursor display
  order) under the register, plus the joined text as a fallback.
- **Paste with N cursors** pastes slot *i* into cursor *i* when the slot count
  matches; if counts differ, paste the joined text at every cursor (the safe
  fallback).
- **Paste with 1 cursor** from a multi-slot register pastes the slots joined by
  newline (so a multi-cursor yank is recoverable as a block).
- The **system clipboard** register is mediated by the focused client (the
  server may be headless): a clipboard read/write is a server→client protocol
  request (DESIGN §3.3, §6). Multi-slot structure is iota-internal; the
  clipboard sees the joined text.

`ctx.register` carries the active register selection (the `"a`-style prefix),
accumulated by the keymap layer like a count (keymap §6 as-built, Slice D-4;
states opt in with `register = "prefix"`).

## 8. Views × clients

Multi-cursor is a property of a **view**, not a buffer or a client.

- Two **independent views** of one buffer have independent cursor sets. A
  multi-cursor edit through view A remaps view B's cursors via marks, but does
  **not** give B multiple cursors.
- **Shared views (mirroring)** — two clients attached to the same `ViewId`
  (DESIGN §3.2) — share the *one* cursor set, including its multiplicity.
  Multi-cursor input from either client dispatches against the same view and
  both clients render the same N carets.
- The acting-view rule for undo (§6) is what keeps this coherent: the cursor
  set is restored on the view that owns it, regardless of which client (or
  which other view) invoked undo.

Rendering: every cursor is a `CursorMarker` in the `ViewSnapshot`/`ViewDelta`
with a `primary` flag (already in the protocol). A client with no concept of
multiple carets still renders the primary correctly.

## 9. LSP policies (Phase 9 sketch, decided conservatively now)

Multi-cursor + LSP is where "apply to all cursors" is often wrong. Defaults
*(speculative, revisited in the LSP phase)*:

- **Completion**: requested at the **primary** cursor. On accept, the *same*
  completion text is inserted at all cursors (best-effort literal insert, one
  batch). Snippet/placeholder completions apply at the primary only when they
  carry multiple tab stops.
- **Hover / signature help / go-to-definition**: **primary only** — these are
  inherently single-location.
- **Rename**: a workspace edit computed by the server; applied as-is regardless
  of cursor count (cursors are irrelevant to its scope). Cursors remap via
  marks like any edit.
- **Code action / formatting**: operate on the selection(s) or buffer, not the
  caret count; applied as one batch.
- **Diagnostics**: unrelated to cursors; rendered independently.

Principle: **single-location LSP features use the primary; document/workspace
edits ignore cursor count; only literal completion fans out to all cursors**,
and even then behind the §10 threshold.

## 10. Degenerate cases and limits

- **Coincident cursors** after a motion → merged by `normalize` (MC-1).
- **Cursor inside a deleted region** (a non-acting view's caret within another
  cursor's delete) → marks collapse it to the deletion start; never points
  outside the buffer (mark-remap invariant).
- **Empty buffer / offset 0 / EOF**: motions clamp; an operator over an empty
  region is a no-op for that cursor (its edit is dropped as a no-op by
  `EditOp::is_noop`).
- **Overlapping operator regions**: lower edit dropped (MC-2); that cursor is a
  no-op this command but survives (it just didn't edit).
- **Count overflow**: count accumulation saturates (`saturating_mul/add` in the
  `InputRouter`), so a pathological `99999999999w` clamps rather than wrapping.
- **Edit-count threshold (MC-6).** A command whose batch would exceed a
  configurable threshold (default *(speculative)* 10 000 edits, i.e. cursor
  count × per-cursor edits) **prompts** before executing — a server→client
  `Prompt` request (DESIGN §3.4, §6). Declined → no-op, pending cleared. This
  guards "select all, multi-cursor, paste a megabyte."
- **Cancellation**: a demoted multi-cursor command (one that yields, e.g. an
  LSP-backed operator) is cancelled by `C-g` like any coroutine — simply not
  resumed; its gathered-but-unapplied edits never reach `apply` (§4.2).

## 11. Open decisions / deferred

- **MC-1 union-merge** of overlapping selections (vs identical-only).
- **MC-2 coalesce-vs-drop** for overlapping operator regions (kakoune union).
- **MC-5 register slot model** — exact join/fallback rules; named vs numbered.
- **MC-6 threshold** value and whether it counts edits, cursors, or bytes.
- **Cursor creation/structural motions** — partly landed in **Slice C-3a**
  (`runtime/core/cursors.lua`: `add_below`/`add_above`, `select_all_matches`,
  `keep_primary`) over the selection API (`view:set_selections`/`:extend`/
  `:collapse_selections`). Still open: `cursor per line in selection`, and a Rust
  regex-search primitive (`select_all_matches` is a pure-Lua plain-text scan for
  now).
- **BlockWise** (rectangular) editing semantics — resolved **Slice D-5,
  2026-07-06** (keymap §9.3): a block is *decomposed into one char-wise
  selection per row*, and those selections are the view's cursors — the
  multiple-cursor thesis applied to its motivating case, so operators,
  slotwise registers, undo, and rendering all work unchanged. `kind =
  BlockWise` stays reserved but no cursor carries it; the visual-block state
  machine is vim-package policy over a neutral `block_selections` decomposer.
- **`.` repeat** — landed in **Slice C-3b** (vim package): a `replay(ctx)`
  closure replayed per *current* cursor (so `.` fans out to every caret). Insert
  text is **accumulated as typed** during the session (position-independent, so a
  sibling cursor's edit never corrupts it) and replayed at all cursors. Open:
  repeating *visual* operations, and a count that changes the cursor count
  mid-replay.

## 12. Test checklist (maps to invariants)

Property tests (extend the existing `iota-core` suite):
- Cursor-set never points outside the buffer after arbitrary edit batches.
- N multi-cursor edit-commands then N undos restore text **and** the full
  acting cursor set (count, primary, kinds) — the §6 invariant.
- `normalize` is idempotent and preserves primary identity.

Unit / Lua-level (land with Slice C):
- `3dw` × 5 cursors deletes 3 words at each (count per cursor, §3).
- Overlapping `diw` from two carets in one word: one edits, one no-ops, both
  survive (MC-2).
- Multi-cursor delete then `normalize` merges coincident carets and shrinks the
  set; undo restores the pre-merge set (§5.2, §6).
- Operator-pending is per-view: view A mid-`d` while view B inserts (keymap §4).
- Yank N → paste N (slotwise) and paste 1 (joined) (MC-5).
