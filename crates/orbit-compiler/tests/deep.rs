//! HIR nested as deep as memory allows compiles on a small stack: neither its analysis nor the
//! compiler recurses.

use orbit_compiler::compile;
use orbit_hir::Chunk;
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

/// The HIR of `src`, not analysed yet. The front end gets a stack that any recursion fits.
fn hir(src: String) -> Chunk {
    let parse = move || {
        let options = ParseOptions {
            max_depth: u32::MAX,
            ..ParseOptions::default()
        };
        let ast = parse_with("=deep", src.as_bytes(), &options).unwrap();
        lower(ast, src.as_bytes()).unwrap()
    };
    std::thread::Builder::new()
        .stack_size(1 << 30)
        .spawn(parse)
        .unwrap()
        .join()
        .unwrap()
}

/// Analyses and compiles `chunk` on a small stack.
fn compile_on_small_stack(mut chunk: Chunk) -> Result<(), String> {
    let run = move || {
        orbit_hir::analyze(&mut chunk).map_err(|e| e.message)?;
        compile(&chunk).map(drop).map_err(|e| e.to_string())
    };
    std::thread::Builder::new()
        .stack_size(128 << 10)
        .spawn(run)
        .unwrap()
        .join()
        .unwrap()
}

#[test]
fn deep_nests_compile() {
    for (name, nest) in NESTS {
        assert_eq!(compile_on_small_stack(hir(nest(LEVELS))), Ok(()), "{name}");
    }
}

#[test]
fn deep_nests_fail_cleanly() {
    for (name, nest) in TOO_MANY_REGISTERS {
        let e = compile_on_small_stack(hir(nest(LEVELS))).unwrap_err();
        assert!(e.contains("too many registers"), "{name}: {e}");
    }
}
