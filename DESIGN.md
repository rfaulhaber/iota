# DESIGN.md — Iota Detailed Technical Design

> **Document status: CANONICAL (2026-06).** Companion to `CLAUDE.md`. This
> document is authoritative on technical detail; `CLAUDE.md` is authoritative
> on scope and policy. Supersedes `iota.txt` and `iota-features.txt`.

## 1. Purpose and Scope

This document specifies the design at the level of detail needed to write
Phase 1–5 code without re-deriving decisions. It covers the data model, the
execution pipeline, the two-domain semantics, the protocol, and the Lua API
conventions. Later-phase subsystems (tree-sitter, LSP) are sketched only to
the depth needed to keep earlier phases compatible with them.

## 2. Data Model

### 2.1 Entities and Ownership

The server owns a single `Editor` struct containing all state. There is no
global mutable state outside it.

```rust
pub struct Editor {
    workspaces: SlotMap<WorkspaceId, Workspace>,
    buffers:    SlotMap<BufferId, Buffer>,
    views:      SlotMap<ViewId, View>,
    clients:    SlotMap<ClientId, ClientConn>,
    buffer_views: HashMap<BufferId, HashSet<ViewId>>,   // reverse index
    // Lua runtime, scheduler, settings store, registers, etc.
}
```

- **Workspace** — a settings scope and a buffer membership set (root
  directory, environment, workspace-local modes/keybindings). Exactly one
  implicit workspace exists until Phase 11, but the API is plural from
  Phase 1 (see §10).
- **Buffer** — text (rope behind the abstraction layer, §2.2), undo tree,
  metadata (path, encoding, `lossy_load`, modified flag, version counter),
  attached modes, buffer-local settings, marks (§4.3). **Buffers do not own
  cursors.**
- **View** — a viewport into exactly one buffer plus all per-observation
  state: the **cursor list** (§3), scroll position, view-local search
  highlights, soft-wrap state. Views reference buffers by `BufferId` only.
- **ClientConn** — one protocol connection: its window layout (a tree of
  windows, each displaying a `ViewId`), negotiated protocol version,
  capabilities, and per-client UI state.

IDs are `slotmap` keys internally. On the wire they are opaque `u64`s
allocated per-connection epoch (protocol types never expose slotmap
internals; see Protocol Discipline, `CLAUDE.md`).

### 2.2 Buffer Abstraction Layer

```rust
pub trait TextStore: Send + Sync {
    fn len_bytes(&self) -> usize;
    fn len_lines(&self) -> usize;
    fn slice(&self, range: ByteRange) -> Cow<'_, str>;
    fn apply(&mut self, edits: &[Edit]) -> AppliedEdits;  // batch, normalized
    fn byte_to_position(&self, byte: usize) -> Position;
    fn position_to_byte(&self, pos: Position) -> usize;
    // ...
}
```

`RopeyStore` is the only Phase 1 implementation. The trait exists so a
CRDT-backed store can replace it without touching the Lua API. `apply` takes
a **batch** of edits and performs reverse-positional normalization internally
(§3.4) — single edits are a batch of one. It returns the applied deltas in
canonical order plus the new buffer version, which feeds mark remapping,
tree-sitter incremental parsing, undo recording, and protocol notifications
from one source of truth.

Positions are byte offsets internally. Line/column conversion happens at API
edges (Lua, protocol, LSP — note LSP's UTF-16 columns are converted in
`iota-lsp`, nowhere else).

### 2.3 Buffer Versioning

Every buffer carries a monotonically increasing `u64` version, incremented
once per applied batch. Versions are the universal staleness currency: marks,
demoted coroutines, tree-sitter trees, LSP `didChange` synchronization, and
protocol deltas all reference them.

## 3. Cursors, Views, and Clients

### 3.1 Cursor Model

A cursor is `(anchor: Mark, head: Mark, kind: CharWise|LineWise|BlockWise)`.
`head == anchor` means no selection. A view owns a non-empty ordered list of
cursors with one designated **primary**. Both ends are marks (§4.3), so
cursors remap automatically across edits made through *other* views.

### 3.2 Multi-Client Semantics

Cursors belong to views; views belong to the editor; clients attach windows
to views.

- **Default:** when a client opens a buffer, the server creates a fresh view.
  Two clients viewing the same buffer have independent cursors, scroll, and
  selections — like two Emacs windows sharing a buffer, each with its own
  point.
- **Shared views (mirroring):** a client may attach a window to an existing
  `ViewId` (explicit request). Both clients then see identical cursors and
  scroll — tmux-style pairing. Input from either client dispatches against
  the same view.
- Edits are buffer-level: every view of a buffer sees an edit immediately;
  non-acting views' cursors remap via marks.
- View lifecycle: a view with no attached windows is garbage-collected after
  a grace period (its cursor state is snapshotted into session persistence,
  Phase 11).

The keybinding dispatch context is always `(client, view)` — `when`
predicates can ask "which view, which buffer, which client capabilities."

### 3.3 Registers

Registers are **server-global** (shared across clients and views), matching
user expectation that "yank in one terminal, paste in the other" works in a
shared session. The system clipboard register is mediated by clients (the
server requests clipboard reads/writes from the focused client, since the
server may be headless).

### 3.4 Multi-Cursor Edit Normalization

Lua commands run once per cursor against a logical "before" snapshot, each
producing edit intentions. The Rust core collects intentions, sorts them in
reverse positional order, resolves overlaps (later-cursor edits that overlap
earlier ones are dropped with a warning — the conservative rule; the
semantics doc may refine this), and applies them as one batch with one undo
node. Counts apply per cursor (`3dw` with 5 cursors = each cursor deletes 3
words). `.` repeat replays per cursor. Operations whose resulting edit count
exceeds a configurable threshold prompt before executing.

The authoritative, exhaustive treatment — including undo interaction, LSP
policies, and degenerate cases — lives in
`docs/multiple-cursor-semantics.md` (Phase 0 deliverable).

## 4. Two-Domain Execution Model

### 4.1 Domains

- **Interactive domain:** the keystroke-to-screen pipeline. Runs
  synchronously on the main server thread. Budget: ≤1ms server-side per
  ordinary keystroke (dispatch + command + edit + notification encode),
  targeting ≤16ms end-to-end including client render.
- **Background domain:** everything else — highlighting, LSP, indexing,
  formatting, project search. Runs on the tokio runtime; results cross back
  via snapshot hand-off or versioned state (`CLAUDE.md`, Handoff section).

### 4.2 Yield Demotion

Every command invocation runs in a fresh Lua coroutine.

1. The dispatcher resumes the coroutine immediately, synchronously.
2. If it returns without yielding, the command was interactive. Its edits are
   in the current batch; notifications flush; done.
3. If it yields (any `iota.async.*` call, LSP call, process spawn, sleep,
   etc.), the coroutine is handed to the scheduler with: the buffer versions
   it has observed, a cancellation token, and its pending awaited operation.
   The keystroke pipeline returns immediately.
4. When the awaited operation completes, the scheduler resumes the coroutine
   on the main thread *between* keystrokes (never preempting one).

**Staleness rules for resumed code:**

- Positions captured before a yield must be marks; marks remap and remain
  valid. Raw byte offsets (and line indices) are plain Lua integers and
  cannot carry per-position version tags, so staleness is enforced **per
  resumed command**: when a demoted command parks, the dispatcher records
  every buffer's version; while the command runs after a resume, any
  positional API call (an offset, range, or line index argument) against a
  buffer whose version has advanced past the recorded one raises `E_STALE`.
  A command that never yields never pays for or trips the guard.
- A mutation that passed its own positional check refreshes the recorded
  version (the buffer was provably clean, so the post-edit version is the
  command's own doing), and acquiring a live position re-synchronizes the
  command with that buffer: reading a mark (`mark:position()`) or the cursor
  set (`view:cursors()`) accepts the buffer's current version, as does the
  explicit escape hatch `buffer:sync()`. Mark-based mutations that take no
  positional arguments (`view:insert` and friends) succeed regardless of
  staleness — marks remap, that is the point — but do **not**
  re-synchronize: they advance the version without validating any captured
  offset, so raw offsets held across them raise until re-derived.
  `buffer:version()` exposes the counter for manual checks. The guard is deliberately coarse: it catches the
  capture-offset → yield → use-offset error class; per-position soundness
  is what marks are for. (Version-tagged position userdata was considered
  and rejected — it would put a userdata allocation and boundary crossing
  on every position in the hottest Lua paths, and break plain-integer
  arithmetic that motions rely on.)
- If a command yields again, the recorded versions carry forward: edits the
  command never acknowledged stay stale across any number of park/resume
  cycles. Buffers created after the last park are treated as fresh.
- The recommended idiom is **gather async, apply sync**: all yielding work
  first, then a final non-yielding segment applies edits. The helper
  `buffer:transact(fn)` runs `fn` with yields forbidden (yield inside =
  error) so the apply segment is provably atomic. The staleness guard
  remains active inside `transact` — a stale offset in the apply segment
  raises there too.
- Cancellation: `C-g` drops pending coroutines (they are simply never
  resumed) and flips their cancellation tokens so Rust-side work exits at its
  next checkpoint.

### 4.3 Marks

A mark is a Rust-side position that the core remaps on every applied edit
batch (bias: before/after, configurable per mark). Marks are the foundation
for cursors, saved positions, demoted-coroutine captures, and view scroll
anchors. Mark maintenance is O(marks affected) per batch; marks live in a
per-buffer ordered structure to keep remapping cheap.

Lua surface: `buffer:create_mark(offset, bias?)` (bias `"before"`/`"after"`,
default `"before"`) returns a mark handle; `mark:position()` reads the
remapped offset (and re-synchronizes the staleness guard, §4.2);
`mark:free()` releases it. Marks are buffer resources freed explicitly, the
same convention cursors follow — a handle dropped without `free()` leaks its
mark until the buffer closes.

## 5. Command Execution Pipeline

```
client input ──notify──▶ server
  ▶ key parse (Rust)                          ~µs
  ▶ keymap resolution (Lua trie walk)         budget: ≤100µs typical
  ▶ command coroutine resume (Lua)            interactive commands ≤500µs
  ▶ edit batch apply (Rust)                   O(log n) rope ops
  ▶ undo record, mark remap, ts invalidate    same batch
  ▶ delta notifications encode + send         ≤200µs
client ──▶ render damage                      next frame
```

Keymap resolution details (trie, timeouts, counts, `when`, fallthrough) are
in §8. The pre-authorized contingencies if profiling shows the Lua segments
blowing budget (compiled tries, inlined hot commands, dual dispatch) are in
`CLAUDE.md`.

**Pending-input coalescing:** if input events queue faster than the pipeline
drains (key repeat, paste), self-insert events are coalesced into one batch
before notification encoding. Bracketed paste is mandatory client behavior
and arrives as a single `TextInput`, never as synthetic keystrokes.

## 6. Protocol

### 6.1 Shape

MessagePack-RPC over `interprocess` (Unix sockets / named pipes) or an
in-memory channel in-process. Both standard message kinds are used:

- **Notifications** for all steady-state flow: client→server input events,
  server→client state deltas.
- **Requests** (with ids) for: handshake/version negotiation, client-initiated
  queries (e.g., "resolve this command name"), server-initiated interactions
  (clipboard read, confirmation prompts when the client owns the modal UI
  affordance), and attach/detach of views.

### 6.2 Message Catalog (initial)

Client → Server (notifications unless noted):
`Hello` (request), `KeyEvent`, `MouseEvent`, `TextInput`, `Resize`,
`ViewportMoved` (client-driven scroll), `ExecuteCommand`, `AttachView`
(request), `DetachView`, `ClipboardData` (response), `Goodbye`.

Server → Client:
`HelloResult` (response), `ViewDelta`, `StatusUpdate`, `MessageAreaUpdate`,
`ModeChanged`, `CursorStyle`, `LayoutUpdate`, `DiagnosticsUpdate` (Phase 9),
`ClipboardRead`/`ClipboardWrite` (requests), `Prompt` (request), `Shutdown`.

### 6.3 ViewDelta: Render Granularity

The single most latency-sensitive message. Design rules, learned from
Neovim's UI-protocol history:

- Deltas are **per view**, scoped to the client-declared viewport, and
  **line-based**: a `ViewDelta` carries the buffer version it produces, a
  scroll operation (shift viewport by N lines) when applicable, a list of
  `(line_index, styled_spans)` replacements for damaged lines only, and a
  `truncate` line count when the buffer shrank (the client evicts cached
  lines at or beyond it — a sparse line cache can't otherwise learn that a
  tail line disappeared).
- Damage is tracked in the core, on the buffer's single mutation path, so
  undo/redo replays damage lines exactly like forward edits. Non-structural
  edits damage the line they touch; a structural edit (the newline count
  changes) damages from its line to the end of the buffer, since every
  following line shifts. Damage accumulates until a render consumes it.
- Styles are palette indices into a server-pushed style table
  (`StyleTableUpdate`), not inline color values — keeps per-keystroke
  messages small.
- Cursor positions ride in the same `ViewDelta` (atomic with the content they
  refer to — no cursor/content tearing).
- The protocol uses logical lines and grapheme-cluster columns. Nothing in
  the protocol assumes a character grid *cell* model beyond spans; a GUI
  client maps spans to pixels itself. The viewport is line-quantized on the
  wire, deliberately: smooth scrolling is client-side animation between
  discrete viewport states (GU-2, `docs/gui.md`), so no fractional scroll
  offset exists in the view model — pixel geometry is per-client (two
  mirrors at different fonts disagree on it) and stays on the client side
  of the boundary.
- Full-view snapshots exist (`ViewSnapshot`) for attach, resize, and recovery
  after a client reports a damage gap. The skeleton server also snapshots on
  scroll (a `scroll`-carrying delta is a later optimization) and otherwise
  sends exactly one delta per handled input — possibly line-less, carrying
  only cursors — so "one render message per input" stays the client's
  deterministic sync point.

A keystroke that inserts one character should produce a `ViewDelta` of one
damaged line, a few hundred bytes. This is a tested invariant (golden-message
corpus).

### 6.4 Versioning and Freeze

`Hello` negotiates `(protocol_major, protocol_minor)`. Until the end of
Phase 5 the protocol was unstable and breaking changes were expected — the
debug client and TUI are in-tree and updated atomically. **The freeze
happened 2026-07-09 at the close of Phase 5 (Slice G-5): the protocol is
1.0-beta.** Additive changes bump minor; breaking changes require major + a
compatibility window (waived until the first public release — the beta
qualifier; see `docs/protocol.md` "Versioning & freeze"). The golden-message
corpus (`crates/iota-protocol/tests/golden.rs`) pins the wire format, armed
by a corpus digest in `version.rs` that makes post-freeze pin edits a
deliberate two-file act.

### 6.5 Latency Accounting

Local IPC round trip (Unix socket, small message) is tens of microseconds —
negligible against the ≤16ms end-to-end budget. The budget is therefore spent
in Lua dispatch and client render, which is why those have their own budgets
(§5) and contingencies. **No client-side prediction/echo** is planned: local
round trips don't need it, and remote clients are explicitly outside the
latency guarantee (Non-Goals). If a remote-client story ever materializes,
prediction is a client-side feature and must not complicate the server.

## 7. Undo

- **Tree-structured.** Nodes contain: the edit batch (with inverses), the
  acting `ViewId`, and the acting view's full cursor state (the
  (anchor, head, kind) list) before and after.
- **Undo/redo scope is the buffer.** Any view may invoke undo on its buffer;
  the tree is shared. On undo, the *acting* view's cursors are restored from
  the node; all other views' cursors remap through the inverse edits like any
  other edit. (If the acting view no longer exists, the invoking view's
  primary cursor jumps to the edit site.)
- **Boundary mechanism vs. policy.** The Rust core provides the mechanism;
  packages express their paradigm's boundary policy in Lua over it
  (decision 16). Every `Editor` transaction merges its edits into the
  buffer's **pending undo group**; the grouping mode decides when the group
  commits as a node:
  - `Boundary` (default): commit any pending group first, then commit this
    transaction's edits as their own node — one command, one node.
  - `Coalesce { idle }`: join this transaction onto the pending group. The
    group breaks first only if it has been idle (no edit for the given
    duration, default 2s, checked lazily at the next edit — no timers) or
    if a *different view* drove the pending group.
  The pending group carries the acting view's cursor snapshots — `before`
  from the group's first transaction, `after` from its last — so a
  coalesced node undoes/redoes exactly like a single-command node.
- **Explicit groups.** `begin_undo_group` / `end_undo_group` hold a
  buffer's group open: while held, every transaction coalesces regardless
  of its requested mode and implicit breaks are suppressed. This is the
  primitive under vim's insert-session-as-one-node, a change operator
  melding with the insert that follows it, and `.`-repeat replaying as a
  single node. A hold is per buffer and records the holding view; a
  transaction from another view commits the held-so-far group and becomes
  its own node (the hold survives). Begin under an existing hold and end
  without one are no-ops — closures can wrap themselves defensively.
- **Cursor motion breaks coalescing** (decision 16): cursor-mutating view
  operations commit the pending group unless it is held. The explicit
  `view:undo_boundary()` *forces* a boundary, even under a hold (vim's
  arrow-key-in-insert undo split is exactly this, applied as vim-package
  policy).
- **Failed transactions**: edits a transaction applied before erroring stay
  in the pending group and commit at the next boundary; the transaction
  mechanism does not roll text back.
- **Lua surface**: `view:insert(text, { coalesce = true | ms })` opts into
  coalescing (`true` = the 2s default); `view:undo()` / `view:redo()`
  navigate; `view:undo_boundary()` forces a commit;
  `view:begin_undo_group()` / `view:end_undo_group()` hold/release. The
  neutral base package coalesces self-inserts (fallback, `<cr>`, `<tab>`,
  committed prefix text); vim layers session groups and `u` / `C-r` on top.
- Both vim-style branch navigation and emacs/undo-tree-style traversal are
  Lua policies over the same Rust primitive (walk operations on the tree).

## 8. States, Keymaps, Modes

### 8.1 Resolution Pipeline

For an input key in context `(client, view, buffer)`:

1. Determine active state (per-view state machine; states are view-scoped so
   one view can be in `insert` while another is in `normal`).
2. Collect candidate keymaps in priority order: state-local map, then active
   modes' maps by category priority (UI > completion > service > language),
   then base map.
3. Walk the trie with the pending key sequence. Prefix matches arm the
   ambiguity timeout (configurable; pending keys flush as-typed on expiry).
   Count digits accumulate per the active state's count rule.
4. On a full match, evaluate `when` (a pure Lua predicate receiving the
   dispatch context). On failure, **fall through** to the next candidate in
   priority order — predicates select between bindings, they don't swallow
   keys.
5. No match anywhere → state-defined fallback (e.g., `insert` state's
   fallback is self-insert; `normal`'s is a no-op + bell).

### 8.2 Operators, Motions, Text Objects

- A **motion** is a function `(cursor, count) -> region`.
- An **operator** is a function `(region, context) -> edits/effects`; entering
  an operator arms the operator-pending state, which accepts a motion or text
  object, builds the region(s) per cursor, and invokes the operator per
  cursor (normalized per §3.4).
- A **text object** provides `inner`/`around` region constructors.
- Counts compose: `3d2w` = operator count 3 × motion count 2 = 6 words, per
  vim convention, applied per cursor.
- `.` repeat records `(operator, motion/textobject, counts, register)` — a
  semantic record, not a keystroke macro — and replays per cursor.

These are core primitives; the vim and emacs packages are pure consumers.

### 8.3 Modes

```lua
mode.define("python", {
  category = "language",                  -- language|service|completion|ui
  activate = { extensions = {"py"}, shebang = "python" },
  settings = { indent_width = 4 },
  keybindings = { ["TAB"] = indent.line },
  hooks = { enter = ..., exit = ... },
})
```

Multiple modes per buffer; no main mode. Conflicts resolve by category
priority, then registration order, then `when`/fallthrough. Hooks are typed
(`buffer-open`, `buffer-save`, `mode-enter`, …), ordered with explicit
dependencies, and error-isolated.

## 9. Lua Runtime and Standard Library Conventions

(Seed for `docs/lua-stdlib-design.md`; that document elaborates, this section
governs until it exists.)

- **Runtime:** Lua 5.4 via `mlua` (features `lua54`, `async`,
  `send`-compatible setup). One Lua state, owned by the main thread;
  background Rust tasks never touch the Lua state — they communicate via the
  scheduler.
- **Module layout:** `iota.buffer`, `iota.cursor`, `iota.region`,
  `iota.mark`, `iota.view`, `iota.window`, `iota.state`, `iota.keymap`,
  `iota.operator`, `iota.motion`, `iota.textobject`, `iota.mode`,
  `iota.hook`, `iota.command`, `iota.settings`, `iota.register`,
  `iota.async`, `iota.fs`, `iota.process`, `iota.regex`, `iota.ui`
  (message area, prompts), `iota.log`. Tree-sitter (`iota.ts`) and LSP
  (`iota.lsp`) arrive in their phases but reserve names now.
- **Naming:** snake_case functions/fields; types as userdata with methods;
  constructors are `Module.new(...)` or domain verbs (`region.between(a,b)`).
- **Error convention:** programmer errors (wrong types, stale offsets,
  yield-in-transact) **raise**; environmental failures (file missing,
  process died, LSP timeout) return `nil, err` where `err` is a table
  `{ code = "ENOENT", message = ..., ... }`. Rust errors crossing the
  boundary are converted accordingly, never stringly-typed panics.
- **Async surface:** any function that can yield is documented `[yields]` and
  lives behind verbs that imply it (`iota.fs.read`, `lsp.request`). The
  scheduler is invisible to extension authors; they write linear code.
- **No global namespace pollution:** everything under `iota.*`; `require`
  paths configured for `runtime/` and the user config directory.

## 10. Settings

Resolution order: global → workspace → mode (by category priority, language
lowest) → buffer-local. Settings are **defined** before use
(`settings.define{name, type, default, doc, scope}`), giving introspection,
type checking, and documentation for free. The store is keyed by
`(setting, scope_instance)` and resolution is a pure function of the
`(workspace, buffer, active modes)` tuple — memoized, invalidated on scope
changes.

The two-workspace `#[ignore]`d test exists from Phase 1 (see Testing
Strategy in `CLAUDE.md`).

## 11. Encoding

UTF-8 internal. On load: BOM/heuristic/explicit detection → transcode →
original encoding stored as metadata. Invalid sequences → U+FFFD +
`lossy_load` flag + visible warning. Saving a `lossy_load` buffer is refused
until the user acknowledges (`buffer.acknowledge_lossy_load()`), picks an
explicit encoding override, or discards. Hex/binary editing of
non-textual files is aspirational and out of scope.

## 12. Tree-sitter (Phase 6; detailed design in `docs/treesitter.md`)

One tree per buffer, owned by `iota-treesitter`, updated incrementally from
the buffer's single mutation path. Query **compilation and execution are
Rust**; Lua supplies queries (strings/files) and consumes capture results
(bulk, not per-node crossings). Highlighting is a background-domain task
producing per-line span tables versioned by buffer version; the interactive
path renders the latest available spans (stale highlights for ≤1 frame are
acceptable, stale text is not). Structural navigation and text objects
consume a Rust-backed tree cursor exposed as userdata.

*Amended by measurement (2026-07-10, `docs/treesitter.md` §6.5):* the
background-highlighting sentence above targeted the wrong phase. Span
queries measure 31 µs/keystroke and ~7 µs/line for bulk repaints — moving
them off-thread would add latency and flicker to save microseconds. The
term that scales with buffer size is the incremental reparse (409 µs at
200 KiB), which stays interactive inside the §4.1 budget; the expensive
*first* parse is the piece that went background (Slice AL-1). Keystroke
highlighting is interactive by decision, with the deferred-`changed_ranges`
contingency named in §6.5.

*As-built (Slice TS-1, 2026-07-06, pulled forward):* the edit stream is a
bounded per-buffer `SyntaxEdit` log recorded next to damage tracking and
drained by the syntax layer (`docs/treesitter.md` §3); sync is lazy and
synchronous on access, version-stamped for the background migration (§4);
grammars (rust, lua) are compiled in; the TS-1 Lua surface is
`buffer:set_language` / `:language` / `:syntax_node_at`.

*As-built (Slice AL-1, 2026-07-10):* the background migration landed for
the expensive case — an attach over 64 KiB parses against a store snapshot
on the scheduler and installs on the main thread with a generation-stamped
edit-log catch-up (`docs/async-loop.md` AL1-6/7). Pending buffers read as
detached; highlighting renders unstyled until install. Incremental
keystroke sync stays inline. Background *highlighting* (this section's
first paragraph) remains the Phase 6 remainder, now unblocked.

## 13. LSP (Phase 9 sketch)

`iota-lsp` manages server lifecycles and JSON-RPC; document sync is driven by
buffer versions (mapping iota versions to LSP versions 1:1). UTF-16 position
conversion is confined to this crate. Multi-cursor policies (defined in the
semantics doc, implemented in the LSP mode): `goto_definition`/`hover` act on
the primary cursor; `rename` operates over all cursors with disambiguation;
`format` ignores cursors. Multiple servers per buffer are routed by
capability, with a deterministic precedence list per buffer.

## 14. Search (Phase 7; detailed design in `docs/search.md`)

Rust `regex` exposed via the query-builder pattern (§ boundary patterns,
`CLAUDE.md`). Incremental search is interactive-domain for the
current-viewport case and demotes to background for whole-buffer/project
scope, streaming matches back via snapshot hand-off. Project search returns a
Rust-backed result cursor; replacements apply as normalized batches with one
undo node per "replace all." Match highlighting is the editor's first
view-scoped overlay store, painted server-side into the existing styled-span
output (no protocol change). Full design, decisions S-1..S-12, and slice plan
SR-1..SR-6: `docs/search.md`.

## 15. Cross-Cutting Invariants (test these)

1. No client crate depends on `iota-core` (CI).
2. No protocol message embeds an `iota-core` type (CI).
3. Every applied edit batch: increments version once, remaps all marks,
   records one undo node (or coalesces per policy), invalidates ts ranges,
   and emits deltas — from a single code path.
4. N edits + N undos restores text *and* acting-view cursor state.
5. Marks never dangle: after arbitrary edits, every mark resolves to a valid
   position.
6. A demoted coroutine resuming after edits cannot corrupt state: stale raw
   offsets raise `E_STALE`; mark-based operations succeed.
7. Single-character insert produces a one-line `ViewDelta` (golden corpus).
8. A failing hook handler never prevents sibling handlers (error isolation).
9. No Lua error reaches the user as a crash; all surface in the message area.
10. The two-workspace settings test compiles at every commit.
