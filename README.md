# iota

A modern, extensible text editor written in Rust with Lua scripting. The Rust
core provides performance-critical primitives and system access; nearly all
editor behavior is defined in Lua. The editor is client/server from the ground
up, async-first, and structurally aware (tree-sitter as a first-class citizen).

> Status: early development (Phase 1). The data-model primitives exist and are
> tested, but there is not yet a usable end-to-end editing loop. See the
> project plan for where things stand.
>
> The name "iota" is provisional — a final go/no-go is a Phase 0 decision.

## Documents

| Document                  | Role                                                           |
|---------------------------|---------------------------------------------------------------|
| `CLAUDE.md`               | Scope, goals, policies, decision log (orientation document).  |
| `DESIGN.md`               | Detailed technical design (authoritative on technical detail).|
| `iota-project-plan.org`   | Phased implementation path and current status.                |
| `docs/divergences.md`     | Where the code and `DESIGN.md` currently disagree.            |

## Layout

```
crates/
  iota-core/          # buffer, cursor, region, undo, encoding, file I/O
  iota-lua/           # mlua (Lua 5.4) integration, coroutine scheduler
  iota-protocol/      # client/server protocol (stub)
  iota-server/        # server binary (stub)
  iota-tui/           # terminal client (stub)
```

## Building

```
cargo build --workspace
cargo test --workspace
```

A Nix flake provides a dev shell (`nix develop`) and a package build
(`nix build`).
</content>
