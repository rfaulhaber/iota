# TUI Client — Design (Slice D-10, a Phase 5 pull-forward)

Status: drafted 2026-07-07. The first *real* client: an interactive terminal
editor over the existing protocol, so iota is something you can actually sit in
and use. Pulled forward from Phase 5 (the plan's socket/split Phase 4 is
deliberately *not* a prerequisite — see below).

## Why now, and why not Phase 4 first

Everything between the walking skeleton and a usable editor is the *client*. The
debug client is line-buffered (`read_line`): you drive it by typing `:key dw`↵.
The server, the protocol (`ViewDelta`/`ViewSnapshot`/styled spans, D-3/TS-3), and
the client-side read model (`iota-client::ViewState`) are all done. What is
missing is a client that captures real keystrokes and paints full-screen.

The socket transport (Phase 4) is orthogonal: the in-process transport already
works, and a local interactive editor needs no sockets. So the TUI runs
**in-process**, exactly like the debug client, and Phase 4 stays deferred.

## Protocol discipline (Rule 2)

`iota-tui` is a **client crate**: it depends only on `iota-client` and
`iota-protocol` (plus `ratatui`/`crossterm`), never on `iota-core`/`iota-server`.
It is a library exposing `run(client)`; the **root `iota` binary** — the one
place allowed to see both worlds — wires the server in-process, connects a
`Client`, and hands it to either `iota_tui::run` (default) or
`iota_debug_client::run` (`--debug`). When the server moves out of process
(Phase 4), only the root binary changes.

## Event-loop model

The client exposes `send_key`, `tick()` (blocks for the one render the server
emits per input — the deterministic sync point), `drain()` (non-blocking), and
`is_running()`. The loop:

```
setup terminal (raw mode + alternate screen + panic hook that restores both)
loop:
  terminal.draw(render::draw(client))          # paint the cached ViewState
  if event::poll(≈100ms)?:
    Key(k) if Ctrl-Q            -> break         # TUI-local quit (no server quit yet)
    Key(k)                      -> send_key(to_protocol(k)); tick()   # one render back
    Resize                      -> (next draw picks up the new size)
  else:
    drain()                                      # apply any async server pushes
  if !is_running(): break                        # server Shutdown
teardown terminal
```

**Every key is a raw event sent to the server** — the TUI interprets nothing
(clients send input, semantics live on the server). In `normal` a `Char` is a
command; in `insert` the server's fallback self-inserts it. Blocking `tick()`
after each key is fine over the in-process channel; when async pushes exist
(diagnostics, background highlight) they arrive via `drain()` between keys.

## Key translation (`key.rs`, pure + unit-tested)

`to_protocol(crossterm::KeyEvent) -> Option<protocol::KeyEvent>`:

- Only `Press`/`Repeat` kinds (drop `Release`, else doubled input).
- `Char(c)` → `Char(c)`; a shifted char already carries its case, so `shift` is
  dropped for `Char` (mirrors the server's `key_token`, which never emits `S-`
  for printables) but kept for named keys.
- `Enter/Tab/Backspace/Delete/Esc/Up/Down/Left/Right/Home/End/PageUp/PageDown` →
  the matching named `KeyCode`; `F(n)` → `Function(n)`; anything else → `None`.
- Modifiers: crossterm `CONTROL/ALT/SHIFT/SUPER|META` → `ctrl/alt/shift/meta`.

## Render (`render.rs`, ratatui, headless-testable via `TestBackend`)

`draw_view(frame, area, view, style_of, status_line)` is pure over its inputs so
a `TestBackend` test can assert cell contents/colors without a terminal:

- Text area = all rows but the last. Row `y` shows buffer line `top_line + y`
  from the cache, its `StyledSpan`s mapped to ratatui `Span`s via the palette
  (`Rgb`→`Color::Rgb`, bold/italic/underline→`Modifier`). Lines past EOF (absent
  from the sparse cache) render blank.
- Last row = the status line: `message` when non-empty, else `status` (which
  carries the vim mode indicator, the `:` command line, and command results).
- The terminal cursor is placed at the primary cursor: `(area.x + column,
  area.y + (line - top_line))`, clamped to the text area. `column` is a
  grapheme-column (§`CursorMarker`), taken as a display column for v1.

## Verification

Interactive use needs a real terminal, so the gauntlet's evidence is: `key.rs`
unit tests (translation), a `render.rs` `TestBackend` test (a styled `ViewState`
paints the expected cells + cursor position), a clean build, and the boundary
check (no `iota-core` dep). Playing with it is `cargo run` in a terminal.

## Deferred (v1 gaps)

- Wide/zero-width graphemes in cursor-column math (assumes one cell per column).
- Scrolling is whatever the server sends; no client-driven viewport, no
  horizontal scroll, no line numbers / `~` past-EOF markers.
- No splits/windows (single primary view), no mouse, no bracketed paste
  (`send_text`), no `:q` (quit is TUI-local Ctrl-Q until a server lifecycle
  command exists).
- Stale `message` persists on the status line until the next status write (no
  timed clear).
