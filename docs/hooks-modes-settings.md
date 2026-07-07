# Phase 3 — Settings, Modes, Hooks (design)

Status: drafted 2026-07-07. Phase 3 is the layer that makes the now-playable
editor *pleasant and configurable*: open `foo.rs` and it highlights/indents
itself, `.md` files get markdown behaviour, and users configure all of it from
`init.lua`. Three subsystems, built bottom-up:

| Slice | Subsystem | Delivers |
|-------|-----------|----------|
| **E-1 (this doc's focus)** | Typed hook system | Ordered, error-isolated, multi-handler named events; the `buffer-open` event fired on file load. |
| **E-2** | Mode system | `iota.mode.define` + file-type detection (extension/shebang); a `rust`/`lua`/`markdown` mode. **Payoff:** opening a file auto-attaches its language (tree-sitter highlight + indent) with no `:set-language`. |
| **E-3** | Settings hierarchy | `settings.define`/resolve (global → workspace → mode → buffer-local, DESIGN §10); buffer-local settings a mode contributes. |

Bottom-up because modes *are* hook subscribers that contribute settings: E-2
needs E-1's `buffer-open`, and modes carry settings from E-3.

## Slice E-1: the typed hook system

The neutral event bus. Generalizes the §4.1 single-handler state hooks
(`on_enter`/`on_exit`) — which the state-hook doc explicitly deferred
"multi-handler ordering/dependencies/error-isolation" to here — into named
events with *many* ordered, isolated handlers. State hooks stay as they are (a
view-transition convenience); this is the general system modes and user config
subscribe to.

**Module (`runtime/core/hook.lua`, a neutral tool like `command`/`keymap`):**

- `iota.hook.add(event, handler, opts?)` — register `handler(event_table)` for a
  named `event`. `opts`: `{ id = "name", after = id|{ids}, before = id|{ids} }`
  for ordering; returns an id (defaulting to an auto-id) for removal. Unknown
  event names are fine — an event is just a string key; `add` creates the list.
- `iota.hook.run(event, payload?)` — fire every handler for `event` in
  dependency order, passing `payload` (a table, default `{}`). **Error-isolated:**
  each handler runs under `pcall`; a failing handler is reported
  (`iota.message` / logged) and its siblings still run (DESIGN §8.3: "a failing
  hook handler never prevents sibling handlers"). Returns nothing (fire-and-forget).
- `iota.hook.remove(event, id)` — unregister one handler.
- `iota.hook.handlers(event)` — introspection: the ordered id list.

**Ordering:** handlers carry optional `after`/`before` id dependencies; `run`
resolves a stable topological order (registration order as the tiebreaker, and
when there are no deps at all). A cycle is reported once and falls back to
registration order rather than raising.

**Handlers are synchronous Lua** run inside `run`, which itself runs inside
whatever command fired the event — so a handler that yields demotes that command
(the §4.2 two-domain rule), no special machinery. Async handlers are a later
concern; v1 handlers do quick synchronous work (attach a language, set a
setting, add a keymap).

**The `buffer-open` event (wired in E-1):** fired by the neutral `edit` command
after a successful load, with `{ view, buffer, path }`. This is the seam E-2's
modes hang activation off. (The initial empty buffer fires nothing — it has no
path/type; a mode attaches when a real file is opened.) Firing is pure Lua in
the `edit` command — no Rust change. Other typed events (`buffer-save`,
`mode-enter`/`mode-exit`) arrive with the subsystems that need them.

**Verification:** `hook.run` fires handlers in dependency order; a throwing
handler is isolated and siblings still run; `after`/`before` order; `remove`
works; a cycle degrades gracefully; and `:e <file>` fires `buffer-open` with the
right payload (a test handler records the path). Tests in `iota-lua/keymap.rs`
using the existing `runtime_define`/`feed_command` harness.

**Deferred (E-1 gaps):** async handlers, `before`/`after` across *events*
(only intra-event ordering), priority classes beyond explicit deps, and routing
the §4.1 state hooks through this system (they stay standalone for now).

## Slice E-2: modes (design, expands DESIGN §8.3)

Status: drafted 2026-07-07. The visible Phase 3 payoff — open `foo.rs` and it
highlights and indents itself with no `:set-language`. A mode is a named bundle
`iota.mode.define(name, { category, activate, settings, keybindings, hooks })`
(DESIGN §8.3); the framework detects a buffer's type on the E-1 `buffer-open`
seam and activates matching modes, each contributing a keymap (at its category
priority) and running its `enter` hook.

### Decisions

- **M-1 (framework vs. content).** The neutral *framework* is a core tool,
  `runtime/core/mode.lua` (`iota.mode.*`, detection, activation, the walk
  contribution, categories, the `mode-enter`/`mode-exit` events) — a sibling of
  `hook.lua`/`command.lua`, loaded after `CORE_HOOK` (it registers a
  `buffer-open` handler and fires typed events). The *bundled* `rust`/`lua`
  language modes are **defaults**, `runtime/base/modes.lua`, loaded after
  `BASE`. So a minimal embedder can load core (get the framework) and define
  its own modes; base ships the auto-attach defaults. This mirrors the existing
  split: `syntax.lua` holds neutral per-language *data* in core, while the
  *decision to auto-attach rust for `.rs`* is a default in base.

- **M-2 (active modes keyed by buffer, ordered).** `iota.mode.__active[buf_id]`
  is an array of active mode names, ordered by **descending category priority,
  then registration order** (DESIGN §8.3). Buffer-keyed because a mode reflects
  the file's *type*: two views on one buffer share its modes (like vim's
  named-mark table, §9.5). Categories are data — `iota.mode.categories =
  { language = 1, service = 2, completion = 3, ui = 4 }` (higher wins,
  UI > completion > service > language) — user-extensible.

- **M-3 (detection).** `activate` is either a **table**
  `{ extensions = {...}, shebang = "<lua pattern>" }` (declarative: exact match
  on the lowercased path extension; the shebang pattern matched against a `#!`
  first line) or a **function** `activate(info) -> bool` (the escape hatch for
  filename globs, modelines, content sniffing). `info =
  { path, extension, first_line, buffer }`, computed once per open.

- **M-4 (activation diff on `buffer-open`).** One framework handler (id
  `mode-activation`) recomputes the desired set and **diffs** it against
  `__active`: exits modes no longer desired (their `exit` hook, then the
  `mode-exit` event), enters newly desired ones (their `enter` hook, then
  `mode-enter`), and stores the new ordered set. Re-opening the same type does
  not churn (`rust`→`rust` leaves rust active and its grammar attached);
  switching type swaps (`rust`→`lua`). Each per-mode hook runs under `pcall`
  (framework-level isolation mirroring the hook bus) so one broken mode never
  blocks the others; the `mode-enter`/`mode-exit` events are isolated by the bus
  itself.

- **M-5 (keymap contribution, zero Rust).** `iota.keymap.walk` inserts each
  active mode's `keybindings` as a candidate map, between the state map and base
  in `__active` order (already priority-sorted, DESIGN §8.1 step 2). Guarded so
  a runtime with no mode system still walks. This is the *only* edit outside the
  new files — the Rust router is untouched because the walk `ctx` already
  carries `buffer` (Slice B).

- **M-6 (language modes: enter attaches, exit detaches).** The bundled
  `rust`/`lua` modes' `enter` calls `buffer:set_language(name)` and `exit` calls
  `buffer:set_language(nil)`, so switching a buffer's file type leaves no stale
  grammar. Highlighting/indent then ride the existing TS-3/TS-5 machinery
  unchanged — attaching via a mode is identical to a manual `:set-language`.

- **M-7 (settings inert until E-3).** `spec.settings` is accepted and stored but
  not resolved — the settings hierarchy is E-3. Documented as the seam so the
  mode-def shape is stable now.

**Deferred to E-3:** a `markdown` mode (no bundled grammar, so
`set_language("markdown")` would raise; markdown demonstrates buffer-local
settings + keybindings, which need E-3 and no grammar); `spec.settings`
resolution; `when`-predicate conflict resolution between same-category modes
(the pipeline already falls through on a false `when`, but no bundled mode uses
it yet); a `buffer-save` typed event; and routing the §4.1 state `on_enter`/
`on_exit` through this system.

### As-built (2026-07-07)

Shipped as designed. `runtime/core/mode.lua` is the framework (loaded after
`CORE_HOOK`); `runtime/base/modes.lua` bundles the `rust`/`lua` language modes
(loaded after `BASE`/`CORE_SYNTAX`). The only edit outside the two new files is
the `iota.keymap.walk` candidate-map insertion (M-5) — the Rust router is
untouched, as M-5 predicted, because the walk `ctx` already carried `buffer`.
`iota.mode.active(buffer)` and `iota.mode.candidate_keymaps(buffer)` are the
introspection/walk seams. Detection lowercases the path extension so `Foo.RS`
matches `rs`. Live smoke over the debug client: `iota --debug main.rs`
highlights `fn`/`let` purple, `main` blue, `42` orange with no `:set-language`;
`.lua` files (or a `#!…lua` shebang) attach lua; `:e other.lua` on a rust buffer
swaps grammars (rust exits/detaches, lua enters/attaches). 7 tests in
`iota-lua/keymap.rs`: extension attach, shebang-without-extension, type swap,
mode keybinding through the walk, higher-category-wins, `mode-enter`/`mode-exit`
events, and broken-hook isolation.

## Slice E-3: settings (roadmap, expands DESIGN §10)

`iota.settings.define{ name, type, default, doc, scope }` then get/resolve over
global → workspace → mode → buffer-local. Pure resolution over
`(workspace, buffer, active modes)`, memoized, invalidated on scope change. The
Phase 1 `#[ignore]`d two-workspace test is the forward-compat anchor. Modes from
E-2 contribute buffer-local settings (e.g. `indent_width = 4`).

## Config loading (folds in across E-1..E-3)

`init.lua` as the entry point with `require` paths, so a user's config *is* the
same hook/mode/settings/keymap API the editor ships with. The root binary's
current `enable_vim_bindings` becomes "load the user's `init.lua`, which chooses
packages" (DESIGN, `load_config` already exists as the seam).
