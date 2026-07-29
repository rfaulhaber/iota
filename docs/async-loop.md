# The Async Server Loop — Design

> Expands `DESIGN.md` §4 (two-domain execution) and §5 (command pipeline)
> the way `docs/keymap-state-mode.md` expands §8 and `docs/treesitter.md`
> expands §12. Drafted 2026-07-10 for Slice AL-1 (project plan item 44):
> the standing cross-cutting refactor named by every deferred-attribution
> note since D-7, and the enabler for background-domain parsing.

## 1. What "async" means here

Every earlier document predicted this refactor as "a `tokio::select!` over
the transport and a sleep" (`docs/keymap-state-mode.md` Slice B as-built,
`docs/treesitter.md` §4). That prediction assumed the loop blocked on a
single transport. The as-built loop (P4-8) evolved past the assumption: it
already drains **one merged crossbeam channel** (`ServerEvent`) fed by
per-connection forwarder threads and the accept thread, blocking with
`recv_deadline` on the keychord-ambiguity deadline.

So the refactor is not "make the loop async-await." It is: **make every
background completion a first-class wake source of the merged channel, and
make every Lua excursion an attributed segment.** The loop stays a
synchronous, single-threaded drain; Lua never runs off the main thread
(`DESIGN.md` §4.2's "resumed on the main thread between keystrokes" is
satisfied literally); transports are untouched. The merged channel *is*
the select.

Three defects define the slice, all located precisely during scouting:

1. **No wake.** The `Dispatcher`'s resumption channel (`resume_tx`/
   `resume_rx`, `command.rs`) is invisible to the serve loop's blocking
   point. `pump()` runs only inside `after_input` and the keychord-timeout
   branch, so a completed background job (`iota.async.sleep`) resumes only
   when *some other client event* happens to arrive. A sleeping command on
   an idle server sleeps forever.
2. **Misattribution.** `emit_ui_effects(acting)` drains the global
   `UiEffects` queue once per input and routes `Status`/`Message` — and
   the `Quit`/`Shutdown` verbs — to whichever connection triggered the
   drain. Correct for prompt-resumes (the response's connection is
   verified), wrong for scheduler-resumes: client A's slept command
   resumed under client B's keystroke sends A's status (or worse, A's
   `iota.quit()`) to B. The same rule leaves `relay_client_requests`
   addressing a resumed command's prompt to the wrong client (the P4-21
   known gap).
3. **The timeout branch drops effects.** The keychord-ambiguity branch
   calls `pump()` but never drains effects at all: anything a
   timeout-resumed command emits sits queued until unrelated future input
   drains (and misattributes) it.

## 2. Decisions

| # | Decision | Rationale |
|---|----------|-----------|
| AL1-1 | **The merged event channel is the select.** New wake sources are producers into the existing `events_tx`; the loop stays a synchronous single-threaded `recv_deadline` drain. No async transports, no `tokio::select!`, no Lua off-thread. | The `select!` prediction predates the P4-8 merged channel, which already multiplexes N connections + accept + deadline. Crossbeam senders are callable from tokio tasks (non-blocking, unbounded); converting transports to async I/O would churn `iota-protocol`/`iota-client` for zero semantic gain. §4.2's threading contract holds by construction. |
| AL1-2 | **A doorbell, not a data channel.** The `Dispatcher` gains a waker (`Arc<dyn Fn() + Send + Sync>`, default no-op) rung after every `Resumption` send — from job completions and `resolve()` alike. The server's waker enqueues `ServerEvent::Wake`; resumption *values* stay on the dispatcher's internal channel. | Keeps `iota-lua` free of server event types. Spurious wakes are harmless (`pump` on an empty channel is a no-op); N completions coalesce naturally (each wake drains what is ready). One mechanism serves commands and parse results (AL1-6). |
| AL1-3 | **`pump` moves out of `after_input` and into its own loop branch.** The input path handles only the acting segment; ready resumptions are processed by `Wake` iterations, one command per segment. `handle_response` no longer calls `after_input` — `resolve()` rings the doorbell and the resume happens as the next event. | With a doorbell there is no reason to piggyback resumption on unrelated input — that piggybacking *is* the attribution bug. Same-thread FIFO keeps response-resumes effectively immediate (one extra loop spin). Interleaving an earlier-queued keystroke before a resume is exactly the §4.2-permitted reordering that `E_STALE` already guards. |
| AL1-4 | **Every Lua excursion is an attributed segment.** After each segment — initial dispatch, one pumped resume, one timeout firing — the server drains `UiEffects` + `ClientRequests` and routes them to the segment's **owner**: the acting connection for input segments, the command's recorded owner for resumes, the pending keychord's arming connection for timeout firings. `Quit` tears down the owner; `Shutdown` stays global; `relay_client_requests` addresses the owner. | Attribution by drain-time identity is the root defect; attribution by owner closes it for status, message, quit, shutdown, prompts, and clipboard in one rule. Draining per segment (not per input) also fixes the same-tick cross-command mixing edge recorded in `docs/protocol.md` (P4-19 as-built). |
| AL1-5 | **Owners live in the server; the dispatcher reports demotions.** `iota-lua` stays connection-free. The `Dispatcher` records newly parked `CommandId`s (first park only, not re-parks) in a `take_newly_demoted()` queue; after each segment the server drains it and maps each id to the segment's owner in a `command_owners: HashMap<CommandId, ConnId>`. Entries drop on completion, cancel, and `cancel_all`. Owner disconnect does **not** cancel the command: it keeps running; its owner-targeted effects drop; its client requests resolve `nil` immediately. | `ConnId` is a serve-loop concept; teaching the dispatcher about connections would invert the dependency. First-park-only reporting is what makes ownership survive arbitrarily many park/resume cycles. Keep-running-on-disconnect matches F-4 daemon semantics (a save must not die because a terminal detached); resolve-`nil` mirrors the existing `remove_session` rule for pending requests. |
| AL1-6 | **Background parse for expensive parses only, over a store snapshot.** `TextStore` gains `clone_box()` (`RopeyStore`: structural `Rope` clone, cheap). `buffer:set_language(name)` on a buffer larger than `SYNC_PARSE_MAX` bytes drains-and-discards the edit log, snapshots the store, and spawns a scheduler job that parses the snapshot and sends `{buffer, generation, tree, parsed_version}` on a parse channel + rings the doorbell. Smaller buffers parse inline exactly as today. Incremental keystroke `sync()` stays inline (measured sub-ms). | `docs/treesitter.md` §4 names the attach parse of a large file as the one budget-blowing cost; backgrounding it moves `sync` off the hot path without changing its callers, as that design promised. `Tree`/`Parser` are `Send + Sync` in tree-sitter 0.25 and `Tree::clone` is a refcounted C-side copy — only the store snapshot was missing. The threshold keeps small-file attach (every test, most real files) synchronous and API-identical. |
| AL1-7 | **Pending-attach behaves as detached; install catches up on the main thread.** While a parse is in flight the `SyntaxStore` holds a generation-stamped pending marker: syntax queries return their detached results (`nil`), highlighting renders unstyled — the existing `line_spans` version guard already enforces exactly this. On `Wake` the server installs ready results: generation mismatch (detach/re-attach raced the parse) discards the tree; otherwise `Syntax` is assembled from the parsed tree, the edit log accumulated since the snapshot is drained and replayed (`Tree::edit` + one incremental parse), highlight policy resolves (the Lua crossing stays on the main thread), and a full repaint renders. An overflowed catch-up log respawns the background parse from a fresh snapshot. | "No styling yet" is already the only staleness the render path tolerates (`highlight.rs:293`); pending-attach reuses that discipline instead of inventing stale-tree rendering. Generation (a fresh counter per attach request) rather than epoch alone, because the racing detach must invalidate a parse that *hasn't produced an epoch yet*. Catch-up is cheap by construction: it replays only keystrokes typed during the parse. |
| AL1-8 | **Spawn directly from the `set_language` call site via app-data `SyntaxJobs`, not an effect queue.** A small struct (scheduler handle clone + parse sender + waker) installed beside the `SyntaxStore`; `set_language` over the threshold snapshots and spawns inline. | The effect-queue pattern exists to defer work the Lua segment cannot do; spawning is non-blocking and needs no deferral. A queue would add a drain phase and an ordering question for zero benefit. |

## 3. The loop, after

```
events_rx ◀── forwarder threads (per connection: FromClient / Disconnected)
          ◀── accept thread (Accepted)
          ◀── doorbell: job completions, resolve(), parse completions (Wake)

loop:
  recv_deadline(input.next_deadline())      ── unchanged blocking point
  ├─ Accepted(t)        → register_session
  ├─ Client(id, msg)    → feed → [input segment, owner = id]
  │                        drain effects/requests → owner; render
  ├─ Client(id, gone)   → remove_session
  ├─ Wake               → loop pump_one():
  │                          [resume segment, owner = command_owners[id]]
  │                          drain effects/requests → owner; render
  │                        install ready parse results → repaint → render
  └─ deadline elapsed   → per due pending: fire →
                           [timeout segment, owner = arming connection]
                           drain effects/requests → owner; render
```

Every segment ends with the same tail, factored from today's
`after_input`: drain `UiEffects` (routing `Status`/`Message`/`Quit` to the
owner, `CursorStyle`/`Layout` by their own ids as today), honor
`Shutdown`, relay `ClientRequests` to the owner (recording
`pending_requests[req] = (owner, command)`), drain `take_newly_demoted()`
into `command_owners`, emit mode changes, render. The input segment keeps
its extra step — `render_acting` last as the client's sync point (G5-4
latency contract) — and `broadcast_to_observers` fans out exactly as
today. `render_view` remains the single emission chokepoint (G5-3).

Owner-gone at drain time: `Status`/`Message`/`Quit` drop (the session map
lookup simply misses), `Shutdown` still stops the server, prompts and
clipboard reads resolve `nil` without a wire send.

The keychord deadline model (`recv_deadline` + re-walk, Slice B as-built)
carries over unchanged — the prediction that it would survive the async
migration held; only the branch's missing effect drain is fixed. To
attribute timeout firings, the router's per-view `Pending` records the
arming client as an opaque `u64` (the `Layout` effect precedent), and
`fire_due` yields per-firing results so each firing drains as its own
segment.

## 4. Background parse data flow

```
set_language(name)                              [main thread, in-segment]
  registry check (raises on unknown — stays synchronous)
  len ≤ SYNC_PARSE_MAX → Syntax::new inline (today's path, unchanged)
  len > SYNC_PARSE_MAX →
    take_syntax_edits() discarded            ── history before the snapshot
    store.clone_box()                        ── O(1) rope snapshot
    SyntaxStore: PendingParse{generation}    ── queries now "detached"
    scheduler.spawn(parse snapshot)          ── cancellable, off-thread

parse job                                        [tokio worker]
  Parser::new + set_language + parse(snapshot chunks)
  parse_tx.send(ParseDone{buffer, generation, tree, parsed_version})
  waker()                                     ── ServerEvent::Wake

install (on Wake)                               [main thread]
  generation stale?          → drop tree (detach/re-attach won the race)
  buffer gone?               → drop
  Syntax::from_background(name, tree, parsed_version)
  drain edit log → Tree::edit replay + one incremental parse   ── catch-up
    (Overflowed → respawn from a fresh snapshot instead)
  SyntaxStore install; highlight attach (Lua policy crossing, main thread)
  full-repaint flag → render sessions viewing the buffer
```

`buffer:set_language(nil)` and a second `set_language` bump the
generation and cancel the in-flight job (best effort — a completed job's
result is discarded by the generation check regardless).
`buffer:language()` keeps reporting the requested language (the intent);
`syntax_node_at`/`syntax_root`/`syntax_captures` return their detached
shapes until install. The four synchronous Lua `sync()` call sites are
deliberately unchanged: a command that explicitly asks for syntax pays
for the tree it demands (interactive-budget accounting charges the
command, not the render path). Backgrounding the *overflow* full reparse
rides the same machinery and is deferred until it is observed to matter.

## 5. What this slice does not do

- **Async transports / non-blocking socket sends.** Scouting flagged that
  `SocketEnd::write_frame` blocks the loop thread on a stalled client's
  socket buffer. Real, transport-specific, and orthogonal to the wake and
  attribution work; local trusted clients drain promptly. Deferred with
  the remote-client non-goal (`CLAUDE.md`).
- **Async save / file-IO yield effects.** Production `:w` still blocks on
  `fs_err::write` (the acknowledged view.rs stopgap), and `iota.load_buffer`
  still uses the mlua-async path flagged in D7. Fixing both means adding
  an `__effect = "io"` vocabulary to the dispatcher — a coherent follow-up
  (AL-2 candidate) that this slice's wake/attribution machinery makes
  straightforward, but item 44 names parsing and attribution, and the
  slice is large enough.
- **Background highlighting / span computation.** Phase 6 remainder;
  unblocked by AL1-6/7 (the parse is off-thread and the render path
  tolerates absence), not implemented here.
- **Per-consumer edit-log cursors.** The `SyntaxLog` stays single-consumer;
  the background parse never reads it off-thread (drain-discard at spawn,
  drain-replay at install — both main-thread). The multi-consumer question
  stays parked with the damage log's identical caveat.

## 6. Tests

- **Wake:** a dispatched `iota.async.sleep(short)` + `iota.status` resumes
  and delivers the status with **no further client input** (fails as a
  hang today). Same via a prompt `resolve` (response-resume works without
  the after_input pump).
- **Attribution:** two clients; A's command sleeps then statuses — B types
  during the sleep; the status reaches A only. A's slept `iota.quit()`
  removes A's session, not B's. A's sleep-then-prompt request arrives at
  A (closes the P4-21 known gap). A timeout-fired binding's status is
  delivered immediately (fails-as-swallowed today).
- **Owner lifecycle:** `command_owners` is empty after completion, C-g
  `cancel_all`, and owner disconnect (no leak); a job completing after its
  owner left drops its effects and resolves its prompt `nil` without
  panicking.
- **Snapshot:** `clone_box` isolation (mutate original after cloning; the
  clone is unchanged) as a property test beside the existing store suite.
- **Background parse:** an over-threshold buffer's `set_language` returns
  fast, queries report detached until install, a convergence-render then
  shows styled spans, and post-install queries see the *current* buffer
  version after typing-during-parse (catch-up). Generation guard:
  detach-before-install stays detached; re-attach to another language
  installs only the second parse. Overflow-during-parse respawns and
  eventually converges.
- **Regression:** full workspace suite; golden corpus untouched (no wire
  change — the protocol freeze is not exercised by this slice); `:bench`
  keystroke p50 unchanged (the doorbell adds nothing to the input path).

## 7. As-built (2026-07-10)

Landed as designed, with these deviations and measurements:

- **`SYNC_PARSE_MAX` = 64 KiB, measured.** The bundled rust grammar parses
  at ~4–5 MB/s (release; 64 KiB ≈ 17 ms, 256 KiB ≈ 73 ms, 1 MiB ≈ 219 ms),
  an order slower than assumed when the design said "provisional 256 KiB" —
  the measurement, not the guess, set the constant. Conveniently iota's two
  largest sources (~150–180 KB) dogfood the background path.
- **Wake segments render with the input path's fan-out, not `render_all`.**
  The first live smoke exposed why the design's "render once at the end"
  was wrong: `render()` emits a delta even for a no-change view, so a
  `render_all` per wake pushed unsolicited no-op renders that put the
  lockstep debug client one render behind per background event. As built:
  a resumed command renders its owner unconditionally (cursor may move
  without an edit) plus the version-gated observer broadcast — a segment
  that changed nothing sends nothing; a parse install renders exactly the
  windows showing the installed buffer (`render_buffer_windows`), forced
  because an attach bumps no version for the gate to see. The keychord
  timeout branch keeps its historical `render_all`.
- **The debug client settles instead of assuming lockstep.** As the
  permanent protocol harness (G5-7) it now lives under a server that
  pushes: the shared input tail is `tick` (the sync point, unchanged — so
  `:bench` still measures the G5-4 round trip) followed by a non-blocking
  `drain`, and the empty-line reprint drains first — the display converges
  on pushed state instead of trailing it by one render per wake.
- **`Pending.client` already existed** (G3-2 threaded the arming client for
  `ctx.client`); the router change reduced to recording per-firing results:
  `fire_due` became `fire_next_due` returning the arming client, one firing
  per call. `pump_one` reports a resumed command's Lua error *inside*
  `Pumped` (id + terminal preserved for ownership cleanup) rather than as
  `Err`; `dispatch_function` alone feeds `take_newly_demoted`, so re-parks
  through `resume_one` never re-report. The doorbell is a `ResumeGate`
  (channel + waker bundled; ring strictly after send) so no future effect
  arm can deliver a resumption without waking the loop.
- **A quit segment drains its client requests as owner-gone** (prompts
  resolve `nil`, writes drop) instead of returning early — the design's
  AL1-4 rule, which also closed the P4-19 same-tick quit+prompt edge.
- **`iota-lua` gained a direct `tree-sitter` dependency**: `ParseDone`
  carries `Parser`/`Tree` across the channel so `Syntax::from_background`
  can mint the epoch at install time on the main thread; `iota-treesitter`
  does not re-export those types. The alternative — assembling `Syntax` on
  the worker — was rejected to keep epoch allocation at install.
- **`edit`'s `buffer-open` hook already auto-attaches by extension**, so
  opening a large file starts the background parse before any explicit
  `set-language`; a subsequent explicit attach simply bumps the generation
  and the first parse's result is discarded. Observed live, works as the
  generation rules require.
- **Measured**: scratch-buffer keystroke p50 44 µs (G-5 baseline ~39 µs —
  the doorbell and per-segment drains add nothing measurable); on a 205 KB
  rust buffer with syntax attached, keystroke p50 666 µs (incremental sync
  + highlight refresh; inside the ≤1 ms budget with ~⅓ headroom — the first
  real datum for the boundary-cost watch on large highlighted files);
  `set-language` on that buffer returns in ~17 ms (walk + spawn + snapshot)
  vs ~50–70 ms inline. 739 workspace tests (27 new: 6 core/treesitter, 14
  iota-lua, 7 server integration), clippy/fmt/boundary clean, golden corpus
  untouched at 33 pins. Live smoke 9/9 over the release debug client.

### Deferred (AL-1 gaps)

- File-IO yield effects (async atomic save, `load_buffer` migration) — the
  AL-2 candidate; `ViewHandle:save` still blocks the loop on `fs_err::write`.
- Non-blocking socket sends (a stalled client's OS buffer can block the
  loop thread; local trusted clients drain promptly).
- Backgrounding the overflow full reparse (`Syntax::sync`'s
  `SyntaxDrain::Overflowed` arm still parses inline; the machinery to move
  it now exists).
- C-g cancellation wiring must clear `command_owners` when it lands (noted
  on the field) — designed as §9 (slice CG).
- The parse job occupies a runtime worker for the parse's duration;
  `spawn_blocking` is the refinement if it ever contends.
- Multi-window repaint after install shares the TS-3 single-consumer damage
  caveat: the first window's refresh drains the repaint; a second window on
  the same buffer restyles on its next edit-driven render.

## 8. Slice AL-2: file-IO effects

The AL-1 follow-up named in the plan (item 45): file IO joins the
dispatcher's yield-effect vocabulary, retiring the two acknowledged
stopgaps — production `:w` blocking the loop thread on `fs_err::write`
(`view.rs`, "matches the skeleton's prior crude behaviour"), and `:e`'s
blocking read — plus the D7 wart, the mlua-async second mechanism
(`runtime.rs::load_buffer` `create_async_function`, `BufferHandle:save`
`add_async_method`) that no dispatched command could ever reach. After
AL-2 there is exactly **one** way Lua suspends: yield an effect table.

The job bodies already exist: `iota_core::io::write_atomic` (temp + fsync
+ rename) and the load/detect/decode pipeline. AL-2 is plumbing them into
the coroutine protocol, with the gather-sync → yield → apply-sync shape
`DESIGN.md` §4.2 prescribes.

### 8.1 Decisions

| # | Decision | Rationale |
|---|----------|-----------|
| AL2-1 | **Staged effects: Lua sees tokens, never bytes.** An `IoStaging` app-data map (`Arc<parking_lot::Mutex<…>>`, shared with jobs) holds each operation's payload; the shims yield `{__effect = "io", token}`. Outbound bytes (a save's encoded content) move *into* the job at spawn; inbound results (a read's decoded text) are staged *back* by the job and consumed by an apply primitive on the main thread. | A 200 KB save pushed through a Lua string is a pointless allocation; a 1 GB read surfacing as a Lua value would be a disaster. The resumption channel stays a control channel — payloads cross the thread boundary exactly once, inside Rust. |
| AL2-2 | **`ResumeValue` grows `Outcome(Result<(), String>)`, and resumption becomes multi-value**: `Ok` resumes the coroutine as `true`, `Err(m)` as `nil, m` — the §9 environmental-failure convention crossing the park/resume boundary. `Unit`/`Text` resume exactly as before. | The shims need ok-vs-error without sentinel strings; two Lua return values is the convention every `iota.*` environmental API already follows. |
| AL2-3 | **Save = stage → write → commit, version-gated.** `view:stage_save(path?)` runs synchronously in the segment: adopts an explicit path, refuses lossy-loaded buffers and pathless saves (`nil, {code, message}`), encodes (UTF-8 → the buffer's encoding — a memcpy-class transcode, fine inline), records the buffer version, registers the in-flight path. The job runs `write_atomic`. `view:commit_save(token)` on the resumed segment clears `modified` **iff the version is unchanged** — a buffer edited mid-write stays dirty, because the disk now holds the older content — and returns `"wrote {path}"`. **One in-flight write per path**: a second `stage_save` while one is pending returns `nil, {code = "save_in_flight", …}`. | The modified flag must mean "differs from disk"; an unconditional clear (the old `BufferHandle:save` behaviour) lies after a mid-write edit. Serializing writers per path is the cheap, honest answer to the alternative — two concurrent `write_atomic`s to one path whose *renames* race, letting an older save land last while the flag says otherwise. Refusal, not queueing: the user typed `:w` twice within one write's latency; telling them beats a hidden queue. Paths are compared as given (no canonicalization) — good enough for the editor's own save loop. |
| AL2-4 | **Edit = stage read → load job → apply.** The job reads, encoding-detects, decodes, and stages a `LoadedFile{text, encoding, lossy, new_file}`; NotFound stages an empty new-file payload (the G5-2 rule survives verbatim); any other error resumes `nil, message` with nothing staged. `view:apply_load(token)` on the resumed segment does today's wholesale replace — one transaction, one undo node, adopts path/encoding/lossy, clears modified — and returns the `"opened {path}"` / `"\"{path}\" [new file]"` status. | Moving only the *read* off-thread keeps the buffer mutation on the main thread where every mutation lives (invariant #3). The window where another command edits the buffer mid-load ends in the same place it does today: the load wins wholesale — now stated rather than accidental. |
| AL2-5 | **Server-stop paths drain in-flight writes, bounded.** `IoStaging` counts in-flight writes under a `parking_lot::Condvar`; every serve-loop return point waits for zero with a 5 s ceiling (log and go on timeout). Reads are droppable; `quit` (one client leaving) never waits. | Dropping the tokio runtime aborts tasks at their next await point; an aborted atomic write is not corruption (temp + rename) but it *is* a silently lost save — the one data-loss window this slice opens, closed at the only place it can be. A condvar because `std::thread::sleep` polling is workspace-banned and blocking the loop thread during shutdown is precisely fine. |
| AL2-6 | **The mlua-async mechanism is deleted.** `runtime.rs::load_buffer`, `BufferHandle:save`, their `exec_async` tests (migrated to the effect path), and — nothing else needing it — mlua's `async` feature flag. | One suspension mechanism (D7's yield-as-effect) instead of two; the second was unreachable from dispatched commands and existed only for tests. A smaller mlua surface is a bonus. |
| AL2-7 | **Cancel leaves a staged read until swept.** A command cancelled while parked on a read leaks its staged result (bounded: one file) until `IoStaging::clear` runs; the standing C-g wiring note (AL-1) now covers `command_owners` *and* staging. Writes leak nothing — their payload moved into the job, which runs to completion regardless. | Cancellation is unwired today; building sweep plumbing for it now would be speculation. The leak is bounded, observable, and documented at the field. |

### 8.2 Surfaces

`runtime/core/command.lua` gains the shims (beside `iota.async.*` /
`iota.prompt`):

```lua
iota.io.save(view, path?)  -- → status | nil, {code, message}
iota.io.edit(view, path)   -- → status | nil, {code, message}
```

`runtime/base/init.lua`'s `save` and `edit` commands call them (the
`edit` command keeps its prompt fallback and `buffer-open` hook tail —
it may now park twice, prompt then read, which D7's carried-forward
observations already handle; the `buffer:sync()` bless before the caret
reset stays). The vim package inherits through the shared commands. The
old synchronous `view:save` / `view:edit` methods are **deleted**; their
tests migrate. `ViewHandle` gains the granular primitives
(`stage_save` / `commit_save` / `stage_read` / `apply_load`) — Rust,
synchronous, main-thread only.

### 8.3 Tests

- Save: happy path through dispatch + pump (file written atomically,
  modified cleared, `"wrote …"`); version-gated commit (edit between
  stage and commit → modified stays true); in-flight refusal (second
  stage on the same path → `save_in_flight`, and staging succeeds again
  after the write lands); write failure (unwritable target) → `nil, err`
  with the staging entry cleaned; lossy-load and no-path refusals
  unchanged.
- Edit: content loads through the effect path (query after pump sees the
  file); NotFound → empty buffer + `[new file]` + path adopted;
  read-of-a-directory → `nil, err`, buffer untouched; prompt-then-read
  double park works.
- Drain: returns immediately when idle; blocks until a straggler clears
  (driven by hand on `IoStaging`, no real slow disk needed); times out
  rather than hanging.
- Server integration: `save` via `ExecuteCommand` delivers its status
  through the wake path with no further input; save-then-immediate-quit
  lands the file on disk (the AL2-5 guarantee, end-to-end).
- Regression: no wire change; golden corpus untouched; scratch `:bench`
  p50 unchanged.

### 8.4 As-built (2026-07-10)

Landed as designed. Deviations and notes:

- **The read job reuses `iota_core::io::load_buffer`** (constructing and
  discarding a throwaway `Buffer`) rather than a raw read + detect +
  decode: `iota-lua` carries fs-err's tokio feature only as a
  dev-dependency, and the core pipeline is the already-tested code. A
  spare rope per open is noise against the disk read.
- **`io_effects::install` rides `keymap::install`** beside
  `client_request::install` — the bootstrap the server already runs; no
  separate server wiring. `drain_writes` is called from one place: a
  `run`/`run_inner` split puts every serve-loop exit through the drain.
- **`error.rs` shed `LuaOutcomeExt`** — deleting the mlua-async paths
  orphaned its only consumers; the io primitives build their
  `{code, message}` tables inline (lowercase codes per this design).
- **Two G5-3 ordering tests and the walking-skeleton save test updated**:
  a demoted `edit`/`save` splits its traffic into the input segment's
  render followed by the resumed segment's status → `ViewInfo` → content
  render. The G5-3 invariant (identity precedes the render that needs it)
  is unchanged; the tests now assert it on the resumed path, and one of
  them additionally pins that no `ViewInfo` leaks before the resume. The
  skeleton test ticks twice.
- **The mlua `async` feature is gone**; `send`/`lua54`/`serialize`/
  `vendored` remain. Exactly one suspension mechanism exists.
- **Known bounded leak** (AL2-7 refined): a command cancelled after its
  write completed but before `commit_save` leaves an orphan metadata
  entry (no bytes) that `clear` deliberately retains (it keeps in-flight
  writes); the eventual C-g sweep owns it.
- **Verified**: 751 workspace tests (+12 net: io-effect unit + drain +
  three server integration tests), clippy/fmt/boundary clean, golden
  corpus untouched at 33 pins. Live smoke 8/8: `:w` returns the prompt in
  ~3 ms with the write in flight, "wrote" arrives on the wake, the file
  is byte-exact; `:w` + immediate `:q` in one pipe write still lands the
  file (the drain, not luck); async `:e` renders the loaded content;
  scratch keystroke p50 38 µs.

## 9. Slice CG: global cancel (C-g)

> Drafted 2026-07-28 for the alpha checkpoint's sole blocker (AC-2, plan
> item 58): the standing AL-1 gap, deferred with a banked obligation by
> every async slice since. The CLAUDE.md contract: "C-g-equivalent drops
> pending coroutines and flips cancellation tokens for their Rust-side
> operations."

Scouting found the machinery already built and doc-commented as "the
C-g sweep" — none of it wired to any trigger. `Dispatcher::cancel` /
`cancel_all` (`command.rs:302-321`) drop parked coroutines and cancel
their jobs through `Parked.job`; the subsystem sweeps exist as
test-only `clear()` functions in `project_search.rs:431`,
`replace_jobs.rs:170`, and `io_effects.rs:293`, each carrying a comment
deferring to this slice. `resume_one` already discards resumptions for
unknown ids (`command.rs:401-434`), so a job completing after its
command was cancelled is harmless by construction. What this slice adds
is the trigger path (key → Lua command → effect → serve-loop handler),
the server-side bookkeeping (`command_owners`, `pending_requests`), the
orphaned-write eviction AL2-7 promised, and the Lua policy surface. The
divergence tracker's standing constraint applies: C-g stays Lua-driven
— no key is hardcoded in Rust.

### 9.1 Decisions

| # | Decision | Rationale |
|---|----------|-----------|
| CG1-1 | **C-g is an ordinary dispatched command, not an out-of-band interrupt.** The key arrives as a raw input event, resolves through the state keymaps, and dispatches a non-yielding command in the interactive domain. If a keychord is pending on the view, the router's existing continuation-fail reset consumes the key and aborts the chord; a second press then dispatches the command. | Emacs needs out-of-band quit because elisp blocks the input loop; iota's goal #2 architecture means the keystroke path is always live — there is nothing to interrupt, only pending work to drop. The progressive chord behavior (first press aborts the chord, second cancels background work) falls out of existing router semantics for free. |
| CG1-2 | **Global, not owner-scoped: one C-g drops every parked command, any owner.** The owner-scoped alternative (cancel only the acting connection's commands) is rejected for alpha and named as the contingency. | Every sweep registry is ownerless — staging tokens live inside the cancelled commands' own Lua state, unreachable from outside — so owner-scoping would mean retrofitting ownership onto four registries for a scenario alpha does not serve: multi-client today is one human mirroring (F-4), and remote multi-user servers are a CLAUDE.md non-goal. The built machinery (`cancel_all` + the `clear()` family) was designed as a global pair. If a shared server between distinct humans ever materializes, the contingency is per-registry ownership keyed at stage time. |
| CG1-3 | **The trigger crosses domains as `UiEffect::CancelPending`.** `iota.cancel_pending()` pushes the effect; the segment tail notes it during the effects drain and runs the handler at the end of the tail, after `take_newly_demoted()` lands in `command_owners`. | The `Dispatcher`, `command_owners`, and `pending_requests` are serve-loop fields, deliberately not Lua app-data (AL1-5: `ConnId` is a serve-loop concept) — an effect is the only clean crossing, and `Quit`/`Shutdown` are the precedent. Running after the ownership drain means the handler sees fully current bookkeeping. |
| CG1-4 | **Fixed sweep order: dispatcher → server bookkeeping → subsystem sweeps.** `Dispatcher::cancel_all()` (drops coroutines, cancels each `Parked.job` token), then `command_owners.clear()` and drop of all command-bound `pending_requests` entries, then `project_search::clear()`, `replace_jobs::clear()`, `io_effects` sweep. | `project_search::clear` drops waiters *unfired* on the stated assumption that nothing is left to resume — cancelling first makes that true. A completion racing in anyway resolves against a gone id and is discarded (`resume_one`'s unknown-id rule). Late prompt replies hit a missing `pending_requests` entry and no-op — the `remove_session` precedent. |
| CG1-5 | **Sweeps evict the provably dead; late completions re-orphan and the next sweep owns them.** `io_effects::clear` grows the eviction AL2-7 promised: retain a `Staged::Write` only while its path is still in `writes_in_flight`; completed-but-uncommitted write metadata (the 8.4 known leak) is dropped. Reads and replace stashes drop unconditionally; a job that stages back after the sweep leaves one bounded orphan for the next sweep (or shutdown clear). | No per-command keying exists and building it buys nothing (CG1-2). The uniform rule — evict now, tolerate re-orphaning, bounded by construction — replaces per-subsystem cleverness. In-flight writes are untouchable by design: their bytes moved into a job that completes regardless (AL2-5's data-loss guarantee). |
| CG1-6 | **Prompts: a server-side cancel drops the request entry; a client-side C-g during a modal prompt is a *decline*, not a cancel.** No prompt-retract wire message. | The protocol is frozen (G5-6) and this slice makes zero wire changes — the golden corpus must not move. The decline path already exists and resumes the command as `nil` (§8 / `declined_prompt_resumes_nil`); a client presenting a modal prompt owns its local escape hatch. |
| CG1-7 | **Not cancelled: view scan jobs, background parses, highlight state.** The sweep touches only command-anchored registries. | Scans are keystroke-superseded and leave-cancelled by `search.lua` (S-12: typing is the real cancel signal); a parse's entire cancellation story is the generation check (`syntax_jobs.rs:100` — no await points to observe a token). Neither is a user command; coupling C-g to self-superseding subsystems adds obligations and no user-visible effect. |
| CG1-8 | **Lua surface: the `iota.cancel_pending()` primitive plus a core `cancel` command; keys are package policy.** Core UI states (commandline, search) gain `C-g` beside their existing hardwired `<esc>` local cancels; `runtime/base` binds global `C-g` → `cancel`. The command: pending-operator reset (`iota.op.cancel`), `iota.cancel_pending()`, `iota.status("Quit")`. The server appends a count status ("Quit — cancelled N") to the acting connection only when N > 0, overriding the echo. | Mechanism/policy split (the S-11 precedent) and the D-series neutrality constraint: the engine ships a primitive, packages own keys. `<esc>`-beside-`C-g` in core states follows the existing `<esc>` precedent rather than extending Rust. The vim package's `C-g` conflict (vim shows file info) is a Phase 10 decision, deliberately not made here. |

### 9.2 Data flow

```
C-g (raw key event — wire unchanged)
  InputRouter: chord pending on this view?
    yes → continuation fails, chord aborts        ── existing reset; key consumed
    no  → state keymaps resolve:
      commandline/search states → local C-g = existing local cancel (Lua)
      otherwise → base global C-g → command "cancel"

command "cancel"                                   [input segment, non-yielding]
  iota.op.cancel(ctx)                              ── pending operator state
  iota.cancel_pending()  → UiEffects: CancelPending
  iota.status("Quit")

segment tail                                       [main thread]
  drain effects → Status "Quit" routed to owner; CancelPending noted
  take_newly_demoted() → command_owners            ── bookkeeping current
  CancelPending handler:
    n = parked count
    Dispatcher::cancel_all()      ── drop coroutines; Scheduler::cancel(Parked.job)
    command_owners.clear()
    pending_requests: drop command entries         ── late replies no-op
    project_search::clear()       ── waiters dropped unfired (built for this order)
    replace_jobs::clear()         ── orphaned gather stashes
    io_effects sweep              ── reads, stashes, orphaned writes; in-flight kept
    n > 0 → Status "Quit — cancelled n" to owner
```

### 9.3 Tests

- **Dispatcher:** extend the existing `cancel_all` unit: post-cancel
  resumption discarded; `Parked.job` token observed cancelled by the job.
- **Sleep-park:** dispatched `iota.async.sleep` + status; C-g; wake —
  no status ever arrives, `command_owners` empty, no leak (the
  `owner_disconnect` harness shape).
- **Prompt-park:** the `prompt_round_trip` shape, C-g between request
  and reply; the late reply no-ops (no resume, no panic).
- **Project search:** walk a large fixture, C-g mid-stream; walker job
  cancelled, waiter dropped unfired, results buffer stops filling; a
  fresh search afterwards works.
- **IO orphans:** stage → write lands → C-g before commit: metadata
  evicted, file intact, `modified` stays true. C-g mid-write: write
  still lands (AL2-5), entry re-orphans, next sweep evicts it.
- **Replace:** C-g while parked on a gather; stash swept; a fresh
  `replace_all` afterwards gathers from a clean slate.
- **Chord:** C-g with a chord pending aborts the chord only; the second
  C-g cancels (router-level pin).
- **No-op:** C-g with nothing pending → "Quit", no count status, no error.
- **Global semantics pinned:** two clients, A's command parked; B's C-g
  drops it (CG1-2, deliberate — the test documents the decision).
- **Regression:** golden corpus untouched at 33 pins (zero wire change);
  `:bench` scratch p50 unchanged.

### 9.4 Not in this slice

- Interrupting a *running* Lua segment (mlua hooks): segments are short
  by design; nothing observed needs it.
- Owner-scoped cancel (the CG1-2 contingency).
- A prompt-retract protocol message (post-freeze consideration, if ever).
- Any change to scan/parse cancellation (CG1-7 — owned by supersession).

### 9.5 As-built (2026-07-29, slice CG-2)

Landed as designed — no deviations from the §9.1 table. One notation
correction: the key token is `C-g` (the router's canonical ctrl form, the
`C-s`/`C-z` precedent), not the `<c-g>` this section's draft wrote.
Wiring: `UiEffect::CancelPending` + `iota.cancel_pending()` (`ui.rs`); an
`EffectOutcome.cancel_pending` flag noted in the effects drain; the sweep
is `Server::run_cancel_sweep`, called at the very end of `after_segment`
in the CG1-4 order, with command-bound `pending_requests` entries dropped
via `retain` (fire-and-forget clipboard acks keep theirs).
`io_effects::clear` grew the CG1-5 eviction — a `Staged::Write` survives
only while its path is still in `writes_in_flight`. The core `cancel`
command lives in `runtime/core/command.lua`; its operator reset is
guarded (`iota.op.cancel` re-enters `normal`, which the neutral base does
not define).

§9.3 outcomes: all landed. The CG1-1 chord pin held with zero router
changes — a mid-chord `C-g` is consumed as the failed continuation, the
second press cancels. The project-search and replace legs were already
unit-pinned by their AL slices (`clear_drops_a_live_search_without_firing_
its_waiter`, `clear_sweeps_entries_and_a_late_stash_is_dropped`); the
sweep tests cover the wiring above them. Golden corpus untouched at 33
pins. Live smoke: `:cmd nap` + `:bench 1 C-g` → "Quit — cancelled 1",
no late "woke"; the cancel round trip measured 382 µs and scratch p50
37–44 µs across three 500-key runs (the ~38 µs baseline, unchanged).
