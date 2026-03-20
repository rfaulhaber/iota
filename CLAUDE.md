# CLAUDE.md — Iota Editor

## What Is Iota?

Iota is a modern, extensible text editor written in Rust with Lua scripting. It draws inspiration from Emacs's philosophy of deep customizability while deliberately avoiding Emacs's architectural mistakes. Iota is not a fork or reimplementation of any existing editor — it is a new editor built from first principles.

The name "iota" reflects the project's ambition: something small that makes a meaningful difference.

## Project Goals

1. **Lua all the way down.** Nearly all editor behavior — including cursor movement, keybinding dispatch, mode switching, and text manipulation — is defined in Lua. The Rust core provides performance-critical primitives and system resource access; Lua provides everything else. Extension authors write the same kind of code the editor itself is built from.

2. **Async-first, never blocking.** User input is never blocked by background operations. The architecture distinguishes between an "interactive domain" (keystroke processing, cursor movement — microsecond responses, runs synchronously) and a "background domain" (syntax highlighting, LSP, formatting — tolerates millisecond delays, runs asynchronously). Lua uses coroutines for async operations, not callbacks or promises.

3. **Client/server from day one.** The editor core (server) knows nothing about rendering or input. Clients send raw input events; the server interprets them through the Lua keybinding layer and responds with state changes. This separation is structural, not optional — even the terminal UI is a client communicating over the protocol. Initially the client and server may share a process, but the protocol boundary exists from the first line of code.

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
└── tests/
```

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

### 10. Buffer Abstraction Layer

Buffers use `ropey` internally but are wrapped in an abstraction layer. This allows the backing implementation to change in the future (e.g., to a CRDT-backed structure for collaborative editing) without rewriting the Lua-facing API.

### 11. Encoding Handling

Iota works in UTF-8 internally (ropey is UTF-8 native). On file open:
- Detect encoding (BOM, heuristics, or explicit specification)
- Transcode to UTF-8 for editing
- Preserve original encoding as buffer metadata
- Transcode back to original encoding on save

Files with invalid byte sequences open with replacement characters and a warning. A future hex/binary mode is aspirational.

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
| Paths           | camino (UTF-8 path types)       |
| File operations | fs_err (error messages with paths) |

## Testing Strategy

**Unit tests:** Rust-level tests for buffer operations, undo tree, protocol serialization, encoding detection.

**Integration tests:** Lua-level tests that exercise editor behavior through the Lua API. These tests are the primary correctness verification — if behavior is defined in Lua, test it in Lua.

**Protocol tests:** Verify client-server communication, state synchronization, and reconnection behavior.

**Property-based tests:** For buffer operations (insert/delete at random positions and sizes should never corrupt state) and undo (any sequence of edits followed by the same number of undos should restore original state).

**Distribution tests:** When vim/emacs keybinding packages exist, integration tests exercise features through both binding sets to verify parity.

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
| Multiple cursors | Designed from Phase 1 | Command model assumes cursor list. Retrofitting is prohibitively expensive. |
| Encoding | UTF-8 internal, transcode on I/O | Matches ropey. Original encoding preserved as metadata. |
| Error handling | Catch at dispatch boundary | No Lua error crashes the editor. Hooks error-isolated. Debug flag for tracebacks. |
