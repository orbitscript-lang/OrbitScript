//! Runs test scripts with the libraries a UEFI program has, one isolate
//! each. `orbit-testkit uefi` builds this for the machine it runs on, where
//! it records what each script prints, and for UEFI, where it compares.
//!
//! Scripts are named by `list.txt`, one per line: the file, then any of
//! - `ignore-output`: only how the script ends must be the same;
//! - `suite`: a file of the Lua test suite, which checks itself;
//! - `soft`: the suite's shorter mode;
//! - `coroutine`: run it as a coroutine and resume that until it ends.
//!
//! On UEFI the files are on the disk the program was started from. Elsewhere
//! the argument names their directory. The lines that start with `testkit:`
//! are read by testkit.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use orbit::{Chunk, Config, Error, Function, OrbitString, Runtime, Table, Value};

const UEFI: bool = cfg!(target_os = "uefi");

/// What a script printed.
#[derive(Debug, Clone, Default)]
struct Output(Rc<RefCell<Vec<u8>>>);

impl std::io::Write for Output {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs one script: what it printed, and the error it ended with.
fn run(path: &str, options: &[&str]) -> (Vec<u8>, Result<(), String>) {
    let output = Output::default();
    // What docs/uefi.md recommends for the 128 KiB stack UEFI promises. The
    // same everywhere, so that scripts stop at about the same depth.
    let config = Config::default().native_stack_limit(64 << 10);
    let mut isolate = Runtime::new().new_isolate(config);
    let libraries = orbit_std::Options {
        ignore_env: true,
        ..Default::default()
    };
    orbit_std::install(&mut isolate, &libraries).expect("the libraries install");
    isolate.set_stdout(output.clone());

    let (dir, file) = path.split_at(path.rfind(std::path::MAIN_SEPARATOR).unwrap_or(0) + 1);
    let source = std::fs::read(path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let written = output.clone();
    let result = isolate.scope(|s| {
        let write = s.create_function(move |c| {
            let text = c.check::<OrbitString>(0)?;
            written.0.borrow_mut().extend_from_slice(text.as_bytes());
            c.ret(())
        });
        let now = s.create_function(|c| {
            let now = SystemTime::now().duration_since(UNIX_EPOCH);
            c.ret(now.unwrap_or_default().as_secs_f64())
        });
        let prelude = s.load(Chunk::new(include_str!("prelude.lua")).name("=prelude"))?;
        let run_coroutine: Function = prelude
            .call((write, now, s.create_userdata(())))?
            .first()
            .and_then(|f| f.as_function())
            .expect("the prelude returns a function");

        let globals = s.globals();
        let package: Table = globals.get("package")?;
        package.set("path", format!("{dir}?.lua;{dir}?.orb"))?;
        if options.contains(&"suite") {
            globals.set("_port", true)?;
            globals.set("_soft", options.contains(&"soft"))?;
            // The suite must ask for the library.
            globals.set("debug", Value::Nil)?;
        }
        let chunk = Chunk::new(&source).name(format!("@{file}"));
        let script = s.load(chunk)?;
        if options.contains(&"coroutine") {
            run_coroutine.call(script)?;
        } else {
            script.call(())?;
        }
        Ok::<_, Error>(())
    });
    let result = result.map_err(|e| e.to_string());
    drop(isolate);
    let printed = output.0.borrow().clone();
    (printed, result)
}

/// The first line that differs, for a report.
fn difference(expected: &[u8], got: &[u8]) -> String {
    let mut expected = expected.split(|b| *b == b'\n');
    let mut got = got.split(|b| *b == b'\n');
    for n in 1.. {
        let (e, g) = (expected.next(), got.next());
        if e != g {
            let show = |l: Option<&[u8]>| l.map(|l| String::from_utf8_lossy(l).into_owned());
            return format!("line {n}: expected {:?}, got {:?}", show(e), show(g));
        }
        if e.is_none() {
            break;
        }
    }
    "no difference".to_string()
}

fn main() {
    let root = if UEFI {
        "\\".to_string()
    } else {
        std::env::args().nth(1).expect("the scripts' directory") + "/"
    };
    let list = std::fs::read_to_string(format!("{root}list.txt")).expect("list.txt");
    let (mut passed, mut failed) = (0, 0);
    for line in list.lines() {
        let mut words = line.split(' ');
        let name = words.next().unwrap_or_default();
        let options: Vec<&str> = words.collect();
        let has = |o| options.contains(&o);

        println!("testkit: run {name}\r");
        let path = format!("{root}{name}").replace('/', std::path::MAIN_SEPARATOR_STR);
        let (printed, result) = run(&path, &options);
        let mut got = if has("ignore-output") || has("suite") {
            Vec::new()
        } else {
            printed
        };
        if let Err(e) = &result {
            got.extend_from_slice(format!("\nerror: {e}").as_bytes());
        }

        let expected_path = format!("{path}.out");
        let failure = if has("suite") {
            result.err()
        } else if UEFI {
            let expected = std::fs::read(&expected_path).expect("the expected output");
            (expected != got).then(|| difference(&expected, &got))
        } else {
            std::fs::write(&expected_path, got).expect("the expected output is writable");
            None
        };
        match failure {
            None => passed += 1,
            Some(why) => {
                failed += 1;
                println!("testkit: failed {name}: {}\r", why.escape_debug());
            }
        }
    }
    println!("testkit: finished {passed} {failed}\r");
}
