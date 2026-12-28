//! Source nested as deep as memory allows compiles on a small stack: no pass from Lua source to
//! bytecode recurses. (`load` keeps Lua's limit of 200 levels; these tests raise it.)

use orbit_compiler::compile;
use orbit_lua_syntax::{ParseOptions, lower, parse_with};

type Nest = (&'static str, fn(usize) -> String);

const NESTS: &[Nest] = &[
    ("functions", |n| {
        "local function f() ".repeat(n) + &"end ".repeat(n)
    }),
    ("captures", |n| {
        "local x ".to_string() + &"return function() ".repeat(n) + "return x " + &"end ".repeat(n)
    }),
    ("ifs", |n| {
        "local a ".to_string() + &"if a then ".repeat(n) + &"end ".repeat(n)
    }),
    ("elses", |n| {
        "local a ".to_string() + &"if a then else ".repeat(n) + &"end ".repeat(n)
    }),
    ("dos", |n| "do ".repeat(n) + &"end ".repeat(n)),
    ("whiles", |n| "while a do ".repeat(n) + &"end ".repeat(n)),
    ("repeats", |n| "repeat ".repeat(n) + &"until a ".repeat(n)),
    ("parens", |n| {
        "local x = ".to_string() + &"(".repeat(n) + "1" + &")".repeat(n)
    }),
    ("nots", |n| {
        "local a local x = ".to_string() + &"not ".repeat(n) + "a"
    }),
    ("ands", |n| {
        "local a local x = ".to_string() + &"(a and ".repeat(n) + "a" + &" or a)".repeat(n)
    }),
];

/// These run out of registers in the compiler, which ends in an error.
const TOO_MANY_REGISTERS: &[Nest] = &[
    ("tables", |n| {
        "local x = ".to_string() + &"{".repeat(n) + &"}".repeat(n)
    }),
    ("calls", |n| {
        "local f local x = ".to_string() + &"f(".repeat(n) + "1" + &")".repeat(n)
    }),
    ("operators", |n| {
        "local x = ".to_string() + &"a .. ".repeat(n) + "a"
    }),
    ("powers", |n| {
        "local a local x = ".to_string() + &"a ^ (a) ^ ".repeat(n) + "a"
    }),
];

const LEVELS: usize = 5_000;

fn load(src: &str) -> Result<(), String> {
    let options = ParseOptions {
        max_depth: u32::MAX,
        ..ParseOptions::default()
    };
    let ast = parse_with("=deep", src.as_bytes(), &options).map_err(|e| e.to_string())?;
    let mut chunk = lower(ast, src.as_bytes()).map_err(|e| e.to_string())?;
    orbit_hir::analyze(&mut chunk).map_err(|e| e.message)?;
    compile(&chunk).map(drop).map_err(|e| e.to_string())
}

fn on_small_stack(f: fn()) {
    std::thread::Builder::new()
        .stack_size(128 << 10)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn deep_nests_compile() {
    on_small_stack(|| {
        for (name, nest) in NESTS {
            assert_eq!(load(&nest(LEVELS)), Ok(()), "{name}");
        }
    });
}

#[test]
fn deep_nests_fail_cleanly() {
    on_small_stack(|| {
        for (name, nest) in TOO_MANY_REGISTERS {
            let e = load(&nest(LEVELS)).unwrap_err();
            assert!(e.contains("too many registers"), "{name}: {e}");
        }
        for (name, nest) in NESTS.iter().chain(TOO_MANY_REGISTERS) {
            // Cut off in the middle, so what is parsed so far is dropped.
            let src = nest(LEVELS);
            assert!(load(&src[..src.len() / 2]).is_err(), "half of {name}");
        }
    });
}
