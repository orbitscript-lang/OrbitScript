//! The checker recurses over nested code, but goes on on a new stack from the heap when the
//! thread's runs low, so how deep code may nest is limited by memory only.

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

/// Checks `src`, which may not fail as nested too deeply, and asks for what an editor would.
fn check(shape: &str, src: &str) {
    let mut ws = Workspace::new(Config::default(), Box::new(NoFiles));
    let f = ws.set_source(Path::new("/m/nested.orb"), src.as_bytes().to_vec());
    for d in ws.diagnostics(f) {
        assert_ne!(d.code.to_string(), "T0001", "{shape}: {}", d.message);
    }
    for at in [src.len() / 2, src.len() - 2] {
        ws.type_at(f, at as u32);
        ws.symbol_at(f, at as u32);
        ws.completions_at(f, at as u32);
        ws.signature_at(f, at as u32);
    }
    ws.document_symbols(f);
}

fn on_a_small_stack(f: fn()) {
    std::thread::Builder::new()
        .stack_size(512 << 10)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn deep_nesting_fits_a_small_stack() {
    on_a_small_stack(|| {
        for (shape, nest) in SHAPES {
            check(shape, &nest(2000));
        }
    });
}

/// The type of each function here needs the next one's.
#[test]
fn a_long_line_of_functions_fits_a_small_stack() {
    on_a_small_stack(|| {
        let n = 2000;
        let mut src: String = (0..n)
            .map(|i| format!("fn f{i}(x) {{ f{}(x) }}\n", i + 1))
            .collect();
        src.push_str(&format!("fn f{n}(x) {{ 1 }}\nlet a = f0(1);\n"));
        check("functions", &src);
    });
}

/// Types nest as deep as the code that makes them: comparing, substituting and showing them.
#[test]
fn deep_types_fit_a_small_stack() {
    on_a_small_stack(|| {
        let n = 2000;
        let (open, close) = ("[".repeat(n), "]".repeat(n));
        check(
            "types",
            &format!(
                "fn id<T>(x: T) -> T {{ x }}\n\
                 let a: {open}int{close} = {open}1{close};\n\
                 let b: {open}string{close} = id(a);\n"
            ),
        );
    });
}
