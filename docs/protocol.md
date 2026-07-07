# Protocol & Client/Server Split (Phase 4 design)

> Status: drafted 2026-07-07. Expands `DESIGN.md` §6. Governs the Phase 4 work —
> promoting the in-process transport to real IPC, multi-client sessions, and
> connection lifecycle. Grounded in the code that exists (`iota-protocol`,
> `iota-server`, `iota-client`). The protocol does **not** freeze in Phase 4
> (freeze is after Phase 5, DESIGN §6.4).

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
| **F-4** | Connection lifecycle: detach/reconnect, `Goodbye`, stale-session reclaim, version-negotiation hardening. |
| **F-5** | Complete the message catalog (DESIGN §6.2: `StatusUpdate`, `ModeChanged`, `LayoutUpdate`, `Prompt`, clipboard requests, …) + protocol test suite (sync, reconnection, version negotiation) and golden-corpus expansion. |

Multi-client (F-2) is the deep one: the Lua runtime is single-threaded (one Lua
state on the main thread), so connections cannot be thread-per-client touching
Lua. The intended model is **per-connection reader threads feeding one merged,
connection-tagged inbound channel** that the single loop drains — an extension
of F-1's reader-thread transport. F-1 deliberately lands the transport first so
F-2 is "add an accept loop + a connection tag," not a rewrite.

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
