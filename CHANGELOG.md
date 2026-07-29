# Changelog

Notable changes to iota, newest first.

**The stability promise this file backs:** the client/server wire
protocol is frozen (1.0-beta, enforced by a golden-message corpus in
CI), but the Lua configuration and extension API are explicitly
unstable until BETA. Any release that breaks a working `init.lua` or
extension lists the break in a **Breaking** subsection here — if it
isn't listed, it shouldn't have broken, and that's a bug.

## [Unreleased]

## [0.1.0] — unreleased (first public alpha)

The initial release: a usable client/server terminal editor for brave
early adopters. Syntax highlighting, structural navigation, and search
— no LSP or completion yet. Honest gaps ship documented in
`KNOWN-ISSUES.md`.

### Editor core

- Rope-backed buffers with a tree-structured undo history (per-command
  boundaries, insert coalescing), multiple cursors from day one, marks
  that remap across edits, UTF-8 internal encoding with lossy-load
  protection (a lossily-loaded buffer refuses to save until
  acknowledged).
- Client/server architecture over MessagePack-RPC: the terminal UI is a
  real client of the same frozen protocol any other client would use.
  In-process by default; `--mode daemon` / `--mode connect` for a
  separate server process, including tmux-style shared-view mirroring
  (`--mirror`).
- Async two-domain execution: keystrokes never wait on background work.
  Commands that yield demote to the background; `C-g` globally cancels
  everything pending.

### Scripting

- Lua 5.4 all the way down: cursor movement, keybindings, states,
  operators, motions, and text objects are Lua, driven from
  `init.lua`. Pure-Lua configuration — no TOML/YAML layer.
- Coroutine-based async for scripts (no callbacks): yielding commands
  park while file IO, project searches, and prompts run off-thread.
- Window scripting tools: ratio splits, a resize primitive, and layout
  save/restore as plain Lua tables; buffer enumeration via
  `iota.buffers()`.

### Editing model

- Paradigm-neutral engine: states, operators, motions, text objects,
  counts, and registers as first-class primitives. A modeless CUA-style
  keymap is the no-config default; the vim package (`require("vim")`)
  ships with normal/visual/operator-pending modes, counts, registers,
  and the classic window/search/ex-command bindings. No emacs package
  yet.

### Syntax, search, windows

- Tree-sitter as the primary structural model: incremental parsing
  (background for large buffers), highlighting, language injections
  (markdown fences highlight in their own language), syntax-aware
  indentation, structural describe commands. Bundled grammars: rust,
  lua, markdown, toml, json.
- Incremental search with live overlays, project-wide streaming search,
  buffer and project replace — all cancellable, none of it blocking a
  keystroke.
- Splits and windows with fractional layouts, focus-follows-click,
  mouse click-to-caret, bracketed paste, system-clipboard integration.

### Licensing

- AGPL-3.0-or-later across the workspace, including the bundled Lua
  runtime — extensions to iota are meant to stay open.
