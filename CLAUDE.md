# CLAUDE.md — Iota Editor

## What Is Iota?

Iota is a modern, extensible text editor written in Rust with Lua scripting. It is inspired by Emacs's philosophy of deep customizability while deliberately avoiding Emacs's architectural mistakes. Iota is not a fork, reimplementation, or successor of any existing editor — it is a new editor with its own identity that happens to share a customization philosophy with Emacs.

The name "iota" reflects the project's ambition: something small that makes a meaningful difference.

**A note on positioning.** Iota should not be pitched as an "Emacs successor." That framing sets an expectation the editor cannot meet for years — people hear "successor" and ask about org-mode, tramp, dired, gnus, magit, and decades of accumulated elisp. Iota is its own thing. Internal documentation can reference Emacs inspiration; public framing should describe iota on its own terms.

## Project Goals

1. **Lua all the way down.** Nearly all editor behavior — including cursor movement, keybinding dispatch, mode switching, and text manipulation — is defined in Lua. The Rust core provides performance-critical primitives and system resource access; Lua provides everything else. Extension authors write the same kind of code the editor itself is built from.

2. **Async-first, never blocking.** User input is never blocked by background operations. The architecture distinguishes between an "interactive domain" (keystroke processing, cursor movement — microsecond responses, runs synchronously) and a "background domain" (syntax highlighting, LSP, formatting — tolerates millisecond delays, runs asynchronously). Lua uses coroutines for async operations, not callbacks or promises.

3. **Client/server from day one.** The editor core (server) knows nothing about rendering or input. Clients send raw input events; the server interprets them through the Lua keybinding layer and responds with state changes. This separation is structural, not optional — even the terminal UI is a client communicating over the protocol. Initially the client and server may share a process, but the protocol boundary exists from the first line of code. See "Protocol Discipline" below for the rules that keep this true.

4. **Structurally aware.** Tree-sitter is a first-class citizen, not a bolted-on feature. The syntax tree is the primary model for understanding code structure, enabling structural navigation, smart selection, and syntax-aware editing operations.

5. **Customizable editing model.** Iota ships with minimal, sensible default keybindings (enough to edit, navigate, save, and quit). Vim and Emacs keybinding packages are available but not imposed. The editor's primitives (states, operators, motions, text objects, keychords) support both modal and modeless editing naturally.

6. **No major/minor mode distinction.** Modes belong to categories with defined priority ordering (language < service < completion < UI). Keybindings use contextual `when` predicates and explicit fallthrough rather than a rigid hierarchy.

## Non-Goals (Aspirational / Post-1.0)

These features are part of the long-term vision but are explicitly out of scope for the initial release:

- GUI client (validates client/server but not needed for early adopters)
- Collaborative editing / CRDTs
- AI/LLM integration
- Package management system
- Transient UI framework (important enabling infrastructure, but post-initial-release)
- Magit-like git integration (emerges from transient + process management)

## Architecture Overview

```
┌─────────────────────────────────────────────────────────────────┐
│                        Client (Terminal)                        │
│  Renders state, captures input events, sends to server          │
└────────────────────────────┬────────────────────────────────────┘
                             │  Protocol (MessagePack over IPC)
┌────────────────────────────▼────────────────────────────────────┐
│                         Server Process                          │
│                                                                 │
│  ┌───────────────────────────────────────────────────────────┐  │
│  │                     Lua Runtime Layer                      │  │
│  │  ┌─────────────┐ ┌─────────────┐ ┌─────────────────────┐  │  │
│  │  │   Modes     │ │  Commands   │ │     Keybindings     │  │  │
│  │  ├─────────────┤ ├─────────────┤ ├─────────────────────┤  │  │
│  │  │  Operators  │ │   Hooks     │ │  Buffer Management  │  │  │
│  │  ├─────────────┤ ├─────────────┤ ├─────────────────────┤  │  │
│  │  │   Motions   │ │ Text Objects│ │    User Config      │  │  │
│  │  └─────────────┘ └─────────────┘ └─────────────────────┘  │  │
│  └───────────────────────────┬───────────────────────────────┘  │
│                              │                                  │
│  ┌───────────────────────────▼───────────────────────────────┐  │
│  │                    Rust Core Services                      │  │
│  │  ┌─────────────┐ ┌─────────────┐ ┌─────────────────────┐  │  │
│  │  │   Buffers   │ │ Tree-sitter │ │    LSP Client       │  │  │
│  │  │   (rope)    │ │             │ │                     │  │  │
│  │  ├─────────────┤ ├─────────────┤ ├─────────────────────┤  │  │
│  │  │    Undo     │ │   Search    │ │   Process/IO        │  │  │
│  │  ├─────────────┤ ├─────────────┤ ├─────────────────────┤  │  │
│  │  │  Coroutine  │ │    Diff     │ │   File Watching     │  │  │
│  │  │  Scheduler  │ │   Engine    │ │                     │  │  │
│  │  └─────────────┘ └─────────────┘ └─────────────────────┘  │  │
│  └───────────────────────────────────────────────────────────┘  │
└─────────────────────────────────────────────────────────────────┘
```

## Directory Structure

```
iota/
├── Cargo.toml                  # Workspace manifest
├── crates/
│   ├── iota-core/              # Buffer, undo, region, cursor primitives
│   ├── iota-lua/               # mlua integration, coroutine scheduler
│   ├── iota-treesitter/        # Tree-sitter integration
│   ├── iota-lsp/               # LSP client
│   ├── iota-protocol/          # Client/server protocol definitions
│   ├── iota-server/            # Server binary
│   └── iota-tui/               # Terminal client
├── runtime/
│   ├── core/                   # Core Lua libraries (always loaded)
│   │   ├── buffer.lua          # Buffer manipulation API
│   │   ├── cursor.lua          # Cursor movement and positioning
│   │   ├── keymap.lua          # Keychord resolution and dispatch
│   │   ├── state.lua           # Modal state machine
│   │   ├── operator.lua        # Operator framework
│   │   ├── motion.lua          # Motion framework
│   │   ├── textobject.lua      # Text object framework
│   │   ├── mode.lua            # Mode definitions and composition
│   │   ├── hook.lua            # Event/hook system
│   │   ├── command.lua         # Command registry
│   │   ├── settings.lua        # Settings hierarchy and resolution
│   │   └── ...
│   ├── base/                   # Default keybindings (minimal, sensible)
│   │   └── init.lua
│   ├── vim/                    # Vim keybinding package
│   │   └── init.lua
│   └── emacs/                  # Emacs keybinding package
│       └── init.lua
├── docs/
│   ├── multiple-cursor-semantics.md   # Behavior of cursors × operators × LSP × undo
│   ├── lua-stdlib-design.md           # Lua API surface design notes
│   └── protocol.md                    # Protocol definition and versioning
└── tests/
```

## Protocol Discipline

The client/server split is structural, not aspirational. Maintaining it cheaply depends on rules that must hold from the first commit, even while client and server live in the same process.

**Rule 1: No `iota-core` type appears in any client-facing API.** Clients see only types defined in `iota-protocol`. If the TUI needs buffer content to render, it receives protocol messages carrying serializable representations — never `&Buffer`, never `BufferId` as a `SlotMap` key, never `ropey::RopeSlice`. The transport may be a Rust channel during in-process development, but the types on the wire are protocol types.

**Rule 2: The TUI links against `iota-protocol` and the transport abstraction, never against `iota-core`.** This is enforced at the crate dependency level in `Cargo.toml`. If the TUI needs something from the core, the protocol gains a message for it.

**Rule 3: In-process mode is a transport, not a shortcut.** The server still owns all state. The client still sends events and receives notifications. The only difference from out-of-process mode is that messages travel through an in-memory channel instead of a socket.

If these rules are maintained during Phases 1–3, extracting the server to its own process in Phase 4 is swapping the transport. If they are violated, Phase 4 is a partial rewrite. This is the single most expensive architectural mistake to make in this project.

## Rust/Lua Boundary

### Rust Core Responsibilities

Performance-critical data structures and system resource access:

- Buffer data structures (rope via `ropey`, wrapped in an abstraction layer to allow future CRDT backing)
- Undo tree (tree-structured, not linear)
- The async runtime and coroutine scheduler (tokio + mlua)
- Tree-sitter integration (parsing, tree management, incremental updates)
- LSP client protocol handling
- Client/server communication (MessagePack serialization, IPC)
- File I/O and process management (exposed as async primitives)
- Regex search engine (Rust's `regex` crate exposed to Lua)
- File watching (via `notify` crate)
- Encoding detection and transcoding (internal representation is always UTF-8)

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
- Syntax highlighting rules (tree-sitter queries exposed to Lua)
- All user configuration

### Boundary Crossing Patterns

When Lua needs Rust performance, use these patterns:

**Opaque handles with methods:** Expose Rust objects to Lua as userdata.
```lua
local matches = buffer:find_all("pattern", { regex = true })
for match in matches:iter() do
    match:replace("replacement")
end
```

**Bulk operations:** Single Rust call for batch work.
```lua
buffer:replace_all("pattern", "replacement", { regex = true })
```

**Query builders:** Accumulate constraints on the Rust side, execute as one operation.
```lua
local query = iota.query()
    :regex("fn\\s+(\\w+)")
    :in_syntax_node("function_definition")
    :case_insensitive()
local matches = buffer:find(query)
```

**Rust-backed cursors:** For iterating over large datasets without crossing the boundary per element.

### Boundary Cost Is Real

Every keystroke in an unextended iota still pays a boundary cost: input event → Rust → Lua dispatch → Lua keymap resolution → Lua command → Rust primitive. That is fine for a single cursor at 60fps. It may not be fine for 50 multi-cursors editing a large file, or for keyrepeat rates that exceed Lua dispatch throughput.

The plan is to let this be a Phase 5 profiling question, not an up-front optimization. But the contingency plans are named here so they exist before the problem does:

- **Compiled keychord tries.** The resolution of a keychord sequence to a command can be cached in Rust after the first traversal.
- **Inline hot commands.** Movement and insertion are small, frequent, and structurally uniform. If dispatch dominates profile traces, a short allowlist of commands can execute directly in Rust with Lua-facing hooks preserved.
- **Dual dispatch path.** A fast path for the common case (single cursor, unextended command, no `when` predicates) and a general path for the rest.

The two-domain model already accepts that microsecond latency matters interactively. If profiling shows the Lua dispatch path cannot hit that budget, the solution is architectural, not best-effort optimization.

## Interactive ↔ Background Handoff

The two-domain model is clean on paper and slippery in practice. Any data accessed from the synchronous interactive path cannot be behind an async lock, and any data produced by async background tasks has to reach the interactive path without blocking it.

The approved patterns for crossing the boundary:

**Snapshot hand-off.** The background task builds its result in isolated memory, then hands ownership across via a non-blocking channel (`crossbeam` or `tokio::sync::mpsc`). The interactive path drains the channel on each tick and applies updates. Diagnostics, completion candidates, and tree-sitter highlight updates all follow this pattern.

**Versioned state.** The interactive path reads a `parking_lot::RwLock<Arc<State>>`. Background tasks clone the `Arc`, compute against the snapshot, and `store` a new `Arc` on completion. Readers never block writers; stale reads are tolerated because the interactive path reads once per tick.

**Cancellation tokens, not interrupts.** Background tasks hold a cancellation token. User actions that invalidate in-flight work (typing during completion, moving during LSP hover) flip the token; the background task checks it at yield points and exits cleanly. No thread joins, no blocking.

**Forbidden:** holding any lock across an `.await` boundary (enforced by the `await_holding_lock` lint), using async mutexes, blocking on a channel from the interactive path, or sharing mutable state between domains by reference.

## Key Design Decisions

### 1. Coroutines for Async (Not Callbacks, Not Promises)

Lua async operations use coroutines. Extension authors write linear-looking code:

```lua
function fetch_definition()
    local result = lsp.goto_definition()  -- yields internally
    buffer.jump_to(result.location)
end
```

Rationale:
- Linear code appearance (no callback hell, no `.then()` chains)
- Natural cancellation: if the user cancels (`C-g` equivalent), the coroutine is simply not resumed
- Coherent stack traces for debugging
- Idiomatic Lua (coroutines are first-class)

The Rust coroutine scheduler resumes Lua coroutines when their awaited async operations complete.

### 2. Two-Domain Async Model

**Interactive domain:** Keystroke processing, cursor movement, basic text insertion. Requires microsecond response times. Runs synchronously on the main thread. Lua operations in this domain must never yield.

**Background domain:** Syntax highlighting, LSP communication, file indexing, formatting. Tolerates millisecond delays. Runs asynchronously via the coroutine scheduler.

The guiding principle: *anything in the keystroke-to-screen pipeline gets synchronous, fast-path treatment. Everything else can be async.*

### 3. Actors Are Not Used Pervasively

Actors are appropriate only for specific subsystems with genuine isolation needs (e.g., LSP server processes, file I/O workers). The editor core uses direct synchronous access for interactive operations and targeted async for background work. Pervasive actor usage was rejected because it creates latency overhead, debugging complexity, and impedance mismatch with the Lua scripting model.

### 4. Views as Siblings, Not Buffer Children

Both buffers and views are owned by the editor core. Views hold a `BufferId` reference, not a direct reference to a buffer. This avoids circular references, works cleanly with Rust's borrow checker, enables easy view-buffer switching, and provides clean event flow when buffers change.

```rust
pub struct EditorCore {
    buffers: SlotMap<BufferId, Buffer>,
    views: SlotMap<ViewId, View>,
    buffer_views: HashMap<BufferId, HashSet<ViewId>>,
}
```

### 5. Mode Categories with Priority

Instead of Emacs's major/minor mode hierarchy:

```lua
mode.define("python", {
    category = "language",
    keybindings = { ["TAB"] = indent.line },
})

mode.define("copilot", {
    category = "completion",
    keybindings = {
        ["TAB"] = {
            action = copilot.accept,
            when = copilot.has_suggestion,
            -- falls through to lower priority if predicate fails
        },
    },
})
```

Priority resolution: language < service < completion < UI. Higher category wins. If a `when` predicate fails, the system tries the next binding in priority order.

### 6. Modal Primitives as First-Class Concepts

States, operators, motions, text objects, counts, and registers are core primitives, not vim-specific bolt-ons:

```lua
-- Operators receive a region and act on it
operator.define("delete", {
    action = function(region)
        register.set('"', region:text())
        region:delete()
    end,
})

-- Motions return a region
motion.define("word", {
    action = function(cursor)
        local start = cursor:position()
        cursor:forward_word()
        return region.new(start, cursor:position())
    end,
})

-- Text objects define inner/around variants
textobject.define("word", {
    inner = function(cursor) ... end,
    around = function(cursor) ... end,
})
```

These primitives support vim emulation, Emacs-style editing, kakoune-style selection-first editing, structural editing (paredit), and multiple cursors — all from the same foundation.

### 7. Multiple Cursors from Day One

The command model assumes "a list of cursors, usually with one element." Operators and motions operate over all active cursors. This is a Phase 1 design decision to avoid painful retrofitting.

**This decision has tendrils that must be designed, not discovered.** See `docs/multiple-cursor-semantics.md` for the authoritative behavior specification, which must exist before Phase 2 begins. That document resolves:

- **Undo with multiple cursors.** Undo restores cursor state, which for N cursors is a set of (position, anchor, direction, selection type) tuples. The undo tree node carries this state.
- **Edit ordering.** When N cursors perform edits, the edits must be applied in an order (typically reverse positional) that keeps subsequent positions valid. The core applies this normalization; Lua commands operate against a logical "before" state.
- **LSP interactions.** LSP has no concept of multiple cursors. Each LSP operation has a documented multi-cursor policy: `goto_definition` acts on the primary cursor only; `rename` operates over all cursors with disambiguation; `hover` follows the primary cursor; `format` ignores cursors and acts on the buffer. Policies live in the LSP mode, not scattered across commands.
- **Operator-motion-count combinatorics.** `3d2w` with 5 cursors runs the operator once per cursor, each with the same count. `.` with N cursors replays the last operation per cursor. Dangerous combinations (e.g., `.` across a file with 1000 active cursors) prompt before executing if the resulting edit set exceeds a configurable threshold.

### 8. Client/Server Protocol

Clients send raw input events:
```
KeyEvent { key: "d", modifiers: [] }
KeyEvent { key: "3", modifiers: [] }
KeyEvent { key: "w", modifiers: [] }
```

The server interprets these through the Lua keybinding layer and responds with state changes. Semantic meaning lives entirely on the server side. The protocol uses MessagePack serialization over Unix sockets / named pipes (via the `interprocess` crate).

The protocol must support both character-grid terminals and future pixel-level GUI clients without redesign. Viewport management uses logical positions (line numbers, possibly fractional) rather than pixel coordinates.

### 9. Settings Hierarchy

Resolution order (later overrides earlier):

```
Global defaults → Workspace/project settings → Mode settings → Buffer-local settings
```

The workspace level exists in the hierarchy from the start, even before full workspace management is implemented. In the initial release, there is one implicit workspace.

**Plurality is a test requirement, not an aspiration.** The settings API must support multiple workspaces in Phase 1 even though only one is addressable from the UI until Phase 11. A `#[ignore]`d test that creates two workspaces, sets conflicting settings in each, and verifies resolution lives in the test suite from Phase 1 onward. When it is un-ignored in Phase 11, it must pass without API changes. If it would require API changes, the API was wrong and it's cheaper to fix it now.

### 10. Buffer Abstraction Layer

Buffers use `ropey` internally but are wrapped in an abstraction layer. This allows the backing implementation to change in the future (e.g., to a CRDT-backed structure for collaborative editing) without rewriting the Lua-facing API.

### 11. Encoding Handling

Iota works in UTF-8 internally (ropey is UTF-8 native). On file open:
- Detect encoding (BOM, heuristics, or explicit specification)
- Transcode to UTF-8 for editing
- Preserve original encoding as buffer metadata
- Transcode back to original encoding on save

**Files with invalid byte sequences do not silently round-trip lossy transformations.** On load, invalid bytes are replaced with U+FFFD and the buffer is marked with a `lossy_load` flag and a warning is displayed. Saving a `lossy_load` buffer is refused until the user either:

1. Acknowledges the transformation via an explicit command (`buffer.acknowledge_lossy_load()`), after which the save writes the UTF-8 content transcoded back to the original encoding, or
2. Chooses an explicit encoding override (save as UTF-8, save as another encoding), or
3. Discards the buffer.

A future hex/binary mode for files that cannot be represented as text at all is aspirational. The policy above applies to files that are *mostly* text with some invalid bytes — the common case that bites when unhandled.

### 12. Error Handling Strategy

**Lua command errors:** Caught at the command dispatch boundary. The editor remains in a consistent state. Errors are reported to the user via the message area.

**Hook errors:** Isolated. A failing hook handler does not prevent other handlers from running. The user sees a warning.

**Coroutine errors:** The scheduler catches errors from async tasks and reports them without crashing the editor.

**Debug mode:** A global `debug` flag enables full Lua tracebacks.

**Principle:** No Lua error should ever crash the editor or leave it in an inconsistent state.

### 13. Configuration

Pure Lua. The user's `init.lua` is the entry point for all configuration. No TOML/YAML layer — if someone wants to load a TOML config file, they can use a Lua library. One language, one way to configure things.

## Suggested Dependencies

| Purpose         | Crate                           |
|-----------------|---------------------------------|
| Rope            | ropey                           |
| Lua             | mlua (with async feature)       |
| Async runtime   | tokio                           |
| Terminal UI     | ratatui + crossterm             |
| Tree-sitter     | tree-sitter                     |
| LSP types       | lsp-types                       |
| Serialization   | serde, rmp-serde (MessagePack)  |
| IPC             | interprocess                    |
| Regex           | regex                           |
| File watching   | notify                          |
| Stable IDs      | slotmap                         |
| Sync primitives | parking_lot (replaces std Mutex/RwLock) |
| Channels        | crossbeam (for sync paths), tokio::sync (for async) |
| Paths           | camino (UTF-8 path types)       |
| File operations | fs_err (error messages with paths) |

## Testing Strategy

**Unit tests:** Rust-level tests for buffer operations, undo tree, protocol serialization, encoding detection.

**Integration tests:** Lua-level tests that exercise editor behavior through the Lua API. These tests are the primary correctness verification — if behavior is defined in Lua, test it in Lua.

**Protocol tests:** Verify client-server communication, state synchronization, and reconnection behavior.

**Property-based tests:** For buffer operations (insert/delete at random positions and sizes should never corrupt state) and undo (any sequence of edits followed by the same number of undos should restore original state).

**Boundary discipline tests:** A CI check that fails if `iota-tui`'s `Cargo.toml` declares a dependency on `iota-core`, or if any protocol message type contains a type from `iota-core`. The client/server split is enforced by the build, not by convention.

**Distribution tests:** When vim/emacs keybinding packages exist, integration tests exercise features through both binding sets to verify parity.

**Forward-compatibility tests:** Tests for features scheduled for later phases live in the suite as `#[ignore]`d tests from the phase where the underlying API exists. Example: a two-workspace settings test from Phase 1 that gets un-ignored in Phase 11. If it stops compiling against the current API, the API changed incompatibly with future plans.

## Reference Extension: Speculative Design Artifact

Before the Lua-facing API is implemented, a speculative extension is written in Lua against the API that is *intended* to exist. This document lives at `docs/reference-extension.md` and serves as the concrete worked example that every API decision is tested against.

The reference extension is a surround-style text object plugin (approximately the scope of vim-surround): adding, changing, and deleting surrounding pairs (quotes, brackets, tags) with motion and text-object integration, dot-repeat support, and a registration mechanism for users to add their own pair types.

If the reference extension cannot be written cleanly against the API design, the API is wrong. Every API change during Phases 1–3 is tested against the reference extension before being merged. The extension does not need to *run* — it needs to *compile under review* as a thought experiment that forces the API surface to justify itself.

## Code Style

**Rust:**
- Follow standard Rust conventions (rustfmt, clippy)
- Use `thiserror` for error types
- Async functions only in the background domain; synchronous functions in the interactive path

**Rust Lint Policy:**

The workspace enforces strict lints via `[workspace.lints.clippy]` in the root `Cargo.toml`:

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

Each crate inherits these via `[lints] workspace = true`.

**Clippy disallowed types and methods** are configured in the workspace-level `clippy.toml`:

- **No `std::sync::Mutex` or `std::sync::RwLock`** — use `parking_lot::Mutex` / `parking_lot::RwLock` for better performance and features.
- **No `tokio::sync::Mutex` or `tokio::sync::RwLock`** — async locks are forbidden. Use channels and message passing instead.
- **No `std::sync::mpsc`** — use `crossbeam` channels (sync contexts) or `tokio::sync::mpsc` (async contexts).
- **No `std::rc::Rc` or `std::cell::RefCell` in core/server crates** — these types are !Send and prevent moving data across thread boundaries, which is a footgun given the two-domain model. `Arc` and `parking_lot::Mutex`/`RwLock` cover the equivalent use cases. `iota-tui` and other single-threaded client crates may use `Rc`/`RefCell` where appropriate.
- **No `std::path::Path` or `std::path::PathBuf`** — use `camino::Utf8Path` / `camino::Utf8PathBuf` for UTF-8 paths.
- **No `std::fs` methods** (`read_to_string`, `write`, `read`, `read_dir`, `create_dir`, `create_dir_all`, `remove_file`, `remove_dir`, `remove_dir_all`, `copy`, `rename`, `metadata`, `symlink_metadata`, `canonicalize`, `hard_link`, `soft_link`, `File::open`, `File::create`, `OpenOptions`) — use `fs_err` equivalents so error messages contain file paths.
- **No `std::thread::sleep`** — use `tokio::time::sleep` to avoid blocking the runtime.
- **No `std::net::TcpStream`** — use `tokio::net::TcpStream` to avoid blocking the runtime.

**Error handling in Rust:**
- No `.unwrap()` or `.expect()` — propagate errors with `?` or handle them explicitly.
- No `panic!()`, `todo!()`, or `unimplemented!()` in library code.
- No `dbg!()`, `println!()`, or `eprintln!()` — use structured logging instead.

**Lua:**
- Module-based organization with explicit exports
- Snake_case for functions and variables
- Consistent patterns for defining commands, modes, keybindings
- Document all public API functions

## Open Design Questions (Resolve Before Phase 1)

These questions must be resolved before writing production Rust code. They are tracked here rather than in the project plan because they shape the API surface rather than the implementation schedule.

- **Lua standard library design.** What modules exist? What are the naming conventions? How do errors propagate across the Rust/Lua boundary? See `docs/lua-stdlib-design.md`. This determines the API surface every third-party extension will be written against. Getting it wrong means a painful breaking change or a painful legacy burden.
- **LuaJIT vs Lua 5.4.** `mlua` supports both. LuaJIT is faster but stuck on 5.1 semantics; 5.4 has integers, better scoping, and active maintenance. Decide before Phase 1.
- **Protocol: notification-only or hybrid.** Some operations may need request/response semantics (e.g., "give me completions at this position"). Decide whether the protocol is purely notification-based with a request-id correlation pattern, or allows explicit request/response.
- **Undo boundary policy.** What constitutes an undo boundary — per-keystroke, per-command, per-pause-in-typing? Configurable via Lua, but the default must be chosen.

## Architecture Decision Log

| Decision | Choice | Rationale |
|----------|--------|-----------|
| Core language | Rust | Performance, safety, concurrency |
| Scripting language | Lua (via mlua) | Embeddable, fast, first-class coroutines, minimal but coherent |
| Async model for Lua | Coroutines | Linear code, natural cancellation, idiomatic Lua. Callbacks rejected (Emacs Lisp experience). Promises rejected (still structurally callbacks). |
| Text storage | Ropey (behind abstraction) | O(log n) operations, thread-safe, Unicode support. Abstraction layer allows future CRDT backing. |
| Actor model | Rejected for core | Latency overhead, debugging complexity, scripting impedance mismatch. Used only for isolated subsystems. |
| Mode system | Categories + predicates | Avoids Emacs major/minor rigidity. Priority ordering with `when` predicates and fallthrough. |
| View ownership | Siblings (editor owns both) | Clean borrow checker semantics, flexible view-buffer switching, clean event flow. |
| Undo model | Tree-structured | Supports both vim and emacs undo semantics from a shared primitive. |
| IPC serialization | MessagePack | Compact, fast, cross-language. Follows Neovim precedent. |
| Configuration format | Pure Lua | One language for everything. No TOML/YAML layer. |
| Default keybindings | Minimal base set | Ships usable out of box. Vim/Emacs are opt-in packages, not imposed defaults. |
| Multiple cursors | Designed from Phase 1, semantics spec'd in docs/ | Command model assumes cursor list. Retrofitting is prohibitively expensive. Semantics are non-obvious and must be documented before implementation. |
| Encoding | UTF-8 internal, transcode on I/O, lossy-load flag | Matches ropey. Original encoding preserved as metadata. Lossy loads cannot save silently. |
| Error handling | Catch at dispatch boundary | No Lua error crashes the editor. Hooks error-isolated. Debug flag for tracebacks. |
| Protocol discipline | Crate-level enforcement | TUI cannot depend on core. Protocol types on the wire even in-process. Phase 4 becomes a transport swap instead of a rewrite. |
| Boundary cost mitigation | Profile in Phase 5, contingencies named up front | Lua dispatch has a per-keystroke cost. Compiled tries, inlined hot commands, and dual dispatch paths are pre-authorized responses if profiling demands them. |
