//! Nested code is formatted without native recursion, so how deep it may nest is limited by
//! memory only.

use orbit_fmt::{Options, format};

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
        format!("extern f; let x = {}1{};", "f(".repeat(n), ")".repeat(n))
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
    ("types", |n| {
        format!("let x: {}int{} = 1;", "[".repeat(n), "]".repeat(n))
    }),
    ("generic arguments", |n| {
        format!("let x: {}int{} = 1;", "A<".repeat(n), ">".repeat(n))
    }),
    ("optional types", |n| {
        format!("let x: int{} = 1;", "?".repeat(n))
    }),
    ("scopes", |n| format!("{}f();", "scope ".repeat(n))),
];

/// Every way code can nest, far deeper than native recursion could go.
#[test]
fn deep_nesting_fits_a_2_mib_stack() {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(|| {
            for (shape, nest) in SHAPES {
                let src = nest(1000);
                let once = format(src.as_bytes(), Options::default())
                    .unwrap_or_else(|e| panic!("{shape}: {e}"));
                let twice = format(once.as_bytes(), Options::default())
                    .unwrap_or_else(|e| panic!("{shape}: {e}"));
                assert!(once == twice, "{shape}: a second pass changed the output");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
