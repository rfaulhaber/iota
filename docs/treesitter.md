# Tree-sitter Integration — Design

> Expands the `DESIGN.md` §12 sketch into an implementable design. Written
> 2026-07-06, ahead of Slice TS-1 (a Phase 6 pull-forward, like D-3 was for
> rendering). Where this document and `DESIGN.md` §12 disagree, this one wins;
> §12 stays as the summary.

## 1. Goals and constraints

Tree-sitter is a first-class citizen (CLAUDE.md goal 4): the syntax tree is
the primary model for understanding code structure. The constraints that
shape everything below:

- **Rust owns parsing and queries; Lua owns policy.** Query *compilation and
  execution* are Rust; Lua supplies query sources and consumes capture
  results in bulk — never per-node boundary crossings on hot paths.
- **The tree must never disagree with the text.** Stale highlights for a
  frame are acceptable; a tree that answers structural questions about text
  that no longer exists is not (DESIGN §12).
- **One mutation path.** Damage tracking (D-3) proved the shape: every
  consumer that reacts to edits derives its work from the buffer's single
  mutation path (`Buffer::apply` and undo/redo replay share it). The syntax
  layer must ride the same seam — no second bookkeeping path to drift.
- **Paradigm-neutral.** Structural *navigation and text objects* built on
  the tree are package policy; the tree, queries, and span tables are
  neutral engine/toolbox layers (keymap-state-mode.md §13.1).

## 2. Ownership and data model

```
iota-core          Buffer accumulates SyntaxEdit records (like Damage);
                   knows nothing about tree-sitter.
iota-treesitter    Language registry (compiled-in grammars) + Syntax:
                   parser, current tree, and the buffer version it reflects.
                   Depends on iota-core (Buffer text access, SyntaxEdit);
                   nothing depends on it except iota-lua.
iota-lua           SyntaxStore app-data: BufferId → Syntax. The Lua surface
                   (buffer:set_language / :language / :syntax_node_at).
runtime/core       Introspection commands (describe-node, set-language) —
                   neutral tools, not policy.
```

The tree lives *outside* the buffer: `iota-core` stays grammar-free, the
protocol never sees a tree, and a buffer without an attached language pays
only the (bounded) edit log.

**Grammars are compiled in** (v1: `rust`, `lua` — the two languages iota
itself is written in, so dogfooding exercises both). A dynamic grammar
loader (`.so`/`.wasm`) is explicitly out of scope until post-1.0; adding a
compiled-in language is a registry entry plus a Cargo dependency.

## 3. The edit stream: `SyntaxEdit`

Tree-sitter's `Tree::edit` needs byte offsets *and* `(row, byte-col)` points
for the edit's start, old end, and new end. Points are only cheaply
computable **at mutation time**: the start point must be resolved against
the store as it was when that individual change applied. So the buffer
records a `SyntaxEdit` per change on the single mutation path, exactly where
damage is recorded, and the syntax layer drains them:

- `start` is resolved against the pre-change store (`byte_to_line` +
  `line_to_byte`, byte columns — the same space tree-sitter uses).
- Both *end* points are derived from the change's own text (`Edit` carries
  the inserted or deleted text): advance the start point over the text's
  newlines. No post-hoc store queries, no second traversal.

`Buffer::take_syntax_edits()` drains the accumulated log in application
order. The log is **bounded**: past a cap (`SYNTAX_EDIT_CAP`) it stops
recording and marks itself overflowed; a drain that reports overflow tells
the consumer to reparse from scratch instead of replaying edits. This keeps
buffers with no syntax consumer at O(cap) memory forever, and makes "ten
thousand edits accumulated while detached" a full reparse rather than ten
thousand `Tree::edit` calls.

Undo/redo replay flows through the same path, so the tree tracks history
traversal with no special-casing.

## 4. Sync model: lazy, synchronous, version-stamped (v1)

`Syntax` carries the buffer version its tree reflects. Any syntax query
first calls `sync(buffer)`: drain the edit log, apply `Tree::edit` for each
record (or discard the tree on overflow), and reparse incrementally with the
old tree as the seed, reading text through the store's chunk iterator
(zero-copy; the `TextStore` trait grows `chunk_at_byte`, which a CRDT
backend can also satisfy). After `sync`, tree version == buffer version —
consumers never see a stale tree.

**This is a pull-forward simplification, stated plainly:** v1 parses
synchronously on the interactive path. Incremental reparses after keystroke
edits are sub-millisecond; the cost that can blow the budget is the *first*
parse (attach) of a large file. The DESIGN §12 background path — parse
against a snapshot in the background domain, hand the tree across on a
version-stamped channel, render from the last good tree — is the Phase 4/5
design once the server loop is async. The API shape is built for it now:
trees are version-stamped, the edit log drains incrementally, and no
consumer assumes the tree is current except through `sync`. Moving `sync`
off-thread changes its call site, not its callers.

Highlighting (TS-3) adds the one consumer where stale-but-fast beats
current-but-blocking; that is where the last-good-tree render rule lands.

**As-built (2026-07-10, Slice AL-1 — `docs/async-loop.md` AL1-6/7):** the
expensive case moved to the background exactly along this seam. An attach on
a buffer over `SYNC_PARSE_MAX` (64 KiB — the rust grammar measures ~4–5
MB/s, so this is ~15 ms inline, the tolerable ceiling for an explicit
command) snapshots the store (`TextStore::clone_box`), parses on the
scheduler (`parse_snapshot`), and installs on the main thread via
generation-stamped `Syntax::from_background` + `catch_up` over the edit log
accumulated since the snapshot; a `catch_up` overflow respawns from a fresh
snapshot. While pending, the buffer reads as detached — queries return their
detached shapes, highlighting renders unstyled (the `line_spans` version
guard, unchanged, is the "last good tree" rule in its degenerate no-tree
form). Under-threshold attaches, incremental keystroke `sync`, and the
overflow full reparse stay inline as this section describes; the four Lua
query methods still sync-on-access — a command that demands syntax pays for
the tree it asks for.

## 5. Lua surface

Per the boundary conventions (DESIGN §9): opaque handles, bulk results,
byte offsets.

**TS-1:**

- `buffer:set_language(name)` — attach a grammar and parse; raises on an
  unknown language (programmer error). `buffer:set_language(nil)` detaches.
- `buffer:language()` → language name or `nil`.
- `buffer:syntax_node_at(from[, to])` → `{ kind, from, to, named }` for the
  smallest named node covering the byte range, or `nil` when no language is
  attached (feature-testable state, not an error). Plain table, computed
  fresh per call: **no retained node handles in TS-1**, so there is nothing
  to go stale when the tree is replaced. `ancestors = true` in an options
  table returns the node plus its named ancestor chain (innermost first) —
  one crossing, bulk result.

Language *detection* (extension → language) is policy and belongs to the
mode/hook layer (Phase 3); until then attachment is explicit. The core
library ships two neutral introspection commands — `set-language <name>`
and `describe-node` (status-line report of the node chain at the caret,
emacs `treesit-inspect` / vim `:InspectTree` lineage) — so any client can
exercise the tree through `ExecuteCommand` without bindings.

**TS-2 (queries):**

- `buffer:syntax_captures(source[, { from =, to = }])` → bulk list of
  `{ capture, kind, from, to }` tables in start-byte order — every capture
  whose node intersects the byte range (whole tree when omitted). One
  crossing per call; compilation is cached per (language, source) VM-wide,
  so passing the same source string repeatedly costs one compile. Text
  predicates (`#eq?` / `#match?` / `#any-of?`) are evaluated against buffer
  text through the chunk iterator. `nil` when no language is attached
  (feature-testable); a malformed query source raises (programmer error).
- `iota.syntax.highlights_query(lang)` → the bundled highlights query
  source for a compiled-in language, `nil` when the language is unknown or
  ships none. Bundled queries ride the grammar registry, so grammar/query
  version mismatch stays a build error (§10).
- `iota.syntax.capture_groups` / `iota.syntax.group_for(name)` — the
  capture-name → highlight-group mapping, *policy in Lua*: the bundled
  grammars don't share a capture vocabulary (tree-sitter-rust uses upstream
  names like `function.method`; tree-sitter-lua uses nvim-style names like
  `method.call`, `conditional`, `repeat`), so normalization is a user-
  overridable table, resolved exact-name-first with dotted-segment fallback
  (`keyword.return` → `keyword`). `group_for` returns `nil` for unmapped
  captures; the consumer decides the fallback.
- `describe-captures` — neutral introspection command reporting the
  captures covering the caret with their resolved groups (the query layer's
  sibling of `describe-node`).

**Later slices:** retained node/cursor userdata for navigation (TS-4) must
carry the tree version and raise `E_STALE`-style on use after the buffer
advanced — same discipline as raw offsets across yields (D-1).

## 6. Highlighting (TS-3)

TS-3 makes the tree visible: per-line span tables recomputed from damage,
styled spans over the existing protocol render types, and an ANSI render in
the debug client. The protocol needed **no new wire types** — `StyledSpan`,
`StyleId`, and `StyleTableUpdate` have carried every line since the D-3
render slice (with a one-entry default palette); TS-3 populates them.

### 6.1 Decisions

| # | Decision | Rationale |
|---|----------|-----------|
| HL-1 | Span cache lives engine-side (`iota-lua` highlight store): `BufferId` → line → spans, stamped with the buffer version. | The render path must not cross into Lua per keystroke; the cache sits next to the `SyntaxStore` it syncs against. |
| HL-2 | Invalidation = render damage ∪ tree-sitter `changed_ranges` ∪ attach/detach full repaint. | Edit damage alone under-invalidates: `/*` typed on one line recolors every line below it. `changed_ranges` is computed during each incremental reparse and accumulated in `Syntax` across syncs (any consumer may sync; the highlighter drains at render). |
| HL-3 | Policy resolves at attach, in bulk: Rust hands the compiled query's capture names to `iota.syntax.styles_for(names)`; Lua maps capture → group (`group_for`) → theme spec (`iota.syntax.theme`); Rust parses the specs and interns the styles. One crossing, cold path. | Keeps capture vocabulary and colors user-overridable Lua data while the per-keystroke path stays pure Rust. Theme edits take effect on re-attach (v1 limitation). |
| HL-4 | Styles are interned in a VM-wide registry: ids from 1 (`StyleId(0)` stays the client default), new entries drained by the server and pushed as a `StyleTableUpdate` *before* the render message that references them. | Palette-driven rendering (DESIGN §6.3): spans carry indices, never inline colors. |
| HL-5 | The renderer merges highlight damage into buffer damage (`Damage::merge`) when building a delta. | Lines whose *highlighting* changed without a text edit must still be resent, or clients render stale colors forever. |
| HL-6 | Paint rule: captures painted in result order (start-byte order), later paint wins within a line. | Children are visited after parents at the same position, so the innermost/most-specific capture ends up on top — nvim-style, good enough for v1; revisit if a grammar's query order fights it. |
| HL-7 | Debug client renders spans as truecolor SGR sequences, emitted only for non-default styles. | Visible highlighting with zero polish budget; piped output stays clean for unstyled text. |

### 6.2 Data flow

```
edit → Buffer: damage + SyntaxEdit log            (single mutation path)
render →
  take_damage
  highlight refresh: Syntax::sync (drains edit log, accumulates
    changed_ranges) → invalidate cached lines → highlight damage
  merged damage picks the delta's lines (clamped to viewport)
  line_spans: one query run over the missing lines' covering byte
    range; captures clamped per line; runs coalesced → cache
  server slices line text at span boundaries → StyledSpans
  new interned styles → StyleTableUpdate (sent first)
```

The cache holds spans only for lines a render has visited; a snapshot
(scroll, resize) computes and caches its viewport on demand. Cache size is
bounded by visited lines; eviction is deferred until profiling says
otherwise. `attach`/`detach` set a full-repaint flag so the next render
resends the whole viewport styled (or unstyled) — attaching a language is
not a buffer edit and produces no damage of its own.

### 6.3 Theme (policy, `runtime/core/syntax.lua`)

`iota.syntax.theme` maps highlight group → spec:
`{ fg = "#rrggbb", bg = "#rrggbb", bold = true, italic = true, underline = true }`.
A malformed spec raises at attach (programmer error). The default theme
covers the groups the capture map produces; users override entries the same
way they override `capture_groups`.

### 6.4 As-built notes (TS-3, landed 2026-07-06)

- No protocol wire changes were needed; the golden corpus gained pins for a
  colored `StyleTableUpdate` and a three-span highlighted line (57 bytes
  encoded — the palette indirection keeps highlighted deltas well inside
  the DESIGN §6.3 budget).
- `Syntax::sync` accumulates `changed_ranges` rows across syncs (capped at
  256 ranges, collapsing to "all changed"); `Syntax::take_changed_lines`
  drains them. Accumulated rows stay mergeable with later render damage
  because line-shifting edits are structural and carry open-tail damage.
- Missing policy degrades cleanly: no `iota.syntax.styles_for` (core Lua
  not loaded) or an unthemed group → captures resolve to nothing → default
  styling, no errors. A language with no bundled highlights query attaches
  with no highlighter at all.
- Grammar-faithful gap: query patterns don't match inside `ERROR` nodes, so
  an *unterminated* `/*` renders mostly unstyled until closed. The
  invalidation path still resends the affected lines (verified live) —
  colors snap in when the comment terminates.
- `iota-server` render functions now take `&Lua` and scope their `Editor`
  borrows per phase, since highlight state lives in sibling app-data
  entries.

### 6.5 Background highlighting: measured and declined (2026-07-10)

`DESIGN.md` §12 prescribed highlighting as "a background-domain task
producing per-line span tables." With the async loop landed (AL-1) the
move was finally possible, so it was measured first — and the measurement
says no (the G5-4 contingency precedent):

On a 200 KiB rust buffer (release, `measure_highlight_phases`, a
permanent `#[ignore]`d harness in `highlight.rs`): per keystroke, the
**incremental reparse costs 409 µs**, invalidation ~0, and the **span
queries 31 µs**; a full 40-line viewport recompute after total
invalidation (attach install, `changed_all`) is **289 µs**, once per
event, ~7 µs/line. The §12 sentence targeted the wrong phase: the span
work it would move is under 5 % of the keystroke budget, while the cost
that actually scales with buffer size — the reparse — cannot leave the
render path without per-keystroke stale-text flicker, and at 409 µs it
fits the ≤1 ms budget with headroom (measured end-to-end: 666 µs p50).
Backgrounding the spans would *add* latency (job + doorbell + an
unstyled-then-styled double render per keystroke) to save microseconds.

Decision: keystroke highlighting stays interactive. The named
contingency if the reparse term ever blows the budget on huge buffers is
deferring `changed_ranges` accumulation off the hot frame (edit damage
alone renders the immediate frame; the cross-line invalidation catches up
a frame late) — not moving the span queries. Re-measure via the harness
when injections (TS-7) multiply the per-line query work, and at larger
viewport heights (~7 µs/line puts a 200-line repaint at ~1.4 ms — an
event cost, not a keystroke cost, but worth watching).

## 7. Retained node handles and structural objects (TS-4)

TS-4 gives Lua a *retained* handle onto one tree node — the navigation
surface TS-1 deliberately withheld — and builds the first structural editing
policy on top of it: `]f`-style motions and function text objects in the vim
package.

### 7.1 Decisions

| # | Decision | Rationale |
|---|----------|-----------|
| N-1 | A handle is `(buffer, tree epoch, buffer version, root-descent path)` — a re-derivation recipe, never a `tree_sitter::Node` (borrow-tied to the tree) and never a cloned tree (would answer questions about text that no longer exists). The path is the raw child-index route from the root; version match guarantees the same tree object, so re-resolution is exact. | The tree is replaced on every reparse; anything a handle retains must be checkable, not dangling. Same discipline as raw offsets across yields (D-1). |
| N-2 | Every method checks epoch + version first and raises `E_STALE` on mismatch. Handles are created only from a just-synced tree, so at birth handle version == buffer version. There is no revalidation: a stale handle is re-fetched via `buffer:syntax_node`, never patched. | Positions and structure are one thing; if the text moved, the node's identity is gone. The `E_STALE` prefix matches the D-1 guard so policy code handles both alike. |
| N-3 | The *epoch* is a VM-unique id minted per `Syntax` (per attach). Version alone cannot catch detach → re-attach: attaching is not a buffer edit, so the version does not move while the tree is rebuilt from scratch. | A handle from the previous attach must not resolve its path against an unrelated tree that happens to share a version stamp. |
| N-4 | Handle navigation is named-node-only (`parent`, `child(i)`, `child_count`, `children`, `next_sibling`/`prev_sibling`) plus `field(name)` for grammar field access (which may surface an unnamed node — field identity beats namedness for text objects). | Matches `syntax_node_at`'s named-only vocabulary; anonymous punctuation is noise for structural editing. Fields are how policy finds a function's `body` without hardcoding child positions. |
| N-5 | Search is queries, navigation is handles: next/prev-object motions run a generated kind query (`[(function_item)] @object`) through the TS-2 bulk-captures path; handles serve local moves only (ancestor climb, field access, sibling steps). | A DFS over handles is a per-node boundary crossing — exactly what §1 forbids on hot paths. Queries are compiled once (TS-2 cache) and return in bulk. |
| N-6 | Object *vocabulary* is policy data in Lua: `iota.syntax.objects[lang][name] = { kinds, body }`. The neutral core ships the table plus `object_at` / `next_object` / `prev_object` / `object_region` helpers; the vim package binds `]f` `[f` `af` `if` over them. An "inner" region is the `body` field's named-children span (falling back to the body, then the whole node). | Node kinds are grammar vocabulary, like capture names (TS-2): normalization lives in an overridable table, not in Rust. Any paradigm package — emacs, kakoune, helix — reuses the same helpers. |

### 7.2 Lua surface

- `buffer:syntax_node(from[, to])` → node handle for the smallest named node
  covering the byte range (syncs first), `nil` when no language is attached.
- `buffer:syntax_root()` → the root node's handle.
- Handle methods: `kind()`, `range()` → `from, to`, `parent()`, `child(i)`
  (1-based, named), `child_count()`, `children()` (bulk), `next_sibling()`,
  `prev_sibling()`, `field(name)`. Navigation returns new handles stamped
  with the same epoch/version; `nil` past the ends. Any call after the
  buffer advances (or the language is detached/re-attached) raises `E_STALE`.
- `iota.syntax.objects` / `object_at(buf, at, name)` /
  `next_object(buf, from, name)` / `prev_object(buf, from, name)` /
  `object_region(buf, at, name, inner)` — the neutral structural toolbox.

Handles compose with the demotion rules for free: a handle captured before a
yield carries its version, so a foreign edit while parked makes the *handle*
raise `E_STALE` — no separate guard integration needed.

### 7.3 As-built notes (TS-4, landed 2026-07-06)

- Handle methods never sync: a matching version *proves* the tree current
  (handles are minted only from a just-synced tree), so navigation is
  read-only and needs no `&mut Buffer`. Path resolution is O(depth) child
  walks; no `tree_sitter` type crosses out of `iota-treesitter`.
- `buffer:syntax_node` consults the D-1 stale guard (positional arguments);
  `buffer:syntax_root` is positionless and does not, like `buffer:text()` —
  its handle still goes stale with the version like any other.
- The object query is rebuilt per call (sorted kinds → stable string) rather
  than memoized on the spec table, so mutating `spec.kinds` in place can
  never pin a stale query; the engine's per-(language, source) compile cache
  absorbs the cost.
- `object_region(…, inner)` degrades body-children-span → body → whole node;
  both bundled grammars expose a `body` field on their function kinds.
- Injections did not land here and remain deferred (§10).

## 8. Indentation (TS-5)

TS-5 gives the tree its third consumer: computing what a line's leading
whitespace *should* be. The original TS-5 line item also named language
modes (detection → attach); that half needs the Phase 3 hook layer and
stays deferred (§10) — attachment remains explicit via `set-language`.

### 8.1 Decisions

| # | Decision | Rationale |
|---|----------|-----------|
| IN-1 | Indent *computation* is Lua policy over the TS-2 bulk-query path. The only engine addition is bundled indent query sources: `indents_query(lang)` in the registry, `iota.syntax.indents_query(lang)` in Lua — the exact shape of `highlights_query`. | Indent vocabulary, width, and unit are per-language, user-overridable data — the same policy shape as `capture_groups` and `objects`. The computation itself is one point-ranged query per line (the captures are the anchor's ancestor chain, O(depth)), and nothing rides a per-keystroke Rust path, so there is no engine cache to build. |
| IN-2 | Capture vocabulary, v1: `@indent.begin` (this node opens an indented region), `@indent.branch` (a line *starting* with this token sits one level shallower — closing delimiters, `else`, `elseif`, `end`, `until`), `@indent.ignore` (no opinion inside this node — strings). nvim-treesitter lineage; `@indent.dedent` / `@indent.align` / `@indent.auto` / `@indent.zero` are deferred until a grammar needs them. | The smallest set that indents both bundled languages correctly, including `} else {` lines, match arms, closure bodies, and Lua's keyword-delimited blocks. `@indent.ignore` exists because auto-indent inside a string *changes the string's contents* — silence is the only correct opinion. |
| IN-3 | The algorithm counts, it does not simulate: `level(line)` = the number of **distinct start lines** among `@indent.begin` nodes that contain the line's *anchor* (first non-blank byte; end of content when blank) and start on an earlier line — minus one when an `@indent.branch` token starts exactly at the anchor. An `@indent.ignore` node spanning the anchor from an earlier line yields `nil`: leave the line alone. | Counting containment against the current tree makes every line's indent independent of its neighbors' (possibly wrong) whitespace — reindenting one line never requires fixing the line above first. Collapsing begins per start line indents `foo(|| {` once, not three times. The branch rule fires only at line start, so `});` dedents while a trailing `}` mid-line does not. |
| IN-4 | Indents queries are hand-written and bundled in the crate (`crates/iota-treesitter/queries/<lang>/indents.scm`, `include_str!`): the grammar crates ship highlights queries but no indents queries. | Riding the registry keeps grammar/query drift a build-time failure like the other bundled queries (§10); crate tests compile both against their pinned grammars and pin known capture offsets. |
| IN-5 | Indent *material* is policy data: `iota.syntax.indent_units[lang]`, default four spaces. Reindenting replaces the whole leading whitespace run with `unit:rep(level)` — no tab-width arithmetic, no preservation of mixed tabs/spaces. | The settings hierarchy that should own this (DESIGN §2, `indent_width`) has no engine yet; a flat policy table is the same override surface as `theme`, and re-homing it under settings later is a data move, not an API change. Whole-run replacement makes the result deterministic regardless of what was there. |
| IN-6 | Neutral commands: `indent-line` (reindent every cursor's line) and `newline-and-indent` (insert `\n`, then reindent each resulting line); the base `<cr>` binding routes through the latter, degrading to a plain newline whenever anything in the chain is `nil` (no language, no indents query, no opinion). Caret placement falls out of mark bias: cursors carry `Bias::After`, so inserting the indent at line start pushes a line-start caret to first non-blank — no explicit cursor surgery. | Auto-indent on `<cr>` is paradigm-neutral (vim, emacs, and every GUI editor do it); packages get the same behavior from the same helpers. Reindenting *after* the newline lands (rather than computing indent into the inserted text) means the branch rule sees the token actually at line start: `<cr>` between `{` and `}` leaves the `}` line correctly dedented. |
| IN-7 | Unbalanced trees — the while-typing problem — get two recoveries. (a) Both queries capture `(ERROR) @indent.begin`: an unclosed construct parses as one flat `ERROR` node (no `block` exists to count), and the `ERROR` spanning the anchor from an earlier line contributes the one level that makes statements typed inside it indent. (b) A *blank* line whose anchor no capture reaches (the fresh line `<cr>` just opened — the `ERROR` ends at the last token, before the anchor) re-counts at the last content byte of the nearest non-blank line above, under the same begin/branch/ignore rules. | The flagship auto-indent moment is `<cr>` right after an unclosed `{`, and pure containment counting yields 0 there — tree-sitter's recovery gives the fresh line no containing node at all. Probing where the previous line *ends* is the structural version of vim's `autoindent`-plus-opener heuristic: an opener's begin-node starts on that earlier line (+1), a bare closer branch-dedents, a string still ignores. Both recoveries are inert in balanced files — `ERROR` doesn't exist and the primary count returns captures. |

### 8.2 Lua surface

- `iota.syntax.indents_query(lang)` → bundled indents query source, `nil`
  when the language is unknown or ships none (feature-testable).
- `iota.syntax.indent_units[lang]` — policy table, one indent level's text;
  `iota.syntax.indent_unit(lang)` resolves with the four-space default.
- `iota.syntax.indent_at(buf, line)` → indent level (integer ≥ 0), or `nil`
  when the engine has no opinion (no language, no query, or the anchor sits
  inside `@indent.ignore`).
- `iota.syntax.reindent_line(buf, line)` → rewrites the line's leading
  whitespace to `indent_unit(lang):rep(level)`; returns whether it edited.
  Line numbers are stable under reindentation (no newlines are added or
  removed), so multi-cursor reindent is "dedupe lines, reindent each" in
  any order.
- Commands: `indent-line`, `newline-and-indent`, and `describe-indent`
  (status-line report of the caret line's computed level — the indent
  layer's sibling of `describe-node` / `describe-captures`).

### 8.3 As-built notes (TS-5, landed 2026-07-06)

- IN-7 was added mid-slice: the first live smoke showed the flagship flow
  (`<cr>` after an unclosed `{`) not indenting, because tree-sitter-rust
  recovers `fn main() {` as a flat `(ERROR)` with no `block`, and the ERROR
  ends before the fresh line's anchor. `(ERROR) @indent.begin` plus the
  blank-line probe (both verified against real recovery spans) fixed the
  typing flow without touching the balanced-tree algorithm.
- `indent_at` runs at most two point-ranged queries per line (primary
  anchor, then the blank-line probe); each returns only the ancestor chain
  plus the token at the probe, so reindenting a whole buffer is O(lines ×
  depth) captures.
- Caret placement needed no code: cursor marks carry `Bias::After`, so
  deleting `[line_start, first_content)` leaves a line-start caret in place
  and inserting the replacement indent at the same offset pushes it to
  first non-blank.
- The vim package's insert-state `<cr>` wrapper calls the base binding as a
  function, so the base `<cr>` stays a function wrapping
  `iota.syntax.newline_and_indent` rather than a `run = "command"` string.
  Dot-repeat records the plain `"\n"`; a replayed insert session re-inserts
  the literal text without recomputing indentation (v1 fidelity gap).
- `iota.syntax.indent_units` defaults: rust four spaces (rustfmt), lua two
  (this repo's own runtime files) — user-overridable like `theme`.

Known v1 limits, accepted: continuation indent (chained method calls,
multi-line binary expressions, non-block match arms) is not modeled — such
lines get their enclosing block's level; `@indent.ignore` covers strings
only, so block-comment interiors reindent to the enclosing block level;
inside unbalanced code the `ERROR` recovery (IN-7) contributes a single
level, not the true nesting depth — depth snaps in once the construct
closes, same as TS-3's highlight gap.

## 9. Slice plan

| Slice | Scope | Verification |
|-------|-------|--------------|
| **TS-1** ✓ | `SyntaxEdit` log on the mutation path + `chunk_at_byte`; `iota-treesitter` crate (registry: rust, lua; `Syntax`: attach/sync/node_at); `SyntaxStore` + buffer Lua surface; core introspection commands; debug-client `:cmd`. | Incremental-vs-fresh equivalence under random edit batches (property test); point-arithmetic unit tests (multi-line, multibyte); undo/redo tree consistency; overflow → reparse; Lua-level node_at integration tests; live `describe-node` smoke. |
| **TS-2** ✓ | Query compilation/execution; bulk captures to Lua; capture-name → group mapping table (policy in Lua). | Highlights query over both grammars; capture offsets verified against known sources; text-predicate filtering; failed compile keeps syntax state; live `describe-captures` smoke. |
| **TS-3** ✓ | Per-line span tables versioned by buffer version; damage-driven recompute; protocol styled-span extension; debug client ANSI render. | Span table matches damage; golden-message additions; visible highlighting. |
| **TS-4** ✓ | Retained node handles (epoch+version-checked, §7); neutral structural-object toolbox; vim `]f`/`[f` motions + `af`/`if` text objects. | E_STALE on stale/detached/re-attached handle use; motion/text-object integration tests through the key pipeline; live `]f` + `dif` smoke. |
| **TS-5** ✓ | Indent engine (§8): bundled indents queries; Lua `indent_at`/`reindent_line`; `indent-line` / `newline-and-indent` / `describe-indent`; base `<cr>` auto-indent. | Indent tests per language through the key pipeline; `<cr>` auto-indent + no-language fallback; unbalanced-tree typing flow; live smoke. |
| **TS-6** | Grammar growth: markdown (block), toml, json — registry + highlights + capture-map/theme coverage; the grammarless markdown mode gains its grammar; toml/json language modes. | Registry/query-compile tests iterate every bundled language; per-grammar capture→group smoke; detection tests; live smoke on this repo's own `Cargo.toml`/`README.md`. |
| **TS-7** | Injections (§11): the layer forest inside `Syntax` — injection-query discovery, `set_included_ranges` layers, sync fan-out, per-layer style resolution, `line_spans` merge; markdown inline grammar + fenced code + toml front-matter. | Fence/emphasis/front-matter span tests at exact offsets; edit-driven range updates; unknown-language degradation; layer-version property under random edits; the §6.5 harness re-measured on markdown; live smoke on a fenced README. |

### 9.1 TS-6 design: grammar growth (2026-07-10)

| # | Decision | Rationale |
|---|----------|-----------|
| TS6-1 | Grammars added: **markdown** (`tree-sitter-md` 0.5, **block grammar only**), **toml** (`tree-sitter-toml-ng` 0.7), **json** (`tree-sitter-json` 0.24). Python and friends wait for demand. | Dogfood-driven: this repo is .rs/.lua/.md/.toml. `tree-sitter-md` splits block/inline by design — the inline grammar *is* an injection layer and waits for TS-7, so markdown highlights headings, fences, lists, and block structure now, and code-fence interiors light up when injections land. json is a near-trivial grammar that keeps the registry's smallest-case honest. All three resolve against tree-sitter 0.25 (verified by dry-run). |
| TS6-2 | The registry stays a match statement (5 entries). | A table/macro pays for itself around ten languages; revisit then, with dynamic loading (§10). |
| TS6-3 | Capture coverage is curated per grammar: each bundled highlights query's actual capture names are enumerated (a test does this — coverage is checked, not guessed), and `runtime/core/syntax.lua`'s `capture_groups` + `theme` gain the missing groups (markdown's `markup.*`/`punctuation.special` vocabulary in particular). `group_for`'s dotted-segment fallback stays the safety net; an unthemed capture still degrades to default styling, never errors (TS-3 rule). | The two shipped grammars already exposed vocabulary drift (upstream vs nvim naming); three more grammars triple it. Enumerate-and-cover beats discovering gaps one unstyled token at a time. |
| TS6-4 | The E-3 **markdown mode gains its grammar**: enter/exit become `set_language("markdown")`/`(nil)` like every `language_mode`, and its settings + `<tab>` keybinding payload stay — it remains the bundled example of a multi-feature mode. `toml`/`json` become plain `language_mode` entries (`.toml`; `.json`). | The mode was written grammarless because no grammar existed ("markdown waits" — that wait ends). Keeping its extra payload preserves the framework demonstration the E-slices built it for. |
| TS6-5 | No indents queries for the new three (the `Option` registry already models that); markdown/json indentation flows through the no-language fallback. | Indents queries are hand-written (IN-4) and none of these languages has block-indent conventions worth the authoring cost today; a toml/json `indents.scm` is a welcome follow-up if editing them ever chafes. |

**As-built (TS-6, 2026-07-10).** Landed as designed; the curation facts,
recorded so a grammar upgrade has a baseline:

- Registry symbols: `tree_sitter_md::LANGUAGE` + `HIGHLIGHT_QUERY_BLOCK`
  (note the crate's non-standard singular-`HIGHLIGHT` `_BLOCK` name — the
  inline grammar and its query stay unused until TS-7);
  `tree_sitter_toml_ng`/`tree_sitter_json` follow the usual
  `LANGUAGE`/`HIGHLIGHTS_QUERY` shape.
- Enumerated captures (pinned by the coverage-guard test so a crate
  upgrade that renames captures fails loudly): markdown-block
  `text.title/.literal/.uri/.reference`, `punctuation.special/.delimiter`,
  `string.escape`, `none`; toml `type property string boolean comment
  number string.special operator punctuation.*`; json `string.special.key
  string number constant.builtin escape comment`.
- New groups + theme: `heading` (bold red), `link` (cyan underline),
  `raw` (green); `string.special.key → property` is a deliberate override
  of the dotted fallback so JSON keys read distinct from string values.
  Markdown's `@none` (fence interiors) is deliberately unmapped — that is
  TS-7's injection surface.
- Footprint: ~1 MB aggregate debug-rlib growth, dominated by markdown;
  json near-trivial as intended.
- Live smoke over the async read path (AL2-4): this repo's `Cargo.toml`
  renders 21 styled lines via detection → mode → toml grammar;
  `README.md` activates the markdown mode and paints `# iota` as a bold
  heading with the marker in punctuation gray.

## 10. Open decisions / deferred

- **Language modes / detection** (extension → language, automatic attach):
  needs the Phase 3 hook layer; until then attachment stays explicit via
  `set-language`. This is the deferred half of the original TS-5 line item.
  *(Landed via the E-slices: the mode framework (`runtime/core/mode.lua`)
  detects by extension/shebang on `buffer-open` and the bundled language
  modes attach grammars — see `docs/hooks-modes-settings.md`.)*
- **Injections** (markdown → code fences, etc.): tree-sitter's injection
  queries imply multiple trees per buffer. Deferred to TS-5+; the
  `Syntax`-per-buffer model generalizes to a small forest keyed by injection
  range without changing the buffer-side seam. *(Next up as TS-7 once TS-6
  ships the markdown grammar whose block/inline split is built for it.)*
- **Parse cancellation/budget**: irrelevant while sync is synchronous;
  becomes the progress-callback + cancellation-token pattern (CLAUDE.md
  handoff rules) when parsing moves to the background domain.
- **Grammar versioning**: compiled-in grammars pin their versions in
  `Cargo.lock`; a mismatch between grammar and bundled queries is a build
  error, not a runtime condition. Revisit with dynamic loading.
- **`describe-node` output shape** is debug-grade, not a stability surface.

## 11. Injections (TS-7)

Multiple trees per buffer, realized as the "small forest keyed by
injection range" §10 promised — living **inside** `Syntax`, so the
buffer-side seam (`SyntaxStore: BufferId → Syntax`, `sync(buffer)`,
`take_changed_lines`) does not change shape. Driver: markdown — fenced
code blocks in the fence's language, the `markdown_inline` grammar over
paragraph interiors (tree-sitter-md splits block/inline for exactly
this), and toml front-matter (`plus_metadata`) riding TS-6's grammar.

### 11.1 Decisions

| # | Decision | Rationale |
|---|----------|-----------|
| TS7-1 | **Layers live inside `Syntax`**: `layers: Vec<Layer>` where a `Layer` is `{ language, parser, tree, ranges }` — one layer per injected **language**, all its regions sharing one tree via `Parser::set_included_ranges` (buffer-global offsets). The root tree is unchanged. | One-layer-per-language is the standard shape (all rust fences share a tree); layer count stays O(distinct languages), not O(fences). Keeping the forest inside `Syntax` honors the §10 seam promise — consumers still see one handle. |
| TS7-2 | **Discovery is the root grammar's injections query, engine-side.** After a root reparse, the query runs over the whole root tree; per match the language resolves from the static `#set! injection.language` value or the `@injection.language` node's text (fence info strings), lowercased, against the registry. **Unknown language → the region is skipped silently** (```brainfuck stays unstyled; html/yaml/latex injections vanish until such grammars exist). | The query vocabulary is tree-sitter's own; resolving info strings dynamically is what makes fences work. Registry-gated skipping is the same degradation rule as unmapped captures (TS-3): absence of support never errors. A Lua policy hook over which injections activate is future work, not v1. |
| TS7-3 | **Depth bounds itself through the registry**: layers spawn only from languages with a registered injections query — v1 registers them for `markdown` (block) and `markdown_inline` only. The effective forest is root → {fence languages, inline} → (nothing: rust/lua/toml/json have no injections query). | No artificial depth counter to maintain; the bound is a fact of the registry. When rust doc-comment injections are wanted someday, registering rust's query *is* the opt-in, and this decision gets revisited with a real cap. |
| TS7-4 | **Sync fan-out**: the root drains the edit log once and keeps the batch. If the root reparsed, injections are re-discovered; per language: vanished → drop layer; new → create (fresh parse over its ranges); surviving → splice the kept edit batch into the old layer tree, `set_included_ranges(new_ranges)`, and reparse with the old tree as seed (the nvim-proven shape; if it misbehaves for some grammar the fallback is a fresh parse — layers are bounded by injected content, not buffer size). A reparsed layer folds its whole range set into the changed-lines accumulator (over-invalidation; fences are small). | Edits are buffer-global `InputEdit`s, valid against every layer's tree since included ranges are buffer offsets. Draining once and reusing the batch keeps the single-consumer edit log intact. |
| TS7-5 | **Style resolution stays cold-path Lua, now lazy per language**: the buffer's `Highlighter` grows per-layer-language style maps, resolved through the existing `iota.syntax.styles_for` policy the first time a layer language appears in `refresh` (where `&Lua` is in hand). Layer queries compile through the existing `QueryCache`. | The engine cannot call Lua from `sync` (iota-treesitter is Lua-free); `refresh` is the established seam where policy crossings happen. Lazy-per-language keeps attach cost flat for buffers that never inject. |
| TS7-6 | **`line_spans` merges layers after the root**, per line: root captures first, then each layer whose ranges intersect the line, in discovery order — HL-6's later-paint-wins makes layer spans override the root's `@none` fence interiors with zero new paint machinery. | The merge rule already existed; injections just feed it more spans in the right order. |
| TS7-7 | **v1 non-goals, stated**: structural navigation / text objects / indentation read the root tree only; layers always parse inline during sync (bounded by injected content — a background-parsed root's install catch-up spawns its layers synchronously; noted for re-measurement); the inline grammar is registry-internal (`markdown_inline` — no extension, no mode, reachable by `set-language` but pointless). | Drilling navigation into layers is real design work with real payoff (fence-aware text objects) that deserves its own slice once highlighting proves the forest. |

### 11.2 Tests

Fence e2e (a ```rust fence's `fn` renders the keyword style at exact
offsets); inline emphasis through the `markdown_inline` layer; toml
front-matter keys styled via `plus_metadata` → toml; unknown fence
language stays unstyled with no error; typing inside a fence updates its
spans (and only its lines invalidate); adding/deleting a fence
creates/removes coverage; a random-edit property run keeps every layer's
tree consistent with the buffer (spans never reference out-of-range
bytes); the §6.5 harness re-measured on a fence-heavy markdown buffer
(the per-line query work now multiplies by intersecting layers); live
smoke: this repo's README with a fenced example, fence interior painted.

### 11.3 As-built (TS-7, 2026-07-10)

Landed — after the §6.5 harness caught the design's performance model being
wrong by two orders of magnitude, in-slice. The record, because the *how*
matters more than the *what* here:

- **First implementation (faithful to TS7-1/2/4)**: one tree per injected
  language over `set_included_ranges`, whole-tree discovery per reparse.
  Functionally green — every span test passed — and the harness measured
  **144 ms per keystroke** on 200 KiB of fenced markdown. The decomposition:
  the `markdown_inline` layer's seeded reparse over its 1384 included
  ranges cost 116 ms, whole-tree discovery 24 ms. The decisive experiment:
  a *pure-shift* reparse (correctly spliced seed tree, arithmetically
  shifted ranges, content untouched) cost the same ~103 ms — **tree-sitter's
  incremental reuse fails entirely for multi-range single-tree layers**,
  so the one-tree-per-language economy is intrinsically O(document) per
  keystroke. A fresh parse of one region measures 29 µs.
- **TS7-1 amended — per-region trees**: a `Layer` now holds
  `regions: Vec<Region>` (one small unseeded tree per injected region;
  29 µs parses, seeds can't survive membership changes anyway). The public
  surface is unchanged (`ranges()` mirrors, `captures` merges per
  intersecting region in start-byte order).
- **TS7-2 amended — discovery scoped to the changed window** on the
  keystroke path (`QueryCursor::set_byte_range` over root changed_ranges ∪
  edit spans); whole-tree discovery only at attach/overflow/catch-up.
- **TS7-4 amended — incremental region maintenance**: edit-touched regions
  drop and rebuild from in-window discovery; untouched regions get
  `Tree::edit` splices plus pure-arithmetic range shifting (no rope
  queries — those alone cost 800 µs/keystroke). Guards the tests forced:
  window-discovered ranges supersede overlapping stale kept regions (an
  out-of-window edit can reshape a fence's extent), boundary duplicates
  dedupe, untouched in-window regions not re-found are retained (never
  unstyle live text). A `#[cfg(test)]` reparse counter pins the shape: a
  prose edit reparses zero fence regions.
- **Result**: reconcile is **326 µs** (under the plain-rust sync p50). The
  fenced-markdown keystroke sync p50 is **~2 ms**, of which ~1.3 ms is the
  **root markdown block grammar's own incremental reparse** — a cost that
  arrived with TS-6's grammar, exists without any injections, is a
  property of tree-sitter-md's external scanner, and scales linearly
  (≈0.3 ms at a realistic 30 KiB doc — in budget; the 200 KiB stress case
  exceeds it ~2×). The §6.5 deferred-`changed_ranges` contingency is the
  named lever if large-markdown editing ever matters; the injections
  machinery is no longer the term that scales.
- `@none` gained nvim-style clear-paint semantics (a necessary render fix:
  the block grammar double-captures fences as `@text.literal` + `@none`,
  so without clearing, the outer literal leaked onto fence interiors and
  unknown-language fences rendered green instead of plain).
- Inline-layer vocabulary curated like TS-6: `text.emphasis → emphasis`
  (italic), `text.strong → strong` (bold), the rest riding existing groups;
  pinned in the coverage-guard test.
- Live smoke: heading bold-red with italic emphasis, `raw`/strong inline
  styles, fence markers gray with the info string styled, and `pub fn`
  inside a rust fence painted in keyword purple by the fence layer —
  root, inline layer, and fence layer all painting in one screen.
- 772 workspace tests (15 new across the slice); the harness now runs both
  sources permanently.
