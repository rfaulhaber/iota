# LSP Integration — Design

> Expands `DESIGN.md` §13 the way `docs/search.md` expands §14. Drafted
> 2026-08-06 for the Phase 9 pull-forward (AC-8, plan item 63): LSP is
> the last feature that could *invalidate* architecture rather than
> extend it, so it lands before the completion framework — while change
> is still cheap. The phase's risk checkpoint is explicit: **does the
> async architecture deliver imperceptible-latency LSP? If not, revisit
> the two-domain model before beta.** This document exists to make that
> checkpoint measurable rather than vibes-based.
>
> ~70% quality per the standing timebox discipline; the slice as-builts
> correct it. Multi-cursor policies were decided conservatively in
> `docs/multiple-cursor-semantics.md` §9 and are adopted here unchanged.

## 1. Scope and shape

Phase 9's feature list: diagnostics, goto-definition, references, hover,
signature help, rename, code actions, formatting, workspace symbols, and
a completion *source*. Everything except the completion source ships in
this phase; the source waits for Phase 8's completion framework (which
now lands *after* LSP, per AC-8) and gets only its API shape here (§12).

What LSP adds architecturally, versus the background subsystems that
exist:

- **A long-lived child process per language server** — the first real
  use of the "actors for isolated subsystems" exception (`CLAUDE.md`,
  decision 3). Syntax and search jobs are one-shot computations; a
  language server is a stateful peer that pushes unsolicited traffic.
- **Bidirectional JSON-RPC** — request/response *and* server-initiated
  notifications, over stdio with `Content-Length` framing. None of this
  touches `iota-protocol`; it is a private wire between server process
  and editor core (§2, L-2).
- **Document synchronization** — the editor must narrate every buffer
  change to the server, on the keystroke path's budget (§5).
- **Results that outlive their request context** — diagnostics arrive
  whenever the server feels like it, against a buffer version that has
  possibly moved on (§6).

Everything else is composition of machinery that already exists: the
doorbell wake (AL1-2), staged-payload effects (AL2-1), generation-
stamped installs (AL1-7), the C-g sweep (CG1-4/5), typed hooks (E-1),
results buffers (SR-6), and the styled-span render bake (TS-3/SR-2).

## 2. Decisions

| # | Decision | Rationale |
|---|----------|-----------|
| L-1 | **One crate, actor-per-server.** `crates/iota-lsp` owns JSON-RPC framing, request-id correlation, capability storage, and server lifecycle. Each running language server is a pair of tokio tasks (stdin writer draining an outbound channel; stdout reader pushing inbound traffic onto a crossbeam channel and ringing the doorbell). The transport is a trait; tests run against an in-memory scripted peer, no child process needed. `iota-lsp` depends on `iota-core` (`TextStore` for snapshots and position conversion) and `lsp-types`, never on `iota-lua` — `iota-lua` wires it in, exactly the `iota-treesitter` relationship. | The actor exception was written for this ("LSP server processes"). The writer task is what makes sends non-blocking from the main thread — the loop never touches a child's stdin. The reader-thread-feeds-crossbeam-channel shape is `SocketEnd`'s proven pattern (P4-2). A trait-backed transport is the difference between testing lifecycle logic headless and needing a mock binary on every CI platform. |
| L-2 | **Zero editor-protocol wire changes at LSP-alpha.** `DiagnosticsUpdate` — reserved in DESIGN §6.2 since Phase 1, never built, absent from the frozen 33-pin corpus — stays unbuilt. Diagnostics render as a server-side paint layer through the existing styled-span bake (L-6); hover and signature help render in the message area; references, workspace symbols, and the diagnostics list are results buffers (the SR-6 `*search*` pattern). The corpus does not move. | The freeze is a public differentiator (AC-6) and the house precedent is strong: TS-3 shipped full highlighting and SR-2 shipped match overlays through spans that already existed. A minor bump is *legal* (additive, §6.4) but buys nothing yet: the TUI has no popup, gutter-sign, or virtual-text affordance to feed, so a diagnostics message would deliver data no client can display better than the server already paints. Revisit when a client capability actually needs client-side diagnostic data (GUI client; TUI popups) — that is the moment `DiagnosticsUpdate` gets designed against real rendering, the G5 lesson. |
| L-3 | **Requests ride the yield-effect vocabulary; pushes ride the doorbell.** Command-initiated requests yield `{__effect = "lsp", token}`: params are staged in an `LspStaging` app-data map at call time, the request is handed to the writer task, and the response stages back for the resumed segment to consume as plain Lua tables (bulk, TS-2 style). E_STALE, ownership/attribution (AL1-4/5), and C-g all apply unchanged because a parked LSP command is just a parked command. Server-initiated traffic (diagnostics, progress, log messages) is not command-anchored: reader channel → `Wake` → main-thread install → typed hook. | After AL-2 there is exactly one way Lua suspends; LSP must not become a second. The staging split (tokens, never payloads, AL2-1) matters here more than for file IO — a `textDocument/references` response can be megabytes of JSON that Lua only wants twenty rows of. The push/pull split mirrors reality: a response belongs to a command, a diagnostic belongs to a buffer. |
| L-4 | **Document sync: debounced full-text first; the incremental log is a named, measured contingency.** `didOpen` sends full text at attach. Edits mark the buffer lsp-dirty and arm a flush deadline (`LSP_SYNC_DEBOUNCE`, provisional 150 ms, measured before pinning); the flush snapshots the store (`clone_box`, O(1)), and the writer task serializes off-thread — main-thread cost is the dirty-flag write and the rope clone, µs-class. Any LSP request against a dirty buffer flushes first through the same writer queue (send ordering is the sync barrier). LSP version = buffer version at flush: monotonic, and every *synced* state maps 1:1 (§13's rule, applied to flushed states — coalesced keystrokes between flushes are invisible to the server by construction). The contingency, built only if measurement demands it: an `LspEdit` log on the buffer's single mutation path (the `SyntaxEdit` precedent — bounded, byte spans + replacement text, overflow ⇒ full-text resync). | Full-sync is unconditionally correct and its main-thread cost is provably tiny; the *server-side* cost (re-transmitting a 200 KB file per flush) is the term to measure, not assume — the TS-7/AL-1 lesson says measure before building the clever thing. The debounce also matches how servers actually work: rust-analyzer debounces analysis internally, so sub-150 ms sync granularity buys nothing. The barrier-by-queue-order trick means "flush before request" needs no locks and no async coordination. |
| L-5 | **Position encoding: offer `utf-8`, fall back to UTF-16 conversion confined to `iota-lsp`.** The initialize request offers `["utf-8", "utf-16"]`; servers that accept utf-8 (rust-analyzer does) get byte offsets straight through. For utf-16 servers, conversion runs in `iota-lsp` against the flushed snapshot the position refers to — never against live text, so a conversion can never race an edit. | §13's confinement rule, sharpened: LSP 3.17's `positionEncoding` makes the entire UTF-16 tax optional for the servers that matter most to this project. Converting against the synced snapshot (which the flush already retains for exactly one round) makes correctness independent of typing during the request. |
| L-6 | **Diagnostics are mark-backed engine state, painted like syntax.** A per-buffer `DiagnosticStore` (in `iota-lua` app-data beside `SyntaxStore`): each diagnostic's range is a before/after-bias mark pair, so ranges remap across edits for free and squiggles never flicker or go stale between publishes. Severity → style-group mapping is Lua policy resolved once per publish (`iota.lsp.diagnostic_groups` + the existing `styles_for` bulk crossing — the TS-3 attach shape); the render bake paints diagnostics after syntax/injections and before overlays, so search highlights win over squiggles (HL-6 later-paint-wins, extended). Publish replaces the buffer's set wholesale: free old marks, mint new ones. Lua reads bulk: `buffer:diagnostics([{from, to}])` → `{severity, message, code, from, to}` tables, plus `buffer:diagnostic_counts()` for statuslines. | The overlay store (SR-2) is view-scoped and *drops* on edit — the honest-blank rule is right for search matches (superseded by the next keystroke's re-run) and wrong for diagnostics (the next publish is hundreds of ms away; dropping means squiggle flicker on every keystroke). Marks are the architecture's own answer to positions-that-survive-edits (§4.3 names them the foundation for exactly this), and per-batch remap cost is O(affected). Painting engine-side keeps the per-keystroke render path Lua-free (HL policy precedent) and buffer-scoped (every view of the buffer shows the same squiggles, mirrors included, with zero per-view bookkeeping). |
| L-7 | **Server registry is Lua policy; lifecycle is Rust mechanism.** `iota.lsp.register{ name, cmd, args?, languages, root_markers?, settings? }` — packages and user config call it (the grammar-registry analogue, but user-extensible because server binaries are user-installed). Activation rides the existing mode machinery: a language mode's enter hook (or the neutral `buffer-open` tail) calls `iota.lsp.ensure(buffer)`, which resolves `(registered server, workspace root)` — root by walking `root_markers` up from the file's directory, else the workspace root (SR-6's cwd rule) — and starts or reuses the instance keyed `(server name, root)`. One server per buffer at alpha: the first registered server matching the language wins; §13's capability routing and precedence list are deferred until a second server per language actually exists. didOpen on attach, didClose on buffer language-detach or `:e` replacement. | Mechanism/policy is the house split (M-1, S-11, CG1-8). Keying by (server, root) is what makes two workspaces sharing a server name get separate instances — the Phase 11 workspace story inherits it. Deferring multi-server routing is honest scope control: it is pure additive policy atop this design, and building it against zero real use cases is how APIs go wrong (the reference-extension lesson). |
| L-8 | **Multi-cursor policies: adopted verbatim from MC §9.** Hover, signature help, goto-definition, references act on the **primary** cursor. Rename applies the server's workspace edit as-is, cursor count irrelevant; cursors remap via marks. Formatting ignores cursors. Completion fan-out is Phase 8's problem. | Decided conservatively in 2026-06 precisely so this phase would not relitigate them; nothing learned since contradicts them. |
| L-9 | **Workspace edits: gather async, apply sync, all-or-nothing per apply.** Rename (and multi-edit code actions) resolve in three stages: (1) the parked request returns the workspace edit; (2) *gather*: any target files not open in a buffer are loaded through the io-effect path into detached buffers (`create_buffer` + `apply_load`, no view) — each load parks, fine; (3) *apply*: one non-yielding segment checks every target buffer's version against its last-flushed LSP version and — only if all match — applies each buffer's edits as one reverse-positional batch via `Editor::transact_buffer` (one undo node per buffer, SR-7's hold-aware seam), then stages saves for the detached buffers and closes them on commit. Any version mismatch aborts the whole apply with a message; no partial rename, no auto-retry. | The §4.2 idiom, stretched to N buffers: because the apply segment cannot yield, version-check-then-apply is atomic by construction — all-or-nothing costs nothing extra and partial renames are the worst LSP UX there is. Loading unopened files through the same effect path the `edit` command uses means zero new IO machinery; a buffer-without-a-view already exists in the data model (views are siblings, D5). Refusal over retry: a rename computed against text the user has since changed should be re-run by the human, not replayed by the editor (the SR-7 bounded-retry precedent is for *mechanical* re-gathers; rename is semantic). |
| L-10 | **Cancellation and lifecycle join the existing rules; nothing new is invented.** C-g: parked LSP commands drop with `cancel_all` as any parked command; `LspStaging` joins the CG1-4 sweep order with the CG1-5 uniform rule (evict staged params/responses; a response landing post-sweep re-orphans, bounded, next sweep owns it); a best-effort `$/cancelRequest` goes to the server for in-flight ids. Server crash or unresponsive-on-shutdown: status message, affected buffers detach to server-less (diagnostics cleared, requests fail `nil, {code="lsp_down"}`), no auto-restart at alpha — `:lsp-restart` re-runs `ensure`. Editor shutdown: `shutdown`/`exit` per server with a bounded wait (the AL2-5 drain precedent, same 5 s ceiling), then kill. | Every clause is an existing pattern applied to a new registry — the design goal is that LSP adds zero novel lifecycle semantics. Auto-restart loops are a classic footgun (a crashing server restarting forever); alpha users can type a command. |
| L-11 | **The risk checkpoint is a measured gate with named numbers.** A permanent `#[ignore]`'d `measure_lsp` harness (the `measure_highlight_phases`/`measure_search` lineage) plus a rust-analyzer dogfood smoke on this repository. Gates: (a) keystroke p50 on a large lsp-attached buffer must hold the §6.5 ≤1 ms server budget (the sync hot-path cost: dirty-flag + deadline arm + rope clone); (b) doorbell-to-painted-diagnostics main-thread cost (the install + mark minting + repaint, excluding server think time) ≤ one frame; (c) hover/goto round-trip main-thread cost µs-class with all latency attributable to the server process. Numbers land in the as-built; a blown budget triggers the two-domain revisit *now*, before beta — that is what the pull-forward is for. | An unmeasured checkpoint is a vibe. Separating main-thread cost from server think time is the point: the architecture promises the *editor* never blocks — it cannot promise rust-analyzer is fast, and conflating the two would produce a false verdict in either direction. |
| L-12 | **Feature scope and explicit deferrals.** In: diagnostics (paint + counts + `]d`/`[d` navigation + list buffer), hover, goto-definition, references, signature help, rename, formatting (buffer-wide), code actions (list → numbered prompt pick), workspace symbols. Out, named: completion UI (Phase 8; source API shape in §12), semantic tokens (tree-sitter owns highlighting; revisit never, probably), inlay hints (needs virtual text = client affordance = wire; queued behind the same trigger as L-2's revisit), `workspace/didChangeWatchedFiles` (needs the `notify` integration, unbuilt), snippets (needs placeholder infrastructure, Phase 8+), `willSaveWaitUntil` (synchronous-blocking by design — conflicts with goal #2; declined in capabilities). A `buffer-save` typed event lands in LS-2 (closing the E-2 known gap) so `didSave` has a seam. | Scope is the §13 list minus what has no rendering affordance or conflicts with the architecture's promises. Declining `willSaveWaitUntil` is a *values* decision worth recording: an editor that never blocks input does not hold a save hostage to a language server round trip. |

## 3. Architecture and data flow

```
                        ┌────────────────────────────── iota-lsp ──┐
  main thread           │  writer task        reader task          │   child
  (serve loop)          │  (tokio)            (tokio)              │   process
                        │                                          │
  flush/request ──queue──▶ frame + serialize ──▶ stdin             │  rust-analyzer,
                        │                                          │  lua-ls, …
  Wake ◀──doorbell──────── crossbeam ◀── parse frames ◀── stdout   │
                        └──────────────────────────────────────────┘

  Wake handler (main thread, per inbound message):
    response {id}    → LspStaging: stage result; Dispatcher::resolve → doorbell
                       (the parked command resumes as its own segment, AL1-3)
    publishDiagnostics → DiagnosticStore install: free old marks, mint new,
                       resolve severity styles (Lua, bulk), repaint buffer
                       windows (render_buffer_windows, the AL1-7 shape),
                       fire `diagnostics-updated` hook
    $/progress, logs → status/message policy in Lua (iota.lsp hooks), throttled
```

A command-initiated request, end to end (hover as the exemplar):

```
:cmd lsp-hover                      [input segment, owner = conn]
  iota.lsp.hover(view)
    primary cursor → mark; buffer dirty? → flush enqueued first (L-4 barrier)
    params staged; request sent (id ↔ CommandId recorded)
    yield {__effect = "lsp", token}          ── command parks (D7, unchanged)

server replies                       [reader task → doorbell]

resume                               [wake segment, owner = same conn (AL1-5)]
  result consumed from staging as a Lua table
  render policy: first line → iota.message (multi-line: message area shows
  head + "(k more lines — :lsp-hover-doc opens the rest in a split)")
```

The E_STALE rules need no LSP-specific help: positions captured before
the yield are marks (the shim does this, not the user), and a command
that applies edits after resuming hits the standard staleness guard.

## 4. Lifecycle

`initialize` is sent by the ensure path with the negotiated capability
set (position encoding per L-5; sync kind Full; the declared-off
features per L-12). Capabilities the server returns are stored on the
instance and consulted by every feature shim — a request the server
does not support fails fast as `nil, {code = "unsupported"}` without a
wire round trip. `initialized` follows; `didOpen` per attached buffer.

Instance states: `starting → ready → dead`. Requests against `starting`
queue in the writer channel behind `initialize` (ordering is the
mechanism again); against `dead`, fail as `lsp_down`. The reader task
detects EOF/exit, pushes a `ServerExited` event, and the Wake handler
runs the L-10 detach. `:lsp-status` lists instances, roots, states, and
open-document counts — the observability command, first, because every
debugging session starts there.

## 5. Document sync detail

Per-buffer sync state lives beside the store snapshot machinery:
`{ attached_instance, last_flushed_version, dirty, deadline }`. The
buffer's single mutation path (invariant #3) sets `dirty` and arms the
deadline via a scheduler timer job that rings the doorbell (the
syntax_jobs shape — the serve loop's deadline math is not touched).
Flush on: deadline, pre-request barrier, `didSave`, and detach
(`didClose` carries nothing but must be ordered after the last change).

Full-text flush cost, main-thread: `clone_box` + channel send. The
serialization (rope → String → JSON) happens on the writer task against
the snapshot. `measure_lsp` gate (a) pins the main-thread half;
the contingency trigger for the incremental log is the *server-side*
half showing up in gate (b)/(c) latencies or in dogfooding (rust-
analyzer visibly re-analyzing from scratch on large files).

## 6. Diagnostics detail

Install replaces wholesale per buffer (LSP semantics: each publish is
the complete set). Mark minting is O(n) per publish against n live
diagnostics — bounded by `DIAGNOSTIC_CAP` (provisional 5 000 per
buffer, `MATCH_CAP` lineage; beyond it, highest-severity-first wins and
the count command says `(clipped)`).

Paint: `line_spans`' merge gains a diagnostics source between
injections and overlays. Ranges resolve mark→offset at paint time (the
marks are current by definition); severity groups (`error` → 
`diagnostic.error` etc.) resolve through the style registry exactly as
`search.match` does (SR-2), with theme entries for underline-styled
defaults. A publish for an unattached/closed buffer drops silently.

Navigation is neutral core policy over the bulk read: `]d` / `[d`
(package bindings) → `lsp-next-diagnostic` moves the primary cursor to
the next range start and echoes its message — the echo *is* the alpha
hover-under-cursor story, deliberately pull-based (no cursor-moved hook
exists; adding one for auto-echo is a decided non-goal this phase — the
message area is one line and unsolicited churn in it is noise). The
diagnostics list (`lsp-diagnostics`) is a results buffer in a split:
`file:line:col severity message` rows, `<cr>` jumps, `q` closes — the
SR-6 mode reused with a different fill.

## 7. Read-only requests

Hover, signature help: primary cursor, message-area rendering (L-2),
multi-line overflow to an on-demand split. Goto-definition: single
target jumps directly (same buffer: caret move + follow-caret clamp;
cross-file: the `edit` path then caret placement — composes with the
prompt-and-io parking that `edit` already does); multiple targets fall
through to the references list. References and workspace symbols:
results buffers. All of them: version-tolerant on arrival — a jump
target in a buffer that advanced past the request's flushed version
clamps and warns rather than raising (the search-jump precedent);
list rows re-resolve lazily on `<cr>` (jump to stale row → clamp).

## 8. Mutating requests

Formatting (`lsp-format`): buffer-scoped, the server's `TextEdit[]`
normalized to one reverse-positional batch, one undo node via
`transact_buffer`, version-guarded like every apply (L-9's single-
buffer degenerate case). Range formatting deferred until selections
demand it.

Rename (`lsp-rename`): prompt for the new name (F-5 prompt), park on
the request, then the L-9 three-stage apply. The echo reports scope
honestly: `renamed in 3 buffers (1 loaded, saved)`.

Code actions (`lsp-code-action`): request at the primary cursor with
the current diagnostics as context; response titles render as a
numbered message-area prompt (the F-5 prompt carrying `1) fix import
2) qualify name …`); the picked action's workspace edit applies via
L-9, or its command executes via `workspace/executeCommand`. A
resolve round trip (`codeAction/resolve`) parks again — just another
yield.

## 9. Lua surface (shims in `runtime/core/lsp.lua`)

```lua
iota.lsp.register{ name, cmd, args?, languages, root_markers?, settings? }
iota.lsp.ensure(buffer)          -- idempotent; mode/hook tail calls this
iota.lsp.instances()             -- for :lsp-status
iota.lsp.hover(view)             -- → {contents} | nil, err        [parks]
iota.lsp.definition(view)        -- → {locations} | nil, err       [parks]
iota.lsp.references(view)        -- → {locations} | nil, err       [parks]
iota.lsp.signature(view)         -- → {signatures} | nil, err      [parks]
iota.lsp.rename(view, name)     -- → {workspace_edit} | nil, err  [parks]
iota.lsp.format(buffer)          -- → {edits} | nil, err           [parks]
iota.lsp.code_actions(view)      -- → {actions} | nil, err         [parks]
iota.lsp.symbols(query)          -- → {symbols} | nil, err         [parks]
buffer:diagnostics([range])      -- bulk tables, engine-backed
buffer:diagnostic_counts()       -- {error=, warning=, info=, hint=}
```

Neutral commands (`lsp-hover`, `lsp-definition`, `lsp-references`,
`lsp-rename`, `lsp-format`, `lsp-code-action`, `lsp-diagnostics`,
`lsp-next/prev-diagnostic`, `lsp-symbols`, `lsp-status`,
`lsp-restart`) live in core/base; keys are package policy — vim binds
`K`, `gd`, `gr`, `]d`/`[d`; cua binds `F2` (rename), `F12` (goto),
`S-F12` (references). Errors follow §9 of `DESIGN.md`: environmental
failures (`lsp_down`, `unsupported`, `timeout`) return `nil, err` and
surface via `iota.message`; the command layer never raises for them.

## 10. Slice plan

| Slice | Contents | Proof |
|-------|----------|-------|
| LS-1 | `iota-lsp` crate: framing codec, transport trait + in-memory test peer, request correlation, lifecycle state machine (initialize/shutdown/crash), capability storage. No Lua. | Crate tests: handshake, id round trip, malformed-frame recovery, EOF → dead, bounded shutdown. |
| LS-2 | Registry + ensure + document sync: `iota.lsp.register/ensure`, (server, root) instances, didOpen/didChange (debounced full sync)/didClose, the flush barrier, `buffer-save` typed event + didSave, `:lsp-status`. | Integration tests against the scripted peer (sync ordering, barrier, version mapping); live smoke: rust-analyzer initializes on this repo, `:lsp-status` shows it, sync traffic logged. |
| LS-3 | Diagnostics: `DiagnosticStore` (mark-backed), paint source + theme groups, counts, `]d`/`[d` + echo, results-buffer list. | The visible payoff. Tests: publish/replace/remap-across-edits, cap, stale-buffer drop, paint merge order; live smoke: a real diagnostic squiggle in this repo, surviving edits above it un-flickered. |
| LS-4 | The effect vocabulary + read-only features: `{__effect="lsp"}` park/resume, `LspStaging`, hover, goto-definition (incl. cross-file), references, signature help. | Tests: park/resume through the scripted peer, E_STALE composition, owner attribution, C-g mid-request; live smoke: `gd` across files, `K` on stdlib. |
| LS-5 | Mutating features: formatting, rename with the L-9 three-stage apply (incl. unopened files), code actions with the numbered pick. | Tests: all-or-nothing version guard, multi-buffer undo nodes, detached-buffer load/save round trip, declined pick; live smoke: rename across two files in this repo. |
| LS-6 | Workspace symbols; `measure_lsp` harness; the risk-checkpoint verdict recorded here as-built; CG sweep extension (`LspStaging` eviction) verified under churn. | Gates (a)/(b)/(c) numbers in the as-built; the checkpoint sentence in the plan flipped from question to answer. |

Dependencies: LS-3 needs only LS-2; LS-4 needs LS-2; LS-5 needs LS-4.
LS-3 and LS-4 are parallel-safe by the G-3 scoping rules.

## 11. Tests beyond the slice table

- **Attribution:** two clients, A parks on hover, B types — the hover
  message reaches A (the AL1-4 rule, LSP leg).
- **Crash mid-request:** parked command resumes `nil, lsp_down`; store
  cleared; `:lsp-restart` gets a fresh instance and diagnostics return.
- **Sync/version property:** arbitrary edit bursts + flushes: every
  flushed state's text equals the buffer text at its recorded version
  (the 1:1 mapping, property-tested against the scripted peer's echo).
- **Regression:** golden corpus untouched at 33 pins (zero wire change
  is a *tested* property of the whole phase); scratch `:bench` p50
  unchanged; the 205 KB attached-buffer p50 (AL-1's 666 µs datum)
  re-measured with sync active — gate (a)'s realistic form.

## 12. The Phase 8 seam (completion source, shape only)

The completion framework will consume sources as
`{ name, trigger_chars?, complete = function(ctx) → candidates }`
where `complete` may yield (an LSP source parks on
`textDocument/completion`; a buffer-word source returns synchronously).
This phase guarantees only that `iota.lsp` can express that function —
the request shim, `positionEncoding` handling, and staging all exist
after LS-4 — and defers candidate shape, filtering, resolve-on-select,
and every UI question to Phase 8, designed against this seam.

## 13. Deferred / declined, consolidated

Deferred with triggers: incremental sync (L-4, trigger: measurement);
`DiagnosticsUpdate` wire message + client-side diagnostic UX (L-2,
trigger: a client with the affordance); multi-server capability routing
(L-7, trigger: a real second server); inlay hints (behind the L-2
trigger); watched files (trigger: a server that demonstrably needs it);
range formatting; auto-echo-on-cursor-rest (trigger: a cursor-idle hook
existing for other reasons). Declined on values: `willSaveWaitUntil`
(L-12); auto-restart loops (L-10); semantic tokens (tree-sitter owns
highlighting — reversal would need evidence tree-sitter cannot provide
something users need).

## 14. As-built notes

**LS-1 (2026-08-06).** As designed — `crates/iota-lsp`: `codec`
(Content-Length framing), `message` (JSON-RPC model), `transport`
(trait + in-memory peer), `instance` (task pair, correlation,
lifecycle, capability storage). 26 crate tests cover the proof list
(handshake, out-of-order id round trip, malformed-frame recovery,
EOF → dead, bounded shutdown clean/killed) plus doorbell ring and
queue-behind-initialize ordering. Findings:

- **Two deferrals into LS-2, both cheap:** the `iota-core` dependency
  (L-1 names it for `TextStore`, but LS-1 consumes nothing from it —
  an unused dep is noise) and the child-process transport (lands
  beside the rust-analyzer live smoke that first exercises it; needs
  tokio's `process` feature). The tested LS-1 surface is the trait +
  `ScriptedPeer`, which is *public* API, not `#[cfg(test)]` — LS-2's
  integration tests drive the same peer from `iota-lua`.
- **The lifecycle machine advances only in `pump()`, on the owning
  thread.** The reader/writer tasks carry bytes, never state — nothing
  to lock, and every transition is single-threaded by construction.
- **Shutdown does not await the shutdown *response*.** `shutdown` then
  `exit` are enqueued in order, the outbound channel closes (the
  writer drains and closes the server's stdin), and one bounded wait
  watches for EOF; past the deadline the drop path kills. `Drop` is
  the universal escalation — dropping any instance aborts the tasks
  and fires the kill switch, so a live server cannot leak.
- **Crash-mid-request is crate mechanism:** EOF fails every pending
  request with a synthesized `SERVER_DIED` (-32099) error response
  (token-sorted, deterministic) before `Exited` — §11's "resumes
  `nil, lsp_down`" needs no bookkeeping above this layer.
- **Response parsing is deliberately lenient.** A response that
  classifies (has an id) but whose body is unreadable — malformed
  `error` member, or neither `result` nor `error` — still resolves its
  pending request, as an error. The strict alternative is a parked
  command that hangs forever on a server bug. Requests and
  notifications stay strict (drop + warn; framing unaffected).
- A failed `initialize` (error reply *or* unreadable result) emits
  `InitializeFailed` and marks the instance `Dead` while the process
  may live; the drop path reaps it. No auto-restart, per L-10.

**LS-2 (2026-08-06).** As designed with one structural correction —
`iota-lua/lsp.rs` (registry, ensure, sync ledger), `runtime/core/
lsp.lua` (policy wrappers, hooks, commands), `ChildTransport` and the
snapshot-carrying `Outgoing` channel in `iota-lsp`. 11 integration
tests against the scripted peer; live smoke on this repository:
rust-analyzer ready, `:lsp-status` row, didOpen/didChange logged.
Findings:

- **Dirty is derived, not set by the mutation path.** §5 put the dirty
  flag on the buffer's single mutation path; as built, `note_edits`
  runs in the server's `after_segment` — where every edit source ends
  its segment — and derives dirty from `version ≠ last_flushed`.
  Invariant #3 stays untouched, the cost is a few u64 compares per
  segment, and the serve loop's deadline math is untouched too (the
  deadline is a scheduler sleep job ringing the doorbell). The barrier
  works off the version compare alone, so a same-segment edit +
  request still flushes correctly regardless of sweep timing.
- **didOpen waits for `Ready` and snapshots at send time**: a buffer
  attached while the server boots opens with whatever text it holds
  when `initialized` lands — nothing typed during boot is lost or
  needs a catch-up flush.
- **Ensure is also the detach path.** One idempotent resolution covers
  attach, `:e` replacement (didClose old → didOpen new, same
  instance), language switches, and buffers that stopped matching;
  didClose is ordered behind a final flush of pending changes.
- **The transport factory realizes the L-1 trait payoff**: ensure
  spawns through a factory stored in `LspState`; production is
  `ChildTransport::spawn` (landed here, per the LS-1 deferral),
  integration tests swap in the scripted peer. Child stderr is
  discarded (`Stdio::null`) — capture is deferred, trigger: a real
  debugging need.
- **Dead instances stay listed** with inert sync entries (every send
  requires `Ready`), which satisfies no-auto-restart literally: later
  ensures attach inertly to the dead instance until `:lsp-restart`
  drops it and re-ensures its buffers against a fresh spawn.
- Server-initiated requests are declined with MethodNotFound until a
  handler exists — rust-analyzer falls back to initializationOptions
  when `workspace/configuration` fails, which is exactly the L-7
  settings passthrough.
- The registry stores Rust-side behind `iota.lsp.register` (still
  Lua-fed policy); embeddings without `lsp::install` get inert
  soft-fails from every `iota.lsp.*` wrapper.
- The `buffer-save` typed event (E-2's gap) is fired by the base save
  command on a completed write; core/lsp.lua bridges it to
  flush-then-didSave.
