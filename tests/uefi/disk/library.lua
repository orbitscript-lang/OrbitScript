-- The standard library on UEFI: what docs/uefi.md says works, function by
-- function. `src/main.rs` runs it with `dofile`.

-- Every name there is, so that a new one is checked here and in the docs.
local function names(t, expected)
  local found = {}
  for k in pairs(t) do found[#found + 1] = k end
  table.sort(found)
  local got = table.concat(found, " ")
  assert(got == expected, got)
end
names(coroutine, "close create isyieldable resume running status wrap yield")
names(debug, "debug gethook getinfo getlocal getmetatable getregistry getupvalue getuservalue sethook setlocal setmetatable setupvalue setuservalue traceback upvalueid upvaluejoin")
names(math, "abs acos asin atan ceil cos deg exp floor fmod frexp huge ldexp log max maxinteger min mininteger modf pi rad random randomseed sin sqrt tan tointeger type ult")
names(package, "config cpath loaded loadlib path preload searchers searchpath")
names(string, "byte char dump find format gmatch gsub len lower match pack packsize rep reverse sub unpack upper")
names(table, "concat create insert move pack remove sort unpack")
names(utf8, "char charpattern codepoint codes len offset")
assert(io == nil and os == nil)

local function near(a, b) assert(math.abs(a - b) < 1e-12, a) end

-- Basic functions.
do
  assert(_VERSION == "Lua 5.5" and _G._G == _G)
  assert(select("#", 1, nil) == 2 and rawequal(1, 1) and rawlen({ 1 }) == 1)
  local t = setmetatable({}, { __index = function(_, k) return k .. "!" end })
  assert(t.a == "a!" and rawget(t, "a") == nil and getmetatable(t))
  rawset(t, "a", 1)
  assert(next(t) == "a" and tostring(12) == "12" and tonumber("ff", 16) == 255)
  assert(tonumber("0x1p4") == 16.0 and tonumber("1e400") == math.huge)
  for _, v in ipairs({ 7 }) do assert(v == 7 and type(v) == "number") end
  local ok, e = pcall(error, { code = 5 })
  assert(not ok and e.code == 5)
  assert(select(2, xpcall(error, function(m) return m .. "?" end, "x")) == "x?")
  assert(load("return ...", "=x", "t")(3) == 3)
  assert(collectgarbage("count") > 0 and collectgarbage() == 0)
  warn("@on")
  warn("a warning")
  warn("@off")
end

-- Files: `loadfile`, `dofile` and `require` read the program's volume.
do
  local f, e = loadfile("\\missing.lua")
  assert(not f and e:find("cannot open \\missing.lua", 1, true), e)
  assert(loadfile("\\config.orb") and not loadfile("/config.orb"))
  assert(package.path == "\\?.lua;\\?\\init.lua;\\?.orb;\\?\\init.orb" and package.cpath == "")
  assert(package.config:sub(1, 1) == "\\")
  local settings, where = require("boot.settings")
  assert(settings.timeout() == 5 and where == "\\boot\\settings.orb", where)
  assert(package.loaded["boot.settings"] == settings)
  assert(package.searchpath("config", "\\?.orb") == "\\config.orb")
  package.preload.given = function() return 9 end
  assert(require("given") == 9 and #package.searchers == 2)
  local ok, e = pcall(require, "absent")
  assert(not ok and e:find("no file '\\absent.lua'", 1, true), e)
  local lib, _, why = package.loadlib("x", "y")
  assert(lib == nil and why == "absent")
end

-- `coroutine` and `debug`.
do
  local co = coroutine.create(function(a) return coroutine.yield(a + 1) end)
  assert(select(2, coroutine.resume(co, 1)) == 2 and coroutine.status(co) == "suspended")
  assert(coroutine.close(co) and select(2, coroutine.running()))
  assert(not coroutine.isyieldable() and coroutine.wrap(function() return 4 end)() == 4)

  local up = 1
  local function f(x) return x + up end
  assert(debug.getinfo(f, "S").short_src:find("library.lua", 1, true))
  assert(debug.getupvalue(f, 1) == "up" and debug.setupvalue(f, 1, 5) == "up" and f(1) == 6)
  assert(debug.upvalueid(f, 1) and debug.getlocal(f, 1) == "x")
  assert(debug.traceback("m"):find("^m\nstack traceback:"))
  local lines = 0
  debug.sethook(function() lines = lines + 1 end, "l")
  local _ = 1
  debug.sethook()
  assert(lines > 0 and debug.gethook() == nil)
  assert(debug.getmetatable("").__index == string and debug.getregistry())
  local function g() return up end
  debug.upvaluejoin(g, 1, function() return near end, 1)
  assert(g() == near)
  do
    local v = 1
    for i = 1, math.huge do
      local name = debug.getlocal(1, i)
      if name == "v" then debug.setlocal(1, i, 2) break end
      assert(name)
    end
    assert(v == 2)
  end
  local t = debug.setmetatable({}, { __len = function() return 8 end })
  assert(#t == 8 and debug.getuservalue(t) == nil)
  assert(not pcall(debug.setuservalue, t, 1), "a table has no user value")
end

-- `math`: the functions come from the compiler's own mathematics library.
do
  near(math.sin(1), 0.8414709848078965)
  near(math.cos(1), 0.5403023058681398)
  near(math.tan(1), 1.5574077246549023)
  near(math.asin(0.5), 0.5235987755982989)
  near(math.acos(0.5), 1.0471975511965979)
  near(math.atan(1, -1), 2.356194490192345)
  near(math.exp(1), 2.718281828459045)
  near(math.log(10), 2.302585092994046)
  assert(math.log(8, 2) == 3.0 and math.log(1000, 10) == 3.0 and 2 ^ 0.5 == math.sqrt(2))
  assert(math.fmod(-7, 3) == -1 and math.fmod(5.5, 2) == 1.5 and -7 % 3 == 2)
  assert(math.floor(-1.5) == -2 and math.ceil(-1.5) == -1 and math.modf(3.5) == 3.0)
  assert(math.frexp(8) == 0.5 and math.ldexp(0.5, 4) == 8.0)
  assert(math.deg(math.pi) == 180.0 and math.rad(180) == math.pi)
  assert(math.max(1, 3) == 3 and math.min(1, 3) == 1 and math.abs(-2) == 2)
  assert(math.tointeger(3.0) == 3 and math.type(1) == "integer" and math.ult(1, -1))
  local a, b = math.random(0), math.random(0)
  assert(a ~= b and math.random() < 1 and math.random(5, 5) == 5)
  math.randomseed(7)
  local x = math.random(1000)
  math.randomseed(7)
  assert(x == math.random(1000))
  assert(math.randomseed() ~= math.randomseed())
end

-- `string`, `table` and `utf8`.
do
  assert(string.format("%5.2f|%-4d|%x|%q|%g|%a|%s|%i|%c", 1 / 3, 42, 255, "a\n", 1e20, 1.0, "s", 3, 65)
    == " 0.33|42  |ff|\"a\\\n\"|1e+20|0x1p+0|s|3|A")
  assert(("key = value"):match("^(%w+)%s*=%s*(%w+)$") == "key" and ("aXb"):find("%u") == 2)
  assert(("a,b"):gsub(",", ";") == "a;b" and ("abc"):rep(2, "-") == "abc-abc")
  local words = {}
  for w in ("one two"):gmatch("%a+") do words[#words + 1] = w end
  assert(#words == 2 and ("aB"):upper() == "AB" and ("aB"):lower() == "ab")
  assert(("abc"):reverse() == "cba" and ("abc"):sub(-2) == "bc" and ("abc"):len() == 3)
  assert(("A"):byte() == 65 and string.char(66) == "B" and "10" + 1 == 11)
  assert(string.unpack("<i4", string.pack("<i4", -2)) == -2 and string.packsize("i4") == 4)
  assert(load(string.dump(function() return 3 end), "=b", "b")() == 3)

  local t = { 3, 1, 2 }
  table.sort(t)
  table.insert(t, 4)
  assert(table.concat(t, ",") == "1,2,3,4" and table.remove(t) == 4)
  assert(select("#", table.unpack(t)) == 3 and table.pack(1, nil).n == 2)
  assert(table.move(t, 1, 3, 2)[4] == 3 and #table.create(4) == 0)

  assert(utf8.char(228, 8364) == "ä€" and utf8.len("ä€") == 2 and utf8.codepoint("€") == 8364)
  assert(utf8.offset("ä€", 2) == 3 and ("€"):match(utf8.charpattern) == "€")
  for p, c in utf8.codes("ä") do assert(p == 1 and c == 228) end
end

-- `std.json`.
do
  local json = require("std.json")
  assert(json.decode('{"a": [1, 2.5]}').a[2] == 2.5 and json.encode({ 1, "x" }) == '[1,"x"]')
end

-- The console takes only text: other bytes must not stop later output.
print("caf\xe9 €")
warn("@on")
warn("caf\xe9")
print("the libraries work")
return true
