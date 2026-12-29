//! `Config::fixed_hash_seed`: isolates given the same seed hash strings and
//! table keys alike, so a table's traversal order (and the work behind it)
//! repeats; the default seed is random per isolate.

use orbit::{Chunk, Config, Runtime};

/// The order `pairs` visits a table with string, integer and float keys.
const ORDER: &str = "
    local t = {}
    for i = 1, 64 do
        t['k' .. i] = true
        t[i * 1000003] = true
        t[i + 0.5] = true
    end
    local keys = ''
    for k in pairs(t) do keys = keys .. ' ' .. tostring(k) end
    return keys
";

fn order(config: Config) -> String {
    let mut iso = Runtime::new().new_isolate(config);
    iso.scope(|s| {
        let out = s.load(Chunk::new(ORDER).name("=order"))?.call(())?;
        Ok::<_, orbit::Error>(String::from_utf8_lossy(&out[0].to_display()?).into_owned())
    })
    .unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn a_fixed_seed_repeats_the_order() {
    let a = order(Config::default().fixed_hash_seed(42));
    assert_eq!(a, order(Config::default().fixed_hash_seed(42)));
    assert_ne!(a, order(Config::default().fixed_hash_seed(43)));
}

#[test]
fn the_default_seed_differs_between_isolates() {
    // 192 keys in another order by chance is all but impossible.
    assert_ne!(order(Config::default()), order(Config::default()));
}

/// What seeds `math.random` where nothing else is random (UEFI).
#[test]
fn a_scope_gives_the_seed() {
    let seed = |config| Runtime::new().new_isolate(config).scope(|s| s.hash_seed());
    assert_eq!(seed(Config::default().fixed_hash_seed(42)), 42);
    assert_ne!(seed(Config::default()), seed(Config::default()));
}

/// Loading and dumping keep equal long strings as one constant, whatever
/// order the chunk uses them in.
#[test]
fn equal_long_strings_stay_one_string() {
    let mut iso = Runtime::new().new_isolate(Config::default().fixed_hash_seed(42));
    orbit_std::install(&mut iso, &orbit_std::Options::default()).unwrap();
    let long = |c: char| c.to_string().repeat(100);
    let (a, b) = (long('a'), long('b'));
    let src = format!(
        "local function f() return '{b}', '{a}', '{b}' end
         local function check(f)
             local x, y, z = f()
             local p = string.format
             assert(p('%p', x) == p('%p', z) and p('%p', x) ~= p('%p', y))
             assert(x == '{b}' and y == '{a}')
         end
         check(f)
         local bytes = string.dump(f, true)
         check(load(bytes, 'f', 'b'))
         local _, copies = bytes:gsub('{b}', '')
         assert(copies == 1)"
    );
    iso.exec(Chunk::new(&src)).unwrap_or_else(|e| panic!("{e}"));
}
