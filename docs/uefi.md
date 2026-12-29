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

`default-features = false` matters for `orbit-std`: its `io` and `os` libraries need a C library, and turning them on for UEFI is a compile error. Add the `json` feature for `std.json`.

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
- **Random numbers.** Making an isolate asks `std` for a random hash seed, which comes from the firmware's random number protocol, or on x86_64 from the processor (Rust 1.90 and later). `std` panics on a machine with neither. For those, pass a number that differs on every boot to `Config::fixed_hash_seed`. A constant is only safe if the program runs no untrusted scripts or data: whoever knows the seed can make tables slow. `math.random` starts from the clock; call `math.randomseed` for better.
- **Output.** `print` writes to the console. `Isolate::set_stdout` sends it elsewhere.
- **Files.** `loadfile`, `dofile` and `require` read from the volume the program was started from, with paths like `\config.orb`, and need Rust 1.94. A program that reads files through the `uefi` crate gives the bytes to `Chunk::new` instead.
- **Before leaving boot services,** drop every isolate. The firmware's allocator, which holds the heap, is gone after `ExitBootServices`.
- **Panics** can't be caught and end the program, so report errors from scripts (`orbit::Error`) rather than unwrapping them.

## Rust versions

| Rust | What works |
|---|---|
| 1.75 | The runtime builds (our minimum), with console output |
| 1.90 | Hash seeds from the processor on x86_64 without firmware support |
| 1.94 | Reading files through `std` |
| 1.95 | The `uefi` crate 0.42, which `tests/uefi` uses |
