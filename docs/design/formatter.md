# Formatter (`orbit-fmt`)

Status: Implemented. Crate: `orbit-fmt`. Part of the developer tooling in [ADR-12](../adr/0012-developer-tooling.md).

## Summary

`orbit-fmt` gives OrbitScript one canonical layout, close to `rustfmt` with its default options. It is a library, which the language server uses for `textDocument/formatting` and `rangeFormatting` (the VS Code extension formats on save), and a command:

```sh
orbit-fmt FILE|DIR...          # formats .orb and .orbi files in place
orbit-fmt --check FILE|DIR...  # changes nothing; lists unformatted files and exits 1
orbit-fmt < in.orb > out.orb   # standard input to standard output
```

It formats OrbitScript only and has no options or configuration file: one layout means no style debates and no per-project setup.

## How it works

```mermaid
flowchart LR
    src["source"] --> parse["parse with every comment<br/>(ParseOptions::keep_trivia)"]
    parse --> print["print from the AST<br/>(src/print.rs)"]
    print --> reparse["parse the output"]
    reparse --> cmp{"same AST without spans,<br/>same comments?"}
    cmp -- yes --> out["formatted text"]
    cmp -- no --> err["internal error,<br/>nothing changed"]
```

- **It prints from the AST.** Literals, names and comments are copied from the source as written, so no string, number or comment is ever rewritten. Type annotations are re-spaced token by token from the source, so parentheses the type tree flattens stay.
- **Each node first tries one line.** When that is wider than 100 columns, or can't be one line (a block body, a comment inside it), it breaks the way its kind does: lists one entry per line with a trailing comma, operator chains before each operator of the loosest kind, method chains of two or more calls before each `.`. A call whose last argument is a closure, a table literal, a `match` or a string written over several lines, or whose only argument is another call, keeps the earlier arguments on its line and breaks inside the last one (`f(a, #{` ... `})`, `say(string::format(` ... `))`), as rustfmt does.
- **Comments are placed between entries**: statements, items, list entries, fields, variants, `match` arms, parameters and `use` names. A comment on an entry's last line stays at the end of that line, a comment on its own line goes with the entry after it, and a comment after an opening `{`, `(` or `[` stays there. A comment anywhere else (inside an expression, say `1 + /* x */ 2`) can't be placed yet, and the module is refused.
- **It refuses rather than breaks.** A module with a syntax error is not formatted. The printer's output is parsed again and compared with the input: the two trees are walked side by side, leaving out spans and comparing names as text, and so are the comments. Any difference is an internal error and the input is left alone.

- **Nesting has no limit but memory.** Printing a construct writes its text in order and puts its parts on a heap-allocated stack, and a loop prints those next (`Printer::run`); the comparison of the trees is a loop too. Only the one-line forms recurse, and they give up once wider than a line, so they go at most 100 levels deep. Since each level is indented, the output of code nested `n` deep in blocks grows with the square of `n`.
- **A last argument starts on its call's line on trial.** Whether it may stay depends only on whether that line fits, so the printer decides when the line is complete, and otherwise takes back what it printed and puts one argument on each line.

## The style

| Rule | Decision |
|---|---|
| Width and indentation | 100 columns, 4 spaces |
| Bodies | Always split, as rustfmt does: `fn`, `impl`, `struct`, loops and statement blocks put their entries on their own lines. An `if c { a } else { b }` whose branches are one expression each stays on one line when it fits in 50 columns, and an expression closure (`\|a, b\| a < b`) stays on one line when it fits |
| Tables | `#{ a: 1 }` with spaces inside, in literals and types; `#{}` when empty; arrays `[1, 2]` |
| Trailing commas | Only in a list that breaks |
| `use` | Each run of `use` lines with no blank line between them is sorted by path, and the names in `{}` are sorted. Comments above a run stay above it |
| Blank lines | At most one in a row; none at the start or end of a block |
| Kept as written | Literals, string quoting, parentheses, a `#!` first line, the `;` after a block's last `loop { .. }` (without it the loop would be the block's value) |

## Range formatting

`format_range` formats the top-level items and statements a range touches, whole, and returns one edit replacing their lines. The rest of the module must parse but isn't changed.

## Testing

`crates/orbit-fmt/tests/format.rs` has hand-written cases for each rule, and formats every `.orb` and `.orbi` file in the repository twice: the first pass must succeed and the second must change nothing. `tests/nesting.rs` formats every way code can nest 1,000 levels deep. The repository's own files are kept formatted, except `editors/vscode/test/grammar/sample.orb`, whose assertion comments point at columns of the line above them.
