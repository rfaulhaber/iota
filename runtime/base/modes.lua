-- iota baseline: the bundled language modes (docs/hooks-modes-settings.org §E-2).
--
-- Defaults over the neutral mode framework (runtime/core/mode.lua): opening a
-- recognized file auto-attaches its tree-sitter grammar, so it highlights and
-- indents with no `:set-language` — the visible Phase 3 payoff. These are
-- paradigm-neutral (an emacs or kakoune package wants highlighting too), so they
-- live in base, always loaded, rather than in a keybinding package.
--
-- A language mode's `enter` attaches the grammar and its `exit` detaches it, so
-- switching a buffer's file type (`:e other.lua`) leaves no stale grammar
-- (M-6). Only languages with a bundled grammar belong here (set_language raises
-- on an unknown one). The markdown mode still attaches its grammar (TS-6 added
-- one) but hand-rolls its hooks rather than using the helper, because it also
-- demonstrates a buffer-local setting and a keybinding.

local function language_mode(name, extensions, shebang)
  iota.mode.define(name, {
    category = "language",
    activate = { extensions = extensions, shebang = shebang },
    hooks = {
      enter = function(payload) payload.buffer:set_language(name) end,
      exit = function(payload) payload.buffer:set_language(nil) end,
    },
  })
end

language_mode("rust", { "rs" })
language_mode("lua", { "lua" }, "lua")
language_mode("toml", { "toml" })
language_mode("json", { "json" })

-- Markdown: the Phase 3 milestone mode (E-3), the bundled example of a
-- multi-feature mode. It attaches its grammar like every language mode (TS-6
-- added the block grammar) and, on top of that, carries a buffer-local setting
-- (`indent_width = 2`), a `<tab>` soft-tab keybinding that reads that setting,
-- and a filetype indicator — so its hooks fold the grammar attach/detach in by
-- hand rather than delegating to `language_mode`. Together with the plain
-- language modes above, the bundled modes cover every mode feature.
iota.mode.define("markdown", {
  category = "language",
  activate = { extensions = { "md", "markdown" } },
  settings = { indent_width = 2 },
  keybindings = {
    ["<tab>"] = { run = function(ctx)
      local width = iota.settings.get("indent_width", { buffer = ctx.buffer }) or 2
      ctx.view:insert((" "):rep(width), { coalesce = true })
    end, desc = "Insert an indent's worth of spaces" },
  },
  hooks = {
    enter = function(payload)
      payload.buffer:set_language("markdown")
      iota.status("-- markdown --")
    end,
    exit = function(payload)
      payload.buffer:set_language(nil)
      iota.status("")
    end,
  },
})
