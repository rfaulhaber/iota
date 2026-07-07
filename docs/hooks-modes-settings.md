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

## Slice E-2: modes (roadmap, expands DESIGN §8.3)

`iota.mode.define(name, { category, activate, settings, keybindings, hooks })`.
A `buffer-open` handler (installed by the mode framework) evaluates every mode's
`activate` predicate (`{ extensions = {...}, shebang = "..." }`) against the
event's `path`/first line and activates matches: contributes the mode's keymap
(as a candidate map at its category priority — the §6 pipeline already supports
this), applies its settings (E-3), and runs its `enter` hook. The bundled
`rust`/`lua` modes' `enter` hook calls the existing `buffer:set_language`, so
**opening a file auto-highlights and auto-indents** — the visible Phase 3 win.
Mode categories/priority and `mode-enter`/`mode-exit` events land here.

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
