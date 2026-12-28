//! Parser: one method per construct for items and statements, precedence climbing for
//! expressions. What a construct is inside of is kept on the heap ([`walk`]), so nesting is not
//! limited by the native stack.
//!
//! Parsing is purely syntactic: names stay unresolved until lowering. The grammar follows the
//! locked proposal (`docs/design/orbitscript-syntax/proposal.md`) and, where it is silent, Rust:
//! struct literals are not allowed in `if`/`while`/`match`/`for` headers, a block-like
//! expression at the start of a statement ends the statement, comparisons don't chain.

use crate::ast::*;
use crate::lexer::{Lexer, TemplatePart};
use crate::token::{Keyword, Punct, Token, TokenKind};
use orbit_hir::{Code, Diagnostic};
use orbit_hir::{Span, StrId};

mod walk;
use walk::{Items, Level, Next, OpenHole, OpenImpl, OpenMatch, OpenTemplate, Task};

/// Parser settings. The defaults are what the runtime uses; the other flags are for tools
/// (`orbit-check`, a language server) and never change how a program runs.
#[derive(Clone, Debug)]
pub struct ParseOptions {
    /// Maximum nesting of blocks and expressions, so deeply nested input can't overflow the
    /// Rust stack.
    pub max_depth: u32,
    /// Build a [`TypeKind`] tree for every type annotation (otherwise only spans are kept).
    pub type_trees: bool,
    /// Parse a stub (`.orbi`): `fn` items and `impl` functions may end in `;` instead of a body,
    /// and `const NAME: T;` needs no value. A stub can't be lowered.
    pub stub: bool,
    /// Keep `///` and `//!` comments ([`Ast::comments`], [`Item::docs`]).
    pub doc_comments: bool,
    /// Keep every comment in [`Ast::comments`] (for a formatter or an editor).
    pub keep_trivia: bool,
    /// Go on after a syntax error, for an editor: the error is recorded, the broken statement
    /// becomes an `Error` node and parsing resumes at the next statement. Use
    /// [`parse_recovering`] to get every error; [`parse_with`] ignores it and gives only the
    /// first.
    pub recover: bool,
    /// The seed for the string pool and the compiler's maps (`None`: a random one). Only for runs
    /// that must repeat exactly, such as benchmarks: whoever knows it can write a module whose
    /// names and constants all collide (`orbit_hir::HashSeed`).
    pub hash_seed: Option<u64>,
}

impl Default for ParseOptions {
    fn default() -> ParseOptions {
        ParseOptions {
            max_depth: 200,
            type_trees: false,
            stub: false,
            doc_comments: false,
            keep_trivia: false,
            recover: false,
            hash_seed: None,
        }
    }
}

/// Parses one module. `chunk_name` is the name messages show, for example `main.orb`.
pub fn parse(chunk_name: &str, src: &[u8]) -> Result<Ast, Diagnostic> {
    parse_with(chunk_name, src, &ParseOptions::default())
}

pub fn parse_with(chunk_name: &str, src: &[u8], options: &ParseOptions) -> Result<Ast, Diagnostic> {
    let plain;
    let options = if options.recover {
        plain = ParseOptions {
            recover: false,
            ..options.clone()
        };
        &plain
    } else {
        options
    };
    parse_module(chunk_name, src, options).map(|(ast, _)| ast)
}

/// Parses one module, going on after syntax errors ([`ParseOptions::recover`]): the AST
/// holds everything that parsed, with `Error` nodes where something didn't, and the errors
/// come in source order. A module without errors gets the AST [`parse_with`] gives.
pub fn parse_recovering(
    chunk_name: &str,
    src: &[u8],
    options: &ParseOptions,
) -> (Ast, Vec<Diagnostic>) {
    // Only a module with errors is parsed again with recovery, whose layout heuristics (an
    // item keyword at column 0 ends a block, for one) could misread valid code.
    if let Ok(ast) = parse_with(chunk_name, src, options) {
        return (ast, Vec::new());
    }
    let options = ParseOptions {
        recover: true,
        ..options.clone()
    };
    match parse_module(chunk_name, src, &options) {
        Ok(result) => result,
        // Only a source too large to parse at all gets here.
        Err(d) => {
            let (strings, source) = Lexer::new(chunk_name, b"").finish();
            let body = Block {
                stmts: Vec::new(),
                tail: None,
                span: Span::default(),
            };
            let ast = Ast {
                body,
                strings,
                source,
                comments: Vec::new(),
            };
            (ast, vec![d])
        }
    }
}

fn parse_module(
    chunk_name: &str,
    src: &[u8],
    options: &ParseOptions,
) -> Result<(Ast, Vec<Diagnostic>), Diagnostic> {
    if u32::try_from(src.len()).is_err() {
        return Err(Diagnostic::error(
            Span::default(),
            1,
            Code::SYNTAX,
            "chunk too large",
        ));
    }
    let seed = orbit_hir::HashSeed::fixed_or_random(options.hash_seed);
    let mut lx = Lexer::with_seed(chunk_name, src, seed);
    let sym_scope = lx.strings_mut().intern(b"scope");
    let sym_underscore = lx.strings_mut().intern(b"_");
    let sym_type = lx.strings_mut().intern(b"type");
    if options.doc_comments || options.keep_trivia {
        lx.keep_comments(options.keep_trivia);
    }
    let mut p = Parser {
        lx,
        tok: Token {
            kind: TokenKind::Eof,
            span: Span::default(),
        },
        ahead: None,
        prev_end: 0,
        tasks: Vec::new(),
        max_depth: options.max_depth as usize,
        type_trees: options.type_trees,
        stub: options.stub,
        recover: options.recover,
        errors: Vec::new(),
        lex_error_at: None,
        next_doc: 0,
        sym_scope,
        sym_underscore,
        sym_type,
    };
    p.advance()?;
    let start = p.tok.span.start;
    let mut body = p.run()?;
    body.span = Span::new(start.min(p.tok.span.end), src.len() as u32);
    let comments = p.lx.take_comments();
    let errors = std::mem::take(&mut p.errors);
    let (strings, source) = p.lx.finish();
    let ast = Ast {
        body,
        strings,
        source,
        comments,
    };
    Ok((ast, errors))
}

/// What [`Parser::synchronize`] skips after an error.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sync {
    Statement,
    /// A member of an `impl`: up to the next `fn`, `pub` or `const` starting a line, not
    /// the next `let` or `;` (which may be in the member's body).
    Member,
    /// The rest of a line.
    Line,
    /// A match arm.
    Arm,
}

/// Where an expression appears, for Rust's struct-literal restriction.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Normal,
    /// An `if`, `while`, `match` or `for` header: `Name {` starts the body, not a literal.
    NoStruct,
}

struct Parser<'a> {
    lx: Lexer<'a>,
    tok: Token,
    ahead: Option<Token>,
    /// End of the last consumed token.
    prev_end: u32,
    /// The constructs around the current token, outermost first.
    tasks: Vec<Task<'a>>,
    max_depth: usize,
    type_trees: bool,
    stub: bool,
    recover: bool,
    /// The errors recovered from so far (only with `recover`).
    errors: Vec<Diagnostic>,
    /// Where the last lexer error recovered from was.
    lex_error_at: Option<u32>,
    /// The first doc comment not yet attached to (or passed by) an item.
    next_doc: usize,
    sym_scope: StrId,
    sym_underscore: StrId,
    sym_type: StrId,
}

type PResult<T> = Result<T, Diagnostic>;

/// Keywords that start a statement or item: when recovering from an error, one at the start
/// of a line is where the next statement most likely begins. The first `ITEM_KEYWORDS` of
/// them can't appear inside an expression, so they end a broken statement even inside an
/// unclosed bracket.
const STATEMENT_KEYWORDS: &[Keyword] = &[
    Keyword::Let,
    Keyword::Fn,
    Keyword::Pub,
    Keyword::Struct,
    Keyword::Enum,
    Keyword::Impl,
    Keyword::Use,
    Keyword::Const,
    Keyword::Global,
    Keyword::Extern,
    // ITEM_KEYWORDS ends here.
    Keyword::Return,
    Keyword::Break,
    Keyword::Continue,
    Keyword::If,
    Keyword::While,
    Keyword::For,
    Keyword::Loop,
    Keyword::Match,
];
const ITEM_KEYWORDS: usize = 10;

impl<'a> Parser<'a> {
    // ---- tokens -------------------------------------------------------------------------------

    // Token helpers are kept out of line: they are called from hundreds of places, and
    // inlined they cost binary size for no measurable parse speed (see the design doc,
    // "Binary size").
    #[inline(never)]
    fn advance(&mut self) -> PResult<()> {
        self.prev_end = self.tok.span.end;
        self.tok = match self.ahead.take() {
            Some(t) => t,
            None => self.lex()?,
        };
        Ok(())
    }

    #[inline(never)]
    fn peek(&mut self) -> PResult<TokenKind> {
        if self.ahead.is_none() {
            self.ahead = Some(self.lex()?);
        }
        Ok(self.ahead.expect("lookahead").kind)
    }

    /// The next token from the lexer. When recovering, a lexer error is recorded and the bad
    /// token skipped or replaced.
    fn lex(&mut self) -> PResult<Token> {
        loop {
            match self.lx.next_token() {
                Ok(t) => return Ok(t),
                Err(d) if self.recover => {
                    self.lex_error_at = Some(d.span.start);
                    self.report(d);
                    if let Some(t) = self.lx.skip_bad_token() {
                        return Ok(t);
                    }
                }
                Err(d) => return Err(d),
            }
        }
    }

    /// Records an error recovered from, unless one was already reported at the same place.
    #[inline(never)]
    fn report(&mut self, d: Diagnostic) {
        if self
            .errors
            .last()
            .map_or(true, |e| e.span.start != d.span.start)
        {
            self.errors.push(d);
        }
    }

    /// Records a parse error recovered from, unless it comes right after a lexer error
    /// (which most likely caused it).
    fn recovered(&mut self, d: Diagnostic) {
        if self.lex_error_at.map_or(true, |at| at < self.prev_end) {
            self.report(d);
        }
    }

    /// Records the error that ended a statement or member starting at `start`, unless it
    /// follows a lexer error in the same statement (it is most likely caused by it).
    fn report_in(&mut self, d: Diagnostic, start: u32) {
        if self.lex_error_at.map_or(true, |at| at < start) {
            self.report(d);
        }
    }

    /// Skips the rest of something broken that started at `start`, after an error: through
    /// a `;` (or a `,` ending a match arm) or a `}` that closes a bracket opened in it, or up
    /// to a `}` closing the enclosing block (`braced`), a statement keyword that starts a line
    /// (for a line or an arm, any token that does), a line indented no deeper than the start,
    /// or the end of input. Always moves on at least one token.
    fn synchronize(&mut self, start: u32, braced: bool, sync: Sync) {
        let mut moved = self.tok.span.start != start;
        // Brackets opened between `start` and the error are still open.
        let mut depth = if moved && sync != Sync::Line {
            self.lx.open_brackets(Span::new(start, self.tok.span.start))
        } else {
            0
        };
        let indent = (sync != Sync::Line).then(|| self.line_indent(start));
        loop {
            // Indentation outlasts brackets the error left unbalanced.
            if moved {
                if let Some(indent) = indent {
                    if self.starts_line() {
                        let col = self.line_indent(self.tok.span.start);
                        match self.tok.kind {
                            _ if col > indent => {}
                            TokenKind::Punct(Punct::RParen | Punct::RBracket) => {}
                            TokenKind::Punct(Punct::RBrace) if !braced || col == indent => {}
                            _ => return,
                        }
                    }
                }
            }
            match self.tok.kind {
                TokenKind::Eof => return,
                TokenKind::Punct(Punct::Semi) if depth == 0 && sync != Sync::Member => {
                    let _ = self.advance();
                    return;
                }
                TokenKind::Punct(Punct::Comma) if depth == 0 && sync == Sync::Arm => {
                    let _ = self.advance();
                    return;
                }
                kind if moved
                    && match kind {
                        TokenKind::Keyword(k) if sync == Sync::Member => {
                            matches!(k, Keyword::Fn | Keyword::Pub | Keyword::Const)
                        }
                        TokenKind::Keyword(k) => STATEMENT_KEYWORDS
                            .iter()
                            .position(|&s| s == k)
                            .is_some_and(|i| depth == 0 || i < ITEM_KEYWORDS),
                        _ => depth == 0 && matches!(sync, Sync::Line | Sync::Arm),
                    }
                    && self.starts_line() =>
                {
                    return;
                }
                TokenKind::Punct(
                    Punct::LParen | Punct::LBracket | Punct::LBrace | Punct::HashBrace,
                ) => depth += 1,
                TokenKind::Punct(Punct::RParen | Punct::RBracket) => {
                    depth = depth.saturating_sub(1);
                }
                TokenKind::Punct(Punct::RBrace) if depth > 0 => {
                    depth -= 1;
                    // A block at the end of a line ends a statement (in an arm, it may be a
                    // pattern's).
                    if depth == 0 && matches!(sync, Sync::Statement | Sync::Member) {
                        let _ = self.advance();
                        if self.starts_line() {
                            return;
                        }
                        continue;
                    }
                }
                TokenKind::Punct(Punct::RBrace) if braced && moved => return,
                _ => {}
            }
            // Lexing can't fail while recovering.
            let _ = self.advance();
            moved = true;
        }
    }

    /// Whether the current token is the first on its line.
    fn starts_line(&self) -> bool {
        let src = self.lx.src();
        let mut i = self.tok.span.start as usize;
        while i > 0 && matches!(src[i - 1], b' ' | b'\t') {
            i -= 1;
        }
        i == 0 || matches!(src[i - 1], b'\n' | b'\r')
    }

    /// How far the line holding `offset` is indented (spaces and tabs, one column each).
    fn line_indent(&self, offset: u32) -> usize {
        let src = self.lx.src();
        let mut i = (offset as usize).min(src.len());
        while i > 0 && !matches!(src[i - 1], b'\n' | b'\r') {
            i -= 1;
        }
        src[i..]
            .iter()
            .take_while(|&&c| c == b' ' || c == b'\t')
            .count()
    }

    /// When recovering, whether the current token starts an item at the very start of a
    /// line: inside a block that means its `}` is most likely missing.
    fn item_at_line_start(&mut self) -> bool {
        let at = self.tok.span.start as usize;
        if !self.recover || (at != 0 && self.lx.src()[at - 1] != b'\n') {
            return false;
        }
        matches!(
                self.tok.kind,
                TokenKind::Keyword(
                    Keyword::Fn
                        | Keyword::Pub
                        | Keyword::Struct
                        | Keyword::Enum
                        | Keyword::Impl
                        | Keyword::Use
                        | Keyword::Const
                        | Keyword::Global
                        | Keyword::Extern
                )
            )
            // `type Name`, not `type` as a name.
            || (self.is_type_keyword() && self.type_is_keyword().unwrap_or(false))
    }

    /// When recovering, whether the `{` at `open` is missing its `}` because an item starts
    /// a line here; reports it if so.
    fn unclosed_before_item(&mut self, open: u32) -> bool {
        let missing = self.item_at_line_start();
        if missing {
            let d = self.unclosed(open);
            self.recovered(d);
        }
        missing
    }

    /// The error for a `{` (at `open`) that is never closed.
    fn unclosed(&self, open: u32) -> Diagnostic {
        self.expected(&format!(
            "`}}` to close the `{{` at line {}",
            self.lx.line_of(open)
        ))
    }

    /// `;` ending a statement or item. When recovering, a missing `;` is recorded and
    /// parsing goes on as if it were there.
    #[inline(never)]
    fn semi(&mut self) -> PResult<()> {
        if self.is(Punct::Semi) {
            return self.advance();
        }
        let d = self.expected("`;`");
        if !self.recover {
            return Err(d);
        }
        self.recovered(d);
        // On the same line, what follows is most likely more of the broken statement.
        if !self.starts_line() {
            self.synchronize(u32::MAX, true, Sync::Line);
        }
        Ok(())
    }

    fn is(&self, p: Punct) -> bool {
        self.tok.kind == TokenKind::Punct(p)
    }

    fn is_kw(&self, k: Keyword) -> bool {
        self.tok.kind == TokenKind::Keyword(k)
    }

    #[inline(never)]
    fn eat(&mut self, p: Punct) -> PResult<bool> {
        if self.is(p) {
            self.advance()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    #[inline(never)]
    fn eat_kw(&mut self, k: Keyword) -> PResult<bool> {
        if self.is_kw(k) {
            self.advance()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    #[inline(never)]
    fn expect(&mut self, p: Punct) -> PResult<Span> {
        if self.is(p) {
            let span = self.tok.span;
            self.advance()?;
            Ok(span)
        } else {
            Err(self.expected(&format!("`{}`", p.as_str())))
        }
    }

    /// Expects `>`, splitting a `>>` (as in `Map<K, Vec<V>>`): the second `>` stays as the
    /// current token.
    #[inline(never)]
    fn expect_gt(&mut self) -> PResult<()> {
        if self.is(Punct::Shr) {
            self.tok.kind = TokenKind::Punct(Punct::Gt);
            self.tok.span.start += 1;
            self.prev_end = self.tok.span.start;
            return Ok(());
        }
        self.expect(Punct::Gt).map(|_| ())
    }

    fn describe(&self, kind: TokenKind) -> String {
        match kind {
            TokenKind::Ident(s) => format!("`{}`", self.lx.strings().display(s)),
            TokenKind::Int(_) | TokenKind::Float(_) => "a number".into(),
            TokenKind::Str(_) | TokenKind::Template(_) => "a string".into(),
            TokenKind::Label(s) => format!("label `'{}`", self.lx.strings().display(s)),
            TokenKind::Keyword(k) => format!("`{}`", k.as_str()),
            TokenKind::Punct(p) => format!("`{}`", p.as_str()),
            TokenKind::Eof => "end of file".into(),
        }
    }

    #[inline(never)]
    fn error(&self, span: Span, message: impl Into<String>) -> Diagnostic {
        Diagnostic::error(span, self.lx.line_of(span.start), Code::SYNTAX, message)
    }

    #[inline(never)]
    fn expected(&self, what: &str) -> Diagnostic {
        let d = self.error(
            self.tok.span,
            format!("expected {what}, found {}", self.describe(self.tok.kind)),
        );
        if self.tok.kind == TokenKind::Eof && self.lx.at_source_end() {
            return d.at_eof();
        }
        d
    }

    fn span_from(&self, start: u32) -> Span {
        Span::new(start, self.prev_end.max(start))
    }

    #[inline(never)]
    fn name(&mut self) -> PResult<Name> {
        match self.tok.kind {
            TokenKind::Ident(sym) => {
                let span = self.tok.span;
                self.advance()?;
                Ok(Name { sym, span })
            }
            TokenKind::Keyword(k) if !matches!(k, Keyword::SelfValue | Keyword::SelfType) => {
                let mut d = self.expected("an identifier");
                d.message += &format!("; write `r#{0}` to use `{0}` as a name", k.as_str());
                Err(d)
            }
            _ => Err(self.expected("an identifier")),
        }
    }

    /// A name in a place where only a name can appear: a field or method after `.`, a path
    /// segment after `::`, a field name, or a method in `impl`. Keywords are names here
    /// (`string::match`, `t.loop`), since nothing else could be meant.
    #[inline(never)]
    fn member_name(&mut self) -> PResult<Name> {
        match self.tok.kind {
            TokenKind::Keyword(k) => {
                let sym = self.lx.strings_mut().intern(k.as_str().as_bytes());
                let span = self.tok.span;
                self.advance()?;
                Ok(Name { sym, span })
            }
            _ => self.name(),
        }
    }

    /// The error for a keyword written as a member name in a place that would also bind or
    /// read a local of that name (`P { match }`, `use m::match;`), where it needs `r#`.
    fn keyword_binding(&self, name: Name) -> Diagnostic {
        let text = self.lx.strings().display(name.sym).to_string();
        self.error(
            name.span,
            format!("`{text}` is a keyword; write `r#{text}` to use it as a name"),
        )
    }

    fn is_ident(&self, sym: StrId) -> bool {
        self.tok.kind == TokenKind::Ident(sym)
    }

    /// The contextual keyword `scope`, as opposed to an ordinary name (`r#scope` included).
    fn is_scope(&self) -> bool {
        self.is_ident(self.sym_scope) && self.tok.span.end - self.tok.span.start == 5
    }

    /// The contextual keyword `type` (not `r#type`).
    fn is_type_keyword(&self) -> bool {
        self.is_ident(self.sym_type) && self.tok.span.end - self.tok.span.start == 4
    }

    // ---- blocks and statements ----------------------------------------------------------------

    /// `{ ... }`.
    fn block(
        &mut self,
        then: impl FnOnce(&mut Self, Block) -> PResult<Next> + 'static,
    ) -> PResult<Next> {
        let open = self.expect(Punct::LBrace)?.start;
        self.open_block(Some(open), then)
    }

    /// The next statement of the innermost block, or its end: `}`, or the end of the module.
    fn stmts(&mut self) -> PResult<Next> {
        let open = self.innermost_block().open;
        loop {
            let kind = self.tok.kind;
            match kind {
                TokenKind::Punct(Punct::RBrace) if open.is_some() => return self.end_block(None),
                TokenKind::Eof => {
                    self.block_at_eof(open)?;
                    return self.end_block(None);
                }
                TokenKind::Punct(Punct::Semi) => self.advance()?,
                _ if open.is_some() && self.item_at_line_start() => {
                    let d = self.unclosed(open.unwrap_or_default());
                    self.recovered(d);
                    return self.end_block(None);
                }
                _ => {
                    self.innermost_block().stmt_start = self.tok.span.start;
                    return self.statement();
                }
            }
        }
    }

    /// The end of input where a block (`open` is its `{`) or the module ends.
    #[cold]
    fn block_at_eof(&mut self, open: Option<u32>) -> PResult<()> {
        if let Some(open) = open {
            let d = self.unclosed(open);
            if !self.recover {
                return Err(d);
            }
            self.recovered(d);
        }
        Ok(())
    }

    /// Ends the innermost block and goes on with what it belongs to.
    fn end_block(&mut self, tail: Option<Box<Expr>>) -> PResult<Next> {
        let Some(Task::Block(block)) = self.tasks.pop() else {
            unreachable!("in a block");
        };
        let mut start = 0;
        if let Some(open) = block.open {
            start = open;
            // When recovering, `stmts` may stop early and report the missing `}` itself.
            if !self.recover || self.is(Punct::RBrace) {
                self.expect(Punct::RBrace)?;
            }
        }
        let body = Block {
            stmts: block.stmts,
            tail,
            span: self.span_from(start),
        };
        (block.then)(self, body)
    }

    /// Adds what [`Self::statement`] parsed to the innermost block and goes on with the next
    /// statement, or ends the block with its tail expression.
    fn end_stmt(&mut self, mut parsed: StmtOrTail) -> PResult<Next> {
        while let Some(&Task::Scope { start }) = self.tasks.last() {
            self.tasks.pop();
            parsed = self.scope_end(start, parsed)?;
        }
        let stmt = match parsed {
            StmtOrTail::Stmt(s) => s,
            StmtOrTail::Tail(e) => {
                let block = self.innermost_block();
                let (open, start) = (block.open, block.stmt_start);
                let at_end = match open {
                    Some(_) => self.is(Punct::RBrace),
                    None => self.tok.kind == TokenKind::Eof,
                };
                if at_end {
                    return self.end_block(Some(Box::new(e)));
                }
                let d = self.expected("`;`");
                if !self.recover || self.tok.span.start == start {
                    return Err(d);
                }
                // A missing `;`: keep the expression and go on.
                self.recovered(d);
                expr_stmt(e)
            }
        };
        self.innermost_block().stmts.push(stmt);
        Ok(Next::Stmts)
    }

    /// After the error `d` in a statement of the innermost block: skips the rest of it.
    #[cold]
    fn broken_stmt(&mut self, d: Diagnostic) -> PResult<Next> {
        let block = self.innermost_block();
        let (open, start) = (block.open, block.stmt_start);
        self.report_in(d, start);
        self.synchronize(start, open.is_some(), Sync::Statement);
        let span = self.span_from(start);
        self.innermost_block().stmts.push(Stmt {
            kind: StmtKind::Error,
            span,
        });
        Ok(Next::Stmts)
    }

    /// One statement, or a block's tail expression, for [`Self::end_stmt`].
    fn statement(&mut self) -> PResult<Next> {
        let kind = self.tok.kind;
        match kind {
            TokenKind::Keyword(Keyword::Let) => self.let_stmt(),
            TokenKind::Keyword(
                Keyword::Fn
                | Keyword::Pub
                | Keyword::Struct
                | Keyword::Enum
                | Keyword::Impl
                | Keyword::Use
                | Keyword::Const
                | Keyword::Global
                | Keyword::Extern,
            ) => self.item(),
            TokenKind::Ident(_) if self.is_type_keyword() && self.type_is_keyword()? => self.item(),
            TokenKind::Ident(_) if self.is_scope() && self.scope_is_keyword()? => self.scope_stmt(),
            _ if self.starts_block_like() => self.block_like_stmt(),
            _ => {
                let start = self.tok.span.start;
                self.expr(move |p, e| p.expr_stmt(start, e))
            }
        }
    }

    /// `scope stmt` or `scope { ... }`, at `scope`.
    fn scope_stmt(&mut self) -> PResult<Next> {
        let start = self.tok.span.start;
        self.advance()?;
        self.tasks.push(Task::Scope { start });
        if self.is(Punct::LBrace) {
            return self
                .block(|p, block| p.end_stmt(StmtOrTail::Stmt(expr_stmt(block_expr(block)))));
        }
        Ok(Next::Stmt)
    }

    /// `scope` with the statement `inner`.
    fn scope_end(&mut self, start: u32, inner: StmtOrTail) -> PResult<StmtOrTail> {
        let StmtOrTail::Stmt(inner) = inner else {
            return Err(self.expected("`;`"));
        };
        if matches!(inner.kind, StmtKind::Let { .. } | StmtKind::Item(_)) {
            return Err(self.error(
                inner.span,
                "`scope` takes a statement to run at scope exit; to close a value, write `let scope name = value;`",
            ));
        }
        Ok(StmtOrTail::Stmt(Stmt {
            kind: StmtKind::Scope(Box::new(inner)),
            span: self.span_from(start),
        }))
    }

    /// A block-like expression at the start of a statement, which ends the statement.
    fn block_like_stmt(&mut self) -> PResult<Next> {
        self.then(|p, e| {
            let ends = p.eat(Punct::Semi)? || !p.is(Punct::RBrace) && p.tok.kind != TokenKind::Eof;
            p.end_stmt(if ends {
                StmtOrTail::Stmt(expr_stmt(e))
            } else {
                StmtOrTail::Tail(e)
            })
        });
        self.primary()
    }

    /// An expression statement, an assignment, or a block's tail expression, after its first
    /// expression `e`.
    fn expr_stmt(&mut self, start: u32, e: Expr) -> PResult<Next> {
        self.assignment(start, e, move |p, e| {
            let e = match e {
                Ok(assign) => {
                    p.semi()?;
                    return p.end_stmt(StmtOrTail::Stmt(assign));
                }
                Err(e) => e,
            };
            if p.eat(Punct::Semi)? {
                let span = p.span_from(start);
                return p.end_stmt(StmtOrTail::Stmt(Stmt {
                    kind: StmtKind::Expr(e),
                    span,
                }));
            }
            p.end_stmt(StmtOrTail::Tail(e))
        })
    }

    /// The rest of an assignment whose target `e` (starting at `start`) is parsed, when `=` or
    /// a compound operator follows; otherwise `e` back. `then` takes the `;`.
    fn assignment(
        &mut self,
        start: u32,
        mut e: Expr,
        then: impl FnOnce(&mut Self, Result<Stmt, Expr>) -> PResult<Next> + 'static,
    ) -> PResult<Next> {
        if self.is(Punct::Assign) {
            self.advance()?;
            return self.expr(move |p, value| {
                let targets = match e.kind {
                    ExprKind::Tuple(ref mut items) => std::mem::take(items),
                    _ => vec![e],
                };
                for t in &targets {
                    p.check_target(t)?;
                }
                let kind = StmtKind::Assign { targets, value };
                let span = p.span_from(start);
                then(p, Ok(Stmt { kind, span }))
            });
        }
        if let Some(op) = self.compound_op() {
            let op_at = self.tok.span.start;
            self.advance()?;
            return self.expr(move |p, value| {
                p.check_target(&e)?;
                let kind = StmtKind::CompoundAssign {
                    op,
                    op_at,
                    target: e,
                    value,
                };
                let span = p.span_from(start);
                then(p, Ok(Stmt { kind, span }))
            });
        }
        then(self, Err(e))
    }

    /// Fails unless `e` can be assigned to.
    fn check_target(&self, e: &Expr) -> PResult<()> {
        match e.kind {
            ExprKind::Name(_) | ExprKind::Field { .. } | ExprKind::Index { .. } => Ok(()),
            _ => Err(self.error(e.span, "invalid left-hand side of assignment")),
        }
    }

    /// `scope` is a keyword at the start of a statement unless it's used as a variable
    /// (followed by `=`, `.`, `[`, `(`, an operator, ...).
    fn scope_is_keyword(&mut self) -> PResult<bool> {
        Ok(matches!(
            self.peek()?,
            TokenKind::Ident(_)
                | TokenKind::Keyword(_)
                | TokenKind::Int(_)
                | TokenKind::Float(_)
                | TokenKind::Str(_)
                | TokenKind::Template(_)
                | TokenKind::Label(_)
                | TokenKind::Punct(Punct::LBrace)
        ))
    }

    fn starts_block_like(&self) -> bool {
        matches!(
            self.tok.kind,
            TokenKind::Keyword(
                Keyword::If | Keyword::Match | Keyword::Loop | Keyword::While | Keyword::For,
            ) | TokenKind::Punct(Punct::LBrace)
                | TokenKind::Label(_)
        )
    }

    fn compound_op(&self) -> Option<BinOp> {
        let TokenKind::Punct(p) = self.tok.kind else {
            return None;
        };
        Some(match p {
            Punct::PlusEq => BinOp::Add,
            Punct::MinusEq => BinOp::Sub,
            Punct::StarEq => BinOp::Mul,
            Punct::SlashEq => BinOp::Div,
            Punct::PercentEq => BinOp::Mod,
            Punct::AmpEq => BinOp::BAnd,
            Punct::PipeEq => BinOp::BOr,
            Punct::CaretEq => BinOp::BXor,
            Punct::ShlEq => BinOp::Shl,
            Punct::ShrEq => BinOp::Shr,
            _ => return None,
        })
    }

    fn let_stmt(&mut self) -> PResult<Next> {
        let start = self.tok.span.start;
        self.advance()?;
        let mut scope = false;
        if self.is_scope()
            && matches!(
                self.peek()?,
                TokenKind::Ident(_) | TokenKind::Keyword(Keyword::Mut)
            )
        {
            scope = true;
            self.advance()?;
            if self.is_kw(Keyword::Mut) {
                return Err(self.error(
                    self.tok.span,
                    "a `let scope` binding cannot be `mut`: it is closed with the value it was given",
                ));
            }
        }
        let pat = self.pattern()?;
        let ty = if self.eat(Punct::Colon)? {
            Some(self.type_ann()?)
        } else {
            None
        };
        if self.eat(Punct::Assign)? {
            return self.expr(move |p, value| p.let_end(start, scope, pat, ty, Some(value)));
        }
        self.let_end(start, scope, pat, ty, None)
    }

    fn let_end(
        &mut self,
        start: u32,
        scope: bool,
        pat: Pat,
        ty: Option<Type>,
        value: Option<Expr>,
    ) -> PResult<Next> {
        self.semi()?;
        let kind = StmtKind::Let {
            scope,
            pat,
            ty,
            value,
        };
        let span = self.span_from(start);
        self.end_stmt(StmtOrTail::Stmt(Stmt { kind, span }))
    }

    // ---- items --------------------------------------------------------------------------------

    /// An item declared in a block.
    fn item(&mut self) -> PResult<Next> {
        let head = self.item_head()?;
        let kind = match self.tok.kind {
            TokenKind::Ident(_) if self.is_type_keyword() => self.type_alias()?,
            TokenKind::Keyword(Keyword::Fn) => {
                return self.fn_decl(false, move |p, f| p.item_end(head, ItemKind::Fn(f)));
            }
            TokenKind::Keyword(Keyword::Struct) => ItemKind::Struct(self.struct_decl()?),
            TokenKind::Keyword(Keyword::Enum) => ItemKind::Enum(self.enum_decl()?),
            TokenKind::Keyword(Keyword::Impl) if !head.is_pub => return self.impl_decl(head),
            TokenKind::Keyword(Keyword::Use) if !head.is_pub => ItemKind::Use(self.use_decl()?),
            TokenKind::Keyword(Keyword::Const) => {
                self.advance()?;
                let name = self.name()?;
                return self.const_rest(name, move |p, kind| p.item_end(head, kind));
            }
            TokenKind::Keyword(Keyword::Global) if !head.is_pub => return self.global_decl(head),
            TokenKind::Keyword(Keyword::Extern) if !head.is_pub => self.extern_decl()?,
            _ if head.is_pub => {
                return Err(self.expected("`fn`, `struct`, `enum`, `const` or `type` after `pub`"));
            }
            _ => return Err(self.expected("an item")),
        };
        self.item_end(head, kind)
    }

    /// `[pub]`, and the item's doc comments.
    fn item_head(&mut self) -> PResult<ItemHead> {
        Ok(ItemHead {
            start: self.tok.span.start,
            docs: self.item_docs(),
            is_pub: self.eat_kw(Keyword::Pub)?,
        })
    }

    fn item_end(&mut self, head: ItemHead, kind: ItemKind) -> PResult<Next> {
        let item = self.finish_item(head, kind);
        self.end_stmt(StmtOrTail::Stmt(Stmt {
            span: item.span,
            kind: StmtKind::Item(Box::new(item)),
        }))
    }

    fn finish_item(&self, head: ItemHead, kind: ItemKind) -> Item {
        Item {
            is_pub: head.is_pub,
            kind,
            span: self.span_from(head.start),
            docs: head.docs,
        }
    }

    /// `global NAME = value;`.
    fn global_decl(&mut self, head: ItemHead) -> PResult<Next> {
        self.advance()?;
        let name = self.name()?;
        self.expect(Punct::Assign)?;
        self.expr(move |p, value| {
            p.semi()?;
            p.item_end(head, ItemKind::Global { name, value })
        })
    }

    /// `extern a, b;`.
    fn extern_decl(&mut self) -> PResult<ItemKind> {
        self.advance()?;
        let mut names = vec![self.name()?];
        while self.eat(Punct::Comma)? {
            names.push(self.name()?);
        }
        self.semi()?;
        Ok(ItemKind::Extern(names))
    }

    /// `[: T] = value;` after `const NAME`; a stub may write `: T;` with no value.
    fn const_rest(
        &mut self,
        name: Name,
        then: impl FnOnce(&mut Self, ItemKind) -> PResult<Next> + 'static,
    ) -> PResult<Next> {
        let ty = if self.eat(Punct::Colon)? {
            Some(self.type_ann()?)
        } else {
            None
        };
        if self.stub && ty.is_some() && self.eat(Punct::Semi)? {
            let value = None;
            return then(self, ItemKind::Const { name, ty, value });
        }
        self.expect(Punct::Assign)?;
        self.expr(move |p, value| {
            p.semi()?;
            let value = Some(value);
            then(p, ItemKind::Const { name, ty, value })
        })
    }

    /// `type Name<T> = T;` (the current token is `type`).
    fn type_alias(&mut self) -> PResult<ItemKind> {
        self.advance()?; // type
        let name = self.name()?;
        let generics = self.generics()?;
        self.expect(Punct::Assign)?;
        let ty = self.type_ann()?;
        self.semi()?;
        Ok(ItemKind::TypeAlias { name, generics, ty })
    }

    /// Whether the current `type` token starts an alias (`type Name`), not a use of a
    /// variable or function named `type` (`type(x)`).
    fn type_is_keyword(&mut self) -> PResult<bool> {
        Ok(matches!(self.peek()?, TokenKind::Ident(_)))
    }

    /// The `///` comments between the previous token and the current one, which starts an
    /// item. Doc comments before anything else are passed over.
    fn item_docs(&mut self) -> Vec<Span> {
        let mut docs = Vec::new();
        let all = self.lx.comments();
        while let Some(d) = all.get(self.next_doc) {
            if d.span.start >= self.tok.span.start {
                break;
            }
            if d.kind == CommentKind::Doc && d.span.start >= self.prev_end {
                docs.push(d.span);
            }
            self.next_doc += 1;
        }
        docs
    }

    /// `fn name(...) { ... }`; a `member` (a function in `impl`) may be named by a keyword.
    fn fn_decl(
        &mut self,
        member: bool,
        then: impl FnOnce(&mut Self, FnDecl) -> PResult<Next> + 'static,
    ) -> PResult<Next> {
        let mut decl = self.fn_header(member)?;
        if self.stub && self.eat(Punct::Semi)? {
            decl.span = self.span_from(decl.span.start);
            return then(self, decl);
        }
        self.block(move |p, body| {
            decl.body = Some(body);
            decl.span = p.span_from(decl.span.start);
            then(p, decl)
        })
    }

    /// `fn name<generics>(params) [-> T]`, as a declaration with no body yet.
    fn fn_header(&mut self, member: bool) -> PResult<FnDecl> {
        let start = self.tok.span.start;
        self.advance()?; // fn
        let name = if member {
            self.member_name()?
        } else {
            self.name()?
        };
        let generics = self.generics()?;
        let sig = self.fn_params()?;
        Ok(FnDecl {
            name,
            generics,
            sig,
            body: None,
            span: self.span_from(start),
        })
    }

    /// `(params) [-> T]`.
    fn fn_params(&mut self) -> PResult<FnSig> {
        self.expect(Punct::LParen)?;
        let mut sig = self.params(Punct::RParen)?;
        self.expect(Punct::RParen)?;
        if self.eat(Punct::Arrow)? {
            sig.ret = Some(self.result_type()?);
        }
        Ok(sig)
    }

    /// A parameter list up to (not including) `close`.
    fn params(&mut self, close: Punct) -> PResult<FnSig> {
        // In a closure's `|...|`, a parameter type can't be a bare union (the `|` would end
        // the list); `|x: (int | nil)|` works.
        let unions = close != Punct::Pipe;
        let mut sig = FnSig::default();
        let mut first = true;
        while !self.is(close) {
            if sig.rest.is_some() {
                return Err(self.error(
                    self.tok.span,
                    "the rest parameter `...name` must be the last parameter",
                ));
            }
            let start = self.tok.span.start;
            if self.is_kw(Keyword::SelfValue) {
                if !first {
                    return Err(self.error(self.tok.span, "`self` must be the first parameter"));
                }
                sig.self_param = Some(self.tok.span);
                self.advance()?;
                if self.eat(Punct::Colon)? {
                    sig.self_ty = Some(self.type_of(TypeCtx {
                        unions,
                        ..TypeCtx::ANY
                    })?);
                }
            } else if self.eat(Punct::DotDotDot)? {
                sig.rest = Some(self.name()?);
                if self.eat(Punct::Colon)? {
                    sig.rest_ty = Some(self.type_of(TypeCtx {
                        unions,
                        ..TypeCtx::ANY
                    })?);
                }
            } else {
                let mutable = self.eat_kw(Keyword::Mut)?;
                let name = self.name()?;
                let name = (name.sym != self.sym_underscore).then_some(name);
                let ty = if self.eat(Punct::Colon)? {
                    Some(self.type_of(TypeCtx {
                        unions,
                        ..TypeCtx::ANY
                    })?)
                } else {
                    None
                };
                sig.params.push(Param {
                    name,
                    mutable,
                    ty,
                    span: self.span_from(start),
                });
            }
            first = false;
            if !self.eat(Punct::Comma)? {
                break;
            }
        }
        Ok(sig)
    }

    /// `<T, U>` generic parameters, which only `orbit-check` reads. There are no traits, so
    /// a parameter is just a name.
    fn generics(&mut self) -> PResult<Vec<GenericParam>> {
        let mut params = Vec::new();
        if !self.eat(Punct::Lt)? {
            return Ok(params);
        }
        while !self.is(Punct::Gt) {
            params.push(GenericParam { name: self.name()? });
            if self.is(Punct::Colon) {
                return Err(self.error(
                    self.tok.span,
                    "generic parameters can't have bounds (there are no traits yet)",
                ));
            }
            if !self.eat(Punct::Comma)? {
                break;
            }
        }
        self.expect(Punct::Gt)?;
        Ok(params)
    }

    fn field_decls(&mut self) -> PResult<Vec<FieldDecl>> {
        let open = self.expect(Punct::LBrace)?.start;
        let mut fields = Vec::new();
        while !self.is(Punct::RBrace) {
            if self.unclosed_before_item(open) {
                return Ok(fields);
            }
            // `pub` is a field's visibility unless it is the field's own name (`pub: bool`).
            let is_pub = self.is_kw(Keyword::Pub)
                && !matches!(
                    self.peek()?,
                    TokenKind::Punct(Punct::Colon | Punct::Comma | Punct::RBrace)
                );
            if is_pub {
                self.advance()?;
            }
            let name = self.member_name()?;
            let ty = if self.eat(Punct::Colon)? {
                Some(self.type_ann()?)
            } else {
                None
            };
            fields.push(FieldDecl { is_pub, name, ty });
            if !self.eat(Punct::Comma)? {
                break;
            }
        }
        if !self.unclosed_before_item(open) {
            self.expect(Punct::RBrace)?;
        }
        Ok(fields)
    }

    fn struct_decl(&mut self) -> PResult<StructDecl> {
        self.advance()?; // struct
        let name = self.name()?;
        let generics = self.generics()?;
        let fields = if self.eat(Punct::Semi)? {
            Vec::new()
        } else if self.is(Punct::LParen) {
            return Err(self.error(
                self.tok.span,
                "tuple structs are not supported; name the fields: `struct P { x: float }`",
            ));
        } else {
            self.field_decls()?
        };
        Ok(StructDecl {
            name,
            generics,
            fields,
        })
    }

    fn enum_decl(&mut self) -> PResult<EnumDecl> {
        self.advance()?; // enum
        let name = self.name()?;
        let generics = self.generics()?;
        let open = self.expect(Punct::LBrace)?.start;
        let mut variants = Vec::new();
        while !self.is(Punct::RBrace) {
            if self.unclosed_before_item(open) {
                break;
            }
            let start = self.tok.span.start;
            let vname = self.member_name()?;
            let fields = if self.is(Punct::LBrace) {
                Some(self.field_decls()?)
            } else if self.is(Punct::LParen) {
                return Err(self.error(
                    self.tok.span,
                    "tuple variants are not supported; name the fields: `Circle { r: float }`",
                ));
            } else {
                None
            };
            variants.push(Variant {
                name: vname,
                fields,
                span: self.span_from(start),
            });
            if !self.eat(Punct::Comma)? {
                break;
            }
        }
        if !self.unclosed_before_item(open) {
            self.expect(Punct::RBrace)?;
        }
        Ok(EnumDecl {
            name,
            generics,
            variants,
        })
    }

    fn impl_decl(&mut self, head: ItemHead) -> PResult<Next> {
        self.advance()?; // impl
        let generics = self.generics()?;
        let target = match self.tok.kind {
            TokenKind::Ident(_) => self.name()?,
            _ => return Err(self.expected("a struct or enum name")),
        };
        let target_args = self.type_args()?;
        if self.is_kw(Keyword::For) {
            return Err(self.error(
                self.tok.span,
                "traits are not supported yet; write metamethods such as `fn __add` directly in `impl`",
            ));
        }
        let open = self.expect(Punct::LBrace)?.start;
        self.tasks.push(Task::Impl(Box::new(OpenImpl {
            head,
            decl: ImplDecl {
                generics,
                target,
                target_args,
                members: Vec::new(),
            },
            open,
            member_start: open,
        })));
        Ok(Next::Members)
    }

    /// The next member of the innermost `impl`, or its end.
    fn members(&mut self) -> PResult<Next> {
        let mut ends = self.is(Punct::RBrace);
        if self.recover && !ends && (self.tok.kind == TokenKind::Eof || self.item_at_line_start()) {
            let open = self.innermost_impl().open;
            let d = self.unclosed(open);
            self.recovered(d);
            ends = true;
        }
        if !ends {
            self.innermost_impl().member_start = self.tok.span.start;
            return self.member();
        }
        if !self.recover || self.is(Punct::RBrace) {
            self.expect(Punct::RBrace)?;
        }
        let Some(Task::Impl(i)) = self.tasks.pop() else {
            unreachable!("in an `impl`");
        };
        self.item_end(i.head, ItemKind::Impl(i.decl))
    }

    /// A `fn` or `const` in an `impl` block.
    fn member(&mut self) -> PResult<Next> {
        let head = self.item_head()?;
        match self.tok.kind {
            TokenKind::Keyword(Keyword::Fn) => {
                self.fn_decl(true, move |p, f| p.member_end(head, ItemKind::Fn(f)))
            }
            TokenKind::Keyword(Keyword::Const) => {
                self.advance()?;
                let name = self.member_name()?;
                self.const_rest(name, move |p, kind| p.member_end(head, kind))
            }
            _ => Err(self.expected("`fn` or `const` in `impl`")),
        }
    }

    fn member_end(&mut self, head: ItemHead, kind: ItemKind) -> PResult<Next> {
        let member = self.finish_item(head, kind);
        self.innermost_impl().decl.members.push(member);
        Ok(Next::Members)
    }

    /// After the error `d` in a member of the innermost `impl`: skips the rest of it.
    #[cold]
    fn broken_member(&mut self, d: Diagnostic) -> PResult<Next> {
        let start = self.innermost_impl().member_start;
        self.report_in(d, start);
        self.synchronize(start, true, Sync::Member);
        let head = ItemHead {
            start,
            docs: Vec::new(),
            is_pub: false,
        };
        self.member_end(head, ItemKind::Error)
    }

    fn use_decl(&mut self) -> PResult<UseDecl> {
        self.advance()?; // use
        // Path segments may be keywords (`use text::match as m;`), but a segment that becomes a
        // local's name needs `r#` or an `as` alias.
        let mut keyword_last = matches!(self.tok.kind, TokenKind::Keyword(_));
        let mut path = vec![self.member_name()?];
        let mut tail = UseTail::Module { alias: None };
        while self.eat(Punct::ColonColon)? {
            if self.is(Punct::LBrace) {
                self.advance()?;
                let mut members = Vec::new();
                while !self.is(Punct::RBrace) {
                    let keyword = matches!(self.tok.kind, TokenKind::Keyword(_));
                    let name = self.member_name()?;
                    let alias = if self.eat_kw(Keyword::As)? {
                        Some(self.name()?)
                    } else if keyword {
                        return Err(self.keyword_binding(name));
                    } else {
                        None
                    };
                    members.push((name, alias));
                    if !self.eat(Punct::Comma)? {
                        break;
                    }
                }
                self.expect(Punct::RBrace)?;
                tail = UseTail::Members(members);
                keyword_last = false;
                break;
            }
            keyword_last = matches!(self.tok.kind, TokenKind::Keyword(_));
            path.push(self.member_name()?);
        }
        if matches!(tail, UseTail::Module { .. }) && self.eat_kw(Keyword::As)? {
            tail = UseTail::Module {
                alias: Some(self.name()?),
            };
        } else if keyword_last {
            return Err(self.keyword_binding(*path.last().expect("a path segment")));
        }
        self.semi()?;
        Ok(UseDecl { path, tail })
    }

    // ---- types --------------------------------------------------------------------------------

    /// A type annotation; with `type_trees` off, only its span is kept and nothing is
    /// allocated.
    fn type_ann(&mut self) -> PResult<Type> {
        self.type_of(TypeCtx::ANY)
    }

    /// A function's result type: a type, `...T` (any number of `T`s), or a tuple whose last
    /// item may be `...T`, as in `(bool, ...any)`.
    fn result_type(&mut self) -> PResult<Type> {
        let dots = self.rest_dots()?;
        let result = dots.is_none();
        let t = self.type_of(TypeCtx {
            result,
            ..TypeCtx::ANY
        })?;
        Ok(self.rest_type(dots, t))
    }

    /// A type. The types around the current token are kept in `outer`, not on the native
    /// stack, so nesting is not limited by it.
    fn type_of(&mut self, ctx: TypeCtx) -> PResult<Type> {
        let mut outer: Vec<(TypeLevel, OpenType)> = Vec::new();
        let mut level = TypeLevel::new(self.tok.span.start, ctx);
        loop {
            let mut step = self.type_primary(level.ctx)?;
            loop {
                let t = match step {
                    TypeStep::Done(t) => t,
                    TypeStep::Open(open, ctx) => {
                        outer.push((level, open));
                        if self.tasks.len() + outer.len() > self.max_depth {
                            return Err(self.too_deep());
                        }
                        level = TypeLevel::new(self.tok.span.start, ctx);
                        break;
                    }
                };
                let t = self.optional_suffixes(t, outer.len())?;
                if level.ctx.unions && self.eat(Punct::Pipe)? {
                    self.push_member(level.members.get_or_insert_with(Vec::new), t);
                    level.ctx = TypeCtx::ANY;
                    break;
                }
                let t = match level.members.take() {
                    None => t,
                    Some(mut members) => {
                        self.push_member(&mut members, t);
                        self.make_type(level.start, || TypeKind::Union(members))
                    }
                };
                let Some((around, open)) = outer.pop() else {
                    return Ok(t);
                };
                level = around;
                step = self.type_part(open, t)?;
            }
        }
    }

    /// `...` before a type, if present: where it starts.
    fn rest_dots(&mut self) -> PResult<Option<u32>> {
        let start = self.tok.span.start;
        Ok(self.eat(Punct::DotDotDot)?.then_some(start))
    }

    /// `...T`, when `dots` says there was a `...`.
    fn rest_type(&self, dots: Option<u32>, t: Type) -> Type {
        match dots {
            Some(start) => self.make_type(start, || TypeKind::Rest(t)),
            None => t,
        }
    }

    /// `t` with any `?` suffixes, inside `depth` other types.
    fn optional_suffixes(&mut self, mut t: Type, mut depth: usize) -> PResult<Type> {
        let start = t.span.start;
        while self.eat(Punct::Question)? {
            depth += 1;
            if self.tasks.len() + depth > self.max_depth {
                return Err(self.too_deep());
            }
            t = self.make_type(start, || TypeKind::Optional(t));
        }
        Ok(t)
    }

    /// A type without suffixes, or its start when it holds other types.
    fn type_primary(&mut self, ctx: TypeCtx) -> PResult<TypeStep> {
        let start = self.tok.span.start;
        let kind = match self.tok.kind {
            TokenKind::Punct(Punct::LParen) => {
                self.advance()?;
                return self.type_items(TypeItems {
                    start,
                    items: Vec::new(),
                    count: 0,
                    trailing_comma: false,
                    result: ctx.result,
                    dots: None,
                });
            }
            TokenKind::Punct(Punct::LBracket) => {
                self.advance()?;
                return Ok(TypeStep::Open(OpenType::Array { start }, TypeCtx::ANY));
            }
            TokenKind::Punct(Punct::HashBrace) => {
                self.advance()?;
                if self.eat(Punct::LBracket)? {
                    return Ok(TypeStep::Open(OpenType::MapKey { start }, TypeCtx::ANY));
                }
                return self.record_fields(start, Vec::new());
            }
            TokenKind::Keyword(Keyword::Fn) => {
                self.advance()?;
                self.expect(Punct::LParen)?;
                return self.fn_type_params(OpenFnType {
                    start,
                    unions: ctx.unions,
                    params: Vec::new(),
                    rest: None,
                });
            }
            TokenKind::Keyword(Keyword::Nil) => {
                self.advance()?;
                TypeKind::Nil
            }
            TokenKind::Keyword(Keyword::SelfType) => {
                self.advance()?;
                TypeKind::SelfType
            }
            TokenKind::Ident(_) => {
                let first = self.name()?;
                let mut segments = Vec::new();
                if self.type_trees {
                    segments.push(first);
                }
                while self.eat(Punct::ColonColon)? {
                    let seg = self.member_name()?;
                    if self.type_trees {
                        segments.push(seg);
                    }
                }
                if self.eat(Punct::Lt)? {
                    return self.path_args(start, segments, Vec::new());
                }
                let args = Vec::new();
                TypeKind::Path { segments, args }
            }
            _ => return Err(self.expected("a type")),
        };
        Ok(self.type_done(start, || kind))
    }

    /// Goes on with `open`, whose part `t` is parsed.
    fn type_part(&mut self, open: OpenType, t: Type) -> PResult<TypeStep> {
        match open {
            OpenType::Items(mut open) => {
                let rest = open.dots.is_some();
                let t = self.rest_type(open.dots.take(), t);
                self.push_type(&mut open.items, t);
                open.count += 1;
                open.trailing_comma = self.eat(Punct::Comma)?;
                if open.trailing_comma && !rest {
                    return self.type_items(open);
                }
                self.type_items_end(open)
            }
            OpenType::Array { start } => {
                self.expect(Punct::RBracket)?;
                Ok(self.type_done(start, || TypeKind::Array(t)))
            }
            OpenType::MapKey { start } => {
                self.expect(Punct::RBracket)?;
                self.expect(Punct::Colon)?;
                let open = OpenType::MapValue { start, key: t };
                Ok(TypeStep::Open(open, TypeCtx::ANY))
            }
            OpenType::MapValue { start, key } => {
                self.expect(Punct::RBrace)?;
                Ok(self.type_done(start, || TypeKind::Map { key, value: t }))
            }
            OpenType::Record {
                start,
                mut fields,
                name,
            } => {
                if self.type_trees {
                    fields.push(RecordField { name, ty: t });
                }
                if self.eat(Punct::Comma)? {
                    return self.record_fields(start, fields);
                }
                self.record_end(start, fields)
            }
            OpenType::PathArgs {
                start,
                segments,
                mut args,
            } => {
                self.push_type(&mut args, t);
                if self.eat(Punct::Comma)? {
                    return self.path_args(start, segments, args);
                }
                self.path_args_end(start, segments, args)
            }
            OpenType::FnParam(mut f) => {
                self.push_type(&mut f.params, t);
                if self.eat(Punct::Comma)? {
                    return self.fn_type_params(f);
                }
                self.fn_type_result(f)
            }
            OpenType::FnRest(mut f) => {
                f.rest = Some(t);
                self.fn_type_result(f)
            }
            OpenType::FnResult(f, dots) => {
                let ret = Some(self.rest_type(dots, t));
                Ok(self.fn_type_end(f, ret))
            }
        }
    }

    /// The next of the types in parentheses, or their end.
    fn type_items(&mut self, mut open: TypeItems) -> PResult<TypeStep> {
        if self.is(Punct::RParen) {
            return self.type_items_end(open);
        }
        if open.result {
            // `(A, ...B)`: the rest is last.
            open.dots = self.rest_dots()?;
        }
        Ok(TypeStep::Open(OpenType::Items(open), TypeCtx::ANY))
    }

    fn type_items_end(&mut self, mut open: TypeItems) -> PResult<TypeStep> {
        self.expect(Punct::RParen)?;
        if open.count == 1 && !open.trailing_comma {
            // `(T)` groups, as in `(string | number)?`.
            let inner = open.items.pop();
            return Ok(TypeStep::Done(Type {
                span: self.span_from(open.start),
                kind: inner.and_then(|mut t| t.kind.take()),
            }));
        }
        Ok(self.type_done(open.start, || TypeKind::Tuple(open.items)))
    }

    /// The next field of a record type, or its end.
    fn record_fields(&mut self, start: u32, fields: Vec<RecordField>) -> PResult<TypeStep> {
        if self.is(Punct::RBrace) {
            return self.record_end(start, fields);
        }
        let name = match self.tok.kind {
            TokenKind::Str(sym) => {
                let span = self.tok.span;
                self.advance()?;
                Name { sym, span }
            }
            _ => self.member_name()?,
        };
        self.expect(Punct::Colon)?;
        let open = OpenType::Record {
            start,
            fields,
            name,
        };
        Ok(TypeStep::Open(open, TypeCtx::ANY))
    }

    fn record_end(&mut self, start: u32, fields: Vec<RecordField>) -> PResult<TypeStep> {
        self.expect(Punct::RBrace)?;
        Ok(self.type_done(start, || TypeKind::Record(fields)))
    }

    /// The next generic argument of a path, or their end.
    fn path_args(&mut self, start: u32, segments: Vec<Name>, args: Vec<Type>) -> PResult<TypeStep> {
        if self.is(Punct::Gt) || self.is(Punct::Shr) {
            return self.path_args_end(start, segments, args);
        }
        let open = OpenType::PathArgs {
            start,
            segments,
            args,
        };
        Ok(TypeStep::Open(open, TypeCtx::ANY))
    }

    fn path_args_end(
        &mut self,
        start: u32,
        segments: Vec<Name>,
        args: Vec<Type>,
    ) -> PResult<TypeStep> {
        self.expect_gt()?;
        Ok(self.type_done(start, || TypeKind::Path { segments, args }))
    }

    /// The next parameter of a function type, or what follows them.
    fn fn_type_params(&mut self, f: OpenFnType) -> PResult<TypeStep> {
        if self.is(Punct::RParen) {
            return self.fn_type_result(f);
        }
        let open = match self.eat(Punct::DotDotDot)? {
            true => OpenType::FnRest(f),
            false => OpenType::FnParam(f),
        };
        Ok(TypeStep::Open(open, TypeCtx::ANY))
    }

    /// `) [-> R]` of a function type.
    fn fn_type_result(&mut self, f: OpenFnType) -> PResult<TypeStep> {
        self.expect(Punct::RParen)?;
        if !self.eat(Punct::Arrow)? {
            return Ok(self.fn_type_end(f, None));
        }
        let dots = self.rest_dots()?;
        let ctx = match dots {
            Some(_) => TypeCtx::ANY,
            None => TypeCtx {
                unions: f.unions,
                result: true,
            },
        };
        Ok(TypeStep::Open(OpenType::FnResult(f, dots), ctx))
    }

    fn fn_type_end(&self, f: OpenFnType, ret: Option<Type>) -> TypeStep {
        self.type_done(f.start, || TypeKind::Fn {
            params: f.params,
            rest: f.rest,
            ret,
        })
    }

    fn type_done(&self, start: u32, kind: impl FnOnce() -> TypeKind) -> TypeStep {
        TypeStep::Done(self.make_type(start, kind))
    }

    /// `<A, B>` generic arguments, if present.
    fn type_args(&mut self) -> PResult<Vec<Type>> {
        let mut args = Vec::new();
        if self.eat(Punct::Lt)? {
            while !self.is(Punct::Gt) && !self.is(Punct::Shr) {
                let t = self.type_ann()?;
                self.push_type(&mut args, t);
                if !self.eat(Punct::Comma)? {
                    break;
                }
            }
            self.expect_gt()?;
        }
        Ok(args)
    }

    /// A type spanning from `start` to here, with a tree only when asked for.
    fn make_type(&self, start: u32, kind: impl FnOnce() -> TypeKind) -> Type {
        Type {
            span: self.span_from(start),
            kind: self.type_trees.then(|| Box::new(kind())),
        }
    }

    /// Collects a child type, unless trees are off (so nothing is allocated).
    fn push_type(&self, list: &mut Vec<Type>, t: Type) {
        if self.type_trees {
            list.push(t);
        }
    }

    /// Adds a union member, flattening a (parenthesised) union into its members.
    fn push_member(&self, members: &mut Vec<Type>, t: Type) {
        match t.kind {
            Some(kind) if matches!(*kind, TypeKind::Union(_)) => {
                let TypeKind::Union(inner) = *kind else {
                    unreachable!()
                };
                members.extend(inner);
            }
            kind => self.push_type(members, Type { span: t.span, kind }),
        }
    }

    // ---- patterns -----------------------------------------------------------------------------

    /// A pattern. The patterns around the current token are kept in `outer`, not on the native
    /// stack, so nesting is not limited by it.
    fn pattern(&mut self) -> PResult<Pat> {
        let mut outer: Vec<(PatLevel, OpenPat)> = Vec::new();
        let mut level = self.pat_level()?;
        loop {
            let mut step = self.pat_primary()?;
            loop {
                let pat = match step {
                    PatStep::Done(pat) => pat,
                    PatStep::Open(open) => {
                        outer.push((level, open));
                        if self.tasks.len() + outer.len() > self.max_depth {
                            return Err(self.too_deep());
                        }
                        level = self.pat_level()?;
                        break;
                    }
                };
                if self.eat(Punct::Pipe)? {
                    level.alts.push(pat);
                    break;
                }
                let pat = if level.alts.is_empty() {
                    pat
                } else {
                    level.alts.push(pat);
                    Pat {
                        kind: PatKind::Or(level.alts),
                        span: self.span_from(level.start),
                    }
                };
                let Some((around, open)) = outer.pop() else {
                    return Ok(pat);
                };
                level = around;
                step = self.pat_part(open, pat)?;
            }
        }
    }

    /// The start of a pattern: an optional `|`.
    fn pat_level(&mut self) -> PResult<PatLevel> {
        let start = self.tok.span.start;
        self.eat(Punct::Pipe)?;
        Ok(PatLevel {
            start,
            alts: Vec::new(),
        })
    }

    /// One alternative of a pattern, or its start when it holds other patterns.
    fn pat_primary(&mut self) -> PResult<PatStep> {
        let start = self.tok.span.start;
        let kind = match self.tok.kind {
            TokenKind::Ident(s) if s == self.sym_underscore => {
                self.advance()?;
                PatKind::Wild
            }
            TokenKind::Keyword(Keyword::Mut) => {
                self.advance()?;
                let name = self.name()?;
                PatKind::Bind {
                    name,
                    mutable: true,
                }
            }
            TokenKind::Ident(_) | TokenKind::Keyword(Keyword::SelfType) => {
                let path = self.path_expr()?;
                if self.eat(Punct::LBrace)? {
                    return self.pat_fields(OpenStructPat {
                        start,
                        path,
                        fields: Vec::new(),
                    });
                }
                match path.kind {
                    ExprKind::Name(sym) => PatKind::Bind {
                        name: Name {
                            sym,
                            span: path.span,
                        },
                        mutable: false,
                    },
                    _ => PatKind::Path(path),
                }
            }
            TokenKind::Punct(Punct::LParen) => {
                self.advance()?;
                return self.pat_items(start, Vec::new());
            }
            _ => {
                let lit = self.literal_pattern()?;
                if self.is(Punct::DotDotEq) || self.is(Punct::DotDot) {
                    let inclusive = self.is(Punct::DotDotEq);
                    self.advance()?;
                    let end = self.literal_pattern()?;
                    PatKind::Range {
                        start: lit,
                        end,
                        inclusive,
                    }
                } else {
                    PatKind::Lit(lit)
                }
            }
        };
        Ok(self.pat_done(start, kind))
    }

    /// Goes on with `open`, whose part `pat` is parsed.
    fn pat_part(&mut self, open: OpenPat, pat: Pat) -> PResult<PatStep> {
        match open {
            OpenPat::Items { start, mut items } => {
                items.push(pat);
                if self.eat(Punct::Comma)? {
                    return self.pat_items(start, items);
                }
                self.pat_items_end(start, items)
            }
            OpenPat::Field(mut open, name) => {
                let pat = Some(pat);
                open.fields.push(FieldPat { name, pat });
                if self.eat(Punct::Comma)? {
                    return self.pat_fields(open);
                }
                self.pat_fields_end(open, false)
            }
        }
    }

    /// The next of the patterns in parentheses, or their end.
    fn pat_items(&mut self, start: u32, items: Vec<Pat>) -> PResult<PatStep> {
        if self.is(Punct::RParen) {
            return self.pat_items_end(start, items);
        }
        Ok(PatStep::Open(OpenPat::Items { start, items }))
    }

    fn pat_items_end(&mut self, start: u32, mut items: Vec<Pat>) -> PResult<PatStep> {
        self.expect(Punct::RParen)?;
        if items.len() == 1 {
            return Ok(PatStep::Done(items.pop().expect("one pattern")));
        }
        Ok(self.pat_done(start, PatKind::Tuple(items)))
    }

    /// The fields of a struct pattern up to the next one with a pattern, or its end.
    fn pat_fields(&mut self, mut open: OpenStructPat) -> PResult<PatStep> {
        while !self.is(Punct::RBrace) {
            if self.eat(Punct::DotDot)? {
                return self.pat_fields_end(open, true);
            }
            let keyword = matches!(self.tok.kind, TokenKind::Keyword(_));
            let name = self.member_name()?;
            if self.eat(Punct::Colon)? {
                return Ok(PatStep::Open(OpenPat::Field(open, name)));
            }
            if keyword {
                return Err(self.keyword_binding(name));
            }
            open.fields.push(FieldPat { name, pat: None });
            if !self.eat(Punct::Comma)? {
                break;
            }
        }
        self.pat_fields_end(open, false)
    }

    fn pat_fields_end(&mut self, open: OpenStructPat, rest: bool) -> PResult<PatStep> {
        self.expect(Punct::RBrace)?;
        let kind = PatKind::Struct {
            path: open.path,
            fields: open.fields,
            rest,
        };
        Ok(self.pat_done(open.start, kind))
    }

    fn pat_done(&self, start: u32, kind: PatKind) -> PatStep {
        let span = self.span_from(start);
        PatStep::Done(Pat { kind, span })
    }

    fn literal_pattern(&mut self) -> PResult<Expr> {
        let start = self.tok.span.start;
        let neg = self.eat(Punct::Minus)?;
        let kind = match self.tok.kind {
            TokenKind::Int(v) => ExprKind::Int(if neg { v.wrapping_neg() } else { v }),
            TokenKind::Float(v) => ExprKind::Float(if neg { -v } else { v }),
            TokenKind::Str(s) if !neg => ExprKind::Str(s),
            TokenKind::Keyword(Keyword::Nil) if !neg => ExprKind::Nil,
            TokenKind::Keyword(Keyword::True) if !neg => ExprKind::True,
            TokenKind::Keyword(Keyword::False) if !neg => ExprKind::False,
            TokenKind::Keyword(k) if !neg && k != Keyword::SelfValue => {
                let mut d = self.expected("a pattern");
                d.message += &format!("; write `r#{0}` to use `{0}` as a name", k.as_str());
                return Err(d);
            }
            _ => return Err(self.expected("a pattern")),
        };
        self.advance()?;
        Ok(Expr {
            kind,
            span: self.span_from(start),
        })
    }

    /// `Name`, `Self` or `a::b::c` (for patterns and struct literals).
    fn path_expr(&mut self) -> PResult<Expr> {
        let start = self.tok.span.start;
        let mut e = match self.tok.kind {
            TokenKind::Keyword(Keyword::SelfType) => {
                self.advance()?;
                Expr {
                    kind: ExprKind::SelfType,
                    span: self.span_from(start),
                }
            }
            _ => {
                let n = self.name()?;
                Expr {
                    kind: ExprKind::Name(n.sym),
                    span: n.span,
                }
            }
        };
        while self.eat(Punct::ColonColon)? {
            let name = self.member_name()?;
            e = Expr {
                kind: ExprKind::Path {
                    base: Box::new(e),
                    name,
                },
                span: self.span_from(start),
            };
        }
        Ok(e)
    }

    // ---- expressions --------------------------------------------------------------------------

    /// An expression, including a trailing range (`a..b`).
    fn expr(
        &mut self,
        then: impl FnOnce(&mut Self, Expr) -> PResult<Next> + 'static,
    ) -> PResult<Next> {
        self.expr_ctx(Ctx::Normal, then)
    }

    fn expr_ctx(
        &mut self,
        ctx: Ctx,
        then: impl FnOnce(&mut Self, Expr) -> PResult<Next> + 'static,
    ) -> PResult<Next> {
        self.then(then);
        Ok(Next::Expr(ctx))
    }

    /// The expressions up to `close`, separated by commas.
    fn list(
        &mut self,
        close: Punct,
        then: impl FnOnce(&mut Self, Items) -> PResult<Next> + 'static,
    ) -> PResult<Next> {
        let items = Vec::new();
        if self.eat(close)? {
            let trailing_comma = false;
            return then(
                self,
                Items {
                    items,
                    trailing_comma,
                },
            );
        }
        let then = Box::new(then);
        self.tasks.push(Task::List { items, close, then });
        Ok(Next::Expr(Ctx::Normal))
    }

    fn binop(&self) -> Option<BinOp> {
        let TokenKind::Punct(p) = self.tok.kind else {
            return None;
        };
        Some(match p {
            Punct::PipePipe => BinOp::Or,
            Punct::AmpAmp => BinOp::And,
            Punct::EqEq => BinOp::Eq,
            Punct::NotEq => BinOp::Ne,
            Punct::Lt => BinOp::Lt,
            Punct::Le => BinOp::Le,
            Punct::Gt => BinOp::Gt,
            Punct::Ge => BinOp::Ge,
            Punct::Pipe => BinOp::BOr,
            Punct::Caret => BinOp::BXor,
            Punct::Amp => BinOp::BAnd,
            Punct::Shl => BinOp::Shl,
            Punct::Shr => BinOp::Shr,
            Punct::Plus => BinOp::Add,
            Punct::Minus => BinOp::Sub,
            Punct::Tilde => BinOp::Concat,
            Punct::Star => BinOp::Mul,
            Punct::Slash => BinOp::Div,
            Punct::Backslash => BinOp::IDiv,
            Punct::Percent => BinOp::Mod,
            Punct::StarStar => BinOp::Pow,
            _ => return None,
        })
    }

    /// Operators that bind at least as tightly as `min_bp`, from the first operand on, and a
    /// range operator if one may follow (`range`).
    fn level(&mut self, min_bp: u8, ctx: Ctx, range: bool) -> PResult<Next> {
        self.tasks.push(Task::Operators(Level {
            start: self.tok.span.start,
            min_bp,
            last_cmp: None,
            ctx,
            range,
        }));
        self.operand(ctx)
    }

    /// The operators of `level` after `lhs`, up to the next one that needs an operand.
    fn operators(&mut self, mut level: Level, mut lhs: Expr) -> PResult<Next> {
        while self.is_kw(Keyword::As) && AS_POWER >= level.min_bp {
            lhs = self.cast(lhs, level.start)?;
        }
        match self.binop() {
            Some(op) if op.binding_power().0 >= level.min_bp && !self.is_kw(Keyword::As) => {
                if op.is_comparison() {
                    if let Some(prev) = level.last_cmp {
                        return Err(self.chained_comparison(op, prev));
                    }
                    level.last_cmp = Some(op);
                }
                let op_at = self.tok.span.start;
                self.advance()?;
                self.tasks.push(Task::Rhs {
                    level,
                    lhs: Box::new(lhs),
                    op,
                    op_at,
                });
                Ok(Next::Binary(op.binding_power().1, level.ctx))
            }
            _ if level.range && (self.is(Punct::DotDot) || self.is(Punct::DotDotEq)) => {
                self.range(level, lhs)
            }
            _ => Ok(Next::Give(lhs)),
        }
    }

    /// `lhs..end` or `lhs..=end`, at the operator.
    fn range(&mut self, level: Level, lhs: Expr) -> PResult<Next> {
        let inclusive = self.is(Punct::DotDotEq);
        self.advance()?;
        self.then(move |p, end| {
            let kind = ExprKind::Range {
                start: Box::new(lhs),
                end: Box::new(end),
                inclusive,
            };
            p.give_expr(level.start, kind)
        });
        Ok(Next::Binary(0, level.ctx))
    }

    /// The expression being parsed is `kind`, from `start` to here.
    fn give_expr(&mut self, start: u32, kind: ExprKind) -> PResult<Next> {
        let span = self.span_from(start);
        Ok(Next::Give(Expr { kind, span }))
    }

    #[cold]
    fn chained_comparison(&self, op: BinOp, prev: BinOp) -> Diagnostic {
        self.error(
            self.tok.span,
            format!(
                "comparison operators cannot be chained: `{}` after `{}`; use `&&`",
                op.as_str(),
                prev.as_str()
            ),
        )
    }

    /// `lhs as T` or `lhs as? T`, at `as`.
    #[inline(never)]
    fn cast(&mut self, lhs: Expr, start: u32) -> PResult<Expr> {
        // `|` after the type is the operator: `x as int | 1`.
        self.advance()?;
        // `as?`: nil when the value isn't of the type.
        let optional = self.eat(Punct::Question)?;
        // The cast runs, so its target's tree is always built.
        let trees = std::mem::replace(&mut self.type_trees, true);
        let ty = self.type_of(TypeCtx {
            unions: false,
            ..TypeCtx::ANY
        });
        self.type_trees = trees;
        Ok(Expr {
            kind: ExprKind::As {
                expr: Box::new(lhs),
                ty: ty?,
                optional,
            },
            span: self.span_from(start),
        })
    }

    /// An operand with its prefix operators and suffixes.
    fn operand(&mut self, ctx: Ctx) -> PResult<Next> {
        let start = self.tok.span.start;
        let op = match self.tok.kind {
            TokenKind::Punct(Punct::Minus) => UnOp::Neg,
            TokenKind::Punct(Punct::Bang) => UnOp::Not,
            TokenKind::Punct(Punct::Hash) => UnOp::Len,
            TokenKind::Punct(Punct::Tilde) => UnOp::BNot,
            TokenKind::Punct(Punct::DotDotDot) => {
                self.advance()?;
                self.then(move |p, e| p.give_expr(start, ExprKind::Spread(Box::new(e))));
                return Ok(Next::Operand(ctx));
            }
            _ if self.starts_atom() => return self.atom(ctx),
            _ => {
                self.tasks.push(Task::Suffixes(ctx));
                return self.primary();
            }
        };
        self.advance()?;
        self.then(move |p, e| {
            let expr = Box::new(e);
            p.give_expr(start, ExprKind::Unary { op, expr })
        });
        Ok(Next::Binary(UNARY_POWER, ctx))
    }

    /// Field and method accesses, paths, calls, indexing and `?` after `e`.
    fn suffixes(&mut self, mut e: Expr, ctx: Ctx) -> PResult<Next> {
        loop {
            let start = e.span.start;
            let kind = match self.tok.kind {
                TokenKind::Punct(Punct::Dot) => {
                    self.advance()?;
                    let name = self.member_name()?;
                    let obj = Box::new(e);
                    if self.is(Punct::LParen) {
                        return self.call(start, ctx, move |args, args_at| ExprKind::MethodCall {
                            obj,
                            name,
                            args,
                            args_at,
                        });
                    }
                    ExprKind::Field { obj, name }
                }
                TokenKind::Punct(Punct::ColonColon) => {
                    self.advance()?;
                    if self.is(Punct::Lt) {
                        return Err(self.error(
                            self.tok.span,
                            "generic arguments are only allowed in type annotations",
                        ));
                    }
                    let name = self.member_name()?;
                    let base = Box::new(e);
                    ExprKind::Path { base, name }
                }
                TokenKind::Punct(Punct::LParen) => {
                    let callee = Box::new(e);
                    return self.call(start, ctx, move |args, args_at| ExprKind::Call {
                        callee,
                        args,
                        args_at,
                    });
                }
                TokenKind::Punct(Punct::LBracket) => return self.index_suffix(e, ctx),
                TokenKind::Punct(Punct::Question) => {
                    self.advance()?;
                    ExprKind::Try(Box::new(e))
                }
                _ => return Ok(Next::Give(e)),
            };
            let span = self.span_from(start);
            e = Expr { kind, span };
            if self.is(Punct::LBrace)
                && ctx == Ctx::Normal
                && matches!(e.kind, ExprKind::Path { .. })
            {
                return self.struct_lit(e);
            }
        }
    }

    /// A call's arguments, at `(`, and the suffixes after it.
    fn call(
        &mut self,
        start: u32,
        ctx: Ctx,
        kind: impl FnOnce(Vec<Expr>, u32) -> ExprKind + 'static,
    ) -> PResult<Next> {
        let args_at = self.tok.span.start;
        self.advance()?;
        self.list(Punct::RParen, move |p, args| {
            let kind = kind(args.items, args_at);
            let span = p.span_from(start);
            Ok(Next::Suffixes(Expr { kind, span }, ctx))
        })
    }

    /// `e[key]`, at `[`, and the suffixes after it.
    fn index_suffix(&mut self, e: Expr, ctx: Ctx) -> PResult<Next> {
        self.advance()?;
        self.expr(move |p, key| {
            p.expect(Punct::RBracket)?;
            let span = p.span_from(e.span.start);
            let kind = ExprKind::Index {
                obj: Box::new(e),
                key: Box::new(key),
            };
            Ok(Next::Suffixes(Expr { kind, span }, ctx))
        })
    }

    /// `path { field: value, ... }`, at `{`, and the suffixes after it.
    fn struct_lit(&mut self, path: Expr) -> PResult<Next> {
        self.advance()?;
        self.struct_fields(path, Vec::new())
    }

    /// The fields of a struct literal up to the next one with a value, or its end.
    fn struct_fields(&mut self, path: Expr, mut fields: Vec<FieldInit>) -> PResult<Next> {
        while !self.is(Punct::RBrace) {
            let keyword = matches!(self.tok.kind, TokenKind::Keyword(_));
            let name = self.member_name()?;
            if self.eat(Punct::Colon)? {
                return self.expr(move |p, value| {
                    let value = Some(value);
                    fields.push(FieldInit { name, value });
                    if p.eat(Punct::Comma)? {
                        return p.struct_fields(path, fields);
                    }
                    p.struct_lit_end(path, fields)
                });
            }
            if keyword {
                return Err(self.keyword_binding(name));
            }
            fields.push(FieldInit { name, value: None });
            if !self.eat(Punct::Comma)? {
                break;
            }
        }
        self.struct_lit_end(path, fields)
    }

    fn struct_lit_end(&mut self, path: Expr, fields: Vec<FieldInit>) -> PResult<Next> {
        self.expect(Punct::RBrace)?;
        let span = self.span_from(path.span.start);
        let path = Box::new(path);
        let kind = ExprKind::StructLit { path, fields };
        Ok(Next::Suffixes(Expr { kind, span }, Ctx::Normal))
    }

    /// Whether the current token doesn't start one of the constructs of [`Self::primary`].
    fn starts_atom(&self) -> bool {
        !matches!(
            self.tok.kind,
            TokenKind::Punct(
                Punct::LParen
                    | Punct::LBracket
                    | Punct::LBrace
                    | Punct::HashBrace
                    | Punct::Pipe
                    | Punct::PipePipe
            ) | TokenKind::Keyword(
                Keyword::If
                    | Keyword::Match
                    | Keyword::Loop
                    | Keyword::While
                    | Keyword::For
                    | Keyword::Return
                    | Keyword::Break
                    | Keyword::Continue
            ) | TokenKind::Label(_)
                | TokenKind::Template(_)
        )
    }

    /// An operand that holds other expressions or blocks, without suffixes.
    fn primary(&mut self) -> PResult<Next> {
        match self.tok.kind {
            TokenKind::Punct(Punct::LParen) => self.paren_expr(),
            TokenKind::Punct(Punct::LBracket) => {
                let start = self.tok.span.start;
                self.advance()?;
                self.list(Punct::RBracket, move |p, list| {
                    p.give_expr(start, ExprKind::Array(list.items))
                })
            }
            TokenKind::Punct(Punct::HashBrace) => {
                let start = self.tok.span.start;
                self.advance()?;
                self.map_entries(start, Vec::new())
            }
            TokenKind::Punct(Punct::Pipe | Punct::PipePipe) => self.closure(),
            TokenKind::Keyword(Keyword::If) => self.if_arm(Vec::new()),
            TokenKind::Keyword(Keyword::Match) => self.match_expr(),
            TokenKind::Keyword(Keyword::Loop | Keyword::While | Keyword::For) => {
                self.loop_expr(None)
            }
            TokenKind::Label(_) => self.labeled_loop(),
            TokenKind::Keyword(Keyword::Return | Keyword::Break | Keyword::Continue) => {
                self.jump_expr()
            }
            TokenKind::Template(i) => {
                let t = self.lx.take_template(i);
                self.advance()?;
                self.template(Box::new(OpenTemplate {
                    span: t.span,
                    pieces: Vec::with_capacity(t.parts.len()),
                    parts: t.parts.into_iter(),
                    hole: None,
                }))
            }
            // A block used as an expression.
            _ => self.block(|_, block| Ok(Next::Give(block_expr(block)))),
        }
    }

    /// A literal, a name, `self` or `Self`, or a struct literal, and the suffixes after it; or
    /// the error for a token that can't start an expression.
    fn atom(&mut self, ctx: Ctx) -> PResult<Next> {
        let span = self.tok.span;
        let kind = match self.tok.kind {
            TokenKind::Int(v) => ExprKind::Int(v),
            TokenKind::Float(v) => ExprKind::Float(v),
            TokenKind::Str(s) => ExprKind::Str(s),
            TokenKind::Keyword(Keyword::Nil) => ExprKind::Nil,
            TokenKind::Keyword(Keyword::True) => ExprKind::True,
            TokenKind::Keyword(Keyword::False) => ExprKind::False,
            TokenKind::Keyword(Keyword::SelfValue) => ExprKind::SelfValue,
            TokenKind::Keyword(Keyword::SelfType) => ExprKind::SelfType,
            TokenKind::Ident(sym) if sym == self.sym_underscore => {
                return Err(self.error(span, "`_` can only be used in patterns and parameters"));
            }
            TokenKind::Ident(sym) => ExprKind::Name(sym),
            TokenKind::Keyword(Keyword::Let) => {
                return Err(self.error(
                    span,
                    "`let` is a statement; it can't be used as an expression",
                ));
            }
            TokenKind::Eof
            | TokenKind::Punct(
                Punct::Semi | Punct::Comma | Punct::RParen | Punct::RBracket | Punct::RBrace,
            ) if self.recover => {
                // A missing expression, as in `let x = ;`: what's around it still parses.
                let d = self.expected("an expression");
                self.recovered(d);
                let kind = ExprKind::Error;
                let span = Span::new(span.start, span.start);
                return Ok(Next::Suffixes(Expr { kind, span }, ctx));
            }
            _ => return Err(self.expected("an expression")),
        };
        self.advance()?;
        let named = matches!(kind, ExprKind::Name(_) | ExprKind::SelfType);
        let e = Expr { kind, span };
        if named && self.is(Punct::LBrace) && ctx == Ctx::Normal {
            return self.struct_lit(e);
        }
        self.suffixes(e, ctx)
    }

    /// `(e)`, or a tuple `(a, b)` / `(a,)`.
    fn paren_expr(&mut self) -> PResult<Next> {
        let start = self.tok.span.start;
        self.advance()?;
        self.list(Punct::RParen, move |p, mut list| {
            let kind = match list.items.len() {
                0 => return Err(p.error(p.span_from(start), "`()` is not a value; use `nil`")),
                1 if !list.trailing_comma => {
                    ExprKind::Paren(Box::new(list.items.pop().expect("one item")))
                }
                _ => ExprKind::Tuple(list.items),
            };
            p.give_expr(start, kind)
        })
    }

    /// `'label: loop`, `'label: while ...` or `'label: for ...`.
    fn labeled_loop(&mut self) -> PResult<Next> {
        let label = self.loop_label()?;
        self.expect(Punct::Colon)?;
        if !matches!(
            self.tok.kind,
            TokenKind::Keyword(Keyword::Loop | Keyword::While | Keyword::For)
        ) {
            return Err(self.expected("`loop`, `while` or `for` after a label"));
        }
        self.loop_expr(label)
    }

    /// `return [value]`, `break ['label] [value]` or `continue ['label]`.
    fn jump_expr(&mut self) -> PResult<Next> {
        let start = self.tok.span.start;
        let kw = self.tok.kind;
        self.advance()?;
        match kw {
            TokenKind::Keyword(Keyword::Return) => {
                self.opt_value(move |p, value| p.give_expr(start, ExprKind::Return(value)))
            }
            TokenKind::Keyword(Keyword::Break) => {
                let label = self.loop_label()?;
                self.opt_value(move |p, value| p.give_expr(start, ExprKind::Break { label, value }))
            }
            _ => {
                let label = self.loop_label()?;
                self.give_expr(start, ExprKind::Continue { label })
            }
        }
    }

    /// The value of a `return` or `break`, if one follows.
    fn opt_value(
        &mut self,
        then: impl FnOnce(&mut Self, Option<Box<Expr>>) -> PResult<Next> + 'static,
    ) -> PResult<Next> {
        if self.starts_expr() {
            return self.expr(move |p, value| then(p, Some(Box::new(value))));
        }
        then(self, None)
    }

    fn loop_label(&mut self) -> PResult<Option<Name>> {
        if let TokenKind::Label(sym) = self.tok.kind {
            let span = self.tok.span;
            self.advance()?;
            return Ok(Some(Name { sym, span }));
        }
        Ok(None)
    }

    /// Whether the current token can start an expression (for `return` and `break` values).
    fn starts_expr(&self) -> bool {
        match self.tok.kind {
            TokenKind::Eof => false,
            TokenKind::Punct(p) => matches!(
                p,
                Punct::LParen
                    | Punct::LBracket
                    | Punct::LBrace
                    | Punct::HashBrace
                    | Punct::Minus
                    | Punct::Bang
                    | Punct::Hash
                    | Punct::Tilde
                    | Punct::Pipe
                    | Punct::PipePipe
                    | Punct::DotDotDot
            ),
            TokenKind::Keyword(k) => !matches!(k, Keyword::Else | Keyword::As | Keyword::In),
            _ => true,
        }
    }

    /// The pieces of a template up to its next hole, or its end.
    fn template(&mut self, mut t: Box<OpenTemplate>) -> PResult<Next> {
        while let Some(part) = t.parts.next() {
            let (span, spec) = match part {
                TemplatePart::Text(text) => {
                    t.pieces.push(TemplatePiece::Text(text));
                    continue;
                }
                TemplatePart::Hole { expr, spec } => (expr, spec),
            };
            // The hole's source range is parsed as an expression of its own; then parsing
            // resumes after the template, whether or not the hole parsed.
            t.hole = Some(OpenHole {
                span,
                spec: spec.map(|s| FormatSpec {
                    text: s.text,
                    span: s.span,
                }),
                tok: self.tok,
                ahead: self.ahead.take(),
                prev_end: self.prev_end,
                lexer: self.lx.enter(span),
            });
            self.tasks.push(Task::Template(t));
            self.advance()?;
            let source = &self.lx.src()[span.start as usize..span.end as usize];
            if source.iter().all(u8::is_ascii_whitespace) {
                return Err(self.error(
                    span,
                    "empty `{}` in template; write `{{}}` for literal braces",
                ));
            }
            return Ok(Next::Expr(Ctx::Normal));
        }
        let kind = ExprKind::Template(t.pieces);
        Ok(Next::Give(Expr { kind, span: t.span }))
    }

    /// Ends the hole of `t` being parsed, whose expression is `parsed`.
    fn hole_end(&mut self, mut t: Box<OpenTemplate>, parsed: PResult<Expr>) -> PResult<Next> {
        let parsed = match parsed {
            Ok(_) if self.tok.kind != TokenKind::Eof => {
                Err(self.expected("`}` to end the template hole"))
            }
            parsed => parsed,
        };
        let hole = t.hole.take().expect("a hole being parsed");
        self.lx.restore(hole.lexer);
        self.tok = hole.tok;
        self.ahead = hole.ahead;
        self.prev_end = hole.prev_end;
        let expr = match parsed {
            Ok(e) => e,
            Err(d) if self.recover => {
                self.recovered(d);
                Expr {
                    kind: ExprKind::Error,
                    span: hole.span,
                }
            }
            Err(d) => return Err(d),
        };
        let spec = hole.spec;
        t.pieces.push(TemplatePiece::Hole { expr, spec });
        self.template(t)
    }

    /// The next entry of a map literal, or its end.
    fn map_entries(&mut self, start: u32, entries: Vec<MapEntry>) -> PResult<Next> {
        if self.is(Punct::RBrace) {
            return self.map_end(start, entries);
        }
        let kind = self.tok.kind;
        let span = self.tok.span;
        let key = match kind {
            TokenKind::Ident(sym) | TokenKind::Str(sym)
                if self.peek()? == TokenKind::Punct(Punct::Colon) =>
            {
                self.advance()?;
                sym
            }
            TokenKind::Keyword(_) if self.peek()? == TokenKind::Punct(Punct::Colon) => {
                self.member_name()?.sym
            }
            // A keyword key (`struct: 1`) cut off before its `:`: more input may follow.
            TokenKind::Keyword(_) if self.peek()? == TokenKind::Eof && self.lx.at_source_end() => {
                let d = self.error(span, "expected `:` after the key");
                return Err(d.at_eof());
            }
            _ => return self.expr(move |p, e| p.map_entry(start, entries, e)),
        };
        self.advance()?; // :
        self.expr(move |p, value| {
            p.map_entry_end(start, entries, MapEntry::Named(key, span, value))
        })
    }

    /// A map entry that starts with the expression `e`: `[key]: value`, or just a value.
    fn map_entry(&mut self, start: u32, entries: Vec<MapEntry>, mut e: Expr) -> PResult<Next> {
        if self.eat(Punct::Colon)? {
            return match e.kind {
                ExprKind::Array(ref mut items)
                    if items.len() == 1 && !matches!(items[0].kind, ExprKind::Spread(_)) =>
                {
                    let key = items.pop().expect("one key");
                    self.expr(move |p, value| {
                        p.map_entry_end(start, entries, MapEntry::Keyed(key, value))
                    })
                }
                _ => Err(self.error(
                    e.span,
                    "a computed key is written in brackets: `[key]: value`",
                )),
            };
        }
        // (At the end of input it may be a field name still being typed.)
        if let (ExprKind::Name(name), false) = (&e.kind, self.tok.kind == TokenKind::Eof) {
            // Struct literals read `P { x }` as `x: x`; here it would silently be `[1] = x`,
            // so neither is chosen.
            let name = self.lx.strings().display(*name).into_owned();
            return Err(self.error(
                e.span,
                format!(
                    "a bare name in `#{{ }}` is ambiguous: write `{name}: {name}` for a field, `({name})` for an array entry, or use `[...]` for an array"
                ),
            ));
        }
        self.map_entry_end(start, entries, MapEntry::Positional(e))
    }

    fn map_entry_end(
        &mut self,
        start: u32,
        mut entries: Vec<MapEntry>,
        entry: MapEntry,
    ) -> PResult<Next> {
        entries.push(entry);
        if self.eat(Punct::Comma)? {
            return self.map_entries(start, entries);
        }
        self.map_end(start, entries)
    }

    fn map_end(&mut self, start: u32, entries: Vec<MapEntry>) -> PResult<Next> {
        self.expect(Punct::RBrace)?;
        self.give_expr(start, ExprKind::Map(entries))
    }

    /// `|params| body` or `|params| -> T { ... }`.
    fn closure(&mut self) -> PResult<Next> {
        let start = self.tok.span.start;
        let mut sig = if self.eat(Punct::PipePipe)? {
            FnSig::default()
        } else {
            self.expect(Punct::Pipe)?;
            let sig = self.params(Punct::Pipe)?;
            self.expect(Punct::Pipe)?;
            sig
        };
        if let Some(span) = sig.self_param {
            return Err(self.error(span, "closures cannot take `self`"));
        }
        if self.eat(Punct::Arrow)? {
            sig.ret = Some(self.result_type()?);
            return self.block(move |p, body| p.closure_end(start, sig, block_expr(body)));
        }
        self.expr(move |p, body| p.closure_end(start, sig, body))
    }

    fn closure_end(&mut self, start: u32, sig: FnSig, body: Expr) -> PResult<Next> {
        let span = self.span_from(start);
        self.give_expr(
            start,
            ExprKind::Closure(Box::new(Closure { sig, body, span })),
        )
    }

    /// `if c { .. } [else ..]`, at `if`, after the `arms` before it in an `else if` chain.
    fn if_arm(&mut self, mut arms: Vec<IfArm>) -> PResult<Next> {
        let start = self.tok.span.start;
        self.advance()?;
        self.expr_ctx(Ctx::NoStruct, move |p, cond| {
            p.block(move |p, then| {
                arms.push(IfArm { start, cond, then });
                if !p.eat_kw(Keyword::Else)? {
                    return p.if_end(arms, None);
                }
                if p.is_kw(Keyword::If) {
                    return p.if_arm(arms);
                }
                p.block(move |p, block| p.if_end(arms, Some(Box::new(block_expr(block)))))
            })
        })
    }

    /// Each `else if` nests another `If` in the `else`, so the tree is built from the last arm
    /// out.
    fn if_end(&mut self, arms: Vec<IfArm>, mut else_: Option<Box<Expr>>) -> PResult<Next> {
        for IfArm { start, cond, then } in arms.into_iter().rev() {
            let kind = ExprKind::If {
                cond: Box::new(cond),
                then,
                else_,
            };
            let span = self.span_from(start);
            else_ = Some(Box::new(Expr { kind, span }));
        }
        Ok(Next::Give(*else_.expect("an `if` arm")))
    }

    fn match_expr(&mut self) -> PResult<Next> {
        let start = self.tok.span.start;
        self.advance()?; // match
        self.expr_ctx(Ctx::NoStruct, move |p, scrutinee| {
            let open = p.expect(Punct::LBrace)?.start;
            p.tasks.push(Task::Match(Box::new(OpenMatch {
                start,
                scrutinee: Box::new(scrutinee),
                open,
                arms: Vec::new(),
                arm_start: open,
            })));
            p.match_arms()
        })
    }

    /// The next arm of the innermost `match`, or its end.
    fn match_arms(&mut self) -> PResult<Next> {
        if self.is(Punct::RBrace) {
            return self.match_end();
        }
        if self.recover && self.match_ended() {
            let open = self.innermost_match().open;
            let d = self.unclosed(open);
            self.recovered(d);
            return self.match_end();
        }
        self.innermost_match().arm_start = self.tok.span.start;
        self.arm()
    }

    fn match_end(&mut self) -> PResult<Next> {
        if !self.recover || self.is(Punct::RBrace) {
            self.expect(Punct::RBrace)?;
        }
        let Some(Task::Match(m)) = self.tasks.pop() else {
            unreachable!("in a `match`");
        };
        let kind = ExprKind::Match {
            scrutinee: m.scrutinee,
            arms: m.arms,
        };
        self.give_expr(m.start, kind)
    }

    /// When recovering, whether the token where a match arm should start shows that the
    /// match's `}` is missing: the end of input, a `;`, or a `let` or item keyword starting
    /// a line.
    fn match_ended(&self) -> bool {
        match self.tok.kind {
            TokenKind::Eof | TokenKind::Punct(Punct::Semi) => true,
            TokenKind::Keyword(k) => {
                STATEMENT_KEYWORDS[..ITEM_KEYWORDS].contains(&k) && self.starts_line()
            }
            _ => false,
        }
    }

    /// `pat [if guard] => body`.
    fn arm(&mut self) -> PResult<Next> {
        let pat = self.pattern()?;
        if self.eat_kw(Keyword::If)? {
            return self.expr(move |p, guard| p.arm_body(pat, Some(guard)));
        }
        self.arm_body(pat, None)
    }

    fn arm_body(&mut self, pat: Pat, guard: Option<Expr>) -> PResult<Next> {
        self.expect(Punct::FatArrow)?;
        let start = self.tok.span.start;
        self.expr(move |p, body| {
            p.assignment(start, body, move |p, body| {
                let body = match body {
                    // `pat => target = value,` runs the assignment; the arm's value is nil, as
                    // `pat => { target = value; }` (Rust's unit).
                    Ok(assign) => {
                        let span = assign.span;
                        block_expr(Block {
                            stmts: vec![assign],
                            tail: None,
                            span,
                        })
                    }
                    Err(body) => body,
                };
                p.arm_end(pat, guard, body)
            })
        })
    }

    fn arm_end(&mut self, pat: Pat, guard: Option<Expr>, body: Expr) -> PResult<Next> {
        let block_like = body.kind.is_block_like();
        let start = self.innermost_match().arm_start;
        let span = self.span_from(start);
        self.innermost_match().arms.push(Arm {
            pat,
            guard,
            body,
            span,
        });
        if !self.eat(Punct::Comma)? && !block_like {
            if !self.recover || self.is(Punct::RBrace) {
                return self.match_end();
            }
            // A missing `,`: on the same line, the arm goes on with something broken.
            let d = self.expected("`,`");
            self.recovered(d);
            if !self.starts_line() {
                self.synchronize(start, true, Sync::Arm);
            }
        }
        self.match_arms()
    }

    /// After the error `d` in an arm of the innermost `match`: skips the rest of it.
    #[cold]
    fn broken_arm(&mut self, d: Diagnostic) -> PResult<Next> {
        let start = self.innermost_match().arm_start;
        self.report_in(d, start);
        self.synchronize(start, true, Sync::Arm);
        self.match_arms()
    }

    fn loop_expr(&mut self, label: Option<Name>) -> PResult<Next> {
        let start = label.map_or(self.tok.span.start, |l| l.span.start);
        let kw = self.tok.kind;
        self.advance()?;
        match kw {
            TokenKind::Keyword(Keyword::Loop) => {
                self.block(move |p, body| p.give_expr(start, ExprKind::Loop { label, body }))
            }
            TokenKind::Keyword(Keyword::While) => self.expr_ctx(Ctx::NoStruct, move |p, cond| {
                let cond = Box::new(cond);
                p.block(move |p, body| p.give_expr(start, ExprKind::While { label, cond, body }))
            }),
            _ => {
                let pat = Box::new(self.pattern()?);
                if !self.eat_kw(Keyword::In)? {
                    return Err(self.expected("`in`"));
                }
                self.expr_ctx(Ctx::NoStruct, move |p, iter| {
                    let iter = Box::new(iter);
                    p.block(move |p, body| {
                        let kind = ExprKind::For {
                            label,
                            pat,
                            iter,
                            body,
                        };
                        p.give_expr(start, kind)
                    })
                })
            }
        }
    }
}

fn expr_stmt(e: Expr) -> Stmt {
    let span = e.span;
    let kind = StmtKind::Expr(e);
    Stmt { kind, span }
}

fn block_expr(block: Block) -> Expr {
    let span = block.span;
    let kind = ExprKind::Block(block);
    Expr { kind, span }
}

// Only ever a return value, moved once; boxing the statement would cost an allocation each.
#[allow(clippy::large_enum_variant)]
enum StmtOrTail {
    Stmt(Stmt),
    /// An expression not followed by `;`: the block's value if the block ends here.
    Tail(Expr),
}

/// What comes before an item's keyword.
struct ItemHead {
    start: u32,
    docs: Vec<Span>,
    is_pub: bool,
}

/// `if cond { ... }`, without its `else`.
struct IfArm {
    start: u32,
    cond: Expr,
    then: Block,
}

/// Where a type appears.
#[derive(Clone, Copy)]
struct TypeCtx {
    /// Whether a top-level `A | B` is allowed (not between a closure's `|...|`, nor after
    /// `as`, where `|` is an operator).
    unions: bool,
    /// Whether it is a function's result, where a tuple may end with `...T`.
    result: bool,
}

impl TypeCtx {
    const ANY: TypeCtx = TypeCtx {
        unions: true,
        result: false,
    };
}

/// A type being parsed: `member | member | ...`.
struct TypeLevel {
    start: u32,
    ctx: TypeCtx,
    /// The members so far, once there was a `|`.
    members: Option<Vec<Type>>,
}

impl TypeLevel {
    fn new(start: u32, ctx: TypeCtx) -> TypeLevel {
        TypeLevel {
            start,
            ctx,
            members: None,
        }
    }
}

enum TypeStep {
    Done(Type),
    /// A type in this context comes first, and then the rest of the `OpenType`.
    Open(OpenType, TypeCtx),
}

/// A type that waits for a part of it.
enum OpenType {
    /// `(items, T`
    Items(TypeItems),
    /// `[T`
    Array { start: u32 },
    /// `#{[K`
    MapKey { start: u32 },
    /// `#{[K]: V`
    MapValue { start: u32, key: Type },
    /// `#{ fields, name: T`
    Record {
        start: u32,
        fields: Vec<RecordField>,
        name: Name,
    },
    /// `path<args, T`
    PathArgs {
        start: u32,
        segments: Vec<Name>,
        args: Vec<Type>,
    },
    /// `fn(params, T`
    FnParam(OpenFnType),
    /// `fn(params, ...T`
    FnRest(OpenFnType),
    /// `fn(params) -> R`, or `-> ...R` with the start of the `...`
    FnResult(OpenFnType, Option<u32>),
}

/// Types in parentheses: a tuple, or one grouped type.
struct TypeItems {
    start: u32,
    /// The items (empty without type trees) and how many there were.
    items: Vec<Type>,
    count: usize,
    trailing_comma: bool,
    /// Whether the last item may be `...T`.
    result: bool,
    /// The `...` before the item being parsed.
    dots: Option<u32>,
}

struct OpenFnType {
    start: u32,
    /// Whether the result may be a union.
    unions: bool,
    params: Vec<Type>,
    rest: Option<Type>,
}

/// A pattern being parsed: `alt | alt | ...`.
struct PatLevel {
    start: u32,
    alts: Vec<Pat>,
}

enum PatStep {
    Done(Pat),
    /// A pattern comes first, and then the rest of the `OpenPat`.
    Open(OpenPat),
}

/// A pattern that waits for a part of it.
enum OpenPat {
    /// `(items, pat`
    Items { start: u32, items: Vec<Pat> },
    /// `path { fields, name: pat`
    Field(OpenStructPat, Name),
}

struct OpenStructPat {
    start: u32,
    path: Expr,
    fields: Vec<FieldPat>,
}
