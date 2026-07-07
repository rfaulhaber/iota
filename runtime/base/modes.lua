-- iota baseline: the bundled language modes (docs/hooks-modes-settings.md §E-2).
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
-- on an unknown one) — markdown waits for E-3, where it demonstrates settings
-- and keybindings that need no grammar.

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
