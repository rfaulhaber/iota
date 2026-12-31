# CLAUDE.md — Iota Editor

This file is the orientation for coding agents: scope, goals, policies and the reasons for the main technical choices. Where it and `DESIGN.org` disagree, `DESIGN.org` wins on technical detail and this file wins on scope and policy.

**The documents describe the software as it is.** Write no phases, slices, decision numbers, dates, as-built notes or plans into a tracked document or a code comment. When a change alters how something works, rewrite the passage that describes it. Plans and design work in progress stay in untracked notes.

## Document Map

| Document                             | Covers                                                                                       |
|--------------------------------------|----------------------------------------------------------------------------------------------|
| `CLAUDE.md` (this file)              | Agent-only orientation. Humans get `ARCHITECTURE.org` and `CONTRIBUTING.org`; nothing public may point here. |
| `DESIGN.org`                         | The technical design: data model, execution pipeline, protocol, undo, Lua API conventions. Code comments cite its section numbers, so keep them. |
| `README.org`                         | Public front door: features, install, quick start. The positioning policy below applies.    |
| `ARCHITECTURE.org`                   | Public architecture overview.                                                                |
| `CONTRIBUTING.org`                   | Public contributor guide: build, checks, project rules.                                      |
| `KNOWN-ISSUES.org`                   | The known gaps in the shipped editor. Remove an entry when it is fixed.                      |
| `CHANGELOG.org`                      | What users notice, per release; breaks of the Lua API are in a Breaking subsection.          |
| `docs/manual/`                       | The user manual, with tables generated from the registries.                                  |
| `docs/async-loop.org`                | The server's event loop, effect attribution, background work, file IO, global cancel.        |
| `docs/commands.org`                  | The command registry, declared parameters, the argument reader.                              |
| `docs/completion.org`                | Completion sessions, the candidate engine, sources.                                          |
| `docs/display.org`                   | What the server may ask a client to draw: hints, panels, wrapping, tabs, horizontal scroll. |
| `docs/gui.org`                       | The experimental GUI client.                                                                 |
| `docs/help.org`                      | The help system, which-key, the panel API.                                                   |
| `docs/hooks-modes-settings.org`      | Hooks, modes, settings, loading the configuration.                                           |
| `docs/keybinding_packages.org`       | Explainable keys, the vim and emacs packages, parity, macros, the jump list.                 |
| `docs/keymap-state-mode.org`         | Keymap, state and mode resolution.                                                           |
| `docs/lsp.org`                       | The LSP client.                                                                              |
| `docs/multiple-cursor-semantics.org` | Cursors × operators × counts × registers × undo × LSP × views × clients.                     |
| `docs/protocol.org`                  | Versioning, transports, multi-client sessions, connection lifecycle.                         |
| `docs/releasing.org`                 | Generating and checking the manual, measurement and budgets, making a release.               |
| `docs/search.org`                    | Search and replace.                                                                          |
| `docs/text-units.org`                | Grapheme clusters as the editing unit.                                                       |
| `docs/treesitter.org`                | Tree-sitter: parsing, highlighting, structural objects, indentation, injections.             |
| `docs/tui.org`                       | The terminal client and windows.                                                             |
| `docs/workspaces_sessions.org`       | Workspaces, sessions, external change, crash recovery, the edit preview.                     |

## What Is Iota?

Iota is a modern, extensible text editor written in Rust with Lua scripting.
It is inspired by Emacs's philosophy of deep customizability while
deliberately avoiding Emacs's architectural mistakes. Iota is not a fork,
reimplementation, or successor of any existing editor — it is a new editor
with its own identity that happens to share a customization philosophy with
Emacs.

**Positioning.** Iota should not be pitched as an "Emacs successor." That framing sets an expectation the editor cannot meet: people hear "successor" and ask about org-mode, tramp, dired, gnus, magit, and decades of accumulated elisp. Internal documentation can reference Emacs inspiration; public framing should describe iota on its own terms.

**The name.** A dormant Rust terminal editor (gchp/iota) shares it, and "iota" is also a Greek letter and a cryptocurrency, which hurts searchability. The name stays regardless. The bare `iota` name on crates.io is likely unavailable.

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
   UI is a client communicating over the protocol. A line-oriented **debug
   client** keeps the protocol continuously exercised. See "Protocol
   Discipline."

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

## Non-Goals for 1.0

- A finished GUI client. The one in the binary is *experimental*: present,
  smoke-tested, outside the 1.x promise.
- Collaborative editing / CRDTs
- AI/LLM integration
- Package management system
- Transient UI framework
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
│  │   Tree-sitter · Search · LSP Client                        │  │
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
├── crates/
│   ├── iota-core/              # Buffer, undo, region, cursor, view primitives
│   ├── iota-lua/               # mlua integration, coroutine scheduler
│   ├── iota-treesitter/        # Tree-sitter integration
│   ├── iota-lsp/               # LSP client
│   ├── iota-protocol/          # Client/server protocol definitions
│   ├── iota-server/            # Server binary
│   ├── iota-client/            # Shared client-side transport + state cache
│   ├── iota-tui/               # Terminal client
│   ├── iota-gui/               # Experimental GUI client (winit + wgpu)
│   └── iota-debug-client/      # Line-oriented client: protocol REPL and latency bench
├── runtime/
│   ├── core/                   # Core Lua libraries (always loaded)
│   ├── base/                   # Neutral keys and bundled modes
│   ├── cua/                    # The default, modeless package
│   ├── vim/                    # Vim keybinding package
│   ├── emacs/                  # Emacs keybinding package
│   └── surround/               # Surround package, the manual's worked example
├── docs/                       # Design documents, and the user manual in manual/
├── examples/
└── tests/
```

## Protocol Discipline

The client/server split is structural. Keeping it cheap depends on rules that
hold even when client and server run in the same process.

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

**Rule 4: The debug client stays.** It is line-oriented and exempt from polish,
but not from Rules 1–3. It is kept as the scriptable protocol harness and the
host of the latency benchmark.

**Rule 5: The protocol is frozen.** The golden corpus pins the encoded bytes of
every message. Additive changes bump the minor version; a breaking change bumps
the major version and ships with a migration. See `docs/protocol.org`.

Because of these rules, running the server in its own process only swaps the
transport. Breaking them is the most expensive architectural mistake available
in this project.

## Two-Domain Model: Yield Demotion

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
- Workspace management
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

**Query builders:** `iota.query()` builds a search spec that `buffer:find` takes
(`docs/search.org`).

**Rust-backed cursors** for iterating over large datasets without crossing
the boundary per element.

### Boundary Cost Is Real

Every keystroke in an unextended iota pays: input event → Rust → Lua dispatch
→ Lua keymap resolution → Lua command → Rust primitive. This measures far below
the keystroke budget (`docs/releasing.org` has the numbers), so these
contingencies stay unbuilt unless a measurement calls for one:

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

The reasons are in the table at the end and in `DESIGN.org`.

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
7. **Multiple cursors throughout.** The command model assumes "a list of
   cursors, usually with one element." The semantics — including undo, edit
   ordering, LSP policies, operator-count combinatorics, and the
   cursors × views × clients axis — are in
   `docs/multiple-cursor-semantics.org`.
8. **Client/server protocol**: clients send raw input events; semantic
   meaning lives on the server. MessagePack-RPC over Unix sockets / named
   pipes (`interprocess`), or an in-memory channel in-process.
9. **Settings hierarchy**: global → workspace → mode → buffer-local, with any
   number of workspaces at once.
10. **Buffer abstraction layer** over `ropey`, permitting a future
    CRDT-backed implementation without rewriting the Lua API.
11. **Encoding**: UTF-8 internal, read and written with or without a BOM;
    invalid bytes become U+FFFD with a lossy-load flag; saving a lossy-loaded
    buffer is refused until explicitly acknowledged.
12. **Error handling**: Lua errors caught at the dispatch boundary; hooks
    error-isolated; coroutine errors caught by the scheduler; a debug flag
    enables full tracebacks. No Lua error crashes the editor.
13. **Configuration is pure Lua.** `init.lua` is the entry point. No
    TOML/YAML layer.
14. **Lua 5.4, not LuaJIT.** LuaJIT is in maintenance
    mode and frozen on 5.1 semantics; 5.4 has integers (essential for an API
    full of byte offsets), better scoping, and active maintenance. The
    performance-critical path is Rust. `mlua` with the
    `lua54` feature.
15. **Hybrid protocol: requests + notifications.** The
    MessagePack-RPC spec already defines request/response (with ids) and
    notifications. Iota uses both: notifications for server-pushed state
    (buffer updates, cursor updates, mode changes), requests for
    client-initiated queries and server-initiated prompts. No
    correlation-id reimplementation over pure notifications.
16. **Undo boundary default: per-command with insert coalescing.**
    Consecutive self-insert commands coalesce into one undo node until broken by cursor motion, any non-insert command, or a
    configurable idle pause (default 2s). Configurable via Lua; this is the
    default.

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
changes.

**Property-based tests:** buffer operations (random insert/delete never
corrupts state); undo (N edits + N undos restores original state, including
the acting view's cursor state); mark remapping (marks never point outside
the buffer after arbitrary edit sequences).

**Boundary discipline tests:** CI fails if any client crate's `Cargo.toml`
depends on `iota-core`, or if any protocol message type contains an
`iota-core` type.

**Distribution tests:** vim/emacs packages exercised through both binding
sets to verify parity.

## Why Things Are the Way They Are

| Decision | Choice | Rationale |
|----------|--------|-----------|
| Core language | Rust | Performance, safety, concurrency |
| Scripting language | Lua via mlua | Embeddable, fast, first-class coroutines, minimal but coherent |
| Lua version | **Lua 5.4** | Integers, scoping, active maintenance; LuaJIT frozen on 5.1; perf-critical path is Rust |
| Async model for Lua | Coroutines | Linear code, natural cancellation, idiomatic. Callbacks rejected (Elisp experience); promises rejected (structurally callbacks) |
| Yield policy | **Demotion on first yield** | "Never yield" unenforceable; commands run as coroutines, yielding moves them to background under defined staleness rules |
| Text storage | Ropey behind abstraction | O(log n), thread-safe, Unicode. Abstraction allows CRDT backing |
| Actor model | Rejected for core | Latency, debugging complexity, scripting impedance mismatch |
| Mode system | Categories + predicates | Avoids major/minor rigidity; priority + `when` + fallthrough |
| View ownership | Siblings; **cursors live in views** | Borrow-checker ergonomics; resolves multi-client cursor ambiguity; per-client views by default, shared views opt-in |
| Undo model | Tree-structured | Supports vim and emacs semantics from one primitive |
| Undo boundary | **Per-command + insert coalescing** | Industry-converged default; configurable via Lua |
| IPC serialization | MessagePack-RPC | Compact, fast, Neovim precedent |
| Protocol shape | **Hybrid: requests + notifications** | MessagePack-RPC already defines both |
| Debug client | Kept permanently | Exercises the protocol continuously; scriptable; hosts the latency bench |
| Configuration | Pure Lua | One language for everything |
| Default keybindings | Minimal base set | Usable out of box; vim/emacs opt-in |
| Multiple cursors | A cursor list in every view and command | Retrofitting is prohibitively expensive; semantics are non-obvious, including views × clients |
| Encoding | UTF-8 internal, lossy-load flag | No silent lossy round-trips |
| Error handling | Catch at dispatch boundary | No Lua error crashes the editor |
| Protocol discipline | Crate-level enforcement | Clients cannot depend on core, so an out-of-process server is a transport swap |
| Boundary cost | Lua dispatch on every keystroke; compiled tries, inlined hot commands and dual dispatch stay unbuilt | Measured well under the keystroke budget, with tree-sitter, LSP and completion active |
| Name | **Keep "iota"** | Collision with dormant gchp/iota and the searchability tax accepted — small collision, good name. |
| License | **AGPL-3.0-or-later** | Extensions should necessarily be open source; no permissive split for `runtime/`. Workspace-inherited metadata, CI-enforced on every package |
