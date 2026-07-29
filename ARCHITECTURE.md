# iota — Architecture Overview

This is the orientation document: enough of the shape to read the code
and the design docs with the right map in your head. Authoritative
technical detail lives in `DESIGN.md`; subsystem deep-dives live under
`docs/` (see the table at the end).

## What iota is

A text editor built from two languages with a sharp boundary between
them. The Rust core owns performance-critical data structures and
system access — buffers, undo, tree-sitter, the async runtime, the
protocol. Nearly everything a user would call "editor behavior" —
cursor movement, keybindings, modes, operators, text objects, window
policy — is Lua, and extension authors write the same kind of Lua the
editor itself is built from. Deep customizability is the point;
the architecture exists to make that cheap without making the editor
slow.

## The shape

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

(The diagram is the architecture's full intended shape — LSP and file
watching are later phases, not yet built. See Status below.)

The client/server split is structural, not a feature flag. Clients send
raw input events; all semantic meaning — what a keystroke does, what a
mode is — lives on the server, behind the Lua layer. The terminal UI is
a real client of the same protocol any other client would use, and a
deliberately crude line-oriented debug client is kept alive as the
scriptable protocol harness. The protocol is **frozen at 1.0-beta**: a
golden-message corpus in CI turns any accidental wire change into a
test failure.

Client crates never link the core. `iota-client`, `iota-tui`, and
`iota-debug-client` depend only on `iota-protocol` and `iota-client`,
and CI checks the resolved dependency graph to keep it that way. That
rule is what makes "run the server in another process" a transport
swap instead of a rewrite.

## The entity graph

**Workspaces** scope settings and group buffers. **Buffers** hold text
(rope-backed), undo history, and metadata. **Views** hold a cursor set
and a viewport into one buffer — cursors belong to views, never to
buffers, so two views of one buffer edit independently. **Clients**
attach windows to views; by default each client gets its own views, and
two clients may deliberately share one view for tmux-style mirroring.
Full data model: `DESIGN.md` §2–3.

## Two domains, one rule

Editor work is split by latency budget. The **interactive domain**
(keystroke dispatch, cursor movement, rendering state) runs
synchronously on the main thread in microseconds. The **background
domain** (file IO, project search, parsing large buffers, prompts)
tolerates milliseconds and runs on the async runtime.

The bridge is *yield demotion*: every command runs in a fresh Lua
coroutine, and a command that yields is demoted to the background at
that moment — the keystroke pipeline does not wait. A demoted command
must not assume the world held still while it slept: positions captured
before a yield are marks that remap across edits, and stale raw offsets
raise rather than corrupting. Cancellation is "simply don't resume":
`C-g` drops every parked command and flips the cancellation tokens of
their background jobs. Full semantics: `DESIGN.md` §4 and
`docs/async-loop.md`.

Data crosses the domain boundary by snapshot hand-off and versioned
state — never by shared mutable reference, never by holding a lock
across an await (workspace lints enforce this mechanically).

## The editing model

The engine ships primitives, not a paradigm: states, keymaps with
`when` predicates and explicit fallthrough, operators, motions, text
objects, counts, and registers. There is no major/minor mode
distinction — modes belong to categories with a priority order. The
neutral base layer is deliberately minimal; a modeless CUA-style
package is the no-config default, the vim package is one
`require("vim")` away, and the same primitives are meant to express
emacs/kakoune/helix styles without patching Rust. Keymap engine design:
`docs/keymap-state-mode.md`; multi-cursor semantics:
`docs/multiple-cursor-semantics.md`.

## Syntax

Tree-sitter is the primary model for understanding code structure, not
an overlay. Parsing is incremental and version-stamped, moves to the
background for large buffers, and supports language injections as a
small forest of trees per buffer (markdown fences highlight in their
own grammar). Highlight *policy* — which capture maps to which style —
is Lua; query execution is Rust. Design: `docs/treesitter.md`.

## Where the detail lives

| Document | Owns |
|----------|------|
| `DESIGN.md` | Data model, execution pipeline, protocol, undo, settings, encoding, invariants |
| `docs/async-loop.md` | The server event loop, effect attribution, background parsing, global cancel |
| `docs/keymap-state-mode.md` | Keymap/state/mode resolution and dispatch |
| `docs/multiple-cursor-semantics.md` | Cursors × operators × counts × registers × undo × views × clients |
| `docs/treesitter.md` | Tree-sitter integration, injections, indentation |
| `docs/search.md` | Incremental search, replace, project search |
| `docs/tui.md` | The terminal client and window management |
| `docs/divergences.md` | Where code and design currently disagree |
| `iota-project-plan.org` | Phase history and current status, decision ledgers |

## Status

Phases 1–7 are complete: the editor is a daily-drivable terminal
editor with syntax highlighting, structural navigation, search, splits,
and the vim/cua packages, at alpha quality. LSP and completion are the
next major phases. `KNOWN-ISSUES.md` lists the gaps shipped knowingly.
