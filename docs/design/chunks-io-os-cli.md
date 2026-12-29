# Chunks, modules, IO, OS and the CLI

Status: Implemented. Crates: `orbit-runtime` (`load`, `string.dump`), `orbit-bytecode` (binary chunks and the verifier), `orbit-std` (`io`, `os`, files, `require` and `package`), `orbit-capi` (C modules), `orbit-cli`.

This covers the parts of Lua 5.5 that move code and data across the VM's edge: loading chunks (`load`, `loadfile`, `dofile`), modules (`require` and `package`), binary chunks (`string.dump` and loading its output), the `io` and `os` libraries, and the `orbit` command line. Everything here is observable behaviour taken from the manual, the reference `lua5.5` binary and the official suite (`literals.lua`, `constructs.lua`, `attrib.lua`, `files.lua`, `verybig.lua`, `main.lua`, `calls.lua`).

## Where the code lives

Everything that touches files, the environment or the process lives in `orbit-std`, built on the public `orbit` API (ADR-11); the runtime itself does no I/O.

| Piece | Crate | Notes |
|---|---|---|
| `load`, `chunk_id` | `orbit-runtime` (`stdlib/load.rs`) | Compiles through a hook, so the runtime stays free of the front ends |
| `loadfile`, `dofile`, `print`, `debug.debug` | `orbit-std` (`base.rs`) | |
| The compiler hooks | `orbit-runtime` (`Host::set_compilers`, in `vm/host.rs`) | Installed by the embedder; `orbit::Isolate` installs both front ends |
| Linking with an environment | `orbit-runtime` (`vm/link.rs`) | `Vm::load_with_env` |
| `require`, `package` | `orbit-std` (`package.rs`): `require`, `loaded`, `preload`, paths, `searchpath`, the preload and Lua searchers; `orbit-capi` (`searchers.rs`): the C searchers and `loadlib` (ADR-8) | |
| Binary chunk format and verifier | `orbit-bytecode` (`format.rs`, `verify.rs`) | Plain data in, plain data out: no VM needed, so both are unit-testable and fuzzable |
| `string.dump` | `orbit-runtime` (`stdlib/dump.rs`) | Rebuilds an `UnlinkedChunk` from a linked prototype, then encodes it |
| `io` | `orbit-std` (`io.rs`, feature `io`) | `FILE*` is an `orbit::Class` |
| `os` | `orbit-std` (`os.rs`, `time.rs`, `ctime.rs`, feature `os`) | CPU time: ADR-7 |
| CLI | `orbit-cli` | Hand-written option parsing, no dependency |

```mermaid
flowchart LR
    src["source text"] --> hook["the host's compiler<br/>(Host::set_compilers)"]
    hook --> unl["UnlinkedChunk"]
    bin["binary chunk"] --> dec["decode"] --> ver["verify"] --> unl
    unl --> link["link with env"] --> clo["closure"]
    clo -- "string.dump" --> unlink["unlink"] --> enc["encode"] --> bin
```

## Loading chunks

`load(chunk [, chunkname [, mode [, env]]])` follows the manual. Details checked against `lua5.5`:

- A string chunk's default name is the string itself; a reader function's is `=(load)`. Messages show the name through `chunk_id` (Lua's `short_src`): `=name` shows `name` cut to 59 bytes, `@file` shows the file name or `...` plus its last 56 bytes, and anything else shows `[string "first line"]`, cut to 45 bytes plus `...` when it is longer or has more lines.
- `mode` is any string; text is allowed when it contains `t`, binary when it contains `b`. Otherwise `attempt to load a text chunk (mode is 'x')`.
- A given `env`, even an explicit nil, becomes the main function's first capture. Without one, the global table does.
- A reader is called until it returns nil or an empty string. Numbers count as strings. Anything else, or an error in the reader, makes `load` return nil and a message.
- Text and binary are told apart by the first byte: binary chunks start with `\27`, which text can't.

`load` calls its reader nested ([`NativeCtx::call_want`](vm.md#natives), ADR-3), as lua5.5 does: nothing may yield across the call. The pieces are joined in a Rust buffer as they arrive, since they are bytes the collector need not see.

`loadfile` and `dofile` read the file, drop a UTF-8 byte-order mark and a first line starting with `#` (keeping its line break, so line numbers stay right), and name the chunk `@path`. With no file name they read standard input as `=stdin`. The CLI reads scripts the same way, so byte-order marks and `#!` lines behave as in `lua`.

### The compiler hooks

The runtime must not depend on the front ends: a host that only runs precompiled chunks can leave the compiler out. So the VM holds optional function pointers:

```rust
pub type CompileFn = fn(src: &[u8], chunk_name: &str) -> Result<UnlinkedChunk, String>;
// Host::set_compilers(lua: CompileFn, orbitscript: CompileFn)
```

An `orbit::Isolate` installs both: the Lua front end, and the OrbitScript front end, which has no Cargo feature because it is the runtime's own language. A source chunk named `@path.orb` (from `loadfile`, `dofile`, `require` or the CLI's script) uses OrbitScript; everything else, including `load` of a string, `-e`, standard input and interactive mode, is Lua. The default `package.path` has `.orb` entries after the `.lua` ones (`/usr/local/share/orbit/?.orb;/usr/local/share/orbit/?/init.orb;./?.orb;./?/init.orb`; on Windows `!\..\share\orbit\?.orb;!\..\share\orbit\?\init.orb;.\?.orb;.\?\init.orb`, where `!` is the program's directory as in the reference build's defaults), and the Lua searcher loads whichever file it finds, the loader picking the compiler by the name. There is no separate OrbitScript path or searcher, so `#package.searchers` is 4 as in `lua`. A script that sets `package.path` (or `LUA_PATH`) itself decides whether `.orb` files are searched; a missing module's message lists the `.orb` files tried along with the others.

### Environments and captures

`Vm::load_with_env` gives the main function's first capture a fresh cell holding `env`, and every other capture a fresh cell holding nil. That is Lua's rule for `load` ("the first upvalue is set to env, other upvalues are initialized with nil"), and it is what a dumped nested function needs. A compiled main function captures only `_ENV`, so nothing changes for source chunks. The debug library lists upvalues in Lua's first-use order ([debug.md](debug.md#upvalues)), so `debug.getupvalue` on a reloaded dump names them as the reference does.

## Modules: `require` and `package`

Standard behaviour throughout, built on the registry table, so `package.loaded` and `package.preload` survive reassignment of the `package` fields, as in Lua.

- `package.path` comes from `LUA_PATH_5_5`, then `LUA_PATH`, then the default; `;;` expands to the default. `package.cpath` is the same with `LUA_CPATH*`. The defaults are the reference build's (plus the `.orb` entries), so scripts and the suite see the same strings. On Windows they start in the program's directory, and every `!` in either path, the variables' included, becomes that directory, as in the reference build. UEFI has defaults of its own ([guide](../uefi.md#the-standard-library)). `-E` ignores the variables.
- `package.config` is `/\n;\n?\n!\n-\n`.
- `package.searchers`: preload, Lua files, C files, C root. With `orbit-capi` installed (the CLI's `c-modules` feature, on by default), the C searchers load C modules through the Lua C API shim (ADR-8). Without it they still search `cpath` like `lua`, so a missing module's error lists the same `no file '...'` lines, and `package.loadlib` returns `nil, msg, "absent"`, the manual's result for a build without dynamic libraries.
- `package.searchpath` as in the manual, including the `no file '...'` lines.
- `require` passes the loader the module name and the file name, stores its result (or `true`) in `package.loaded`, and returns both values.

## Binary chunks

Our own format, and a verifier that runs on load at a level the build and the environment choose. The suite round-trips files through `string.dump` and `load`, so the format carries everything, debug information included unless stripped.

### Format

```
"\27Orbit"            signature (the first byte is how load detects binary)
u8  format version    bumped whenever the encoding or the instruction set changes
u8  flags             bit 0: stripped
... the UnlinkedChunk: chunk name, then each prototype in order
u32 checksum          FNV-1a of every byte before it, little-endian
```

Integers are LEB128 varints (zig-zag for signed), floats their IEEE bits, strings a length and bytes. A string constant equal to one already written in the chunk is a back-reference to it, so a long string that several functions share is stored once (`calls.lua` checks this). Each `Op` is a tag byte and its operands. Encoding is little-endian and size-independent, so a chunk dumped on x86_64 loads on aarch64.

The checksum makes any single damaged byte fail to load (`bad binary format (malformed chunk: checksum mismatch)`), as lua5.5's header checks do for its header; `calls.lua` damages each header byte in turn.

`string.dump(f, strip)` rebuilds an `UnlinkedChunk` from the closure's linked `Proto` tree (code, constants with strings turned back into bytes, children, captures, debug info) and encodes it; `strip` drops lines, locals, capture names and operand origins. The dumped function becomes the main function, keeping its capture count. Natives can't be dumped: `unable to dump given function`.

A chunk from a different format version fails with `bad binary format (version mismatch)`, a truncated one with `truncated chunk`, and PUC Lua's own binary chunks with `not a binary chunk`. Those are the reference's phrases (the suite matches `truncated`); the reasons inside them are our own.

### The verifier

A binary chunk is untrusted input. The interpreter is safe Rust, so bad bytecode can't corrupt memory, but it can panic (an out-of-range constant, a jump past the end, a `ForLoop` whose state was never set up), which `panic = "abort"` turns into a crash, or quietly break invariants the VM relies on, such as the top being set before a `MULTI` operand reads it. The verifier rejects every chunk that could do either, with `bad binary format (...)`, before anything is linked.

It runs on plain `UnlinkedChunk` data, so it also checks the compiler: debug builds verify every compiled chunk, and tests run it over everything the compiler produces from the suite and the corpora, which keeps the two in agreement.

It checks two layers:

1. **Structure.** Every operand in range: registers below `nregs`, constants below the pool size and of the right kind (string keys for `GetField`, `SetField`, `GetGlobal`, `SetGlobal` and `SelfCall`), cache, cell, capture and child indexes in range, jump targets inside the code. Every prototype reachable exactly once from the main function, children after parents. `TailCall` followed by `Return { count: MULTI }`. The last instruction can't fall through. Debug tables sorted and in range.
2. **Data flow.** A forward pass over the control-flow graph tracking, per register, what the VM assumes: numeric-`for` state set by `ForPrep` and not overwritten before `ForLoop`, generic-`for` state set before `GenericCall`/`GenericLoop`, a table in `SetList`'s target, the top defined by an open call or `Vararg` before any `MULTI` operand reads it, and every register an instruction reads written on every path to it (parameters count as written on entry; after a call only its results do). A register nothing has written holds what an earlier frame left on the VM stack, so reading it would hand the chunk values it was never given. It also tracks the set of registers marked to be closed: every path into an instruction must carry the same set, a `Tbc` must be above every open one (`Close` closes newest first, down to its register), nothing may write a marked register, and no `Return`, `Return0`, `Return1` or `TailCall` may run with one still open, or a chunk could leave a stale entry on the VM's to-be-closed list after its frame is gone.

**Why both layers.** The alternative was the structural layer alone, with the VM's few assumptions reachable from bad bytecode turned into runtime errors. A mutation fuzzer (`crates/orbit/examples/fuzz_chunks.rs`) that damages compiled chunks (instruction bytes; swapped, duplicated and deleted instructions; register, cell and cache counts; captures; constants) and runs each mutant in a debug-build child process decided it, cloud x86_64:

| 20,000 mutants (4 seeds) | Rejected | Ran | VM panics | Panic sites |
|---|---|---|---|---|
| No verifier | 0 | 15,096 | 4,807 | 26 |
| Layer 1 (structure) | 11,974 | 7,883 | 98 | 6 |
| Layers 1 + 2 (full) | 12,572 | 7,383 | **0** | 0 |

The six sites structure alone leaves are all things only data flow can see: the top underflowing in `Call`, `Return` and `SetList` with a `MULTI` operand, `ForLoop` on state `ForPrep` didn't set up, and `SetList` on a register that isn't a table. Handling them in the VM would have put checks on the `MULTI` call and return paths, and the next VM invariant would need another such change. The full verifier keeps the VM's assumptions written down in one place. It costs 4.3 KB of code and about 1.7 ms per 86 KB of bytecode, on binary loads only; decoding takes 0.6 ms and compiling the same sources 19.9 ms, so a verified binary load is still about 8 times faster than compiling. Mutants may hang, which bad bytecode is allowed to do (an infinite loop is a legal program).

**Levels.**

- **Always built.** Both layers are in every build, with no Cargo feature to leave them out: a build without the verifier would let a binary chunk reach any native function. Layer 2 lives in `orbit_bytecode::verify::flow`. Release sizes of the `orbit` CLI when the verifier was added (cloud x86_64): no verifier 1,036,504 bytes, layer 1 1,041,928, both layers 1,047,160.
- **Per isolate.** A host sets it with `Isolate::set_binary_checks`; every isolate starts with both layers, and the libraries read no environment variable for it, so a variable set in a host's environment can't weaken an embedded isolate. The `orbit` CLI lowers it when `ORBIT_VERIFY=structure` or `none` (`full` or anything else keeps the most; ignored with `-E`). The level lives in the runtime, not the registry, so scripts can't change it.
- **Always.** Decoding rejects `NativeEntry`, the body of the native stubs the VM makes, at every level including none: in a chunk it would call any native by number, whatever environment the script was given.

Below both layers, a malformed chunk can make the VM panic (and abort the process), but never corrupt memory. It isn't sandboxed, though: it may reach values the script was never given, so lowering the level is only for chunks you trust. Every new instruction needs an encode, a decode and a verify arm; the matches are exhaustive, so adding an `Op` without them doesn't compile.

## `io`

File handles are C streams (ADR-15): each is a userdata whose memory is a `luaL_Stream` (`FILE *f`, `closef`) with the `FILE*` metatable (`__index` methods, `__gc`, `__close`, `__name`, `__tostring` printing `file (0x...)` or `file (closed)`), so C modules take them with `luaL_checkudata(L, i, "FILE*")` and share their buffer and position.

- Every read, write, seek and `setvbuf` is C stdio on the handle's `FILE*` (`orbit-std/src/stdio.rs`), taking the stream's lock once per format or `write` call. What Rust keeps beside it (whether it is a file, a pipe with its child or a standard stream, a spare read buffer) rides in the userdata as a host value scripts and C can't see. Rust opens the files (`OpenOptions`, `std::process` for `io.popen`) and hands the descriptor to `fdopen`.
- `io.stdin`, `io.stdout` and `io.stderr` are C's `stdin`, `stdout` and `stderr`. `loadfile()` and `dofile()` without a name, `debug.debug`, `orbit -` and interactive mode read C's `stdin` too (`orbit_std::stdin`), so they and `io.read` share one input buffer. `orbit_std::install` makes C's `stdout` the isolate's standard output unless the host set its own writer, so `print`, `io.write` and C's `printf` share one buffer; with a host's writer, `print` and `io.stdout` write there.
- With `orbit-capi` installed, an open handle's `closef` closes it as `file:close` does, and a `luaL_Stream` that C code made with the `FILE*` metatable is a file `io` reads and writes, closed by calling its `closef`.
- `io.open` modes are checked as the manual says (`r`, `w`, `a`, optional `+`, optional `b`); errors return `nil, "name: reason", errno`, where the reason is the C library's text (`No such file or directory`) and the number is the OS error code.
- `read` and `lines` formats: `n`, `l`, `L`, `a`, and counts. Reading a number follows the manual's numeral grammar, consuming at most 200 characters, as `files.lua` checks.
- `setvbuf` (`no`, `full`, `line`), `seek` (`set`, `cur`, `end`), `flush`, `io.type`, `io.input`/`io.output` defaults, `io.lines` closing its file at the end, `io.tmpfile` (removed when closed or collected).
- `io.popen(cmd, mode)` runs `/bin/sh -c cmd` through `std::process` (`cmd /C` on Windows); `close` returns `true|nil, "exit"|"signal", code` like `os.execute`.
- **Text streams.** A stream opened without `b`, both ends of `io.popen`, and standard input, output and error are text streams, as the C library's are. On Windows a text stream writes `\n` as `\r\n`, reads `\r\n` as `\n` (a lone `\r` stays) and ends input at a Ctrl-Z, which stays the end until a seek; `a+` drops a Ctrl-Z that ends the file before appending, and positions (`seek`) are the file's bytes. Elsewhere text and binary streams are the same. `io.tmpfile` is binary. An isolate chooses with `Config::line_endings`: `Native` (the default) as described, `Binary` for a host whose standard streams carry a byte protocol (`orbit-lsp`). On Windows the translation is the C runtime's (`_O_TEXT`), so C code reading the same `FILE*` sees the same bytes, and its quirks come with it, such as `seek("cur")` after a read stopped at a Ctrl-Z. A `Binary` isolate on Windows keeps a Rust writer for standard output and gets binary copies of the standard streams, as C's own are text streams process-wide. A writer given to `Isolate::set_stdout` gets the bytes as written, so liblua's C `stdout`, already a C text stream, isn't translated twice. A C module on Windows must use the C runtime `orbit` uses (built with `/MD`). Script source (`loadfile`, `dofile`, the Lua searcher, the main script, `orbit -`, `orbitc`'s inputs) is read as a text stream too, so on Windows it ends at a Ctrl-Z; a binary chunk is read as it is. The programs' own messages on standard error are text.

## `os`

`os.getenv`, `remove`, `rename`, `tmpname`, `execute`, `exit` and `difftime` map directly onto `std`. `os.tmpname` creates the file (as the reference does, so the name can't be raced) under the temporary directory. `os.execute()` with no command returns true; with one, `true|nil, "exit"|"signal", code`. `os.exit(code, close)` flushes output and exits with `true` as success and `false` as failure; with `close`, it closes the state first: the main thread's variables still to close (newest first; the first handler gets no error, later ones the latest handler error, and the last error is dropped), then the finalizers. `os.setlocale` goes to the isolate's locale provider (ADR-13): with the `locale` feature it selects the C library's locales by lua5.5's names, without it only `C` (and `POSIX`) exist. An optional third argument, `"process"` or `"thread"`, also changes the process's locale or leaves the isolate's on the thread after the run.

`os.time`, `os.date` and `os.clock` are where stable `std` falls short (ADR-7):

- **Local time.** `os.date`, `os.date("*t")` and `os.time{...}` go through the C library, as the reference's do: `localtime_r`, `gmtime_r`, `mktime` and `strftime_l` (on Windows the C runtime's `_localtime64_s`, `_gmtime64_s`, `_mktime64` and `_strftime_l`), in `orbit-std/src/ctime.rs`, an ADR-6 exception. The system's own zone rules and normalization apply on every platform, so results match lua5.5 by construction (`tests/diff/time_zones.lua` compares them in 36 zones). `os.date` checks its format in safe Rust first, every conversion C99 and POSIX `strftime` define, with `invalid conversion specifier` for the rest, as `files.lua` checks; then it formats one conversion at a time, so a script's format string never reaches C. The conversions that depend on the time category's locale go to the isolate's locale (ADR-13); the rest are formatted in the "C" locale, whatever the process's locale is. Like lua5.5, `os.time` fails when the result is exactly -1, which is how `mktime` reports failure.
- **CPU time.** `os.clock` is wall time since the VM started, because stable `std` has no process CPU-time API and the dependencies that provide one weren't worth their cost. The suite only checks that `os.clock` returns a number that doesn't go backwards. The gap is in `tests/lua-5.5/DEVIATIONS.md`.

## The command line

`orbit` follows `lua`'s documented options so `main.lua` passes against it: `-e stat`, `-l mod` and `-l g=mod`, `-i`, `-v`, `-E`, `-W`, `--`, `-` for standard input, and the script with its arguments. `LUA_INIT_5_5` or `LUA_INIT` run first (`@file` runs a file), unless `-E`. The `arg` table puts the script at 0, the interpreter and options at negative indexes, and the arguments from 1. With no script, `orbit` runs interactively when standard input is a terminal and reads standard input as a script otherwise, as `lua` does. OrbitScript's own options: `--no-ffi` ([ffi.md](ffi.md)), `--lock-cpath` (ADR-8), and the debugger's `--debug-listen`, `--no-debug-signal`, `--debug-server` and `--debug-attach` ([debug.md](debug.md)).

`ORBIT_HASH_SEED=N` (a decimal `u64`, ignored with `-E`) gives the isolate a fixed hash seed for strings and table keys (`Config::fixed_hash_seed`) instead of a random one. It is for measurements: with a random seed, a program whose tables have string keys meets different collisions each run and runs a different number of instructions, by several percent on some benchmarks. The benchmark tools set it (`bench/README.md`). The seed is per isolate and the libraries never read the variable, so it can't fix the seed of an embedded isolate; only a script that sees untrusted input is at risk from a known seed, whose keys could then be chosen to collide.

Interactive mode prints `_PROMPT` and `_PROMPT2` (defaults `> ` and `>> `), tries a line as `return line` first so expressions print their values, and keeps reading while the error says the chunk ended early (`<eof>`). On a terminal, lines are edited with the CLI's own line editor (`crates/orbit-cli/src/repl/editor.rs`): Emacs keys, history, Ctrl-R search and Tab completion of Lua names. It puts the terminal in character-at-a-time mode through `rustix`'s safe `termios` interface (`crates/orbit-cli/src/repl/tty.rs`), so it needs no `unsafe` of its own; without a terminal it reads plain lines. Interactive mode, editor included, is the `orbit-cli` feature `repl` (default), so a distribution can leave it out: about 57 KiB on x86_64 Linux, 49.5 KiB of it the editor. Exit status is 0 on success and 1 after an uncaught error, with `lua`'s message format (`orbit: msg` plus a traceback on standard error).

The compiler stages (`--ast`, `--hir` and the `-l` listing) live in a separate `orbitc` binary, after `luac`, which also writes binary chunks (`-o`, `-s`, `-p`); keeping them out of `orbit` keeps the printers and the disassembler out of the interpreter. Argument parsing is hand-written, since `lua`'s rules (options glued to their values, `-` as a script name, stopping at the first non-option) are short and specific, and a parser crate would be the CLI's only dependency for it.

## Deliberate differences

Each is in `tests/lua-5.5/DEVIATIONS.md`:

- Binary chunks are our own format: PUC's don't load in `orbit` and ours don't load in `lua`.
- `lua5.5` appends a traceback to the message `load` returns when a reader function raises an error. We return the message alone, since the traceback describes the reader's stack rather than the chunk.
- `os.clock` is wall time, and local time on Windows is UTC.
