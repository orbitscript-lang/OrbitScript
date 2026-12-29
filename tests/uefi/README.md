# UEFI tests

Two kinds of tests run in UEFI firmware, both in QEMU: a program that embeds OrbitScript the way a user would, and the standard tests.

## The boot test

A UEFI program that embeds OrbitScript (ADR-17), booted in QEMU on EDK II firmware. It is also the example for [embedding in a UEFI program](../../docs/uefi.md): it reads [`disk/config.orb`](disk/config.orb) from the disk it was started from, gives the script facts about the machine and a function that logs, and gets back which entry to boot.

```sh
rustup target add x86_64-unknown-uefi aarch64-unknown-uefi
sudo apt-get install qemu-system-x86 ovmf qemu-system-arm qemu-efi-aarch64
tests/uefi/run.sh            # both; or name x86_64 or aarch64
```

After the configuration it checks what differs from other systems: a heap whose arenas start small and move as they grow, the memory limit, the native stack limit, compiling deeply nested source, `print` on the console and redirected, and every function of the standard library ([`disk/library.lua`](disk/library.lua), which backs the list in the guide). It then shuts the machine down. The run passes if the program reached its last line; its output is in `target/boot-*/serial.log`.

`entry/` is a small crate that lets a program use both `std` and the `uefi` crate. Its documentation explains why that takes an entry point of its own.

`allocator/` is a global allocator that suits a scripting engine better than the firmware's. The boot test runs on it and checks it, with an event callback that allocates too. The standard tests below run on the firmware's allocator, so both are covered.

## The standard tests

`cargo testkit uefi` runs as much of the repository's own tests in the firmware as can run there:

- the `#[test]` functions of the crates a UEFI program links, one boot for each test program;
- [`tests/diff`](../diff), the [Lua 5.5 suite](../lua-5.5) and the [examples](../../examples).

```sh
rustup toolchain install 1.100.1 --profile minimal --target x86_64-unknown-uefi --target aarch64-unknown-uefi
cargo testkit uefi                      # x86_64
cargo testkit uefi --arch aarch64
cargo testkit uefi orbit-gc/ suite/gc   # only names that contain one of these
```

[`skips.txt`](skips.txt) lists what is left out or runs differently, with the reason for each. The run fails if it names a test that doesn't exist. Each boot's output is in `target/testkit/uefi/`.

- **Test functions.** Rust's own `test` crate needs threads and a monotonic clock, and UEFI gives `std` no threads and not always a clock. [`test/`](test) stands in for it. The code rustc generates for `#[test]` is written against that crate, whose interface changes between versions, so the tests are built with one fixed Rust version. To move to another, change `TOOLCHAIN` in `crates/orbit-testkit/src/uefi.rs` and adapt `test/` to what the compiler reports. A failed test ends its program, since a panic can't be caught there, so testkit boots the program again without that test to run the rest.
- **Scripts.** [`scripts/`](scripts) runs them on the libraries a UEFI program has, with a small stand-in for the parts of `io` and `os` that the tests use to print and tell the time. The same program first runs on the development machine to record what each script prints, and the firmware's output must match. The suite's files check themselves. They run with `_port`, which turns off checks that hold only on common systems.
