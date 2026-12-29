# UEFI boot test

A UEFI program that embeds OrbitScript (ADR-17), booted in QEMU on EDK II firmware. It is also the example for [embedding in a UEFI program](../../docs/uefi.md): it reads [`disk/config.orb`](disk/config.orb) from the disk it was started from, gives the script facts about the machine and a function that logs, and gets back which entry to boot.

```sh
rustup target add x86_64-unknown-uefi aarch64-unknown-uefi
sudo apt-get install qemu-system-x86 ovmf qemu-system-arm qemu-efi-aarch64
tests/uefi/run.sh            # both; or name x86_64 or aarch64
```

After the configuration it checks what differs from other systems: a heap whose arenas start small and move as they grow, the memory limit, the native stack limit, compiling deeply nested source, `print` on the console and redirected, and every function of the standard library ([`disk/library.lua`](disk/library.lua), which backs the list in the guide). It then shuts the machine down. The run passes if the program reached its last line; its output is in `target/boot-*/serial.log`.

`entry/` is a small crate that lets a program use both `std` and the `uefi` crate. Its documentation explains why that takes an entry point of its own.
