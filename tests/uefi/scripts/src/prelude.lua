-- Stands in for what test programs use of `io` and `os` besides what they
-- test. A UEFI program has neither library. `write`, `now` and `stdin` (a
-- userdata, for tests that need one) come from the host. Returns a function
-- that runs a chunk as a coroutine, for the suite's big.lua.
local write, now, stdin = ...

local stdout = {}
function stdout:write(...)
  for i = 1, select("#", ...) do
    local v = select(i, ...)
    assert(type(v) == "string" or type(v) == "number", "bad argument to 'io.write'")
    write(tostring(v))
  end
  return self
end
function stdout:flush() return self end
function stdout:setvbuf() return true end

io = {
  stdin = stdin,
  stdout = stdout,
  stderr = { write = function(self) return self end },
  write = function(...) return stdout:write(...) end,
}

local start = now()
os = {
  time = function() return math.floor(now()) end,
  clock = function() return now() - start end,
  getenv = function() return nil end,
  setlocale = function(name)
    return (name == nil or name == "" or name == "C") and "C" or nil
  end,
}
package.loaded.io, package.loaded.os = io, os

return function(chunk)
  local co = coroutine.create(chunk)
  repeat assert(coroutine.resume(co)) until coroutine.status(co) == "dead"
end
