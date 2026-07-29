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

> **Update 2026-06-30:** the walking skeleton now exists (see below). The
> snapshot above describes the 2026-06-28 audit state and is kept for context.

The Phase 1 **walking skeleton** (protocol → debug client → dispatch loop →
view) did **not** exist at audit time. It does now: `iota-protocol` carries the
message catalog + `ViewDelta` + an in-process transport; `iota-client` is a
`Client` with a per-view state cache; `iota-server` runs a synchronous
`serve(editor, transport)` loop translating wire ids ↔ core ids and applying
input through `Editor::edit` (D6); `iota-debug-client` is a crude line REPL; and
the root `iota` binary wires both ends in-process. `cargo run` lets you type
into a buffer, watch it render through the protocol, move the caret, and save —
decision #17's milestone. Input interpretation is a hardcoded Rust placeholder
for the Lua dispatcher (D7).

## Decisions

### D1 — Internal offsets: **byte offsets** (LARGELY RESOLVED 2026-06-28; property tests pending)

`DESIGN.md` §2.2: "Positions are byte offsets internally." The code formerly
used **char offsets** throughout. Refactored to byte offsets (commit landing
D1–D3 together). Byte offsets are the universal currency later subsystems
assume (tree-sitter spans, LSP after one UTF-16 conversion confined to
`iota-lsp`, the protocol `ViewDelta` column model).

- [x] `Buffer`: byte-offset public API; `ropey` char conversion confined to
      `RopeyStore`. Off-boundary offsets raise `Error::NotCharBoundary`.
- [x] `Cursor`/`Selection`/`Region`: byte offsets (positions were already
      `usize`; semantics + docs updated, validated through `Buffer`).
- [x] `Edit`/`EditOp`: byte offsets (moved to `crate::edit`).
- [x] Lua `BufferHandle`: `len_bytes`, `byte_to_line`, `byte_to_line_col`,
      `line_col_to_byte`, `line_to_byte`, `char_at(byte)`; tests updated.
- [x] Line/col semantics: columns are **byte** columns internally.
- [ ] Property test: byte/char round-trips and boundary rejection (still
      example-based; folds into the D4 mark property tests).

### D2 — `TextStore` abstraction (RESOLVED 2026-06-28)

`DESIGN.md` §2.2 / decision #10: `Buffer` text sits behind a `TextStore` trait
so a CRDT backend can replace `ropey` without touching the Lua API.

- [x] `trait TextStore` (`crates/iota-core/textstore.rs`) with `RopeyStore` as
      the only impl; `Buffer` holds `Box<dyn TextStore>`. Normalization,
      versioning, and overlap resolution live in `Buffer`, not the store, so
      they are written once rather than per backend.
- [x] The trait grew its first snapshot primitive 2026-07-10 (Slice AL-1,
      `docs/async-loop.md` AL1-6): `clone_box` — a cheap structural clone
      backing background parsing (`Buffer::snapshot_store`). A future CRDT
      store must satisfy it cheaply too; the contract is on the trait doc.

### D3 — Batch apply, `AppliedEdits`, version counter (RESOLVED 2026-06-28)

`DESIGN.md` §2.2–2.3 and invariant #3: a single code path where every applied
**batch** increments the version once and reports canonical-order changes that
later feed marks + undo + tree-sitter + protocol.

- [x] Monotonic `u64` version on `Buffer`, bumped once per non-empty batch.
- [x] `Buffer::apply(&[EditOp]) -> Result<AppliedEdits>` with whole-batch
      validation, reverse-positional normalization, and overlap-drop (§3.4).
- [x] `AppliedEdits { version, changes, dropped }`; `insert`/`delete` are thin
      wrappers over `apply`.
- [ ] Not yet wired to undo recording or mark remapping — that is D4/D6, which
      consume `AppliedEdits`.

### D4 — Marks (LARGELY RESOLVED 2026-06-28; cursor rebuild moved to D5)

`DESIGN.md` §4.3 / §3.1: marks are Rust-side positions remapped on every
applied batch, underpinning cursors, saved positions, demoted-coroutine
captures, and scroll anchors.

- [x] Per-buffer mark store (`crates/iota-core/mark.rs`) with before/after
      bias; remapped from D3's `AppliedEdits.changes` inside `Buffer::apply`.
      `Buffer` exposes `create_mark`/`mark_offset`/`set_mark`/`remove_mark`.
- [x] Property test: marks never dangle after arbitrary edits (invariant #5) —
      a deterministic LCG fuzz over insert/delete with multibyte text asserts
      every mark stays in bounds and on a character boundary.
- [x] Rebuild `Cursor` on marks — done in D5 (cursors are mark pairs).
- [ ] Perf: remap is O(marks × changes); an offset-ordered index would make it
      O(marks affected). Deferred (DESIGN §4.3) — correctness first.
- [ ] Consider migrating the invariant test to `proptest` for shrinking (the
      deterministic LCG covers the invariant today without a new dependency).

### D5 — View / Workspace / Client entities (LARGELY RESOLVED 2026-06-28; clients deferred to Phase 4)

`DESIGN.md` §2.1: `Editor` owns `workspaces`, `buffers`, `views`, `clients`,
and a `buffer_views` reverse index. **Cursors live in views** (decision #4).

- [x] `View` (`crates/iota-core/view.rs`): viewport into one `BufferId` + an
      ordered cursor set with a primary + a scroll position. Cursor add/remove/
      collapse/normalize manage the backing marks; `release` frees them.
- [x] `Cursor` rebuilt on marks (`crates/iota-core/cursor.rs`): `(anchor: Mark,
      head: Mark, kind)` resolving against the buffer. Cursors remap for free
      across edits from any view — covered by `edit_remaps_cursors_in_all_views`.
- [x] `Workspace` (`crates/iota-core/workspace.rs`): root + buffer membership;
      plural API with one implicit default. `#[ignore]`d two-workspace test
      present (un-ignore when settings resolution lands, Phase 3/11).
- [x] `EditorState` → `Editor` (`crates/iota-core/editor.rs`): owns buffers,
      views, workspaces, and the `buffer_views` reverse index; created buffers
      join the default workspace; `iota-lua` updated to the new name.
- [ ] `view-local highlights` / soft-wrap state on `View` — deferred to their
      feature phases (search highlights Phase 7, soft-wrap with the TUI).
- [ ] Shared-view attachment (mirroring, §3.2) and view GC after a grace period
      with cursor snapshotting (§3.2 / Phase 11) — deferred.
- [ ] `ClientConn` / `clients` — deferred to Phase 4, when the protocol exists
      and there is something concrete for a client to be.
- [ ] Scroll anchor is a plain byte offset; revisit as a mark-backed anchor
      when the TUI needs stable scroll across edits.

### D6 — Undo carries cursor/view state + buffer wiring (RESOLVED 2026-07-03; boundary policy landed as Slice D-2)

`DESIGN.md` §7 / decision #16: undo nodes store the acting `ViewId` and the
acting view's full cursor state (before/after); the default boundary policy is
per-command with self-insert coalescing (break on motion, non-insert command,
or 2s idle). The tree primitive carries cursor/view state and is wired
through `Buffer` into the batch-apply path; the boundary mechanism/policy
split landed 2026-07-03 (see the last checkbox).

- [x] Store acting `ViewId` + cursor-set before/after on each node
      (`undo::UndoCursors`, stamped via `Buffer::stamp_undo_cursors`).
- [x] Wire undo recording into the batch-apply path (D3): `Buffer::apply`
      records into the undo tree's pending group through the shared
      `commit_changes_to_store` (the same path undo/redo replay uses →
      invariant #3). `Buffer` exposes
      `commit_undo`/`undo`/`redo`/`can_undo`/`can_redo`.
- [x] `Editor::transact`/`edit`/`undo`/`redo`: a transaction snapshots the
      acting view's cursors, commits one node, and stamps before/after; undo
      restores the *acting* view recorded on the node (not necessarily the
      invoking view), while other views follow via marks. `View::snapshot`/
      `restore` and `Cursor::from_resolved` rebuild cursors from a
      `CursorSnapshot`.
- [x] Property test: N edits + N undos restores text *and* acting cursors,
      including caret jumps marks can't reconstruct (invariant #4,
      `editor::tests::undo_restores_text_and_acting_cursors`); plus redo
      restores post-edit cursors and the acting-view-vs-invoking-view case.
- [x] Default boundary policy (per-command + self-insert coalescing + 2s
      idle), landed 2026-07-03 (keymap Slice D-2). **Deviation from the
      speculative `undo.boundary()` shape, now reconciled in `DESIGN.md`
      §7:** the mechanism is Rust, the policy Lua. `Editor::transact` gained
      a pending-group model — `transact` (boundary; commits before and
      after), `transact_coalescing(idle)` (joins the group; breaks lazily on
      idle or a foreign acting view), and per-buffer holds
      (`begin_undo_group`/`end_undo_group`) that meld any transactions into
      one node. The pending group carries merged cursor metadata (first
      `before`, last `after`) stamped at commit — including the auto-commit
      inside undo/redo, fixing the read-then-navigate cursor ordering that
      coalescing would have broken. Cursor-mutating view methods break an
      unheld group (motion breaks coalescing); `view:undo_boundary()`
      forces a break even under a hold. Lua surface:
      `view:insert(text, { coalesce = true | ms })`, `view:undo()`,
      `view:redo()`, `view:undo_boundary()`,
      `view:begin_undo_group()`/`end_undo_group()`. Policy layer: base
      coalesces self-inserts and binds `C-z`/`C-y`; vim wraps insert
      sessions, change-operator+insert, counted `x`, and `.`-replay in
      groups, splits on arrow-in-insert, and binds `u`/`C-r`.

### D7 — Yield-demotion command model (RESOLVED 2026-07-10; E_STALE landed 2026-07-02; attribution + wake closed by Slice AL-1)

`DESIGN.md` §4.2: every command runs in a fresh Lua coroutine; completing
without yielding = interactive; yielding = demoted to background, resumed on
the main thread between keystrokes; stale raw offsets raise `E_STALE`;
`buffer:transact(fn)` forbids yields in the apply segment. The
`Dispatcher` (`crates/iota-lua/command.rs`) now implements this model on top of
the existing `Scheduler`.

- [x] Command dispatcher: `iota.command.define(name, fn)` registers; `dispatch`
      runs the command in a fresh coroutine resumed synchronously, returning
      `Completed` (no yield) or `Demoted(id)` (yielded). `pump`/`pump_blocking`
      resume parked commands on the main thread when their effect completes;
      `cancel`/`cancel_all` drop coroutines and signal their jobs (C-g).
- [x] Lua-state threading reconciled with §9 via **yield-as-effect**: async
      primitives are pure-Lua shims (`iota.async.sleep`/`echo`) that
      `coroutine.yield` an effect table. The dispatcher spawns only the Rust
      future on the `Scheduler`; the result returns over a `crossbeam` channel
      and the *main thread* resumes the coroutine. Lua never runs off-thread;
      only inert data crosses. (The previous `mlua`-async-on-tokio path in
      `runtime.rs::load_buffer` remains for now and should migrate to an effect.)
- [x] The two structural gaps this model carried since D7 closed 2026-07-10
      (Slice AL-1, `docs/async-loop.md`): completions now *wake* the serve
      loop (a doorbell into the merged event channel — previously a resumed
      command waited for the next unrelated input), and every Lua segment
      drains its effects/requests to the segment's *owner* (previously the
      drain-triggering "acting" connection — wrong for scheduler resumes,
      absent entirely on the timeout branch). `load_buffer`'s mlua-async wart
      and the synchronous `ViewHandle:save` stopgap remain, queued as the
      AL-2 file-IO-effect candidate in the project plan. *(Both closed
      2026-07-10, Slice AL-2, `docs/async-loop.md` §8: file IO is an `io`
      yield effect — staged payloads, version-gated save commit, bounded
      write-drain on server stop — and the mlua-async mechanism is deleted,
      its feature flag included. One suspension mechanism remains.)*
- [x] `buffer:transact(fn)` (yield-forbidden apply segment): runs `fn` in a
      child coroutine and rejects a yield as an error. Tested with the
      *gather async, apply sync* idiom (`iota.async.echo` then `transact`).
- [x] `E_STALE` enforcement on raw offsets vs buffer version (2026-07-02,
      keymap Slice D-1). **Deviation from the original §4.2 wording, now
      reconciled in `DESIGN.md`:** per-position version-tagged userdata was
      rejected (a userdata allocation + boundary crossing per position on the
      hottest paths; breaks plain-integer arithmetic). Enforcement is **per
      resumed command** instead: parking records every buffer's version
      (`stale::park_observations`, carried forward across re-parks so
      unacknowledged foreign edits stay stale); resuming installs a
      `StaleGuard` in `app_data` for exactly that segment; every positional
      Lua API (offset/range/line-index argument on `BufferHandle`/`ViewHandle`)
      raises `E_STALE` on a version mismatch. Re-sync ("bless") on: a mutation
      that passed its own check, `mark:position()`, `view:cursors()`, and the
      `buffer:sync()` escape hatch (replaces the speculative
      `pos:revalidate()`/`buffer:at_version(v)`). `buffer:version()` and the
      mark surface (`buffer:create_mark(offset, bias?)` → `mark:position()`/
      `mark:free()`) are now exposed to Lua. Interactive commands never see a
      guard (one absent-`app_data` lookup per positional call).
- [x] §8 keymap / state / mode resolution — **Slices A + B landed** (2026-06-30).
      Slice A (ownership inversion): `iota-server` holds a `LuaRuntime` (owning
      the `Editor` in `app_data`) + `Dispatcher`; input flows
      `KeyEvent → key_token (server) → InputRouter → walk (Lua) →
      dispatch_function (D7 coroutine)`. `ViewHandle` editing surface, baseline
      states, default bindings, and an `iota.status`/`iota.message` UI-effect
      channel live in `iota-lua`; the hardcoded `dispatch.rs` is **deleted**.
      Slice B (resolution machine): the `InputRouter` (`iota-lua/keymap.rs`)
      owns per-view pending tokens, count prefixes, and the ambiguity timeout;
      `iota.keymap.walk` does the multi-token trie walk with `when`/fallthrough.
      Timeout is a `recv_deadline` deadline + re-walk, **not** the §7
      scheduler/generation timer (the sync loop can't be woken by a background
      timer; re-walking removes the staleness problem).
      Slice C core: operators/motions/text objects. Operators are pure Lua
      returning edit data; `view:apply_operator(edits, carets)` applies the
      per-cursor batch in one `Editor::transact` (one undo node), realizing
      `docs/multiple-cursor-semantics.md` §4.1. `operator-pending` is a real
      per-view state; `d`/`c` + `w/b/e/h/l/0/$` + `iw/aw` + `dd`/`cc` linewise;
      count composes (`3d2w`).
      Slice C-2: server-global register store (`iota-lua/register.rs`, multi-slot
      + linewise, MC-5); `y` operator; `d`/`c` cut into the register via a
      `collect` hook; `p`/`P` paste.
      Slice C-3a: the Lua **selection API** (`view:set_selections`/`:extend`/
      `:collapse_selections`/`:set_primary`; `cursors()` exposes
      `anchor`/`head`/`kind`/`primary`); multi-cursor self-insert + delete (one
      batch/undo node); neutral cursor-creation tools (`runtime/core/cursors.lua`);
      vim **visual** mode. Selections are half-open (head is a boundary); a
      package owns inclusivity (vim's `v` grows the head). Object→verb is proven
      with no vim (`selection_first_delete_via_public_api`).
      Slice C-3b: `.`-repeat — a per-view `replay(ctx)` closure (operator +
      region-builder + count, plus insert text accumulated as it is typed and
      finalized on `<esc>`), replayed per current cursor; yank excluded; pure-Lua in
      the vim package (zero new Rust; core gained only the neutral `region_*`
      builders). See `docs/keymap-state-mode.md` §9.1, §11, §13.
      **Paradigm neutrality** is now a standing constraint
      (`docs/keymap-state-mode.md` §13): the engine + defaults must let users
      build vim/emacs/kakoune/helix keymaps without patching Rust and without a
      strong default preference. Fixed: per-state `timeout = false` (emacs
      prefixes never expire); and the **vim-in-default** deviation — the standard
      Lua is now real `.lua` files under `runtime/` (embedded via `include_str!`)
      split `core` (neutral toolbox) / `base` (minimal modeless default) / `vim`
      (opt-in package); `keymap::install` is provably neutral
      (`baseline_default_is_neutral`), the demo binary opts into vim. The Lua
      **selection API** deviation is now **resolved** (C-3a): selection-first
      (kakoune/helix) verbs are buildable with no Rust patch. The `C-g` half of
      the last tracked deviation is **resolved** (2026-07-29, slice CG-2):
      global cancel landed Lua-driven per the constraint — the key lives in
      Lua keymaps (base global, commandline/search local), the `cancel`
      command is core Lua, and Rust owns only the `iota.cancel_pending()`
      sweep primitive (`docs/async-loop.md` §9). Remaining tracked deviation:
      registers must stay Lua-driven.
- [x] The D6 undo-boundary policy (per-command + coalescing + idle) landed
      2026-07-03 as keymap Slice D-2 — see the last D6 checkbox for the
      as-built shape.

### D8 — Lua error convention (RESOLVED 2026-06-30)

`DESIGN.md` §9: programmer errors **raise**; environmental failures return
`nil, err` where `err` is a table `{ code, message, ... }`.

- [x] `crates/iota-lua/error.rs` now has two paths: `LuaResultExt::to_lua`
      (raise — used by edits and position conversions, which only fail as
      programmer bugs) and `LuaOutcomeExt::into_outcome` (the §9 convention).
- [x] `into_outcome` classifies a `CoreError`: `Io`, `NoFilePath`,
      `LossyLoadNotAcknowledged` are environmental → `nil, { code, message }`
      (codes `ENOENT`/`EACCES`/`EEXIST`/`EIO`, `NO_FILE_PATH`, `LOSSY_LOAD`);
      every offset/boundary/range/index/handle error raises. The match is
      exhaustive, so a new core variant forces a classification decision.
- [x] `iota.load_buffer` and `buffer:save` use the convention (save returns
      `true` on success); `buffer:insert`/`delete`/position ops keep raising.
      Tests updated to `local ok, err = ...; err.code == ...`, plus a
      missing-file `ENOENT` case.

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
- [x] `iota-client` and `iota-debug-client` crates now exist (2026-06-30), plus
      the `iota-protocol` transport seam and the `iota-server` serve loop; the
      root `iota` binary hosts the in-process skeleton. Boundary check passes
      (clients depend only on protocol/client, verified literally and via
      `cargo tree`).
- [x] Syntax highlighting landed 2026-07-06 (Slice TS-3,
      `docs/treesitter.md` §6). Divergence from `DESIGN.md` §12, stated
      plainly like TS-1's sync parse: the design describes *background-domain*
      highlighting; v1 computes span tables synchronously at render, seeded
      by the same damage the renderer drains plus tree-sitter
      `changed_ranges`. The seam is built for the move (version-stamped
      caches, damage in/damage out); relocating the computation changes its
      call site, not its consumers. Revisit with the async server loop
      (Phase 4/5). No protocol changes were needed — the D-3 styled-span
      types carry it.
- [x] Structural navigation landed 2026-07-06 (Slice TS-4,
      `docs/treesitter.md` §7). One shape divergence from `DESIGN.md` §12,
      which sketches "a Rust-backed tree cursor exposed as userdata": what
      shipped is retained *node handles* — immutable
      `(buffer, epoch, version, path)` re-derivation recipes with named-node
      navigation methods — not a mutable cursor object, and bulk *search*
      stays on the TS-2 query path (N-5: per-node boundary crossings stay
      forbidden). The staleness contract is as designed: `E_STALE` after any
      edit/detach/re-attach, same discipline as D-1 raw offsets.
- [x] Tree-sitter indentation landed 2026-07-06 (Slice TS-5,
      `docs/treesitter.md` §8). One acknowledged divergence: `DESIGN.md`
      sketches `indent_width` living in the *settings hierarchy*
      (global → workspace → mode → buffer-local), which has no engine yet;
      what shipped is a flat `iota.syntax.indent_units[lang]` policy table
      (IN-5), the same override surface as `capture_groups`/`theme`.
      Re-home it under settings when that layer lands (Phase 3/11) — a data
      move, not an API change.
- [x] Damaged-line `ViewDelta` emission landed 2026-07-03 (Slice D-3). Damage
      is tracked in `iota-core` on the buffer's single mutation path (so
      undo/redo damage like forward edits): non-structural edits damage their
      line, structural (newline-count-changing) edits damage from their line
      to the end. The server keeps per-view `RenderState` and sends a
      `ViewSnapshot` on first render/resize/scroll, otherwise a delta of the
      damage clamped to the viewport — possibly line-less (cursor-only).
      `ViewDelta` gained a `truncate` line count so the client's sparse cache
      evicts tail lines when the buffer shrinks. The small-delta invariant
      (§6.3 — one char → one line, < 512 bytes; actual ~44) is a server test.
- [ ] Skeleton sync point is "block until the next render message
      (`ViewSnapshot`/`ViewDelta`)"; replace with versioned-state sync when
      the server goes async (D7/Phase 4).
- [ ] Property-based tests (buffer/undo/marks) and the `#[ignore]`d
      two-workspace settings test are absent (Phase 1). ~~Golden-message
      corpus~~ — landed 2026-07-03 (`iota-protocol/tests/golden.rs`, hex-pinned
      encode+decode; grew to 33 pins by the freeze). **The contract is live**:
      Phase 5 closed 2026-07-09 (Slice G-5), protocol 1.0-beta, corpus armed
      via `GOLDEN_CORPUS_DIGEST` in `version.rs`.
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
