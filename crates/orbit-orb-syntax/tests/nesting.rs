//! Deeply nested programs compile, or give an error, but never overflow the stack: every pass
//! keeps its pending work on the heap. The tests run on a small stack, where a pass that
//! recursed over the source's nesting would overflow.

use orbit_orb_syntax::{ParseOptions, parse, parse_recovering, to_hir};

const STACK: usize = 128 << 10;
const LEVELS: usize = 5_000;

/// A name, and the program nesting one construct `n` deep.
type Shape = (&'static str, fn(usize) -> String);

const SHAPES: &[Shape] = &[
    ("parentheses", |n| {
        format!("let x = {}1{};", "(".repeat(n), ")".repeat(n))
    }),
    ("arrays", |n| {
        format!("let x = {}1{};", "[".repeat(n), "]".repeat(n))
    }),
    ("maps", |n| {
        format!("let x = {}1{};", "#{a: ".repeat(n), "}".repeat(n))
    }),
    ("unary operators", |n| {
        format!("let x = {}1;", "-".repeat(n))
    }),
    ("binary operators", |n| {
        format!("let x = {}1;", "1 ** ".repeat(n))
    }),
    ("calls", |n| {
        format!(
            "fn f(x) {{ x }} let x = {}1{};",
            "f(".repeat(n),
            ")".repeat(n)
        )
    }),
    ("method calls", |n| {
        format!(
            "let a = #{{}}; let x = {}1{};",
            "a.m(".repeat(n),
            ")".repeat(n)
        )
    }),
    ("indexing", |n| {
        format!("let a = [1]; let x = {}1{};", "a[".repeat(n), "]".repeat(n))
    }),
    ("closures", |n| format!("let x = {}1;", "|| ".repeat(n))),
    ("blocks", |n| {
        format!("let x = {}1{};", "{".repeat(n), "}".repeat(n))
    }),
    ("blocks with statements", |n| {
        format!("let x = {}1{};", "{ let y = ".repeat(n), "; y }".repeat(n))
    }),
    ("ifs", |n| {
        format!("let a = 1; {}{}", "if a {".repeat(n), "}".repeat(n))
    }),
    ("matches", |n| {
        format!(
            "let a = 1; let x = {}1{};",
            "match a { _ => ".repeat(n),
            "}".repeat(n)
        )
    }),
    ("loops", |n| {
        format!("let a = 1; {}{}", "while a {".repeat(n), "}".repeat(n))
    }),
    ("functions", |n| {
        format!("{}{}", "fn f() {".repeat(n), "}".repeat(n))
    }),
    ("else branches", |n| {
        format!("{}1{}", "if true { 1 } else {".repeat(n), "}".repeat(n))
    }),
    ("for loops", |n| {
        format!("{}{}", "for i in 1..2 {".repeat(n), "}".repeat(n))
    }),
    ("logical operators", |n| {
        format!("let x = {}true{};", "true && (".repeat(n), ")".repeat(n))
    }),
    ("scope statements", |n| {
        format!("extern f; {}f();", "scope ".repeat(n))
    }),
    ("scopes", |n| {
        format!("{}{}", "scope {".repeat(n), "}".repeat(n))
    }),
    ("templates", |n| {
        format!("let x = {}1{};", "f\"{".repeat(n), "}\"".repeat(n))
    }),
    ("types", |n| {
        format!("let x: {}int{} = [];", "[".repeat(n), "]".repeat(n))
    }),
    ("optional types", |n| {
        format!("let x: int{} = 1;", "?".repeat(n))
    }),
];

/// Runs `f` on a thread with a small stack.
fn on_small_stack(f: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn nesting_has_no_limit() {
    on_small_stack(|| {
        for (shape, nest) in SHAPES {
            let hir = to_hir("test", nest(LEVELS).as_bytes(), &ParseOptions::default())
                .unwrap_or_else(|d| panic!("{shape}: {}", d.to_message("test")));
            // A function has 255 registers, which some of the shapes run out of.
            if let Err(e) = orbit_compiler::compile(&hir) {
                let e = e.to_string();
                assert!(e.contains("too many"), "{shape}: {e}");
            }
        }
    });
}

/// Source that ends inside its nesting: one error when parsing stops at the first, and as many
/// as there are when it goes on.
#[test]
fn unclosed_nesting_is_an_error() {
    on_small_stack(|| {
        for (shape, nest) in SHAPES {
            let mut src = nest(LEVELS).into_bytes();
            src.truncate(src.len() / 2);
            assert!(parse("test", &src).is_err(), "{shape}");
            let (_, errors) = parse_recovering("test", &src, &ParseOptions::default());
            assert!(!errors.is_empty(), "{shape}");
        }
    });
}

/// Patterns are the exception: the code for a nested pattern grows with the square of its depth.
#[test]
fn patterns_have_a_limit() {
    let nested = |n: usize| {
        let src = format!(
            "match 1 {{ {}x{} => 1, _ => 2 }}",
            "(_, ".repeat(n),
            ")".repeat(n)
        );
        parse("test", src.as_bytes()).map(|_| ())
    };
    nested(30).unwrap_or_else(|d| panic!("{}", d.to_message("test")));
    let err = nested(5_000).unwrap_err().to_message("test");
    assert!(err.contains("pattern nested too deeply"), "{err}");
}

/// A tool whose own passes recurse can ask for a limit.
#[test]
fn a_limit_can_be_set() {
    let options = ParseOptions {
        max_depth: 100,
        ..ParseOptions::default()
    };
    on_small_stack(move || {
        for (shape, nest) in SHAPES {
            let (_, errors) = parse_recovering("test", nest(LEVELS).as_bytes(), &options);
            let first = errors
                .first()
                .unwrap_or_else(|| panic!("{shape}: no error"));
            let message = first.to_message("test");
            assert!(message.contains("nested too deeply"), "{shape}: {message}");
            assert!(
                parse_recovering("test", nest(10).as_bytes(), &options)
                    .1
                    .is_empty(),
                "{shape}"
            );
        }
    });
}
