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
| GU-12 | **The GUI answers `Prompt` as a deferred response, through a new public `Client::respond(id, response)`** — additive, no wire change; the TUI is untouched. The GUI intercepts `FromServer::Request { Prompt }` *before* `apply_message` (which would auto-decline through the P4-23 default), holds it as overlay state, and sends `ClientResponse::Prompt` when the user accepts or cancels. | The `on_prompt` hook is a synchronous callback: the TUI blocks its poll loop inside it (`modal_prompt`), which works because crossterm keeps delivering events to that nested loop. The GUI structurally cannot block — the keys that would answer the prompt arrive as winit events on the very loop the handler would block, so a synchronous handler can never observe them. Deferral is the only shape that fits a callback-driven loop; `respond` is the one missing primitive (GU-5's playbook: the client library grows the smallest additive hook the new client's loop model needs). A side benefit the TUI can't have: server pushes keep applying and painting under a live GUI prompt instead of queueing in the transport. |
| GU-13 | **The accessibility tree exposes the read model, not the document** (2026-08-20, GC-5). The AccessKit tree is built from the sparse viewport-scoped `ViewState` line cache: one text container per layout window, one text run per visible cached line, the primary caret as the text selection. No new wire surface — a "fetch the whole document for the AT" request is declined for v1, and AT-initiated actions are declined with it (read-only tree; a no-op action handler is sanctioned by the trait contract). | The client's honest knowledge *is* the viewport — exposing exactly that matches the thin-client architecture and the terminal-screen-reader precedent (a TUI user's AT reads the terminal screen, which holds the same lines). A full-document a11y surface is an L-2-class trigger: designed additively when a real AT workflow demands it (the §8 rule), never front-run. Primary-caret-only follows from GU-11's identity argument — the cursor set is positional and AT-SPI's caret model is single. |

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

### Text input depth (GC-3 shape)

Drafted 2026-08-14 before the GC-3 code, per the standing doc-first
discipline; the GC-3 record below corrects it with as-builts.

**Inline preedit.** GC-1 carried the spike's overlay: composition
text painted *over* the document at the caret, with document glyphs
past the caret bleeding through the backdrop (the recorded GC-3
item — glyphs render after under-quads, so no backdrop can cover
them). GC-3 replaces the overlay with a real splice: while
composition is live, the caret line shapes from a **synthetic span
vector** — the document spans split at the caret byte, the preedit
text as its own span carrying a client-local style (backdrop bg +
underline), the tail following after it. Everything downstream
works unchanged over the synthetic buffer — span background and
decoration quads, caret x, cluster math, GU-7's one-layout
invariant — and the tail shifts right the way real composition
should. The pseudo-span never claims a palette entry: the splice
returns spans with ids indexing a side table of styles, and shaping
resolves through that closure. Cost: one reshape per preedit change
(~37 µs, GC-0's number), cached until the preedit, the line's
spans, or the font change. The splice math is pure and
unit-tested.

**Preedit cursor.** winit 0.30's `Ime::Preedit(text, cursor)`
carries byte offsets `Some((begin, end))`: the caret paints as a
bar at `begin` inside the composition, solid (blink suppressed —
the composition caret supersedes the document caret visually, and
the server's caret sits at the insertion point under it);
`begin != end` marks the converter's active segment, painted with a
brighter backdrop (its style also carries `UnderlineKind::Double`,
so the segment upgrades for free if kind-faithful decorations ever
land — today every kind degrades to a plain line, which would make
an underline-only distinction invisible); `None` hides the caret
entirely. Multi-cursor:
preedit renders at the primary caret only; commit lands wherever
the server's `TextInput` semantics puts it. Clicks are ignored
while composing — the synthetic layout's columns don't map to
document columns, and ending a composition from the app is not
portable winit surface.

**Candidate positioning.** `set_ime_cursor_area(position, size)`
with the composition caret's rect (x/y through the shaped layout,
GU-4; cluster advance × line height), called from paint and
deduplicated against the last-sent rect so animation frames don't
spam the compositor. The rect tracks whichever caret owns input —
document or prompt. X11 honors position only (winit-documented);
accepted.

**Clipboard (GU-10 realized).** `arboard::Clipboard::new()` at GUI
startup; on failure the handlers stay unregistered and the P4-23
decline defaults stand. The handlers hang off the existing
`on_clipboard_read`/`on_clipboard_write` hooks and run
synchronously on the loop thread inside `apply_message` — which is
winit's main thread, exactly where macOS requires clipboard calls;
both directions are user-initiated (a yank, a paste), so a
milliseconds-scale read blocking the loop is acceptable and
invisible. Register mapping: `Some("*")` → the PRIMARY selection on
Linux (arboard's `LinuxClipboardKind`; a capability neither OSC 52
nor the debug slot could offer), everything else (`Some("+")`,
`None`, unknown names) → the system clipboard — which also matches
vim's own `"*`≡`"+` equivalence on non-X11 platforms. A failed read
answers `None` (unavailable); a failed write logs and moves on (the
wire `Ack`s regardless — P4-22 made the ack vestigial). Recorded
quirk: on Linux without a clipboard manager, contents die with the
process — arboard holds them only while the `Clipboard` lives,
ours for the app's lifetime.

**The modal prompt** (GU-12 for why it must be deferred). Overlay
state, not a nested loop: intercepted `Prompt` requests queue FIFO
(defensive — one command per client prompts at a time in
practice), the front one owns input. Paint: a centered box of
chrome quads over everything — message line, input line, bar
caret — in the status-bar palette. Editing is the TUI's G4-7 set
plus a real caret, since the GUI draws one: chars insert at the
caret, `Left`/`Right`/`Home`/`End` move it, `Backspace`/`Delete`
edit around it, `C-u` clears, `Enter` accepts (an empty answer is
`Some("")`, distinct from cancel — TUI parity), `Esc`/`C-g`
cancels; the request's `default` prefills with the caret at the
end. The line-editing state machine is a pure, unit-tested,
GUI-local type: the TUI's `PromptLine` is append-only and
crossterm-typed, and a shared home for a richer one would couple
the clients through `iota-client` for a ~60-line state machine —
recorded, not planned. While a prompt is live, keyboard and IME
input route to it (preedit splices into the input at its caret
through the same splice helper), document-targeted mouse input is
ignored, and server pushes keep applying and painting underneath —
the deferred design's structural payoff over the TUI's queue-
while-blocked. Window close with a live prompt answers `None`
before goodbye, so the server's awaiting command resolves as
cancelled instead of dying with the connection.

**winit 0.31 (the §7 revisit, resolved).** Stay pinned on 0.30:
§9's re-verification one day before this slice (2026-08-13) found
0.31 still in beta with the IME API mid-redesign
(`set_ime_cursor_area` already deprecated on master), and nothing
GC-3 needs is 0.31-only. Revisit when 0.31 ships stable; the
migration is contained in `lib.rs`'s IME arm plus this section.

### Layout & mouse (GC-4 shape)

Drafted 2026-08-20 before the GC-4 code; the GC-4 record below
corrects it with as-builts. The semantics were all decided in the
TUI slices — G3-6 (per-window painting), G4-4 (click-to-caret),
G4-6 (hover wheel routing), G5-3 (buffer identity as client
policy) — so this slice is a port from cell space to pixel space;
the TUI's `render.rs`/`mouse.rs` are the reference reading, and
where behavior is a judgment call the TUI's call stands.

**Split rects.** Once a `Layout` is cached and non-empty it is
authoritative: every window paints into its cell rect mapped to
pixels (`x·cell_w`, `y·line_h` — the GU-4 mapping, exact for
monospace), clamped to the drawable area (a resize racing an
in-flight `LayoutUpdate` can hand back rects the surface no longer
covers; clamp, never trust). Before the first `LayoutUpdate` the
primary view paints full-frame, unchanged. Per-window status rows
appear only in a real split (`windows.len() >= 2`, vim's
`laststatus=1`) — this mirrors a server contract, not taste: a
never-split connection's viewport is stamped at full drawable
height, so a solo status row would cover the last text line. The
row paints the view's basename (or `[scratch]`) over a chrome
quad, focused window distinguished by a brighter quad (the GUI's
analog of the TUI's reversed video); the global message/status row
stays at the window bottom, below the layout area. A window named
by the layout before its first `ViewSnapshot` paints background
only. Every per-window content quad and glyph clips to that
window's text rect — a line sliding mid-animation must not bleed
into a neighbor — which needs full-rect quad clipping (today's
clippers only cut bottom and left/right).

**Cache identity.** The shaped-line cache key widens from `line`
to `(view, line)` — with one view per frame the collision was
unreachable; with two windows over different buffers it is
immediate. Eviction anchors on every painted window's viewport,
and entries for views no window shows any longer age out the same
way. Window status labels shape into their own small per-window
cache, keyed by label text.

**Carets.** Only the layout-focused window paints carets — G3-6's
call (the TUI's hardware cursor can only sit in one window, and it
chose to show none elsewhere; the GUI could paint ghosts but
parity wins until someone asks). OS-window focus keeps its
existing, separate meaning (blink gate, caret alpha). Blink phase
and composition targeting already follow `layout.focused` through
`primary_view()`.

**Scroll animation per view.** The GC-2 interpolator becomes a map
keyed by `ViewId`: the observation point diffs every
layout-visible view's `top_line` across each applied message (the
same one-rule design — local wheel, snapshot re-sync, and
mirror-driven scrolls all feed it), each view animating its own
offset. Keying by view rather than window is deliberate: two
windows showing one view share a `top_line`, so they *should*
share an offset; and the pre-layout fallback path needs no special
case. Views that leave the layout drop their interpolator.

**Click-to-caret across splits.** Pixel hit-test against the
layout's window rects (the whole rect, per-window status row
included — matching the TUI's `window_at`); the status row itself
then swallows the click (G3-6: dropped, not forwarded). Row is
window-relative against the window's text height; column resolves
through the clicked line's shaped layout exactly as GC-1 built it,
with x taken relative to the window's pixel origin. The wire's
`MouseEvent.view` names the clicked window's view, so
focus-follows-click stays server-side Lua policy (G4-4) — the
client never flips focus itself. The prompt-modal and
mid-composition guards stand.

**Hover wheel routing (G4-6).** The wheel scrolls the window under
the pointer, using that window's own `top_line` — falling back to
the focused view when no layout is cached or the pointer sits
outside every window. Focus never changes (hover ≠ click). The
GUI's fractional-delta accumulator resets when the hovered view
changes: a touchpad's carried remainder belongs to the window that
accumulated it.

**Scale-factor changes, full treatment.** GC-1's basic handler
re-derives font size and metrics and drops the shaped caches; what
it leaves wrong is the surface: it waits for the follow-up
`Resized` to reconfigure, so the grid re-report computes against
the *old* physical size with the *new* metrics. Full treatment
reconfigures from the window's actual inner size at the
scale-change point, then re-reports — plus the caches GC-3/GC-4
added (label cache, IME-rect dedup) invalidate alongside the rest.
Verified live at a forced scale, as GC-0 did for the spikes.

**`ViewInfo` titles (G5-3 realized).** The OS window title tracks
the focused view: `{basename} — iota`, `[scratch] — iota` for
pathless views — the same basename policy as the per-window status
rows, applied at the other display site. Deduplicated against the
last-set title; re-derived after every applied message batch (a
string compare — `set_title` is the expensive call, not the
derivation).

**Declined for this slice, recorded:** the G4-3 line-number gutter
is a TUI feature the GUI has never had — a real parity gap, but
not a GC-4 deliverable; it touches caret x, click math, and text
origins everywhere, and deserves its own small slice. Drag
selection, middle/right buttons, and window borders beyond the
status rows stay v1-dropped exactly as the TUI dropped them.

### Accessibility (GC-5 shape)

Drafted 2026-08-20 before the GC-5 code, per the standing doc-first
discipline; the GC-5 record below corrects it with as-builts. GU-9
recorded the seam in 2026-08; this section is the design against the
stack as it exists today.

**Stack, re-verified 2026-08-20 (the §9 expiry rule).** `accesskit`
0.24.1 + `accesskit_winit` 0.33.2. The winit adapter has tracked the
0.30 line its whole life (`^0.30.5`, never moved to 0.31-beta), so it
pairs with the pinned 0.30.13 as-is. The tree API is the post-2025
shape — plain mutable `Node::new(Role)` (`NodeBuilder` and
`NodeClassSet` are gone), `TreeUpdate { nodes, tree, tree_id, focus }`
with the 0.23-era `tree_id: TreeId::ROOT`, `Role::TextRun` (né
`InlineTextBox`), `word_starts` (not `word_lengths`) — most published
examples predate one rename or another and no longer compile. egui's
`accesskit_text.rs`, pinned to the same 0.24.1, is the working
text-run reference; AccessKit's own examples contain no text runs at
all. Integration is proxy-shaped: the adapter posts its events
(initial-tree request, action requests, deactivation) through winit's
user-event channel — the same door GU-5's forwarder uses — and its
`process_event` must see every window event before the app handles
it. Two hard constraints: the adapter must exist before the window is
first visible (enforced by panic — window creation changes to
`.with_visible(false)` → adapter → `set_visible(true)`), and with the
proxy constructor every `update_if_active` must carry a **full
tree** — which a viewport-sized tree (GU-13) makes cheap.

**Tree shape.** Root `Window` node → one `MultilineTextInput` per
layout window (bounds = the window's text rect from the same
`WinRect`s paint, click, and wheel read; label = the GC-4 basename
policy at its third display site) → one `TextRun` per visible cached
line, chunked at 255 characters (egui's cap — `word_starts` indexes
in `u8`) and linked `previous/next_on_line`. Run values carry the
line text plus a trailing `\n` counted as one character (the
AccessKit hard-break contract; whether the buffer's true last line
has one is unknowable from the read model — accepted). The character
unit is the Unicode scalar — the wire's char-column unit
(`byte_of_char_column`) — so the caret maps with no second unit
system: `set_text_selection` on the focused window's container,
anchor = focus = (the run holding the primary cursor, its index
within the chunk). Primary caret only: AT-SPI's caret model is
single and the cursor set is identity-free (GU-11's argument, third
appearance). `character_positions`/`character_widths` read off the
shaped layout in one pass — GU-7's one-layout invariant now covers
paint, hit-test, caret, and the AT; RTL runs get value-correct but
geometry-approximate positions, recorded and accepted for v1.
Chrome: the status/message row is a `Label` marked live-polite, so
transient messages announce; the prompt overlay is a `Dialog`
holding a single-run `TextInput` whose selection tracks the prompt
caret (coarse bounds accepted — value, selection, and focus are what
an AT reads there), and a live prompt owns `TreeUpdate.focus`
exactly as it owns the keyboard (GU-12). A cursor scrolled out of
the cached viewport drops the selection until it returns; preedit
stays out of the tree (GU-3: composition is client chrome, committed
text is state).

**Update discipline.** Apply-driven, not paint-driven: one push site
after every applied server message (where redraw, title, and blink
already hang), plus the prompt edges, resize/scale, and the
adapter's initial-tree request. Everything funnels through
`update_if_active(|| build(...))`, so a session with no AT pays one
never-invoked closure per message. Building from apply rather than
paint keeps the tree current for an off-view Wayland window (the
GC-2 finding: no frame callbacks, no paint — and AT users are
exactly who read windows they can't see); shaped buffers are ensured
on demand into the same `LineCache`, so the work is shared with the
next paint, not duplicated. Bounds are settled-grid positions —
animation offsets are presentation and never reach the AT — and
node ids are pure functions of (window, line, chunk), so identity
is stable across scrolls and full-tree pushes.

**Actions: read-only v1 (GU-13).** The no-op handler is
contract-sanctioned ("if the requested action is not supported, this
method must do nothing"), and read-out provably rides tree diffing
alone — the AT-SPI backend emits CaretMoved by comparing consecutive
selection states, never from actions. So an AT reads structure,
text, and caret motion; AT-initiated caret moves and clicks no-op.
`SetTextSelection` → the existing `Mouse` path is the obvious future
mapping, recorded not planned (the GU-11 pattern).

**Verification.** The pure half: tree-builder unit tests (chunking,
id stability, selection mapping, the trailing-`\n` character math,
prompt focus routing, the cursor-off-viewport drop). The live half
is unprecedented territory — AccessKit's own CI never stands up real
AT-SPI (its unix adapter ships zero tests) — so the smoke builds the
harness on the §6 discipline: private Xvfb + private
`dbus-run-session`, `at-spi-bus-launcher`/`at-spi2-registryd` from
nixpkgs, the documented `busctl … IsEnabled true` flip (the adapter
activates lazily on that property), then a `pyatspi` walker
asserting document text, a caret offset tracking driven cursor
motion, and split structure. One recorded footgun shapes the smoke:
an unreachable session bus no-ops the entire adapter silently, so
the harness must assert presence positively — a missing tree is a
failed smoke, never a skipped one. Wayland's Component-interface
bounds are meaningless platform-wide (a Wayland app cannot learn its
own window's screen position — upstream-admitted); X11 gets real
coordinates through the adapter's own event processing. v1 ships
without a Wayland-bounds story, like every shipping AccessKit app.

## 5. Slice plan

| Slice | Status | Delivers |
|-------|--------|----------|
| **GC-P** | **Landed 2026-08-11** | GU-1's `Style` widening end-to-end: protocol types, (2, 0) bump, golden regeneration (33 → 34 pins — a new pin covers the widened vocabulary), TUI mapping, Lua style-group tables gain the optional keys (additive: `underline` takes `true` or a kind string, plus `underline_color`/`strikethrough`). GU-2's DESIGN §6.3 edit rode along. No GUI code. **As-built:** ratatui 0.29's cell model carries no underline *kind*, so the TUI degrades every kind to plain underline — color and strikethrough map fully (`underline-color` is a default ratatui feature); TUI undercurl waits on ratatui, not on iota. The debug client, writing raw SGR, renders the variants for real (`4:3`/`4:4`/`4:5`, `21`, `9`, `58;2` underline color) — variant-capable terminals show true squiggles through it. The "LSP severity groups adopt undercurl" deliverable folded forward into LS-3, which had not yet been built: LS-3 defines `iota.lsp.diagnostic_groups` against the widened vocabulary from day one instead of being retouched. |
| GC-0 | **Landed 2026-08-13** (pulled forward) | The stack spike, built twice as designed: `spikes/gc0-a` (glyphon) and `spikes/gc0-b` (vello/parley), ~600 lines each over `iota-client` against a live `--mode daemon` socket — same harness, benches, and measurement boundary. Exit criteria all exercised except live IME (no IME daemon on the dev host; both spikes wire the preedit overlay + `TextInput` commit path, real composition deferred to GC-3). **Decision: shortlist A — winit + wgpu + glyphon — builds GC-1.** Numbers and rationale in the GC-0 record below. |
| GC-1 | **Landed 2026-08-14** | `iota-gui` walking skeleton on the chosen stack: window, snapshot/delta paint, key translation, resize reporting, status line, quit — debug-client parity through the real protocol. Verifies the GU-4 mouse display-column convention end-to-end. GU-5's wake hook lands here. **As-built:** all delivered, plus wheel scroll, CursorStyle shapes, decoration painting (kinds degrade to plain line), and the spike's preedit overlay carried forward; details and the §4 corrections in the GC-1 record below. A suspected second multi-client server bug (`TextInput` dropped) was filed at landing and **retracted 2026-08-14 after investigation** — a smoke-harness display artifact, not a server fault; see the record's correction. |
| GC-2 | **Landed 2026-08-14** | Animation & pacing: scroll interpolation, caret blink (GU-11), event-driven redraw discipline, vsync strategy — measured against the §6.5 budgets. **As-built:** all delivered per the §4 "Animation & pacing" shape, plus `--no-animate` and the `IOTA_GUI_STATS` hook; numbers and corrections in the GC-2 record below. |
| GC-3 | **Landed 2026-08-14** | Text input depth: IME preedit overlay + candidate positioning (GU-3), `arboard` clipboard both directions, the modal `Prompt` overlay. **As-built:** all delivered per the §4 "Text input depth" shape (drafted the same day, survived intact) — inline preedit via span splice, `Client::respond` (GU-12), `"*"`→PRIMARY register mapping. Live-verified with a real fcitx5/anthy IME (commit + candidate positioning); details, the found-and-fixed GC-1 render-state bug, and the preedit-event verification matrix in the GC-3 record below. |
| GC-4 | **Landed 2026-08-20** | Layout & mouse: split rects, click-to-caret, hover wheel routing, scale-factor changes, `ViewInfo` titles. **As-built:** all delivered per the §4 "Layout & mouse" shape (drafted the same day, survived intact) — per-window painting off the cached `Layout`, `(view, line)` cache keying, per-view scroll interpolators, hover wheel routing with accumulator ownership, OS titles. First slice smoked entirely on the §6 headless Xvfb discipline; evidence, the shared-buffer `:e` observation, and the scale-event verification gap in the GC-4 record below. |
| GC-5 | **Landed 2026-08-20** | AccessKit tree over the line cache + cursors (GU-9). **As-built:** all delivered per the §4 "Accessibility" shape (drafted the same day, survived intact) — accesskit 0.24.1 / accesskit_winit 0.33.2 against the pinned winit 0.30, a pure `access.rs` tree builder (viewport-honest per GU-13), apply-driven full-tree pushes, read-only v1. One upstream semantic caught live (a `Label`'s accessible name resolves from `value`, not `label`); the headless AT-SPI harness — private Xvfb + private session bus + `pyatspi`, unprecedented upstream — verified document text, exact caret offsets, `object:text-caret-moved` events, split structure, the prompt dialog, and the live status label. Details in the GC-5 record below. |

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

### GC-3 record (2026-08-14)

Built to the §4 "Text input depth" shape, drafted the same day; it
survived contact intact — everything below is addition, not reversal.
New: `prompt.rs` (the `PromptInput` line-editing state machine, pure
over protocol `KeyEvent`s and unit-tested; `PromptOverlay` state) and
`clipboard.rs` (arboard behind the P4-23 hooks); `paint.rs` grew the
splice machinery (`SplicedLine`, `splice_preedit`,
`preedit_caret_byte`, `clip_quad_h`), all pure and tested, including
non-boundary-cursor snapping and reversed-range normalization.
`iota-client` grew `Client::respond` (GU-12) — fourteen lines,
TUI untouched. `arboard` rides `default-features = false` +
`wayland-data-control`: the image stack stays out of the build.

**A real GC-1 bug, found by the first big over-text quad.** glyphon's
`render` binds its own pipeline, bind groups, and vertex buffer and
restores nothing — and the GC-1 pass drew the over-text quad range
immediately after it with no re-bind. Every over-text quad since GC-1
(decorations, bar carets) has actually drawn a slice of *glyphon's
glyph vertices* — visually a no-op (re-drawing glyphs already on
screen), which is why nothing ever looked wrong. The prompt box was
the first over-text content large enough to visibly not appear. The
quad state is now re-set after every text draw. Diagnosed at the
boundary per the house rule: pixel-sampling the smoke screenshot
(backdrop exactly un-dimmed window BG) separated "quads not drawn"
from every state-side theory.

**Live smoke** (X11 backend under Xwayland, xdotool XTEST, cua
config, release build):

- *Prompt round trip:* `C-o` → overlay (dim + box + message + input +
  bar caret, verified by pixel sample: backdrop = window BG through
  0.35 black, box = the exact `PROMPT_BG` bytes); typed `opened.txt`
  echoes in the input with the caret tracking; `Enter` opens the file
  (content rendered); `Esc` cancels a second prompt, discarding its
  input without touching the document.
- *Clipboard, both directions, against a real X clipboard:* external
  `xclip` content pasted via `C-v` (`ClipboardRead` → arboard), then
  `C-a C-x` cut the buffer and external `xclip -o` read back exactly
  the merged text (`ClipboardWrite` → arboard). The strongest
  available assertion — an external process on each end.
- *Live IME, for real this time* (GC-0/GC-1 had no IME daemon): an
  ephemeral fcitx5 + anthy from nixpkgs, run as an XIM server against
  the Xwayland display. Composition keys are consumed by the IME (the
  key trace shows presses vanishing into the grab), `Enter` commits —
  `Ime::Commit("あいうえお")` in the trace, the CJK text rendered at
  the caret through the ordinary `TextInput` path (GU-3 end-to-end).
  **Candidate positioning verified numerically:** fcitx's input
  window sat at (80, 10) — the caret rect after five 16 px CJK
  advances, fed through `set_ime_cursor_area`.

**Preedit-event verification matrix**, recorded honestly: app-side
`Ime::Preedit` events — the input to the inline splice rendering —
could not be produced live on this host. X11's XIM negotiated the
IME-drawn preedit style (fcitx renders its own composition window;
the app sees only the final commit), and the Wayland IM path is not
scriptable: wtype's virtual-keyboard events reach neither winit
(GC-0's finding) nor fcitx's input-method keyboard grab. The splice
layer is covered by unit tests (span cuts, style tables, active
segment, caret mapping, tail shift) and the commit/candidate halves
are live-verified above; the first human at a keyboard under a
Wayland IME session closes the gap. (A brief attempt fullscreened
the GUI over the operator's live session and caught their real
keystrokes — aborted and cleaned up; scripted Wayland-IME smoke is
recorded as not worth another try until the compositor grows a
drivable path.)

Corrections and accepted quirks:

- Input tracing (`log::trace!` on `KeyboardInput` and every `Ime`
  variant) stays in: it converted two hours of focus-flake theories
  into wire-level facts twice in one session — first proving delivery
  (keys arrive, XSendEvent drops were the xdotool/focus dance of the
  GC-2 recipe, not code), then proving the IME grab (presses absent
  from the trace *because* composed).
- Empty prompt accept sends `Some("")` and the base package's `edit`
  quietly re-opens nothing visible — no message. Server-side
  behavior, noted for the base package's polish list, not a GC-3
  item.
- A prompt queued while a composition targets the document leaves
  `preedit_shaped` stale but unread (the prompt gates it); it clears
  with the prompt. Not a bug, recorded as intent.
- The secondary-caret path on a composition line paints shape-styled
  quads but skips the block cluster overlay (the spliced text is not
  the document text); composition-window multi-cursor fidelity is
  not worth the text-mismatch complexity.

### GC-4 record (2026-08-20)

Built to the §4 "Layout & mouse" shape, drafted the same day; it
survived contact intact — everything below is addition, not
reversal. `paint.rs` grew the layout resolution (`WinRect`,
`layout_win_rects`, `win_at` — one struct read by paint, click, and
wheel so the three can never disagree), full-rect quad clipping
(`clip_quad_rect`, replacing the bottom-only clipper), and the
`basename_label` policy shared by the per-window rows and the OS
title; the shaped-line cache keys on `(view, line)` with
multi-anchor eviction. `lib.rs`'s paint runs per window off the
resolved rects; the GC-2 interpolator became a per-`ViewId` map fed
by a per-view `top_line` diff at the same single observation point
(views leaving the layout drop their interpolator; new views start
at rest); per-window labels shape into their own id-keyed cache;
`ScrollAnim::snap` died (clearing the map is the snap). The focused
row's chrome is `0x4C6A92` against the unfocused rows' `STATUS_BG`.

**First slice smoked entirely under the §6 headless discipline** —
private Xvfb, real NVIDIA Vulkan, xdotool, vim config, release
binary; the live session was never touched. Evidence:

- *Split rects + labels:* `:vsplit` paints two side-by-side windows,
  each with its own status row (basename labels), the focused row at
  the exact `0x4C6A92` bytes, global message row full-width below.
  `:q` collapsing back to a solo window (no per-window row, full-rect
  text) exercised layout shrink and label-cache eviction.
- *Click-to-caret across splits:* a click at row 5 × char 6 of the
  unfocused right window placed the block caret on exactly that
  character (top_line 43 + 5 → "beta line 49", the `i`), and focus
  followed via the server's `mouse_click` policy — pixel-verified by
  the label rows swapping colors. The client never flipped focus
  itself.
- *Hover wheel routing:* five notches over the unfocused left window
  scrolled it five lines while the right half of the screenshot
  changed by zero pixels and focus stayed put. The scroll animated
  through that view's own interpolator — 25 animating frames in the
  `IOTA_GUI_STATS` log for a window that was never focused. Frame
  *intervals* on Xvfb are meaningless (no real vsync — the §6
  pacing exception, met as predicted); prep p50 129 µs animating /
  328 µs quiescent with the split scene, inside the GC-0 envelope.
- *Titles (G5-3):* `alpha.txt — iota` at open, unchanged across
  `:vsplit`, `beta.txt — iota` after `:e beta.txt`, tracked through
  the focus-follows-click swap. Deduped against `set_title` spam.
- *Scale factor:* startup at `WINIT_X11_SCALE_FACTOR=2` doubles the
  cell metrics (19.27×40 px, font 32) and the physical size
  (2400×1600) with the reported grid identical at 124×39 — GU-4's
  mapping holds under scale — and glyphs shape at 32 px (crisp, not
  upscaled).

**Verification gap, recorded honestly (the GC-3 pattern):** a
*mid-run* `ScaleFactorChanged` could not be produced on this host —
neither an `xrdb` `Xft.dpi` merge nor `xrandr --dpi` against Xvfb
made winit deliver the event, so the full-treatment arm (rescale +
immediate surface reconfigure from the actual inner size + cache
drops + re-report) has run only in pieces: the rescale math at
startup-scale-2, the reconfigure+report on every resize. The arm
itself first runs live on a real mixed-DPI monitor move.

**Server-side observation, not a GC-4 item:** iota's `edit` loads
into the focused view's *buffer* wholesale (`apply_load`: delete-all
+ insert-all in one undo node, path adopted on the buffer), and
`:vsplit` shares the buffer between views — so `:e` in one split
flips *both* windows to the new file, and the passive view's caret
rides insertion gravity to EOF with its viewport following (the
smoke's right window at top_line 43 was three subsystems — mark
remap, viewport follow, layout push — composing correctly, rendered
faithfully). Consequence: two windows over two different buffers is
not reachable from today's base/vim command set; vim parity
(`:e` allocating a fresh buffer) is server-package polish, filed for
the vim package's list, and the GUI needs no change when it lands —
the wire already carries per-view everything.

Corrections and accepted quirks:

- A wheel's fractional accumulator is forfeited on hover moves
  between windows, per the shape; the reset keys on the *view*, not
  the window id, matching the interpolator's keying.
- A layout window naming a view with no cached `ViewState` yet
  paints background only (the TUI's rule); its label waits too.
- Two windows showing one view would both match `layout.focused`
  and both paint carets — same-view mirroring inside one layout is
  server-reachable only via future commands, and shared-offset
  animation (keyed by view) is exactly right for it, so recorded as
  intent, not hazard.

### GC-5 record (2026-08-20)

Built to the §4 "Accessibility" shape, drafted the same day; it
survived contact intact — everything below is addition, not
reversal. New: `access.rs` (the pure tree builder — chunking, id
packing, caret mapping, focus routing — unit-tested per §6's
recipe, twelve tests) and `paint.rs`'s `char_geometry` (per-char
positions/advances in one walk over the shaped layout, glyph
extents distributed evenly across a cluster's characters).
`lib.rs` wiring: the adapter's events ride the GU-5 user-event
door (`UserEvent::Access` + a `From` impl), window creation went
`.with_visible(false)` → adapter → `set_visible(true)` (the
upstream panic-enforced ordering), `process_event` leads
`window_event`, and `push_access_tree` hangs off apply, the prompt
edges, prompt-local IME commits, resize/scale, the message-timeout
clear, and `InitialTreeRequested`. Dependencies landed exactly as
§9 records them; the closure-only cost model held — the assembly
runs inside `update_if_active` and an AT-less session never
invokes it.

**One real bug, found because the harness asserts content, not
presence: a `Label`'s accessible name resolves from `value`, not
`label`.** `accesskit_consumer`'s `label_comes_from_value` is true
exactly for `Role::Label` — `label` on other roles means "labelled
by this string", but a label *is* its text. The status node set
`label`, so AT-SPI read its name as empty; every other node
worked (dialogs, text inputs, and the window resolve from
`label`). Switched to `set_value`, pinned by the builder test.

**The headless AT-SPI smoke — no upstream precedent, and it
works.** The harness: private Xvfb, a private `dbus-daemon
--session`, `at-spi-bus-launcher --launch-immediately` +
`at-spi2-registryd` (nixpkgs at-spi2-core), the documented
`IsEnabled` property flip, then the GUI and a `pyatspi` walker
sharing that bus. Two environment quirks cost the first run: unix
socket paths cap at ~107 bytes, so the private `XDG_RUNTIME_DIR`
must be a short path (the scratchpad path overflowed and every
component failed — *including the GUI's adapter no-oping silently*,
the recorded footgun performing itself on cue); and `pyatspi`
needs `GI_TYPELIB_PATH` carrying both at-spi2-core's and
gobject-introspection's typelibs. Evidence, all against the
release binary:

- *Tree and text:* the app registers on the bus; each layout
  window is an entry whose Text interface carries the full visible
  text (runs merged by the platform layer), named by the basename.
- *Caret, exact:* cua `Down Down Right Right` → caret offset 32
  (two 15-char lines + column 2); typing `XY` → the text reads
  `chXYarlie` with caret 34.
- *The Orca signal:* vim `j j l l` under an event listener emitted
  `object:text-caret-moved` at offsets 15, 30, 31, 32 — the
  tree-diff emission path (§4: read-out rides diffing, not
  actions) proven end to end.
- *Splits:* `:vsplit` → two entries; the unfocused one honestly
  reports no caret (−1).
- *Prompt:* `C-o` → a modal dialog named by the prompt message
  with its own entry and the tree focus.
- *Live status:* the label mirrors message-else-status at every
  push — vim's ex echo rides it character by character,
  `unknown command: xyzzy` lands after execution, cua's persistent
  `opened <path>` stands after the message timeout.

The push trace (`log::trace!` of window count and status inside
the closure) stays in, per the GC-3 precedent: it settled a
phantom divergence in one run — three cross-run theories about an
"empty status label" died when a single session carrying all three
observers (paint screenshot, AT-SPI dump, push trace) agreed
perfectly; the empty labels had come from the pre-fix binary. The
cross-run comparison was the bug.

Recorded gaps and quirks:

- **Real screen-reader output is unverified**: the harness asserts
  the AT-SPI wire (tree, text, events) — what Orca consumes — but
  no speech stack ran. First human Orca session closes it.
- The cross-target CI check first exercises
  `accesskit_windows`/`accesskit_macos` on push — the local
  toolchain carries no cross stds. Same binding class (windows-rs,
  objc2) as winit's existing deps; low risk, noted honestly.
- The AT-SPI frame name is the static root label `iota`; the OS
  title carries the focused basename (GC-4). Accepted — the
  document entry carries the basename where an AT looks for it.
- A `:vsplit`'s fresh focused view reports caret 0 — the server's
  new-view cursor, mirrored faithfully; not a tree defect.
- Prompt node bounds are coarse (per the shape); value, selection,
  and focus are what an AT reads there.

**Post-landing fix (2026-08-20, same day): the `Outdated` acquire
freeze.** First live interactive run on the developer's real session
(niri + NVIDIA, native Wayland — a WSI path no smoke rig reaches:
Xvfb, headless sway, and even *nested* niri all present through
other machinery) froze the window at its first frame while input,
the wire, and the whole loop stayed healthy. Root cause was GC-1
vintage, exposed only now: the acquire `let-else` matched
`CurrentSurfaceTexture::Success` alone and answered every other
state with skip + re-request — but an `Outdated` acquire needs
`Surface::configure` before another attempt can succeed, so when
niri retiled the freshly mapped window the swapchain went Outdated
and *stayed* Outdated: every subsequent frame silently skipped,
the stale first frame left on glass. **Mechanism confirmed on the
user's own trace** — exactly one `surface acquire Outdated:
reconfiguring` line, then clean presentation — after an earlier
theory (wgpu 30's `Suboptimal` variant, a success the same
`let-else` also dropped) was disproven by a zero count in the same
log; both readings of one instrumented run, the GC-1 retraction
playbook again. Diagnosis path: the user-side input trace proved
delivery and apply, five headless rigs (X11-debug, llvmpipe and
NVIDIA Wayland, fractional scale 1.5, nested niri) eliminated
scale, GPU, config, and compositor-protocol theories, and the
enum's variant list named the states the code dropped on the
floor. The fix handles every variant per wgpu's contract:
`Suboptimal` presents as-is (it is a success carrying a usable
texture; an immediate reconfigure could churn the swapchain
against a persistent report), `Timeout`/`Occluded` skip +
re-request, `Outdated`/`Lost` reconfigure + re-request — the
operative fix here — and `Validation` logs loudly without
re-requesting (no busy-spin on a permanent error). The GC-2/GC-4
fractional-scale and pacing smokes hold unchanged.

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
  a mirror in a terminal alongside the GUI showing the same view. Run
  headless by default — see below.

### Headless smoke discipline (2026-08-14)

Scripted GUI smokes run on a **private Xvfb display**, never on the
developer's live session. The GC-3 smokes drove the live compositor
and it went exactly as badly as that sounds: smoke windows landed in
the developer's tiling workflow, XTEST keystrokes raced their real
typing, and the Wayland-IME attempt fullscreened a test window over
their session mid-keystroke. None of it was necessary — validated
the same day against the release binary:

- `Xvfb :99 -screen 0 1600x1000x24 -nolisten tcp`, GUI launched with
  `DISPLAY=:99` (and an empty `WAYLAND_DISPLAY`, forcing the X11
  backend). **The real GPU initializes and presents to Xvfb** — the
  NVIDIA Vulkan WSI is satisfied by the virtual display, so no
  software-rendering fallback is involved and the smoke exercises the
  production rendering stack. (Lavapipe remains the fallback for
  genuinely GPU-less hosts, per §7 — untested here.)
- Input is *more* reliable headless, not less: bare Xvfb has no
  window manager and no focus-follows-mouse, so `xdotool windowfocus
  --sync` alone gives rock-solid XTEST delivery. The entire
  flake class the live-session recipe fought — pointer parking,
  `windowactivate` races, focus drifting mid-run and silently
  degrading delivery to XSendEvent — cannot occur: there is no
  compositor and no human pointer on the display. `import -window`
  captures work unchanged.
- The GC-3 prompt and typing smokes passed on `:99` without recipe
  changes beyond dropping the focus workarounds.

Two cases still want the real session, and both require the
developer's consent first:

1. **Pacing and vsync measurement** (GC-2-class): Xvfb has no real
   refresh, so frame-interval numbers there are meaningless. These
   runs use the input-free mirror topology — a debug client drives
   over a socket — so they cost a visible window, never input.
2. **Live Wayland IME preedit** (the GC-3 verification-matrix gap):
   needs a compositor speaking input-method-v2. The candidate that
   would keep even this headless — a wlroots compositor on its
   headless backend (`WLR_BACKENDS=headless WLR_RENDERER=pixman`,
   sway or labwc) with fcitx5, `wtype`, and `grim` on a private
   Wayland socket — is recorded but **unvalidated**; it would also
   make inline-preedit scriptable at all, which the live niri
   session cannot do (its virtual-keyboard events reach neither
   winit nor the IM grab).

## 7. Risks and open questions

- **wgpu driver matrix** (shortlist A and B both): software-rendering
  fallback story for GPU-less/broken-driver hosts — vello has
  `vello_cpu`/`vello_hybrid`, glyphon-over-wgpu has none; a CPU
  fallback may become a selection criterion at GC-0.
- **winit 0.31 IME churn:** the redesigned capability-negotiated IME
  API has sat in beta since 2025-11 with `set_ime_cursor_area` already
  deprecated on master. Pin stable 0.30 at spike time; revisit at GC-3.
  **Revisited at GC-3 (2026-08-14): stay on 0.30** — 0.31 still beta
  per §9's day-old re-verification; next revisit when it ships stable
  (§4 "Text input depth" bounds the migration surface).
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

**Re-verified 2026-08-20 at GC-5** (crates.io + tagged source in the
AccessKit monorepo): accesskit 0.24.1 (2026-06-12), accesskit_winit
0.33.2 (2026-07-14, `winit ^0.30.5` — never on 0.31-beta),
accesskit_unix 0.22.1 (atspi 0.29 + zbus 5.5; default `async-io`
feature, no tokio pulled in). API churn map for anyone reading older
examples: `NodeClassSet` gone 0.14 (2024-04), `NodeBuilder` → `Node`
0.17 (2024-10), `Role::InlineTextBox` → `Role::TextRun` 0.17,
`FrozenNode` gone 0.19 (2025-05), `TreeUpdate.tree_id` added 0.23
(2026-01). AccessKit's own CI never exercises real AT-SPI wire output
(the unix adapter has zero tests); egui pins the same 0.24.1 and its
`accesskit_text.rs` is the only real text-run reference found.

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
