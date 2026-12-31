-- The display gallery (docs/display.org §9): `:gallery` opens one buffer and
-- one panel that show every way iota can draw beyond plain text, to look at in
-- each client, and `:gallery-grid` a buffer in a cell grid.
--
--   IOTA_CONFIG=examples/display_gallery iota        then :gallery
--   IOTA_CONFIG=examples/display_gallery iota --gui
--
-- Its lines wrap, which shows in a window narrower than they are.
--
-- crates/iota-client/gallery.rs holds the same content as protocol messages
-- for the clients' tests. Keep the two in the same order, so that they can be
-- compared side by side.

require("vim")

-- What the window is called, a slash and a line break included. It shows once
-- there are two windows, and in the title of the GUI.
local NAME = "Display gallery: a/b\nc"

local LINES = {
  "The display gallery",
  "",
  "A panel opens below this word and covers the text under it.",
  "covered covered covered covered covered covered covered covered covered",
  "covered covered covered covered covered covered covered covered covered",
  "covered covered covered covered covered covered covered covered covered",
  "covered covered covered covered covered covered covered covered covered",
  "This line is not covered. Its words are dim, reversed or both.",
  "A removed line, where one old word was changed.",
  "An added line, where one new word is in its place.",
  "",
  "The empty line above is filled too. A longer sign is cut to one cell.",
}

-- Backgrounds a shade up from the lines the words are in.
iota.syntax.theme["gallery.removed_word"] = { bg = "#7a3b43" }
iota.syntax.theme["gallery.added_word"] = { bg = "#47694b" }

iota.syntax.theme["gallery.dim"] = { dim = true }
iota.syntax.theme["gallery.reversed"] = { reverse = true }
iota.syntax.theme["gallery.dim_reversed"] = { dim = true, reverse = true }
iota.syntax.theme["gallery.colored"] = { fg = "#a02020" }

-- Lines filled across the whole text width, one of them empty.
local FILLS = { { 8, "diff.removed" }, { 9, "diff.added" }, { 10, "diff.changed" } }

-- Words in a style of their own. A background wins over the line's.
local WORDS = {
  { 7, "dim", "gallery.dim" },
  { 7, "reversed", "gallery.reversed" },
  { 7, "both", "gallery.dim_reversed" },
  { 8, "old", "gallery.removed_word" },
  { 9, "new", "gallery.added_word" },
}

-- Signs in the gutter; the last has more than the one cell there is.
local SIGNS = { { 8, "-", "diff.removed" }, { 9, "+", "diff.added" }, { 11, "~>", "diff.changed" } }

-- What to decorate `buf` with, whose lines are `lines`.
local function decorations(buf, lines, fills, words, signs)
  local items = {}
  for _, fill in ipairs(fills) do
    items[#items + 1] = { line = fill[1], fill = fill[2] }
  end
  for _, word in ipairs(words) do
    local first, last = lines[word[1] + 1]:find(word[2], 1, true)
    local start = buf:line_to_byte(word[1])
    items[#items + 1] = { from = start + first - 1, to = start + last, group = word[3] }
  end
  for _, sign in ipairs(signs) do
    items[#items + 1] = { line = sign[1], sign = { sign[2], sign[3] } }
  end
  return items
end

local PANEL_LINE = 2
local PANEL_WORD = "word"

-- Two columns, keys and what they do. The second row's key is two characters
-- in four cells, and the row is selected; the third holds an escape sequence
-- and a newline, neither of which may act.
local PANEL_SELECTED = 1
local PANEL = {
  { { "<cr>", "panel.key" }, { "  ", "panel.text" }, { "A key and what it does", "panel.text" } },
  { { "漢字", "panel.selected" }, { "  ", "panel.selected" }, { "Wide, selected", "panel.selected" } },
  { { "<esc>", "panel.key" }, { " ", "panel.text" }, { "An escape \27[2J and a\nnewline", "panel.text" } },
  { { "<tab>", "panel.key" }, { " ", "panel.text" }, { "The widest row; the others are padded", "panel.text" } },
}

local GRID_NAME = "Cell grid"

-- Text laid out for a terminal: the box is closed on the right only where every
-- character has its own cells.
local GRID = {
  "┌───────────────┬───────┐",
  "│ ab漢c é 👍🏻    │ ▁▃▅▇█ │",
  "│ dim  reversed │ both  │",
  "└───────────────┴───────┘",
  " A reversed fill, and a color on it.",
}

local GRID_WORDS = {
  { 2, "dim", "gallery.dim" },
  { 2, "reversed", "gallery.reversed" },
  { 2, "both", "gallery.dim_reversed" },
  { 4, "color", "gallery.colored" },
}

local GRID_FILLS = { { 4, "gallery.reversed" } }

-- The caret of the grid, after the wide character.
local GRID_LINE = 1
local GRID_BEFORE = "│ ab漢"

iota.command.define("gallery", function(ctx)
  local buf = iota.create_buffer(table.concat(LINES, "\n"), { workspace = ctx.workspace })
  buf:set_name(NAME)
  iota.settings.set("display.line_numbers", false, { buffer = buf })
  iota.settings.set("display.wrap", true, { buffer = buf })
  buf:set_decorations("gallery", decorations(buf, LINES, FILLS, WORDS, SIGNS))
  local view = iota.buffer.show(ctx, buf)
  local col = LINES[PANEL_LINE + 1]:find(PANEL_WORD, 1, true) - 1
  local caret = buf:line_to_byte(PANEL_LINE) + col
  view:set_selections({ { anchor = caret, head = caret } })
  iota.panel.show(view, {
    producer = "gallery",
    anchor = { line = PANEL_LINE, col = col },
    rows = PANEL,
    selected = PANEL_SELECTED,
    on_click = function(_, row, at)
      iota.status(string.format("clicked row %d, column %d", row, at))
    end,
  })
end, { desc = "Show every way iota can draw beyond plain text" })

iota.command.define("gallery-grid", function(ctx)
  local buf = iota.create_buffer(table.concat(GRID, "\n"), { workspace = ctx.workspace })
  buf:set_name(GRID_NAME)
  buf:set_cell_grid(true)
  buf:set_decorations("gallery", decorations(buf, GRID, GRID_FILLS, GRID_WORDS, {}))
  local view = iota.buffer.show(ctx, buf)
  local caret = buf:line_to_byte(GRID_LINE) + #GRID_BEFORE
  view:set_selections({ { anchor = caret, head = caret } })
end, { desc = "Show text laid out in the cells of a terminal" })
