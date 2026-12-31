-- iota standard library (core): the settings that decide how a buffer's text
-- is drawn (docs/display.org DV-18).
--
-- The engine half (crates/iota-lua/display.rs) keeps what each buffer resolved
-- to and asks again only after `iota.display.__touch()`, which every module
-- that can change a resolved value calls.

iota.settings.define({
  name = "display.line_numbers",
  type = "boolean",
  default = true,
  doc = "Show line numbers beside the text; signs keep their place without them",
  scope = "buffer",
})

iota.settings.define({
  name = "display.wrap",
  type = "boolean",
  default = false,
  doc = "Break a line wider than the window into rows instead of scrolling sideways",
  scope = "buffer",
})

-- What the settings are for `buffer`: line numbers, wrap. The engine calls
-- this while it draws, so it must not yield.
function iota.display.__resolve(buffer)
  local scope = { buffer = buffer }
  return iota.settings.get("display.line_numbers", scope), iota.settings.get("display.wrap", scope)
end
