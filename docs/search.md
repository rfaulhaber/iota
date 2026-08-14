# Search and Replace — Design

> Expands the `DESIGN.md` §14 sketch into an implementable design. Written
> 2026-07-13, ahead of Slice SR-1 (Phase 7). Where this document and
> `DESIGN.md` §14 disagree, this one wins; §14 stays as the summary.
> Decisions are logged S-1..S-12 (§13); the slice plan is SR-1..SR-6 (§14).

## 1. Goals and constraints

Phase 7 scope (project plan): incremental search, regex/case/word toggles,
single / all / interactive replace, viewport match highlighting, history, a
query builder for extensions, and streaming project-wide search. Alpha
follows this phase.

The constraints that shape everything below:

- **Rust owns matching; Lua owns policy.** Query compilation and execution
  are Rust core (CLAUDE.md, Rust Core Responsibilities); Lua owns the
  session shape, trigger keys, smart-case, jump-on-type, and all replace UX.
- **One mutation path.** Every replacement rides `Buffer::apply` as one
  normalized batch — one version bump, one mark remap, one undo node
  (cross-cutting invariant 3). No second apply mechanism.
- **Background scope rides the AL-1 machinery.** Whole-buffer and project
  scans reuse the snapshot + generation + doorbell pattern that background
  parsing proved (`docs/async-loop.md` AL1-6/7, `syntax_jobs.rs`); nothing
  new is invented for hand-off.
- **The protocol is frozen (1.0-beta, G5-6).** Match highlighting is
  computed and merged server-side into the existing `StyledSpan` bake — no
  new wire concepts. (Additive changes remain possible under
  `docs/protocol.md`'s minor-bump rule, but this design needs none.)
- **Paradigm-neutral** (keymap-state-mode.md §13). The search state,
  session, and commands are neutral mechanism in `runtime/core`; `/` vs
  `C-f`, jump-as-you-type vs jump-on-commit, and `:s` are package policy.
- **Measure before pinning constants** (TS-7 lesson). The sync/background
  threshold and the copy-based execution strategy are validated by a
  `measure_search` harness in SR-1, not assumed.

## 2. Ownership and data model

```
iota-core       search.rs: query spec, compile, execute over TextStore.
                View gains the overlay store (ranges + opaque style ids) —
                the "view-local search highlights" slot DESIGN §2.1 and
                docs/divergences.md already reserve.
iota-lua        Lua surface (buffer:find_all / replace_all / find,
                view:set_overlay), overlay style resolution through the
                StyleRegistry, search_jobs.rs (background scans, mirroring
                syntax_jobs.rs).
iota-server     render.rs overlay paint pass (after syntax spans, before
                the StyledSpan bake); drain_background hookup.
runtime/core    search.lua (session + "search" state + commands),
                history.lua (generic input-history ring), query builder.
runtime/cua     C-f / F3 / S-F3 bindings (fills the documented "no find
                (Phase 7)" gap, G2-7).
runtime/vim     / ? n N bindings; `:s` explicitly deferred to the vim
                package's own command parser, post-Phase 7.
```

### 2.1 The query spec — the boundary type

A plain table (Lua) / struct (Rust); the entire search feature keys off it:

```lua
{ pattern = "foo",          -- required
  regex = false,            -- false → literal (regex::escape'd)
  case_insensitive = false,
  whole_word = false }      -- wraps compiled pattern as \b(?:P)\b
```

Reserved-but-unimplemented fields (accepted, validated, not yet honored):
`in_range = {from, to}` lands with SR-1 (trivial: it is the execution
range); `in_syntax_node = "function_definition"` is deferred (§15) but the
spec carries it so the query-builder API is stable from day one.

**Smart-case is Lua policy** (S-11): the session computes
`case_insensitive = not pattern:find("%u")` when the package enables
smart-case; Rust only ever sees the resolved flag.

### 2.2 Matches

A match set is `{version, ranges}` — absolute byte ranges over the buffer,
stamped with the buffer version they were computed at, plus a `clipped`
flag when `MATCH_CAP` truncated enumeration. Ranges are **never** converted
to marks wholesale (S-3): a thousand-match set as mark pairs would swamp
the O(marks × changes) remap path (`mark.rs`) for data that costs
microseconds to recompute. Staleness is handled by re-running the search,
not remapping results. The one mark in the feature is the session's origin
(cursor snapshot for cancel-restore), which uses the ordinary
`view:cursors()` snapshot + `set_selections` restore path instead.

## 3. The engine: `iota-core/search.rs`

`regex` becomes a direct workspace dependency (it is already in the
lockfile transitively via `env_filter`/`tree-sitter`, so the tree cost is
zero; CLAUDE.md's suggested-deps table has always listed it).

**Compilation.** Spec → `regex::Regex` via `RegexBuilder`: literal patterns
are `regex::escape`'d; `whole_word` wraps as `\b(?:pattern)\b` (the regex
crate has no lookaround, but `\b` is Unicode-aware and covers the editor
case); `case_insensitive` maps directly. Bad patterns return a
`QueryError` — user typos are environmental failures, so the Lua surface
returns `nil, err` (DESIGN §9 convention), never raises.

**Execution over the rope (S-1).** The regex crate wants contiguous input;
ropey is chunked. v1 materializes the searched range via the existing
`TextStore::slice(range) -> String` (`textstore.rs:32`) and runs
`find_iter`, mapping match offsets back to absolute positions. Rationale:

- The interactive path only ever searches scopes at or below
  `SEARCH_SYNC_MAX` (§7), where an O(scope) copy is tens of microseconds —
  and the copy is the *bounded* term, unlike pathological regex scan time,
  which the same threshold also bounds.
- The background path copies from a `clone_box` snapshot on the tokio
  worker — zero interactive cost regardless of size.
- Two contingencies are named, unbuilt, and measured-for in SR-1's
  harness: a version-keyed materialized-text cache (amortizes the copy
  across the per-keystroke re-searches of one search session), and
  `regex-cursor` (streaming regex over rope chunks, Helix's approach) if
  copies ever dominate. The §6.5 background-highlighting review showed how
  cheap it is to decline machinery when the numbers say no; this follows
  the same discipline.

**Empty and adjacent matches.** Enumeration follows `find_iter` semantics:
an empty match advances one char, so no two returned ranges coincide, and
adjacent ranges (`end == start`) are legal — which is exactly the boundary
`Buffer::apply`'s overlap rule permits (multiple-cursor-semantics §5.1:
adjacency is not overlap). Replace therefore never triggers the
conservative overlap-drop path by construction; a test pins this (§16).

**Cap.** `MATCH_CAP` (10 000, kin to MC-6's edit-count threshold) bounds
enumeration; a clipped set renders its count as `10000+` and disables
replace-all until the scope is narrowed (replacing a knowingly-incomplete
match set silently would be a lie).

## 4. The Lua surface

Bulk results in one boundary crossing, per the `syntax_captures` precedent
(`crates/iota-lua/buffer.rs`):

```lua
local matches, err = buffer:find_all(spec)      -- array of {from, to}, or nil, err
local n = buffer:replace_all(spec, replacement)  -- one undo node; returns count
local q = iota.query():regex("fn\\s+(\\w+)"):case_insensitive()
buffer:find_all(q)                               -- builder is sugar over the spec
```

- `iota.query()` (S-9) is a ~30-line Lua fluent builder producing a spec
  table; the *spec* is the boundary contract, the builder is convenience.
  Extensions can pass raw tables; the builder exists so the CLAUDE.md
  boundary-pattern sketch is real.
- `replace_all` replacement strings support `$1`/`${name}` capture
  expansion in regex mode (via `Captures::expand`); literal mode inserts
  the replacement verbatim.
- Positional results obey the existing staleness regime: ranges are valid
  for the current segment; anything held across a yield must re-run or go
  through marks explicitly (stale.rs raises `E_STALE` exactly as for any
  other raw offset).
- Freebie: `iota.cursors.select_all_matches` (today a pure-Lua
  `string.find` scan) adopts `buffer:find_all`, gaining regex/case/word
  for the kakoune-style flow at no extra cost.

## 5. Match overlays — the first view-scoped overlay store

There is no overlay mechanism today — selections themselves never reach
the wire (`CursorMarker` is a point). Search highlighting is the feature
that forces the design, and it lands as a small *generic* store so
selections and future decorations can reuse it (S-4).

**Store (iota-core).** `View` gains
`overlays: HashMap<String, Overlay>` where
`Overlay { version: u64, spans: Vec<(ByteRange, u32)> }` — namespace →
version-stamped absolute byte ranges with **opaque** style ids. Core knows
nothing about style names or themes; `u32` ids are minted elsewhere,
mirroring how `LineSpan.style` already works. View-scoped placement is
deliberate: two views of one buffer hold independent searches (the D5
concern), while two clients sharing one view see the same highlights
(decision 4's tmux-mirror semantics) — both fall out of the ownership
model with no extra code.

**Style resolution (iota-lua).** `search.match` and `search.current`
become theme groups in `iota.syntax.theme` alongside `heading`/`link`
etc. Capture-name resolution (`capture_groups`/`group_for`) is
query-vocabulary-specific, so overlays get a parallel one-group resolver:
`highlight::style_for_group(lua, name)` looks the group up in the theme,
interns the `StyleDef` through the *same* `StyleRegistry`, and rides the
same `StyleTableUpdate` push (HL-4) — ids flow to clients before first
use, zero protocol change.

**Lua API.**

```lua
view:set_overlay("search", { {from, to, group = "search.match"}, ... })
view:clear_overlay("search")
```

Set-time: iota-lua resolves each `group` to a style id, stamps the current
buffer version, stores on the view. Spans are validated (in-bounds,
char-boundary) at set time.

**Paint pass (iota-server/render.rs).** After `highlight::line_spans`
returns syntax+injection spans and before `styled_spans` bakes them, a new
pass intersects each requested line with the view's overlay spans and
paints them via the existing `paint()` splitter — the third client of the
HL-6 later-paint-wins rule (root → injection layers → overlays). Overlay
order within a namespace is preserved, so `search.current` is painted
after `search.match` entries and wins on its range.

**Version gating.** If `overlay.version != buffer.version()` at paint
time, the namespace is skipped entirely — stale byte ranges may split
UTF-8 or overrun lines, and a frame with missing highlights is honest
(the same "unstyled until installed" contract background parsing leans
on). The search session re-establishes overlays when it next runs; an
overlay orphaned by an edit from another client simply vanishes until
then.

**Repaint.** Overlay changes from the acting segment are covered by the
ordinary render-after-dispatch. Installs from the background path (§7)
need the `render_buffer_windows`-style force-render, same as AL1-7 —
overlay changes bump no buffer version, so the version-gated observer
broadcast alone would never repaint.

## 6. The search session and the `search` state

Incremental search is a keymap state, not an `iota.prompt` (S-5) — the
same reasoning that shaped the `:` command line (§9.7 there), but
stronger: isearch must move the cursor, repaint overlays, and update the
match count *between* keystrokes, which a blocking client round-trip
cannot express. `runtime/core/search.lua` defines:

**Session** (per-view, keyed by `view:id()`, command-line precedent):

```lua
{ pattern = "", opts = {...},          -- regex/case/word toggles
  direction = "forward",
  matches = nil, current = nil,        -- version-stamped set + index
  origin = <cursor snapshot>,          -- for cancel-restore
  resting = <state name>,              -- state to restore on exit
  live = true }                        -- jump-as-you-type (package policy)
```

**State** — modeled byte-for-byte on `command-line`
(`runtime/core/commandline.lua`): `fallback` and `commit` both append to
the pattern (typed keys and pasted text alike), `<bs>` drops one scalar
(cancels on empty), `<cr>` accepts, `<esc>` cancels, `<up>`/`<down>` walk
history. No count/register rules — every key is pattern text; counts
belong to the *enclosing* state's `search_next` binding, exactly like the
`f`/`;`/`,` repeat precedent (§9.6).

**Per-keystroke flow.** Update pattern → resolve smart-case → run the
tiered search (§7) → `set_overlay` (all matches `search.match`, current
`search.current`) → if `live`, move the primary cursor to the current
match (an ordinary cursor move, so the G1-1 follow-caret clamp scrolls to
reveal it for free — no new scroll mechanism) → echo
`prefix .. pattern .. "  " .. current .. "/" .. total`. Invalid regex
mid-typing: echo the error, clear the overlay, keep the session — typing
continues.

**Accept** (`<cr>`): restore the resting state, push the pattern to
history, retain the session for repeat commands. Whether the overlay
persists after accept is `iota.search.config.keep_highlight` (default
false; vim sets true and binds a clear command — its `:noh` analog).
**Cancel** (`<esc>`): restore resting state *and* origin cursors, clear
overlay and status — vim's `/`-cancel semantics, and the right neutral
default since accept-at-match is the live-jump's job.

**Repeat outside the state.** `search_next` / `search_prev` are ordinary
commands over the last session (falling back to history head): compute
the next match from the primary cursor in the stored direction, wrap at
the ends with a "wrapped" message, honor counts. They re-run the search
when the stored set's version is stale — matches are cheap; correctness
is free.

**Toggles.** `search_toggle_regex` / `_case` / `_word` flip the session
opts and re-run; they are commands so packages choose the chords (nothing
neutral to claim in core beyond the names).

**Multi-cursor.** The search state moves the **primary** cursor only;
other cursors are untouched (the MC doc's "primary drives, set survives"
shape). `search_select_all` bridges worlds: current match set →
`view:set_selections`, one cursor per match — the kakoune flow, now
regex-capable.

## 7. Scope tiering: interactive vs background

`SEARCH_SYNC_MAX` — a byte threshold set by SR-1's `measure_search`
harness (placeholder 512 KiB; regex scans run 1–2 orders faster than
parses, so this should sit well above `SYNC_PARSE_MAX`'s 64 KiB, but the
harness decides, not intuition).

*Measured (SR-1, 2026-07-13, release build, p50).* Copy + scan on a
sparse-match corpus (one hit line in 40): 64 KiB ≈ 3+3 µs; 256 KiB ≈
8+11 µs; 1 MiB ≈ 38+47 µs; 4 MiB ≈ 156+188 µs (worst of three pattern
shapes — the literal prefilter makes scan cost nearly copy-bound when
matches are sparse). The term that actually dominates is **per-match
enumeration** (~70–80 ns/match): a dense-match corpus (hit per line)
measured ~700 µs at 1 MiB from match count alone, and `MATCH_CAP`
bounds exactly that term at ~0.7–0.8 ms. Conclusion: the 512 KiB
placeholder stands — worst-case sync search (dense matches, cap
reached) stays ≈ 0.4 ms there, inside the ~1 ms frame budget beside
existing render work, while both contingencies stay unbuilt.

**At or under threshold** (the overwhelmingly common case): the whole
buffer is searched synchronously on every search-state keystroke. Budget
math: a ≤512 KiB slice-copy plus a literal scan is comfortably inside the
§6.5 keystroke budget next to the measured 31 µs of span queries; the
harness pins the real numbers.

**Over threshold** (S-2): the keystroke handler searches only the
viewport ± a fixed margin synchronously — the overlay stays instant — and
kicks a background whole-buffer scan for the count and cross-viewport
navigation. The count echoes as `n+?` until results land. The background
scan is `search_jobs.rs`, a structural sibling of `syntax_jobs.rs`:

- snapshot via `Buffer::snapshot_store()` (O(1) rope clone), stamped with
  buffer version and a **generation**;
- spawned on the existing `Scheduler`; the job materializes from its own
  snapshot on the worker, scans, sends `ScanDone { buffer, generation,
  version, ranges, clipped }` on its own crossbeam channel, rings the
  shared doorbell (a third `set_waker` beside dispatcher/syntax_jobs);
- drained in `drain_background` beside `install_ready`: a result installs
  into the session only if its generation is current *and* its version
  matches the live buffer; otherwise it is discarded and — if the session
  is still active — respawned from a fresh snapshot. **No catch-up replay
  for match sets** (unlike parse trees): replaying edits onto a range
  list is exactly the per-position remap S-3 rejects; respawn is correct
  and cheap.
- install updates overlay + echo and force-renders the view's windows.

**Supersession is the cancellation story** (S-12): every keystroke bumps
the generation, so a superseded scan's result is dropped at install; the
job's `CancellationToken` is checked between matches during enumeration
so a superseded scan also stops burning the worker (unlike the parse job,
which cannot check mid-parse and relies on discard alone). Worst-case
cancel latency — a matchless scan over a huge buffer between token
checks — is accepted and documented; windowed scanning is the named
contingency. Global `C-g` wiring remains the standing AL-1 gap and is
*not* solved here; when it lands it must clear `command_owners` (the
async-loop doc's standing note) — search adds no new obligation to it.

## 8. Replace

### 8.1 `replace_all` (S-6)

Enumerate matches (same engine), build one `Vec<EditOp>` — a delete +
insert pair per match with capture expansion resolved against the
pristine text — and apply through one `Editor::transact`: one version
bump, one mark remap, one undo node, cursors remap through their marks
and stay logically in place. Adjacent matches are safe under the overlap
rule (§3); a debug assertion plus test pins that replace batches never
hit the overlap-drop path. Buffers over `SEARCH_SYNC_MAX` gather in the
background first and apply in a version-guarded synchronous segment — the
canonical *gather async, apply sync* shape; a version race re-gathers.
Match sets clipped by `MATCH_CAP` refuse replace-all with a message
(§3). MC-6's oversized-batch prompt applies as-is, with edit count as the
metric (one match = one op pair).

The over-threshold machinery (SR-7) is the file-IO staging shape with a
search-scan job inside it:

- **Stage (sync).** `buffer:stage_replace(spec, replacement)` compiles
  the query on the main thread (a typo'd pattern reports `nil, err`
  before anything parks, the SR-5 rule), snapshots the store + version,
  and stages `{query, snapshot, replacement, buffer, version}` in a
  token-keyed map (`iota-lua/replace_jobs.rs`, `io_effects.rs`'s shape).
  Range-scoped specs stay on the sync path — `stage_replace` raises on
  `in_range`, and the Lua tier routes them to `buffer:replace_all` (a
  scoped replace is the interactive flow's shape, already bounded).
- **Gather (background).** The command yields a `replace_gather` effect;
  the dispatcher arm moves the staged payload into a scheduler job that
  materializes the snapshot and runs `replace_ops` with a between-match
  cancellation probe (S-12). The result — the op batch + count, or the
  `MATCH_CAP` refusal — is stashed back under the token and the command
  resumes job-side (no server relay, the SR-6 precedent).
- **Apply (sync, version-guarded).** `buffer:commit_replace(token)`
  consumes the stash on the resumed segment: live version ≠ gather
  version returns `nil, {code = "stale"}` and the Lua shim re-gathers
  from a fresh snapshot; a match applies the pre-built batch through one
  `Buffer::apply` — one version bump, one undo node, marks remap — and
  blesses the stale guard (the apply's own version check is strictly
  stronger than the guard's). The re-gather loop is **bounded**: each
  retry requires a real intervening edit, so a handful in a row means
  sustained concurrent editing — give up with an honest message rather
  than livelock.

The tier decision lives in `iota.search.replace_all(buffer, spec,
replacement)` — the `replace` command's engine — which reads
`iota.search.__sync_max` exactly like the session does: absent machinery
or an at-or-under-threshold buffer is the synchronous whole-buffer path,
unchanged.

### 8.2 The `replace` command

`replace <pattern> <replacement>` registered in core, dispatchable from
the command line. The command line tokenizes on whitespace — patterns
containing spaces need the interactive flow or Lua; documented, not
fought (the vim package's future `:s/…/…/` parser is the real fix for
vim users and is explicitly out of Phase 7).

### 8.3 Interactive replace (query-replace) (S-7)

`replace_interactive` enters a `replace-pending` keymap state after a
search session (or with explicit arguments): the current candidate is
highlighted via `search.current`, and the state's keymap is `y` (replace,
advance), `n` (skip), `!` (replace all remaining), `q`/`<esc>` (stop).
Each accepted replacement is **its own transact → own undo node** — v1
semantics; emacs-style "undo the whole session as one" is a logged
alternative, deferrable because the undo *tree* keeps every granularity
reachable. After each replacement the next candidate is **re-found from
the cursor** rather than remapping the stored set — offsets shift after
every edit, and re-finding is correct by construction at negligible cost.

## 9. Project-wide search

The from-scratch half: no directory walking, no process spawning exists
anywhere in the workspace.

**Dependency:** `ignore` (ripgrep's walker — gitignore-aware, proven).
No `grep-searcher`; the engine of §3 searches file contents directly.
Binary files are skipped on a NUL-sniff of the first 8 KiB.

**Job shape.** One scheduler job per query: walk the workspace root
serially, read each file (`fs_err`), scan, and push
`Batch { generation, entries: Vec<{path, line, col, line_text, ranges}> }`
every N entries or M ms; check the cancellation token per file. Results
carry `(path, line, col, line_text)` — display-ready and deliberately
*not* live positions; a jump re-resolves at jump time and tolerates drift
(classic grep-buffer semantics). Open buffers with unsaved changes are
searched from their store snapshot instead of disk (the walker consults
the buffer registry by path), so results reflect what the user sees.

**Streaming into Lua (S-10).** The consuming command *is* the stream: it
yields a `search_wait` effect per batch and re-parks — the demotion
machinery's single-shot resume, used in a loop:

```lua
local h = workspace:search_async(spec)      -- spawns the job, returns handle
while true do
  local batch, done = h:next_batch()        -- yields; resumes on doorbell
  results.append(buf, batch)                -- ordinary buffer edits
  if done then break end
end
```

`next_batch()` returns immediately when the accumulator is non-empty and
otherwise yields `{__effect = "search_wait", handle}` — a new
`spawn_effect` arm whose resumption is fed from the `search_jobs` drain,
the same way prompt/clipboard resolutions flow today. Effects attribute
to the owning connection per AL1-4/5; cancellation is "don't resume" plus
the job token, and a `clear`-style sweep drops orphaned accumulators
(mirroring `io_effects::clear`'s asymmetry). The handle is a version-less
userdata (results are snapshots by design, so there is nothing to go
stale — `E_STALE` doesn't apply).

**Results UX.** A `*search*` scratch buffer in a `search-results` mode
(the E-slice mode framework): one `path:line:col: text` line per entry,
`<cr>` jumps — parse the line, `iota.io.edit` (the AL-2 async open), move
cursor, follow-caret reveals. Neutral grep-buffer shape; packages restyle
via the mode's keymap. Project-wide **replace** is explicitly not in
Phase 7 (§15).

## 10. History

`runtime/core/history.lua`: `iota.history.ring(name, cap)` → per-server
in-memory ring with `push` (dedup-adjacent) / `prev` / `next`. The search
state binds `<up>`/`<down>` to the `"search"` ring. The command line —
whose v1 gap list has carried "history" since G2 — adopts the `"command"`
ring in the same slice; one primitive, two consumers, which is the reason
it is a module and not a session field (S-8). Persistence across restarts
is deferred with session persistence (Phase 11).

## 11. Keybindings — the paradigm map

| Layer | Bindings |
|-------|----------|
| `runtime/core` | Commands + the `search`/`replace-pending` state keymaps (`<cr>`/`<esc>`/`<bs>`/`<up>`/`<down>`; `y/n/!/q`). No global keys — mechanism only. |
| `runtime/cua` | `C-f` → search (fills the G2-7 "no find (Phase 7)" gap; the plan reserved `C-f` for exactly this), `F3`/`S-F3` → next/prev, `C-r` → `replace_interactive`. |
| `runtime/vim` | `/` and `?` → search forward/back (live), `n`/`N` → next/prev (count-aware), `*`/`#` → word-under-cursor search (whole-word literal). `:s` deferred to the vim package's parser. `C-f` stays page-down. |
| `runtime/emacs` | Does not exist yet; when it does, `C-s`/`C-r` isearch lives in its own package (base/cua claim `C-s` for save — a package-local remap, precedented by cua's state-scoped chords). |

Neutrality test (§13.1): each paradigm above is expressible without
touching Rust and without fighting `runtime/base` — base binds nothing
search-related.

## 12. Degenerate cases

- **Empty pattern**: session idles — overlay cleared, no cursor motion,
  count blank.
- **Zero-width matches** (`a*` on `bbb`): counted and navigable; overlay
  paints nothing for empty ranges (nothing to paint); replace inserts and
  advances per `find_iter` semantics — no infinite loop, no overlap drops.
- **Invalid regex mid-typing**: error echoed in the prompt, overlay
  cleared, session and typed pattern kept.
- **`MATCH_CAP` exceeded**: count shows `10000+`, navigation works within
  the enumerated prefix, replace-all refuses (§3).
- **Edit lands while the search state is open** (another client, resumed
  command): overlay vanishes via the version gate; the next keystroke in
  the state re-runs and re-paints. No hook subscription in v1 — honest
  blank beats stale paint.
- **Two views, one buffer**: independent sessions, independent overlays
  (view-scoped store). Two clients, one view: shared highlights, by
  design.
- **Multiple cursors**: primary moves, set survives; `search_select_all`
  replaces the set deliberately (§6).
- **Wrap-around**: `search_next` past the last match wraps with a
  "wrapped" message (vim and emacs both do; neutral).
- **Background scan lands after buffer edit**: version mismatch at
  install → discard, respawn if the session is live (§7).
- **Cancel after live-jump scrolled the view**: origin restore moves the
  cursor back; the follow-caret clamp scrolls back with it.
- **Lossy-loaded buffers**: nothing special — text is valid UTF-8
  (U+FFFD), search sees what the user sees.

## 13. Decisions

| # | Decision | Choice | Rationale |
|---|----------|--------|-----------|
| S-1 | Regex execution over the rope | `regex` crate over a materialized `TextStore::slice` copy; contingencies: version-keyed text cache, `regex-cursor` | Copy is bounded by the same threshold that bounds scan time; background copies are free (worker-side, from a snapshot); measured in SR-1, not assumed |
| S-2 | Execution tiering | Sync whole-buffer ≤ `SEARCH_SYNC_MAX` (measured); above: sync viewport±margin + generation-stamped background scan | DESIGN §14's split, with the threshold placed by harness; keeps the common case simple |
| S-3 | Match-set lifetime | Version-stamped raw byte ranges; re-run on staleness; never bulk marks | Mark remap is O(marks × changes); re-search is µs; the parse precedent (generation discard) over per-position bookkeeping |
| S-4 | Match highlighting | Generic view-scoped overlay store (namespace → version-stamped ranges + opaque style ids), painted server-side pre-bake via the HL-6 merge; version-mismatch skips paint | First overlay mechanism in the editor; view-scoped resolves D5; zero protocol change; selections can adopt it later |
| S-5 | Search prompt | A keymap state (command-line's shape), never `iota.prompt` | Needs per-keystroke server-side reactions; same reasoning as §9.7, stronger |
| S-6 | replace_all | One `Vec<EditOp>` through one transact; empty matches advance; adjacent legal; capped sets refuse | Invariant 3; overlap-drop unreachable by construction; no silent partial replace |
| S-7 | Interactive replace | Lua state machine; one undo node per accepted replacement; re-find after each apply | Simple, correct under shifting offsets; undo tree keeps coarser grouping reachable; emacs-parity grouping logged as deferred |
| S-8 | History | Generic `iota.history` ring, in-memory; search and command line share it | First consumer builds the primitive both need; persistence belongs to Phase 11 sessions |
| S-9 | Query builder | Lua sugar producing a plain spec table; the spec is the boundary contract | Builders are ergonomics, not architecture; extensions may pass raw tables |
| S-10 | Project search streaming | Background walker job + re-parking `search_wait` yield loop; display-ready `(path, line, col, text)` entries; results buffer in Lua | Single-shot resume machinery used as designed; grep-buffer staleness semantics; no per-result boundary crossings |
| S-11 | Smart-case | Lua policy over a Rust `case_insensitive` flag | Mechanism/policy split; packages differ on smart-case defaults |
| S-12 | Scan cancellation | Generation supersession + token checks between matches/files; global C-g wiring stays deferred (AL-1 gap) | Typing is the real cancel signal; search must not smuggle in the C-g design |

## 14. Slice plan

| Slice | Contents | Done when |
|-------|----------|-----------|
| SR-1 — engine | `regex` dep; `iota-core/search.rs` (spec, compile, execute, empty/adjacent rules, `MATCH_CAP`); `buffer:find_all`/`find`/`replace_all` (+ capture expansion); `iota.query()` builder; `select_all_matches` adoption; `measure_search` harness sizing `SEARCH_SYNC_MAX` | Headless search/replace works from Lua tests; harness numbers recorded in this doc |
| SR-2 — overlays | `View` overlay store; `style_for_group` resolution through `StyleRegistry`; render.rs paint pass; `view:set_overlay`/`clear_overlay`; version gating | Overlay spans paint through the debug client; two-view isolation test; stale-version skip test |
| SR-3 — incremental search | `search` state + session; tiered-sync under threshold only (above-threshold buffers viewport-only with `n+?` count until SR-5); live overlay + count echo; accept/cancel/restore; `search_next/prev`, toggles, `search_select_all`; `iota.history` (search + command line); cua `C-f`/`F3`, vim `/ ? n N * #` | Live smoke: type-to-search, jump, cancel-restore in the debug client |
| SR-4 — replace UX | `replace` command; `replace_interactive` (`replace-pending` state, y/n/!/q); MC-6 threshold interplay; clipped-set refusal | Smoke: interactive replace session end-to-end; undo granularity tests |
| SR-5 — background scope | `search_jobs.rs` (snapshot, generation, doorbell, drain, install, force-render); tiering wired into the session; supersession + token checks; re-measure | Over-threshold buffer searches without blocking; count arrives async; typing supersedes |
| SR-6 — project search | `ignore` dep; walker job with open-buffer snapshot overlay; `search_wait` effect + `workspace:search_async` handle; `*search*` results buffer + mode + jump | Smoke: project search streams into the results buffer; jump opens and lands; cancel stops the walk |
| SR-7 — async replace-all (Phase 7 coda) | `replace_jobs.rs` staging; `stage_replace`/`commit_replace`; `replace_gather` effect; `iota.search.replace_all` tier + re-gather loop; `replace` command rewired | Over-threshold replace-all gathers without blocking and applies as one undo node; a version race re-gathers; smoke on a >512 KiB buffer |

SR-1 → SR-2 → SR-3 produce the visible alpha feature (search working
end-to-end for every realistically-sized buffer); SR-4..6 complete the
phase. Each slice ships the standard gauntlet (workspace tests, clippy,
fmt, live smoke) and reconciles this doc + the project plan.

## 15. Explicitly deferred

- **Project-wide replace** — search-only in Phase 7 (plan scope).
- **`in_syntax_node` filtering** — spec field reserved; a post-filter
  intersecting match ranges with named-node ranges once wanted.
- **`:s/…/…/` syntax** — vim package's own parser, Phase 10.
- **Emacs isearch bindings** — with the emacs package, Phase 10.
- **Search history persistence** — Phase 11 sessions.
- **`regex-cursor` / materialized-text cache / windowed scanning** —
  named contingencies, built only on harness evidence.
- **Overlay adoption for selection painting** — the store supports it;
  the selection-rendering design (its own wire question) does not belong
  to Phase 7.
- **Emacs-style one-undo-node interactive replace** — S-7 alternative.
- **Incremental hook-driven re-search on external edits** while the
  search state is open — v1 blanks and re-runs on next keystroke (§12).

## 16. As-built notes

**SR-1 (2026-07-13).** As designed, with three findings:

- The regex crate's empty-match handling is *stronger* than §3 claimed: an
  empty match at a preceding match's end is suppressed entirely (`a*` on
  `"ba"` yields `0..0, 1..2` — no trailing `2..2`), so empty and non-empty
  matches are never even adjacent. The overlap-drop rule stays unreachable
  by construction; pinned by `replace_batches_never_hit_the_overlap_drop_rule`.
- `in_syntax_node` **raises** (`not implemented`) rather than being
  silently accepted — a reserved field that changed results by being
  ignored would be worse than a loud error. §2.1's "accepted, validated,
  not yet honored" applies to `in_range` only, which is fully implemented.
- `iota.cursors.select_all_matches` gained the spec flags
  (`{ regex, case_insensitive, whole_word }`) and now skips zero-width
  matches when building selections.
- Engine surface: `iota-core/search.rs` (`SearchSpec`/`SearchQuery`/
  `Matches`, `MATCH_CAP`), `Buffer::{find_all, find, replace_all}`;
  Lua `buffer:find_all/find/replace_all` (`nil, {code, message}` with
  `bad_pattern`/`too_many_matches` codes), `iota.query()` in
  `runtime/core/search.lua`. Harness numbers: §7.

**SR-3 (2026-07-13).** As designed, with refinements found in the build:

- **`select` joined `live` as a session option** (vim passes
  `select = false` for a bare caret at the match start; the neutral
  default keeps the match selected, which is what cua's
  selection-replacing insert state and the kakoune flow both want).
- **No-match (and empty-pattern) states restore the origin** during a
  live session rather than stranding the cursor on a stale jump — vim
  incsearch's rule; the search re-anchors at `session.anchor` (where the
  search began), never at the last jump.
- Wrap counting lives in `nth_from` (index arithmetic over the match
  set); repeats **re-run the search every time** per S-3 — no stored
  match set to go stale.
- The history draft rule: walking `<up>` stashes the typed pattern;
  stepping `<down>` past the newest entry restores it. The command line
  adopted the same ring + rule (its documented v1 history gap closed).
- vim policy: `keep_highlight = true` (hlsearch; `search-clear` is the
  `:noh` analog until Phase 10's ex parser), `smart_case = true`, and
  `*`/`#` word chars are ASCII `[%w_]` v1, like the word motions.
- cua's F3/S-F3 ride the existing `<f3>` key tokens; the debug client
  can't synthesize F-keys, so the live smoke covered them via vim's `n`.

**SR-4 (2026-07-13).** As designed, with one implementation trick worth
recording: an accepted candidate is applied as a **scoped `replace_all`
over exactly the candidate's range** — one apply, one undo node, capture
expansion included, no second replacement path. The next scan position
recovers the inserted length from the buffer-length delta (regex
expansion means the replacement's length isn't knowable up front) and
steps one boundary on zero-width insertions so the walk always advances.
The session runs cursor → end, no wrap (emacs's rule); each `y` is its
own command dispatch and therefore its own undo node (S-7, pinned by
`interactive_replace_accepts_are_separate_undo_nodes`). The MC-6
oversized-batch prompt remains unimplemented editor-wide; `replace`
inherits the MATCH_CAP refusal only (§8.1). Deferred: a cua `C-r`
binding (needs two-field prompting — the command line serves both
paradigms for now).

**SR-5 (2026-07-13).** As designed, with four refinements found in the
build:

- **The sync window is anchor-centered, not viewport-derived.** §7's
  "viewport ± a fixed margin" became a `SEARCH_SYNC_MAX`-sized window
  centered on the session anchor: the follow-caret clamp keeps the viewport
  near the anchor, and a 512 KiB window is orders of magnitude taller than
  a screen, so the viewport is covered without teaching Lua anything about
  window geometry. Edges snap outward to char boundaries via
  `prev_boundary`/`next_boundary`.
- **The threshold is published to Lua** as `iota.search.__sync_max` at
  `search_jobs::install` time (absent it, the session searches everything
  synchronously — headless embeddings and existing tests unchanged). The
  session needs the value *before* the sync search to pick whole-buffer vs
  window execution, so it is data the tier decision reads, not a Rust-side
  gate like `set_language`'s.
- **Echo attribution rides the session.** The session records `ctx.client`
  (the G3-2 layout precedent) at start; it travels through the pending
  entry and back out of `install_next`, so the server routes the async
  count echo through the ordinary `after_segment(owner)` path — the
  install is a first-class attributed segment, no new effect types. The
  overlay-epoch bump from the install's `set_overlay` is what makes the
  server's `render_buffer_windows` a real repaint (the SR-2 mechanism,
  reused as designed).
- **Compilation happens on the main thread** in `view:search_scan` — it is
  µs-scale and doubles as validation, so a typo'd pattern reports
  `nil, err` like `find_all` instead of dying silently on a worker; the
  worker gets the compiled query, and the pending entry keeps the spec for
  respawns.

Scope notes: SR-3 had shipped whole-buffer-sync for every size (its
"viewport-only interim" was never needed — buffers over the threshold
simply hadn't been exercised); the tiering itself therefore landed here.
`search-next`/`search-select-all`/`replace` remain whole-buffer-sync by
design — they are one-shot commands, not per-keystroke work, and a
millisecond-scale sync scan there is the `set_language` inline-attach
tolerance; §8.1's gather-async-apply-sync for over-threshold `replace_all`
belongs with SR-6's `search_wait` effect, which is the machinery it needs.
Live smoke: `/zebra` on a 600 KiB buffer echoes `0/0+?` without blocking,
then the install jumps across the window to the match (line 4700, painted)
with `1/1`; `<esc>` restores the origin.

**SR-2 (2026-07-13).** As designed, with the repaint mechanism made
concrete: `View` gained an **overlay epoch** (bumped on set/clear/stale
drop) and `RenderState` records the epoch each connection last painted —
an epoch mismatch forces a snapshot, which is what makes overlay changes
visible without buffer damage *and* catches view-sharing mirrors, each
comparing its own last-seen epoch. Stale overlays are dropped in
`render()` on the first render after the buffer moves (the drop itself
bumps the epoch, so previously highlighted lines repaint clean); the
merge pass (`merge_overlays`, iota-server/render.rs) additionally skips
any version-mismatched overlay since `snapshot()` is reachable directly.
Namespaces paint in name order for determinism; the two-pointer walk
keeps the pass O(lines + spans) per namespace. `highlight::paint` is now
`pub` — the third client of the HL-6 merge uses the same primitive, as
designed. Groups resolve via `iota.syntax.style_for_group` (theme lookup
by name); unknown groups degrade to unpainted, mirroring unmapped
captures. Live smoke: the debug client shows `cat` matches carrying
bg `#3e4452` through the full pipeline and clearing on
`clear_overlay`.

**SR-6 (2026-07-14).** As designed, with refinements found in the build:

- **Resumption is job-side, not a server drain step.** §9's "fed from the
  `search_jobs` drain" became a waiter closure: the `search_wait` effect arm
  registers a `FnOnce` wrapping the dispatcher's resume gate, and the walker
  fires it after the push that makes `take()` non-empty. Completed-job
  resumes already flow job-side (`sleep`, `io`); only wire-answered effects
  (prompt/clipboard) need the server. Zero server diff, works headless, and
  the doorbell rides the gate as everywhere else. A register that finds data
  (or a retired token) already waiting fires immediately, so the just-parked
  consumer can never hang. The walker's `JobId` is returned as the parked
  command's job, so command cancellation cancels the walk (S-12's "plus the
  job token"); `project_search::clear` is the post-C-g sweep, waiters
  dropped unfired (`io_effects::clear`'s asymmetry).
- **No batch timer.** §9's "every N entries or M ms" fell away: the walker
  pushes per file, and a waiter exists only while the consumer is parked —
  so pushes accumulate while a batch is being appended and batch size adapts
  to consumer latency by construction.
- **The machinery is its own module** (`iota-lua/project_search.rs`, with
  `workspace.rs` for the handle surface and `runtime/core/project.lua` for
  the UX) rather than growing `search_jobs.rs` — one concern per file.
- **`iota.workspace` exists now** (decision #9's plural API): `current()`
  returns a handle with `root()`/`set_root()`/`search_async()`. The server
  roots the implicit workspace at its working directory at startup; no root
  → `search_async` reports `no_root`.
- **Results land in a split.** The editor has no buffer-switch primitive, so
  `iota.window.split` gained an optional buffer argument (returning the new
  view) and a `focus_view` helper; the results view splits off the invoking
  window. The jump probes `focus_view(origin)` and loads into the origin
  window (the emacs-grep shape) or falls back to the results window when
  this client's tree no longer shows it — which also covers a second client
  pressing `<cr>` in a shared results buffer. After the load it re-runs the
  `edit` command's landing sequence (`sync`, cursor, `buffer-open` so
  language modes fire).
- **Entries carry 1-based `line` and 1-based *char* `col`** (the jump lands
  via `position_to_offset`, whose clamping tolerates drift by construction);
  `ranges` stay byte offsets within `text` for a future results paint.
  Paths are root-relative for display, always `/`-separated regardless of
  host OS (the entry path is Lua-visible surface — rendering and the jump's
  re-join must not vary by platform); the jump re-joins the workspace root.
- **Caps:** per-file `MATCH_CAP` plus a global `PROJECT_ENTRY_CAP` (100 000
  matching lines) bound the walk; either reports `clipped`, echoed as
  `(clipped)` — never a silent prefix.
- **Open-buffer overlay snapshots every file-backed buffer** (not just
  modified ones — a clean snapshot equals disk), keyed by canonicalized
  path. A never-saved buffer path that does not resolve on disk is missed by
  the walk entirely; tolerated and recorded here.
- **Scratch-buffer mode activation is manual** (`iota.mode.__active` +
  `iota.mode.enter`): `buffer-open` never fires for `iota.create_buffer`,
  so the detection diff cannot see the results buffer. The `search-results`
  mode's `<cr>`/`q` ride the mode-keymap slot between state map and base.
- **Cursor pinned to the first result** after the first append — found in
  smoke: the first insert lands *at* the origin-position cursor, whose right
  gravity would otherwise carry it (and the follow-caret viewport) to the
  end of every batch.
- `project-search <pattern>` re-joins its args on single spaces (§8.2's
  tokenization rule) and searches literal; extensions pass full specs
  through `workspace:search_async`. Smart-case follows `config.smart_case`
  (S-11).
- **Still open at SR-6, resolved by SR-7** (the Phase 7 coda): §8.1's
  gather-async/apply-sync for over-threshold `replace_all` — see the SR-7
  note below.

**SR-7 (2026-07-14, the Phase 7 coda).** As designed in §8.1's machinery
paragraphs (written for this slice), with the notes:

- **§8.1's transact was missing from *both* tiers** — found by this
  slice's undo test. SR-1 bound `replace_all` at buffer level without the
  `Editor::transact` the design names, and nothing on the buffer-level
  path breaks decision-16 coalescing (motion breaks live on the *view*
  path), so a replace silently joined a still-pending typing burst and
  one undo reverted both. `Editor::transact_buffer` is the fix: the
  view-less transact — hold-aware break-first/commit-after, no cursor
  snapshot to stamp (cursors follow by mark remap) — and both the sync
  binding and `commit_replace` now apply through it. The same gap
  remains for the raw `buffer:insert`/`buffer:delete` primitives
  (their edits still join whatever group is pending) — recorded here,
  deliberately untouched: whether raw single-op primitives *should*
  force boundaries is a real design question, not a bug fix.
- **Composition, not invention.** `replace_jobs.rs` is `io_effects.rs`'s
  staging map holding `search_jobs.rs`'s snapshot; the `replace_gather`
  effect arm is the `io` arm with `replace_ops` inside; resumption is
  job-side like every completed-job effect. Zero server diff — the
  staging installs inside `search_jobs::install_with_threshold` (so
  `__sync_max` present ⟺ staging present), and the resumed apply renders
  through the ordinary demoted-segment path (AL1-5 ownership, AL-2 wire
  splitting).
- **The version guard replaces the stale guard for the apply.**
  `commit_replace` compares the live version against the gather's
  snapshot version itself — strictly stronger than the `E_STALE` check
  (which compares against the *park-time* acknowledgment and would
  wrongly raise on the re-gather's apply). A pass proves the ops are
  valid for the buffer as it stands; the apply blesses, so the command's
  remaining segment can keep using positional APIs.
- **The re-gather loop is bounded at 3** — each retry requires a real
  intervening edit landing in the park window, so exhaustion means
  sustained concurrent editing; the command gives up with `nil,
  {code = "stale"}` and an honest message rather than livelocking
  against a typist. Unbounded was the naive reading of §8.1; bounded is
  the as-built decision.
- **Cancellation:** `replace_ops` gained the between-match probe
  (S-12's shape); a gather cancelled with its command drops its own
  staging entry job-side. A gather that outruns the cancel leaks its
  entry until `replace_jobs::clear` — the same post-C-g sweep obligation
  as `io_effects::clear`/`project_search::clear` (the AL-1 standing
  gap; search adds no new wiring to it, only a third sweep call).
- **Range-scoped specs never take the async path** — `stage_replace`
  raises on `in_range`, and `iota.search.replace_all` routes them to the
  sync primitive: the scoped shapes are the interactive flow's
  candidate-sized ranges, already bounded, and supporting them
  asynchronously would buy nothing.

## 17. Testing

- **Unit (iota-core)**: compile/execute matrix (literal/regex × case ×
  word), UTF-8 boundaries, empty/adjacent matches, `MATCH_CAP`, capture
  expansion, replace-batch construction never overlapping.
- **Lua integration**: find/replace through the API; session flow via
  `feed_key` sequences (enter state, type, toggle, accept/cancel);
  overlay set/validate/clear; stale-version behaviors; history ring.
- **Property**: replace-all then undo restores text and acting-view
  cursors (extends the existing undo property); find_all offsets always
  land on char boundaries for arbitrary text.
- **Measurement**: `measure_search` (`#[ignore]`'d, permanent — the
  `measure_highlight_phases` pattern): copy vs scan cost ladder across
  buffer sizes; sets `SEARCH_SYNC_MAX`; re-run in SR-5 (2026-07-13:
  numbers hold within noise — 256 KiB ≈ 17+23 µs, 1 MiB ≈ 58+71 µs,
  4 MiB ≈ 156+180 µs worst-pattern — the 512 KiB threshold stands).
- **Smoke**: scripted debug-client sessions per slice (§14 table).
- **Golden corpus**: untouched — no protocol change; the overlay rides
  existing `StyledSpan` output (verified by the corpus digest staying
  green).
