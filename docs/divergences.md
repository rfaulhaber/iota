# Code ↔ DESIGN.md Divergences and Decisions

> **Status: living document (opened 2026-06-28).** Records where the
> implementation currently disagrees with `DESIGN.md`, the decision taken for
> each, and the remediation needed. `DESIGN.md` remains authoritative on
> technical detail; entries here are either (a) decisions to bring code into
> line with the design, (b) decisions to amend the design, or (c) open items.
> When an item is resolved in both code and design, delete it from this file.

This file exists because a 2026-06-28 audit found that the built code (the
`iota-core` data layer + an `iota-lua` binding) is high quality but diverges
from the canonical design in several structural ways, and the divergences are
cheapest to resolve now, before more code stacks on top.

## Snapshot of what exists (2026-06-28)

- `iota-core`: `buffer`, `cursor`, `region`, `undo` (tree), `encoding`, `io`
  (async atomic save/load), `editor` (slotmap of buffers only), `error`.
- `iota-lua`: `runtime` (Lua 5.4 VM + `iota` global), `buffer` (userdata
  handle), `scheduler` (tokio job spawner with cancellation), `task`, `error`.
- `iota-protocol`, `iota-server`, `iota-tui`: stubs. No `iota-client` /
  `iota-debug-client` crates yet.
- 175 passing tests, clippy-clean under workspace lints, builds on edition 2024
  with `mlua` `lua54`.

The Phase 1 **walking skeleton** (protocol → debug client → dispatch loop →
view) does **not** exist. The work done is the bottom layer of the
architecture, not a vertical slice.

## Decisions

### D1 — Internal offsets: **byte offsets** (DECIDED 2026-06-28: align code to design)

`DESIGN.md` §2.2: "Positions are byte offsets internally." The code uses
**char offsets** throughout: `Buffer` (insert/delete/slice/char_at and all
line/col conversion), `Cursor`/`Selection` positions, `Region`, and
`undo::Edit { pos, text }`.

**Decision:** refactor the core to byte offsets to match the design. Byte
offsets are the universal currency the later subsystems already assume
(tree-sitter spans, LSP after one UTF-16 conversion confined to `iota-lsp`,
the protocol `ViewDelta` column model). Char offsets are simpler against
`ropey` but force char↔byte conversions at every backend edge later.

**Remediation (a focused, mostly-mechanical refactor):**
- [ ] `Buffer`: switch the public API to byte offsets; use `ropey`'s
      `byte_to_char`/`char_to_byte` only at the rope boundary. Keep validation
      on UTF-8 char boundaries (inserting/deleting mid-codepoint must error).
- [ ] `Cursor`/`Selection`/`Region`: byte offsets.
- [ ] `undo::Edit`: byte offsets.
- [ ] Update the Lua `BufferHandle` methods and their docs/tests (the Lua API
      is byte-offset too; document `[bytes]` in the eventual stdlib doc).
- [ ] Re-state line/col semantics: columns are byte columns internally; Lua
      may expose char or grapheme columns, but that conversion is explicit.
- [ ] Property test: byte/char round-trips and boundary-rejection.

### D2 — `TextStore` abstraction (OPEN: align code to design)

`DESIGN.md` §2.2 / decision #10: `Buffer` text must sit behind a `TextStore`
trait so a CRDT backend can replace `ropey` without touching the Lua API.
Current `Buffer` is hardwired to `ropey::Rope`.

- [ ] Introduce `trait TextStore` with `RopeyStore` as the only impl; move the
      rope behind it. Best folded into the D1 refactor (both rewrite `Buffer`'s
      internals). `apply(&[Edit]) -> AppliedEdits` is the key method (see D3).

### D3 — Batch apply, `AppliedEdits`, version counter (OPEN: align code to design)

`DESIGN.md` §2.2–2.3 and invariant #3 require a single code path where every
applied **batch** of edits: increments the buffer version once, returns
canonical-order deltas, and feeds mark remapping + undo + (later) tree-sitter +
protocol from one source of truth. Current `Buffer` only has single
`insert`/`delete`, no version counter, no batch normalization, no
`AppliedEdits`.

- [ ] Add a monotonic `u64` version to `Buffer`, bumped once per applied batch.
- [ ] `apply(&[Edit])` with reverse-positional normalization (§3.4); single
      edits are a batch of one.
- [ ] Return `AppliedEdits` (canonical deltas + new version).

### D4 — Marks (OPEN: align code to design)

`DESIGN.md` §4.3 / §3.1: cursors are `(anchor: Mark, head: Mark)`; marks are
Rust-side positions remapped on every applied batch, and underpin cursors,
saved positions, demoted-coroutine captures, and scroll anchors. **No mark
system exists.** `Cursor` is a bare `usize` position + optional `usize` anchor.

- [ ] Per-buffer ordered mark store with before/after bias; O(marks affected)
      remap per batch (driven by D3's `AppliedEdits`).
- [ ] Rebuild `Cursor` on marks.
- [ ] Property test: marks never dangle after arbitrary edits (invariant #5).

### D5 — View / Workspace / Client entities (OPEN: align code to design)

`DESIGN.md` §2.1: `Editor` owns `workspaces`, `buffers`, `views`, `clients`,
and a `buffer_views` reverse index. **Cursors live in views** (decision #4).
Current `EditorState` owns only `buffers`; there is no `View`, so the
cursor/view ownership model has nowhere to live.

- [ ] Add `View` (viewport into one `BufferId` + cursor list + scroll +
      view-local highlights). Cursors move from "floating" into views.
- [ ] Add `Workspace` (settings scope + buffer membership) — plural API from
      Phase 1 even with one implicit instance.
- [ ] Add `ClientConn` when the protocol lands (Phase 1 skeleton / Phase 4).
- [ ] Rename `EditorState` → `Editor` per the design, or document the alias.

### D6 — Undo carries cursor/view state + boundary policy + buffer wiring (OPEN)

`DESIGN.md` §7 / decision #16: undo nodes store the acting `ViewId` and the
acting view's full cursor state (before/after); the default boundary policy is
per-command with self-insert coalescing (break on motion, non-insert command,
or 2s idle). Current `UndoTree` is a solid tree primitive but stores **no
cursor/view state**, has **no boundary policy** (granularity is "caller calls
`commit()`"), and is **not wired to `Buffer`** — editing records nothing.

- [ ] Store acting `ViewId` + cursor-set before/after on each node.
- [ ] Wire undo recording into the batch-apply path (D3).
- [ ] Implement the default boundary policy in Lua over an
      `undo.boundary()` primitive; depends on the command dispatcher existing.
- [ ] Property test: N edits + N undos restores text *and* acting cursors
      (invariant #4).

### D7 — Yield-demotion command model (OPEN: align code to design)

`DESIGN.md` §4.2: every command runs in a fresh Lua coroutine; completing
without yielding = interactive; yielding = demoted to background, resumed on
the main thread between keystrokes; stale raw offsets raise `E_STALE`;
`buffer:transact(fn)` forbids yields in the apply segment. The current
`Scheduler` is a reasonable generic tokio job-spawner (cancellation tokens,
RAII cleanup, error sink) but is **not** this model, and async Lua currently
runs via `mlua`'s async on tokio workers — in tension with §9's "one Lua
state, owned by the main thread; background tasks never touch it."

- [ ] Build the command dispatcher: fresh coroutine per command, demote on
      first yield, resume on the main thread.
- [ ] `E_STALE` enforcement on raw offsets vs buffer version (needs D3).
- [ ] `buffer:transact` (yield-forbidden apply segment).
- [ ] Reconcile Lua-state threading with §9 (Lua on main thread; Rust async
      results cross back via the scheduler, not by running Lua off-thread).

### D8 — Lua error convention (OPEN: align code to design)

`DESIGN.md` §9: programmer errors **raise**; environmental failures return
`nil, err` where `err` is a table `{ code, message, ... }`. Current binding
converts everything to `mlua::Error::external` (always raises; stringly typed).

- [ ] Introduce the `{ code, message }` table convention for environmental
      failures (file missing, etc.); keep raising for programmer errors.

## Smaller items / cleanup

- [x] CI was red: `cargo clippy --workspace --all-targets -D warnings` failed
      (test `unwrap`s + style lints). Fixed 2026-06-28.
- [x] Lint inheritance was inconsistent: only root + `iota-core` had
      `[lints] workspace = true`. Added to `iota-lua`, `iota-protocol`,
      `iota-server`, `iota-tui` (2026-06-28).
- [x] `disallowed_methods = "deny"` was missing from `[workspace.lints.clippy]`,
      making the `fs_err`/no-blocking method bans in `clippy.toml` inert. Added.
- [x] Added a CI protocol-boundary check (invariant #1/#2): client crates must
      not depend on `iota-core`.
- [x] Removed obsolete `todo.org` (the superseded v1 plan) and the root-crate
      `add()`/hello-world template cruft; rewrote the template README.
- [ ] `iota-client` and `iota-debug-client` crates do not exist yet (Phase 1).
- [ ] Property-based tests (buffer/undo/marks), the `#[ignore]`d two-workspace
      settings test, and the golden-message corpus are all absent (Phase 1).
- [ ] Consider making the workspace **virtual** (no root package). Deferred:
      `flake.nix` derives `pname`/`version` from the root `Cargo.toml`
      `[package]`, so this requires a coordinated flake change.
- [ ] `luajit-src` compiles as a transitive build-dep of `mlua-sys`'s default
      feature; the active backend is `lua54`. Harmless, noted for clarity.

## Phase 0 deliverables (still outstanding)

- [ ] `docs/multiple-cursor-semantics.md`
- [ ] `docs/reference-extension.md`
- [ ] `docs/lua-stdlib-design.md`
- [ ] Name go/no-go decision (before the repo is public)
- [x] Delete `iota.txt` / `iota-features.txt` (already absent from the repo)
</content>
