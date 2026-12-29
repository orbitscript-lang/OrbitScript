# OrbitScript: working agreement for contributors and agents

## Non-negotiables
- **Stable Rust only.** No nightly or beta features, no `#![feature]`, no `-Z` flags. The one exception is a test tool: the weekly AddressSanitizer run (`tests/asan/run.sh`, `.github/workflows/sanitizers.yml`) builds the tests with a nightly and `-Zsanitizer=address`. Nothing it builds ships, nothing in the code may need it, and it gates no pull request.
- **Builds with Rust 1.75 (the MSRV, ADR-6).** Edition 2021 and nothing newer than 1.75: no let chains, `is_none_or`, `repeat_n`, inline `const {}`, `c"..."` literals, `#[allow(.., reason = ..)]`, trait upcasting or `unsafe extern`. Clippy flags newer std APIs (`incompatible_msrv`), but only a 1.75 build catches language features, so run the check below. Our own builds and releases use current stable.
- **No `unsafe` in our code.** The workspace sets `unsafe_code = "forbid"`. The exceptions are the future `orbit-jit` crate, `orbit-virtmem` (virtual memory buffer for arena slots, ADR-2), `orbit-gc`'s memory-trimming calls (glibc `malloc_trim` and macOS `malloc_zone_pressure_relief`) behind its `memory-trimming` feature (ADR-2, ADR-6), `orbit-capi/src/ffi.rs` (C modules, ADR-8), `orbit-ffi/src/sys.rs` (the `ffi` library, ADR-9), `orbit-std/src/crt.rs` (the C library's `strerror` and `fflush`, ADR-6), `orbit-std/src/stdio.rs` (C stdio behind `io`'s file handles, ADR-15), `orbit-std/src/ctime.rs` (the C library's local time for `os.date` and `os.time`, ADR-6), `orbit-locale/src/sys.rs` (the C library's locale objects, ADR-13), `orbit-cli/src/signals.rs` (giving the `orbit` CLI's signals their default action back, ADR-6), the one-file Windows AF_UNIX socket and named-event wrapper for the debugger (ADR-12, until std's Windows Unix sockets are stable), and `orbit-dap/src/process.rs` (signalling and macOS process inspection for `--debug-attach`, ADR-12), and the test program's `tests/uefi/entry` and `tests/uefi/allocator` (a UEFI entry point and global allocator, ADR-17). Anything else needs a maintainer's sign-off in an ADR.
- **Dependencies are justified.** Add a row to `DEPS.md` (reason plus measured size cost) in the same PR. `orbit-gc`, `orbit-runtime` and `orbit-compiler` take no runtime dependencies without an ADR.
- **Platform gaps are filled by safe Rust, a safe-interface crate or an ADR-6 exception**, never by running another program or depending on an undocumented output format; the PR records the options compared (ADR-7).
- **Greenfield, never ported.** Learn from PUC Lua's observable behavior (the reference `lua5.5` binary, the official suite, the manual), never from its source code. Don't read, translate or mirror PUC Lua's C sources unless a maintainer explicitly asks for it for a specific purpose. Design for multiple front ends (Lua and OrbitScript) throughout.
- **Native functions are written one of two ways**: `#[native]` Rust functions on the stack interface (`Stack`), or OrbitScript. The raw interface (`NativeCtx`, `NativeReturn`) is private to `orbit-runtime`, and its raw natives live only in `vm/natives/`: the VM's control primitives (`pcall`, `xpcall`, `error`, `pairs`, `ipairs`, the coroutine switches), the `debug` functions that read another coroutine's frames, `load`, `os.exit`'s closing, `tostring`, `collectgarbage`, and `next` and `setmetatable` (measured faster raw). Adding one needs a measurement or a control-flow reason in the PR. The `orbit` crate's `Call` closures are for embedders; `orbit-std` and `orbit-ffi` bar them in their `clippy.toml` (docs/design/vm.md, "Native functions").
- **Lua 5.5 compatibility is judged by behavior.** When unsure, compare against the reference `lua5.5` interpreter and the official test suite, not memory of older Lua versions.

## Layout
| Crate | Purpose |
|---|---|
| `orbit-lua-syntax` | Lua 5.5 lexer, parser, AST |
| `orbit-lua-unparse` | Prints a Lua AST back as fully parenthesised source, for `orbitc --ast` and the parser's tests; kept out of liborbit |
| `orbit-lua-text` | How Lua writes numbers and code points as text: numeral conversion and extended UTF-8, shared by the Lua lexer and the runtime (no dependencies) |
| `orbit-orb-syntax` | OrbitScript lexer, parser, AST, lowering to HIR (always built in, no feature) |
| `orbit-virtmem` | Low-level OS virtual address reservation and page commit buffer (`VmBuffer`) |
| `orbit-gc` | Garbage collector: typed arenas, handles, incremental mark-sweep (ADR-2). Independent of the other crates |
| `orbit-runtime` | Values, strings, tables (`object`), the interpreter (`vm`), the stack API natives are written on (`stack`, re-exported as `orbit::stack`) and the built-in libraries (`stdlib`), built on `orbit-gc`. No I/O |
| `orbit-hir`, `orbit-compiler` | HIR, bytecode compiler |
| `orbit-lua-version` | The Lua version the build implements (`LuaVersion`, `LUA`; feature `lua-5-4`, ADR-14), and the preprocessor for OrbitScript sources' version blocks |
| `orbit-bytecode` | Instruction set and unlinked prototypes shared by compiler, core and VM (no dependencies) |
| `orbit-locale` | The C library's locales for `os.setlocale`, one object per isolate (`orbit` feature `locale`, ADR-13) |
| `orbit-std` | The standard library written on the public `orbit` API: the I/O-facing parts (`io`, `os`, `print`, `loadfile`, `dofile`, the Lua searcher) and the libraries moved up from the runtime (`utf8`, `math`, `package`, `string`, `table`) |
| `orbit-capi` | Lua C API shim for loading C modules, installed above `orbit-std` (`orbit-cli` feature `c-modules`) |
| `orbit-lib` | `liborbit`, the runtime as one shared library (a Rust `dylib` the programs link with their `shared` feature) that also serves as liblua 5.5 (ADR-10) |
| `orbit-ffi` | The `ffi` library: calling C functions in shared libraries (`orbit-std` feature `ffi`) |
| `orbit-dap` | The Debug Adapter Protocol server behind `orbit --debug-server` (ADR-12), on the public `orbit::debugger` API |
| `orbit` | Rust embedding API |
| `orbit-macros` | The `#[native]` attribute: Rust functions as stack-API natives |
| `orbit-cli` | `orbit` interpreter and `orbitc` compiler binaries |
| `orbit-check` | OrbitScript's optional type checker: library (used by the language server) and the `orbit-check` command. Reads the AST, never the runtime |
| `orbit-fmt` | OrbitScript's formatter: library (used by the language server) and the `orbit-fmt` command. Reads the AST, never the runtime |
| `orbit-lsp` | The language server (ADR-12): a small host on the `orbit` API whose protocol layer is OrbitScript |
| `orbit-testkit` | Conformance, differential and benchmark harness (dev tool, never shipped) |

Design records live in `docs/adr/`. A **Proposed** ADR can be edited freely by the work that proposed it. An **Accepted** ADR changes only with a maintainer's approval, because other work builds on it.

## Testing against Lua
`tests/README.md` explains the harness. The official 5.5 suite is vendored in `tests/lua-5.5/suite`: never edit it, and record every skip in `tests/lua-5.5/SKIPS.md`. A build with the `lua-5-4` feature implements Lua 5.4 instead, for the whole process (ADR-14): ask `orbit_lua_version::LUA` (`orbit::LUA`) which, never compare version numbers; its suite is `tests/lua-5.4`, run with `cargo testkit conformance --lua 5.4`. When a change makes more suite files or `tests/diff` programs pass, update the matching `expected-orbit.txt` in the same PR (`--update-expected`).

## Before pushing
```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo +1.75.0 check --workspace --all-targets   # rustup toolchain install 1.75.0
```

A change that adds, removes or changes the default of a Cargo feature updates `docs/features.md` in the same PR; `tools/check-features.sh` checks it, and CI lints every crate with each feature on its own (`cargo hack clippy --workspace --each-feature --no-dev-deps -- -D warnings`).

A change to write barriers or to `orbit-gc`'s collector also runs `tests/gc-barriers/check-deletions.sh` and pastes its output into the pull request's description (`tests/README.md`, "Write-barrier tests").

A change to behaviour that differs between Lua 5.4 and 5.5 also needs the 5.4 build checked:

```sh
cargo clippy --workspace --all-targets --features orbit/lua-5-4 --target-dir target/lua54 -- -D warnings
cargo test --workspace --features orbit/lua-5-4 --target-dir target/lua54
```
