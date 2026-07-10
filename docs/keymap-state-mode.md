# Keymap / State / Mode Layer — Design

> **Status: design draft (opened 2026-06-30).** Elaborates `DESIGN.md` §8
> (States, Keymaps, Modes) into a concrete data model, resolution algorithm,
> and integration plan, grounded in the code that now exists: the command
> [`Dispatcher`](../crates/iota-lua/command.rs) (D7), the `Editor`/`View`
> entity graph (D5), and the protocol `KeyEvent` (walking skeleton). Where this
> doc and `DESIGN.md` disagree on detail, `DESIGN.md` wins on scope; this doc
> wins on implementation specifics until folded back. Companion to
> `docs/multiple-cursor-semantics.md` (drafted) and the still-unwritten
> `docs/lua-stdlib-design.md`, which it references but does not supersede.

## 1. Purpose

Turn raw `KeyEvent`s into command invocations through a Lua-defined,
context-sensitive binding layer — the piece that makes iota "Lua all the way
down" for input. Today `iota-server` interprets keys with a hardcoded Rust
`dispatch.rs` placeholder and does not even depend on `iota-lua`. This layer
replaces that with: per-view states, priority-ordered keymaps from active
modes, a trie walk with counts and an ambiguity timeout, `when`-predicate
fallthrough, and dispatch of the matched command through the D7 coroutine
dispatcher.

Non-goals for this doc: the vim/emacs *packages* (pure consumers, later phases)
and tree-sitter/LSP-driven bindings (their phases).

## 2. The ownership inversion (prerequisite)

Today `serve(editor, transport)` **owns** the `Editor` and mutates it directly.
For input to flow through Lua, the `Editor` must live where Lua can reach it:

- The **`LuaRuntime` owns the `Editor`** in `lua.app_data` (already true inside
  `iota-lua`; the server does not yet use it).
- `iota-server` gains a dependency on `iota-lua` and holds a `LuaRuntime` +
  `Dispatcher` instead of a bare `Editor`.
- Input handling becomes: server receives `KeyEvent` → builds a dispatch
  context → calls a Lua-facing `feed_key` entry → resolution → dispatch.
- The render path borrows `&Editor` out of `app_data`
  (`lua.app_data_ref::<Editor>()`) to build the `ViewSnapshot`.

This is the inversion the whole project is built around (Goal 1, Protocol
Discipline). It is **Slice A** below and is the keystone: nothing else in this
doc can be wired end-to-end until the `Editor` lives behind the Lua runtime.

`iota-server` is not a gated client crate, so depending on `iota-lua` (and
transitively `iota-core`) is allowed; the boundary rules constrain *client*
crates, not the server.

## 3. Key representation

The protocol delivers `KeyEvent { code: KeyCode, modifiers }` (raw, per Rule:
semantics live on the server). Resolution needs a **canonical token string** per
event so trie keys are comparable and Lua bindings are writable as strings.

**Decision — canonical key tokens.** Normalize each `KeyEvent` to one string:

- Printable character: the character itself — `"a"`, `"A"`, `"."`, `" "`.
  Shift is *folded into the character* (`Shift`+`a` is already `"A"`), so a
  shift modifier never appears alone on a printable.
- Named (non-printable) keys: angle-bracketed lowercase — `"<cr>"` (Enter),
  `"<tab>"`, `"<esc>"`, `"<bs>"`, `"<del>"`, `"<left>"`, `"<right>"`, `"<up>"`,
  `"<down>"`, `"<home>"`, `"<end>"`, `"<pageup>"`, `"<pagedown>"`, `"<f1>"`…
- Modifier prefixes, applied in canonical order `C- M- s-`:
  - `C-` Control, `M-` Alt/Meta, `s-` Super/Command.
  - `Shift` only appears as `S-` on *named* keys (`"S-<tab>"`), never on a
    printable.
- Examples: `Ctrl`+`x` → `"C-x"`; `Alt`+`Enter` → `"M-<cr>"`;
  `Ctrl`+`Shift`+`<tab>` → `"C-S-<tab>"`.

Angle brackets disambiguate named keys from a literal `<` (which is just `"<"`).
Normalization is a pure Rust function `key_token(&KeyEvent) -> String`; it is the
single source of truth, also used when a Lua binding string is parsed so the two
agree. Lua bindings are written in the same notation:
`{ ["C-x"] = ..., ["<cr>"] = ..., ["d"] = ... }`.

`TextInput` (paste / IME) bypasses key resolution entirely: it is committed text,
routed straight to the active state's self-insert path as one batch (DESIGN §5
bracketed-paste rule).

## 4. State model

Per `DESIGN.md` §8.1 states are **view-scoped**: one view may be in `insert`
while another is in `normal`.

**Decision — the current state *name* lives on the Rust `View`; state
*definitions* live in Lua.** `View` gains an opaque `state: String` (default
`"insert"` for a modeless baseline, configurable) that core does not interpret —
it is just a per-view label. Rationale:

- It is read on every keystroke and by the render path (cursor shape is
  state-dependent), so a Rust field beats a Lua `ViewId→state` table lookup.
- It is genuinely view-scoped structural data, like the cursor set.
- Keeping the *meaning* (keymaps, fallback, cursor shape) in Lua preserves
  "behavior is Lua."

Lua surface: `view:state()` / `view:set_state(name)`; a state is defined with
`iota.state.define(name, { keymaps = {...}, fallback = fn, cursor = "bar"|"block"|"underline", count = "none"|"prefix" })`.
A state transition is an ordinary command effect (`view:set_state("normal")`).

The **baseline** ships two states so the editor is usable: `insert` (fallback =
self-insert; cursor = bar) and `normal` (fallback = bell/no-op; cursor = block).
Modeless use just stays in `insert`.

### 4.1 State entry/exit hooks (Slice D-9 design)

A state definition may carry `on_enter` / `on_exit` functions (flat fields
beside `fallback`/`commit`, matching the state-def style; the `DESIGN.md` §8.3
`hooks = { enter, exit }` shape is reserved for *modes* in Phase 3). When a view
transitions state, the old state's `on_exit` fires, then the new state's
`on_enter` — each with a fresh dispatch context (`ctx.view`/`ctx.buffer`). These
are the state-machine's entry/exit hooks (the last open Phase 2 Lua item) and
the primitive Phase 3's `mode-enter`/`mode-exit` will build on. Canonical use:
vim mode indicators (`-- INSERT --` / `-- VISUAL --` via `iota.status`) and
per-state setup/teardown.

**Decision — record the transition, fire hooks as dispatched coroutines after
the command, not synchronously inside `set_state`.** `view:set_state` runs deep
inside a command's Lua execution, holding no borrow it could safely call back
across, and firing a Lua hook there would (a) risk unbounded re-entrancy if the
hook itself transitions and (b) forbid the hook from yielding — it would try to
`coroutine.yield` across the `set_state` C-call boundary and error. Instead:

- `view:set_state` records `(view, from, to)` in a `StateTransitions` queue in
  the Lua VM's `app_data` (mirroring `UiEffects`), only when `from ≠ to`.
- After a command dispatch completes, the `InputRouter` **drains** the queue and
  dispatches each state's `on_exit`/`on_enter` as its own fresh coroutine — so a
  hook demotes on yield exactly like a command (§4.2 two-domain model), and a
  hook that transitions again just enqueues more work. The drain loops until the
  queue is empty, bounded by a depth guard (a hook ping-ponging between two
  states cannot hang the editor; excess is logged and dropped).
- The drain runs after every dispatch site (key, committed text, command,
  timeout) via one `dispatch_and_fire` wrapper, so hooks fire in the same input
  cycle as the transition that caused them.

`on_exit`'s context reflects the already-changed state label (the transition is
recorded post-change); a hook identifies itself by *being* a given state's hook,
not by reading `ctx.state`. Ordering across a chain (A→B where B's `on_enter`
goes B→C) is exit(A), enter(B), exit(B), enter(C) — drained in order. Out of
scope (v1): hook ordering/dependencies and error-isolation across *multiple*
handlers per event (that is the Phase 3 typed-hook system); a state has at most
one `on_enter`/`on_exit`, and an erroring hook surfaces through the normal
dispatch error boundary.

## 5. Keymaps as tries

A keymap is a trie keyed by canonical tokens. **Decision — represent it as
nested Lua tables**, a node per table:

```lua
-- node[token] -> child node (a prefix continues)
-- node.run    -> a binding completed at this node (may coexist with children)
local map = {
  ["d"] = { run = delete_op, ["d"] = { run = delete_line } },  -- d, then dd
  ["g"] = { ["g"] = { run = goto_top } },                      -- gg (g alone: prefix only)
  ["C-x"] = { ["C-s"] = { run = save } },                      -- C-x C-s
}
```

A node with both `run` and children is an **ambiguous prefix** (`d` is a
complete operator *and* a prefix of `dd`) — resolved by the timeout (§7). A
binding is `{ run = fn_or_name, when = predicate?, desc = string? }`.

Keymaps come from three sources, collected per keystroke in **priority order**
(`DESIGN.md` §8.1):

1. the active state's keymap (`state-local`);
2. each active mode's keymap, by **category priority** UI > completion > service
   > language, then registration order;
3. the base map.

These are *candidate* maps walked in order, not merged — fallthrough (§6) moves
between them.

## 6. Resolution pipeline

For a key in context `(client, view, buffer)`:

1. Compute the token (`§3`). Append to the view's **pending token sequence**.
2. Determine the active state; collect candidate keymaps in priority order
   (`§5`).
3. **Count digits**: if the state's `count` rule is `prefix` and the pending
   sequence is empty and the token is a digit (`1`–`9`, then `0`), accumulate
   into `ctx.count` and return (await next key). (`0` is a count digit only
   after a non-zero digit; otherwise it is an ordinary key, e.g. line-start.)
4. For each candidate map in priority order, walk it with the full pending
   sequence:
   - **Full match** (`node.run` reached, no further pending tokens): evaluate
     `when(ctx)` if present. On `true` → **dispatch** (§8), clear pending /
     count / register. On `false` → **fall through** to the next candidate map
     (predicates *select*, they do not swallow).
   - **Prefix match** (the sequence is a proper prefix of some binding): if the
     node also has `run`, arm the **ambiguity timeout** (§7); otherwise just
     mark pending and return (await next key).
   - **No match** in this map: try the next candidate.
5. **No match anywhere**: the **state fallback** fires (insert → self-insert the
   originating character(s); normal → bell + clear pending). Pending/count/
   register reset.

Registers (`"a` style) accumulate like counts when the state's grammar calls for
them, into `ctx.register`.

**As-built (Slice D-4).** A state opts in with `register = "prefix"` (the exact
analogue of `count = "prefix"`; base and insert states omit it, so `"`
self-inserts there and the engine stays paradigm-neutral). With the rule set and
no tokens pending, `"` puts the view's pending state into *awaiting-register*;
the next key becomes `ctx.register` if it is a single-character token (any
character — digits are legal names, so this check runs **before** count
accumulation), while a special token (`<esc>`, `C-x`, …) cancels the whole
pending state, vim's `"<esc>` abort. The selection lives until the next
dispatch or fallback clears pending, i.e. it applies to exactly the next
command. One v1 simplification: counts before and after the register prefix
concatenate as one number (`3"a2dd` reads the count as 32, not vim's 3×2);
the digits-then-register-then-digits split is not tracked separately.

**Decision — where the pipeline runs (the hard one).** A *hybrid*:

- The **cross-keystroke state machine is Rust** (in `iota-lua`, beside the
  `Dispatcher`): the per-view pending token vector, `ctx.count`, `ctx.register`,
  and the timeout generation counter (§7). These outlive a single key and
  interact with the scheduler, which is awkward to hold in Lua across the
  suspend/resume boundary.
- The **trie walk step is a pure Lua function**:
  `iota.keymap.step(candidate_maps, tokens) -> "match"(binding) | "prefix"(has_run) | "none"`.
  Keymaps are Lua data and the walk is Lua code — preserving the "Lua trie walk"
  intent (`DESIGN.md` §5) and letting packages override resolution — while Rust
  owns only the inert pending state.
- `when` predicates are Lua functions invoked from this step.

This split keeps one coherent home (Rust) for everything that spans keystrokes
and for the dispatcher, while behavior and data stay in Lua. It is compatible
with the later boundary-cost contingency of compiling hot tries into Rust
(`CLAUDE.md`): the `step` function is the seam to optimize.

### 6.1 Literal key-argument capture (Slice D-6b design)

Some bindings consume *the next key as an opaque argument*, not as a trie step:
vim's `m{a-z}` (set mark), `` `{a-z} `` / `'{a-z}` (jump to mark), `r{char}`
(replace), `f{char}`/`t{char}` (find), `q{reg}`/`@{reg}` (macros); emacs's
`C-x r {char}` register commands. The key that follows is data — any character —
so it cannot be enumerated as trie children without listing the whole alphabet,
and it must bypass count/register/trie resolution the way the register name
after `"` already does (§6 as-built).

The engine generalizes the `awaiting_register` special-case into a neutral
**capture** rule at the *binding* level. A keymap node may carry `capture =
true` alongside its `run`. When the trie walk resolves such a binding, the
router does not dispatch immediately: it stores the resolved function in the
view's pending state (`awaiting_arg`) and waits. The next key's token is
delivered to that function as `ctx.arg` (a single string), then pending clears.
A special token (`<esc>`, `C-x`, …) while awaiting the argument cancels the
whole pending state — vim's `m<esc>` abort, the exact mirror of `"<esc>`.

This is neutral mechanism: the engine never learns what the argument *means*
(a mark name, a register, a literal to insert). vim binds `m`/`` ` ``/`'` with
`capture = true`; a macro package would bind `q`/`@` the same way; nothing in
Rust knows about marks. Any accumulated count rides through to the captured
command (so a future `3rx` works). The register prefix (`"`) remains its own
specialized rule rather than being re-expressed over capture — `"` feeds
`ctx.register` with its mirroring and count-multiplication semantics (§9.4),
whereas capture feeds the generic `ctx.arg`; folding one into the other is a
possible later cleanup, not this slice's work.

The walk (`iota.keymap.walk`) reports `capture` beside `run` so the router sees
it without a second lookup; `capture` is treated as binding metadata (like
`run`/`when`/`desc`), never as a continuation key, so a `capture` binding stays
a leaf rather than looking like an ambiguous prefix.

## 7. Ambiguity timeout

A pending sequence that is *both* a complete binding and a prefix (`d` vs `dd`)
must wait, briefly, for disambiguation (`DESIGN.md` §8.1: "pending keys flush
as-typed on expiry").

**Decision — reuse the D7 effect/scheduler machinery.** Arming the timeout:

- bump the view's **pending generation** counter to `g`;
- spawn a scheduler job: sleep `timeout_ms` (configurable, default ~500ms), then
  send a `KeymapTimeout { view, generation: g }` resumption.

On the main thread, when the timeout resumption is pumped:

- if the view's generation is still `g` (no key arrived since), resolve the
  pending sequence as the **shorter complete binding** at the current node (or,
  if none, flush pending to the state fallback);
- if the generation advanced, the timeout is stale — drop it.

Any key arriving before expiry bumps the generation, invalidating the pending
timeout for free (the "simply don't act on it" pattern, mirroring coroutine
cancellation in §4.2). No timer is cancelled explicitly; staleness is by
generation check. This keeps the interactive path non-blocking: arming returns
immediately, and the resolution happens later between keystrokes.

## 8. Dispatch integration

A resolved binding's command runs through the **D7 `Dispatcher`**, inheriting
yield demotion for free: an interactive binding (no yield) completes in the
tick; one that yields (LSP, async) demotes and resumes later.

**Decision — the dispatcher accepts a function, not only a name.** Bindings are
usually anonymous Lua functions, so alongside `dispatch(name)` add
`dispatch_function(lua, func, ctx)`. Both create a fresh coroutine; the only
difference is the lookup. The resolver, having a binding's `run` (function or
name), calls the appropriate one with the **dispatch context** as the
coroutine's argument.

**Dispatch context** — a Lua table passed to commands *and* `when` predicates:

```
{ client, view, buffer, count, register, state, key }
```

`count`/`register` are the accumulated values (or `nil`); `view`/`buffer` are
handles; predicates must be pure (no edits, no yields). After the command
completes (or demotes), pending/count/register reset for the view.

## 9. Operators, motions, text objects (§8.2)

Layered on the pipeline, these are core primitives the vim/emacs packages
consume:

- **Motion**: `function(cursor, count) -> region`. Pure; no edits.
- **Operator**: `function(region, ctx) -> effects`. Entering one arms the
  **operator-pending** state (a real state per §4), which accepts a motion or
  text object, builds a region **per cursor**, and invokes the operator per
  cursor (normalized per `DESIGN.md` §3.4 — reverse-positional, overlap-dropped,
  already handled by `Buffer::apply`).
- **Text object**: provides `inner` / `around` region constructors.
- **Count composition**: operator count × motion count (`3d2w` = 6 words),
  carried in `ctx.count` across the operator-pending transition.
- **`.` repeat**: records the *semantic* tuple `(operator, motion/textobject,
  counts, register)` — not keystrokes — and replays per cursor.

Multiple cursors fall out of the model: resolution is **per view** (one state,
one pending sequence, one count), and the resolved motion/operator is evaluated
**per cursor**. Detailed cursor × operator × undo × view semantics belong to
`docs/multiple-cursor-semantics.md` (drafted); this doc assumes the
"a list of cursors, usually one" model and the §3.4 normalization already in
`Buffer::apply`.

### 9.1 `.`-repeat (Slice C-3b design)

`.`-repeat is **package policy, not engine** (§13.2: vim has it, emacs/kakoune
do not) and needs **zero new Rust**: operators, motions, and `view:insert` are
all Lua functions over a `ctx`, so "repeat" is re-invoking them with a fresh
`ctx`. It lives entirely in `runtime/vim`.

**The record is a closure, not keystrokes.** When a *change* executes, vim stores
a per-view `replay(ctx)` closure that captures the resolved operation
(operator + region-builder + effective count, or the paste/`x` effect). `.`
re-runs `replay` against the current cursor set — so it fans out to multiple
cursors for free, and a `replaying` guard stops the replayed verbs from
re-recording (`..` repeats the same change). **Yank is not a change** and is not
recorded (vim semantics); the vim package decides which operators record.

**Insert capture accumulates the typed text, not a buffer slice.** A change that
enters insert (`i`, `c{motion}`, `cc`) is recorded in two phases: at the point
insert is entered, vim captures the *prefix* (the closure that re-enters the
change, e.g. the `cw` delete); during the session it **accumulates** every
inserted string, and on `<esc>` it finalizes `replay = prefix(ctx);
view:insert(text); set_state("normal")`. The text is gathered as it is inserted
(printables via the wrapped insert fallback, `<cr>`/`<tab>` and paste via the
insert-state keymaps / wrapped `commit_text`, `<bs>` pops one char), so it is
**position-independent**: caret motion or a sibling cursor's edit during the
session can never capture pre-existing buffer bytes. Caret motion / `<del>`
mid-session marks the record *dirty* → the insert text is dropped (the change
prefix still replays); that is the documented boundary. *(An earlier slice-based
capture — `buffer:slice(start, caret)` — was replaced after review found it
captured stale text under in-session motion and multi-cursor edits.)*

**Reusable seam.** The region math `complete_motion`/`_textobject`/`_linewise`
used inline is factored into neutral `iota.op.region_motion`/`region_textobject`/
`region_linewise` builders so the replay closure rebuilds the region at the
*current* cursor without duplicating that logic.

~~Deferred: repeating *visual* operations; named-register replay~~ — **landed
2026-07-05 (Slice D-4, §9.2)**.
~~Coalescing the change-then-insert pair into one undo node~~ — **landed
2026-07-03 (Slice D-2)**: the change wraps itself in an undo group
(`begin_undo_group`/`end_undo_group`), interactively and on replay alike.

### 9.2 Named registers and visual repeat (Slice D-4 design)

Two pieces close §9.1's deferred line. Both are policy over existing seams;
the only engine change is the §6 register grammar rule.

**Named registers.** The register store (`iota-lua/register.rs`) has taken
arbitrary names since C-2; what was missing was selection. The engine
accumulates `ctx.register` (§6 as-built); the vim package then:

- routes `collect` and paste through `ctx.register or '"'` — and a named
  yank/cut *mirrors* into the unnamed register, vim's rule that `"` always
  holds the last grab;
- carries the selection across the operator-pending transition exactly like
  the count: `iota.op.enter` stashes `ctx.register` in the pending record and
  `complete` restores it into the completing keystroke's ctx (`"adw`: the
  register arrives with `d`, the region with `w`). This lives in the neutral
  core (`operator.lua`) because the pending-operator record is already the
  core's, and a kakoune-style package selecting registers differently still
  wants the carry;
- records the register into the `.`-repeat closure. Replay installs the
  recorded register unless `.` itself got a prefix (`"b.` overrides, matching
  vim's `["x].`).

Uppercase append (`"Ayw`) is out of scope for v1.

**Visual repeat.** vim's rule (`:help visual-repeat`) is "same amount of
text from the current cursor". v1 records the **primary selection's extent as
a character count** at operator time; replay rebuilds, per current cursor,
the region `[head, head + extent)` by walking that many boundaries (clamped
at end-of-buffer). This is exact for single-line selections and an
approximation for multi-line ones (vim re-applies line/column *shape*; we
re-apply length) — a documented v1 simplification, revisited when linewise
visual (`V`) exists. The visual verbs route through a `rec_visual` that
mirrors `rec_motion`: open the change-group when the operator enters insert,
apply to the selection, then record with the extent-based region builder —
so visual `c` melds with its insert session and replays as one undo node,
and yank stays excluded (`record_change` already filters non-changes).

### 9.3 Blockwise (visual-block) editing (Slice D-5 design)

**Decision: a block is a cursor set, not a selection kind.** A rectangle over
rows *r₁..r₂* and columns *c₁..c₂* is decomposed into one char-wise selection
per row, and those selections simply *are* the view's cursors. Nothing else
in the system learns about rectangles: the operator framework applies per
cursor (§9), the register stores one slot per cursor (MC-5) so a block yank
is N row-slots, undo restores the whole set as one node, and the renderer
paints N ordinary selections. This is the multiple-cursor thesis applied to
its original motivating case — vim's visual-block *is* a 1998 workaround for
not having multiple cursors, and kakoune/helix dropped the mode for exactly
this reason. `CursorKind::BlockWise` (DESIGN §3.1) stays reserved but
unused: wiring a kind through operators, registers, protocol, and rendering
would special-case every consumer to reconstruct what the decomposition
gives them for free. If a future need for a single-cursor rectangle
representation appears (e.g. a live drag-rectangle render hint), the kind is
where it goes; until then no cursor carries it.

**The neutral tool** (`runtime/core/cursors.lua`):
`iota.cursors.block_selections(buf, a, b)` maps two corners — `{ line, col }`
in **byte-column** space — to a list of `{ anchor, head }` selections, one
per row, cols half-open `[left, right)`. Byte columns snapped down to char
boundaries are the same v1 simplification as `add_below`/`add_above` and the
core's vertical motion; they upgrade to display columns together. A row
shorter than the left column contributes a **zero-width selection at its
line end** rather than being skipped: rows stay aligned with register slots,
the caret survives live resize, and a block change inserts on every row.
(vim instead skips short rows — a deliberate divergence, revisited with
display columns.) The tool is paradigm-neutral: an emacs package's
`C-x r`-style rectangle commands and a kakoune column-select build on the
same decomposition; only the *state machine* below is vim policy.

**The vim `visual-block` state.** `C-v` from normal records a per-view
rectangle `{ anchor = {line,col}, head = {line,col} }` (both corners at the
caret) in a package-private table. Motions (`h/l/j/k/0/$`, counted) move the
head corner and rebuild the cursor set via the tool — right edge = max col
plus one char, the same package-owned inclusivity as `v` (§13.2); primary =
the head row so the caret reads correctly. `$` sets the head column to the
head row's line length — a *fixed-width* block, not vim's ragged
to-end-of-each-line block (v1 gap; clamping makes shorter rows ragged
incidentally). `<esc>`/`C-v` collapse to the primary and return to normal.

**Verbs** `d`/`c`/`y` are `apply_selection` unchanged — the decomposed
selections are the cursors. Policy around them:

- after `d`/`y`, collapse to a single caret at the block's top-left (vim's
  resting position); a bare multi-caret residue would make the next command
  fan out surprisingly for a vim user.
- `c` keeps all carets through the insert session — a live multi-row insert,
  deliberately better than vim's type-on-first-row-replicate-on-`<esc>` —
  and the package `<esc>` handler collapses to the top caret when the
  session was block-born (a per-view flag), restoring vim's single-cursor
  exit.
- the register write marks the block **shape in a package-private sidecar**
  (register name → blockwise flag), refreshed on every `collect`; the
  neutral store's `linewise` flag is untouched. If a second package needs
  shapes, the flag graduates into the store as a proper
  charwise/linewise/blockwise field — not before.

**Block paste.** `p`/`P` on a block-shaped register inserts slot *j* at
(caret line + *j*, caret byte-column clamped to that row), one edit per row
against the pre-edit snapshot (the engine's reverse-positional application
handles ordering); rows past end-of-buffer are appended as a single
newline-joined edit. No short-row space padding (vim pads to the block
column; v1 gap). Each caret spawns the whole rectangle — the multi-cursor
generalization of vim's single-cursor paste.

**`.`-repeat** records the rectangle's *dimensions* (height × width in
byte-cols) plus the register; replay re-decomposes a same-size rectangle at
each current caret (`set_selections`, then run the operator), the blockwise
analogue of §9.2's "same amount of text". A block change defers through the
insert session exactly like `rec_motion`, so the replayed insert lands on
every replayed row.

Out of scope for v1 (documented gaps): `I`/`A` block insert/append, `o`
corner swap, ragged `$` blocks, paste space-padding, `v`↔`C-v` mode
switching, and a count on `C-v` itself.

### 9.4 Special registers and count-multiplication (Slice D-6a design)

D-4 gave the vim package register *selection* (`"a`) but left the register set
shallow: every write replaced its target, only the named and unnamed registers
existed, and `3"a2dd` mis-read its count. This slice completes the vim register
*model*. All of it is policy in `runtime/vim` except one engine fix, honoring
"the store is neutral core; which key writes which register is package policy"
(§13.2).

**The one engine change — count-multiplication (`3"a2dd`).** Counts on either
side of the register prefix multiply in vim (`3"a2dd` = 6 lines into `a`); the
§6 as-built concatenated them (reading `32`). Counts live in the router's
per-view pending state, so this is a Rust fix: when the register name is
delivered, the accumulated count is moved aside into
`count_before_register`, and later digits accumulate fresh; at dispatch the
effective `ctx.count` is their product (each absent factor treated as 1, both
absent → `nil`, so "no count given" is still distinguishable). This is neutral:
any package using `register = "prefix"` gets vim's count grammar, and a package
that never selects registers never triggers it.

**The vim register model (policy).** `collect`/paste consult a small policy
layer keyed on the register name:

- **Black hole `"_`** — writes are discarded and do *not* mirror into `"`;
  reads yield nothing. The one register whose whole point is to edit without
  disturbing the others.
- **Numbered registers.** `"0` holds the last *yank* only. `"1`–`"9` are a
  ring of the last nine *deletes/changes*: a linewise or multi-line delete
  shifts `"1`→`"2`→…→`"9` (the oldest drops) and lands in `"1`. A small
  (charwise, single-line) delete instead goes to the **small-delete register
  `"-`**, not the ring — vim's rule that intra-line deletes don't pollute the
  delete history.
- **Uppercase append `"A`–`"Z`** (the D-4 gap) — writing to an uppercase name
  *appends* to the lowercase register rather than replacing it. Append is
  slot-wise across the multi-cursor slots; a linewise component makes the
  result linewise and joins with a newline. Done in Lua as read-concat-write
  (no engine primitive — string concatenation is not something the neutral
  store needs to own).
- **Read-only `"%`** (buffer file path, via `buffer:file_path()`) and **`".`**
  (the text of the last insert, captured off the existing `.`-repeat insert
  record) — paste-only sources.

The unnamed-register mirroring rule (a named grab also fills `"`) stays from
D-4; `"0`/ring/small-delete writes happen *in addition to* `"` on every
delete/yank, so bare `p` after `dd` still pastes the last delete. Out of scope
(documented v1 gaps): `":`/`"/`/`"=`/`"#`/`"*`/`"+` (no command line, search,
expression eval, alternate file, or clipboard mediation yet — the clipboard
registers wait on the Phase 4 `ClipboardRead`/`ClipboardWrite` protocol
requests), and count-multiplication interacting with an *appended* count on the
motion beyond the single product (`3"a2d3w` corner).

### 9.5 Named marks (Slice D-6b design)

vim's `m{a-z}` / `` `{a-z} `` / `'{a-z}` — set a mark, jump to its exact
position (`` ` ``) or the first non-blank of its line (`'`) — plus the
jump-back mark `` `` ``/`''` (the position before the last jump). This is the
first *user-facing* use of the core `MarkStore` (`DESIGN.md` §4.3): a named
mark is a `buffer:create_mark(offset)` handle, so it **remaps across edits for
free** — that is the entire reason marks exist as a primitive. No new engine
position-tracking; the marks ride the same remapping the cursors do.

Built on the §6.1 capture mechanism: `m`/`` ` ``/`'` are bindings with
`capture = true`, so the mark name arrives as `ctx.arg`. Policy in
`runtime/vim`:

- A per-buffer table `name → mark handle`, keyed by `buffer:id()` (the new
  neutral accessor mirroring `view:id()`). Re-setting a mark frees the old
  handle (marks are explicitly-freed buffer resources, §4.3) before allocating
  the new one — no leak.
- `` `a `` collapses to one cursor and moves it to `mark:position()`; `'a`
  moves to the first non-blank column of the mark's line. Movement reuses the
  `apply_operator({}, {target})` pure-move path — no undo node.
- Every jump first records the pre-jump position as the **context mark**
  (`` ` ``/`'`), so `` `` `` jumps there; because recording happens *before*
  the move, `` `` `` toggles between the two positions, matching vim.
- `mark:position()` blesses the staleness guard (§4.2), so a jump inside a
  resumed command re-syncs like any mark read.

Out of scope (documented v1 gaps): uppercase/global marks `` `A `` (need
multi-file), the numbered `` `0 ``–`` `9 `` viminfo marks, the change/yank
bound marks `` `[ `` / `` `] `` / `` `< `` / `` `> ``, `` `^ `` last-insert,
and mark-jumps as operator-pending *motions* (`` d`a ``). The last one is no
longer a framework question — §9.6 resolves argument-taking motions by making a
motion a *closure* that captures its argument, so `` d`a `` is expressible as a
motion closure over `mark:position()`; it is simply unbound in v1.

### 9.6 Find-char motions (Slice D-7 design)

vim's `f{c}` / `t{c}` / `F{c}` / `T{c}` — search the current line for a literal
char, landing on it (`f`/`F`) or just short of it (`t`/`T`), forward (`f`/`t`)
or backward (`F`/`T`) — plus `;` / `,` to repeat the last find in the same /
opposite direction. Charwise, line-bounded, count-aware.

The char is data, so it rides the same §6.1 capture rule as marks: `f`/`t`/`F`/
`T` are `capture = true` bindings whose `run` receives the target as `ctx.arg`.
`;`/`,` are ordinary bindings that read a per-view *last-find* record (`,`
inverts the direction for the press without rewriting the record, so a later `;`
still follows the original direction — vim).

**The one engine widening: a motion may be a closure, not just a name.** The
operator/motion framework keyed motions by registered name
(`iota.motion.__defs[name]`), but a find is *parameterized* by a runtime char and
has no static name. Rather than widen the motion signature (the concern §9.5
raised), the neutral core (`runtime/core/operator.lua`) now resolves a motion
reference that is *either* a name *or* a function, at the three seams that
consume one (`region_motion`, `move`, `extend`). A find is then a plain motion
closure `(buf, head, count) -> to, inclusive, found` over the captured char, and
operators (`dfx`), visual (`vfx`), counts (`3fx`, `d2tx`), and `.`-repeat compose
through the existing machinery unchanged — `.` replays the closure, so it repeats
with the *same* char, not the current last-find. This is paradigm-neutral: any
package with argument-bearing motions (mark-jump motions, sneak-style two-char
finds) rides it.

Policy details in `runtime/vim`:

- Inclusivity follows vim: `f`/`t` are inclusive (the operator seam grows the
  region one boundary past an inclusive endpoint), `F`/`T` exclusive; `t`/`T`
  land one boundary short of / past the match.
- A `;`/`,` repeat of a *till* (`t`/`T`) steps the scan origin one char past the
  caret first, so it clears the match it is already resting against and advances
  (the classic "`;` after `tx` must move on").
- A failed find holds still, and in operator-pending it *cancels* the operator
  (`dfz` with no `z` does nothing) — crucially so `cfz` does not fall through
  into insert on an empty region.
- Visual find searches from the true highlighted caret, not the grown exclusive
  boundary, so `vfx` onto an adjacent match is not skipped.

Out of scope (documented v1 gaps): the clipboard/expr edge cases do not apply;
multi-line `f` (vim's is line-bounded too, so this is parity, not a gap);
aborting a capture mid-operator with `` df<esc> `` leaves the operator pending
until the next key (a general capture/operator-pending seam quirk, not
find-specific); and word-class awareness is irrelevant to find (it is literal).

### 9.7 Command prompt (Slice D-8 design)

The last open Phase 2 Lua item: a **minimal command prompt** — type `:name
args`, edit the line, dispatch it against the `iota.command` registry. The
registry, `ctx.args` dispatch (`feed_command`), and the message-area surface
(`iota.status`/`iota.message`) already exist; the missing piece is the *prompt*
— the line-entry UI and its dispatch.

**Decision — editor-owned command-line state, not a `ServerRequest::Prompt`
round-trip.** The protocol has a `ServerRequest::Prompt`/`ClientResponse::Prompt`
pair, but using it for `:` would put line editing on the *client* and invert the
"semantics live on the server" rule. Instead the command line is an ordinary
editor **state** whose keystrokes accumulate a Lua-side string echoed to the
status line. `ServerRequest::Prompt` stays reserved for genuinely
*server-initiated* prompts (e.g. "save lossy buffer? [y/n]"), which are a
different interaction.

**Neutral core vs. package policy.** The line-entry *mechanism* is
paradigm-neutral and lives in `runtime/core` (like the neutral `insert` state):

- A `command-line` state with **no count/register rules** (every key is literal
  text): its `fallback` appends `ctx.text` to a per-view line accumulator and
  re-echoes; its keymap binds `<enter>` (submit), `<esc>` (cancel), `<bs>`
  (delete last char; on an empty line, cancel).
- `iota.commandline.enter(ctx, prefix)` — begin entry with a prompt prefix
  (default `:`), switching to the `command-line` state and echoing the prefix.
- Submit parses the line into a command name + whitespace-split args, then
  dispatches through a new `iota.command.run(ctx, name, args)` helper (sets
  `ctx.args`, calls `iota.command.__defs[name]`; unknown name → `iota.message`
  an error, no raise). Returns to `normal` if that state exists, else the
  package's resting state (stored at entry).

The **`:` binding is vim policy** (`runtime/vim`, in the `normal` state), as is
the ex-command vocabulary. Emacs would bind `M-x` to the same
`iota.commandline.enter` with its own parse; the mechanism does not assume `:`.
vim registers ex-command aliases over existing commands (`w`/`write` → `save`);
`q`/quit is **deferred** (no server-side lifecycle/quit command yet — a v1 gap).

**Committed-text routing (one small neutral generalization).** `feed_text`
(pasted/committed text) flows through `iota.keymap.commit_text`, which
self-inserts into the buffer — wrong while a command line is open. Generalize:
`commit_text` checks the active state for a `commit` handler and calls it if
present (else self-insert as today). The `command-line` state sets `commit` to
append-to-line. This also lets the debug client type a command *with spaces*
(send the prefix key `:`, then a plain line as committed text), since `:key`
tokens are whitespace-split and cannot carry a space.

**Scope / tests.** Per-key entry, dispatch, args, `<esc>` cancel, `<bs>` edit,
empty-`<bs>` cancel, and unknown-command error are the unit tests (in
`iota-lua/keymap.rs`, matching the existing `key`/`feed_text` harness). Live
smoke through the debug client: `:` then `w <path>` then `<enter>` saves;
`:set-language rust` colours the buffer. Deferred v1 gaps: `:q`/quit, ex ranges
(`:%s`), history/completion, and rich in-line cursor editing (left/right within
the line) — the minimal line is append/backspace only.

## 10. Modes (§8.3)

`iota.mode.define(name, { category, activate, settings, keybindings, hooks })`.
Multiple modes per buffer; no main mode. A mode contributes a keymap to the
candidate list at its category's priority. Activation (`extensions`, `shebang`)
is evaluated on buffer open via the `buffer-open` hook. Conflicts resolve by
category priority, then registration order, then `when`/fallthrough — i.e. they
are just more candidate maps in the §6 pipeline. Mode enter/exit hooks are typed
and error-isolated (consistent with the hook system, a separate piece).

Settings resolution (global → workspace → mode → buffer-local) is its own
subsystem (`DESIGN.md` §10) and is referenced, not specified, here.

## 11. Phased implementation plan

| Slice | Scope | Tests |
|-------|-------|-------|
| **A — Lua-driven server** ✅ *(done 2026-06-30)* | The §2 inversion: `Editor` into the Lua runtime; `iota-server` depends on `iota-lua`; `feed_key`/`feed_text`/`feed_command` entry; baseline `insert`/`normal` states with self-insert fallback + base bindings (`C-s` save, arrows, backspace, enter, tab) defined in Lua; **`dispatch.rs` deleted**. Single-token bindings only (no trie depth yet). | ✅ Skeleton integration tests pass (type → render → save), now Lua-driven; a Lua config rebinds a key end-to-end (`iota-server` `lua_config_can_rebind_a_key`); keymap unit tests in `iota-lua/keymap.rs`. |
| **B — Trie + states + counts + timeout** ✅ *(done 2026-06-30)* | Multi-token tries (`§5`); per-view pending state; priority resolution with `when`/fallthrough (`§6`); count accumulation; the ambiguity timeout (`§7`); `normal`/`insert` states with transitions. Registers deferred to C (they ride the operator grammar). | ✅ `dd` vs `d` (`iota-lua/keymap.rs`: `dd_deletes_a_line_but_d_alone_waits`); `timeout_flushes_pending_prefix` + `timeout_dispatches_shorter_binding`; `false_when_falls_through_to_base_map`; `count_prefix_repeats_a_motion` + `multi_digit_count`; `two_views_have_independent_pending`. Live: `2dd`, `3l`, normal-mode editing via the debug client `:esc`/`:key`. |
| **C — Operators / motions / text objects** | `(cursor,count)->region` motions; operator-pending state; count composition; applied per cursor as one batch/undo node. | ✅ `dw`/`d$`/`dd`, `diw`/`daw`, `cw`→insert, `3dw` count composition, one-undo-node, multi-cursor `dl` batch (`iota-lua/keymap.rs`). Live: `dw`/`3dw`/`diw`/`cw`/`d$`. |
| **C-2 — Registers / yank / paste** ✅ *(done 2026-06-30)* | Server-global register store (multi-slot + linewise, MC-5); `y` operator; `d`/`c` also cut into the register; `p`/`P` paste. | ✅ `yw`+`p`, `dw`+`P`, `yy`+`p`, `dd`+`P` (`iota-lua/keymap.rs`); register round-trip (`register.rs`). Live: `yy`/`p`, `dw`/`P`. |
| **C-3a — Selections + multi-cursor creation** ✅ *(done 2026-06-30)* | The Lua **selection API** (`view:set_selections`/`:extend`/`:collapse_selections`/`:set_primary`; `cursors()` now exposes `anchor`/`head`/`kind`/`primary`); multi-cursor self-insert/delete; neutral cursor-creation tools (`runtime/core/cursors.lua`: `add_below`/`add_above`, `select_all_matches`, `keep_primary`); vim **visual** mode. | ✅ `visual_delete_removes_the_selection`, `visual_yank_then_paste_before`, `selection_first_delete_via_public_api`, `set_selections_round_trips_through_cursors`, `add_cursor_below_then_self_insert_hits_every_cursor`, `select_all_matches_then_delete_clears_every_occurrence`, `multi_cursor_delete_is_one_undo_node`. Live: `0vlld`→`def`, `0vlyP`→`ababc`. |
| **C-3b — `.`-repeat** ✅ *(done 2026-06-30)* | Semantic record (a `replay(ctx)` closure capturing operator + region-builder + count, plus captured insert text), replayed per *current* cursor; pure-Lua in the vim package. Yank excluded. | ✅ `dot_repeats_a_word_delete`, `dot_repeats_again`, `dot_repeats_x`, `dot_repeats_an_insert_session`, `dot_repeats_a_change_with_its_inserted_text`, `yank_does_not_become_the_dot_record`, `dot_repeat_fans_out_to_every_cursor`. Live: `0dw.`→`baz`, `0cwZ<esc>.`→`ZZ`, `0iX<esc>.`→`XXab`. |

Recommended order is A → B → C: A is the keystone and independently valuable
(skeleton becomes genuinely Lua-driven), and it de-risks B/C by proving the
integration before the resolution machinery is built on top.

**As-built notes (Slice A).** Two things the design did not call out but the
implementation needed:

- **UI-effect channel.** Pure-Lua commands cannot reach the protocol, yet they
  must report a status line or message (e.g. `save`'s result). `iota.status` /
  `iota.message` queue a `UiEffect` in a small `UiEffects` app-data struct
  (`iota-lua/ui.rs`); the server drains it after each input and emits the
  matching `ServerNotification`. This is the minimal seam the general
  "commands emit effects" system (§8) will subsume — keep effects flowing
  through it rather than special-casing in the server.
- **`key_token` lives in `iota-server`**, not `iota-lua`, so `iota-lua` never
  sees a protocol `KeyEvent` (the design anticipated a "pure Rust function";
  this fixes its home at the protocol boundary). The baseline states + bindings
  are an **embedded Lua const** (`keymap.rs::BASE_CONFIG`), a stand-in for
  `runtime/base/*.lua` until config-file loading exists.
- **`save` stays synchronous** on `ViewHandle:save` (crude `fs_err::write`),
  matching the old skeleton; the async atomic path returns when the server loop
  goes async (Phase 4/5). *(Settled 2026-07-10, Slice AL-2: `save` now
  demotes at an `io` yield effect and writes atomically on the scheduler —
  `docs/async-loop.md` §8.)*

**As-built notes (Slice B).** One substantive deviation from §7:

- **The ambiguity timeout is a `recv_deadline`, not a scheduler job +
  generation counter.** §7 proposed a fire-and-forget timer whose stale
  firings are discarded by a per-view generation. The synchronous server loop
  blocks on the transport, so instead the `InputRouter` records a deadline
  `Instant` on the armed pending sequence, the loop blocks with
  `ServerTransport::recv_deadline(min_deadline)` (new `Incoming::Timeout`
  result), and on expiry it **re-walks** the pending tokens from authoritative
  state. Re-walking eliminates the staleness problem the generation counter
  existed to solve — there are no stray signals — so that mechanism is dropped.
  When the server loop becomes async (Phase 4/5) this is a `tokio::select!` over
  the transport and a `sleep`; the deadline model carries over unchanged.
  *(Settled 2026-07-10, Slice AL-1: the loop went async as a merged-channel
  event loop, not a `tokio::select!` — `docs/async-loop.md` AL1-1 — and the
  deadline model did carry over unchanged. `fire_due` became `fire_next_due`:
  one firing per call, each drained as its arming connection's own attributed
  segment, AL1-4.)*
- **The walk returns facts, not a decision.** `iota.keymap.walk(ctx, tokens)`
  returns `{ run, more, fallback }`; the Rust router owns the dispatch / wait /
  flush policy (the "Rust owns the cross-keystroke machine" half of §6). `step`
  in §6 is this `walk`.
- **Baseline `normal` bindings** (`h/j/k/l`, `0`/`$`, `x`, `i`) are interim; the
  vim package owns the real set later. `<esc>` enters normal from any state; `i`
  returns to insert.

**As-built notes (Slice C core).** Operators/motions/text objects, per
`docs/multiple-cursor-semantics.md`:

- **Operators are pure Lua returning edit *data*; application is one Rust
  primitive.** `view:apply_operator(edits, carets)` collapses each cursor to its
  caret (before-coords) then applies the whole batch in one `Editor::transact`
  — one undo node, no Lua running inside the editor borrow (the borrow
  constraint forbids it). This realizes multi-cursor §4.1 "gather per cursor,
  apply once." `apply_operator` with empty edits is the plain-move path (no undo
  node).
- **Operator-pending is a real per-view state** (`operator-pending`, cursor =
  underline, count = prefix). `d`/`c` enter it; the pending operator is held in
  a Lua `iota.op.__pending` slot keyed by `view:id()` (a new opaque stable
  per-view id). The doubled key (`dd`/`cc`) is linewise; `<esc>` cancels.
- **Count composes** operator-count × motion-count (`3d2w` = 6) by multiplying
  `pending.count` by `ctx.count` at completion.
- **WORD motions are whitespace-delimited** (`w/b/e`), and `cw` deletes the
  trailing space (no `cw`→`ce` special-case) — both v1 simplifications the vim
  package refines. Char-boundary stepping is `buffer:next_boundary` /
  `prev_boundary` so motions never split a UTF-8 scalar.
**As-built notes (Slice C-2).** Registers + yank/paste:

- **The register store is a neutral core tool** (`iota-lua/register.rs`):
  server-global, in `lua.app_data` (one VM per server), reached via
  `iota.register.set/get`. A register holds per-cursor **slots** (MC-5) plus a
  `linewise` flag. ~~Only the unnamed register `"` is wired for now~~ —
  named-register selection (`"a`) **landed 2026-07-05 (Slice D-4, §6/§9.2)**.
- **`collect(ctx, regions)` hook** on the operator framework runs once on the
  *pre-edit* regions, so `y` grabs text and `d`/`c` cut (vim's "delete is cut").
  Multi-cursor yank stores N slots; paste maps slot-i→cursor-i, else joins.
- **Deferred to Slice C-3:** `.`-repeat (needs insert-text capture), the Lua
  **selection API** (`anchor ≠ head` per cursor) and multi-cursor *creation*
  commands — the selection-first enabler for kakoune/helix and visual mode.
  `view:add_cursor` exists; no baseline binding produces multiple cursors yet.

**As-built notes (Slice C-3a).** The selection API + multi-cursor creation:

- **Selections are half-open `[min(anchor,head), max)`.** The head is a boundary
  offset, like every other position in iota (motions return boundaries, marks are
  boundaries). `iota.op.apply_selection` consumes that range directly — no
  inclusive `+1`. Vim's *inclusive-of-the-head* feel is the **vim package's**
  policy: its `v` binding grows each head one boundary so a bare `vd` deletes the
  char under the cursor. Keeping inclusivity in the package (not the core verb)
  is what lets a half-open kakoune/helix package and an inclusive vim package
  share one `apply_selection`.
- **The selection API reuses the undo machinery.** `view:set_selections(list,
  primary?)` is a thin shim over `View::restore` (built for undo): it frees the
  old marks, allocates fresh ones from the resolved `{anchor, head, kind}` list,
  then `normalize`s. `:extend(heads)` moves heads only (anchors stay);
  `:collapse_selections` moves each anchor to its head (keeping *all* cursors,
  unlike `collapse_cursors`). None of these change text, so none create an undo
  node (`transact` gates on a buffer version bump) — pure cursor moves are not
  undoable, matching vim/kakoune.
- **`view:insert`/`delete_backward`/`delete_forward` are now multi-cursor.** They
  gather one edit per caret against the before-snapshot and apply the whole batch
  in one `transact` (one undo node); right-gravity marks ride each caret to the
  end of its own insert (or collapse to the deletion start), per
  multiple-cursor-semantics.md §5.2. A single cursor is the `len==1` case — this
  is the per-cursor self-insert the multi-cursor doc §3 deferred from Slice B.
- **Cursor-creation tools are neutral core** (`runtime/core/cursors.lua`):
  `add_below`/`add_above` (geometry, no search), `select_all_matches` (a pure-Lua
  plain-text scan — `buffer:text()` is bytes and `string.find(…, true)` returns
  byte offsets, so no Rust search primitive is needed), `keep_primary`. They bind
  to nothing; a package wires them to keys.
- **Visual mode lives in the vim package** (`v` → `visual`; motions extend; `d`/
  `c`/`y` run `apply_selection`; `<esc>`/`v` collapse). It is vim's own
  object→verb corner and the shipped end-to-end exercise of the selection API.
  The same API expresses object→verb with zero vim
  (`selection_first_delete_via_public_api`).
- **Hardening from the adversarial review** (4 confirmed defects, all fixed):
  - `View::restore`/`Cursor::from_resolved` are now **atomic** — caller-supplied
    selection offsets that are out of bounds or mid-codepoint raise *without*
    freeing the old marks or emptying the cursor set (the old free-then-build
    order would leave the view empty → panic on the next `primary()`).
  - `iota.op.extend` honors a motion's `inclusive` flag (a stray `()` had
    truncated the multi-return), so `ve`/`vye`/`vce` cover the whole word.
  - `iota.op.run` switches state **only when `op.after` is set** — the neutral
    core no longer hardcodes vim's `"normal"`, which had wedged a modeless
    package whose object→verb operator omits `after`.
  - `iota.cursors.add_below/above` snap the byte column down to a char boundary,
    so a multibyte target line no longer raises `NotCharBoundary`.

**As-built notes (Slice C-3b).** `.`-repeat, exactly as §9.1 designed:

- **Pure-Lua, package-private, zero new Rust.** All recording lives in
  `runtime/vim` as chunk-level upvalues (`last`/`pending`/`replaying`, keyed by
  `view:id()`) that persist across keystrokes because the chunk loads once and
  the bindings close over them. The neutral core gained only the
  behavior-preserving `iota.op.region_motion`/`region_textobject`/`region_linewise`
  split (the reusable seam replay rebuilds regions through).
- **Operator-pending records by wrapping completion.** `rec_motion`/
  `rec_textobject`/`rec_linewise` read `iota.op.__pending` (op name + count)
  *before* calling the real `complete_*` (which clears it), then build a
  self-contained `replay` closure. A delete finalizes immediately; a change
  (`op.after == "insert"`) defers, capturing the inserted text on `<esc>`.
- **Insert capture accumulates the typed text** (not a buffer slice). vim layers
  recording keymaps onto the neutral `insert` state (base leaves it empty, so they
  win) for `<cr>`/`<tab>`/`<bs>`/`<del>`/arrows, and wraps the self-insert
  fallback + `commit_text`; each delegates to the base behaviour, then records.
  `<esc>` in operator-pending/visual is bound by those states, so the base
  `<esc>` only finalizes a genuine insert session (a no-op when none is open,
  e.g. a cancelled `c`). Position-independent by construction.
- **Replay fans out to the current cursors** because the closures call the
  multi-cursor `iota.op.run` / `view:insert`. A change-with-insert replays as
  one undo node — the replay closure wraps itself in an undo group, the same
  shape the interactive edit gets from its session group (Slice D-2).
- **Hardening from the adversarial review** (2 confirmed defects, both fixed): the
  original `buffer:slice(start, caret)` capture re-inserted pre-existing text when
  the caret moved mid-insert (arrow keys resolve via the base map inside the
  empty insert state) and grabbed stale bytes when a sibling cursor edited before
  the primary. Switching to text accumulation fixes both: the record holds exactly
  what was typed, regardless of cursor positions, and in-session motion marks the
  record dirty rather than capturing garbage.

## 12. Open decisions / deferred

- **Key token notation** (§3) is proposed, not ratified — confirm the angle-
  bracket named-key form and modifier order before packages depend on it; it is
  a compatibility surface.
- **Default timeout** value (per-state, overridable; `timeout = false` disables —
  see §13).
- **`which-key`-style discovery** (showing pending-prefix candidates) — out of
  scope; the `desc` field reserves space for it.
- ~~**`E_STALE`** for raw offsets (D7 tail)~~ — **landed 2026-07-02 (Slice
  D-1)**: enforcement is per resumed command (versions recorded at park,
  checked on every positional call after resume; re-sync via positional
  mutations that passed their own check, `mark:position()`,
  `view:cursors()`, or `buffer:sync()` — mark-based mutations like
  `view:insert` succeed but do not re-sync). An operator
  region captured across a demoted command now raises rather than applying
  stale offsets; the safe path (marks + `transact`) is unchanged.
- Detailed multiple-cursor semantics → `docs/multiple-cursor-semantics.md`.
- Lua module/naming/error specifics → `docs/lua-stdlib-design.md`.

## 13. Paradigm neutrality (standing constraint)

**The goal, stated plainly:** give people enough first-class tools to build the
keymapping they want — vim, emacs, helix, kakoune, or something new — and don't
show a strong preference, in either the engine *or* the defaults. Two
obligations:

1. **Sufficiency.** The primitives must be expressive enough to model each
   paradigm without patching Rust.
2. **Neutrality.** No paradigm is baked into the engine, and the shipped
   *defaults* don't impose one (CLAUDE.md goal 5: minimal sensible defaults;
   vim/emacs are opt-in packages).

The neutrality test, applied to every change: *could a third party build
emacs/kakoune/helix bindings without patching Rust — and without fighting the
defaults?*

### 13.1 Engine ↔ package boundary

| Layer | Lives in | Contents |
|-------|----------|----------|
| **Engine (neutral mechanism)** | Rust (`InputRouter`, `Dispatcher`, core cursors) | per-view states + fallback; trie keymaps; candidate-map priority + `when`/fallthrough; pending sequence; the ambiguity timeout *mechanism*; count *accumulation* mechanism; dispatch as coroutines; cursors as `(anchor,head)` mark pairs |
| **Standard library (tools)** | Lua (`runtime/core`) | the `iota.state`/`keymap`/`command`/`operator`/`motion`/`textobject` registries and the `walk`; pure data + functions, all overridable |
| **Paradigm packages (policy)** | Lua (`runtime/vim`, `runtime/emacs`, …) | the actual model — vim's operator-pending + verb→object, emacs's modeless chords + `C-u`, kakoune/helix's selection-first verbs |
| **Baseline default** | Lua (`runtime/base`) | *minimal & neutral*: an `insert`/modeless state, basic motion, save/quit. Not a paradigm. |

### 13.2 Concept → primitive (sufficiency audit)

| Concept | vim | emacs | kakoune / helix | Primitive | Status |
|---|---|---|---|---|---|
| modal / modeless | many states | one state | few states | per-view state + fallback | ✅ |
| key sequences / prefixes | leader | `C-x C-s` | space-menu | trie keymaps | ✅ |
| verb/object **order** | verb→object | — | **object→verb** | order is package policy; engine is agnostic (operator-pending is a vim-package state) | ✅ |
| selections | visual | mark/region | **first-class multi** | cursors = `(anchor,head)` marks, N per view; `set_selections`/`extend`/`collapse_selections` + `apply_selection`; half-open, package owns inclusivity | ✅ (C-3a) |
| column / block edit | `C-v` | `C-x r` rectangles | multi-cursor native | neutral `block_selections` decomposer (core cursors) — a block *is* a cursor set; the visual-block state machine is vim policy | ✅ (D-5) |
| numeric argument | digits | `C-u` | digits | per-state digit count (`count="prefix"`, opt-in); `C-u` is a package command over per-view state | ✅ overridable |
| prefix timeout | flush on expiry | **never** | — | per-state `timeout = <ms> | false` | ✅ (fixed) |
| registers | `"x` + special (`"_`/`"0`/`"1-9`/`"-`/`"A`) | kill-ring / `C-x r` | `"x` | store: neutral core (C-2); selection: per-state `register = "prefix"` rule → `ctx.register`; the *special-register model* (black hole, numbered ring, small-delete, uppercase append) is package policy over the store; only count-multiplication is engine | ✅ (D-4, D-6a) |
| literal key argument | `m`/`` ` ``/`'`/`r`/`f`/`t`/`q`/`@` | `C-x r {c}` | `m`/`r`/… | binding-level `capture = true` → next key as `ctx.arg`; engine never learns its meaning | ✅ (D-6b) |
| marks / saved positions | `` `a ``/`'a`/`` `` `` | registers, `C-x C-x` | `` `a `` | core `MarkStore` (edit-remapped) via `buffer:create_mark`; the named-mark table + jump-back are package policy over capture + marks | ✅ (D-6b) |
| find-char motions | `f`/`t`/`F`/`T`/`;`/`,` | `C-s` char | `f`/`t` | a motion may be a *closure* (not just a name), so a find captures its `ctx.arg` char and composes with operators/visual/counts/`.`-repeat unchanged; direction/inclusivity are vim policy | ✅ (D-7) |
| cancel / quit | `<esc>` | `C-g` | `<esc>` | needs an engine "reset pending" the cancel key binds | ⚠️ tracked |
| repeat | `.` | — | — | `replay(ctx)` closure, replayed per current cursor; entirely in the vim package | ✅ (C-3b) |
| commands | `:` | `M-x` | `:` | `iota.command` registry + dispatch | ✅ |

### 13.3 Known neutrality deviations (to correct)

- **The default install currently imposes a vim-ish normal mode.**
  `keymap::install` loads `OPERATOR_CONFIG` (operator-pending, `d`/`c`, `dd`)
  into the *baseline*. That shows a strong preference. **Fix:** `runtime/core`
  (the neutral framework = the tools) stays default; the operator-pending
  *model* moves to a `runtime/vim` package loaded opt-in; `runtime/base` shrinks
  to a minimal neutral default. Interim until a package/config loader exists,
  `OPERATOR_CONFIG` is explicitly "the vim package sitting in the default slot,"
  not engine.
- ~~**Expose a Lua selection API**~~ **(resolved, C-3a.)** `view:set_selections`
  / `:extend` / `:collapse_selections` / `:set_primary` plus `cursors()` exposing
  `anchor`/`head`/`kind`/`primary`, and `iota.op.apply_selection` for
  object→verb. Proven by `selection_first_delete_via_public_api` (kakoune-style,
  no vim) and vim visual mode.
- **Register selection and `C-g`-style pending reset** must be Lua-drivable, not
  Rust-hardcoded, when built (C-2).

### 13.4 As-built (timeout neutrality, 2026-06-30)

A state opts out of the ambiguity timeout with `timeout = false` (emacs-style
prefixes that wait forever) or sets `timeout = <ms>`; the default is the
router's. `InputRouter::feed_key` reads it via `state_timeout`. This removed the
one neutrality deviation that actually *blocked* a paradigm (emacs `C-x …`).

### 13.5 Standard-library packaging (as-built, 2026-06-30)

The standard Lua is **authored as real `.lua` files under `runtime/` and
embedded at compile time** (`include_str!`). This gives Lua tooling
(highlighting, lint, the stdlib reads like the extensions it teaches) while
keeping a single self-contained binary and zero-fs tests. Disk/`runtimepath`
loading — for *user-installed* packages and `init.lua` — is a later, separate
concern (package management is post-1.0).

The files realize the §13.1 boundary physically:

```
runtime/
  core/   command.lua  keymap.lua  operator.lua  cursors.lua  -- neutral toolbox (always)
  base/   init.lua                                            -- minimal modeless default (always)
  vim/    init.lua                                            -- verb→object package (opt-in)
```

- `iota-lua`: `Dispatcher::install` loads `core/command.lua`; `keymap::install`
  loads `core/keymap.lua` + `core/operator.lua` + `core/cursors.lua` +
  `base/init.lua` (all neutral); `keymap::install_vim` loads `vim/init.lua`.
- The **library default is now provably neutral** — `baseline_default_is_neutral`
  asserts the default defines `insert` but neither `normal` nor any operator.
- The **binary**'s zero-config default is the cua package (§14, decision #33 —
  `Server::enable_cua_bindings` from `main.rs`); vim is `require("vim")` in a
  user's init.lua. Both are product choices of the binary, not the library. An
  emacs/kakoune package is a sibling `runtime/<name>/` loaded the same way.

## 14. The cua package — the release default (Slice G-2)

Decision #33 lands here: the no-config default becomes a neutral, modeless,
discoverable CUA/nano/vscode-style **package**, and vim is demoted from "dev
fallback" to an ordinary `require("vim")`. Everything below is package policy
over seams that already exist — the C-3a selection API, the F-5 clipboard
requests, the F-4 lifecycle commands, the E-4 preload mechanism. No engine
changes.

### Decisions

- **G2-1 (a sibling package, not base enrichment).** Base stays the minimal
  neutral seed every package builds on (§13). CUA behavior — selections that
  type-over, clipboard chords, `C-q` quit — is a *paradigm*, and putting it
  in base would leak it through the fallthrough chain into every other
  package's insert state (vim insert would suddenly paste on `C-v` and grow
  CUA selections on shift-arrows). `runtime/cua/init.lua` is a sibling of
  `runtime/vim`, preloaded as `"cua"`, loaded by `keymap::install_cua` /
  `Server::enable_cua_bindings`.

- **G2-2 (modeless: cua redefines the `insert` state).** Like vim, cua calls
  `iota.state.define("insert", …)` — but stays there. Its `fallback` and
  `commit` are **selection-replacing**: with a non-collapsed selection,
  typed/committed text deletes the selection first (one undo node, via the
  D-2 group holds), then self-inserts. Its state-scoped keymap carries every
  chord below, so nothing pollutes `iota.keymap.base`.

- **G2-3 (CUA selection semantics over the C-3a API).** `S-<left/right/up/
  down/home/end>` extend (anchoring at the caret if no selection), driven
  through the neutral `iota.op.extend` seam with package-local motions —
  exactly vim-visual's mechanism, different policy. `S-C-<left/right>`
  extend by word; `C-<left/right>` move by word (package-local
  whitespace-class word step; sharing it with vim's `w`/`b` is a noted
  cleanup, not a blocker). Plain arrows collapse the selection before
  moving; `<esc>` collapses; `<bs>`/`<del>` delete a non-collapsed selection
  instead of a character; `C-a` selects the whole buffer; `C-<home>`/
  `C-<end>` jump to buffer start/end.

- **G2-4 (clipboard with an internal-register fallback).** `C-c` copies the
  selection, `C-x` cuts it (one undo node), `C-v` pastes replacing the
  selection. Copy/cut write **through** to both the system clipboard
  (`iota.clipboard.write`, fire-and-forget P4-22) *and* the neutral unnamed
  register `"` — because a client may decline clipboard reads (the TUI has
  no read handler until OSC-52-read/arboard lands), and the flagship default
  must not have a paste that never works. `C-v` reads the clipboard (yields,
  P4-21); a `nil` answer falls back to the `"` register, so copy→paste
  always round-trips within a session, and external clipboard content wins
  whenever the client can actually provide it. Copy with no selection takes
  the whole current line, linewise (the vscode affordance — cheap and
  loved).

- **G2-5 (`C-q` is a server quit; the TUI intercept goes).** cua binds
  `C-q` → the F-4 `quit` command. The TUI's D-10-era local `C-q` intercept
  is **removed** — quit flows server → `Shutdown` → `is_running() == false`
  → clean teardown, same as every other client-visible behavior. Accepted
  risk: no client-local escape hatch if the server wedges (local transports,
  trusted server; kill the terminal). The debug client's client-side `:q`
  stays (it is the scriptable harness, not the product).

- **G2-6 (the no-config default swaps to cua).** `register_packages`
  preloads `"cua"` beside `"vim"`; the binary's zero-config fallback calls
  `enable_cua_bindings()` instead of vim. `enable_vim_bindings` stays (tests
  and dev muscle memory use it; `IOTA_CONFIG` pointing at a one-line
  `require("vim")` restores the old behavior). On load, cua sets a one-time
  status hint (`C-s save · C-o open · C-q quit`) — the nano-style
  discoverability nod until a real help surface exists.

- **G2-7 (known v1 gaps, accepted).** `C-o` (open via the F-5 prompt) works
  in prompt-capable clients but the TUI declines prompts until its modal
  prompt lands (G-4) — `iota <file>` remains the TUI's open path until then.
  No `C-f` find (search is Phase 7). Word-step logic duplicated from vim
  rather than shared. No `S-<pageup/pagedown>` extends, no multi-cursor
  chords (the API supports them; policy later).

### Tests

iota-lua (cua installed): shift-arrows grow a selection and typing replaces
it in one undo node; `<bs>` deletes a selection; plain arrow collapses;
`C-a` selects all; `C-left`/`C-right` word-hop; `C-c`+`C-v` round-trips via
the clipboard queue (write entry, read parks, resolve pastes); a declined
`C-v` falls back to the internal register; `C-x` cuts; copy-with-no-selection
takes the line. iota-server: `enable_cua_bindings` loads it; `C-q` over the
wire shuts the session down; the neutrality test still passes (the *library*
default remains bare base). Live smoke: `iota` with no config in a pty —
type, shift-select, `C-x`, `C-v`, `C-s`, `C-q`; verify vim is really gone
(no `<esc>` normal mode) and `require("vim")` in a config restores it.

### As-built (2026-07-08)

Shipped as designed. `runtime/cua/init.lua` redefines the modeless `insert`
state (selection-replacing `fallback`/`commit`, one state-scoped keymap;
nothing in `iota.keymap.base`); extends ride `iota.op.extend` with
package-local motion *closures* (nothing registered in the shared motion
registry, so nothing leaks into sibling packages). Selection-replace wraps
delete+insert in the D-2 undo-group holds — one undo restores the replaced
text. Copy/cut fan out to the clipboard *and* the `"` register; a declined
paste falls back (G2-4), pinned by a test. Cut with no selection cuts the
whole line, mirroring the linewise copy affordance. One token-form
correction against the design prose: the canonical modifier order is
ctrl-before-shift, so the word extends are `C-S-<left>`/`C-S-<right>`.
The TUI's local `C-q` intercept is gone (G2-5) — `cua_ctrl_q_quits_the_session`
pins the server-driven flow end to end. `main.rs` falls back to
`enable_cua_bindings`; `enable_vim_bindings` remains for tests/configs.
10 new tests (619 total); boundary/clippy/fmt clean. Live smoke in a pty:
the no-config default showed the discoverability hint, shift-selected and
cut "world", pasted it back through the internal-register fallback (the TUI
declines clipboard reads), self-inserted `x` after `<esc>` (vim provably
absent), and `C-q` quit through the server with clean teardown; a
`require("vim")` config restored `-- INSERT --` and `:q`.
