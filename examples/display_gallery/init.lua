-- The display gallery (docs/display.org §9): `:gallery` opens one buffer and
-- one panel that show every way iota can draw beyond plain text, to look at in
-- each client.
--
--   IOTA_CONFIG=examples/display_gallery iota        then :gallery
--   IOTA_CONFIG=examples/display_gallery iota --gui
--
-- crates/iota-client/gallery.rs holds the same content as protocol messages
-- for the clients' tests. Keep the two in the same order, so that they can be
-- compared side by side.

require("vim")

local LINES = {
  "The display gallery",
  "",
  "A panel opens below this word and covers the text under it.",
  "covered covered covered covered covered covered covered covered covered",
  "covered covered covered covered covered covered covered covered covered",
  "covered covered covered covered covered covered covered covered covered",
  "covered covered covered covered covered covered covered covered covered",
  "This line is not covered.",
}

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

iota.command.define("gallery", function(ctx)
  local buf = iota.create_buffer(table.concat(LINES, "\n") .. "\n", { workspace = ctx.workspace })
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
