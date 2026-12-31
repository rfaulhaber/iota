# CLAUDE.md — Iota Editor

> **Document status: CANONICAL (2026-06).** This document, together with
> `DESIGN.org` (detailed design) and `iota-project-plan.org` (implementation
> path), supersedes all earlier project documents. In particular, `iota.txt`
> and `iota-features.txt` are **obsolete** and must not be used as sources of
> truth; if they are present in the repository or project folder, delete them.
> Where this document and `DESIGN.org` disagree, `DESIGN.org` wins on technical
> detail; this document wins on scope and policy.

## Document Map

| Document                            | Role                                                                                                            |
|-------------------------------------|-----------------------------------------------------------------------------------------------------------------|
| `CLAUDE.md` (this file)             | Scope, goals, policies, decision log. **Agent-only orientation** (AC-4, 2026-07-29): humans get `ARCHITECTURE.org` + `CONTRIBUTING.org`; nothing public may point here. |
| `DESIGN.org`                         | Detailed technical design: data model, execution pipeline, protocol, two-domain semantics, Lua API conventions. |
| `iota-project-plan.org`             | Phased implementation path, milestones, risk checkpoints.                                                       |
| `README.org`                         | Public front door: status, differentiators, install, quick start. Positioning policy applies.                  |
| `ARCHITECTURE.org`                   | Public architecture overview — the human-facing distillation of this file's technical content.                 |
| `CONTRIBUTING.org`                   | Public contributor guide: build, gauntlet, lint policy, boundary rules, how changes land.                      |
| `KNOWN-ISSUES.org`                   | Shipped known-issue list (the AC-2 dispositions).                                                              |
| `CHANGELOG.org`                      | Per-release changes; Lua-surface breaks called out in a Breaking subsection (AC-6; unstable until BETA, reached 2026-09-28). |
| `docs/multiple-cursor-semantics.org` | Cursors × operators × counts × registers × undo × LSP × **views × clients** + degenerate cases. Drafted 2026-06-30; prerequisite for keymap Slice C. |
| `docs/reference-extension.md`       | Struck (AC-7, 2026-07-29): repurposed as a real post-alpha surround extension — no standalone design doc.       |
| `docs/lua-stdlib-design.md`         | Struck (AC-7, 2026-07-29): folded into the Phase 12 Lua API reference. Conventions live in `DESIGN.org` §9.      |
| `docs/keymap-state-mode.org`         | Design for the §8 keymap/state/mode resolution layer: data model, pipeline, dispatch integration, phased plan.  |
| `docs/treesitter.org`                | Tree-sitter integration design: edit stream, sync model, Lua surface, slice plan (expands `DESIGN.org` §12).     |
| `docs/async-loop.org`                | The async server loop: unified wake sources, per-segment effect attribution, background parsing (expands `DESIGN.org` §4–5). |
| `docs/search.org`                    | Search & replace design: engine, view-scoped overlays, incremental search state, replace, project search, slice plan (expands `DESIGN.org` §14). |
| `docs/lsp.org`                       | LSP integration design: server lifecycle, document sync, diagnostics as engine paint, request effects, workspace edits, slice plan (expands `DESIGN.org` §13). |
| `docs/gui.org`                       | GUI client design (post-1.0 scope): feasibility findings, freeze-sensitive protocol obligations (GU-1/GU-2), rendering-stack shortlist, slice plan. Drafted 2026-08-10. |
| `docs/completion.org`                | Completion framework design: sessions, the anchored-panel protocol addition, candidate engine, sources, both completion sites, slice plan (consumes `docs/lsp.org` §12). Drafted 2026-08-24. |
| `docs/keybinding_packages.org`       | Phase 10 design: explainable keys (describe-key, desc, browsers), the vim package's completion, the emacs package, parity, macros and jump-list sketches, slice plan, BETA criteria. Drafted 2026-09-10. |
| `docs/text-units.org`                | The editing unit: grapheme clusters as the default step/delete unit, the `unit` option, package policy, the TUI/GUI column-math fixture. Drafted 2026-09-28. |
| `docs/workspaces_sessions.org`       | Phase 11 design: plural workspaces (membership, detection, keyed settings), per-root sessions in a state directory, the file watcher and reload policy, the crash-recovery journal, the workspace-edit preview, slice plan PS-1..PS-7. Drafted 2026-09-28; closed 2026-10-12 (PS-7). |
| `docs/commands.org`                  | The command registry: declared parameters (`params`), the interactive front door, the multi-prompt reader over the command-line state, the `iota.prompt` boundary, slices MXS-1..MXS-2. Drafted 2026-09-29. |
| `docs/documentation_and_polish.org`  | Phase 12 design (→ 1.0): the registry-derived help system, the generic panel seam and which-key, tabs and horizontal scroll (soft wrap came later, in `docs/display.org`), the manual under `docs/manual/` with generated tables and an API inventory test, measurement, the release machinery and the 1.0 bar; decisions DP-1..DP-32, slices RS-1..RS-12. Drafted 2026-10-12. |
| `docs/display.org`                   | Display vocabulary before the 1.0 tag: styled text plus hints, the wire at (3, 0), GUI panels, buffer decorations, a place per window, soft wrap and cell grids in both clients, slices DS-1..DS-7. First of the post-1.0 feature designs (toolkit, dired, terminal, git, agents). Drafted 2026-12-30; closed 2026-12-31 (DS-7). |
| `docs/divergences.org`               | Living tracker of code↔DESIGN divergences (D1–D8) and their resolutions.                                        |

## What Is Iota?

Iota is a modern, extensible text editor written in Rust with Lua scripting.
It is inspired by Emacs's philosophy of deep customizability while
deliberately avoiding Emacs's architectural mistakes. Iota is not a fork,
reimplementation, or successor of any existing editor — it is a new editor
with its own identity that happens to share a customization philosophy with
Emacs.

**A note on positioning.** Iota should not be pitched as an "Emacs
successor." That framing sets an expectation the editor cannot meet for years
— people hear "successor" and ask about org-mode, tramp, dired, gnus, magit,
and decades of accumulated elisp. Iota is its own thing. Internal
documentation can reference Emacs inspiration; public framing should describe
iota on its own terms.

**A note on the name.** There is an existing, dormant but moderately known
Rust terminal editor named iota (gchp/iota, ~1.4k GitHub stars) occupying the
same niche and namespace, and "iota" is additionally a Greek letter, a
cryptocurrency, and an English idiom — all of which hurt searchability.
**Resolved 2026-07-28 (AC-1): the name stays** — the collision is small and
the name is good. Consequence: the bare `iota` name on crates.io is likely
unavailable, which constrains any future crates.io publication (AC-5).

## Project Goals

1. **Lua all the way down.** Nearly all editor behavior — including cursor
   movement, keybinding dispatch, mode switching, and text manipulation — is
   defined in Lua. The Rust core provides performance-critical primitives and
   system resource access; Lua provides everything else. Extension authors
   write the same kind of code the editor itself is built from.

2. **Async-first, never blocking.** User input is never blocked by background
   operations. The architecture distinguishes between an "interactive domain"
   (keystroke processing, cursor movement — microsecond responses, runs
   synchronously) and a "background domain" (syntax highlighting, LSP,
   formatting — tolerates millisecond delays, runs asynchronously). Lua uses
   coroutines for async operations, not callbacks or promises. Commands that
   yield are **demoted** to the background domain under defined rules — see
   "Two-Domain Model: Yield Demotion" below and `DESIGN.org` §4.

3. **Client/server from day one.** The editor core (server) knows nothing
   about rendering or input. Clients send raw input events; the server
   interprets them through the Lua keybinding layer and responds with state
   changes. This separation is structural, not optional — even the terminal
   UI is a client communicating over the protocol. A crude **debug client**
   exists from Phase 1 so the protocol is continuously exercised, not
   designed in the abstract. See "Protocol Discipline."

4. **Structurally aware.** Tree-sitter is a first-class citizen, not a
   bolted-on feature. The syntax tree is the primary model for understanding
   code structure, enabling structural navigation, smart selection, and
   syntax-aware editing operations.

5. **Customizable editing model.** Iota ships with minimal, sensible default
   keybindings (enough to edit, navigate, save, and quit). Vim and Emacs
   keybinding packages are available but not imposed. The editor's primitives
   (states, operators, motions, text objects, keychords) support both modal
   and modeless editing naturally.

6. **No major/minor mode distinction.** Modes belong to categories with
   defined priority ordering (language < service < completion < UI).
   Keybindings use contextual `when` predicates and explicit fallthrough
   rather than a rigid hierarchy.

## Non-Goals (Aspirational / Post-1.0)

- GUI client (validates client/server but not needed for early adopters).
  It ships in the 1.0 binary as *experimental* (DP-29): present, smoke-tested,
  outside the 1.x promise; finishing it is post-1.0.
- Collaborative editing / CRDTs
- AI/LLM integration
- Package management system
- Transient UI framework (important enabling infrastructure, but
  post-initial-release)
- Magit-like git integration (emerges from transient + process management)
- Remote (network) clients with latency guarantees — the protocol does not
  forbid them, but interactive latency budgets are only promised for local
  (same-machine) transports.

## Architecture Overview

```
┌─────────────────────────────────────────────────────────────────┐
│                     Client (Terminal / Debug)                   │
│  Renders state, captures input events, sends to server          │
└────────────────────────────┬────────────────────────────────────┘
                             │  Protocol (MessagePack-RPC over IPC
                             │  or in-process channel)
┌────────────────────────────▼────────────────────────────────────┐
│                         Server Process                          │
│                                                                 │
│  ┌───────────────────────────────────────────────────────────┐  │
│  │                     Lua Runtime Layer                      │  │
│  │   Modes · Commands · Keybindings · Operators · Motions    │  │
│  │   Text Objects · Hooks · Settings · User Config           │  │
│  └───────────────────────────┬───────────────────────────────┘  │
│                              │                                  │
│  ┌───────────────────────────▼───────────────────────────────┐  │
│  │                    Rust Core Services                      │  │
│  │   Buffers (rope) · Undo · Coroutine Scheduler              │  │
│  │   Tree-sitter · Search · Diff · LSP Client                 │  │
│  │   Process/IO · File Watching · Encoding                    │  │
│  └───────────────────────────────────────────────────────────┘  │
└─────────────────────────────────────────────────────────────────┘
```

The server's primary entity graph: **Workspaces** scope settings and group
buffers; **Buffers** hold text, undo, and metadata; **Views** hold a cursor
set and viewport into one buffer; **Clients** attach windows to views.
Cursors belong to views, never to buffers. Full data model: `DESIGN.org` §2.

## Directory Structure

```
iota/
├── Cargo.toml                  # Workspace manifest
├── CLAUDE.md                   # This file
├── DESIGN.org                   # Detailed technical design
├── iota-project-plan.org       # Implementation path
├── crates/
│   ├── iota-core/              # Buffer, undo, region, cursor, view primitives
│   ├── iota-lua/               # mlua integration, coroutine scheduler
│   ├── iota-treesitter/        # Tree-sitter integration
│   ├── iota-lsp/               # LSP client
│   ├── iota-protocol/          # Client/server protocol definitions
│   ├── iota-server/            # Server binary
│   ├── iota-client/            # Shared client-side transport + state cache
│   ├── iota-tui/               # Terminal client (Phase 5)
│   └── iota-debug-client/      # Crude line-oriented client (Phase 1+)
├── runtime/
│   ├── core/                   # Core Lua libraries (always loaded)
│   ├── base/                   # Default keybindings (minimal, sensible)
│   ├── vim/                    # Vim keybinding package
│   └── emacs/                  # Emacs keybinding package
├── docs/
│   ├── multiple-cursor-semantics.org
│   ├── lua-stdlib-design.md
│   ├── reference-extension.md
│   └── protocol.org
└── tests/
```

## Protocol Discipline

The client/server split is structural, not aspirational. Maintaining it
cheaply depends on rules that must hold from the first commit, even while
client and server live in the same process.

**Rule 1: No `iota-core` type appears in any client-facing API.** Clients see
only types defined in `iota-protocol`. If the TUI needs buffer content to
render, it receives protocol messages carrying serializable representations —
never `&Buffer`, never `BufferId` as a `SlotMap` key, never
`ropey::RopeSlice`. The transport may be a Rust channel during in-process
development, but the types on the wire are protocol types.

**Rule 2: Client crates link against `iota-protocol` and `iota-client`,
never against `iota-core`.** This is enforced at the crate dependency level
in `Cargo.toml` and verified by a CI check.

**Rule 3: In-process mode is a transport, not a shortcut.** The server still
owns all state. The client still sends events and receives notifications. The
only difference from out-of-process mode is that messages travel through an
in-memory channel instead of a socket.

**Rule 4: The protocol is exercised from Phase 1.** A deliberately crude
debug client (line-oriented or minimal raw-mode rendering, no scrolling
polish, no splits) connects over the in-process transport from the first
phase. Its purpose is to force the protocol to exist and to make the editor
*visibly usable* early. It is exempt from polish, but not from Rules 1–3.
*(Amended 2026-07-09, G5-7: originally "throwaway code" — it is kept
permanently as the scriptable protocol harness and latency-bench host.)*

**Rule 5: The protocol freezes after Phase 5, not Phase 4.** The protocol
becomes a stability contract only once the first real client (the TUI) has
been built against it and the design has survived contact with actual
rendering. Until the end of Phase 5, breaking protocol changes are expected
and cheap.

If these rules are maintained during Phases 1–3, extracting the server to its
own process in Phase 4 is swapping the transport. If they are violated,
Phase 4 is a partial rewrite. This remains the single most expensive
architectural mistake available in this project.

## Two-Domain Model: Yield Demotion

The earlier rule "interactive-domain Lua must never yield" was
unenforceable as stated. The enforced rule is:

**Every command invocation runs in a fresh Lua coroutine. A command that
completes without yielding ran in the interactive domain. A command that
yields is demoted to the background domain at the moment of its first yield;
the keystroke pipeline does not wait for it.**

Consequences (full semantics in `DESIGN.org` §4):

- Subsequent keystrokes may be processed before a demoted command resumes.
- A resumed command must not assume buffer or cursor state is unchanged. The
  API enforces this: positions captured before a yield are **marks** that
  remap across edits; raw offsets become stale and raise errors when used
  against a buffer whose version has advanced (unless explicitly revalidated).
- The recommended structure for async commands is *gather asynchronously,
  apply synchronously*: do all yielding work first, then apply edits in a
  final non-yielding segment guarded by a version check or expressed through
  marks.
- Cancellation remains "simply don't resume": `C-g`-equivalent drops pending
  coroutines and flips cancellation tokens for their Rust-side operations.

## Rust/Lua Boundary

### Rust Core Responsibilities

Performance-critical data structures and system resource access:

- Buffer data structures (rope via `ropey`, wrapped in an abstraction layer
  to allow future CRDT backing)
- Undo tree (tree-structured, not linear)
- The async runtime and coroutine scheduler (tokio + mlua)
- Tree-sitter integration (parsing, tree management, incremental updates,
  query compilation and execution)
- LSP client protocol handling
- Client/server communication (MessagePack-RPC serialization, IPC)
- File I/O and process management (exposed as async primitives)
- Regex search engine (Rust's `regex` crate exposed to Lua)
- File watching (via `notify` crate)
- Encoding detection and transcoding (internal representation is always UTF-8)
- Edit normalization for multiple cursors (reverse-positional application)
- Mark maintenance (position remapping across edits)

### Lua Responsibilities

Nearly all editor behavior:

- Cursor movement, selection, basic editing commands
- Buffer manipulation (insert, delete, transpose)
- State machine (modal states, transitions, state-local keymaps)
- Operator, motion, and text object definitions
- Keybinding resolution and dispatch
- Mode definitions and switching logic
- Hook system (typed events with ordered, error-isolated handlers)
- Command registry
- Settings hierarchy and resolution
- Window/split management logic
- Workspace management (when implemented)
- Syntax highlighting policy (mapping highlight captures to groups/colors;
  query *execution* is Rust)
- All user configuration

### Boundary Crossing Patterns

**Opaque handles with methods:**
```lua
local matches = buffer:find_all("pattern", { regex = true })
for match in matches:iter() do
    match:replace("replacement")
end
```

**Bulk operations:**
```lua
buffer:replace_all("pattern", "replacement", { regex = true })
```

**Query builders:**
```lua
local query = iota.query()
    :regex("fn\\s+(\\w+)")
    :in_syntax_node("function_definition")
    :case_insensitive()
local matches = buffer:find(query)
```

**Rust-backed cursors** for iterating over large datasets without crossing
the boundary per element.

### Boundary Cost Is Real

Every keystroke in an unextended iota pays: input event → Rust → Lua dispatch
→ Lua keymap resolution → Lua command → Rust primitive. That is fine for a
single cursor at 60fps. It may not be fine for 50 multi-cursors editing a
large file. This is a Phase 5 profiling question, with contingencies named
now so they exist before the problem does:

- **Compiled keychord tries.** Keychord-to-command resolution cached in Rust
  after first traversal.
- **Inline hot commands.** A short allowlist of structurally uniform commands
  (basic movement, self-insert) executed directly in Rust with Lua-facing
  hooks preserved.
- **Dual dispatch path.** A fast path for the common case (single cursor,
  unextended command, no `when` predicates) and a general path for the rest.

Note that boundary cost is distinct from **protocol round-trip cost** on the
keystroke path; that has its own budget and design constraints in
`DESIGN.org` §6.

## Interactive ↔ Background Handoff

Any data accessed from the synchronous interactive path cannot be behind an
async lock, and data produced by background tasks must reach the interactive
path without blocking it. Approved patterns:

**Snapshot hand-off.** Background task builds its result in isolated memory,
hands ownership across a non-blocking channel (`crossbeam` or
`tokio::sync::mpsc`). The interactive path drains channels each tick.
Diagnostics, completion candidates, and highlight updates follow this pattern.

**Versioned state.** Interactive path reads a `parking_lot::RwLock<Arc<State>>`.
Background tasks clone the `Arc`, compute against the snapshot, and `store` a
new `Arc` on completion. Stale reads are tolerated.

**Cancellation tokens, not interrupts.** Background tasks check a token at
yield points and exit cleanly. No thread joins, no blocking.

**Forbidden:** holding any lock across an `.await` (enforced by
`await_holding_lock`), async mutexes, blocking on a channel from the
interactive path, sharing mutable state between domains by reference.

## Key Design Decisions

Decisions 1–13 carry forward from the 2026-03/04 documents; 14–17 were
resolved in the 2026-06 review. Full rationale in the decision log below and
`DESIGN.org`.

1. **Coroutines for async** (not callbacks, not promises). Linear code,
   natural cancellation, coherent stack traces, idiomatic Lua.
2. **Two-domain async model** with yield demotion (see above).
3. **Actors rejected for the core**; used only for isolated subsystems (LSP
   server processes, file I/O workers).
4. **Views as siblings of buffers**, both owned by the editor core. Views
   hold `BufferId`s, never buffer references. **Cursors belong to views.**
   Each client gets independent views by default; two clients may attach to
   the same view for tmux-style mirroring. See `DESIGN.org` §2–3.
5. **Mode categories with priority** (language < service < completion < UI),
   `when` predicates, explicit fallthrough.
6. **Modal primitives as first-class concepts**: states, operators, motions,
   text objects, counts, registers. Vim/emacs/kakoune styles all expressible.
7. **Multiple cursors from day one.** The command model assumes "a list of
   cursors, usually with one element." Semantics — including undo, edit
   ordering, LSP policies, operator-count combinatorics, **and the
   cursors × views × clients axis** — are specified in
   `docs/multiple-cursor-semantics.org`, which must exist before Phase 1 code
   that touches cursors.
8. **Client/server protocol**: clients send raw input events; semantic
   meaning lives on the server. MessagePack-RPC over Unix sockets / named
   pipes (`interprocess`), or an in-memory channel in-process.
9. **Settings hierarchy**: global → workspace → mode → buffer-local.
   Workspace plurality was supported by the API from Phase 1 (with an
   `#[ignore]`d two-workspace test) while the UI exposed one implicit
   workspace; Phase 11 (2026-09-28..10-12, `docs/workspaces_sessions.org`)
   made workspaces plural end to end and un-ignored the test unchanged.
10. **Buffer abstraction layer** over `ropey`, permitting a future
    CRDT-backed implementation without rewriting the Lua API.
11. **Encoding**: UTF-8 internal; detect/transcode on I/O; invalid bytes
    become U+FFFD with a `lossy_load` flag; saving a lossy-loaded buffer is
    refused until explicitly acknowledged, overridden, or discarded.
12. **Error handling**: Lua errors caught at the dispatch boundary; hooks
    error-isolated; coroutine errors caught by the scheduler; a debug flag
    enables full tracebacks. No Lua error crashes the editor.
13. **Configuration is pure Lua.** `init.lua` is the entry point. No
    TOML/YAML layer.
14. **Lua 5.4, not LuaJIT.** *(Resolved 2026-06.)* LuaJIT is in maintenance
    mode and frozen on 5.1 semantics; 5.4 has integers (essential for an API
    full of byte offsets), better scoping, and active maintenance. The
    performance-critical path is Rust, and the boundary-cost contingencies
    (decision log) reduce dependence on Lua throughput. `mlua` with the
    `lua54` feature.
15. **Hybrid protocol: requests + notifications.** *(Resolved 2026-06.)* The
    MessagePack-RPC spec already defines request/response (with ids) and
    notifications. Iota uses both: notifications for server-pushed state
    (buffer updates, cursor updates, mode changes, diagnostics), requests for
    client-initiated queries and server-initiated prompts. No
    correlation-id reimplementation over pure notifications.
16. **Undo boundary default: per-command with insert coalescing.**
    *(Resolved 2026-06.)* Consecutive self-insert commands coalesce into one
    undo node until broken by cursor motion, any non-insert command, or a
    configurable idle pause (default 2s). Configurable via Lua; this is the
    default.
17. **Walking skeleton before depth.** *(Resolved 2026-06.)* Phase 1 ends
    with a vertical slice — type into a buffer, see it render through the
    protocol via the debug client, save the file — not only a headless test
    suite. See the project plan.

## Reference Extension: Speculative Design Artifact

Before the Lua-facing API is implemented, a speculative extension is written
in Lua against the API that is *intended* to exist
(`docs/reference-extension.md`): a surround-style text object plugin
(vim-surround scope) — adding, changing, deleting surrounding pairs, motion
and text-object integration, dot-repeat support, user-registrable pair types.

If the reference extension cannot be written cleanly against the API design,
the API is wrong. Every API change during Phases 1–3 is tested against it
before merging. It does not need to run; it needs to *compile under review*.

**Timebox (2026-06):** the reference extension, the multiple-cursor semantics
document, and the Lua stdlib design document are Phase 0 deliverables with a
combined timebox of four weeks. They are expected to be ~70% right; Phase 1
code corrects them. Pre-code documentation must not continue to accrete —
the project's current largest risk is designing instead of building.

## Code Style

**Rust:**
- Standard conventions (rustfmt, clippy)
- `thiserror` for error types
- Async functions only in the background domain; synchronous functions in the
  interactive path

**Rust Lint Policy** — workspace-enforced via `[workspace.lints.clippy]`:

```toml
[workspace.lints.clippy]
await_holding_invalid_type = "deny"
await_holding_lock = "deny"
await_holding_refcell_ref = "deny"
disallowed_types = "deny"
disallowed_methods = "deny"
unwrap_used = "deny"
expect_used = "deny"
panic = "deny"
todo = "deny"
unimplemented = "deny"
dbg_macro = "deny"
print_stdout = "deny"
print_stderr = "deny"
```

Each crate inherits via `[lints] workspace = true`.

**Disallowed types/methods** (workspace `clippy.toml`):

- No `std::sync::Mutex`/`RwLock` — use `parking_lot`.
- No `tokio::sync::Mutex`/`RwLock` — async locks forbidden; use channels.
- No `std::sync::mpsc` — use `crossbeam` (sync) or `tokio::sync::mpsc` (async).
- No `Rc`/`RefCell` in core/server crates (!Send footgun under the two-domain
  model); permitted in single-threaded client crates.
- No `std::path::Path`/`PathBuf` — use `camino::Utf8Path`/`Utf8PathBuf`.
- No bare `std::fs` methods — use `fs_err` equivalents.
- No `std::thread::sleep` — use `tokio::time::sleep`.
- No `std::net::TcpStream` — use `tokio::net::TcpStream`.

**Error handling in Rust:** no `.unwrap()`/`.expect()`; no
`panic!`/`todo!`/`unimplemented!` in library code; no
`dbg!`/`println!`/`eprintln!` — structured logging only.

**Lua:**
- Module-based organization with explicit exports
- snake_case functions and variables
- Error convention: programmer errors raise; environmental failures return
  `nil, err` (full convention in `DESIGN.org` §9)
- Document all public API functions

## Suggested Dependencies

| Purpose         | Crate                           |
|-----------------|---------------------------------|
| Rope            | ropey                           |
| Lua             | mlua (lua54 + async features)   |
| Async runtime   | tokio                           |
| Terminal UI     | ratatui + crossterm             |
| Tree-sitter     | tree-sitter                     |
| LSP types       | lsp-types                       |
| Serialization   | serde, rmp-serde (MessagePack)  |
| IPC             | interprocess                    |
| Regex           | regex                           |
| Fuzzy matching  | nucleo-matcher                  |
| File watching   | notify                          |
| Stable IDs      | slotmap                         |
| Sync primitives | parking_lot                     |
| Channels        | crossbeam (sync), tokio::sync (async) |
| Paths           | camino                          |
| File operations | fs_err                          |

## Testing Strategy

**Unit tests:** buffer operations, undo tree, protocol serialization,
encoding detection, mark remapping.

**Integration tests:** Lua-level tests exercising behavior through the Lua
API — the primary correctness verification. If behavior is defined in Lua,
test it in Lua.

**Protocol tests:** client-server communication, state synchronization,
reconnection, and a golden-message corpus that detects unintended wire-format
changes after the Phase 5 freeze.

**Property-based tests:** buffer operations (random insert/delete never
corrupts state); undo (N edits + N undos restores original state, including
the acting view's cursor state); mark remapping (marks never point outside
the buffer after arbitrary edit sequences).

**Boundary discipline tests:** CI fails if any client crate's `Cargo.toml`
depends on `iota-core`, or if any protocol message type contains an
`iota-core` type.

**Distribution tests:** vim/emacs packages exercised through both binding
sets to verify parity.

**Forward-compatibility tests:** `#[ignore]`d tests for later-phase features
from the phase where the underlying API exists (e.g., the two-workspace
settings test from Phase 1, un-ignored in Phase 11). If one stops compiling,
the API changed incompatibly with the plan.

## Architecture Decision Log

| Decision | Choice | Rationale |
|----------|--------|-----------|
| Core language | Rust | Performance, safety, concurrency |
| Scripting language | Lua via mlua | Embeddable, fast, first-class coroutines, minimal but coherent |
| Lua version | **Lua 5.4** (2026-06) | Integers, scoping, active maintenance; LuaJIT frozen on 5.1; perf-critical path is Rust |
| Async model for Lua | Coroutines | Linear code, natural cancellation, idiomatic. Callbacks rejected (Elisp experience); promises rejected (structurally callbacks) |
| Yield policy | **Demotion on first yield** (2026-06) | "Never yield" unenforceable; commands run as coroutines, yielding moves them to background under defined staleness rules |
| Text storage | Ropey behind abstraction | O(log n), thread-safe, Unicode. Abstraction allows CRDT backing |
| Actor model | Rejected for core | Latency, debugging complexity, scripting impedance mismatch |
| Mode system | Categories + predicates | Avoids major/minor rigidity; priority + `when` + fallthrough |
| View ownership | Siblings; **cursors live in views** (2026-06) | Borrow-checker ergonomics; resolves multi-client cursor ambiguity; per-client views by default, shared views opt-in |
| Undo model | Tree-structured | Supports vim and emacs semantics from one primitive |
| Undo boundary | **Per-command + insert coalescing** (2026-06) | Industry-converged default; configurable via Lua |
| IPC serialization | MessagePack-RPC | Compact, fast, Neovim precedent |
| Protocol shape | **Hybrid: requests + notifications** (2026-06) | MessagePack-RPC already defines both; no correlation-id reinvention |
| Protocol freeze point | **After Phase 5** (2026-06); **frozen 2026-07-09 at 1.0-beta** (G5-6) | Freezing before the first real client exists guarantees post-freeze breakage; Neovim's UI-protocol history is the cautionary tale |
| Debug client | **From Phase 1** (2026-06) | Exercises the protocol continuously; provides early dogfooding; walking skeleton over horizontal layering |
| Configuration | Pure Lua | One language for everything |
| Default keybindings | Minimal base set | Usable out of box; vim/emacs opt-in |
| Multiple cursors | Phase 1 design, spec'd in docs/ | Retrofitting prohibitively expensive; semantics non-obvious, now including views × clients |
| Encoding | UTF-8 internal, lossy-load flag | No silent lossy round-trips |
| Error handling | Catch at dispatch boundary | No Lua error crashes the editor |
| Protocol discipline | Crate-level enforcement | Clients cannot depend on core; Phase 4 is a transport swap |
| Boundary cost | Profile Phase 5; contingencies pre-authorized. **Measured 2026-07-09 (G5-4): keystroke p50 ~40µs, ~25× under budget — all contingencies stay unbuilt**; many-cursor remains unprofiled. **2026-07-10 (AL-1): 205 KB syntax-attached buffer p50 666µs — inside budget with ~⅓ headroom; decomposed (treesitter.org §6.5): reparse 409µs, span queries 31µs — background highlighting measured and declined**. **2026-08-24 (L-11/LS-6): LSP checkpoint PASSED — 227 KB buffer with tree-sitter + rust-analyzer sync active p50 783µs; LSP request round trips ~13µs main-thread; diagnostics install one frame at the 5000 cap (which now derives the cap). Two-domain model stands; no revisit before beta (docs/lsp.org §14)**. **2026-08-25 (CP-11/CS-5): completion gates PASSED — popup-open keystroke +0.33ms worst-case at CANDIDATE_CAP (now 4 000, derived from the batch-install frame budget, not the keystroke budget as designed); accept µs-class; composed dogfood `:bench` with a live session p50 ~0.5ms (docs/completion.org §12)** | Compiled tries, inlined hot commands, dual dispatch |
| Pre-code docs | **Timeboxed to 4 weeks** (2026-06) | Design accretion is the project's current top risk; documents are corrected by code, not perfected before it |
| Name | **Keep "iota"** (2026-07-28, AC-1) | Collision with dormant gchp/iota and the searchability tax accepted — small collision, good name. Constrains crates.io publication (AC-5) |
| License | **AGPL-3.0-or-later** (2026-07-28, AC-3) | Extensions should necessarily be open source; no permissive split for `runtime/`. Workspace-inherited metadata, CI-enforced on every package |
