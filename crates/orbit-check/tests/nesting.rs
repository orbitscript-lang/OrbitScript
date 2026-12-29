//! The checker recurses over nested code, so it only accepts a depth that fits a 2 MiB thread
//! stack (Rust's default for spawned threads), in debug builds too.

use std::path::Path;

use orbit_check::{Config, Sources, Workspace};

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

struct NoFiles;

impl Sources for NoFiles {
    fn read(&self, _: &Path) -> Option<Vec<u8>> {
        None
    }
}

/// Checks `src`: false when it is nested too deeply.
fn accepts(src: &str) -> bool {
    let mut ws = Workspace::new(Config::default(), Box::new(NoFiles));
    let f = ws.set_source(Path::new("/m/nested.orb"), src.as_bytes().to_vec());
    let mut accepted = true;
    for d in ws.diagnostics(f) {
        if d.code.to_string() == "T0001" {
            assert!(d.message.contains("nested too deeply"), "{}", d.message);
            accepted = false;
        }
    }
    for at in [src.len() / 2, src.len() - 2] {
        ws.type_at(f, at as u32);
        ws.symbol_at(f, at as u32);
        ws.completions_at(f, at as u32);
        ws.signature_at(f, at as u32);
    }
    ws.document_symbols(f);
    accepted
}

#[test]
fn nesting_at_the_limit_fits_a_2_mib_stack() {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(|| {
            for (shape, nest) in SHAPES {
                assert!(!accepts(&nest(5000)), "{shape}");
                let (mut ok, mut too_deep) = (1, 5000);
                assert!(accepts(&nest(ok)), "{shape}");
                while too_deep - ok > 1 {
                    let mid = (ok + too_deep) / 2;
                    if accepts(&nest(mid)) {
                        ok = mid;
                    } else {
                        too_deep = mid;
                    }
                }
                assert!(ok >= 45, "{shape}: only {ok} levels accepted");
            }
        })
        .unwrap()
        .join()
        .unwrap();
}
