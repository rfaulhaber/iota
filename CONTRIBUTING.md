# Contributing to iota

iota is in alpha and the design is still moving. What that means for
contributions right now:

- **Bug reports and issues are very welcome** — especially from daily
  driving. A report that includes the `--debug` client's output or a
  failing test is gold.
- **Bug-fix and known-issue PRs are welcome.** Small, tested, in the
  style of the surrounding code.
- **Feature work should start as a conversation** (an issue), not a
  PR. Most subsystems have a design document with a decision table;
  features that fight those decisions will be declined even when the
  code is good. `ARCHITECTURE.md` is the map, `DESIGN.md` and `docs/`
  are the law.

## Getting started

Stable Rust (edition 2024) is the only requirement; grammars are
compiled in. With Nix, `nix develop` provides the toolchain.

```
cargo build --workspace          # build everything
cargo run --bin iota             # run the editor (TUI, in-process)
cargo run --bin iota -- --debug  # the line-oriented debug client
cargo test --workspace           # the full suite
```

The debug client doubles as the protocol harness: `:cmd <name>` runs
any editor command, `:key <chars>` sends keys, `:bench N <key>` measures
round-trip latency. It is the fastest way to reproduce and demonstrate
server-side behavior.

## The gauntlet

Every change lands green on all three, in this order:

```
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
```

CI additionally enforces: the **protocol boundary** (no client crate
may depend on `iota-core`, checked against the resolved dependency
graph), **license metadata** on every workspace package, **client-crate
portability** (`cargo check --target` for macOS and Windows on every
push — the dev-shell toolchain carries both targets, so the same check
runs locally), and the full test matrix on Linux (macOS/Windows gate
`main`).

## Rules that will bite you if you don't know them

- **The workspace lints are strict and non-negotiable**: no
  `unwrap`/`expect`/`panic!` in library code, no `println!` (structured
  logging only), no `std::sync` locks (use `parking_lot`), no async
  locks at all (use channels), no holding any lock across an `.await`,
  `camino` paths instead of `std::path`, `fs_err` instead of bare
  `std::fs`. Clippy denies all of it; see `Cargo.toml` and
  `clippy.toml` for the full list.
- **The wire protocol is frozen.** A golden-message corpus pins the
  encoded bytes of every message; if your change moves a pin, you are
  making a protocol change, and at this stage the answer is almost
  certainly to find another way.
- **Async work follows the two-domain model** (`ARCHITECTURE.md`,
  `DESIGN.md` §4): nothing on the keystroke path may block, background
  results cross by snapshot hand-off, cancellation is token-checked.
- **Lua is where editor behavior lives.** If a thing can be policy in
  `runtime/`, it does not get hardcoded in Rust — the engine grows
  neutral mechanisms, packages own opinions. Lua conventions: snake_case,
  module tables with explicit exports, programmer errors raise while
  environmental failures return `nil, err` (`DESIGN.md` §9).
- **Scripted GUI smokes run on a private Xvfb display** (`Xvfb :99` +
  `DISPLAY=:99` for the GUI, xdotool, and screenshots), never against
  your live session — synthetic input on a live display races your
  real typing, and headless is also less flaky (no window manager, no
  focus races; the real GPU presents to Xvfb fine). Recipe and the two
  exceptions that still need a real compositor: `docs/gui.md` §6.

## How changes land

Substantial work starts by extending the owning design doc — a short
section with a decision table — and lands as a slice: design, then
implementation with tests, then an as-built note recording what
changed en route. Behavior defined in Lua is tested at the Lua level;
`docs/divergences.md` tracks any deliberate code↔design gaps. Reading
one recent slice section (e.g. `docs/tui.md` §W-1 or
`docs/async-loop.md` §9) shows the whole shape.

## Conduct

The project follows the [Contributor Covenant](CODE_OF_CONDUCT.md).

## License

iota is AGPL-3.0-or-later, including the bundled Lua runtime — the
project's position is that extensions to the editor should stay open.
By contributing you agree to license your work under the same terms.
