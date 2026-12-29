# OrbitScript front end

Status: Implemented. Crate: `orbit-orb-syntax`. The language it implements: [OrbitScript syntax](orbitscript-syntax/proposal.md).

The OrbitScript front end turns `.orb` source into the same [HIR](hir.md) as the [Lua front end](lua-front-end.md), so everything after it (compiler, VM, stdlib) is shared and a function written in one language is an ordinary function to the other. Like the Lua front end it never touches the VM or the GC heap, and depends only on `orbit-hir`.

```mermaid
flowchart LR
    src[".orb bytes"] --> lexer["Lexer<br/>(templates, labels)"]
    lexer --> parser["Parser"]
    parser --> ast["AST<br/>(syntax only)"]
    ast --> lower["Lowering<br/>(resolve, desugar, hoist)"]
    lower --> hir["orbit-hir<br/>(shared)"]
```

## Lexer

Hand-written and pull-based, like the Lua lexer. Rust's spelling throughout: `//` and nesting `/* */` comments (`///` and `//!` are doc comments, kept only for tools), `"..."` with Rust's escapes (`\xHH` takes any byte, since strings are byte strings), `r"..."`/`r#"..."#`, `1_000`, `0b`, `0o`, `0x`. A byte literal `b'a'` lexes straight to an integer token, so the parser, patterns and `orbit-check` treat it as any other integer literal. Line numbers come from `SourceInfo::new` over the whole source, so they're exact everywhere, including inside templates.

Where the language design is silent, the lexer chooses:

- **Integer literals.** A decimal literal that doesn't fit in `i64` is an error ("write `9223372036854775808.0` for a float") instead of Lua's silent conversion to a float. Hexadecimal, octal and binary literals keep Lua's rule and give the 64-bit pattern written (`0xffff_ffff_ffff_ffff == -1`), which bit masks need.
- **No leading-dot floats** (`.5`), as in Rust; `1..10` lexes as a range.
- **Raw names.** `r#name` is an identifier token even when `name` is a keyword (`r#match`); `r#_`, `r#self` and `r#Self` are errors. Inside a template hole, `r#` followed by a letter is a raw name, not a raw string.
- **`#!` first line** is skipped, as the standalone Lua interpreter does for scripts.
- **Templates** (`f"..."`) are split by the lexer into literal text and holes. A hole's expression is kept as a source range, and the parser parses it in place (so spans and lines are right). Brackets nest inside a hole and strings and byte literals inside it are skipped whole, so `{t[#{a: 1}.a]}`, `{m["}"]}` and `{b'}'}` work. A template in a hole is lexed again when the hole is parsed, so nesting templates `n` deep takes time in the square of `n`. The format spec starts at the first `:` at bracket depth 0 that isn't part of `::`.

## Parser

A recursive descent grammar with precedence climbing for expressions, run by a loop so that nesting has no limit but memory. A method that needs a nested expression or block starts it and takes what comes after as a closure, which waits on a heap-allocated stack instead of the native one:

```rust
self.expr(move |p, cond| {
    p.block(move |p, body| p.give_expr(start, ExprKind::While { label, cond, body }))
})
```

`src/parser/walk.rs` has the loop and the rules. Lowering (`src/lower/walk.rs`) and `orbit-compiler` (`src/walk.rs`) work the same way.

- **Patterns are the exception.** They are parsed and lowered recursively, up to 32 levels, because the code for a nested pattern grows with the square of its depth.
- **The checker recurses, with no limit either.** Its functions work out a type from the types of the parts, which is hard to read as a loop. So its recursive functions run through `deep` (`orbit-check/src/lib.rs`), which switches to a new stack from the heap, with the `stacker` crate, when little of the native one is left.
- **A tool can set a limit** (`ParseOptions::max_depth`), as `orbitc --hir` does. Going past it ends the parse, even with recovery.

Precedence, low to high, is Rust's table with OrbitScript's additions: `||`, `&&`, comparisons, `|`, `^`, `&`, `<<` `>>`, `+` `-` `~`, `*` `/` `\` `%`, prefix `-` `!` `~` `#`, `**` (right-associative), then postfix calls, fields, indexing and `?`.

Rust rules the parser follows where the language design doesn't say otherwise:

- **Keywords as member names.** After `.` and `::`, as field names (struct definitions, literals, patterns, `#{ key: value }`), variant names, and `fn`/`const` names in `impl`, a keyword is read as a name, so `string::match(s, p)` and `s.match(p)` work. Where the name would also bind or read a local (shorthand `P { match }`, the last segment of `use` without `as`), it needs `r#`. `pub` in a field list is the visibility modifier unless a `:`, `,` or `}` follows it. The contextual keyword `scope` is never a keyword when written `r#scope`.
- **Struct literals are not parsed in `if`, `while`, `match` and `for` headers**, so `if x == y { ... }` reads the block as the body. Parenthesise a literal there.
- **A block-like expression** (`if`, `match`, `loop`, `while`, `for`, `{ }`) at the start of a statement ends the statement, so it needs no `;`; it is the block's value only when it's the last thing in the block.
- **Comparisons don't chain**: `a < b < c` is an error.
- `return`, `break` and `continue` are expressions, so `_ => return 0,` works in a `match` arm.
- **A `match` arm body may be an assignment** (`"end" => stack[#stack] = nil,`, or `+=` and the other compound forms), as in Rust, where assignment is a unit expression. It runs the assignment and the arm's value is nil, the same as `"end" => { stack[#stack] = nil; }`. Assignment is still a statement everywhere else.
- **A bare name as a positional `#{ }` entry is an error.** Struct literals read `P { x, y }` as `x: x, y: y`, so `#{ word, count }` looks like the same shorthand but would build `[1] = word, [2] = count`. The message offers both spellings: `word: word` for a field, `(word)` (any other expression stays positional) or `[...]` for an array entry.
- `scope` is a keyword at the start of a statement only when followed by a name, a keyword, a literal or `{`; `let scope` only when followed by a name. Everywhere else `scope` is an ordinary name.
- Generic parameters (`fn first<T>`) and every type annotation are parsed; the compiler ignores them, and `orbit-check` reads their trees (`type_trees`, below).
- Not in the language, each with a specific message: tuple structs and tuple variants, traits (`impl X for Y`) and generic bounds, `()` as a value, `if let`/`while let`.

### Options for tools

`ParseOptions` has five flags that `load` and the CLI leave off; `orbit-check` and the language server set them. None changes what a program does.

- **`type_trees`**: every `ast::Type` carries a `TypeKind` tree (paths with generic arguments, `nil`, `Self`, `T?`, unions, arrays, maps, records, tuples, `fn` types; `Error` is reserved). Off, the type grammar is still parsed and checked, but only spans are kept and nothing is allocated for it.
- **`stub`**: `.orbi` stubs. `fn` items and `impl` functions may end in `;`, and `const NAME: T;` needs no value. Lowering a stub is an error ("a stub declaration has no body to run").
- **`doc_comments`**: the lexer records `///` (`CommentKind::Doc`) and `//!` (`InnerDoc`) comments in `Ast::comments`, and each item, `impl` members included, gets the `///` lines just before it in `Item::docs`. `////` is an ordinary comment, as in Rust.
- **`keep_trivia`**: `Ast::comments` holds every comment (`Line`, `Block`, `Doc`, `InnerDoc`), in source order, for a formatter or an editor. The tree itself doesn't change.
- **`recover`**: parsing goes on after a syntax error (see below). `parse_recovering` returns the AST and every error; `parse_with` ignores the switch and returns only the first.

Every `Diagnostic` has a `kind`: `UnexpectedEof` when the input stops in the middle of something (an unclosed `{`, string, comment or template hole, or a construct cut short), so a REPL can read another line; `Other` for the rest.

A `Diagnostic` is `orbit_hir::Diagnostic`, the type the Lua front end and the checker use too, and carries a severity and a stable code. The lexer and the parser report everything as `T0001`. Lowering has one code for each rule of the language it enforces (`code.rs`, listed in `docs/design/orbit-check/api.md`). The compiler prints only the message; the checker and the language server show the code as well.

### Error recovery

`parse_recovering` first parses normally, so a module without errors gets exactly the tree `parse_with` gives (the layout rules below never see valid code). Only a module with errors is parsed again with recovery, where an error is recorded and the parse picks up where the next thing most likely starts, so an editor gets an AST for everything around the broken line:

- **A missing expression** before `;`, `,`, `)`, `]`, `}` or the end (`let x = ;`, `f(a, )`) becomes `ExprKind::Error` and the construct around it is kept.
- **A missing `;`** is reported and parsing goes on as if it were there; the rest of the line, if any, is skipped.
- **A broken statement** becomes `StmtKind::Error`, a broken `impl` member `ItemKind::Error`, and a broken match arm is dropped. The parser skips to a synchronisation point: a `;` (a `,` for an arm), a `}` closing a block the statement opened at the end of a line, the enclosing block's `}`, a statement keyword starting a line, or a line indented no deeper than the statement. Brackets opened before the error are counted (by re-lexing the statement) so their closers aren't mistaken for the block's.
- **A missing `}`** is assumed where an item keyword (`fn`, `pub`, `struct`, `enum`, `impl`, `use`, `const`, `global`, `extern`) starts a line at column 0 inside a block, `impl`, struct or enum, or where `;`, `let` or an item keyword appears where a match arm should start.
- **A lexer error** is recorded and the bad token skipped; a bad string or number becomes an empty string or `0` (a bad byte literal also becomes `0`), so `let s = "\q";` still binds `s`. A parse error right after a lexer error isn't reported (it is most likely the same mistake).
- **A broken template hole** becomes an `Error` expression inside the template.

Lowering rejects `Error` nodes ("this code has a syntax error, so it can't run"). Deleting the first or last token of any line of any OrbitScript file in the repository never loses an item before or after the break (`tests/recover.rs`).

Generic parameter lists (`fn f<T>`, `struct S<T>`, `enum E<T>`, `impl<T> S<T>`, `type A<T>`) and the `self: T` and `...rest: T` annotations are always kept. `type` aliases lower to nothing.

## Lowering

`lower` (in `src/lower/`) walks the AST once and builds one `hir::Function` per function body; `to_hir` adds the HIR's shared analysis, as the Lua front end does. The walk only reads the tree. `lower` takes the `Ast` by value so that the chunk can take over its string pool and line table without a copy, which is what the compiler wants. Apart from `Cast` (runtime `as`), lowering uses only HIR nodes Lua needs too: everything below is plain `Let`, `If`, `Goto`, calls and table constructors.

```mermaid
flowchart LR
    ast["AST"] --> names["Names<br/>(scopes, items, prelude)"]
    names --> exprs["Expressions<br/>(hoisting, spills)"]
    exprs --> hir["HIR chunk"]
    ast --> items["Items<br/>(structs, enums, impl, use, pub)"]
    items --> hir
    ast --> control["Control flow<br/>(match, loops, ?)"]
    control --> hir
    hir --> analyze["orbit_hir::analyze"]
```

### Errors: stop or go on

The compiler wants the first error and nothing else; a checker or an editor wants every error in the module. Both run the same walk. What it does at an error is a type parameter of the lowerer (`lower/mode.rs`), not a flag it tests:

| Entry | Mode | At an error |
|---|---|---|
| `lower(ast)` | `Compile` | returns it: the result is the HIR or the first error |
| `lower_collecting(&ast)` | `Check` | keeps it and recovers: the result is every error, and the HIR is dropped |

Each rule reports with `self.report(span, code, message)?`, and the lines after it are the recovery: carry on with a stand-in that keeps one mistake from becoming several. An expression that can't be lowered is `nil`; a name nothing declares is taken for a declared global (so it isn't also "immutable" or "not a type"); a pattern in the wrong place still declares its names; an `Error` node from the parser, already reported, is passed over without a word. The first error collected is always the one `lower` returns.

`report` returns `Result<Continue, Diagnostic>`. When collecting, `Continue` is `()`. In the compiler's mode it is a type with no values, so `report` can only return the error, `?` always leaves, and the recovery after it is unreachable code the compiler's lowering is built without. Recovery costs the compiler nothing at run time: this is measured (instruction counts for compiling the repository's programs) whenever the walk changes. A handful of recovery helpers that are entered without a report of their own (an `impl` block whose target didn't resolve) are still present in the compiler, never called.

`lower_collecting` reads the tree and copies its string pool and line table, since the checker goes on using all three. Lowering reads some nodes twice (a pattern for its test and again for its bindings), so the collector drops a second error with the same code and span.

The compiler drops some code unread: the arms of a `match` after one that always matches, and the alternatives of a `|` pattern after one that does. A collecting walk reads them too, so it reports their errors, which the compiler never meets. That is the one way a module the compiler accepts can have errors here.

### Telling a tool about the names

Lowering is the one place that knows the scoping rules: where a scope opens, when a name comes into it, what a use refers to. A checker or an editor needs all of that, and gets it from the walk itself instead of following the rules a second time. The second type a mode names is an **observer** (`lower/observe.rs`, the public `Observer` trait), and lowering reports each step to it:

```mermaid
sequenceDiagram
    participant L as lowering
    participant O as observer
    L->>O: scope_opened(extent)
    L->>O: item_declared(item)
    O-->>L: handle for the item
    L->>O: local(name, how it is bound)
    O-->>L: handle for the local
    L->>O: reference(span, handle)
    L->>O: member(handle of `a`, `b`) for `a::b`
    O-->>L: handle for what `a::b` names
    L->>O: ty(annotation, lowering's scopes)
    L->>O: scope_closed()
```

- **Handles.** The observer answers each definition with a handle of its own type (`Observer::Sym`). Lowering keeps it beside the binding in its scopes and hands it back with every reference, so the observer never looks a name up, and can't disagree with the compiler about what a name refers to.
- **Syntax, not HIR.** A definition is reported with the syntax node that made it (the `Item`, the `Param`, a `let`'s annotation and value), because that is what a type checker reads. This is why lowering borrows the tree for the tree's whole lifetime (`'a` on `Lowerer`).
- **Questions go the other way through the same trait.** What a prelude name is, and what `module::item` or `Type::Variant` names, only the tool knows, so lowering asks (`prelude`, `member`) and passes the answer on as it does any handle.
- **Types.** Lowering reads no type annotation except the target of `as`, so it hands each one over whole (`ty`), with a view of its scopes (`TypeNames`) for the names in it. In a type, a generic parameter comes first, then in each block outwards whichever of its names and `type` aliases was bound last.
- **One reference per use.** Where lowering reads a name only to ask what it is (the kind of a path in a pattern, a `const`'s value before it is lowered) it resolves it without telling the observer (`resolve`); where the name is used it tells it (`resolve_observed`).
- **A stub** (`fn f(x: int) -> int;`) is a compile error, and a collecting walk then reads its signature all the same, so the observer sees the declarations of a stub file.

`lower_observed(&ast, observer)` is the entry: a collecting walk that gives the errors and the observer back. `lower_collecting` is the same walk with the observer that does nothing.

The compiler's observer is `Nothing`: its handle is `()`, its methods are empty and inlined away, and `Observer::ACTIVE` is `false`, a constant that removes the few places where lowering does work only for the observer. Like recovery, this is held to costing the compiler nothing by measuring it.

### Names

- A name resolves to the innermost binding, then to an item later in an enclosing block, then to the prelude: Lua 5.5's base functions and standard modules, plus `panic` (`error`). The list is made at build time from the checker's stub of the prelude, `orbit-check/stubs/prelude.orbi`, so it is written once. The prelude is read-only. Any other global needs `extern NAME;` (read and write) or `global NAME = value;` (a `Define`). There are no implicit globals; a typo is a compile error that suggests `extern`.
- **Items are visible in their whole block**, as in Rust, so module-level functions can call each other in any order. An item used before its definition, from inside a function, becomes a local declared at the top of its block and assigned at the definition; others lower as the language design says (`LocalFunction`, `Let`). A use before the definition in the same function (where the value can't exist yet) is a compile error.
- **Parameters are immutable** unless written `mut x`, like `let`. Pattern bindings are immutable unless `mut`.

### Expressions

- **Hoisting.** An expression that needs statements (`if`, `match`, `loop` or a block used as a value, `?`, and `&&`/`||` around those) puts its statements before the statement that contains it and its result in a hidden local. Operands to its left that a statement could change are saved in hidden locals first, so evaluation stays left to right. Constants, closures and locals that are never reassigned are not saved.
- **Values.** Only a spread (`...f()`) or a bare call in a value list (`return f()`, `let (a, b) = f()`, a tail expression) keeps all results; a call anywhere else is one value, so `print(f())` passes one value and `print(...f())` passes all. **A spread must be the last** argument, array element or return value, because the HIR expands only the last item of a list.
- **`~` chains are right-nested** in the HIR (`a ~ b ~ c` as `a ~ (b ~ c)`), so the compiler's concatenation fusion turns them into one `Concat` op, as for Lua's `..`. Parentheses keep their meaning.
- `obj.name(args)` is a method call (`obj:name(args)`); `a::b(args)` is a plain call of a field (`a.b(args)`), so library functions are called as `math::sqrt(x)` and `table::concat(t, ",")`.
- A decimal integer literal that overflows `i64` is an error; hex, octal and binary literals wrap, as in Lua.
- **Templates** become one `string.format` call: text with `%` doubled, `%s` for a plain hole (so `nil`, booleans and `__tostring` work), and a translated conversion for a spec: alignment `<`/`>` and width (`%-8s`, `%8s`), `+`, `#`, `.N` (decimal places, `%.Nf`, or `%.Ne` with `e`/`E`), types `x X o e E`, and `?` for `%q`. A template with no holes is a string constant. Specs `string.format` can't express (zero padding without a numeric type or precision, centering `^`, binary `b`, fill characters other than a space) are compile errors.
- `expr?` lowers to `local v, e = expr; if v == nil then return nil, e end`, then `v`.
- **`expr as T` and `expr as? T`** are casts checked while the program runs ([runtime-as.md](orbitscript-syntax/runtime-as.md)). The parser always builds the target's type tree, whatever the parse options. A scalar, struct, enum or variant target (with or without `?`) lowers to one `Cast` node; `any` lowers to the value itself. A union keeps the value in a hidden local and tests each member's type: `local t = e; if not (is A or is B) then t = fail(t) end`, where `fail` raises `cannot cast number to int | string` (or gives `nil` for `as?`). Lowering resolves the target itself: a type parameter of the enclosing `fn` or `impl`, a `type` alias in an enclosing block, generic arguments and structural types are compile errors, a struct or enum of the module shadows a built-in name, and any other path is evaluated like a `match` pattern's path.

### Control flow

- `loop`, `while` and `for` become `While`/`NumericFor`/`GenericFor`. `continue` jumps to a label at the end of the body; a labelled `break` from an inner loop jumps to a label after the outer loop; `break value` assigns the loop's hidden result first. `(a..=b).rev()` and `.step_by(n)` set the step of a `NumericFor`. `a..b` sets its `exclusive` flag; `(a..b).rev()` counts down from `b - 1` to `a` inclusive, as Rust's does (for an integer range; on a float range it counts down from `b - 1` in steps of 1).
- **`match`** evaluates its scrutinee into hidden locals (one per tuple item for `match (a, b)`). Without guards it is an `if` chain whose first catch-all arm becomes the `else`. With guards, each arm's body ends with a `Goto` to a label after the `match`, so a failed guard falls through to the next arm. When no arm matches, the `match` raises `no match arm for value of type T` (the value's `__name`, or its `type`).
- Pattern tests: literals compare with `==`; a range also checks `type(v)` is `"number"` or `"string"` (so other values don't raise a comparison error); a struct or data-variant pattern compares `getmetatable(v)` with the type's table, then tests its fields; a unit variant compares identity with `rawequal`. `|` alternatives may not bind names. Field names in struct patterns and literals, and variant names in patterns, are checked against the definition when it is in the same module.

- **`scope stmt;`** (and `scope { ... }`) lowers to a closure in a box with a `<close>` local holding it, so Lua's to-be-closed machinery runs it on every exit, in reverse order with `let scope` bindings, with no HIR or VM support of its own:

  ```lua
  local _ <close> = setmetatable({ function() stmt end }, scope_meta)
  ```

  `scope_meta` is `{ __close = function(box) box[1]() end }`, built once per chunk in a hidden local of the main function. The action reads the current values of the locals it names (they become upvalues). `return`, `?`, and a `break` or `continue` that would leave the action are compile errors; loops and closures inside it keep their own. Each run costs a closure and a table; a dedicated HIR statement compiled to inline code could remove that without changing any `.orb` program.

### Items

- **Structs.** `struct P` is one table that is both the instances' metatable and the namespace of associated functions: `{ __index = <methods>, __name = "P" }`. A literal `P { x, y }` is `setmetatable({ x = x, y = y }, P)`.
- **Enums.** `enum E` is a namespace table `{ __name = "E" }`. Each data variant `E.V` is a metatable `{ __index = <methods>, __name = "E::V", __enum = E, new = <constructor> }`, so Lua code can build one with `E.V.new{...}`; each unit variant is one shared instance whose metatable refuses writes (`__newindex` raises `cannot modify unit variant E::V`). `__enum` lets `v as E` accept any variant; the namespace's `__name` names the enum in cast errors.
- **`impl`.** Methods go in the methods table and on the type table (the struct, or the enum's namespace), so `P::method(p)` and `pcall(P::method, p)` work wherever `P` is reachable; associated functions go only on the type table, so instances don't see them. A method and an associated function can't share a name, and an enum method can't be named like a variant. Names starting with `__` (and `const __mode = "k"`) go on the metatable: the struct's table, or every variant's metatable. A user `__index` is wrapped so methods are found first, then the user's function or table. `impl` blocks must be in the module that defines the struct or enum (Rust's rule for inherent impls), so the front end knows every variant metatable a metamethod goes on.
- **Modules.** `use a::b;` is `local b = require("a.b")`; `use a::b::{x, y};` requires once and copies the fields into locals; `use a::b as c;` renames. When the module has a top-level `pub` item, the chunk builds an exports table and returns it; a top-level `return` in such a module is an error.

## Running OrbitScript

- OrbitScript is always built in: it is the runtime's own language, so there is no Cargo feature or runtime switch that leaves it out. `orbit` (the crate) has `Compiler::compile_orbitscript` and `Language::OrbitScript` for chunks, and `orbit::Isolate` installs the VM's second compiler hook (`Host::set_compilers`). Source chunks named `@path.orb` use it, so `loadfile`, `dofile` and the CLI's script pick the language by file name. `load` of a string, `-e`, standard input and interactive mode stay Lua.
- `require` finds `.orb` modules on `package.path`: the default path has `/usr/local/share/orbit/?.orb;/usr/local/share/orbit/?/init.orb;./?.orb;./?/init.orb` after `lua`'s entries (on Windows, `share\orbit` beside the program's directory and `.\`), and the Lua searcher picks the compiler by the file name. There is no `package.orbpath` and no extra searcher, so `package.searchers` keeps `lua`'s four entries. `use a::b;` becomes `require("a.b")`, so an `.orb` module can load a Lua module and the other way round.
- `orbit script.orb` runs a script, and `orbitc` compiles and lists `.orb` files and prints their HIR with `--hir`; `--ast` prints Lua syntax trees only.

## Binary size

A few small helpers are called from hundreds of places: the HIR's `Function::add_*` builders, the OrbitScript lowering's node builders (`add_expr`, `push`, `field`, `call_global`, ...), both parsers' token helpers (`advance`, `eat`, `expect`, ...), the compiler's `emit`, `jump`, `label`, `constant` and similar, and the bytecode format's varint readers and writers. With LTO these were inlined at every call site. They are now `#[inline(never)]`.

The HIR's capture analysis and the compiler's operand-origin table also sort packed `u128` keys with one shared `sort_unstable`, instead of instantiating a stable sort for each element type.

Measured on cloud x86_64 (Ubuntu 24.04, release without PGO, stripped `orbit`): 113 KiB smaller in all, of which 71 KiB in OrbitScript's front end, which costs about 208 KiB. In an unstripped build, `orbit-orb-syntax`'s own symbols are about twice the Lua front end's; the largest functions are the lowering of statements and expressions and the parser's `primary` and `item`. Compiling costs about 3 to 4% more instructions (valgrind: 3.9% for 200 loads of the suite's `strings.lua`, 3.0% for `bench/orb/compile.lua`), which is within the noise of wall time. The bytecode produced is unchanged, so scripts run at the same speed.

Sharing more code between the two front ends would save little (about 5 to 10 KiB, estimated): they share the HIR and everything after it already, and OrbitScript's extra size is its desugaring, which Lua doesn't need.

`bench/orb/desugar.orb` exercises every desugaring path and prints a checksum (`orbit bench/orb/desugar.orb [rounds]`). `bench/orb/compile.lua` times compiling it (`orbit bench/orb/compile.lua [times] [file.orb]`).

## Testing

`tests/parse.rs` checks tree shapes as S-expressions, every example in the language design (`tests/programs/proposal.orb`), error messages, and a deterministic mutation run that must never panic.

`tests/collect.rs` holds the two modes of lowering together: over every program and checker case in the repository, collecting gives no errors exactly when the compiler accepts the module, its first error is the compiler's, and the tree is untouched. It also checks that a module with several mistakes gets one error for each.

`tests/observe.rs` checks what an observer is told: the exact sequence for a few small programs, and over every program, stub and checker case that scopes nest, that every handle lowering hands back is one a definition was given, and that observing changes no error.

`tests/run.rs` lowers programs, compiles them and runs them on the VM, checking what they print: each construct above, a runnable tour (`tests/programs/tour.orb`), the exports table seen from Lua, and compile errors. Its mutation run lowers mutants of the tour and checks that every one that lowers passes `orbit_hir::verify` and never panics the compiler.
