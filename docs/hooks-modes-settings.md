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

## Slice E-3: settings (design, expands DESIGN §10)

Status: drafted 2026-07-07. The settings hierarchy —
`iota.settings.define{ name, type, default, doc, scope }` and a get/resolve over
`global → workspace → mode → buffer-local` (DESIGN §10) — plus the E-2-deferred
`markdown` mode as the Phase 3 milestone (buffer-local settings + keybindings +
enter/exit hooks).

### Decisions

- **S-1 (Lua-owned store, Rust provides identity).** Settings resolution is a
  Lua responsibility (CLAUDE.md); `runtime/core/settings.lua` is a neutral tool
  (like `hook.lua`/`mode.lua`) holding the store keyed by scope instance —
  buffer id, a single implicit workspace, global — and resolving. Rust provides
  only scope identity (`buffer:id()`; workspace ids in Phase 11). One `install`
  load line, no Rust core change. Framework/content split as in E-1/E-2:
  `settings.lua` defines *no concrete settings*; the indent settings live with
  their consumer (`syntax.lua`), and bundled modes carry their own `settings`.

- **S-2 (resolution order).** buffer-local → active modes (highest category
  first, reusing E-2's `iota.mode.active` order) → workspace → global →
  definition default. **Mode scope is not a separate store:** a mode's
  `settings` table in its def *is* the mode-scope layer (E-2's inert M-7 field
  goes live), so activation/deactivation needs no settings bookkeeping —
  resolution just reads the active modes.

- **S-3 (define before use, type-checked).** `type ∈ { number, integer,
  boolean, string }` (Lua 5.4 `math.type` distinguishes integer). `define`/`set`
  type-check and **raise** on mismatch (programmer error, §9 convention);
  `get`/`set` on an undefined name raise. `default` is **optional** — omitting it
  (nil) lets a consumer layer its own fallback, which indentation relies on so
  the language default still shows through when nothing is set.

- **S-4 (set scopes; mode scope read-only).** `iota.settings.set(name, value,
  { scope, buffer, workspace })` writes global / workspace / buffer-local;
  mode-scope values live in the mode def and are not settable through `set`.
  Scope inferred: a `buffer` opt → buffer, else `scope`, else global. Workspace
  is a single implicit instance here (decision #9); **Phase 11** keys it by
  workspace id and resolves the active workspace from the view/client context —
  the `#[ignore]`d two-workspace core test stays the anchor.

- **S-5 (first consumer: indentation width).** `iota.syntax.indent_unit` now
  takes the *buffer* and resolves `indent_width` **over** the language default
  `indent_units[lang]`: with nothing set the nil default falls through to the
  language table (so the neutral `:set-language` path is unchanged), while an
  explicit `set-option indent_width N` (buffer/workspace/global) or a mode's
  `settings.indent_width` overrides it. Neutral `set-option`/`describe-setting`
  commands are the user/live-smoke surface (value coerced by the setting's type;
  a type error becomes a message, not a crash, since it is command-line input).

- **S-6 (markdown mode, the milestone).** The E-2-deferred `markdown` mode ships
  here: activates on `.md`/`.markdown`, contributes buffer-local
  `settings = { indent_width = 2 }`, a `<tab>` soft-tab keybinding that reads
  that setting, and `enter`/`exit` hooks (a `-- markdown --` indicator) — all
  three milestone features, in a grammar-less mode so it exercises the framework
  rather than tree-sitter.

- **S-7 (memoization deferred).** Resolution is direct — a buffer-table lookup
  plus O(active modes) reads. DESIGN §10's memoization/invalidation is deferred
  as an optimization: the reads are cheap, and correct invalidation (every set
  and every mode change) is the error-prone part best added under a profile.

**Deferred:** memoization; multi-workspace keying + active-workspace resolution
(Phase 11); `scope`-field *enforcement* (which scopes may set a given setting —
stored for introspection, not enforced); non-scalar setting types (tables /
enums); an `indent_style`/tabs-vs-spaces setting; and settings-change
events/observers.

### As-built (2026-07-07)

Shipped as designed. `runtime/core/settings.lua` (loaded after `CORE_MODE`,
before `CORE_SYNTAX`) is the framework; `indent_width` is defined in
`syntax.lua`; the `markdown` mode is in `base/modes.lua`. Resolution is direct
(no memo). `iota.syntax.indent_unit` took the buffer instead of a language name
(two call sites updated); with `indent_width` unset the nil default falls
through to `indent_units[lang]`, so the `:set-language` indent tests pass
unchanged. `set-option`/`describe-setting` are the neutral command surface.
5 tests in `iota-lua/keymap.rs`: default→global→workspace precedence,
type-mismatch/unknown-name raise, buffer>mode>default, `set-option` dropping a
rust buffer's indent 4→2 through `indent_unit`, and the markdown mode
(active + `indent_width = 2` + its `<tab>` soft-tab). Live smoke over
`iota --debug`: `describe-setting indent_width` reports `2` on a `.md` buffer;
`set-option indent_width 2` reindents a rust line from 4 spaces to 2.

**As-built gap (mode keybindings are not state-scoped).** A mode's `keybindings`
are one candidate map consulted in *every* state (below the state map, above
base). So markdown's `<tab>` soft-tab is shadowed by a package that binds
`<tab>` in the insert *state* (vim does), and it fires in states where nothing
else binds `<tab>` (vim normal). It behaves cleanly in the neutral base runtime
(base's `<tab>` lives in the base map, which the mode overrides). State-scoped
mode keymaps (`keybindings = { insert = {...}, normal = {...} }`) are the fix,
deferred until a mode needs them.

## Slice E-4: config loading (design)

Status: drafted 2026-07-07. `init.lua` as the entry point with `require` paths,
so a user's config *is* the same hook/mode/settings/keymap API the editor ships
with. Closes Phase 3. Grounded in the existing `Server::load_config` seam.

### Decisions

- **C-1 (init.lua is executed Lua, not data).** The config is `init.lua`, a Lua
  chunk run against the *same* runtime the editor is built from (via the
  existing `Server::load_config`) — so a user's config uses the identical
  `iota.hook`/`iota.mode`/`iota.settings`/`iota.keymap`/`iota.command` API the
  packages do (decision 13: configuration is pure Lua; no TOML/YAML).

- **C-2 (packages are `require`-able).** Shipped packages (vim; emacs when it
  exists) register as `package.preload["vim"]` loaders wrapping the compiled-in
  source, so `require("vim")` loads the package once (cached, idempotent —
  re-running the chunk only re-`define`s the same states/bindings). This is what
  lets the *config* choose paradigms rather than the binary. `install_vim`/
  `enable_vim_bindings` stay as the direct Rust API (tests, the no-config
  fallback). Verified: mlua's safe `Lua::new()` has `package`, `require`,
  `preload`, and a working `.lua` file searcher.

- **C-3 (discovery: XDG + override).** The config dir is `$IOTA_CONFIG` (explicit
  override) else `$XDG_CONFIG_HOME/iota` else `$HOME/.config/iota`; `init.lua` is
  `<dir>/init.lua`. `resolve_config_dir(iota_config, xdg, home)` is a pure
  function over the three env values (testable without touching process env).
  The dir is prepended to `package.path` (`<dir>/?.lua`, `<dir>/?/init.lua`) so a
  config can `require("my_module")` from beside `init.lua` — the "require paths".

- **C-4 (server mechanism, binary policy).** `iota-server` owns the mechanism:
  `Server::new` registers the package loaders; `Server::load_user_config(dir)`
  extends `package.path` and runs `<dir>/init.lua` if it exists (returning
  whether one was loaded). The binary owns policy: resolve the dir, call
  `load_user_config`, and on *no* config fall back to `enable_vim_bindings()` —
  the demo binary's zero-config default, usable out of the box. The library
  (`Server` with no config) stays paradigm-neutral; the vim fallback is the
  *binary's* convenience, replaced the moment a user writes an `init.lua`. A
  config that errors is logged and the editor still starts on the neutral base
  (decision 12 extended to config: no config error crashes the editor).

- **C-5 (load order).** Config runs after the neutral base + packages are
  installable, before the client attaches — so `init.lua` sees the full `iota.*`
  surface, and requiring a package layers it over base exactly as
  `enable_vim_bindings` did.

**Deferred:** `require`-ing packages from a search path on disk (only compiled-in
packages are preloaded; user modules load from the config dir); config
hot-reload; a `buffer-save`-style `config-loaded` hook; multi-file package
layout for the shipped packages (they stay single `init.lua` chunks); and a
sandboxed config environment (init.lua runs with full `iota.*` and stdlib
access, which is fine for a local single-user editor).

### As-built (2026-07-07)

Shipped as designed. `keymap::register_packages` sets `package.preload["vim"]`
(called from `Server::new`); `iota-server` gained `camino`/`fs-err` deps,
`resolve_config_dir` (pure), `Server::load_user_config` (extends `package.path`,
runs `<dir>/init.lua` via `fs_err`, `Ok(false)` on `NotFound`), and a
`ServerError::Config` variant. The binary resolves the dir from
`IOTA_CONFIG`/`XDG_CONFIG_HOME`/`HOME` before spawning the server thread and
falls back to `enable_vim_bindings()` when no config loaded. Verified up front
that mlua's safe `Lua::new()` has working `package.preload` *and* a `.lua` file
searcher, so no custom searcher was needed. 5 tests (`iota-server`):
`resolve_config_dir` precedence, `require("vim")` loading the package,
`load_user_config` running init.lua + returning true, absent → false, and an
init.lua `require`-ing a sibling module (the require path). Live smoke: an
`IOTA_CONFIG` init.lua that `require("vim")` + binds `C-g` runs the user command
(`C-g` inserts its text); `require("vim")` makes normal-mode `x` work; an empty
config dir falls back to vim. **This completes Phase 3.**
