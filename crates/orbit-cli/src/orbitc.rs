//! `orbitc`: the OrbitScript compiler, after the reference `luac`.
//!
//! `orbitc [options] [filenames]` compiles Lua source to a binary chunk
//! (the format `string.dump` writes and `load` reads), lists the bytecode
//! of source or binary chunks, or prints a front-end stage. Keeping these
//! here keeps the printers and the disassembler out of the `orbit`
//! interpreter.
//!
//! Options, as in `luac`: `-l` (list), `-o name` (output file, default
//! `orbitc.out`), `-p` (parse only: write nothing), `-s` (strip debug
//! information), `-v` (version), `--` and `-` (standard input). Our own:
//! `--ast` and `--hir` print the syntax tree or the HIR instead of
//! compiling. Unlike `luac`, writing a chunk takes exactly one input file.
//! Files named `*.orb` are OrbitScript (`--hir`, listing and writing; `--ast` is Lua-only for now).
//! An error prints `<program>: <message>` to stderr with exit status 1.

use std::io::Write;
use std::process::ExitCode;

use orbit::Compiler;

mod args;
mod stderr;
use orbit_compiler::bytecode::{UnlinkedChunk, format, verify};
use orbit_lua_syntax::ParseOptions;
use stderr::{err_print, err_println};

/// The file a chunk is written to without `-o`, as `luac.out` for `luac`.
const DEFAULT_OUTPUT: &str = "orbitc.out";

/// What `orbitc` prints or writes for each input.
#[derive(Clone, Copy, PartialEq)]
enum Stage {
    /// Compile (and list with `-l`).
    Bytecode,
    /// `--ast`
    Ast,
    /// `--hir`
    Hir,
}

struct Cli {
    list: bool,
    parse_only: bool,
    strip: bool,
    version: bool,
    stage: Stage,
    output: Option<Vec<u8>>,
    /// Input files; `-` is standard input.
    inputs: Vec<Vec<u8>>,
}

/// The options in `args` (bytes, see [`args`]) and the input files.
fn parse(args: &[Vec<u8>]) -> Result<Cli, String> {
    let mut cli = Cli {
        list: false,
        parse_only: false,
        strip: false,
        version: false,
        stage: Stage::Bytecode,
        output: None,
        inputs: Vec::new(),
    };
    let mut i = 1;
    while i < args.len() {
        let a = args[i].as_slice();
        if !a.starts_with(b"-") || a == b"-" {
            break;
        }
        match a {
            b"--" => {
                i += 1;
                break;
            }
            b"-l" => cli.list = true,
            b"-p" => cli.parse_only = true,
            b"-s" => cli.strip = true,
            b"-v" => cli.version = true,
            b"--ast" => cli.stage = Stage::Ast,
            b"--hir" => cli.stage = Stage::Hir,
            b"-o" => match args.get(i + 1) {
                Some(o) if !o.starts_with(b"-") || o == b"-" => {
                    cli.output = Some(o.clone());
                    i += 1;
                }
                _ => return Err("'-o' needs argument".into()),
            },
            _ => return Err(format!("unrecognized option '{}'", args::text(a))),
        }
        i += 1;
    }
    cli.inputs = args[i..].to_vec();
    Ok(cli)
}

fn usage(prog: &str, message: &str) -> ExitCode {
    err_println!("{prog}: {message}");
    err_print!(
        "usage: {prog} [options] [filenames]\n\
         Available options are:\n  \
         -l       list (shows bytecodes)\n  \
         -o name  output to file 'name' (default is \"{DEFAULT_OUTPUT}\")\n  \
         -p       parse only\n  \
         -s       strip debug information\n  \
         -v       show version information\n  \
         --ast    print the syntax tree instead of compiling\n  \
         --hir    print the HIR instead of compiling\n  \
         --       stop handling options\n  \
         -        stop handling options and process stdin\n"
    );
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    let args = args::args();
    let prog = args
        .first()
        .map_or_else(|| "orbitc".into(), |p| args::text(p));
    // As in `orbit`: liborbit must be the one this program was built with.
    #[cfg(feature = "shared")]
    if let Err(m) = orbit_lib::check_build!() {
        err_println!("{prog}: {m}");
        return ExitCode::FAILURE;
    }
    let cli = match parse(&args) {
        Ok(c) => c,
        Err(e) => return usage(&prog, &e),
    };
    if cli.version {
        println!(
            "OrbitScript {}  compiler for Lua {}, designed by Lua.org, PUC-Rio",
            orbit::VERSION,
            orbit::LUA.release()
        );
        if cli.inputs.is_empty() {
            return ExitCode::SUCCESS;
        }
    }
    if cli.inputs.is_empty() {
        return usage(&prog, "no input files given");
    }
    let writes = cli.stage == Stage::Bytecode && !cli.parse_only;
    if writes && cli.inputs.len() > 1 {
        return usage(&prog, "writing a chunk takes exactly one input file");
    }
    for input in &cli.inputs {
        let path = (input != b"-").then_some(input.as_slice());
        // Source files are text, as `luac` reads them.
        let result = match orbit_std::read_chunk_file(path, orbit::LineEndings::Native) {
            Ok((bytes, source)) => run(&cli, &bytes, &source),
            Err(e) => Err(e.to_string()),
        };
        if let Err(m) = result {
            err_println!("{prog}: {m}");
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}

/// Handle one input: `bytes` is its contents (any `#` line removed) and
/// `source` its chunk source name (`@file` or `=stdin`).
fn run(cli: &Cli, bytes: &[u8], source: &[u8]) -> Result<(), String> {
    let name = Compiler::chunk_id(source);
    let options = ParseOptions::default();
    let mut stdout = std::io::stdout();
    if Compiler::is_orbitscript_name(source) && bytes.first() != format::SIGNATURE.first() {
        return run_orbitscript(cli, bytes, source, &name);
    }
    match cli.stage {
        Stage::Ast => {
            let ast = orbit_lua_syntax::parse_with(&name, bytes, &options)
                .map_err(|d| d.to_message(&name))?;
            let _ = stdout.write_all(&orbit_lua_unparse::unparse(&ast));
            return Ok(());
        }
        Stage::Hir => {
            let hir = orbit_lua_syntax::to_hir(&name, bytes, &options)
                .map_err(|d| d.to_message(&name))?;
            let _ = stdout.write_all(orbit_hir::print(&hir).as_bytes());
            return Ok(());
        }
        Stage::Bytecode => {}
    }
    let chunk = load(bytes, source, &name, &options)?;
    output(cli, &chunk)
}

/// List and write a compiled chunk, as the options ask.
fn output(cli: &Cli, chunk: &UnlinkedChunk) -> Result<(), String> {
    let mut stdout = std::io::stdout();
    if cli.list {
        let _ = stdout.write_all(orbit_compiler::disassemble(chunk).as_bytes());
    }
    if !cli.parse_only {
        let out = cli.output.as_deref().unwrap_or(DEFAULT_OUTPUT.as_bytes());
        let encoded = format::encode(chunk, cli.strip);
        let written = if out == b"-" {
            stdout.write_all(&encoded)
        } else {
            std::fs::write(args::path(out), &encoded)
        };
        written.map_err(|e| format!("cannot write {}: {e}", args::text(out)))?;
    }
    Ok(())
}

/// [`run`] for an OrbitScript file: the HIR, or a compiled chunk.
fn run_orbitscript(cli: &Cli, bytes: &[u8], source: &[u8], name: &str) -> Result<(), String> {
    let options = orbit_orb_syntax::ParseOptions::default();
    match cli.stage {
        Stage::Ast => Err(format!(
            "{name}: --ast is not available for OrbitScript yet"
        )),
        Stage::Hir => {
            // The printer recurses over nested code, unlike the compiler.
            let options = orbit_orb_syntax::ParseOptions {
                max_depth: 200,
                ..options
            };
            let hir =
                orbit_orb_syntax::to_hir(name, bytes, &options).map_err(|d| d.to_message(name))?;
            let _ = std::io::stdout().write_all(orbit_hir::print(&hir).as_bytes());
            Ok(())
        }
        Stage::Bytecode => {
            let mut chunk = Compiler
                .compile_orbitscript(bytes, name, &options)
                .map_err(|e| e.to_string())?;
            chunk.source = source.into();
            output(cli, &chunk)
        }
    }
}

/// Compile source, or decode and check a binary chunk (for listing it, or
/// writing it again stripped).
fn load(
    bytes: &[u8],
    source: &[u8],
    name: &str,
    options: &ParseOptions,
) -> Result<UnlinkedChunk, String> {
    if bytes.first() == format::SIGNATURE.first() {
        let bad = |e: &dyn std::fmt::Display| format!("{name}: bad binary format ({e})");
        let chunk = format::decode(bytes).map_err(|e| bad(&e))?;
        verify::verify(&chunk, verify::Level::Full).map_err(|e| bad(&e))?;
        return Ok(chunk);
    }
    let mut chunk = Compiler
        .compile_lua(bytes, name, options)
        .map_err(|e| e.to_string())?;
    // As `load` does: the source as given, so a chunk read back names it.
    chunk.source = source.into();
    Ok(chunk)
}
