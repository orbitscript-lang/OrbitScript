//! Deeply nested chunks give a chunk or a "too many syntax levels" error, never a stack
//! overflow, whether or not the limit of 200 levels is on.

use orbit_lua_syntax::{ParseOptions, parse_with, to_hir};

/// Rust's default for spawned threads.
const STACK: usize = 2 << 20;

/// A name, and the program nesting one construct `n` deep.
type Shape = (&'static str, fn(usize) -> String);

const SHAPES: &[Shape] = &[
    ("parentheses", |n| {
        format!("local x = {}1{}", "(".repeat(n), ")".repeat(n))
    }),
    ("tables", |n| {
        format!("local x = {}1{}", "{".repeat(n), "}".repeat(n))
    }),
    ("keyed tables", |n| {
        format!("local x = {}1{}", "{[1] = ".repeat(n), "}".repeat(n))
    }),
    ("unary operators", |n| {
        format!("local x = {}1", "- ".repeat(n))
    }),
    ("binary operators", |n| {
        format!("local x = {}1", "1 ^ ".repeat(n))
    }),
    ("calls", |n| {
        format!(
            "local function f(x) return x end local x = {}1{}",
            "f(".repeat(n),
            ")".repeat(n)
        )
    }),
    ("method calls", |n| {
        format!(
            "local a = {{}} local x = {}1{}",
            "a:m(".repeat(n),
            ")".repeat(n)
        )
    }),
    ("indexing", |n| {
        format!(
            "local a = {{1}} local x = {}1{}",
            "a[".repeat(n),
            "]".repeat(n)
        )
    }),
    ("functions", |n| {
        format!(
            "local x = {}1{}",
            "function() return ".repeat(n),
            " end".repeat(n)
        )
    }),
    ("function statements", |n| {
        format!("{}{}", "local function f() ".repeat(n), "end ".repeat(n))
    }),
    ("do blocks", |n| {
        format!("{} local y = 1 {}", "do ".repeat(n), "end ".repeat(n))
    }),
    ("ifs", |n| {
        format!(
            "local a = 1 {} {}",
            "if a then ".repeat(n),
            "end ".repeat(n)
        )
    }),
    ("whiles", |n| {
        format!("local a {} {}", "while a do ".repeat(n), "end ".repeat(n))
    }),
    ("repeats", |n| {
        format!("local a {} {}", "repeat ".repeat(n), "until a ".repeat(n))
    }),
    ("numeric fors", |n| {
        format!("{} {}", "for i = 1, 2 do ".repeat(n), "end ".repeat(n))
    }),
    ("generic fors", |n| {
        format!("{} {}", "for k in next, {} do ".repeat(n), "end ".repeat(n))
    }),
];

/// Runs the whole front end and the compiler on `src`.
fn compile(src: &str) -> Result<(), String> {
    let hir = to_hir("test", src.as_bytes(), &ParseOptions::default())
        .map_err(|d| d.to_message("test"))?;
    orbit_compiler::compile(&hir).map_err(|e| e.to_string())?;
    Ok(())
}

#[test]
fn nesting_at_the_limit_fits_a_2_mib_stack() {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(|| {
            for (shape, nest) in SHAPES {
                // Far past the limit: an error.
                let err = compile(&nest(1000)).expect_err(shape);
                assert!(
                    err.contains("too many syntax levels") || err.contains("too many local"),
                    "{shape}: {err}"
                );
                // The deepest nesting accepted, which every pass must handle. (Some shapes
                // run out of registers or locals first.)
                let (mut ok, mut too_deep) = (1, 1000);
                compile(&nest(ok)).unwrap_or_else(|e| panic!("{shape}: {e}"));
                while too_deep - ok > 1 {
                    let mid = (ok + too_deep) / 2;
                    match compile(&nest(mid)) {
                        Ok(()) => ok = mid,
                        Err(_) => too_deep = mid,
                    }
                }
                assert!(ok >= 40, "{shape}: only {ok} levels accepted");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

/// Without the limit, nesting is bounded by memory: parsing, lowering and dropping a tree keep
/// their pending work on the heap, so a small stack is enough.
#[test]
fn nesting_needs_no_stack() {
    const LEVELS: usize = 5_000;
    let options = ParseOptions {
        max_depth: u32::MAX,
        ..ParseOptions::default()
    };
    std::thread::Builder::new()
        .stack_size(128 << 10)
        .spawn(move || {
            for (shape, nest) in SHAPES {
                let src = nest(LEVELS);
                if let Err(d) = to_hir("test", src.as_bytes(), &options) {
                    // More locals than a function may have.
                    let e = d.to_message("test");
                    assert!(e.contains("too many local"), "{shape}: {e}");
                }
                // Cut off in the middle, so what is parsed so far is dropped.
                let half = &src.as_bytes()[..src.len() / 2];
                assert!(parse_with("test", half, &options).is_err(), "{shape}");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
