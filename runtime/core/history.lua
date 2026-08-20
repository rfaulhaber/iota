-- iota standard library (core): input-history rings (docs/search.org §10).
--
-- One shared primitive for line-entry states: a bounded, in-memory ring of
-- accepted inputs with a walk cursor. `prev`/`next` step older/newer from the
-- most recent entry; pushing (or resetting) rewinds the walk. The search
-- state and the command line each own a named ring — the first two consumers
-- the codebase has wanted. Persistence belongs to sessions (Phase 11).

iota.history = iota.history or {}

local rings = {}
local DEFAULT_CAP = 100

local Ring = {}
Ring.__index = Ring

-- Record an accepted input. Empty strings and immediate repeats are
-- dropped (walking history should not step through duplicates of the entry
-- just used). Rewinds the walk.
function Ring:push(text)
  if not text or #text == 0 then return end
  self.walk = 0
  if self.entries[#self.entries] == text then return end
  self.entries[#self.entries + 1] = text
  if #self.entries > self.cap then table.remove(self.entries, 1) end
end

-- The next-older entry, or nil at the oldest (the walk stays put there).
function Ring:prev()
  if #self.entries == 0 then return nil end
  if self.walk < #self.entries then self.walk = self.walk + 1 end
  return self.entries[#self.entries - self.walk + 1]
end

-- The next-newer entry, or nil when the walk steps past the most recent —
-- the caller restores whatever draft the user had been typing.
function Ring:next()
  if self.walk <= 1 then
    self.walk = 0
    return nil
  end
  self.walk = self.walk - 1
  return self.entries[#self.entries - self.walk + 1]
end

-- Rewind the walk (a new entry session starts at the newest end).
function Ring:reset()
  self.walk = 0
end

-- The named ring, created on first use; `cap` applies only at creation
-- (default 100 entries).
function iota.history.ring(name, cap)
  local ring = rings[name]
  if not ring then
    ring = setmetatable({ entries = {}, cap = cap or DEFAULT_CAP, walk = 0 }, Ring)
    rings[name] = ring
  end
  return ring
end
