# GUI Client — Design

> Expands the client side of `DESIGN.md` §6 the way `docs/tui.md` did for
> the terminal. Drafted 2026-08-10 from the GUI feasibility exploration
> (framework survey + precedent research, recorded in §9). The GUI client
> itself remains **post-1.0 scope** (`CLAUDE.md` non-goals) — this document
> exists now for two reasons: (a) two protocol obligations are
> **freeze-sensitive** — cheap under the beta waiver, expensive after
> 1.0-final (GU-1, GU-2); (b) the rendering-stack research has a shelf
> life and is worth recording while primary-sourced (§9). Everything else
> here is a sketch to be corrected by the GC slices when they run.
>
> ~70% quality per the standing timebox discipline; slice as-builts
> correct it.

## 1. Scope and stance

The GUI is iota's **third client**. It occupies exactly the seam
`iota-tui` occupies: a crate depending on `iota-client` + `iota-protocol`
only (Rule 2), translating its windowing library's input events the way
`key.rs` translates crossterm's, and painting the cached `ViewState`.
The server is untouched; vim/base/emacs packages work unchanged on day
one because input is raw keys and semantics live on the server.

What makes this cheap is already built. The render model is line-based
and palette-driven — logical lines as `StyledSpan` runs against a
server-pushed RGB style table, cursors as `(line, grapheme-column)`
markers, damage-only deltas — and `render.rs` has documented since D-3
that "nothing assumes a terminal cell grid; a GUI client maps spans to
pixels itself." The message catalog is ~10 messages each way, every one
with a producer and two consumers already. `iota-client` owns the
generic half: transport, sparse line cache, palette, cursors, layout,
mode/status caches, prompt/clipboard handler hooks.

**v1 scope:** monospace, one OS window, splits via the server's
`Layout` (G3-series), one font family/size for text, client chrome for
status/message/prompt. **v1 non-goals:** proportional text rendering,
per-window fonts, GUI-side configuration surface beyond flags (GU-10),
multi-OS-window. None of these are foreclosed by the protocol — they
are scoped out, not designed out.

## 2. What the exploration established

Findings from the 2026-08 research pass (full ecosystem record in §9),
compressed to what the design leans on:

- **The grid-protocol failure mode is structurally absent.** Neovim's
  GUI ecosystem spent a decade fighting one identity: "column N" is
  simultaneously a paint-time cell address and the unit editing
  semantics are defined over. Ligature bugs were closed *won't-fix* on
  that basis; proportional fonts were rejected as impossible;
  double-width glyphs need phantom placeholder cells. Iota keeps
  editing-semantic positions (grapheme columns, marks) and pixel layout
  on opposite sides of the client boundary, so this entire bug class
  cannot be expressed.
- **Neovide is the working precedent for everything client-side.** A
  Rust GUI over msgpack-RPC to a server that owns semantics: smooth
  scrolling as client-side spring interpolation between discrete
  line states, event-driven redraw (render immediately on input, idle
  otherwise), per-platform vsync strategies. Its measured latency
  budget — ~1 ms app-side against up to ~33 ms compositor-side —
  locates the real GUI work in frame pacing, not the wire.
- **Zed and Lapce are non-precedents.** Both render by reading core
  state in-process (GPUI entities, Floem signals) and reserve wire
  protocols for remote/collab. Iota's Rule 1–4 discipline is stricter
  than anything shipping; it is also precisely why the pitfalls above
  vanish — the client cannot cheat, so the schema had to be right.
- **What the semantic protocol does *not* buy:** the scroll/caret
  animation layer, platform frame pacing, IME preedit UI, and the
  accessibility tree are real client-side work regardless.
- **The rendering-stack choice is expensive to revisit** (Neovide
  shelved a working 18-month wgpu rewrite rather than pay migration
  cost twice), which is why GC-0 settles it empirically before any
  real client code exists.

## 3. Decisions

| # | Decision | Rationale |
|---|----------|-----------|
| GU-1 | **Widen `Style` before 1.0-final** — replace `underline: bool` with `underline: Option<UnderlineKind>` (`Line`, `Curl`, `Dotted`, `Dashed`, `Double`), add `underline_color: Option<Rgb>` and `strikethrough: bool`. Breaking on the wire (structs encode positionally, `codec.rs`): major bump to (2, 0), golden pins + `GOLDEN_CORPUS_DIGEST` regenerated, no compatibility window under the beta waiver. This is **not** a revisit of L-2: `DiagnosticsUpdate` stays unbuilt and diagnostics stay server-painted — the widening enriches the paint vocabulary the existing bake already emits through. Considered and declined: `reverse`/`dim` (terminal-isms; reversed-video chrome like G3-6's focused-window bar is client policy, and selections paint as bg colors). | The one protocol change with a **deadline**. Additive changes (new notification variants) stay cheap forever under minor negotiation — that is why L-2 could defer `DiagnosticsUpdate` indefinitely. A *struct widening* is breaking under positional encoding, and 1.0-final replaces the beta waiver with a real migration story. The render target is not speculative: the LS slices paint severity through the style table now, and undercurl + underline-color are exactly what diagnostics paint wants — in the TUI too (modern terminals render undercurl; degrade to plain underline elsewhere). Doing it while the corpus is 33 pins and both clients update atomically costs an afternoon; doing it post-publication costs a migration. |
| GU-2 | **Retire the fractional-scroll reservation.** `DESIGN.md` §6.3's reserved `scroll_offset: f32` (never built into `ViewDelta`) is deliberately dropped, not eventually added: smooth scrolling is **client-side animation between line-quantized viewport states**. The DESIGN edit lands with GC-P. | Neovide proves pixel-smooth scrolling over a *coarser* (grid) protocol via pure client interpolation — iota's per-line granularity is strictly easier. A server-side fractional scroll would leak pixel concerns into the view model, complicate mirrors (two clients at different fonts have different pixel geometry for the same view), and buy nothing the animation layer doesn't. Retiring it on purpose beats leaving a dangling reservation that reads like a plan. |
| GU-3 | **IME preedit is client-local; `TextInput` is the commit path. No wire change.** The GUI draws composition text as an overlay at the caret, positions the candidate window from the caret's pixel rect, and on commit sends the composed string via the existing `TextInput` notification (the bracketed-paste path, G4-1). The server never learns a composition existed. Mirrors don't see preedit — matching terminal behavior, where composition happens in the terminal emulator. | Neovide's 2.5-year preedit saga was a missing-API problem: Neovim owns rendering, so preedit *had* to cross the wire, and there was no message for it. Iota clients own rendering, so preedit is chrome — the same class as the `:` command line the TUI draws locally. This must be a recorded decision rather than an accident, because the obvious-looking alternative (a `Preedit` notification) would be designing wire surface for a renderer that doesn't exist yet — the G5 lesson, and L-2's. |
| GU-4 | **Cell metrics own the terminal-unit mapping.** The GUI derives a cell from its font: advance width of a reference glyph × line height (ascent + descent + gap). `Resize` reports `floor(drawable_px / cell)` with chrome (status bar) excluded, mirroring the TUI's `rows - 1` (G1-5). `Layout` rects arrive in cells (G3-3) and multiply back to pixel rects — splits land on cell boundaries, accepted for v1. Mouse clicks convert pixel → display column through the client's own shaped layout, then ride the existing `Mouse` message in the TUI's display-column convention (G4-2/G4-6); verifying that convention end-to-end is a named GC-1 task. | The wire speaks cells in exactly three places (Resize, Layout, Mouse) and all three have a lossless monospace mapping — no protocol change needed, just a documented convention. Hit-testing through the same shaped layout used for painting keeps click targets and glyphs consistent by construction (the thing Neovide's grid could guarantee and a naive pixel→column division would break on wide graphemes). |
| GU-5 | **`iota-client` grows a wake hook** — additive, no wire change: a way for the transport drain to signal an external event loop (callback or exported channel handle) so server pushes wake the GUI's `EventLoopProxy` instead of being discovered on the next input. `tick()`/`drain()` stay; the TUI is untouched. | `tick()`'s block-for-one-render sync point is built for the TUI's poll loop. A windowing event loop is callback-driven and must not poll; background pushes (diagnostics, async highlights) otherwise sit undelivered while the user isn't typing. |
| GU-6 | **No widget framework.** The client is a painter plus an input translator over server-owned state; framework text widgets own their text and their state models fight that shape. Assembly instead: **shortlist A** = winit + wgpu + glyphon (cosmic-text) — conservative, every piece versioned, Neovide-shaped; **shortlist B** = winit + vello + parley — the momentum bet, best editing-grade text/IME primitives, alpha-status rendering. GC-0 settles A vs B empirically. Declined: gpui, iced, egui, slint, floem, makepad (§9, with reasons and dates). | The survey's structural finding: general frameworks earn their complexity managing application state, and this client has none. Every serious analogue of "thin GUI over an editor server" (Neovide foremost) is winit plus a painter. The A/B split is real — A is shippable today on stable crates, B has strictly better text primitives (parley's compose API, cursor geometry) on self-described-alpha rendering — and arguing it on paper is worth less than a few hundred lines of spike (§2, stack-choice cost). **Resolved at GC-0 (2026-08-13): shortlist A** — numbers and the recorded costs of the choice in the GC-0 record (§5). |
| GU-7 | **Shape whole lines, color per span.** Each line shapes as one run over its full text; span boundaries color the resulting glyphs, never split the shaping input. Hit-testing and caret x-position use the same shaped layout. | Ligatures survive style-span boundaries (a highlighter splitting `->` across two spans must not break the ligature — the client owns this, so the server's span granularity stays a pure policy choice). One layout for paint, hit-test, and caret means the three can never disagree. |
| GU-8 | **Event-driven redraw with an animation clock, never unconditional frames.** Repaint on: server message applied, input sent, animation active, window system demand. The one-render-per-input protocol invariant (§6.3) stays the latency sync point; animation frames run only while an animation (scroll interpolation, caret) is live, at vsync cadence with a clamped dt. Per-platform vsync/present strategy is GC-2 work, measured, with Neovide's issue history as the map of the minefield. | Idle CPU is a table-stakes editor requirement; Neovide's PR history (polling → event-driven, #2167) is the documented lesson. The compositor owns most end-to-end latency (§2), so the app-side design goal is to never *add* a frame of buffering to what the platform already imposes. |
| GU-9 | **Accessibility is designed-for, deferred to GC-5.** AccessKit is the only game in Rust; on shortlist A or B it is a direct integration (neither winit path ships it). The `ViewState` line cache + cursor set is the tree source; the integration point is recorded now so the renderer isn't built in a shape that can't express it. | Zero frameworks in the survey ship a maintained thin-editor-client precedent *with* accessibility; the ones that ship AccessKit at all (egui, slint, masonry) were declined for other reasons. Deferring the slice is honest scope control; designing the seam now is what keeps deferral from becoming exclusion. |
| GU-10 | **Crate `iota-gui`, wired by the root binary like the TUI** (`iota --gui`, `--gui --connect …`); client-local knobs (font family/size, initial window geometry) are flags/env in v1 — editor configuration stays server-side Lua (decision 13), and the style table *is* the theme, so the GUI invents no theming layer. System clipboard via `arboard`: the GUI answers `ClipboardRead` for real — the capability the TUI had to decline (P4-23, OSC 52 read) — so vim `"+p` becomes fully functional in the GUI. | The root binary is the one place allowed to see both worlds (`docs/tui.md`, Rule 2 section); a GUI changes nothing about that. Font choice is chrome, not editor state — the server has no business knowing it (GU-2's mirror argument again). The clipboard note is recorded because it's a visible capability *gain* over the TUI, not parity — worth advertising when this ships. |
| GU-11 | **Caret animation is blink only, and blink is server policy.** The client honors the wire's `CursorStyle.blink` (P4-25) — `iota.cursor_style(view, shape, true)` from Lua is the whole configuration surface, so blink stays paradigm policy like the shape itself; no shipped package enables it today. Smooth caret *motion* (Neovide's sliding cursor) is **declined for v1**, not deferred: `ViewDelta.cursors` is an identity-free positional set — only `primary` is flagged — so animating between two cursor sets means guessing which old caret became which new one, and multi-cursor makes a wrong guess visible. A `--no-animate` client flag (GU-10 class) disables every client-clock presentation change: scroll snaps, blink suppressed. | Blink-as-server-policy follows from decision 13 (configuration is Lua) and costs nothing on the wire — the field has been there since P4-25. The motion decline is recorded with its reason so a future slice doesn't "just add it" and rediscover the identity problem; if it ever returns, it is a client-side correspondence heuristic, never a wire change. The kill switch is the accessibility/preference baseline (reduce-motion users exist) and states the invariant cleanly: without it the client repaints only on state changes and deadlines, never on its own initiative. |

## 4. Architecture sketch

To be corrected by GC-0/GC-1; recorded so the slices start from a shape.

**Event loop.** The winit loop owns the window; a drain thread owns the
transport's inbound channel and forwards wake signals through the
GU-5 hook to an `EventLoopProxy`. On wake: `drain()`, apply cached
state, request redraw. On key input: translate (a `key.rs` twin for
winit keycodes), `send_key`, request redraw — the render the server
emits per input arrives as an ordinary wake. No blocking `tick()` on
the GUI path.

**Paint.** A per-line shaped-layout cache keyed by (line text, style
run vector, font revision); `ViewDelta.lines` invalidates exactly the
damaged entries, `truncate` evicts the tail, `StyleTableUpdate` maps
palette ids to colors at paint time (so a table update alone
invalidates nothing). Paint order per window rect: background, text
glyphs, caret(s) per `CursorStyle` shape, then chrome. The smooth-
scroll interpolator animates a pixel offset between the previous and
current `top_line` (fed by `ViewDelta.scroll` when present, else the
top-line difference), painting up to one extra line at each edge.

**Chrome.** Status/message line at the bottom (TUI parity), `Prompt`
as a real modal overlay — the affordance the TUI deferred at P4-23 —
and window title from `ViewInfo` (path or `[scratch]`, display policy
client-side per G5-3). Splits paint per `Layout` rects with a
per-window status row (G3-6 parity); the focused window gets the
caret treatment.

### Animation & pacing (GC-2 shape)

Drafted 2026-08-14 before the GC-2 code, per the standing doc-first
discipline; the GC-2 record below corrects it with as-builts and
measurements.

**Scroll interpolation** is a pixel offset decaying to zero, layered
over the line-quantized view state (GU-2). One trigger path: the GUI
diffs the primary view's `top_line` across every applied server
message. A change of Δ lines adds `Δ × line_h` to the offset —
covering `ViewDelta.scroll`, snapshot re-syncs, *and* mirror-driven
scrolls identically; the client's own wheel input still sends
line-quantized `ViewportMoved` and animates only when the echo comes
back (~0.44 ms round trip, invisible under a ~50 ms animation, and it
keeps wheel/keyboard/mirror on one path). Retargeting is additive;
the offset clamps to one viewport height. When `|Δ|` exceeds the
visible rows the animation **snaps** instead: the swept region was
never in the client's line cache, and sliding blank or stale rows
through the window is worse than a cut. The decay law is exponential
(`offset ×= exp(−dt/τ)`, τ ≈ 50 ms, settle-and-snap below half a
pixel): frame-rate independent, and retarget-friendly in a way
fixed-duration easings are not. Touchpad pixel deltas are quantized
to lines and re-smoothed by the same interpolator — a recorded
roughness, acceptable until it isn't.

While the offset is nonzero, paint extends the visible-line range
past the grid edges (`y = (line − top) × line_h + offset`), reading
edge lines from the sparse `ViewState` cache — lines that scrolled
out a frame ago are still there; a genuinely absent line paints as
background for the few frames it is passing through. Content quads
and text bounds clip to the text region so sliding lines never bleed
into the status bar. During a mirror's concurrent edit an off-viewport
cached line can be transiently stale mid-animation; accepted (sub-200
ms exposure, corrected by the next delta touching it).

**Caret blink** (GU-11) is deadline-driven, not frame-driven: a
blinking caret costs two repaints per second, not a frame stream. The
phase epoch resets whenever the primary cursor *position* changes in
applied server state (covering local echo and mirror moves in one
rule) and on focus gain, so the caret is always solid right after it
moves. Blink pauses while the window is unfocused; unfocused carets
paint at halved alpha.

**Frame pacing** (GU-8 made concrete). Three regimes:

- *Idle:* `ControlFlow::Wait`, zero frames. (With blink enabled: the
  two deadline repaints per second.)
- *Discrete deadlines* (message timeout, blink flip): merged into one
  `WaitUntil` — the minimum of the live deadlines.
- *Continuous animation:* redraw-after-present — paint requests the
  next redraw while the interpolator is live, and the **platform**
  paces it: winit's frame-callback throttling on Wayland, Fifo
  backpressure in `get_current_texture` elsewhere. No self-imposed
  timer cadence, so the animation locks to the display's actual
  refresh. `dt` is measured between frames and clamped (≤ 50 ms) so a
  compositor stall slows the animation instead of teleporting it; the
  first frame after idle ticks with `dt = 0`.

**Vsync strategy:** `PresentMode::Fifo` everywhere for v1 — Mailbox
and friends trade power for uncapped rates a text editor cannot use —
with `desired_maximum_frame_latency = 1` (wgpu default 2): with
sub-millisecond prep (GC-0) there is nothing to pipeline, and the
extra queued frame is pure added latency, exactly what GU-8 forbids.
Measured on this host's Wayland and Xwayland/X11 backends; macOS and
Windows untested and recorded as such.

**Measurement hook:** `IOTA_GUI_STATS=1` records per-frame prep,
surface-acquire wait, and present-to-present interval, split by
animating/quiescent, and logs a percentile summary at exit — the
§6.5-budget evidence for the slice (prep at GC-0's steady-state
level, animation intervals at the refresh period, idle frame count
zero).

## 5. Slice plan

| Slice | Status | Delivers |
|-------|--------|----------|
| **GC-P** | **Landed 2026-08-11** | GU-1's `Style` widening end-to-end: protocol types, (2, 0) bump, golden regeneration (33 → 34 pins — a new pin covers the widened vocabulary), TUI mapping, Lua style-group tables gain the optional keys (additive: `underline` takes `true` or a kind string, plus `underline_color`/`strikethrough`). GU-2's DESIGN §6.3 edit rode along. No GUI code. **As-built:** ratatui 0.29's cell model carries no underline *kind*, so the TUI degrades every kind to plain underline — color and strikethrough map fully (`underline-color` is a default ratatui feature); TUI undercurl waits on ratatui, not on iota. The debug client, writing raw SGR, renders the variants for real (`4:3`/`4:4`/`4:5`, `21`, `9`, `58;2` underline color) — variant-capable terminals show true squiggles through it. The "LSP severity groups adopt undercurl" deliverable folded forward into LS-3, which had not yet been built: LS-3 defines `iota.lsp.diagnostic_groups` against the widened vocabulary from day one instead of being retouched. |
| GC-0 | **Landed 2026-08-13** (pulled forward) | The stack spike, built twice as designed: `spikes/gc0-a` (glyphon) and `spikes/gc0-b` (vello/parley), ~600 lines each over `iota-client` against a live `--mode daemon` socket — same harness, benches, and measurement boundary. Exit criteria all exercised except live IME (no IME daemon on the dev host; both spikes wire the preedit overlay + `TextInput` commit path, real composition deferred to GC-3). **Decision: shortlist A — winit + wgpu + glyphon — builds GC-1.** Numbers and rationale in the GC-0 record below. |
| GC-1 | **Landed 2026-08-14** | `iota-gui` walking skeleton on the chosen stack: window, snapshot/delta paint, key translation, resize reporting, status line, quit — debug-client parity through the real protocol. Verifies the GU-4 mouse display-column convention end-to-end. GU-5's wake hook lands here. **As-built:** all delivered, plus wheel scroll, CursorStyle shapes, decoration painting (kinds degrade to plain line), and the spike's preedit overlay carried forward; details and the §4 corrections in the GC-1 record below. A suspected second multi-client server bug (`TextInput` dropped) was filed at landing and **retracted 2026-08-14 after investigation** — a smoke-harness display artifact, not a server fault; see the record's correction. |
| GC-2 | **Landed 2026-08-14** | Animation & pacing: scroll interpolation, caret blink (GU-11), event-driven redraw discipline, vsync strategy — measured against the §6.5 budgets. **As-built:** all delivered per the §4 "Animation & pacing" shape, plus `--no-animate` and the `IOTA_GUI_STATS` hook; numbers and corrections in the GC-2 record below. |
| GC-3 | Unscheduled | Text input depth: IME preedit overlay + candidate positioning (GU-3), `arboard` clipboard both directions, the modal `Prompt` overlay. |
| GC-4 | Unscheduled | Layout & mouse: split rects, click-to-caret, hover wheel routing, scale-factor changes, `ViewInfo` titles. |
| GC-5 | Unscheduled | AccessKit tree over the line cache + cursors (GU-9). |

GC-P was the only work this document scheduled; it landed 2026-08-11,
closing the one freeze risk the exploration surfaced. The GUI was then
deliberately taken up 2026-08-13, starting with GC-0; GC-1+ proceed on
the walking-skeleton ethos (a visibly usable window early).

### GC-0 record (2026-08-13)

Setup: 197×101-cell grid (1896×2048 px, scale 1), JetBrains Mono 16 px
loaded from a file path (`--font-dir`), the 219 KB `iota-server/lib.rs`
as fixture with rust syntax attached, fresh daemon per round (see the
style-replay bug below), RTX 2070 SUPER / Vulkan / niri Wayland.
"prep" = everything before surface acquire (shape + span styling +
atlas/scene + GPU submit); presentation pacing under Fifo is excluded —
that is GC-2's territory, identical for both stacks.

| µs, p50 / p95                              | A: glyphon 0.12 | B: vello 0.9 + parley 0.11 |
|--------------------------------------------|-----------------|----------------------------|
| typing round trip (send → render applied)  | 441 / 611       | 434 / 497                  |
| typing prep                                | **336 / 430**   | 1590 / 1793                |
| scroll prep, line cache warm               | **329 / 545**   | 1540 / 1867                |
| scroll prep, no cache (reshape ~100 lines) | 3751 / 4391     | 3696 / 4685                |
| cold first frame (max)                     | ~17000          | **~10900**                 |

Readings. The identical no-cache rows are §9's shaping convergence made
empirical — both stacks shape through HarfRust at ~37 µs per styled
line, so the per-line shaped-layout cache (§4) is what matters, and it
works: warm-cache prep is ~11× cheaper than reshaping. The 4.7× gap in
steady-state prep is pure paint architecture: glyphon's prepare on
unchanged lines is atlas lookups plus vertex regeneration, while vello
re-encodes and re-rasterizes the full scene every frame. Identical
round-trip columns cross-validate that the wire and server costs are
stack-independent (~0.44 ms through a real socket including a 101-row
render). Keystroke→scene is therefore ~0.8 ms p50 — inside Neovide's
"app-side ~1 ms" (§2) with the compositor owning the rest.

**Decision (resolves GU-6's A/B): shortlist A.** Steady-state frame
cost 0.33 ms vs 1.55 ms at full-screen editor size is the operative
number — GC-2's animation frames ride it at vsync cadence, and at
high-refresh (240 Hz ≈ 4.2 ms budget) A leaves 12× headroom where B
leaves ~2.7×. A is also the stable-versioned, pure-Rust-build option.
Recorded costs of choosing A, so GC-1+ walk in with eyes open: rects
and text decorations are hand-rolled (the spike needed a ~130-line
instanced quad pipeline; vello draws both natively), quad colors must
be explicitly linearized for sRGB surfaces (the spike hit the
double-encoding bug; vello was correct out of the box), first-frame
atlas population is ~17 ms (hide behind window map-in), and there is no
app-level CPU fallback (§7: vello has `vello_cpu`; on Nix hosts
Mesa/lavapipe provides a system-level Vulkan fallback, accepted for
v1). Parley's compose API remains the reference reading for GC-3's IME
work even though parley itself isn't linked.

Findings beyond the stack question, all field-verified against a live
daemon:

- Both spikes render ligatures across style-span boundaries (GU-7
  works as designed), CJK via system fallback, and color emoji; both
  fall back to a placeholder for ZWJ sequences (👨‍👩‍👧‍👦) — recorded as a
  shared limitation, not a differentiator.
- HiDPI (forced scale 2 via `WINIT_X11_SCALE_FACTOR` on the X11
  backend): both shape at the scaled pixel size — crisp, with cell
  metrics doubling and the reported grid halving (GU-4's mapping holds
  under scale).
- **Server bug found (fixed by neither spike — Rule: spikes touch no
  server code): the style table does not replay to late-joining
  connections.** `take_new_styles` drains a global newly-interned
  queue to whichever connection renders first; every later connection
  receives spans whose `StyleId`s it was never told, and renders
  unstyled. The TUI never sees this (first and usually only
  connection); the third client found it within the hour — the
  walking-skeleton argument in miniature. Filed in `KNOWN-ISSUES.md`;
  LS-3 diagnostics paint across a mirror pair will need the fix.
- The dev shell now carries the GUI runtime/build closure: wayland,
  libxkbcommon, vulkan-loader, libGL, X11 client libs on
  `LD_LIBRARY_PATH`, plus pkg-config/fontconfig (a stack-B build-time
  need, kept — it costs nothing and unblocks future comparisons).
- Environment quirk, not iota's: niri's virtual-keyboard protocol
  (wtype) events never surface as winit `KeyboardInput`, so scripted
  end-to-end keystrokes were measured at the protocol layer instead
  (the bench modes); interactive typing through winit needs a human at
  the keyboard.

### GC-1 record (2026-08-14)

`crates/iota-gui` exists: a workspace member under the full lint wall
(unlike the exempt spikes), depending on `iota-client` +
`iota-protocol` + the stack (winit 0.30.13 / wgpu 30 / glyphon 0.12,
now workspace-pinned). `iota --gui [--font <family>] [--font-size
<px>]` wires it through the root binary next to `--debug` (GU-10);
`--gui --mode connect [--mirror]` works against a daemon. The CI
boundary check covers the new crate.

**GU-5 as landed — exported channel handle, not a callback.** Both
transport variants already funnel inbound messages through one
crossbeam channel, so the hook is
`ClientTransport::receiver_clone()` → `Client::inbound_receiver()`
plus a public `Client::apply_message()`. The GUI spawns a forwarder
thread that parks on the clone and posts each message to winit's
user-event queue; the loop thread applies it and repaints. This is a
*handoff*, not a tap — crossbeam receivers are MPMC, each message
reaches exactly one receiver — so once the forwarder starts, `tick`/
`drain`/`mirror` are off-limits; all blocking setup (connect, mirror,
the initial `edit`) happens before. `tick()`/`drain()` and the TUI are
untouched, as promised.

Corrections to the §4 sketch, discovered by building it:

- **Cache invalidation is a key comparison at lookup, not
  delta-driven eviction.** The cache keys each line by the span vector
  that shaped it; a lookup with a different vector is a miss. GC-0's
  numbers already showed compare-at-paint costs nothing measurable,
  and presence never has to be trusted. Growth is bounded by evicting
  entries far from the viewport (the read model owns the data; an
  evicted line reshapes in ~37 µs).
- **Colors bake in at shape time, not paint time.** glyphon couples
  per-glyph color to the shaping input, so "a table update alone
  invalidates nothing" holds only for *additive* updates — which is
  all the server emits today. The GUI tracks announced style ids and
  clears the shaped cache iff an update *redefines* one.
- **Lines never wrap** (`set_size` width `None`; paint bounds clip),
  which also makes resizes invalidation-free: only scale/font changes
  clear the cache.
- **The block caret paints under the glyphs, with the covered cluster
  repainted in the background color on top** — the terminal's
  reverse-video cursor, done with paint (§4 said "caret after text";
  a light block over a light glyph is unreadable). Bar and underline
  carets paint over the glyphs. Blink waits for GC-2's animation
  clock.
- Caret x, block-caret width, span-background extents, and mouse
  hit-testing all walk the shaped layout's glyph list (byte ranges +
  pixel extents) — never `column × cell_w` — so CJK and ligatures
  position identically for paint, caret, and click (GU-4/GU-7 held).

**GU-4 verified end-to-end, with real input.** Xwayland's XTEST lets
`xdotool` inject genuine keyboard and pointer events into the winit
X11 backend — the scripted-input door GC-0's Wayland-side attempt
(wtype) found closed. Live smoke, all against the release binary:
typed keys insert and render (in-process, cua config); a click at a
pixel inside ち's span in `"こんにちは世界"` placed the caret on that
char and painted a double-width block over the full glyph —
pixel → layout hit-test → wire char column → server caret →
layout caret-x, every hop through the one shaped layout. Socket +
`--mirror` against a live daemon verified the GU-5 path: renders
driven by the debug client arrive as wakes and repaint the GUI
unprompted. Status bar (message-else-status, TUI policy, with the
5-second message timeout as a `WaitUntil` deadline — no polling) and
syntax styling through the style table verified by screenshot.

**"Second multi-client server bug" — retracted (2026-08-14).** The
landing-day smoke reported `TextInput` silently dropped whenever a
second client was connected. Instrumented investigation the next day
(probes at the server's input arm, the Lua commit path, and every
`render_view` emission) proved the server correct at every hop: the
text commits, the acting client is sent the damaged-line delta, and
the mirror re-syncs with the P4-10 snapshot — in every topology tried
(sibling views and true mirrors, with and without highlighting,
in-process and socket, pre-registered and accept-path connections).
The report was a three-part harness artifact: (a) the `-f` file open
is an async load whose render splits per AL-2, desyncing the lockstep
debug client's *display* one render behind; (b) the pipe-fed smoke put
its refresh in the same chunk as the insert — violating the SR-6
sleep-interleaving rule — so every drain missed the in-flight render
by microseconds; (c) `:q` exited without a final drain, freezing the
stale frame into the log as false evidence. Remediation: the debug
client now drains and reprints before quitting; regression tests pin
`TextInput` under a second connection, and the full mirror-smoke shape
end-to-end; the `KNOWN-ISSUES.md` entry is withdrawn. GC-0's
style-replay gap, which the mirror smoke re-confirmed (the
late-joining GUI renders the mirrored buffer unstyled), stands. The
investigation also closed a real GC-1 hole found on the way: a
content-driven repaint that lost the surface (`get_current_texture`
non-success) silently skipped the frame without re-requesting a
redraw, which could freeze applied state off-screen; skips now
re-request.

Deferred, per plan: smooth scrolling, caret blink, vsync/pacing
(GC-2); IME candidate positioning + `arboard` clipboard + modal
prompt (GC-3); layout splits, hover wheel routing, full scale-factor
handling, `ViewInfo` titles (GC-4); AccessKit (GC-5). Kind-faithful
underline decorations (curl/dotted/dashed shaders) are unassigned
polish; every kind currently degrades to a plain line, as GU-1
sanctions.

### GC-2 record (2026-08-14)

Built to the §4 "Animation & pacing" shape, which was drafted the
same day and survived contact intact — the corrections below are
additions, not reversals. New: `anim.rs` (the interpolator and blink
phase math, pure over injected clocks, unit-tested per §6's recipe)
and `stats.rs` (the `IOTA_GUI_STATS` hook); `paint.rs` grew the
offset-aware visible-range and quad-clip helpers, also pure and
tested. `iota --gui --no-animate` wires GU-11's kill switch.

Measured on the dev host (RTX 2070 SUPER / Vulkan, niri, 60 Hz
display, 1896×2058 window ≈ the GC-0 grid, release build; X11
backend under Xwayland driven by xdotool XTEST input — the native
Wayland backend's numbers, gathered input-free via the mirror
topology, appear below):

| IOTA_GUI_STATS, µs p50 / p95        | animating       | quiescent   |
|-------------------------------------|-----------------|-------------|
| frame interval                      | 16625 / 16951   | — (event-driven) |
| prep (shape + scene + prepare)      | 725 / 3913      | 1025 / 19702 |
| surface acquire wait                | 15342 / 15905   | 41 / 16187  |

Readings. Animation locks to the display: interval p50 within 0.5 %
of the 16.67 ms refresh period with a tight p95 — redraw-after-
present paced by Fifo backpressure, no timer. The acquire asymmetry
is the `desired_maximum_frame_latency = 1` design working: during
animation the loop parks in `get_current_texture` until vsync (the
15.3 ms is the frame budget being *slept*, not spent), while a
quiescent typing echo acquires in ~40 µs — keystroke latency is
untouched by the pacing machinery. Prep p95 under animation is the
page-scroll frames reshaping a full new screen (GC-0's no-cache
number); p50 stays at sub-millisecond scene rebuild. Idle is
genuinely zero frames — a run with 8+ s of idle recorded no frame
outside its input bursts. Blink costs two repaints per second at
~72 µs prep (tiny scenes), and the measured quiescent interval p50
under blink was 499.4 ms — the deadline scheduler landing on the
500 ms flip. A mirror smoke (debug client driving `PageDown` over a
socket daemon) animated 31 frames at the same cadence from pushed
deltas alone — the one-observation-point design (`top_line` diff at
message apply) covers scrolls the window never initiated.
`--no-animate` under the same drive recorded zero animating frames.

The same mirror topology measured the **native Wayland backend**
(input-free, so GC-0's scripted-input limitation doesn't bite):
fullscreened under niri, 27 animating frames at interval p50/p95
16797/17516 µs — frame-callback throttling paces redraw-after-present
at refresh, same as Fifo backpressure on X11. Getting there surfaced
a finding worth its own paragraph: **an off-view Wayland surface
receives no frame callbacks, so `RedrawRequested` is never delivered
and the window paints nothing at all** — niri had tiled the test
window out of the workspace view (`tile_pos_in_workspace_view:
null`), and eleven pushed messages applied to the client cache
without a single frame. A trace probe confirmed the GU-5 wake path
delivered every message; only paint was withheld. This is the
event-driven design *succeeding* — an invisible window costs zero
frames, the cache stays current, and the queued redraw paints
present-day state the moment the compositor asks — but it took an
hour of believing GU-5 was broken on Wayland to see it, so it is
recorded here as behavior, not bug. One consequence to know: a
scroll that lands while off-view holds its full animation offset
(no frames means no decay ticks), so re-viewing the window replays
the settle from wherever it froze, dt-clamped. Harmless, and
arguably the right visual.

Corrections and accepted quirks:

- **Blink repaint convergence is a phase-index comparison**, not a
  timer callback: paint records the phase it drew; `about_to_wait`
  repaints iff the current phase differs, else sleeps to the flip.
  Spurious wakes re-derive the same conclusion — winit has no "timer
  X fired" identity, so state comparison is the race-free idiom (the
  same shape as the message-timeout handling it merged with).
- **A click mid-animation targets the settled grid**, not the pixels
  sliding under the pointer — the wire's `Mouse` row is
  viewport-relative and cannot express "one line above the top".
  Sub-200 ms exposure; Neovide shares the behavior. Accepted.
- **The dt clock resets across idle** (`last_frame = None`) so the
  first frame of a new animation ticks with dt 0 and paints the full
  offset; without this, the idle gap would count as elapsed decay
  and long-idle scrolls would start half-settled.
- Blink phase resets on primary-cursor *position* change observed in
  applied server state — one rule covers local echo and mirror moves;
  no client-side input tracking involved.
- macOS and Windows pacing untested, as §4 records; the strategy
  (Fifo + latency 1 + redraw-after-present) has no platform-specific
  code paths to diverge.

## 6. Testing

House pattern: pure layers headless, live smoke for the rest.

- **Pure and unit-testable:** key translation (winit → protocol, the
  `key.rs` twin); the cell-metrics mapping (pixel size + font metrics →
  Resize rows/cols, Layout cells → pixel rects); the scroll
  interpolator as a state machine (feed viewport states + clock ticks,
  assert offsets, clamp, settle); shaped-layout cache invalidation
  against synthetic `ViewDelta`s (damage precision — the wrong-line
  invalidation bug class); display-column conversion over the G4-2
  width rules.
- **Protocol:** GC-P regenerates goldens once (policy-compliant, armed
  digest updated); GC-1+ changes nothing on the wire, and the corpus
  enforces that.
- **Live smoke:** per-slice, TUI-style — type into a real window against
  a real daemon, `"+p` from a real system clipboard, an IME round trip,
  a mirror in a terminal alongside the GUI showing the same view.

## 7. Risks and open questions

- **wgpu driver matrix** (shortlist A and B both): software-rendering
  fallback story for GPU-less/broken-driver hosts — vello has
  `vello_cpu`/`vello_hybrid`, glyphon-over-wgpu has none; a CPU
  fallback may become a selection criterion at GC-0.
- **winit 0.31 IME churn:** the redesigned capability-negotiated IME
  API has sat in beta since 2025-11 with `set_ime_cursor_area` already
  deprecated on master. Pin stable 0.30 at spike time; revisit at GC-3.
- **Wayland popup positioning** gaps in winit affect future completion
  popups (Phase 8+), not v1 chrome.
- **Full-redraw cost:** damage-driven partial redraw of a text window
  may be unnecessary on GPU (Neovide full-redraws); GC-0 measures
  before any damage-rect machinery is built — the TS-7/AL-1 lesson.
- **Ecosystem rot:** §9 is a 2026-08 snapshot; every "active/stale"
  judgment there expires. GC-0 re-verifies before committing.
- **Client-local settings growth:** flags/env will pinch eventually
  (font per OS, ligature toggles). A client-side config story is
  deliberately unowned until it hurts.

## 8. Relationship to the freeze and to LSP

The frozen catalog needs **no GUI-motivated additions**: rendering,
input, layout, prompts, and clipboard all have sufficient wire surface
today, which is itself the payoff of Rules 1–5 (the protocol was
designed against two real clients before freezing). The two changes
this document makes are a *widening with a deadline* (GU-1) and a
*retirement* (GU-2). L-2's trigger — "revisit when a client capability
actually needs client-side diagnostic data" — is unchanged: a GUI that
wants gutter signs or a diagnostics panel beyond server paint is the
moment `DiagnosticsUpdate` gets designed, additively, against a real
renderer. Nothing here front-runs that.

## 9. Ecosystem record (2026-08 snapshot — expires)

**Re-verified 2026-08-13 at GC-0** (crates.io + upstream manifests):
winit 0.30.13 stable, 0.31 still beta (beta.2, 2025-11 — the §7 IME
churn warning stands; both spikes pinned 0.30.13). glyphon 0.12.0
(wgpu **30**, cosmic-text 0.19); vello 0.9.0 (wgpu **29**, deliberately
held back between releases) — the two stacks currently cannot share a
wgpu device, only a winit loop; each spike was its own binary, so this
cost nothing, but it is the version-treadmill split in miniature.
vello_cpu/vello_hybrid 0.2.0 shipped 2026-08-07 — the CPU-fallback
story on the B side is real and the most actively released part of the
project. cosmic-text 0.19 grew text-decoration attrs (underline/
strikethrough now expressible in-shaping on the A side too). All four
projects actively maintained; glyphon's git tags lag its crates.io
releases (hygiene, not abandonment). arboard 3.6.1 (~1 yr old, repo
active). parley 0.11's compose/IME + cursor-geometry API confirmed
present.

Primary-sourced survey, 2026-08-07..10. Full detail lives in the
exploration conversation; this section records what the decisions above
lean on.

**Shortlist A — winit + wgpu + glyphon (cosmic-text).** All stable,
versioned, actively maintained (cosmic-text 0.19.0, 2026-04; multi-org
maintainership). Glyphon supplies the wgpu glyph-atlas layer. cosmic-
text's high-level `Editor` owns cursor/undo state and must be avoided
(server owns state); its low-level `Buffer`/`Attrs` layer fits the span
model. No built-in damage tracking or accessibility — GU-8/GU-9 own
those.

**Shortlist B — winit + vello + parley.** Linebender stack, very
active, everything pre-1.0; vello self-describes alpha. Parley is the
only Rust crate with editing-grade text primitives (compose API for
IME, cursor geometry, `PlainEditor` to crib from, not adopt). Momentum
is real: bevy migrated from cosmic-text to parley (2026-02, citing
performance and integration), floem runs on parley.

**Shaping convergence:** cosmic-text and parley both shape through
HarfRust/skrifa (cosmic-text switched 2025-09) — the A/B choice is
about the integration layer, not text quality.

**Declined**, one line each, as of this snapshot:

- **gpui** (Apache-2.0): consuming it means tracking Zed's monorepo at
  git HEAD with advertised breaking changes; the one thin-client
  precedent (helix-gpui) dead since 2024.
- **iced** (MIT): GPU backend has no damage tracking, open unresolved
  `text_editor` CPU issue (#2477), AccessKit unmerged upstream for six
  years (System76-fork only).
- **egui** (MIT/Apache): best quick-prototype option and its
  `LayoutJob` maps well to spans, but ligature shaping is weeks old,
  bidi and color emoji absent, immediate-mode cost on large styled
  files unmeasured. Kept in mind for GC-0 scaffolding only.
- **slint** (GPL-3.0-only linkable with AGPL-3.0-or-later via the
  mutual §13 permissions — verified against both license texts): fit,
  not license — declarative property-graph model suits forms, not
  server-pushed span streams; zero editor precedent.
- **floem** (MIT): Lapce and floem both visibly decelerating mid-2026;
  no accessibility; crates.io 18 months stale.
- **makepad** (MIT): opinionated full framework whose state model
  fights a thin client; accessibility a no-op stub; nothing published
  in 15 months.

**Precedent notes (Neovide, at 0.16.2 / 2026-04):** winit + glutin +
skia-safe (not wgpu — an 18-month wgpu replacement was shelved
unmerged in 2024); smooth scroll and cursor trails are client-side
spring interpolation over discrete grid states; preedit support took
2.5 years because Neovim had no API for it (the GU-3 counter-design);
measured latency dominated by compositor/vsync, not app logic.
skia-safe was not shortlisted here: the C++ build dependency is heavy
(and hostile to Nix-managed dev environments), and the Rust-native
stacks have since closed the text-quality gap.
