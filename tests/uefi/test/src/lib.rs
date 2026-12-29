//! Stands in for the `test` crate that `cargo test` links into a test
//! program. Rust's own needs threads and a monotonic clock, and std has no
//! threads on UEFI and no clock on firmware without a timer. This one runs
//! the tests one after another, and names each before it starts: a failed
//! test ends the program, because a panic aborts there.
//!
//! `orbit-testkit uefi` builds the crates' tests with
//! `--extern test=<this crate>`. The names and types are those that the
//! code rustc generates for `#[test]` uses. They are not a stable interface,
//! so testkit builds with one fixed Rust version (`TOOLCHAIN` in its
//! `uefi.rs`); a newer one may need changes here.

pub use std::process::ExitCode;
use std::process::Termination;

pub use TestFn::StaticTestFn;
pub use TestName::StaticTestName;

pub struct TestDescAndFn {
    pub desc: TestDesc,
    pub testfn: TestFn,
}

pub struct TestDesc {
    pub name: TestName,
    pub ignore: bool,
    pub ignore_message: Option<&'static str>,
    pub source_file: &'static str,
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub should_panic: ShouldPanic,
    pub compile_fail: bool,
    pub no_run: bool,
    pub test_type: TestType,
}

pub enum TestName {
    StaticTestName(&'static str),
}

pub enum ShouldPanic {
    No,
    Yes,
    YesWithMessage(&'static str),
}

pub enum TestType {
    UnitTest,
    IntegrationTest,
    Unknown,
}

pub enum TestFn {
    StaticTestFn(fn() -> Result<(), String>),
}

pub fn assert_test_result<T: Termination>(result: T) -> Result<(), String> {
    if result.report() == ExitCode::SUCCESS {
        Ok(())
    } else {
        Err("the test returned an error".to_string())
    }
}

/// Runs every test but those `\skip.txt` names, one per line. The lines this
/// prints are read by testkit (`uefi.rs`).
pub fn test_main_env_args(tests: &[&TestDescAndFn]) -> ExitCode {
    let skip = std::fs::read_to_string("\\skip.txt").expect("testkit writes skip.txt");
    let mut skip: Vec<&str> = skip.lines().collect();
    let (mut passed, mut skipped) = (0, 0);
    for test in tests {
        let StaticTestName(name) = test.desc.name;
        if let Some(i) = skip.iter().position(|s| *s == name) {
            skip.swap_remove(i);
            skipped += 1;
            continue;
        }
        // A test that should panic would end the program.
        if test.desc.ignore || !matches!(test.desc.should_panic, ShouldPanic::No) {
            skipped += 1;
            continue;
        }
        println!("testkit: run {name}\r");
        let StaticTestFn(run) = test.testfn;
        if let Err(e) = run() {
            panic!("{e}");
        }
        passed += 1;
    }
    for name in skip {
        println!("testkit: unknown {name}\r");
    }
    println!("testkit: finished {passed} {skipped}\r");
    ExitCode::SUCCESS
}
