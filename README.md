# iota

A modern, extensible text editor written in Rust with Lua scripting.

Nearly all editor behavior — cursor movement, keybindings, modes,
operators, window management — is Lua, and your `init.lua` speaks the
same API the editor itself is built from. The Rust core keeps it fast:
rope buffers, a tree-structured undo, tree-sitter, and an async runtime
that never lets background work block a keystroke. The editor is
client/server from the ground up; the terminal UI is just the first
client of a frozen protocol.

> **Status: alpha.** Daily-drivable for the brave: editing, syntax
> highlighting, structural navigation, search/replace, splits, vim and
> CUA keymaps. No LSP or completion yet. The gaps we ship knowingly are
> in [`KNOWN-ISSUES.md`](KNOWN-ISSUES.md); everything that breaks a
> config is recorded in [`CHANGELOG.md`](CHANGELOG.md).

## What's different

- **Lua all the way down.** Not a plugin API bolted onto a core — the
  editor's own movement commands, keymaps, and window policy are Lua
  you can read, override, or replace. Configuration is pure Lua; there
  is no TOML/YAML layer.
- **Never blocks.** Keystrokes run in microseconds; file IO, project
  search, and parsing run in the background. A command that waits
  gets demoted, not your typing. `C-g` cancels everything pending,
  globally.
- **Client/server with a frozen protocol.** The MessagePack-RPC wire
  format is frozen at 1.0-beta and pinned by a golden-message corpus in
  CI — tooling you build against it won't rot. Run in-process (the
  default), or as a daemon with attached clients, including tmux-style
  shared-view mirroring.
- **Tree-sitter as the structural model.** Incremental parsing,
  highlighting with language injections (markdown fences highlight in
  their own grammar), syntax-aware indentation. Bundled grammars:
  rust, lua, markdown, toml, json.
- **An editing model, not a religion.** States, operators, motions,
  text objects, counts, and registers are neutral engine primitives. A
  modeless CUA-style keymap is the out-of-box default; `require("vim")`
  gets you modal editing; the same primitives are built to express
  emacs/kakoune/helix styles. (No emacs package exists yet — planned.)

## What works today, what doesn't

| | |
|---|---|
| Editing, multiple cursors, tree undo | ✅ |
| Syntax highlighting + injections, indentation | ✅ |
| Incremental search, project search, replace | ✅ |
| Splits/windows, mouse, clipboard, bracketed paste | ✅ |
| vim package (modal, counts, registers, ex basics) | ✅ |
| CUA default keymap | ✅ |
| Layout/window scripting from Lua | ✅ |
| LSP, completion | ❌ planned (next phases) |
| emacs keymap package | ❌ planned |
| `:s` in the vim package | ❌ deferred |
| Mouse-drag window resize | ❌ known issue |

## Install

From source, with stable Rust (edition 2024):

```
cargo build --release
./target/release/iota
```

Or with Nix: `nix run` / `nix build` (a dev shell is `nix develop`).
Pre-built binaries are planned for the tagged release.

## Quick start

```
iota                 # scratch buffer, CUA-style defaults
iota -f src/main.rs  # open a file
iota --debug         # line-oriented debug client / protocol REPL
```

Out of the box: `C-s` save, `C-o` open, `C-z`/`C-y` undo/redo,
`C-c`/`C-x`/`C-v` clipboard, shift-arrows select, `C-q` quit, `C-g`
cancel.

Configuration lives at `$IOTA_CONFIG`, else `$XDG_CONFIG_HOME/iota/`,
else `~/.config/iota/` — an `init.lua`:

```lua
require("vim")  -- modal editing

-- The same API the editor is written in:
iota.keymap.base["C-t"] = { run = "split" }
```

Until BETA the Lua API may change between releases; every breaking
change is listed in the changelog.

## Documentation

| | |
|---|---|
| [`ARCHITECTURE.md`](ARCHITECTURE.md) | The shape: client/server, two-domain async, Rust/Lua boundary |
| [`DESIGN.md`](DESIGN.md) | Authoritative technical design |
| [`docs/`](docs/) | Subsystem deep-dives (async loop, keymaps, tree-sitter, search, TUI) |
| [`CONTRIBUTING.md`](CONTRIBUTING.md) | Building, testing, and how changes land |
| [`iota-project-plan.org`](iota-project-plan.org) | Phase history and honest status |

## License

[AGPL-3.0-or-later](LICENSE), including the bundled Lua runtime —
extensions to iota are meant to stay open.
