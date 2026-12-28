//! The standard library's parts built on the public `orbit` API only
//! (ADR-11): `print`, `loadfile`, `dofile`, `debug.debug`, the `io`, `os`,
//! `math`, `package`, `string`, `table` and `utf8` libraries, and
//! `require` finding files on `package.path`.
//!
//! The runtime reads no files and touches no process state; a host that
//! wants scripts to do so installs this crate:
//!
//! ```
//! let rt = orbit::Runtime::new();
//! let mut iso = rt.new_isolate(orbit::Config::default());
//! orbit_std::install(&mut iso, &orbit_std::Options::default()).unwrap();
//! iso.exec(orbit::Chunk::new("assert(print and loadfile and dofile)")).unwrap();
//! ```
//!
//! C modules (`package.cpath`'s searchers, `package.loadlib`) come from
//! `orbit-capi`, which builds on this crate.

// The two libraries are the C library's files, processes and clock, which
// UEFI doesn't have. Said here once, rather than by hundreds of errors.
#[cfg(all(target_os = "uefi", any(feature = "io", feature = "os")))]
compile_error!(
    "orbit-std's `io` and `os` libraries need a C library, which UEFI doesn't have: \
     depend on orbit-std with `default-features = false`"
);

mod base;
mod crt;
#[cfg(feature = "os")]
mod ctime;
#[cfg(feature = "io")]
mod io;
#[cfg(feature = "json")]
mod json;
mod math;
#[cfg(feature = "os")]
mod os;
mod package;
mod stdin;
#[cfg(feature = "io")]
mod stdio;
mod string;
mod sys;
mod table;
#[cfg(feature = "os")]
mod time;
mod utf8;

use orbit::{Error, Isolate, Scope};

pub use base::{STDIN, read_chunk_file};
#[cfg(feature = "io")]
pub use io::{CallCloseF, close_file, share_streams_with_c};
pub use package::{DIRSEP, load_error, path_field, search_path, versioned_env};
pub use stdin::{StandardInput, stdin};
pub use sys::os_error_text;

/// What [`install`] gives scripts. The default is everything this build
/// has, as `lua` gives.
#[derive(Debug, Clone)]
pub struct Options {
    /// `print`, `loadfile`, `dofile` and `debug.debug`.
    pub base: bool,
    /// The `package` library and `require`, with the preload and Lua
    /// searchers.
    pub package: bool,
    /// The `io` library (feature `io`).
    pub io: bool,
    /// The `os` library (feature `os`).
    pub os: bool,
    /// The `string` library, and the string metatable's `__index` and
    /// arithmetic metamethods.
    pub string: bool,
    /// The `table` library.
    pub table: bool,
    /// The `math` library.
    pub math: bool,
    /// The `utf8` library.
    pub utf8: bool,
    /// The `std.json` module (feature `json`), reached through `require`
    /// only.
    pub json: bool,
    /// Ignore environment variables (`LUA_PATH`, `LUA_CPATH` and their
    /// versioned forms), as `lua -E` does.
    pub ignore_env: bool,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            base: true,
            package: true,
            io: cfg!(feature = "io"),
            os: cfg!(feature = "os"),
            string: true,
            table: true,
            math: true,
            utf8: true,
            json: cfg!(feature = "json"),
            ignore_env: false,
        }
    }
}

/// Install the libraries `options` asks for in `iso`: as globals, and in
/// `package.loaded` when the `package` library is open.
pub fn install(iso: &mut Isolate, options: &Options) -> Result<(), Error> {
    iso.scope(|s| {
        if options.base {
            open_base(s)?;
            open_debug(s)?;
        }
        if options.package {
            let t = open_package(s, options.ignore_env)?;
            publish(s, "package", t)?;
        }
        if options.string {
            let t = open_string(s)?;
            publish(s, "string", t)?;
        }
        if options.table {
            let t = open_table(s)?;
            publish(s, "table", t)?;
        }
        #[cfg(feature = "io")]
        if options.io {
            let t = open_io(s)?;
            publish(s, "io", t)?;
        }
        #[cfg(feature = "os")]
        if options.os {
            let t = open_os(s)?;
            publish(s, "os", t)?;
        }
        if options.math {
            let t = open_math(s)?;
            publish(s, "math", t)?;
        }
        if options.utf8 {
            let t = open_utf8(s)?;
            publish(s, "utf8", t)?;
        }
        Ok::<(), Error>(())
    })?;
    // `print`, `io.write` and C's `printf` share the C library's `stdout`
    // and its buffer, unless the host sent standard output elsewhere, or
    // its standard streams carry bytes where the C library's are text
    // streams (Windows).
    #[cfg(feature = "io")]
    if options.io {
        let text = iso.stack(|s| s.line_endings().translates());
        if (!cfg!(windows) || text) && iso.set_process_stdout(stdio::CStdout) {
            iso.stack(io::set_c_stdout);
        }
    }
    #[cfg(feature = "json")]
    if options.json {
        let r = iso.stack(|s| {
            open_json(s)?;
            set_loaded(s, b"std.json")
        });
        // Only running out of memory under a heap limit can fail, and a new
        // isolate's limit leaves room for one small library.
        debug_assert!(r.is_ok(), "installing std.json raised {r:?}");
    }
    Ok(())
}

/// Push the `std.json` module's table: `encode`, `decode`, `null`,
/// `object` and `array`. [`install`] makes it what `require "std.json"`
/// returns.
#[cfg(feature = "json")]
pub fn open_json(s: &mut orbit::stack::Stack<'_>) -> orbit::stack::StackResult<()> {
    json::open(s)
}

/// `package.loaded[name] =` the value on top, popped.
#[cfg(feature = "json")]
fn set_loaded(s: &mut orbit::stack::Stack<'_>, name: &[u8]) -> orbit::stack::StackResult<()> {
    use orbit::stack::{REGISTRY_INDEX, Type};
    if s.raw_get_field(REGISTRY_INDEX, b"_LOADED")? != Type::Table {
        s.set_top(-2)?;
        s.create_table(0, 1);
        s.push_copy(-1);
        s.raw_set_field(REGISTRY_INDEX, b"_LOADED")?;
    }
    s.rotate(-2, 1)?;
    s.raw_set_field(-2, name)?;
    s.set_top(-2)
}

/// Make `lib` the global `name` and what `require(name)` returns.
fn publish<'s>(s: &'s Scope<'s>, name: &str, lib: orbit::Table<'s>) -> Result<(), Error> {
    s.globals().raw_set(name, lib)?;
    s.register_module(name, lib);
    Ok(())
}

/// Give scripts the `ffi` library as the `std.ffi` module (`require
/// "std.ffi"`, `use std::ffi;`; no global): calling C functions in any shared library the
/// process can load, and reading and writing memory through pointers. That
/// is as much power as a C module has, so a host enables it only for
/// scripts it trusts that far (ADR-9). Calling it again does nothing.
#[cfg(feature = "ffi")]
pub fn install_ffi(iso: &mut Isolate) {
    let r = iso.stack(orbit_ffi::install);
    // Only running out of memory under a heap limit can fail, and a new
    // isolate's limit leaves room for one small library.
    debug_assert!(r.is_ok(), "installing ffi raised {r:?}");
}

/// Add `print`, `loadfile` and `dofile` to the global table.
pub fn open_base<'s>(s: &'s Scope<'s>) -> Result<(), Error> {
    base::open(s)
}

/// The `package` library's table, also opening the global `require`:
/// `package.path` and `package.cpath` from the environment unless
/// `ignore_env`, `package.searchpath`, a `package.loadlib` that reports C
/// modules absent (until `orbit-capi` replaces it), and the preload and Lua
/// searchers.
pub fn open_package<'s>(s: &'s Scope<'s>, ignore_env: bool) -> Result<orbit::Table<'s>, Error> {
    package::open(s, ignore_env)
}

/// Add `debug.debug` to the `debug` library, if it is open.
pub fn open_debug<'s>(s: &'s Scope<'s>) -> Result<(), Error> {
    base::open_debug(s)
}

/// The `io` library's table, with the `FILE*` class registered. Open
/// files are flushed if a script ends the process (`os.exit`).
#[cfg(feature = "io")]
pub fn open_io<'s>(s: &'s Scope<'s>) -> Result<orbit::Table<'s>, Error> {
    io::open(s)
}

/// The `os` library's table.
#[cfg(feature = "os")]
pub fn open_os<'s>(s: &'s Scope<'s>) -> Result<orbit::Table<'s>, Error> {
    os::open(s)
}

/// The `math` library's table.
pub fn open_math<'s>(s: &'s Scope<'s>) -> Result<orbit::Table<'s>, Error> {
    math::open(s)
}

/// The `string` library's table. Also points the string metatable at it.
pub fn open_string<'s>(s: &'s Scope<'s>) -> Result<orbit::Table<'s>, Error> {
    string::open(s)
}

/// The `table` library's table.
pub fn open_table<'s>(s: &'s Scope<'s>) -> Result<orbit::Table<'s>, Error> {
    table::open(s)
}

/// The `utf8` library's table.
pub fn open_utf8<'s>(s: &'s Scope<'s>) -> Result<orbit::Table<'s>, Error> {
    utf8::open(s)
}

/// Flush every open file's buffer, as the C library does at exit (standard
/// output is the isolate's to flush: [`Isolate::flush`]).
#[cfg(feature = "io")]
pub fn flush_files() {
    io::flush_all();
}
