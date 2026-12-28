//! The native stack a call back into script code takes, and the budget that
//! keeps a deep nest of such calls from overflowing the thread's stack
//! ([`Config::native_stack_limit`]).
//!
//! `bytes_per_level` measures how much native stack one more level of each
//! kind of nested call takes, in a release build, and fails when a level
//! takes more than the record in `tests/native-stack/expected.txt` allows
//! (CI runs it, `tests/README.md`, "Native stack per nested call").

use std::cell::RefCell;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::rc::Rc;

use orbit::{Chunk, Config, Error, Function, Runtime};

/// Nesting until the native stack budget runs out on a thread with only
/// 128 KiB of stack ends in a script error, never a crash.
#[test]
fn a_small_thread_stack_gets_an_error_not_a_crash() {
    let out = std::thread::Builder::new()
        .stack_size(128 << 10)
        .spawn(|| {
            let mut iso =
                Runtime::new().new_isolate(Config::default().native_stack_limit(64 << 10));
            iso.scope(|s| {
                s.globals().set(
                    "callnow",
                    s.create_function(|c| {
                        let f: Function = c.check(0)?;
                        let r = f.call(c.args()[1..].to_vec())?;
                        c.ret(r)
                    }),
                )?;
                let src = "local n = 0
                     local function f() n = n + 1; return callnow(f) end
                     local ok, e = pcall(f)
                     return ok, e, n";
                let out = s.load(Chunk::new(src).name("=t"))?.call(())?;
                out.iter()
                    .map(|v| Ok(String::from_utf8_lossy(&v.to_display()?).into_owned()))
                    .collect::<Result<Vec<_>, Error>>()
            })
            .unwrap()
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(out[0], "false");
    assert!(out[1].contains("C stack overflow"), "{}", out[1]);
    eprintln!("levels before the budget ran out: {}", out[2]);
}

/// A name, whether it is OrbitScript, and the program.
type Nest = (&'static str, bool, fn(usize) -> String);

/// Programs nesting one construct `n` deep, picked for how much stack each
/// pass takes on them: parsing (function statements and matches), lowering
/// (OrbitScript's right-associative operators), and compiling (calls and
/// indexing).
const NESTS: &[Nest] = &[
    ("Lua functions", false, |n| {
        format!("{}{}", "local function f() ".repeat(n), "end ".repeat(n))
    }),
    ("Lua ifs", false, |n| {
        format!("local a {} {}", "if a then ".repeat(n), "end ".repeat(n))
    }),
    ("Lua tables", false, |n| {
        format!("local x = {}1{}", "{".repeat(n), "}".repeat(n))
    }),
    ("Lua calls", false, |n| {
        format!("local f; local x = {}1{}", "f(".repeat(n), ")".repeat(n))
    }),
    ("Lua indexing", false, |n| {
        format!("local a; local x = {}1{}", "a[".repeat(n), "]".repeat(n))
    }),
    ("OrbitScript functions", true, |n| {
        format!("{}{}", "fn f() {".repeat(n), "}".repeat(n))
    }),
    ("OrbitScript matches", true, |n| {
        format!(
            "let a = 1; {}1{}",
            "match a { _ => ".repeat(n),
            "}".repeat(n)
        )
    }),
    ("OrbitScript operators", true, |n| {
        format!("let x = {}1;", "1 ** ".repeat(n))
    }),
    ("OrbitScript calls", true, |n| {
        format!("let f = 1; let x = {}1{};", "f(".repeat(n), ")".repeat(n))
    }),
];

/// Source nested deeper than a small thread's stack has room for gets an
/// error, never a crash: compiled by the host's outermost call, and by
/// `load` with half of the budget already in use.
#[test]
fn deeply_nested_source_gets_an_error_on_a_small_stack() {
    std::thread::Builder::new()
        .stack_size(128 << 10)
        .spawn(|| {
            let mut iso =
                Runtime::new().new_isolate(Config::default().native_stack_limit(64 << 10));
            iso.scope(|s| {
                let too_deep = |e: &str| {
                    e.contains("too many syntax levels") || e.contains("nested too deeply")
                };
                for &(name, orb, nest) in NESTS {
                    let file = if orb { "@t.orb" } else { "@t.lua" };
                    let load = |src: &str| {
                        s.load(Chunk::new(src).name(file))
                            .map(drop)
                            .map_err(|e| e.to_string())
                    };
                    load(&nest(1)).unwrap_or_else(|e| panic!("{name}: {e}"));
                    // Every depth, so that each pass meets the floor.
                    let mut accepted = 0;
                    for n in 1..200 {
                        match load(&nest(n)) {
                            Ok(()) => accepted = n,
                            Err(e) => assert!(too_deep(&e), "{name}: {e}"),
                        }
                    }
                    eprintln!("{name}: {accepted} levels in 64 KiB");
                }
                // From inside nested calls.
                s.globals().set(
                    "callnow",
                    s.create_function(|c| {
                        let f: Function = c.check(0)?;
                        let r = f.call(c.args()[1..].to_vec())?;
                        c.ret(r)
                    }),
                )?;
                for &(name, orb, nest) in NESTS {
                    let src = "local text, file = ...
                         local levels, last = 0
                         local function f()
                           local ok, e = load(text, file)
                           last = ok and 'loaded' or e
                           levels = levels + 1
                           callnow(f)
                         end
                         pcall(f)
                         return last, levels";
                    let file = if orb { "@t.orb" } else { "@t.lua" };
                    let out = s.load(Chunk::new(src).name("=t"))?.call((nest(6), file))?;
                    let last = String::from_utf8_lossy(&out[0].to_display()?).into_owned();
                    assert!(too_deep(&last), "{name}: {last}");
                }
                Ok::<_, Error>(())
            })
            .unwrap()
        })
        .unwrap()
        .join()
        .unwrap();
}

/// String patterns recurse up to 200 calls of the matcher, tens of KiB.
/// With less than that left of a small stack, a pattern is too complex
/// sooner, while an ordinary pattern works however deep the calls are.
#[test]
fn a_deep_pattern_gets_an_error_on_a_small_stack() {
    std::thread::Builder::new()
        .stack_size(128 << 10)
        .spawn(|| {
            let mut iso =
                Runtime::new().new_isolate(Config::default().native_stack_limit(64 << 10));
            orbit_std::install(&mut iso, &orbit_std::Options::default()).unwrap();
            iso.exec(Chunk::new(
                "local s, p = ('a'):rep(199), ('a?'):rep(199)
                 local deep, message, levels = {}, nil, 0
                 local function f()
                   levels = levels + 1
                   local ok, e = pcall(string.find, s, p)
                   deep[levels] = ok
                   if not ok then message = e end
                   assert(('key = value'):match('^(%w+)%s*=%s*(%w+)$') == 'key')
                   s:gsub('^a', f)
                 end
                 local ok, e = pcall(f)
                 assert(not ok and e:find('C stack overflow'), e)
                 assert(levels > 3 and not deep[levels])
                 assert(message:find('pattern too complex'), message)",
            ))
            .unwrap_or_else(|e| panic!("{e}"));
        })
        .unwrap()
        .join()
        .unwrap();
}

/// Each kind of nested call, as a chunk that defines `f(d)`: `f` calls
/// `mark()` and then, while `d > 0`, calls itself one level deeper through
/// that kind of call. A row the interpreter runs without nesting on the
/// native stack measures 0, and its record keeps it that way.
const ROWS: &[(&str, &str)] = &[
    // A Rust native calling back with `Function::call`.
    (
        "host",
        "local function f(d) mark() if d > 0 then callnow(f, d - 1) end end
         return f",
    ),
    // A library function calling back: `string.gsub` with a function.
    (
        "gsub",
        "local function f(d)
           mark()
           if d > 0 then string.gsub('x', 'x', function() f(d - 1) end) end
         end
         return f",
    ),
    // `table.sort` with a comparison function.
    (
        "sort",
        "local function f(d)
           mark()
           if d > 0 then
             local once = true
             table.sort({2, 1}, function(a, b)
               if once then once = false f(d - 1) end
               return a < b
             end)
           end
         end
         return f",
    ),
    // An `__index` function.
    (
        "index",
        "local t
         t = setmetatable({}, {__index = function(_, d)
           mark()
           if d > 0 then local _ = t[d - 1] end
         end})
         return function(d) local _ = t[d] end",
    ),
    // `pcall`.
    (
        "pcall",
        "local function f(d) mark() if d > 0 then pcall(f, d - 1) end end
         return f",
    ),
    // A coroutine resumed from inside another.
    (
        "resume",
        "local function f(d) mark() if d > 0 then coroutine.wrap(f)(d - 1) end end
         return f",
    ),
];

/// Levels each row nests; the first two are left out of the measure, as
/// the first level starts from the host and not from a nested call.
const DEPTH: i64 = 12;

/// How far above its record a row may measure: a compiler update moves
/// frames by a few bytes, and a level is several frames.
fn allowed(recorded: usize) -> usize {
    recorded + (recorded / 10).max(64)
}

/// The native stack one more level of each row takes, in bytes.
fn measure() -> Vec<(&'static str, usize)> {
    let marks: Rc<RefCell<Vec<usize>>> = Rc::default();
    let mut iso = Runtime::new().new_isolate(Config::default());
    // The `sort` row needs the standard library's `table`.
    orbit_std::install(&mut iso, &orbit_std::Options::default()).unwrap();
    iso.scope(|s| {
        let g = s.globals();
        let m = marks.clone();
        g.set(
            "mark",
            s.create_function(move |c| {
                let here = 0u8;
                m.borrow_mut()
                    .push(std::hint::black_box(&here) as *const u8 as usize);
                c.ret(())
            }),
        )?;
        g.set(
            "callnow",
            s.create_function(|c| {
                let f: Function = c.check(0)?;
                let r = f.call(c.args()[1..].to_vec())?;
                c.ret(r)
            }),
        )?;
        let mut rows = Vec::new();
        for &(name, src) in ROWS {
            let f = s.load(Chunk::new(src).name(name))?.call(())?[0]
                .as_function()
                .expect("each row returns its function");
            marks.borrow_mut().clear();
            f.call(DEPTH)?;
            let marks = marks.borrow();
            assert_eq!(marks.len() as i64, DEPTH + 1, "{name}");
            let level = marks[2..]
                .windows(2)
                .map(|w| w[0].abs_diff(w[1]))
                .max()
                .unwrap_or(0);
            rows.push((name, level));
        }
        Ok::<_, Error>(rows)
    })
    .unwrap()
}

fn expected_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/native-stack/expected.txt")
}

/// This platform's key in the record: frame sizes differ between targets.
fn platform() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

/// Fails when a level of some row takes more native stack than its record
/// allows. With `UPDATE_EXPECTED=1` it records this run for this platform
/// instead. A platform with no record only prints its numbers.
#[test]
#[cfg_attr(
    debug_assertions,
    ignore = "frame sizes are measured in release builds (cargo test --release)"
)]
fn bytes_per_level() {
    let rows = measure();
    let platform = platform();
    let path = expected_path();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let mut report = String::new();
    let mut failed = Vec::new();
    for &(name, bytes) in &rows {
        let key = format!("{platform} {name}");
        let recorded = text.lines().find_map(|l| {
            let (k, v) = l.rsplit_once(' ')?;
            (k == key).then(|| v.parse::<usize>().ok()).flatten()
        });
        let shown = recorded.map_or("-".into(), |r| r.to_string());
        writeln!(
            report,
            "{name:<8} {bytes:>6} bytes per level (record {shown})"
        )
        .unwrap();
        if recorded.is_some_and(|r| bytes > allowed(r)) {
            failed.push(name);
        }
    }
    eprintln!("native stack per nested level on {platform}:\n{report}");
    if std::env::var_os("UPDATE_EXPECTED").is_some() {
        let mut out: Vec<String> = text
            .lines()
            .filter(|l| !l.starts_with(&format!("{platform} ")))
            .map(str::to_owned)
            .collect();
        out.extend(rows.iter().map(|(n, b)| format!("{platform} {n} {b}")));
        std::fs::write(&path, out.join("\n") + "\n").unwrap();
        return;
    }
    assert!(
        failed.is_empty(),
        "a nested level takes more native stack than recorded in {}: {failed:?} \
         (shrink the frames, or record the new size with UPDATE_EXPECTED=1 and say why in the pull request)",
        path.display()
    );
}
