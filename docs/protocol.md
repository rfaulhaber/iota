# Protocol & Client/Server Split (Phase 4 design)

> Status: drafted 2026-07-07. Expands `DESIGN.md` §6. Governs the Phase 4 work —
> promoting the in-process transport to real IPC, multi-client sessions, and
> connection lifecycle. Grounded in the code that exists (`iota-protocol`,
> `iota-server`, `iota-client`). The protocol did **not** freeze in Phase 4;
> it froze at the end of Phase 5 — see "Versioning & freeze" below.

## Versioning & freeze (1.0-beta, declared 2026-07-09)

The protocol froze at the close of Phase 5 (Slice G-5, per Rule 5 and
DESIGN §6.4). `PROTOCOL_VERSION` is **(2, 0)** — bumped from (1, 0) on
2026-08-11 by GC-P (`docs/gui.md` GU-1): the `Style` widening (underline
kind enum, `underline_color`, `strikethrough`), breaking under positional
encoding, done under the beta waiver below.

- **Additive changes bump minor.** Same-major connections negotiate down to
  the lower minor (P4-20): the server's `HelloResult` answers
  `min(server.minor, client.minor)`.
- **Breaking changes bump major** and require regenerating the golden pins
  *and* updating `GOLDEN_CORPUS_DIGEST` in `version.rs` — the corpus is
  armed: a digest test in `tests/golden.rs` self-scans the pinned hex
  literals (FNV-1a 64, currently 34 pins), so an accidental wire-format
  change fails two tests and cannot be "fixed" without deliberately
  touching the file that states this policy.
- **Beta waiver:** until the first public release, a breaking change needs
  the major bump and the pin/digest regeneration but no compatibility
  window — both clients are in-tree and update atomically. 1.0-final (at
  publication) removes the waiver; from then on a major bump needs a real
  migration story.
- A `Hello` with a mismatched major is rejected with
  `ProtocolError::IncompatibleVersion { server, client }` — pinned in the
  corpus and tested end-to-end.

## Current state (start of Phase 4)

The protocol seam is real but single-transport and single-connection:

- **`iota-protocol`** owns the wire contract: `FromClient`/`FromServer`
  envelopes (hybrid request + notification, decision #15), a MessagePack
  `codec` (`encode`/`decode`), connection-scoped epoch ids (never core slotmap
  keys), and the **in-process transport** (`ServerTransport`/`ClientTransport`,
  concrete structs over crossbeam channels).
- **`iota-server`** runs a *synchronous, single-connection* loop
  (`Server::run(transport)`): block on `recv`/`recv_deadline`, translate one
  message, render the focused view. A `Connection` holds the per-connection
  wire-id ↔ core-id table and per-view render state.
- **`iota-client`** wraps a `ClientTransport` + a per-view state cache; the TUI
  and debug clients are transport-agnostic consumers of `Client`.
- The root `iota` binary wires **one** in-process pair and runs server + client
  in one process on two threads.

What Phase 4 adds: a **socket transport** so server and client are separate
processes; a **multi-client** server; **shared/mirrored + per-client views**;
**connection lifecycle** (detach/reconnect); and the **remaining message
catalog** + protocol test suite.

## Slice plan

| Slice | Delivers |
|-------|----------|
| **F-1 (this doc's focus)** | Socket transport (framed MessagePack over `interprocess`) + `iota --daemon` / `iota --connect`, **single client**. The transport swap, proven end-to-end across two processes. |
| **F-2** | Multi-client server: an accept loop + connection multiplexing onto the single Lua thread; per-client `Connection`; shared editor state. Two `--connect` terminals see shared buffers. |
| **F-3** | Shared-view attachment (mirroring) + per-client views (DESIGN §3.2): `AttachView` request; independent views by default, mirrored on request. |
| **F-4** | Connection lifecycle: **persistent daemon** (survives zero clients), detach/reconnect, `DetachView` (mirror → own view), Lua-visible `quit`/`shutdown`, **shutdown-on-drop** transport teardown (the F-1 reader-thread leak), version-negotiation hardening. |
| **F-5** | Complete the message catalog: **server-initiated request plumbing** (`Prompt`, clipboard requests → the `"+`/`"*` registers) riding the yield-demotion machinery, `ModeChanged`/`CursorStyle`/`LayoutUpdate` emission, client-side handlers + protocol test suite and golden-corpus expansion. |

Multi-client (F-2) is the deep one: the Lua runtime is single-threaded (one Lua
state on the main thread), so connections cannot be thread-per-client touching
Lua. The intended model is **per-connection reader threads feeding one merged,
connection-tagged inbound channel** that the single loop drains — an extension
of F-1's reader-thread transport. F-1 deliberately lands the transport first so
F-2 is "add an accept loop + a connection tag," not a rewrite.

## Slice F-5: completing the message catalog

Every message DESIGN §6.2 promised now has a producer and a consumer. The deep
piece is **server-initiated requests**: `Prompt` and the clipboard requests
need a Lua command to suspend mid-execution, wait for a *protocol response*
(not a background job), and resume — the first real composition of the D-7
yield-demotion machinery with the wire. Everything else is emission and
policy: `ModeChanged`/`CursorStyle` from state transitions, a minimal
`LayoutUpdate`, the vim `"+`/`"*` clipboard registers the D-6a design
explicitly parked for this slice, and the golden/test-suite expansion the
Phase 5 freeze needs. **No wire-format changes** — the catalog types have
existed since D-3/F-1; F-5 makes them real.

### Decisions

- **P4-21 (server-initiated requests ride yield demotion).** A command calls
  `iota.prompt(message[, default])` or `iota.clipboard.read([register])`;
  the shim yields an effect table like any async primitive. The dispatcher
  recognizes these kinds and, instead of spawning a background job, records
  the request in a server-visible **`ClientRequests`** app-data queue tagged
  with the parked `CommandId` (`Parked.job` becomes `Option<JobId>` — there
  is no tokio job to cancel). The server drains the queue on the acting path
  (beside `UiEffects`), allocates a wire `RequestId` from its own counter
  (server→client ids are an independent number space per MessagePack-RPC),
  sends the `ServerRequest` to the **acting connection**, and records
  `RequestId → (ConnId, Option<CommandId>)` in a pending map. When
  `FromClient::Response` arrives — verified against the recorded `ConnId`,
  otherwise ignored — the answer becomes a resume value via a new public
  `Dispatcher::resolve(id, Option<String>)` seam over the existing resumption
  channel, and the response is handled as a full after-input step (pump,
  effects, render: the resumed command may edit). Everything downstream is
  inherited for free: `E_STALE` guards the resumed segment, `C-g` cancels the
  parked command (a late response resolves a dead id and is dropped — the
  existing stale-resumption rule), and F-4's `remove_session` resolves the
  departing connection's pending entries with `nil` so no coroutine parks
  forever on a vanished client. No answer timeout (local trusted clients;
  `C-g` is the escape hatch). Known inherited gap: the drain attributes
  requests to the acting session, so a command that slept *then* prompted may
  ask the wrong client — same attribution rule as `UiEffects`, resolved by
  the async server loop, not here. *(Resolved 2026-07-10, Slice AL-1:
  requests now relay to the parked command's owner — `docs/async-loop.md`
  AL1-4.)*

- **P4-22 (clipboard write is fire-and-forget).** `iota.clipboard.write(text[,
  register])` enqueues a `ClipboardWrite` entry **without yielding** — a yank
  to `"+` must not demote the command to await an `Ack` nobody consumes. The
  pending-map entry carries `CommandId: None`; the eventual `Ack` resolves
  nothing and is dropped. Ordering is safe unawaited: the transport is FIFO,
  so a subsequent `"+p`'s `ClipboardRead` is processed by the client after
  the write it depends on. The wire shape stays a request (per the §6.2
  catalog) — only the server's interest in the reply changed.

- **P4-23 (client handlers, decline defaults).** `Client` grows optional
  handlers — prompt, clipboard-read, clipboard-write — defaulting to today's
  auto-decline (`None`/`Ack`), so every existing client is behavior-identical
  until it opts in. The **debug client** becomes the reference implementation:
  a `Prompt` prints the question and reads the answer from its own stdin line
  stream (empty line = cancel/`nil`), and an **in-memory string** backs the
  clipboard (`:clip` prints it) — enough to smoke the full round trip in one
  terminal pair. The **TUI** implements clipboard *write* via **OSC 52**
  (no new dependency, works over SSH; terminals widely disable OSC 52 *read*
  for good reason, so read declines), and defers the modal prompt UI to
  Phase 5 — a declined prompt is a `nil` answer, which callers must handle
  anyway. First neutral use of the prompt: **`edit` with no argument prompts
  for the path** (base package); `nil` → "edit: cancelled" in the message
  area.

- **P4-24 (`ModeChanged` mirrors the D-9 transition queue).** State
  transitions are recorded in `StateTransitions` and consumed entirely inside
  `InputRouter::fire_state_hooks` — the server never sees them. The hook
  drain now *also* records `(view, to)` into a server-visible **`ModeChanges`**
  app-data queue (same pattern as `UiEffects`); the server drains it after
  input and sends `ModeChanged { view, mode }` to **every session whose
  focused core view is the transitioned view** — mirrors included, which is
  the point: a mirror shares cursors, so it must share the caret's mode
  context too. Chained hook transitions emit one message each; clients render
  the last. The client caches a per-view mode string (read model only; the
  status-line `-- INSERT --` text remains vim's `iota.status` policy,
  untouched).

- **P4-25 (`CursorStyle` is Lua policy over a view-tagged effect).** Which
  mode gets which caret shape is paradigm policy and must not live in Rust:
  a new `iota.cursor_style(view, shape[, blink])` pushes
  `UiEffect::CursorStyle { view, shape, blink }` (shape as a *string* —
  `iota-lua` stays protocol-type-free; the server parses to `CursorShape`,
  warns and skips on an unknown name). The vim package extends its existing
  mode-indicator hooks: `insert` enters → `bar`, exits → `block`. Routing
  matches P4-24 (every session focused on the view). The TUI applies it via
  crossterm `SetCursorStyle` (restoring the terminal default on teardown);
  the debug client appends the shape to its caret line — cheap and
  test-visible.

- **P4-26 (`LayoutUpdate`: minimal single-window emission).** The server
  pushes a one-window `Layout` (window 0 = the focused view, full drawable
  area from the last `Resize`) on `Hello`, `AttachView`, and `Resize`.
  Clients cache it; nothing renders differently yet — real split layouts are
  Phase 5 Lua window management. This exists so the message has a producer,
  a consumer, and a golden pin before the freeze, not because it is useful
  today.

- **P4-27 (vim `"+`/`"*` as clipboard-mediated registers).** Exactly the
  D-6a v1 gap closing on schedule (`keymap-state-mode.md` §9.4 deferred them
  to "the Phase 4 ClipboardRead/ClipboardWrite protocol requests"). In the
  vim register policy (if/else chains, matching the existing `"%` shape):
  *reads* — `iota.op.paste` gains a `"+`/`"*` branch issuing
  `iota.clipboard.read(name)` (the command demotes; on resume, `nil` →
  "clipboard unavailable" message and no edit); *writes* — `write_register`
  gains an early branch issuing `iota.clipboard.write` (fire-and-forget,
  P4-22). The clipboard sees **joined text** (multiple-cursor-semantics.md:
  slots joined with `\n`; linewise content carries a trailing `\n`) and a
  read produces a single slot (every cursor pastes the same text — the
  existing one-slot rule). The trailing-`\n` ⇒ linewise heuristic matches
  vim's own clipboard behavior. `"+` and `"*` are distinct names on the wire
  (`register: Option<String>`); what they mean is the client's affair (the
  debug client's fake backs both with one string).

- **P4-28 (protocol test suite + golden expansion).** Golden pins for every
  still-unpinned catalog variant (`StatusUpdate`, `MessageArea`, `ModeChanged`,
  `CursorStyle`, `LayoutUpdate`, `Shutdown`, `AttachView` request/response,
  `DetachView`, `Goodbye`, `ExecuteCommand`, `Resize`, `ViewportMoved`,
  `ServerRequest::{Prompt, ClipboardRead, ClipboardWrite}`,
  `ClientResponse::{Prompt, Clipboard, Ack}`, and an error response) — after
  F-5 the corpus covers the whole catalog, which is the freeze's regression
  net. Plus: a two-client **convergence** test (interleaved edits, both
  clients' final text identical), server-level prompt and clipboard round
  trips, a response-from-the-wrong-connection ignored, and
  disconnect-with-pending-prompt resolving `nil` (the command completes, the
  daemon does not wedge).

### Where code lives

The cross-chunk contract, pinned here so the pieces compose: `iota-lua` gains
`client_request.rs` — `ClientRequests` app-data queue of
`ClientRequestEffect::{Prompt { message, default, command }, ClipboardRead {
register, command }, ClipboardWrite { register, text } }` (installed in
`keymap::install`), `Dispatcher::resolve(&self, CommandId, Option<String>)`,
`state::ModeChanges` (drain → `Vec<(CoreViewId, String)>`), and
`UiEffect::CursorStyle { view, shape, blink }`; the prompt/clipboard shims
live in `runtime/core/command.lua` beside `iota.async`; register policy in
`runtime/vim`; the no-arg `edit` prompt in `runtime/base`. `iota-server`
owns the drains, the pending-request map, the `Response` arm, and the
P4-24/25/26 emission. `iota-client` owns the handlers and the mode/cursor/
layout caches; `iota-tui` OSC 52 + `SetCursorStyle`; `iota-debug-client` the
interactive prompt, the fake clipboard, and `:clip`. `iota-protocol` is
untouched except `tests/golden.rs`.

### Tests

`iota-lua`: a prompt effect parks the command and `resolve` resumes it with
the text / with `nil`; a clipboard write enqueues without parking;
`cancel_all` with a pending prompt drops the late resolution harmlessly; the
`ModeChanges` mirror records what hooks consumed. `iota-server`: prompt
round trip (command → `ServerRequest::Prompt` → answer → buffer carries it);
declined prompt; wrong-connection response ignored; disconnect-with-pending
resolves `nil`; `"+yy`/`"+p` full clipboard round trip against a scripted
client; `ModeChanged` + `CursorStyle` on vim `i`/`<esc>` (and delivered to a
mirror); `LayoutUpdate` on hello/resize; convergence. `iota-client`: handler
plumbing (a registered prompt handler answers; default declines); cache
updates. Golden: the P4-28 list. Live smoke: two `--connect --debug`
terminals — `"+yy` in one, `:clip` shows the line client-side, `"+p` pastes
it back; `:e<cr>` with no path prompts interactively and opens the answered
file; `i`/`<esc>` shows mode lines and a caret-shape tag; the TUI cursor
visibly changes shape in insert mode.

### As-built (2026-07-08)

Shipped as designed, in two waves (iota-lua/clients/golden in parallel, then
the server against the landed API). The feed step of `handle_client_message`
now returns a `Routed` outcome and the after-input work runs as `ServeLoop`
methods (`after_input` → pump, effects, request relay, mode changes, render
last; `handle_response` re-enters the same path, so a response-resumed
command's edits render and broadcast like any input). 58 new tests → 591
total; the golden corpus grew 23 pins to 32 and now covers the whole catalog.
Boundary/clippy/fmt clean.

**Deviations and catches worth recording.** (1) The no-arg `edit` prompt hit
a real E_STALE interaction: on the demoted path a `StaleGuard` is active on
resume, and `view:edit`'s wholesale buffer replacement made the subsequent
positional caret reset raise — fixed with `buffer:sync()` after a successful
load (a no-op on the synchronous path); exactly the documented re-sync rule,
found by the machinery working as specified. (2) A same-size `Resize`
produces no render (the snapshot trigger is a *changed* viewport), which
deadlocked an early convergence-test draft pinned to a redundant resize —
the test now resizes to a genuinely new size. (3) The debug client's caret
tag treats "the server has pushed any style" as non-default rather than
comparing against `Block`. (4) `emit_ui_effects` moved onto `ServeLoop` for
session-map access: `CursorStyle` routes to every session focused on the
tagged view (mirrors share the caret's shape); status/message stay
actor-only. Known edge inside the documented attribution gap: a quit and a
prompt queued in the same tick by *different* commands leaves the prompt in
the VM queue until the next input relays it. *(Closed 2026-07-10, Slice
AL-1: drains are per-segment, so two commands' effects can no longer share a
tick — `docs/async-loop.md` AL1-4.)*

Live smoke over a real daemon socket: `"+yy` landed the line (with its
linewise trailing newline) in the client's fake clipboard (`:clip` showed
it); `"+p` pasted it back through a genuine `ClipboardRead` round trip; the
caret tag flipped `[block]`/`[bar]` with `-- INSERT --` alongside; a
reconnect saw the persisted buffer, `:cmd edit` printed `File: `,
the answered path loaded ("opened …"), and an empty answer cancelled without
hanging; `shutdown` removed daemon and socket. TUI over a pty: DECSCUSR
steady-block on `<esc>`, steady-bar on `i`, default-shape reset on quit —
one each.

### Deferred

TUI modal prompt UI and real split layouts (Phase 5); OSC 52 clipboard
*read* (terminal support is scarce and off by default); a system-clipboard
crate (arboard) behind a feature if OSC 52 proves insufficient; request
timeouts (local clients; `C-g` cancels); effect/request attribution for
demoted commands (the async-server-loop rewrite owns it; *landed 2026-07-10,
Slice AL-1*).

## Slice F-4: connection lifecycle

The daemon becomes a *place your editing session lives*: it survives zero
clients (detach a terminal, reconnect later, state intact), tears connections
down cleanly (no leaked threads, no stale socket files), and gains the
lifecycle commands (`quit`, `shutdown`) that make leaving vs. stopping
first-class. This also closes the D-8 v1 gap ("`:q` — no server-side lifecycle
command yet") and retires the F-1 reader-thread leak, which a persistent daemon
upgrades from cosmetic to unbounded (two stranded threads per departed client,
forever).

### Decisions

- **P4-15 (persistence is a property of having a listener).** `serve`'s
  exit-when-empty rule (P4-11) applies only to the no-listener (in-process)
  path — the walking skeleton still exits when its one client leaves. With a
  listener, the loop runs until an explicit **shutdown**; an empty session set
  just means the daemon idles on `recv`. No daemonization (fork/setsid) — the
  user runs `iota --daemon` in a terminal or under a service manager. Because
  the accept thread owns the `SocketListener` and is blocked in `accept()` when
  shutdown arrives (so its `Drop` never runs), `run_daemon` removes the socket
  file itself after `serve` returns, preserving P4-5's no-stale-path invariant.

- **P4-16 (session teardown; the primary view is the durable seat).** When a
  session ends (`Goodbye`, disconnect, send failure), the server closes the
  connection's core views (`Editor::close_view`) **except** (a) the session
  primary and (b) any view another live session still references (today that
  is only the primary, via mirroring; the rule is written for the general
  case). The surviving primary — cursors, scroll — is what a reconnecting
  `--connect --mirror` resumes, tmux-style: buffers persist because the daemon
  persists, and the primary view persists so the *seat* does too. The
  which-views-to-close computation is a pure helper over the session map, unit
  tested without the loop. DESIGN §2's eventual model (grace-period GC with
  cursor snapshots into session persistence) is Phase 11; immediate-close-
  except-primary is the documented interim rule.

- **P4-17 (detach is fire-and-forget; the version gate makes it sync-free).**
  `DetachView` (previously ignored) re-points the connection's focus back to
  its **own view** — the one its `Hello` opened, now recorded on the
  connection — and unregisters the mirror's wire id. It stays a
  *notification* (no response), because no round-trip is needed: the client's
  cached state for its own view is provably current-or-refreshed — nobody
  drove that view while it was mirroring, so its cursors/scroll are exactly as
  cached, and if the *buffer* changed underneath, the server's ordinary
  version-gated render (P4-10) sends the snapshot/delta unprompted. The client
  flips its focus locally when it sends the notification. Detaching while not
  mirroring is a no-op; the message's `view` field stays advisory (like
  AttachView's, F-3) — detach always means "back to own view" until view
  enumeration exists. The debug client grows `:mirror` / `:detach` so
  attach/detach are exercisable interactively, not only via `--mirror`.

- **P4-18 (shutdown-on-drop: `shutdown(2)` the shared fd, then join).** A
  dropped `SocketEnd` must reap its reader thread, which is blocked in
  `read(2)` — something `Drop` alone cannot interrupt. The stream's raw fd is
  stashed **before** `split()` (the halves share one underlying fd, so it
  remains valid while either half lives); `Drop` calls
  `libc::shutdown(fd, SHUT_RDWR)` — which unblocks the reader with EOF *and*
  signals the peer's reader, so the other end promptly sees `Disconnected` —
  then joins the reader (bounded: the thread only reads and sends to an
  unbounded channel, so post-shutdown it exits on its next syscall). Teardown
  cascades: reader exits → its channel closes → the F-2 forwarder thread's
  `recv` fails → forwarder exits. Non-Unix keeps the status-quo leak
  (documented; Windows named pipes are untested since F-1). The
  `SocketListener`'s blocked accept thread gets no such treatment — it
  self-terminates on the next failed event send (P4-15 covers the socket
  file).

- **P4-19 (quit/shutdown ride the Lua effect channel).** Two lifecycle verbs,
  Lua-visible so keymaps and the `:`-command line can bind them: `iota.quit()`
  (this client leaves; the server sends it `Shutdown` and removes its session)
  and `iota.shutdown()` (the server stops: every session gets `Shutdown`, the
  loop returns). They enqueue new `UiEffect::Quit` / `UiEffect::Shutdown`
  variants on the existing effect queue — the one Lua→server channel — and the
  server maps them to flow control when it drains effects after a command.
  Neutral `quit` / `shutdown` commands live in `runtime/base`; vim adds the
  `:q` ex-alias. The Rust `ExecuteCommand("quit")` special-case is deleted —
  one path through Lua (`Goodbye` keeps its direct protocol arm). The TUI's
  `C-q` now sends `Goodbye` best-effort before teardown. Known gap, inherited
  not new: effects drained on a later acting path (a *demoted* command
  resuming) attribute to the wrong session — true for `Status`/`Message`
  since D-7, resolved by the async server loop, not here. *(Resolved
  2026-07-10, Slice AL-1: every Lua segment drains to its owner —
  `docs/async-loop.md` AL1-4.)*

- **P4-20 (version-negotiation hardening).** `HelloResult.version` now honors
  its documented contract ("the version the server agreed to speak") by
  returning `min(server_minor, client_minor)` under the shared major, instead
  of unconditionally echoing the server's version. A **second `Hello`** on a
  connection is rejected (`BadRequest`) rather than silently opening another
  view; a **non-`Hello` request before `Hello`** is rejected too — previously
  `AttachView` could skip version negotiation entirely and drive the primary
  view unversioned. Pre-`Hello` notifications were already ignored (no focused
  view) and stay that way.

### Where code lives

`iota-protocol/socket.rs`: P4-18 (fd stash, `Drop`, the peer-disconnect test
F-1 explicitly could not have). `iota-server/lib.rs`: the serve-loop state
(sessions, primary view, shared buffer) moves into a `ServeLoop` struct whose
methods replace today's free functions — the lifecycle logic gets a home and
the 8-argument `handle_client_message` goes away. `iota-lua/ui.rs` + `runtime/
base` + `runtime/vim`: P4-19's effects, commands, and the `:q` alias.
`iota-client`: `Client::detach`. `iota-debug-client`: `:mirror` / `:detach`.
`iota-tui`: Goodbye on quit. The binary: socket-file removal after `serve`
returns. No new flags; no wire-format changes beyond honoring `HelloResult`'s
existing contract.

### Tests

Protocol: dropping a *split* `SocketEnd` disconnects the peer (the exact case
F-1's `peer_close_disconnects_the_transport` modeled around). Server: the
daemon survives zero clients and serves a reconnect (state intact over a real
socket); `shutdown` notifies every session and stops the loop; `quit` via the
Lua path (vim `:q<cr>` end-to-end) shuts down one session only; mirror →
detach returns to the own view with its own cursors; a mirror still works
after the primary's owner disconnected (the seat survives); the teardown
helper closes exactly the departed connection's unshared views; `Hello`
negotiates the min minor; a duplicate `Hello` and a pre-`Hello` `AttachView`
are rejected. Live smoke: type → `:q` → reconnect (text intact); `--mirror`
reconnect resumes the caret; `:detach` returns to an independent view;
`shutdown` stops the daemon and removes the socket file; `/proc/<pid>/status`
thread count is flat across repeated connect/disconnect cycles (the P4-18
reap, observed).

### As-built (2026-07-08)

Shipped as designed. The serve-loop state moved into `ServeLoop` (methods over
destructured field borrows; the 8-argument `handle_client_message` is now
`(&mut self, id, message) -> bool`, where `true` means "stop the server").
`SocketEnd` stashes the raw fd before `split()` — verified against
`interprocess` 2.4.2 source: the `Stream` enum does not forward `AsFd`, but
its (Unix-only) `UdSocket` variant's payload does, so an exhaustive one-arm
match extracts it — and `Drop` does `shutdown(2)` + a bounded join.
`UiEffect` gained `Quit`/`Shutdown` + `iota.quit()`/`iota.shutdown()`;
neutral `quit`/`shutdown` commands in base; vim aliases `:q`. Teardown routes
through one `remove_session` (views closed per the pure `views_to_close`
helper). 12 new tests (9 server, 1 protocol, 1 client, 1 debug client);
533 total, boundary/clippy/fmt clean.

**Two deviations, both recorded.** (1) The vim `:q` test prepends `<esc>`: a
fresh view opens in the core `insert` baseline, and vim binds `:` in
`normal` — a setup keystroke, not a behavior change. (2) A no-op detach is
not strictly silent: like any no-op input it emits a cursor-only delta —
which usefully re-announces the own view as the client's focus; the design's
"stays silent" applied only to the buffer-content case, which the version
gate handles as stated.

Live smoke (one daemon, six connections over its life): the daemon survived
every client leaving; `/proc/<pid>/status` held **flat at 26 threads across
three connect/type/quit churn cycles** (pre-F-4 each cycle stranded a reader
+ forwarder thread); a reconnect saw the persisted buffer; `--mirror` resumed
the persisted primary seat with its caret *remapped* by the churn clients'
edits (col 5 → 8 — the mark layer working across sessions); `:detach`
returned to an independent view; `:cmd shutdown` printed "server shut down",
exited the daemon with code 0, and removed the socket file.

### Deferred

Arbitrary named shared views for attach/detach (view enumeration, F-5 or
later); grace-period view GC with cursor snapshots (Phase 11 session
persistence, DESIGN §2); heartbeat/hung-client reclaim (a local trusted socket
behind a `0o700` dir does not need it yet); listener shutdown-on-drop (the
blocked accept thread lingers until the next accept or process exit; the
binary removes the socket file itself); Windows named-pipe teardown; auth;
effect attribution for demoted commands (inherited from D-7, resolved by the
async server loop; *landed 2026-07-10, Slice AL-1*).

## Slice F-3: shared-view mirroring

A client can *mirror* another's view (tmux-style) instead of getting its own —
sharing cursors and scroll (DESIGN §3.2).

### Decisions

- **P4-12 (the session primary; mirror the one primary).** Wire `ViewId`s are
  connection-scoped, so a client cannot name *another* client's view directly.
  F-3 mirrors a single **session primary view** — the first view opened. `serve`
  tracks `primary_view: Option<CoreViewId>` (set on the first `Hello`); a client
  that mirrors attaches its focused window to it. Naming *arbitrary* shared views
  (multiple primaries) needs a view-enumeration message and is deferred, so the
  `AttachView` request's `view` field is advisory for F-3 (the server uses its
  primary).

- **P4-13 (attach = re-point focus; input dispatches against the shared view).**
  On `AttachView`, the server registers the primary core view under a fresh wire
  id in that connection, focuses it, replies `AttachView { view }`, and renders
  it. Because dispatch context is `(client, focused view)` and both clients now
  focus the *same* core view, input from either drives it and both see the
  result — cursors live in the view (DESIGN §3.1), so they are shared for free.
  Each connection keeps its own `RenderState` (its own wire id), so render
  bookkeeping stays independent even for the shared view.

- **P4-14 (mirror-aware render broadcast).** A cursor-only move advances no
  buffer version, so P4-10's version gate would miss it for a mirror. The
  broadcast now also re-renders any session whose focused **core view** *is* the
  acting view — so A moving its caret re-renders B, which mirrors it. (An edit
  still reaches non-mirror observers via the version gate.) The client caches the
  view the server most recently rendered as its focus, so a mirror attach
  switches which view a single-window client shows.

### As-built (2026-07-07)

Shipped as designed. `serve` threads a `primary_view` (`get_or_insert` on the
first Hello) through `handle_client_message` → `handle_request`; `AttachView`
(previously rejected) attaches to it. `broadcast_to_observers` gained an
`acting_core` argument and the mirror gate. `iota-client` gained `Client::mirror`
and a `focused` field (updated on every render) so `primary_view()` follows the
mirrored view; the binary gained `--connect --mirror`. 1 new test (a mirroring
client shares the caret); all existing tests pass. Boundary/clippy/fmt clean.
Live smoke contrast on one daemon: after A types "hello" and moves its caret to
column 3, a plain `--connect` shows *its own* caret at column 0, while
`--connect --mirror` shows A's content and caret at column 3.

**As-built gaps.** `DetachView` is still ignored (a mirror lasts until the client
disconnects — no detach-back-to-own-view). Only the single primary is
mirrorable; multiple named shared views need view enumeration (later). Scroll is
shared via the view but the crude clients don't drive scroll yet.

## Slice F-2: multi-client sessions

Two `--connect` terminals share buffer state, each with its own view. Design
below; see F-2 decisions.

### Decisions

- **P4-8 (merged inbound channel, not `Select`).** The Lua runtime is
  single-threaded, so connections cannot each run on their own thread touching
  Lua. Each connection gets a **forwarder thread** that drains its
  `ServerTransport`'s inbound `Receiver<FromClient>` (cloned — crossbeam
  receivers are MPMC) into **one merged `crossbeam` channel** of
  `ServerEvent { Accepted(transport) | Client(ConnId, Message|Disconnected) }`.
  The single loop drains that channel with `recv_deadline` — reusing F-1's
  keymap-ambiguity-timeout pattern verbatim. (Chosen over `crossbeam::Select`
  over per-connection receivers: `Select`'s borrows of the session map fight the
  add/remove mutation the same loop must do; the merged channel has no such
  borrow.) The connection keeps its `ServerTransport` for **sending**; only the
  receive side is forwarded, so no `Arc`/`Sync` on the transport is needed.

- **P4-9 (shared scratch buffer; independent views).** `serve` creates one
  scratch buffer up front; every client's `Hello` opens *its own view* onto that
  shared buffer (DESIGN §3.2: independent views by default, shared buffers). So
  two clients editing see each other's text. (F-1's per-`Hello`
  `create_buffer_from_text` gave each client a *separate* buffer — that is the
  change that makes state shared.)

- **P4-10 (version-aware render broadcast).** Buffer damage is a single
  destructive accumulator (`take_damage`), so the first view to render drains it.
  After an input from connection C, the loop renders **C's** focused view first
  (damage present → a `ViewDelta`, the latency path), then every *other*
  connection's focused view: `RenderState` gains a `version`, so a view whose
  buffer version advanced but whose damage is already drained re-syncs with a
  **`ViewSnapshot`**; a view whose version is unchanged renders nothing. Deltas
  for observers (peek-render-drain instead of snapshot) are a later optimization.

- **P4-11 (lifecycle for F-2).** `serve(listener?, initial)` unifies both paths:
  in-process `run(transport)` is `serve(None, [transport])`; the daemon is
  `serve(Some(listener), [])` with an accept thread pushing `Accepted` events.
  A client `Goodbye`/quit or a dropped connection **removes that session only**
  (Shutdown goes to that client), never the others. The loop exits when the
  session set empties after at least one client connected — enough for tests and
  smoke; a persistent always-on daemon (survives zero clients) is F-4.

### As-built (2026-07-07)

Shipped as designed. `iota-server` gained `serve(listener?, initial)` behind
`run`/`serve_socket`, the `Session`/`ConnId`/`ServerEvent`/`ClientEvent` types,
`register_session` (spawns the forwarder), `handle_client_message`,
`broadcast_to_observers`, `render_all`, `view_buffer_version`, and `pump`;
`ServerTransport::receiver_clone()` (crossbeam MPMC clone) is the one
`iota-protocol` addition; `crossbeam-channel` is a new `iota-server` dep. `render`
gained `RenderState.version` and the observer snapshot rule. `handle_request`
takes the shared buffer. One subtlety caught in test: only a **notification**
runs the after-input render — a `Hello` request already renders its own snapshot,
so rendering again there emitted a spurious delta that shifted every existing
test's `recv` sequence. 2 new tests (shared-state broadcast; a client leaving
doesn't disturb the other); all existing single-client tests pass unchanged. Live
smoke: one `iota --daemon`, two `iota --connect` processes (daemon logs both
connects); client A types "shared" and client B's view of the *shared buffer*
shows it.

**As-built note (double thread per socket client).** A socket connection has its
`SocketEnd` reader thread *and* a forwarder thread draining that into the merged
channel — the forwarder keeps `iota-protocol` unaware of `ConnId`/the merged
channel. Collapsing them (the reader pushing tagged straight to the merged
channel) is a future optimization. Timeout re-render (`render_all`) currently
re-renders every session, not just the one whose prefix fired — harmless
over-render on a rare path.

## Slice F-1: socket transport + daemon/connect

### Decisions

- **P4-1 (transport as enum, not trait).** `ServerTransport`/`ClientTransport`
  become **enums** (`InProcess` | `Socket`) rather than traits, so the server
  loop and client keep their concrete signatures (`run(transport:
  ServerTransport)`, `&ServerTransport`) unchanged — socket support is additive,
  each method just matches the variant. (A trait would churn every signature
  across server/client/tests for no gain while there are exactly two impls.)

- **P4-2 (socket transport = framed codec + reader thread → channel).** The
  `Socket` variant holds a `parking_lot::Mutex<SendHalf>` (writes) and a
  `crossbeam::Receiver<In>` fed by a dedicated **reader thread** that reads
  length-prefixed MessagePack frames off the recv half (`Stream::split`,
  verified) and `decode`s them. This makes `recv`/`recv_deadline`/`try_recv`
  **identical** to the in-process channel semantics — the keymap ambiguity
  timeout (`recv_deadline`) works over sockets for free. Reader-thread EOF or a
  decode error drops the channel sender → the loop sees `Disconnected`. A broken
  socket write → `Disconnected`.

- **P4-3 (framing).** Each message is a `u32` **big-endian length prefix** then
  that many MessagePack bytes (the existing `codec`). A frame-length cap
  (`MAX_FRAME = 64 MiB`) rejects a corrupt/hostile prefix rather than allocating
  unboundedly.

- **P4-4 (socket path; the `sun_path` limit).** Verified: a Unix socket path
  over ~108 bytes fails to bind (`sockaddr_un.sun_path` capacity). So the
  default socket lives at `$XDG_RUNTIME_DIR/iota/default.sock` (short, per-user,
  tmpfs) else `$TMPDIR`/`/tmp/iota-<uid>/default.sock`; `$IOTA_SOCKET` overrides
  with an explicit path. `resolve_socket_path` is a pure function over the env
  values (like `resolve_config_dir`), testable and identical on both ends.

- **P4-5 (CLI: `--daemon` / `--connect`, single client).** `iota --daemon
  [path]` binds the socket (removing a stale file first), accepts **one**
  connection, and runs the existing single-connection loop over the socket
  transport, then exits — a stepping stone; the accept loop + multiplexing is
  F-2. `iota --connect [path]` connects and runs the TUI (or `--debug` REPL)
  over the socket. No flag → the in-process default is unchanged. A failed
  connect (no daemon) reports a clear error.

- **P4-6 (client is already transport-agnostic).** `Client::connect` takes a
  `ClientTransport`; the `Socket` variant slots in with no client-crate change.
  The TUI/debug clients consume `Client`, so they are untouched — only `main.rs`
  learns the two flags.

- **P4-7 (socket-path security; added after a review).** A Unix-domain socket is
  reachable by anyone who can traverse to it and open it, so on a multi-user host
  a naive path lets another user connect and *drive the editor* (run commands,
  read/write the victim's files). Standard mitigation (tmux/gpg-agent):
  - The socket lives in a **per-user directory** that is a real directory,
    **owned by the real uid**, mode **`0o700`**. `listen` creates it that way
    (`DirBuilder::mode(0o700)`, non-recursive so a pre-existing path is *not*
    silently adopted); if it already exists, it **verifies** owner + mode via
    `symlink_metadata` (which does not follow a symlink) and **refuses to bind**
    otherwise — defeating a local attacker who pre-creates a predictable path as
    a symlink or a world-accessible directory. The directory is the race-free
    primary guard (other users cannot traverse a `0o700` dir).
  - The `/tmp` fallback is tagged by the **real numeric uid** (`getuid`, never a
    spoofable `$USER`; `getuid` cannot fail, so there is no "unknown user" case).
  - The socket file itself is chmod'd to **`0o600`** as defense in depth.
  - Residual: the verify→bind window is a narrow TOCTOU that `interprocess`'s
    path-based bind cannot fully close (no `openat`); the `0o700` owner-checked
    directory makes it impractical. Windows named-pipe ACLs are a separate model
    (the hardening is `#[cfg(unix)]`; non-Unix falls back to `create_dir_all`).

### Where code lives

The socket transport is a new `iota-protocol::socket` module (the crate already
owns `transport` + `codec`); `interprocess` becomes an `iota-protocol` dep.
`resolve_socket_path` sits beside it. The binary orchestrates: parse flags,
resolve the path, bind+accept (daemon) or connect (client).

### As-built (2026-07-07)

Shipped as designed. `iota-protocol::socket` holds `SocketEnd<In>` (a
`Mutex<SendHalf>` + reader-thread-fed `Receiver<In>`), `read_loop` (u32-BE length
prefix + `MAX_FRAME` cap), `listen`/`connect`/`SocketListener` (removes its
socket file on drop), the pure `resolve_socket_path`, and the P4-7 security
surface (`secure_socket_dir` / `current_uid` / `restrict_socket_file`, all
`#[cfg(unix)]`). `ServerTransport`/`ClientTransport` became enums (`InProcess` |
`Socket`) with a hand-written `Debug` (the socket internals aren't `Debug`); the
server loop and client are otherwise untouched. `main.rs` grew
`--daemon`/`--connect` over a shared `socket_path()`. `interprocess` +
`parking_lot` + `fs-err` (and `libc` on Unix, for `getuid`) are new
`iota-protocol` deps. Verified up front: `interprocess` 2.x `Stream::split()`
gives usable recv/send halves, and a Unix socket path over ~108 bytes fails to
bind (drove P4-4's short-path default). 5 socket tests (incl. two P4-7 security
tests: a world-accessible dir is refused, and `listen` yields a `0o600` socket)
+ the existing transport tests pass. Security live smoke: the daemon's socket
dir is `drwx------` (0700) and its socket `srw-------` (0600); a socket placed
directly in world-writable `/tmp` is refused ("not owned by this user").

**As-built note (reader-thread teardown).** A `SocketEnd` dropped *in-process*
leaves its reader thread blocked on `read` (holding the recv half), so a local
drop does not signal the peer or reap the thread — but in F-1 disconnect is
always **peer-initiated** (a client/daemon *process* exiting closes all fds →
the other end's reader sees EOF → `Disconnected`), and the leaked thread dies
with the exiting process. The `peer_close_disconnects_the_transport` test models
exactly this (a bare, unsplit peer `Stream` dropped outright). Clean local
teardown (shutdown-on-drop) is an F-4 lifecycle concern. Live smoke:
`iota --daemon` bound the socket and logged the client connect; a separate
`iota --connect --debug` typed text and `:w` **wrote the file from the daemon
process** over the socket; `:q` disconnected the client and the daemon exited,
removing the socket file.

### Deferred (later Phase 4 slices)

Multi-client accept loop + session multiplexing (F-2); shared/mirrored +
per-client views (F-3); detach/reconnect + lifecycle incl. shutdown-on-drop
(F-4); the remaining message catalog + protocol test suite / golden expansion
(F-5). Also: auth, Windows named-pipe *testing* (`interprocess` supports it;
unexercised here), bounded-channel backpressure, and a socket-transport
golden/round-trip fuzz.
