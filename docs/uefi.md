# Embedding in a UEFI program

The `orbit` and `orbit-std` crates run in Rust programs for `x86_64-unknown-uefi` and `aarch64-unknown-uefi`. [ADR-17](adr/0017-uefi.md) says what is supported and why. [`tests/uefi`](../tests/uefi/) is a complete program that takes its configuration from an OrbitScript file.

## Setting up

```toml
[dependencies]
orbit = { git = "https://github.com/orbitscript-lang/OrbitScript", default-features = false }
orbit-std = { git = "https://github.com/orbitscript-lang/OrbitScript", default-features = false }

[profile.release]
panic = "abort"

# Unoptimized frames are several times larger, too large for a UEFI stack.
[profile.dev.package."*"]
opt-level = 2
```

`default-features = false` matters for `orbit-std`: its `io` and `os` libraries need a C library, and turning them on for UEFI is a compile error. Add its `json` feature for `std.json`, and `orbit`'s `debug` feature for the `debug` library.

The crates build with the project's minimum Rust version. Reading files needs Rust 1.94, where `std` first supports it on UEFI.

## `main` and the `uefi` crate

The runtime uses `std`, which on UEFI is ready only in a program with an ordinary `fn main`. That is all a program needs if it doesn't use the `uefi` crate.

With the `uefi` crate, don't use its `#[entry]`: `std` would not be initialised, and its clock, output and file functions would crash. Copy [`tests/uefi/entry`](../tests/uefi/entry/) instead, a crate of one file whose documentation says how to use it. It makes both work in one program. Leave off the `uefi` crate's `panic_handler` and `global_allocator` features, since `std` has its own.

## The isolate

```rust
let mut iso = orbit::Runtime::new().new_isolate(
    orbit::Config::default()
        .native_stack_limit(64 << 10)
        .memory_limit(Some(32 << 20)),
);
orbit_std::install(&mut iso, &orbit_std::Options::default())?;
```

- **Stack.** The firmware promises 128 KiB, and going past the end is not caught. `native_stack_limit(64 << 10)` turns calls nested too deeply into a script error with room to spare. Compiling a script doesn't add to it, however deeply the source nests.
- **Memory.** Set a limit. A script that passes it gets the error `not enough memory`; without one it can use up the machine's memory, which ends the program. An isolate takes about 700 KiB to begin with.
- **Allocation speed.** `std` asks the firmware for every allocation, and its allocator is slow when there are many small ones. In QEMU, compiling 60,000 one-line scripts took 7 seconds, and 2 with an allocator that takes large blocks from the firmware and divides them itself. A configuration script won't notice. A program that runs large scripts can set such a `#[global_allocator]`.
- **Random numbers.** Making an isolate asks `std` for a random hash seed, which comes from the firmware's random number protocol (`EFI_RNG_PROTOCOL`), or on x86_64 from the processor when the firmware has none. `std` panics on a machine with neither. For those, pass a number that differs on every boot to `Config::fixed_hash_seed`. A constant is only safe if the program runs no untrusted scripts or data: whoever knows the seed can make tables slow. `math.random` starts from the same seed and the clock, which on UEFI often counts whole seconds, so with a constant seed its numbers can be guessed or repeat. As on other systems, don't use it for secrets.
- **Output.** `print` writes to the firmware's console. `Isolate::set_stdout` sends it elsewhere.
- **Files.** A program that reads files through the `uefi` crate gives the bytes to `Chunk::new`.
- **Before leaving boot services,** drop every isolate. The firmware's allocator, which holds the heap, is gone after `ExitBootServices`.
- **Panics** can't be caught and end the program, so report errors from scripts (`orbit::Error`) rather than unwrapping them.

## The standard library

Both languages use the same library. [`tests/uefi/disk/library.lua`](../tests/uefi/disk/library.lua) calls every function listed as working.

| Library | On UEFI |
|---|---|
| Basic functions | All work, with the notes below for `print`, `warn`, `loadfile` and `dofile` |
| `coroutine`, `string`, `table`, `utf8` | All work |
| `math` | All work |
| `debug` | All work except `debug.debug`. Needs `orbit`'s `debug` feature |
| `package`, `require` | Work for Lua and OrbitScript modules. `package.loadlib` always fails, as there are no C modules |
| `std.json` | All work. Needs `orbit-std`'s `json` feature |
| `io` | Not available, and the global `io` is `nil` |
| `os` | Not available, and the global `os` is `nil`. That includes `os.time`, `os.clock`, `os.date` and `os.getenv`, so a host gives scripts what they need of these |
| `std.ffi` | Not available |

What differs from other systems:

- **`print` and `warn`** end lines with `\r\n`, which the console needs. It takes only text, so bytes that aren't UTF-8 come out as `�` and NUL is left out. A writer given to `set_stdout` gets the bytes unchanged.
- **`loadfile`, `dofile` and `require`** read from the volume the program was started from. Paths use `\`, as in `\config.orb`; a path with `/` in it is taken for a firmware device path and isn't found.
- **`require`** looks in the root of that volume: `package.path` starts as `\?.lua;\?\init.lua;\?.orb;\?\init.orb`, so `require("boot.settings")` finds `\boot\settings.orb`. A program started from the UEFI Shell also takes `LUA_PATH` from the shell's variables, unless `Options::ignore_env` is set.
- **Reading the keyboard doesn't work.** `debug.debug`, and `loadfile` and `dofile` without a file name, wait for an end of line or of input that the firmware's keyboard never sends.
- **Floating point.** The math functions are Rust's own there, not a C library's, so the last digit of a result can differ. Rust's x86_64 UEFI target also computes every `float` operation in software, which is slower and gives NaNs another sign (`0/0` prints `nan` where Linux on x86_64 prints `-nan`). Integers are not affected, nor is ARM64's arithmetic.
- **Locale.** There is only the C locale.
