# TUI Client — Design (D-10 + Phase 5)

Status: drafted 2026-07-07 (D-10); extended 2026-07-08 with the Phase 5 slice
plan. The first *real* client: an interactive terminal editor over the
existing protocol, so iota is something you can actually sit in and use.
D-10 was pulled forward from Phase 5; this document now also governs Phase 5
proper — the G-slices below.

## Phase 5 slice plan (G-series)

Phase 5 turns the minimal TUI into a daily driver and ends at the protocol
freeze. Sliced so each lands with the usual gauntlet:

| Slice | Delivers |
|-------|----------|
| **G-1 (this doc's §below)** | Viewport & scrolling: server-side follow-caret, view height, page motions (vim `C-d`/`C-u`/`C-f`/`C-b`, base `PageUp`/`PageDown`), TUI `Resize` reporting (fixes the always-24-rows bug) + mouse-wheel `ViewportMoved`. Long files become editable. |
| **G-2** | The release default keymap (decision #33): a neutral, modeless CUA/nano/vscode-style base package — `C-s` save, `C-c`/`C-x`/`C-v` via the system clipboard (F-5), shift-arrow selections (C-3a), `C-o` open via prompt (F-5), `C-q` quit (F-4) — as the no-config default; vim demoted to `require("vim")`. |
| **G-3** | Splits & windows: Lua window-management policy, a real multi-window `Layout`, per-window renders + delta routing, TUI multi-window painting, focus navigation. Needs its own design section before code. |
| **G-4** | Input/render polish: bracketed paste → `TextInput`, wide-grapheme cursor columns, the TUI modal prompt (F-5 deferral), mouse click-to-caret, line numbers + `~` past-EOF markers, timed message clear. |
| **G-5** | Dogfooding fixes + the freeze checkpoint: keyrepeat latency vs the §6.5 budget (dispatch contingencies decision), arm the golden corpus, declare protocol 1.0-beta, decide the debug client's fate (likely kept as the scriptable protocol harness). |
| **W-1 (post-freeze)** | Window scripting tools (the AC-2 disposition of the G-3 gaps): ratio splits, a resize primitive, layout save/restore as plain Lua tables, `iota.buffers()`. Zero wire changes. |

## Slice W-1: window scripting tools

> Drafted 2026-07-29 for the alpha checkpoint. The AC-2 disposition of the
> G-3 gaps (2026-07-28): interactive resize and layout persistence stay a
> documented known issue for alpha, *"but users should have the tools to do
> this themselves."* W-1 is those tools. The polished experience —
> mouse-drag on separators, persisted sessions — remains user-composable
> policy, not engine work. Zero wire changes: ratios only change the
> fractions `UiEffect::Layout` already carries; the golden corpus must not
> move.

### Decisions

| # | Decision | Rationale |
|---|----------|-----------|
| W1-1 | **Weights live on internal nodes, parallel to `children`; the layout walk normalizes.** `internal = { dir, children, weights }`, each weight a positive number; a child's share of the parent's axis is `weights[i] / sum`. An absent `weights` array means all-1s. | A weight only means anything relative to its siblings, so it belongs to the parent's division, not the child — leaves stay `{ view }`, and save/restore serializes weights with the structure they describe. All-1s default keeps every existing tree valid and even splits the unconfigured behavior. |
| W1-2 | **Split halves the focused window's share; close gives space back proportionally.** Same-axis insert: the new sibling and the old focused child each take half the focused child's former weight — other siblings' absolute shares do not move (vim `:sp` semantics). Axis change: the nested split inherits the focused child's weight slot; its two children start 1/1. Root wrap: 1/1. Close drops the child's weight slot and the survivors renormalize; the single-child collapse keeps the parent's slot weight on the survivor. | Splitting *your* window should cost *you* space, not your neighbours — the least-surprise rule every editor follows. Proportional give-back on close is the simplest stable rule; vim's give-it-to-a-neighbour is policy someone can build on W1-3. |
| W1-3 | **The resize primitive: `iota.window.resize(ctx, dim, delta)`, clamped.** `dim` is `"width"` or `"height"`; the walk climbs from the focused leaf to the nearest ancestor whose axis divides that dimension (`"v"` divides width, `"h"` divides height) and shifts the focused subtree's share by `delta` — a signed fraction of that ancestor's extent — taken from (given to) the siblings proportionally. Every child keeps a floor share of 0.05; the shift clamps rather than raising. No dividing ancestor (sole window along that axis) → no-op returning `false`; `true` when the layout changed. Bad `dim`/`delta` raise (programmer error). | Dimension-relative matches how users think ("taller", "wider") and how vim's `C-w +`/`C-w >` behave — the nearest-dividing-ancestor walk is exactly vim's rule that growing a nested window grows its whole subtree slot. Proportional siblings keep the operation local and order-independent. The floor keeps every window renderable (a zero-cell rect draws nothing and traps focus). |
| W1-4 | **Save/restore are plain-table snapshots, resolved against open buffers; restore does no IO.** `iota.window.save(ctx)` returns a deep plain copy: internal `{ dir, weights, children }`, leaf `{ path = <string?>, focused = true? }` — no userdata, so the table survives serialization and editing. `iota.window.restore(ctx, layout)` rebuilds the tree: each leaf's `path` resolves against already-open buffers (W1-5 + `buffer:file_path()`); an unresolved or path-less leaf gets a **fresh empty scratch buffer with no path stamped**, and restore returns the array of unresolved paths so caller policy can load them. New views inherit `ctx.view:state()` (the G-3 as-built rule); focus lands on the first `focused = true` leaf, else the first leaf; one emit at the end; replaced views leave via the G3-4 visibility diff. Malformed tables raise. | Tables are the interface the ruling asked for: users can stash them in globals, write them to disk, or generate them — the editor does not pick a persistence format. Restore staying synchronous keeps it usable anywhere (no demotion mid-rebuild); loading is composable *around* it. Never stamping a path on an empty placeholder is the data-loss rule: a pathed empty buffer's first save would truncate the real file. |
| W1-5 | **Two small engine surfaces: `iota.buffers()` and `view:buffer()`.** `iota.buffers()` returns the open buffers as an array of handles, in editor order; `view:buffer()` returns the buffer a view shows. | The G3-2 `open_view` precedent: the smallest neutral mechanism that unblocks pure-Lua policy. Restore needs path→buffer resolution (and a user buffer-switcher needs the same enumeration); save needs leaf-view→path, and reading the view→buffer mapping live from Rust beats caching a pairing in Lua that would rot if views are ever re-pointed. Everything else in W-1 is `window.lua`. |
| W1-6 | **Commands and bindings: a neutral `resize-window`; vim grow/shrink chords; save/restore stay API-only.** `resize-window <width\|height> <delta>` parses its string args and messages on nonsense (user input, not programmer error). vim binds `C-w +`/`C-w -` (height ±0.05) and `C-w >`/`C-w <` (width ±0.05). Layout tables cannot ride command-line args, so `save`/`restore` ship as API only. cua/emacs stay unbound (the G3-7 rationale, unchanged). | Mechanism/policy split: the command exists so any paradigm's command line can drive resize; the vim chords are the classic spelling and double as proof the primitive suffices for user-built interactive resize. The remaining known issue shrinks to mouse-drag polish. |

### Tests

iota-lua (keymap harness, `last_layout`): resize shifts a two-window split
to 0.55/0.45 and returns `true`; resize with no dividing ancestor returns
`false` and emits nothing; the clamp floor holds under repeated shrinks;
split halves only the focused share in a three-window row (siblings'
fractions unchanged); a nested resize moves the correct ancestor slot
(width resize inside an `h`-split climbs to the `v` ancestor); close
renormalizes survivors; save returns a userdata-free table carrying `dir`
/ `weights` / `path` / `focused`; save→restore round-trips to identical
fractions; restore resolves a pathed buffer, gives an unknown path a fresh
scratch (returned in the unresolved list, no path stamped) and focuses the
flagged leaf. `iota.buffers()` enumerates created buffers with working
`file_path()`. iota-server: `:cmd split` + `:cmd resize-window height
0.1` yields a `LayoutUpdate` whose cell rects reflect the new shares;
golden corpus untouched at 33 pins. Live smoke (debug client): a config
command that saves the layout to a global, mutates the tree, restores,
and statuses the fraction match; TUI vim smoke: `:sp`, `C-w +` visibly
grows the top window.

### Not in this slice

- Mouse-drag separator resize (the shipped known issue: a TUI gesture that
  would drive W1-3).
- Cursor/scroll capture in saved layouts — views rebuild fresh.
- Layout persistence to disk: the table is the interface; serialization
  format is user policy.
- Counts on the vim resize chords (`3 C-w +`); Phase 10 vim-parser work.
- vim's give-space-to-neighbour close semantics (buildable over W1-3).

### As-built (2026-07-29)

Landed as designed the same day; one amendment folded into W1-5 — a second
engine surface, `view:buffer()`, because save needs leaf-view→path and
reading the view→buffer mapping live from Rust beats caching a pairing in
Lua that would rot if views are ever re-pointed. Everything else is
`window.lua`: weights materialize lazily (`weights_of`), resize writes
normalized shares back so repeated resizes never drift, restore collapses
degenerate single-child splits on the way in. 11 new tests (885 total):
the §Tests keymap-harness set, `iota.buffers()` enumeration, and the
server-level cell pin — 0.6/0.4 of a 24-row area → 14/10 rows through
unchanged G3-3 math (zero wire changes, corpus untouched at 33 pins).
Live smoke (debug client): `layout_demo` — split → resize → save → close
→ restore → re-save — statused "roundtrip ok: 0.60/0.40"; `resize-window`
along an undivided axis messaged the no-op. The vim `C-w +/-/</>`  chords
ship; mouse-drag separator resize remains the shipped known issue, now
one gesture handler away from the primitive.

## Slice G-5: dogfooding + the freeze checkpoint

Phase 5's closing slice. Three dogfooding fixes queued by the G-4 smoke —
vim sessions that start in the wrong state, `:e newfile` failing politely
instead of opening a new file, window status rows labelled `[view 3]` — and
then the checkpoint itself: measure the keystroke path against the §6.5
budget, arm the golden corpus so post-freeze wire changes cost a deliberate
act, stamp the protocol 1.0-beta, and settle the debug client's fate.

**Ordering is load-bearing:** the buffer-name fix (G5-3) is a protocol
change and must be the *last* one — the version bump regenerates the three
pins that carry version bytes, and the digest (G5-5) is computed over the
final pins. G5-1..G5-4 land first, then G5-5/G5-6 arm and stamp.

### Decisions

- **G5-1 (default view state is engine mechanism).** The core default
  (`View::DEFAULT_STATE = "insert"`) is right for base/cua and wrong for
  vim, and no hook fires early enough to fix the *first* view of a session
  (the G-3 split fix copies the splitting view's state, but the first view
  has nothing to copy from). Mechanism: `Editor` carries
  `default_view_state` (an opaque label, default `"insert"` — core stays
  state-uninterpreting), stamped onto every view `Editor::open_view`
  creates. Lua surface: `iota.state.set_default(name)` — the
  `runtime/core/keymap.lua` wrapper asserts the state is defined
  (programmer-error convention), then calls the Rust-registered raw
  binding. vim calls it once after defining its states; base/cua leave the
  default alone. Paradigm-neutral: any package may claim the default; the
  G-3 split-inheritance rule still overrides it (explicit `set_state`
  after open), so splits behave exactly as before. Not retroactive —
  config loads before the first connection, so no view exists to migrate.

- **G5-2 (`edit` on a missing path opens a new empty buffer).** vim/emacs
  semantics: `:e newfile.txt` binds an empty buffer to the path; the first
  save creates the file. In the `fn edit` helper (`iota-lua/view.rs`),
  `ErrorKind::NotFound` stops being an error: the buffer is replaced with
  empty content, the path is bound, and the status reads
  `"<path>" [new file]`. Every other I/O failure (permission denied,
  is-a-directory) still returns `(nil, "open failed: …")` and leaves the
  buffer alone. The `buffer-open` hook fires on the new-file path too, so
  language modes attach by extension before the file exists. Save needs
  nothing: the existing write path creates files. This makes the `C-o`
  prompt's most natural use — a new file — actually work.

- **G5-3 (buffer identity rides the render path: `ViewInfo`).** Window
  status labels need buffer names, and no protocol message carries one.
  New notification `ServerNotification::ViewInfo { view: ViewId, path:
  Option<String> }` — the buffer's full path (`None` for scratch); how to
  display it is client policy (the TUI paints the basename, a GUI could
  use the full path in a title bar). Emission is a per-connection diff on
  the established `RenderState` pattern: the render state remembers the
  last-sent path, and before any render message (delta or snapshot) for a
  (connection, view) whose current path differs — including the first
  render, when the state is fresh — a `ViewInfo` goes out first. One
  rule, every path covered by construction: Hello, split registration,
  attach, resync, and a mid-session `:e` (which changes the shared
  buffer's path and re-labels *both* windows of a split on the next
  render). No re-emission on ordinary edits. The TUI caches `path` on
  `ViewState`, and `window_status_label` becomes basename-or-`[scratch]`.
  Golden pin added. Pre-freeze wire change — the last one.

- **G5-4 (latency is measured at the client's sync point; the debug
  client is the harness).** `Client::tick()` blocks for the one render
  the server emits per input — so `send_key` → `tick` *is* the end-to-end
  keystroke measurement (dispatch + Lua command + edit + encode + render
  message), over the real protocol, minus terminal paint. No new
  instrumentation, no criterion dependency: the debug client gains
  `:bench <n> [key]` — n round trips, default key `x` (the self-insert
  hot path), or a chord token (`C-f` exercises the page-motion/snapshot
  path, the data the deferred `ViewDelta.scroll` optimization needs).
  Reports min/p50/p90/p99/max in microseconds. Run against the release
  binary. The checkpoint compares against §6.5: ≤1ms server-side per
  keystroke, ≤16ms end-to-end, keyrepeat at 30–50Hz needs sustained
  ≤20–33ms. The pre-authorized dispatch contingencies (compiled keychord
  tries, inlined hot commands, dual dispatch) are invoked only if the
  numbers bust the budget; the expectation is they stay deferred, with
  the numbers recorded here as the evidence. The `ViewDelta.scroll`
  reveal optimization gets the same treatment from the `C-f` numbers.

- **G5-5 (the corpus arms via a digest pinned beside the version).**
  Today an intentional pre-freeze pin edit and an accidental post-freeze
  wire break look identical to `cargo test`. Arming makes the second
  cost a deliberate act: `version.rs` gains `GOLDEN_CORPUS_DIGEST: u64`
  — FNV-1a 64 over every pinned hex literal in `golden.rs`, in file
  order — and a new golden test self-scans its own source
  (`include_str!`) for hex-only string literals (even length ≥ 16; test
  names and message strings all contain non-hex characters) and asserts
  the digest. Any pin edit now fails two tests, and fixing the digest
  means editing `version.rs` — the file whose header states the freeze
  policy and whose `PROTOCOL_VERSION` the change must justify. No CI
  machinery, works locally, no new dependency. Alongside: the one
  coverage gap closes — an iota-server test drives `Hello` with a
  mismatched major and asserts the `IncompatibleVersion` rejection
  end-to-end (only the error's wire format is pinned today).

- **G5-6 (protocol 1.0-beta).** `PROTOCOL_VERSION` becomes `(1, 0)`.
  Rule 5 says the protocol freezes after Phase 5, and G-5 is Phase 5's
  end: from here, additive changes bump minor, breaking changes bump
  major. The *beta* qualifier is the compatibility-window waiver: until
  the first public release, a breaking change needs a major bump and
  regenerated pins (the deliberate act G5-5 enforces) but no
  interoperability window — both clients are in-tree and update
  atomically. `docs/protocol.md` gains a Versioning & Freeze section
  recording all of this; DESIGN §6.4 gets the freeze date. The bump
  itself regenerates the three version-carrying pins (`hello_request`,
  `hello_response`, `incompatible_version_error_response`); the digest
  is computed after.

- **G5-7 (the debug client is kept: the protocol's REPL).** Rule 4
  called it throwaway; it has earned permanence instead. It is the
  scriptable protocol harness (line-oriented, stdin-drivable,
  deterministic via `tick`), the latency-bench host (G5-4), and the
  reference implementation for optional client handlers (F-5 prompts,
  the `:clip` clipboard). It stays exempt from polish and subject to
  Rules 1–3, permanently. CLAUDE.md's Rule 4 wording is amended to
  match.

### Cross-chunk contracts

1. `ServerNotification::ViewInfo(ViewInfo)` with `struct ViewInfo
   { view: ViewId, path: Option<String> }` — full path or `None`;
   emitted before the render message whenever the last-sent path
   differs; golden-pinned.
2. `iota.state.set_default(name)` asserts the state is defined, then
   stores the label on the `Editor`; `Editor::open_view` stamps it.
3. `view:edit(path)`: `NotFound` → empty buffer bound to `path`, status
   `"<path>" [new file]`; other errors unchanged.
4. `:bench <n> [key]` in the debug client; key defaults to `x`, accepts
   the server's chord-token syntax (`C-f`); stats printed as one line.
5. `GOLDEN_CORPUS_DIGEST: u64` (FNV-1a 64) lives in `version.rs`;
   `PROTOCOL_VERSION = (1, 0)` after G5-3 lands.

### Tests

iota-core: `open_view` stamps the editor's default state; the default is
settable and `"insert"` when unset. iota-lua: `iota.state.set_default`
raises on an undefined state; with the vim runtime loaded the first view
starts in `normal` (no initial `Esc`); the split-inheritance pin still
holds; `edit` to a nonexistent path yields an empty buffer with the path
bound and a `[new file]` status; `edit` to a directory still errors and
leaves the buffer alone. iota-protocol: `view_info_notification` golden
pin; the corpus-digest test; version-constant tests updated for `(1, 0)`.
iota-server: the first render after Hello carries `ViewInfo { path: None }`
(scratch); `:cmd edit <path>` emits `ViewInfo` with the path before the
render; a split's new view gets its own `ViewInfo`; an ordinary edit
re-emits nothing (the diff holds); a `Hello` with a mismatched major is
rejected with `IncompatibleVersion` end-to-end. iota-client: `ViewInfo`
updates `ViewState.path`. iota-tui: `window_status_label` renders
basename and `[scratch]`; the two-window `TestBackend` draw shows the
labels. iota-debug-client: `:bench` argument parsing and the stats
summary (pure function). Live smoke (pty, vim config): the session starts
in `normal` (`x` does not self-insert; `i` enters insert); `:sp` shows
`[scratch]` on both window status rows; `:e /tmp/<new path>` opens
`[new file]`, re-labels both windows with the basename, typed text +
`:w` creates the file on disk; separately, `:bench 2000` and
`:bench 500 C-f` numbers from the release debug client recorded in the
as-built against the §6.5 budget.

### As-built (2026-07-09)

Shipped as designed; the seven decisions held. The load-bearing ordering
held too: `ViewInfo` landed as the final wire change, the three
version-carrying pins regenerated once for `(1, 0)`, and the digest was
computed over the finished 33-pin corpus.

**The checkpoint numbers.** Release build, in-process transport, measured
at `send_key` → `tick` (the full pipeline minus terminal paint):

| Scenario | n | min | p50 | p90 | p99 | max |
|----------|---|-----|-----|-----|-----|-----|
| cua self-insert `x` | 2000 | 29µs | 39µs | 71µs | 160µs | 2.2ms |
| vim `l` (dispatch floor) | 2000 | 17µs | 28µs | 33µs | 57µs | 165µs |
| vim `C-f` (page = full snapshot, 30k-line file) | 500 | 57µs | 62µs | 68µs | 179µs | 217µs |

Median ~25× under the §6.5 1ms server-side budget; worst single
observation (2.2ms, 1 of 2000) still ~7× inside the 16ms end-to-end
budget — keyrepeat at 30–50Hz cannot stutter. **Decision: every dispatch
contingency stays unbuilt** (compiled keychord tries, inlined hot
commands, dual dispatch), and the `ViewDelta.scroll` reveal optimization
stays deferred — a `C-f` that re-encodes a full 24-row snapshot per press
costs 62µs at median. Both now have evidence instead of hope. The
unprofiled axis remains many-cursor editing; the contingencies stay
pre-authorized for whenever a real multi-cursor workload exists to
measure.

Mechanism notes, where the as-built differs from or sharpens the design:
`render_view` was already the sole function sending a
`ViewSnapshot`/`ViewDelta` to a connection, so the `ViewInfo` diff
landed exactly once (`RenderState` grew the last-sent path and dropped
`Copy`); an absent render-state entry and a changed path are one
comparison (`Option` equality), so fresh Hello / reattach / new split
window / mid-session `:e` all emit through the same line. The
new-file `edit` path flows through the same adoption code as a
successful read (path bound, `modified` false, `buffer-open` fired —
language modes attach by extension before the file exists). The version
bump itself surfaced one wart: with `minor = 0`,
`PROTOCOL_VERSION.minor.min(version.minor)` trips clippy's
`unnecessary_min_or_max`; the min *is* the P4-20 negotiation rule, not
dead code, so it carries a scoped allow.

One genuine cross-chunk interaction, caught mid-slice: making vim
sessions start in `normal` turned a server test's initial `Esc` (there
to *reach* normal) into a no-op — no `ModeChanged` ever fired and the
test's blocking receive hung forever. The test lost its redundant `Esc`.
Exactly the class of seam defect the orchestrated-integration pass
exists to catch; the G-4 `viewport_rows` bug was the same shape.

Corpus arming verified independently: the digest
(`0x7bf913b12cdcfb04`, FNV-1a 64, 33 pins, `\n`-separated, file order)
was recomputed outside the test harness and matched; the self-scan
carries a `count > 30` guard so a broken extraction trips loudly rather
than passing on an empty set. The end-to-end major-mismatch rejection
test closed the one negotiation-coverage gap.

22 new tests (712 total); boundary/clippy/fmt clean. Live smoke (40×100
pty, vim config, screen-reconstructed assertions): the session started
in `normal` (`ihello` produced `hello` + `-- INSERT --`, not a literal
`ihello`); `:sp` labelled both window status rows `[scratch]`; `:e` to a
nonexistent path answered `[new file]` and re-labelled *both* windows
with the basename on the next render (the shared buffer's path change
riding one diff); typed text + `:w` created the file on disk; `:q` `:q`
exited 0. Bench on the final binary: `protocol 1.0` banner, self-insert
p50 41µs.

### Deferred (G-5 gaps)

Many-cursor latency profiling (the remaining contingency trigger); a
modified-dirty marker in window labels (`ViewInfo` carries only the
path; the flag is a natural minor-version addition); `:bench` scenarios
beyond single keys (no scripted mixed workloads); the async server
loop / background-parse attribution refactor (standing, cross-cutting,
now the top of the post-freeze list).

## Slice G-4: input & render polish

The TUI grows the affordances that separate an editor from a demo: paste
that arrives as text instead of replayed keystrokes, a caret that lands on
the right cell in CJK/emoji text, the modal prompt that closes the F-5/G-2
`C-o` gap, a mouse that places the caret and focuses windows, line numbers
with `~` past-EOF markers, and messages that clear themselves.

### Decisions

- **G4-1 (bracketed paste is `TextInput`).** The TUI enables bracketed
  paste alongside mouse capture (undone on every exit path, including the
  panic hook), normalizes terminal newline conventions in the pasted text
  (`\r\n` and lone `\r` → `\n` — terminals commonly deliver CR), and sends
  the whole paste as **one** `TextInput` notification. Server-side nothing
  changes: `commit_text` already self-inserts a committed batch as a single
  coalesced edit (one undo node, decision 16), and the `command-line`
  state's `commit` intercept already routes pasted text into the prompt
  line instead of the document — pasting a path into `:e ` works by
  construction.

- **G4-2 (display columns are client math; the wire stays scalar).**
  `CursorMarker.column` is a char-scalar count — the documented
  render-coordinate approximation of grapheme columns. What G-4 fixes is
  the TUI *equating* that count with a screen cell. A new `width` module
  (over `unicode-width`) converts a cached line's char-column prefix to a
  display width for caret placement — combining marks 0 cells, CJK/emoji
  2 — and back (`char_column_at(text, display_x)`) for click mapping.
  Both conversions are client-side because display width is terminal
  knowledge; the protocol contract is untouched. (True grapheme columns
  end-to-end remain a noted core approximation, out of this slice's
  scope.)

- **G4-3 (line numbers and `~` markers).** Each window's text area gains a
  gutter: 1-based absolute line numbers, right-aligned, one trailing pad
  column, `gutter_width = max(4, digits(last present line) + 1)` (vim's
  `numberwidth=4` look). Rows past EOF paint `~` at the window's left edge
  with no number (vim semantics). "Past EOF" is *absence from the sparse
  line cache*: the server's snapshot sends a `LineUpdate` for every
  existing line in the viewport — including empty ones — so within the
  rendered viewport, an absent row can only be beyond the buffer's end.
  The gutter is client chrome (like the status rows), always on in v1, in
  a fixed dim style; a toggle awaits settings-on-the-wire. Cursor math and
  click mapping both offset by the same `gutter_width` function. A window
  too narrow for the gutter plus one text cell drops the gutter entirely.

- **G4-4 (click-to-caret routes through the command seam as a neutral
  command).** `MouseEvent` gains a `view: ViewId` field (protocol change,
  pre-freeze; the golden mouse pin is regenerated), and its `row`/`col`
  contract is sharpened: row relative to the named window's text-area top,
  col a char-scalar column (render-coordinate units). The TUI resolves the
  clicked window from its cached layout, translates cells → (view, row,
  col) using the gutter and `width` inverses over the cached line text,
  and sends a left-press `Mouse` only (release/drag/middle/right stay
  client-dropped in v1). The server's `Mouse` arm resolves the wire view
  to its core view and feeds the neutral command **`mouse-click`** with
  `args = {row, col}` through the ordinary `feed_command` seam — fresh
  coroutine, undo boundary, effect drain, and one paired after-input
  render all inherited, and the whole path is debug-client scriptable
  (`:cmd mouse-click 3 7`). The Lua handler (in `window.lua`, since focus
  policy lives there) does two things: **focus follows click** — find the
  leaf whose view id matches `ctx.view`, re-point `t.focus`, and emit the
  layout only when focus actually changed (a click in the focused window
  emits nothing) — then **place the caret**:
  `line = ctx.view:viewport().top_line + row` (the server's authoritative
  scroll, not the client cache), byte offset via G4-5, and a collapsed
  `set_selections` (which already breaks undo coalescing on motion and
  normalizes). A clicked view absent from the tree (e.g. a mirror) skips
  the focus step but still moves the caret. Click = collapse to a single
  caret; ctrl-click-adds-a-cursor and drag selections are deferred.

- **G4-5 (`buffer:position_to_offset(line, col)` — the clamping
  conversion).** The existing `line_col_to_byte` takes a *byte* column and
  raises on out-of-bounds — right for programmer errors, wrong for a
  click, which is a gesture at wherever the user aimed. New core
  mechanism: `Buffer::position_to_offset(line, col)` takes a char-scalar
  column, clamps `line` to the last buffer line and `col` to the line's
  content length, and returns a valid byte offset (never fails, always a
  char boundary). Exposed on `BufferHandle`; the click handler is its
  first consumer, vim's `G`-style clamping motions a likely second.

- **G4-6 (hover wheel routing is pure client policy).** The wheel scrolls
  the window *under the pointer*, not the focused one: crossterm wheel
  events carry cell coordinates, the TUI finds the containing layout
  window (`window_at`), and sends `ViewportMoved` for that window's view
  using its own cached `top_line`. Focus does not change (hover ≠ click).
  Outside any window — or before a layout exists — the focused view stays
  the target, as today. No protocol or server change: G1-4's peek
  semantics and the caret-moved clamp gate already do the rest per view.

- **G4-7 (the modal prompt is client chrome drawn behind ratatui's
  back).** The F-5 `Prompt` request finally gets a real UI. The TUI
  registers `on_prompt`; the handler runs a small modal loop that draws
  the question + input line over the terminal's last row (the global
  status row) with direct crossterm commands — the same
  bypass-the-frame-buffer pattern as the OSC 52 write — and blocks on
  `event::read()` until Enter (accept) or `Esc`/`C-g` (cancel → `None`).
  Editing v1: chars append, `Backspace` deletes, `C-u` clears, `Paste`
  inserts with newlines stripped, the `default` prefills the line. The
  pure line-editing state machine (`PromptLine`) is its own unit-tested
  type; the drawing wrapper stays thin. Blocking the UI loop is the point
  (it *is* modal); server pushes simply queue in the transport meanwhile.
  On completion the shared overlay-dirty flag forces a full repaint, so
  the borrowed status row is repainted by the next frame. Server-side the
  demoted command resumes via the existing `Dispatcher::resolve` path —
  no changes.

- **G4-8 (timed message clear is client policy).** A message is transient
  chrome; five seconds after the TUI last saw `client.message()` change to
  a non-empty value, it calls the new `Client::clear_message()` (a local
  cache reset — no wire traffic, and any later `MessageArea` simply
  overwrites). The 100 ms poll loop is the timer; no threads. The debug
  client keeps printing messages as lines (nothing to clear).

### Cross-chunk contracts

Pinned before implementation because three chunks meet here:

1. `MouseEvent { kind, view: ViewId, row: u32, col: u32, modifiers }`,
   row/col per G4-4; the client sends left-press only.
2. `Client::click(view, row, col)` (constructs the left-press event) and
   `Client::clear_message()`.
3. Neutral command `mouse-click` with string args `{row, col}`; `ctx.view`
   is the *clicked* view (the server feeds the resolved core view).
4. `buffer:position_to_offset(line, col)` clamps; never raises on
   out-of-range positions (stale-guard errors still apply).
5. The TUI render chunk exposes `gutter_width(view: &ViewState,
   text_height: u16) -> u16` and `width::{display_column, char_column_at}`
   for the input chunk's click translation; both chunks use the same
   functions so paint and click mapping cannot disagree.
6. Message timeout: 5 s, a TUI constant.

### Tests

iota-core: `position_to_offset` clamps line past EOF to the last line, col
past line end to line end, mid-multibyte cols can't occur (char columns),
empty buffer → 0. iota-lua: the binding round-trips; `mouse-click` places
the caret (collapsed selection at the position) and breaks insert
coalescing; a click on a view in an unfocused leaf re-points tree focus
and emits a layout; a click on the focused leaf emits nothing. iota-server:
a `Mouse` left-press moves the caret and answers with one render (delta
with the new cursor); a press in the *other* window of a split changes
`LayoutUpdate.focused` and routes subsequent keys there; a click below EOF
lands on the last line; the golden mouse pin carries `view`. iota-client:
`click` emits the expected notification; `clear_message` empties the
cache. TUI: `TestBackend` — numbered gutter rows, `~` on past-EOF rows, a
CJK line places the hardware cursor at the doubled display column, gutter
offsets both; `PromptLine` accept/cancel/backspace/`C-u`/default/paste;
`window_at` picks the right window and rejects status-row/global-row
cells; wheel-over-unfocused-window targets that window's view. Live
smoke (pty): paste a multi-line block in insert mode (arrives as one
undo unit — a single `u` removes it all); `:e` + type a path in the modal
prompt; click in the other split window (focus + caret follow); wheel
over the unfocused window scrolls it; line numbers and `~` visible;
a `:cmd` error message clears after ~5 s.

### As-built (2026-07-09)

Shipped as designed; the eight decisions held without structural change.
`MouseEvent` gained its `view` field (golden pin regenerated — the byte
diff verified as exactly the one inserted field); `mouse-click` landed in
`window.lua` beside the focus policy it shares; `position_to_offset`
clamps in core with the char-walk arithmetic; the TUI grew `width.rs`
(the display↔char column pair), the gutter in `render_text` +
`cursor_position` over one shared `gutter_width`, `prompt.rs`
(`PromptLine` + the crossterm modal loop), and the hover/click routing in
`mouse.rs`. Crossterm 0.28 ships `bracketed-paste` in its default
features, so paste needed no manifest change beyond `unicode-width`.
The design's `observe() -> bool` message-timer sketch grew a `fired`
latch (without it, polling past expiry re-fires before the caller's
clear lands — pinned by test).

Two defects caught after the chunks landed, both pinned:

1. **The prompt's bare `Char` arm let chorded chars self-insert** —
   `C-u`/`C-g` had guards but `C-a`/`M-x` fell through to "type the
   letter". Caught in orchestrator integration review; the arm now
   requires no CONTROL/ALT.
2. **`viewport_rows` subtracted the window status row unconditionally — a
   latent G-3 seam bug.** The G-3 correction taught the TUI that
   one-window layouts draw no status row, but the server-side stamp kept
   `height − 1` for every Lua-emitted layout, so a *collapsed* split
   rendered one row short forever (never-split connections take a
   different path and were unaffected). Invisible until G-4's `~` markers
   painted the phantom row — the smoke caught it live. Both stamp sites
   now key on the emitted window count, the same rule the TUI paints by.

Also discovered live, deferred as dogfooding items (G-5): **vim sessions
start in the core-default `insert` state** — the package defines `normal`
but never overrides the first view's initial state, so `:sp` self-inserts
until an `Esc`; a default-state override mechanism is the right fix. And
the base `edit` command errors on nonexistent paths instead of opening an
empty buffer, which makes the `C-o` prompt's most natural use (a new
file) fail politely.

52 new tests (690 total); boundary/clippy/fmt clean (plus `allow-invalid`
on the tokio `clippy.toml` entries — a newer clippy warns when a
disallowed type isn't reachable from a tokio-less crate). Live smoke
(40×100 pty, both configs): cua — gutter + `~` on first paint, a CRLF
paste landing as three clean lines in one frame, `C-o` echoing into the
`File:` modal and its answer reaching the edit command, `C-q` teardown
with paste/mouse modes disabled; vim — `ll` over `日本語` stepping the
hardware cursor two cells per char, `:sp`, a click into the unfocused
window swapping the reversed status label and parking the caret at the
clicked cell, a wheel over the unfocused window scrolling it three lines
while focus and caret held, `unknown command: zzz` erased after ~5 s of
idle frames, `C-w q` collapsing to the full drawable height, `:q` exit 0.

### Deferred (G-4 gaps)

Drag selections and ctrl-click cursor addition; middle-click paste;
status-row clicks (focus or resize); a line-number toggle/relative
numbers (wants settings on the wire); tab-width handling in display
columns (tabs render as ratatui gives them, pre-existing); grapheme-exact
columns in core (scalar approximation stands); prompt history/completion;
vim's initial-state gap and `edit`-creates-new-files (both discovered in
the G-4 smoke, queued for G-5 dogfooding — see as-built).

## Slice G-3: splits & windows

The single-window editor grows real splits: multiple windows per client, each
showing a view, arranged by Lua policy, delivered as the F-5 `Layout` message
the TUI finally paints for real. The established mechanism/policy split
applies: *how windows arrange* (tree shapes, ratios, navigation, what a new
split shows) is paradigm policy and lives in Lua; *which views exist, how
rects reach the client, where input routes, what renders* is mechanism and
lives in Rust.

### Decisions

- **G3-1 (the split tree is Lua policy; geometry is fractional).** A new
  neutral `iota.window` module owns a per-client split tree (leaves are
  views; even splits in v1) and the focus-cycling policy. It emits its state
  as a **fractional layout** — windows as `(view, fx, fy, fw, fh)` in
  `0..1` — plus the focused view. Fractions mean Lua never needs the
  client's pixel/cell size, and a terminal `Resize` needs **no Lua round
  trip**: the server re-multiplies the cached fractions and re-emits cell
  rects. Rect *cells* are mechanism.

- **G3-2 (the dispatch context learns the acting client).** Window trees are
  per-client (independent windows by default, DESIGN §3.2), so window
  commands must know which client acted: the dispatch `ctx` gains
  `ctx.client` (an opaque integer), threaded from the server's `ConnId`
  through `InputRouter::feed_*`; the ambiguity-timeout pending state records
  it like the view. The one genuinely new engine surface besides
  `iota.open_view(buffer)` (a Lua way to create a view — splits need one;
  `Editor::open_view` exists, only tests could reach it).

- **G3-3 (the layout effect contract).** `UiEffect::Layout { client,
  focused: CoreViewId, windows: Vec<(CoreViewId, f64, f64, f64, f64)> }`.
  On drain the server, for that connection: registers wire ids for views it
  has not seen, re-points `focused`, caches the fractional layout on the
  `Connection`, computes cell rects (window height × width over the client's
  drawable area), stamps each view's `viewport_height = rect.height - 1`
  (one row per window is its status bar, G3-6), emits `LayoutUpdate` —
  which **gains a `focused: ViewId` field** (protocol change, pre-freeze;
  golden pin regenerated) so a multi-window client knows where the hardware
  cursor belongs — and renders newly-visible views (snapshots; the client
  has no state for them). `Resize` re-multiplies the cached fractions,
  restamps heights, re-emits.

- **G3-4 (view lifecycle by visibility diff).** Lua never closes views; it
  just stops including them in the layout. After a layout drain the server
  diffs previously-visible against now-visible and closes (via the F-4
  teardown rule: spare the session primary and anything another connection
  still shows) views no window references. One lifecycle owner, no
  double-close, `:q`-style window close is just "emit a smaller layout".

- **G3-5 (render generalizes from focused to visible).** The after-input
  render becomes: the acting view's delta first (drains damage), then every
  *other visible* window of every connection re-synced by the existing
  version gate (snapshot when stale — same rule that already serves
  cross-session observers; two windows on one buffer in one client is the
  same problem and gets the same answer). The G1-1 caret clamp keys on each
  view's own `RenderState`, so per-window follow-caret needs nothing new.

- **G3-6 (TUI paints the layout; one window status row each).** The TUI
  renders each `Layout` window into its rect: text rows plus a bottom
  **window status row** (buffer name/`[scratch]`, reversed video on the
  focused window — the classic vim affordance). The global message/command
  row stays the terminal's last line, outside the layout area (the reported
  drawable height already excludes it). The hardware cursor goes to the
  focused window's caret only. Wheel scroll keeps targeting the focused
  view (hover-routing is G-4 mouse work).

- **G3-7 (bindings: vim chords + neutral commands).** Neutral commands
  `split` / `vsplit` / `close-window` / `focus-next` over `iota.window`;
  vim binds the classic `C-w s` / `C-w v` / `C-w w` / `C-w q` chords (the
  trie handles multi-token chords since Slice B) and `:sp`/`:vs` aliases.
  cua stays unbound in v1 (its users reach commands once it grows a command
  line — noted gap). v1 gaps: even splits only (no ratios, no interactive
  resize), no `:split <file>`, no mouse focus-follows-click, no emacs
  `C-x 2` (no emacs package yet).

### Tests

iota-lua: split produces a two-window fractional layout + a fresh view on
the same buffer; focus-next cycles; close drops back to one window; the
effect carries the acting `ctx.client`. iota-server: `:cmd split` yields a
`LayoutUpdate` with two half-height windows + a snapshot for the new view;
input after `focus-next` edits the other window's view (independent caret,
shared buffer); an edit renders the acting window's delta *and* the sibling
window's snapshot (same buffer, both visible); `close-window` closes the
orphaned view (not the primary); `Resize` reflows without Lua (fractions
re-multiplied); the golden `layout_update_notification` pin carries
`focused`. TUI: a `TestBackend` draw of a two-window layout shows both
texts, the separator/status rows, and reversed video on the focused status.
Live smoke: real TUI — `:sp` (vim), type in the top window, watch the
bottom window mirror the buffer; `C-w w` to switch; independent scrolling
(page down in one, the other holds); `C-w q` back to one window.

### As-built (2026-07-08)

Shipped as designed, with three corrections discovered en route — each now
pinned by a test:

1. **`needs_resync` gained a fourth condition (rect changed).** A split's
   sibling keeps its wire id *and* buffer version, so only its shrunk
   viewport signals staleness; without the rect check the sibling never
   re-rendered on split (and unchanged windows emitted spurious deltas on
   `focus-next`).
2. **Splits inherit the splitting view's state.** A fresh view starts in
   the core `insert` default, so a vim `:sp` opened an insert-mode window —
   caught in the live smoke when `i` self-inserted. `iota.window.split` now
   copies the current view's state to the new one (paradigm-neutral: vim
   normal stays normal, cua insert stays insert).
3. **Single-window layouts draw no window status row** (vim `laststatus=1`
   semantics). The server intentionally stamps full viewport height for
   never-split connections and `rect.height − 1` only for real splits;
   since every connection gets a one-window `LayoutUpdate` at `Hello`, a
   uniform per-window status row would have hidden the bottom text row.
   An integration seam defect between two independently-correct choices,
   caught in cross-chunk review.

Mechanism shape: `Connection` caches the fractional layout
(`None` = never-split); `apply_layout` registers wire ids, re-points focus,
computes edge-stable cell rects (neighbouring edges round the same value —
no gaps, no overflow), stamps viewport heights, emits `LayoutUpdate`, and
runs the visibility diff through the same `views_to_close` rule F-4's
disconnect teardown uses (one reap owner). `Resize` re-multiplies cached
fractions with no Lua round trip, as designed. Renders generalized
focused→visible; the TUI's `draw_layout` clamps rects defensively against
resize races. 20 new tests across the three chunks + the inheritance pin
(638 total); boundary/clippy/fmt clean. Live smoke (vim, 40×100 pty): `:sp`
split with both status rows, an insert painting at rows 1 *and* 21 (both
windows mirroring one buffer), `-- INSERT --` proving state inheritance,
`C-w w` + `C-f` paging one window while the other held, `C-w q` collapsing
back, clean exit.

### Deferred (G-3 gaps)

Ratios and interactive window resizing; `:split <file>`; mouse
focus-follows-click (G-4); buffer names on the wire for window status
labels; cua window bindings (needs its command-line story); the emacs
`C-x 2` family (no emacs package yet).

## Slice G-1: viewport & scrolling

Today the viewport never moves: `View::scroll_top` exists but nothing writes
it except `ViewportMoved` (which no client sends), the server renders every
view at the default height of 24 because the TUI never reports `Resize`
(a live bug on any taller terminal, not just a gap), and a caret moved past
the window edge simply disappears. G-1 makes the viewport *follow the caret*
and gives both packages page motions.

### Decisions

- **G1-1 (follow-caret is a server-side render clamp, gated on caret
  movement).** Scroll is view state (shared by mirrors, F-3), so following
  the caret is server mechanism, not client behavior: at render time, if
  the primary caret **moved since this connection's last render**
  (`RenderState` gains the last-rendered caret position) *and* its line
  lies outside `[top_line, top_line + height)`, `scroll_top` is moved the
  minimal distance to bring it inside (above → caret line at the top;
  below → caret line at the bottom row). The caret-moved gate is what lets
  a wheel peek (G1-4) survive: an unconditional clamp would snap the
  viewport back on the very next render — including the mirror broadcast —
  before the user saw anything. Paradigm-neutral, package-free. A
  `scrolloff` margin is policy and waits for a settings read on the render
  path (deferred, noted); margin 0 for now.

- **G1-2 (the view carries its viewport height).** Page motions and the
  clamp need a height, and the view is the shared unit (mirrors at
  different terminal sizes: last `Resize` wins — the same rule scroll
  already follows). `View` gains `viewport_height` (default 24), written by
  the server on `Resize` and on `Hello`/`AttachView` focus, read by the
  render in place of the per-connection height. Lua reads
  `view:viewport()` → `{ top_line, height }` — enough for any package to
  build paging policy; no Lua setter (scroll intent flows through motions
  or `ViewportMoved`).

- **G1-3 (page motions are package policy over the motion-closure seam).**
  vim: `C-f`/`C-b` move the caret a full page (count = pages), `C-d`/`C-u`
  a half page (count ignored in v1 — vim's "count sets the scroll size"
  statefulness is deferred); base: `PageUp`/`PageDown` full pages. All are
  ordinary motions (closures over `view:viewport().height`, the D-7 seam),
  so they compose with selections and operators for free; the G1-1 clamp
  does the actual scrolling. Caret targets the same column when possible
  (byte-clamped v1, like existing vertical motions).

- **G1-4 (wheel scroll peeks; the caret snaps it back).** The TUI enables
  mouse capture and translates wheel events into `ViewportMoved`
  (±3 lines, clamped) — the one client-driven scroll path, already in the
  protocol and server. The caret does **not** move: a wheel scroll is a
  peek — the caret-moved gate in G1-1 leaves the peeked viewport alone —
  and the next caret motion trips the clamp, snapping the viewport back to
  the caret (vscode-style; vim's drag-the-caret-along is package policy,
  later). Click-to-caret stays in G-4 (`Mouse` events remain
  server-ignored for now).

- **G1-5 (the TUI reports its size).** On startup and on every
  `Event::Resize`, the TUI sends `Resize { width, height: rows - 1 }` (the
  status line is client chrome, so the server sees only text rows). The
  existing server path (`Connection.height`/`width` + snapshot-on-resize +
  F-5 `LayoutUpdate`) needs only the `View::viewport_height` write added.
  Renders keep using a snapshot on any viewport jump — the `ViewDelta.scroll`
  reveal-only-new-lines optimization stays deferred until profiling says
  otherwise (G-5).

### Tests

Server: a caret moved below the window scrolls the view (snapshot with the
new `top_line`); typing at the bottom row scrolls by one; `ViewportMoved`
scrolls without moving the caret and the next caret motion snaps back;
`Resize` updates the view height and re-renders; a mirror shares the scroll.
iota-lua: `view:viewport()` shape; vim `C-f`/`C-d` and base `PageDown` move
the caret by the view's height (keymap tests with a tall buffer). TUI:
wheel→`ViewportMoved` translation unit test; startup/resize notification
unit-testable seam. Live smoke: open a 200-line file in the real TUI at a
real terminal size — type at the bottom and watch it follow, `C-f` through
the file, wheel-peek up and press `l` to snap back.

### As-built (2026-07-08)

Shipped as designed. `RenderState` carries the last-rendered primary caret
(`Option<(line, column)>`); the clamp sits between the viewport read and the
snapshot decision in `render()`, so a clamped render is a snapshot by
construction. `render()`/`snapshot()` dropped their height parameter for
`view.viewport_height()`, stamped from `Resize`/`Hello`/`AttachView`
(last-writer-wins). The vim page motions reused the D-7 closure-motion seam
exactly (`page_motion(view, down, half)` closing over `ctx.view`), and the
composition bet paid off measurably: `d C-f` deletes a full page with zero
engine changes, pinned by a test. Base `PageUp`/`PageDown` loop the existing
single-line move — base has no operators to compose with, so the closure
machinery would be dead weight there. The TUI gained `report_resize`
(startup + `Event::Resize`, height−1 for the status row, and no paired
`tick()` when the guard skips the send — blocking for a render the server
was never asked for would hang the loop) and a `mouse.rs` twin of `key.rs`
for wheel translation. `Client` gained `resize`/`viewport_moved` helpers.
18 new tests (609 total); boundary/clippy/fmt clean.

Live smoke in a real 40×100 pty: the first paint filled 39 text rows (the
pre-G-1 code stopped at 24 on any terminal — the always-24-rows bug, fixed);
three `C-f` presses landed the caret at line 117 with line 118 painted at
the bottom edge; two injected SGR wheel events peeked the viewport in
3-line steps (row 1 showing line 4, then 7 — ratatui cell-diffing repainted
exactly one digit per row per step); a single `l` snapped the viewport back
to line 1; teardown disabled all five mouse modes and exited 0.

### Deferred (G-1 gaps)

`scrolloff` as a real setting read on the render path; vim's
drag-the-caret-along wheel semantics (package policy over `ViewportMoved`);
the `ViewDelta.scroll` reveal-only-new-lines optimization (G-5 profiling);
horizontal scroll; count-driven `C-d`/`C-u` scroll-size statefulness.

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

The original D-10 gap list, since closed by the G-slices — kept as a map
from gap to fix:

- Wide/zero-width graphemes in cursor-column math → **closed, G4-2**
  (client-side display columns over `unicode-width`).
- No client-driven viewport / scrolling → **closed, G-1** (follow-caret
  clamp, page motions, wheel peek); line numbers / `~` past-EOF markers →
  **closed, G4-3**. Horizontal scroll remains open.
- No splits/windows → **closed, G-3**; no mouse → **closed, G4-4/G4-6**
  (click-to-caret, hover wheel); no bracketed paste → **closed, G4-1**;
  no `:q` → **closed, F-4/G-2** (lifecycle commands; quit is a server
  command in both packages).
- Stale `message` persists → **closed, G4-8** (5 s client-side clear).

Still open after G-4: horizontal scroll, plus the per-slice deferred
lists above (§G-1, §G-3, §G-4 gaps).
