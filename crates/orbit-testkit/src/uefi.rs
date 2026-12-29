//! `uefi`: runs the standard tests inside UEFI firmware, in QEMU.
//!
//! Two kinds of tests boot there (tests/uefi/README.md):
//! - the crates' own `#[test]` functions, one boot per test program, linked
//!   with the stand-in for Rust's `test` crate in `tests/uefi/test`;
//! - scripts: `tests/diff` and `examples/` in one boot each, and one for each
//!   file of the Lua test suite. `tests/uefi/scripts` runs them, first on this
//!   machine to record what each prints.
//!
//! `tests/uefi/skips.txt` lists what cannot run there and why.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::util::{self, Result, io_err};
use crate::{conformance, examples};

const USAGE: &str = "\
usage: orbit-testkit uefi [options] [FILTER...]

Runs the crates' own tests, tests/diff, the Lua 5.5 suite and the examples
inside UEFI firmware in QEMU. tests/uefi/skips.txt lists what is left out.
FILTER limits the run to test programs and scripts whose name contains it
(e.g. orbit-gc/, suite/gc.lua).

options:
  --arch ARCH      x86_64 (default) or aarch64
  --jobs N         machines to run at a time (default: half the processors)
  --timeout SECS   for one boot (default 900)";

/// The Rust version the tests are built with: `tests/uefi/test` stands in
/// for a crate whose interface changes between versions.
const TOOLCHAIN: &str = "1.100.1";

/// The packages whose tests run, with the features a UEFI program can use.
/// Each group is one cargo command, because features apply to all of it.
const PACKAGES: &[&[&str]] = &[
    &[
        "-porbit-virtmem",
        "-porbit-gc",
        "-porbit-bytecode",
        "-porbit-hir",
        "-porbit-lua-text",
        "-porbit-lua-syntax",
        "-porbit-orb-syntax",
        "-porbit-compiler",
        "-porbit-runtime",
    ],
    &[
        "-porbit",
        "--no-default-features",
        "--features=debug,debugger",
    ],
    &["-porbit-std", "--no-default-features", "--features=json"],
];

/// `tests/uefi/skips.txt`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Skips {
    /// Test functions left out, by `PACKAGE/PROGRAM`.
    tests: BTreeMap<String, Vec<String>>,
    /// Scripts, by name.
    scripts: BTreeMap<String, ScriptSkip>,
}

#[derive(Debug, PartialEq, Eq)]
enum ScriptSkip {
    /// Not run at all.
    All,
    /// Run, but not expected to print the same.
    Output,
    /// Run in the Lua suite's shorter mode (`_soft`).
    Soft,
    /// Run without these lines.
    Lines(Vec<(usize, usize)>),
}

fn parse_skips(text: &str) -> Result<Skips> {
    let mut skips = Skips::default();
    for (i, line) in text.lines().enumerate() {
        let (fields, reason) = util::manifest_fields(line);
        let err = |msg: &str| Err(format!("tests/uefi/skips.txt:{}: {msg}", i + 1));
        let duplicate = match fields.as_slice() {
            [] => continue,
            _ if reason.is_empty() => return err("a skip needs a # reason"),
            ["test", program, name] => {
                let names = skips.tests.entry(program.to_string()).or_default();
                let duplicate = names.iter().any(|n| n == name);
                names.push(name.to_string());
                duplicate
            }
            ["script", name, what] => {
                let skip = match *what {
                    "all" => ScriptSkip::All,
                    "output" => ScriptSkip::Output,
                    "soft" => ScriptSkip::Soft,
                    _ => {
                        let ranges = what.strip_prefix("lines=").and_then(|v| {
                            v.split(',')
                                .map(conformance::line_range)
                                .collect::<Option<Vec<_>>>()
                        });
                        match ranges {
                            Some(r) => ScriptSkip::Lines(r),
                            None => return err("expected all, output, soft or lines=A-B[,C-D]"),
                        }
                    }
                };
                skips.scripts.insert(name.to_string(), skip).is_some()
            }
            _ => return err("expected `test PROGRAM NAME` or `script FILE WHAT`"),
        };
        if duplicate {
            return err("listed twice");
        }
    }
    Ok(skips)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Arch {
    X86_64,
    Aarch64,
}

impl Arch {
    fn target(self) -> &'static str {
        match self {
            Arch::X86_64 => "x86_64-unknown-uefi",
            Arch::Aarch64 => "aarch64-unknown-uefi",
        }
    }

    /// The name firmware looks for on a disk it can boot from.
    fn boot_file(self) -> &'static str {
        match self {
            Arch::X86_64 => "BOOTX64.EFI",
            Arch::Aarch64 => "BOOTAA64.EFI",
        }
    }

    /// The firmware and the initial content of its settings store.
    fn firmware(self) -> (&'static str, &'static str) {
        match self {
            Arch::X86_64 => (
                "/usr/share/OVMF/OVMF_CODE_4M.fd",
                "/usr/share/OVMF/OVMF_VARS_4M.fd",
            ),
            Arch::Aarch64 => (
                "/usr/share/AAVMF/AAVMF_CODE.no-secboot.fd",
                "/usr/share/AAVMF/AAVMF_VARS.fd",
            ),
        }
    }

    fn qemu(self) -> Command {
        let (program, args): (_, &[&str]) = match self {
            Arch::X86_64 => ("qemu-system-x86_64", &["-machine", "q35"]),
            Arch::Aarch64 => (
                "qemu-system-aarch64",
                &["-machine", "virt", "-cpu", "cortex-a72"],
            ),
        };
        let mut c = Command::new(program);
        c.args(args);
        c
    }
}

struct Options {
    arch: Arch,
    jobs: usize,
    timeout: Duration,
    filters: Vec<String>,
}

impl Options {
    fn selects(&self, name: &str) -> bool {
        self.filters.is_empty() || self.filters.iter().any(|f| name.contains(f.as_str()))
    }
}

/// How a program that was booted ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// It printed `testkit: finished`.
    Finished,
    /// The firmware went on without it: it panicked or crashed.
    Died,
    TimedOut,
}

pub fn main(args: &[String]) -> Result<bool> {
    let processors = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut opts = Options {
        arch: Arch::X86_64,
        jobs: (processors / 2).max(1),
        timeout: Duration::from_secs(900),
        filters: Vec::new(),
    };
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut val = || {
            it.next()
                .ok_or_else(|| format!("{a} needs a value\n\n{USAGE}"))
        };
        match a.as_str() {
            "--arch" => {
                opts.arch = match val()?.as_str() {
                    "x86_64" => Arch::X86_64,
                    "aarch64" => Arch::Aarch64,
                    other => return Err(format!("unknown --arch {other:?}")),
                }
            }
            "--jobs" => {
                let v = val()?;
                let jobs = v.parse().ok().filter(|n| *n > 0);
                opts.jobs = jobs.ok_or_else(|| format!("bad --jobs {v:?}"))?;
            }
            "--timeout" => {
                let v = val()?;
                let secs = v.parse().map_err(|_| format!("bad --timeout {v:?}"))?;
                opts.timeout = Duration::from_secs(secs);
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(true);
            }
            s if s.starts_with('-') => return Err(format!("unknown option {s}\n\n{USAGE}")),
            s => opts.filters.push(s.to_string()),
        }
    }

    let root = util::repo_root();
    let path = root.join("tests/uefi/skips.txt");
    let skips = parse_skips(&fs::read_to_string(&path).map_err(io_err(path.display()))?)?;
    let work = root.join("target/testkit/uefi").join(opts.arch.target());
    util::fresh_dir(&work)?;

    let tests = run_tests(&opts, &skips, &root, &work)?;
    let scripts = run_scripts(&opts, &skips, &root, &work)?;
    Ok(tests && scripts)
}

/// Runs cargo with [`TOOLCHAIN`] and returns what it printed.
fn cargo(dir: &Path, args: &[&str], rustflags: Option<&str>) -> Result<String> {
    let mut c = Command::new("rustup");
    c.args(["run", TOOLCHAIN, "cargo"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit());
    if let Some(flags) = rustflags {
        c.env("RUSTFLAGS", flags);
    }
    let out = c.output().map_err(io_err("running rustup"))?;
    if !out.status.success() {
        return Err(format!(
            "cargo {} failed. The UEFI tests need Rust {TOOLCHAIN} (rustup toolchain install \
             {TOOLCHAIN} --target x86_64-unknown-uefi --target aarch64-unknown-uefi)",
            args.join(" ")
        ));
    }
    String::from_utf8(out.stdout).map_err(|e| format!("cargo's output: {e}"))
}

/// The files cargo's `--message-format=json` output names: `(PACKAGE,
/// target, files, executable)` for each target it built.
fn built(messages: &str) -> Result<Vec<Built>> {
    let mut out = Vec::new();
    for line in messages.lines() {
        let m: serde_json::Value =
            serde_json::from_str(line).map_err(|e| format!("cargo's output: {e}"))?;
        if m["reason"] != "compiler-artifact" {
            continue;
        }
        let text = |v: &serde_json::Value| v.as_str().map(str::to_string);
        // The package's directory has its name, in this repository.
        let manifest = PathBuf::from(text(&m["manifest_path"]).unwrap_or_default());
        let package = manifest
            .parent()
            .and_then(Path::file_name)
            .map_or(String::new(), |n| n.to_string_lossy().into_owned());
        let files = m["filenames"].as_array().into_iter().flatten();
        out.push(Built {
            package,
            target: text(&m["target"]["name"]).unwrap_or_default(),
            files: files.filter_map(text).map(PathBuf::from).collect(),
            executable: text(&m["executable"]).map(PathBuf::from),
        });
    }
    Ok(out)
}

struct Built {
    package: String,
    target: String,
    files: Vec<PathBuf>,
    executable: Option<PathBuf>,
}

/// The crates' own tests.
fn run_tests(opts: &Options, skips: &Skips, root: &Path, work: &Path) -> Result<bool> {
    let target = opts.arch.target();
    let uefi = root.join("tests/uefi");
    let json = "--message-format=json";
    let stand_in = cargo(
        &uefi,
        &[
            "build",
            "--release",
            "--locked",
            "-ptest",
            "--target",
            target,
            json,
        ],
        None,
    )?;
    let stand_in = built(&stand_in)?
        .into_iter()
        .filter(|b| b.target == "test")
        .flat_map(|b| b.files)
        .find(|f| f.extension().is_some_and(|e| e == "rlib"))
        .ok_or("cargo did not name the stand-in for the test crate")?;

    // A directory of its own: the flag would rebuild everything in target/.
    let target_dir = root.join("target/uefi-tests");
    let target_dir = format!("--target-dir={}", target_dir.display());
    let flags = format!("--extern test={}", stand_in.display());
    let mut programs = Vec::new();
    for packages in PACKAGES {
        let mut args = vec!["test", "--no-run", "--release", "--locked", json];
        args.extend(["--lib", "--tests", "--target", target, &target_dir]);
        args.extend(*packages);
        for b in built(&cargo(root, &args, Some(&flags))?)? {
            if let Some(executable) = b.executable {
                programs.push((format!("{}/{}", b.package, b.target), executable));
            }
        }
    }
    for name in skips.tests.keys() {
        if !programs.iter().any(|(n, _)| n == name) {
            return Err(format!("tests/uefi/skips.txt: no test program {name}"));
        }
    }
    programs.retain(|(name, _)| opts.selects(name));

    println!("{} test programs on {target}", programs.len());
    let results = in_parallel(opts.jobs, programs, |(name, program)| {
        let skip = skips.tests.get(&name).map_or(&[][..], Vec::as_slice);
        run_test_program(opts, &name, &program, skip, work)
    })?;
    let (mut passed, mut skipped, mut failed) = (0, 0, 0);
    for r in results {
        passed += r.0;
        skipped += r.1;
        failed += r.2;
    }
    println!("{passed} tests passed, {skipped} skipped, {failed} failed\n");
    Ok(failed == 0)
}

/// Runs `work` on each item, `jobs` at a time.
fn in_parallel<T: Send, R: Send>(
    jobs: usize,
    items: Vec<T>,
    work: impl Fn(T) -> Result<R> + Sync,
) -> Result<Vec<R>> {
    let jobs = jobs.min(items.len());
    let queue = Mutex::new(VecDeque::from(items));
    let next = || queue.lock().expect("no thread panicked").pop_front();
    let worker = || {
        let mut results = Vec::new();
        while let Some(item) = next() {
            results.push(work(item)?);
        }
        Ok::<_, String>(results)
    };
    let mut results = Vec::new();
    std::thread::scope(|s| {
        let workers: Vec<_> = (0..jobs).map(|_| s.spawn(worker)).collect();
        for w in workers {
            results.extend(w.join().expect("no thread panicked")?);
        }
        Ok(results)
    })
}

/// Boots one test program and returns how many tests passed, were skipped
/// and failed. A failed test ends the program, so it boots again without
/// that test, to run those after it.
fn run_test_program(
    opts: &Options,
    name: &str,
    program: &Path,
    skip: &[String],
    work: &Path,
) -> Result<(usize, usize, usize)> {
    let start = Instant::now();
    let mut skip = skip.to_vec();
    let mut failures = 0;
    let listed = skip.len();
    let disk = work.join(name.replace('/', "-"));
    loop {
        util::fresh_dir(&disk)?;
        fs::write(disk.join("skip.txt"), skip.join("\n")).map_err(io_err("skip.txt"))?;
        let (end, log) = boot(opts, program, &disk)?;
        let lines = reports(&log);
        let unknown = lines.iter().filter(|(what, _)| *what == "unknown");
        for (_, test) in unknown {
            println!("  FAIL {name}: tests/uefi/skips.txt names {test}, which does not exist");
            failures += 1;
        }
        if let (End::Finished, Some(("finished", counts))) = (end, lines.last()) {
            let mut counts = counts.split(' ').map(|n| n.parse().unwrap_or(0));
            let passed = counts.next().unwrap_or(0);
            // Not those that failed on an earlier boot.
            let skipped = counts.next().unwrap_or(0) - (skip.len() - listed);
            if failures == 0 {
                let secs = util::secs(start.elapsed());
                println!("  ok   {name}: {passed} passed, {skipped} skipped, {secs}");
            }
            return Ok((passed, skipped, failures));
        }
        failures += 1;
        let running = lines.iter().rev().find(|(what, _)| *what == "run");
        let test = running.map_or("(before the first test)", |(_, t)| *t);
        println!("  FAIL {name}: {test} ({end:?})");
        print!(
            "{}",
            util::indent(&util::tail(log.as_bytes(), 8), "       | ")
        );
        if running.is_none() {
            return Ok((0, 0, failures));
        }
        skip.push(test.to_string());
    }
}

/// The lines meant for testkit: `testkit: WHAT REST` as `(WHAT, REST)`.
fn reports(log: &str) -> Vec<(&str, &str)> {
    log.lines()
        .filter_map(|l| l.strip_prefix("testkit: ")?.split_once(' '))
        .collect()
}

/// tests/diff, the Lua suite and the examples.
fn run_scripts(opts: &Options, skips: &Skips, root: &Path, work: &Path) -> Result<bool> {
    let disk = work.join("scripts");
    util::fresh_dir(&disk)?;
    let scripts = prepare_scripts(opts, skips, root, &disk)?;
    if scripts.is_empty() {
        return Ok(true);
    }
    fs::write(disk.join("list.txt"), scripts.join("\n")).map_err(io_err("list.txt"))?;

    let build = |target: Option<&str>| {
        let mut args = vec!["build", "--release", "--locked", "-puefi-scripts"];
        args.push("--message-format=json");
        args.extend(target.map(|_| "--target"));
        args.extend(target);
        let messages = cargo(&root.join("tests/uefi"), &args, None)?;
        let mut programs = built(&messages)?.into_iter();
        programs
            .find_map(|b| b.executable)
            .ok_or_else(|| "cargo did not name the script runner".to_string())
    };
    let target = opts.arch.target();
    let here = build(None)?;
    let there = build(Some(target))?;

    println!("{} scripts on {target}", scripts.len());
    let recorded = Command::new(here)
        .arg(&disk)
        .stdin(Stdio::null())
        .output()
        .map_err(io_err("running the scripts here"))?;
    let log = String::from_utf8_lossy(&recorded.stdout);
    if !recorded.status.success() || !log.contains("testkit: finished") {
        return Err(format!(
            "the scripts do not run on this machine:\n{}\n{}",
            util::tail(&recorded.stdout, 5),
            util::tail(&recorded.stderr, 5)
        ));
    }
    let failed_here = report_scripts("here", &log);

    // One boot for each suite file, because some take long, and for each
    // other directory.
    let mut boots: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for script in scripts {
        let name = script.split(' ').next().unwrap_or_default();
        let boot = match name.split_once('/') {
            Some(("suite", _)) => name.replace('/', "-"),
            Some((dir, _)) => dir.to_string(),
            None => name.to_string(),
        };
        boots.entry(boot).or_default().push(script);
    }
    let failed = in_parallel(opts.jobs, boots.into_iter().collect(), |(name, scripts)| {
        let own = work.join(format!("scripts-{name}"));
        util::copy_dir(&disk, &own).map_err(io_err(own.display()))?;
        fs::write(own.join("list.txt"), scripts.join("\n")).map_err(io_err("list.txt"))?;
        run_script_boot(opts, &name, &there, &own)
    })?;
    let failed = failed_here + failed.iter().sum::<usize>();
    println!("{failed} scripts failed");
    Ok(failed == 0)
}

/// Boots the script runner and returns how many scripts failed.
fn run_script_boot(opts: &Options, name: &str, runner: &Path, disk: &Path) -> Result<usize> {
    let start = Instant::now();
    let (end, log) = boot(opts, runner, disk)?;
    let mut failed = report_scripts(opts.arch.target(), &log);
    if end != End::Finished {
        failed += 1;
        let lines = reports(&log);
        let running = lines.iter().rev().find(|(what, _)| *what == "run");
        let script = running.map_or("(before the first script)", |(_, s)| *s);
        println!("  FAIL {script} ({end:?}); the scripts after it did not run");
        print!(
            "{}",
            util::indent(&util::tail(log.as_bytes(), 8), "       | ")
        );
    }
    if failed == 0 {
        println!("  ok   {name} {}", util::secs(start.elapsed()));
    }
    Ok(failed)
}

fn report_scripts(place: &str, log: &str) -> usize {
    let lines = reports(log);
    let failed = lines.iter().filter(|(what, _)| *what == "failed");
    failed
        .map(|(_, why)| println!("  FAIL {why} ({place})"))
        .count()
}

struct Script {
    /// Its path on the disk.
    name: String,
    /// Options for the runner, each after a space.
    options: String,
    /// Lines to disable.
    without: Vec<(usize, usize)>,
}

impl Script {
    fn new(name: String) -> Script {
        Script {
            name,
            options: String::new(),
            without: Vec::new(),
        }
    }
}

/// Copies the scripts to `disk` and returns the runner's list of them
/// (`tests/uefi/scripts`).
fn prepare_scripts(opts: &Options, skips: &Skips, root: &Path, disk: &Path) -> Result<Vec<String>> {
    let copy = |from: &str, to: &str| {
        util::copy_dir(&root.join(from), &disk.join(to)).map_err(io_err(from))
    };
    copy("tests/diff", "diff")?;
    copy("tests/lua-5.5/suite", "suite")?;
    copy("examples", "examples")?;

    let mut all: Vec<Script> = Vec::new();
    for entry in fs::read_dir(disk.join("diff")).map_err(io_err("tests/diff"))? {
        let name = entry.map_err(io_err("tests/diff"))?.file_name();
        if let Some(name) = name.to_str().filter(|n| n.ends_with(".lua")) {
            all.push(Script::new(format!("diff/{name}")));
        }
    }
    all.sort_by(|a, b| a.name.cmp(&b.name));
    for e in conformance::load_manifest("5.5")? {
        if e.skip.is_none() {
            let coroutine = if e.yields.is_empty() {
                ""
            } else {
                " coroutine"
            };
            all.push(Script {
                options: format!(" suite{coroutine}"),
                without: [e.needs_clibs, e.deviates].concat(),
                ..Script::new(format!("suite/{}", e.file))
            });
        }
    }
    for e in examples::load(root)? {
        let twin = e.twin(&root.join("examples"));
        for file in std::iter::once(e.entry).chain(twin) {
            all.push(Script::new(format!("examples/{}/{file}", e.dir)));
        }
    }

    for name in skips.scripts.keys() {
        if !all.iter().any(|s| s.name == *name) {
            return Err(format!("tests/uefi/skips.txt: no script {name}"));
        }
    }
    let mut list = Vec::new();
    for mut script in all {
        let name = &script.name;
        if !opts.selects(name) {
            continue;
        }
        match skips.scripts.get(name) {
            Some(ScriptSkip::All) => continue,
            Some(ScriptSkip::Output) => script.options.push_str(" ignore-output"),
            Some(ScriptSkip::Soft) => script.options.push_str(" soft"),
            Some(ScriptSkip::Lines(more)) => script.without.extend(more),
            None => {}
        }
        if !script.without.is_empty() {
            let path = disk.join(name);
            let source = fs::read_to_string(&path).map_err(io_err(name))?;
            let source = conformance::disable_lines(&source, &script.without, "not on UEFI");
            fs::write(&path, source).map_err(io_err(name))?;
        }
        list.push(script.name + &script.options);
    }
    Ok(list)
}

/// Boots `program` with `disk` as the disk it starts from, and returns what
/// it printed, without the firmware's own output before it.
fn boot(opts: &Options, program: &Path, disk: &Path) -> Result<(End, String)> {
    let (firmware, settings) = opts.arch.firmware();
    let boot = disk.join("EFI/BOOT");
    fs::create_dir_all(&boot).map_err(io_err(boot.display()))?;
    let copy = |from: &Path, to: &Path| {
        fs::copy(from, to)
            .map(|_| ())
            .map_err(io_err(from.display()))
    };
    copy(program, &boot.join(opts.arch.boot_file()))?;
    let vars = disk.with_extension("vars");
    copy(Path::new(settings), &vars)?;

    let mut machine = opts.arch.qemu();
    machine
        .args(["-m", "2048", "-display", "none", "-serial", "stdio"])
        .args(["-monitor", "none", "-net", "none", "-no-reboot"])
        // Random numbers for an isolate's hash seed.
        .args(["-device", "virtio-rng-pci"])
        .arg("-drive")
        .arg(format!("if=pflash,format=raw,readonly=on,file={firmware}"))
        .arg("-drive")
        .arg(format!("if=pflash,format=raw,file={}", vars.display()))
        .arg("-drive")
        .arg(format!(
            "if=none,id=disk,format=raw,file=fat:rw:{}",
            disk.display()
        ))
        .args(["-device", "virtio-blk-pci,drive=disk"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut machine = machine.spawn().map_err(io_err("running QEMU"))?;
    let mut serial = machine.stdout.take().expect("stdout is piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = serial.read(&mut buf) {
            if tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });

    let deadline = Instant::now() + opts.timeout;
    let mut raw = Vec::new();
    let end = loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(bytes) => raw.extend_from_slice(&bytes),
            Err(mpsc::RecvTimeoutError::Timeout) => break End::TimedOut,
            // QEMU ended, which the program did not ask for.
            Err(mpsc::RecvTimeoutError::Disconnected) => break End::Died,
        }
        if let Some(end) = ended(program_output(&raw)) {
            break end;
        }
    };
    // It may have ended already.
    let _ = machine.kill();
    let _ = machine.wait();
    let log = clean(program_output(&raw));
    let path = disk.with_extension("log");
    fs::write(&path, &log).map_err(io_err(path.display()))?;
    Ok((end, log))
}

/// What the firmware prints when it starts a program.
const STARTING: &[u8] = b"BdsDxe: starting Boot";

/// The output from where the firmware first started a program.
fn program_output(raw: &[u8]) -> &[u8] {
    match find(raw, STARTING) {
        Some(i) => &raw[i + STARTING.len()..],
        None => &[],
    }
}

fn find(text: &[u8], what: &[u8]) -> Option<usize> {
    text.windows(what.len()).position(|w| w == what)
}

/// Whether a program with this output has ended, and how. The firmware says
/// so when a program returns, by what it does next, or when it crashes.
fn ended(output: &[u8]) -> Option<End> {
    if let Some(i) = find(output, b"testkit: finished ") {
        return output[i..].contains(&b'\n').then_some(End::Finished);
    }
    let after = [
        &b"BdsDxe: "[..],
        b"!!!! X64 Exception",
        b"Synchronous Exception",
    ];
    after
        .iter()
        .any(|a| find(output, a).is_some())
        .then_some(End::Died)
}

/// `output` as text, without carriage returns and terminal escapes.
fn clean(output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {}
            // ESC [ PARAMETERS LETTER
            '\x1b' => {
                chars.find(|c| c.is_ascii_alphabetic());
            }
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_skips() {
        let skips = parse_skips(
            "# a comment\n\
             test orbit-gc/gc spawns # threads\n\
             script diff/io.lua all # no io\n\
             script suite/db.lua lines=3-4,9 # no io\n",
        )
        .unwrap();
        assert_eq!(skips.tests["orbit-gc/gc"], ["spawns"]);
        assert_eq!(skips.scripts["diff/io.lua"], ScriptSkip::All);
        assert_eq!(
            skips.scripts["suite/db.lua"],
            ScriptSkip::Lines(vec![(3, 4), (9, 9)])
        );
    }

    #[test]
    fn rejects_bad_skips() {
        for bad in [
            "test a b",
            "test a # no name",
            "script a some # what",
            "script a lines=x # range",
            "script a all # one\nscript a all # two",
            "test a b # one\ntest a b # two",
        ] {
            assert!(parse_skips(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_real_skips_parse_and_name_real_scripts() {
        let root = util::repo_root();
        let text = fs::read_to_string(root.join("tests/uefi/skips.txt")).unwrap();
        for name in parse_skips(&text).unwrap().scripts.keys() {
            let path = match name.strip_prefix("suite/") {
                Some(file) => root.join("tests/lua-5.5/suite").join(file),
                None if name.starts_with("diff/") => root.join("tests").join(name),
                None => root.join(name),
            };
            assert!(path.is_file(), "{name}");
        }
    }

    #[test]
    fn tells_how_a_program_ended() {
        let raw = b"BdsDxe: loading Boot0001\r\nBdsDxe: starting Boot0001 \"disk\"\r\n";
        assert_eq!(ended(program_output(raw)), None);
        let after = |more: &[u8]| ended(program_output(&[raw, more].concat()));
        assert_eq!(after(b"testkit: finished 3"), None);
        assert_eq!(after(b"testkit: finished 3 0\r\n"), Some(End::Finished));
        assert_eq!(after(b"BdsDxe: failed to start"), Some(End::Died));
    }

    #[test]
    fn cleans_and_reads_the_output() {
        let log = clean(b"\x1b[2J\x1b[01;01Htestkit: run a b\r\nnoise\r\n");
        assert_eq!(log, "testkit: run a b\nnoise\n");
        assert_eq!(reports(&log), [("run", "a b")]);
    }
}
