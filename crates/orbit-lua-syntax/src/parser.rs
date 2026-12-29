//! The parser: precedence climbing for expressions, and a stack of started constructs
//! ([`Frame`]) in place of recursion, so that how deeply a chunk nests is limited by memory and
//! not by the native stack. A construct that contains expressions or blocks is parsed in parts:
//! each part leaves a frame saying what it waits for, and the frame's `match` arm (in
//! [`Parser::end_expr`] or [`Parser::end_block`]) calls the next part.
//!
//! Parsing is purely syntactic: names stay unresolved until lowering. The checks that only need
//! the syntax (`break` outside a loop, `...` outside a vararg function, attribute names) happen
//! here, so their messages point where the reference's do.

use crate::ast::*;
use crate::lexer::Lexer;
use crate::token::{Keyword, Punct, Token, TokenKind};
use orbit_hir::{Code, Diagnostic, Near};
use orbit_hir::{HashSeed, Language, SourceInfo, Span, StrId, StringPool};
use orbit_lua_version::LUA;

/// Parser settings.
#[derive(Clone, Debug)]
pub struct ParseOptions {
    /// Maximum nesting of blocks and expressions. The reference allows about 200 levels, and a
    /// tool whose own passes recurse over the tree needs a limit; the compiler doesn't.
    pub max_depth: u32,
    /// Skip a first line starting with `#`, as the standalone interpreter does for script files.
    pub skip_comment_line: bool,
    /// Keep every comment in [`Ast::comments`] (for a formatter or an editor).
    pub keep_trivia: bool,
    /// Go on after a syntax error, for an editor: the error is recorded, the broken statement
    /// becomes an `Error` node and parsing resumes at the next statement. Use
    /// [`parse_recovering`] to get every error; [`parse_with`] ignores it and gives only the
    /// first, as the reference reports it.
    pub recover: bool,
    /// The seed for the string pool and the compiler's maps (`None`: a random one). Only for runs
    /// that must repeat exactly, such as benchmarks: whoever knows it can write a chunk whose
    /// names and constants all collide (`orbit_hir::HashSeed`).
    pub hash_seed: Option<u64>,
}

impl Default for ParseOptions {
    fn default() -> ParseOptions {
        ParseOptions {
            max_depth: 200,
            skip_comment_line: false,
            keep_trivia: false,
            recover: false,
            hash_seed: None,
        }
    }
}

/// Parses one chunk. `chunk_name` is the name messages show, for example `errors.lua`.
pub fn parse(chunk_name: &str, src: &[u8]) -> Result<Ast, Diagnostic> {
    parse_with(chunk_name, src, &ParseOptions::default())
}

pub fn parse_with(chunk_name: &str, src: &[u8], options: &ParseOptions) -> Result<Ast, Diagnostic> {
    parse_chunk(chunk_name, src, options, false).map(|(ast, _)| ast)
}

/// Parses one chunk, going on after syntax errors ([`ParseOptions::recover`]): the AST holds
/// everything that parsed, with `Error` nodes where something didn't, and the errors come in
/// source order. A chunk without errors gets the AST [`parse_with`] gives. In one with errors,
/// indentation counts: a statement starting a line no deeper than the line opening its block
/// (when the block's body was indented deeper) or a function at the start of a line ends the
/// block, so a missing `end` is reported there rather than at the end of the chunk.
pub fn parse_recovering(
    chunk_name: &str,
    src: &[u8],
    options: &ParseOptions,
) -> (Ast, Vec<Diagnostic>) {
    // Only a chunk with errors is parsed again, with the indentation-based recovery, so a valid
    // one can never be misread.
    if let Ok(result) = parse_chunk(chunk_name, src, options, false) {
        return result;
    }
    match parse_chunk(chunk_name, src, options, true) {
        Ok(result) => result,
        // Only a source too large to parse at all gets here.
        Err(d) => {
            let ast = Ast {
                chunk: Chunk {
                    body: Block {
                        stmts: Vec::new(),
                        ret: None,
                        span: Span::default(),
                    },
                    span: Span::default(),
                },
                strings: Default::default(),
                source: SourceInfo {
                    name: chunk_name.into(),
                    language: Language::Lua,
                    line_starts: vec![0],
                },
                comments: Vec::new(),
            };
            (ast, vec![d])
        }
    }
}

fn parse_chunk(
    chunk_name: &str,
    src: &[u8],
    options: &ParseOptions,
    recover: bool,
) -> Result<(Ast, Vec<Diagnostic>), Diagnostic> {
    if u32::try_from(src.len()).is_err() {
        return Err(Diagnostic::error(
            Span::default(),
            1,
            Code::SYNTAX,
            "chunk too large",
        ));
    }
    let seed = HashSeed::fixed_or_random(options.hash_seed);
    let mut lexer = Lexer::with_pool(src, StringPool::with_seed(seed));
    if options.skip_comment_line {
        lexer.skip_comment_line();
    }
    if options.keep_trivia {
        lexer.keep_comments();
    }
    let global = lexer.strings_mut().intern(b"global");
    let mut p = Parser {
        lx: lexer,
        tok: Token {
            kind: TokenKind::Eof,
            span: Span::default(),
        },
        ahead: None,
        prev_end: 0,
        depth: 0,
        max_depth: options.max_depth,
        funcs: vec![FuncState {
            vararg: true,
            loops: 0,
            active: 0,
            line: None,
        }],
        sym_global: global,
        recover,
        errors: Vec::new(),
        lex_error_at: None,
        stmt_start: 0,
        stmt_indent: 0,
        layout: recover && uses_layout(src),
        frames: Vec::new(),
        blocks: Vec::new(),
    };
    p.advance()?;
    let mut body = p.run()?;
    while p.tok.kind != TokenKind::Eof {
        let d = p.error_expected("<eof>");
        if !p.recover {
            return Err(d);
        }
        // A stray `end` (or a statement after `return`): skip it and go on.
        p.recovered(d);
        if !matches!(p.tok.kind, TokenKind::Keyword(Keyword::Return)) {
            p.advance()?;
        }
        let mut more = p.run()?;
        body.stmts.append(&mut more.stmts);
        body.ret = more.ret.take().or(body.ret.take());
        body.span = span_from(body.span.start, more.span.end);
    }
    let span = Span::new(0, src.len() as u32);
    let comments = p.lx.take_comments();
    let errors = std::mem::take(&mut p.errors);
    let (strings, line_starts) = p.lx.finish();
    let ast = Ast {
        chunk: Chunk { body, span },
        strings,
        source: SourceInfo {
            name: chunk_name.into(),
            language: Language::Lua,
            line_starts,
        },
        comments,
    };
    Ok((ast, errors))
}

/// Most local variables one function may have in scope at once, as in lua5.5.
const MAX_LOCALS: u32 = 200;

struct FuncState {
    vararg: bool,
    /// Loops enclosing the current position, within this function.
    loops: u32,
    /// Local variables in scope, counted as lua5.5 counts them against [`MAX_LOCALS`]: a
    /// `for` loop's hidden state and a vararg function's `...` take places, a `<const>` local
    /// whose value is a constant does not.
    active: u32,
    /// The line the function is defined on; `None` for the main function.
    line: Option<u32>,
}

struct Parser<'a> {
    lx: Lexer<'a>,
    tok: Token,
    ahead: Option<Token>,
    /// End of the last consumed token.
    prev_end: u32,
    depth: u32,
    max_depth: u32,
    funcs: Vec<FuncState>,
    sym_global: StrId,
    recover: bool,
    /// The errors recovered from so far (only with `recover`).
    errors: Vec<Diagnostic>,
    /// Where the last lexer error recovered from was.
    lex_error_at: Option<u32>,
    /// Where the statement being parsed starts, and how far its line is indented: when
    /// recovering, a later line indented no deeper starts something else.
    stmt_start: u32,
    stmt_indent: usize,
    /// Whether indentation shows where blocks end, as it does unless the code is written flush
    /// (no line indented, and some line starting with an `end` closing a multi-line block).
    layout: bool,
    /// The constructs around the current token, innermost last.
    frames: Vec<Frame>,
    /// The state of the frames that are [`Frame::Block`]s, innermost last.
    blocks: Vec<OpenBlock>,
}

type PResult<T> = Result<T, Diagnostic>;

fn span_from(start: u32, end: u32) -> Span {
    Span::new(start, end.max(start))
}

impl Parser<'_> {
    // ---- tokens -------------------------------------------------------------------------------

    // Token helpers are kept out of line: they are called from hundreds of places, and
    // inlined they cost binary size for no measurable parse speed
    // (docs/design/orbitscript-front-end.md, "Binary size").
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

    fn is_punct(&self, p: Punct) -> bool {
        self.tok.kind == TokenKind::Punct(p)
    }

    fn is_kw(&self, k: Keyword) -> bool {
        self.tok.kind == TokenKind::Keyword(k)
    }

    #[inline(never)]
    fn test_punct(&mut self, p: Punct) -> PResult<bool> {
        if self.is_punct(p) {
            self.advance()?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn line_of(&self, offset: u32) -> u32 {
        self.lx.line_of(offset)
    }

    /// The line the reference reports for an error at the current token.
    fn cur_line(&self) -> u32 {
        self.line_of(self.tok.span.end)
    }

    // ---- errors -------------------------------------------------------------------------------

    fn near(&self, tok: Token) -> Near {
        near_token(&self.lx, tok)
    }

    /// `message near '<current token>'`.
    #[inline(never)]
    fn error_here(&self, message: impl Into<String>) -> Diagnostic {
        Diagnostic::error(self.tok.span, self.cur_line(), Code::SYNTAX, message)
            .near(Some(self.near(self.tok)))
    }

    /// `<what> expected near '<current token>'`; `what` is already quoted where Lua quotes it.
    #[inline(never)]
    fn error_expected(&self, what: &str) -> Diagnostic {
        self.error_here(format!("{what} expected"))
    }

    /// An error with no `near` part, reported at `span`'s line.
    #[inline(never)]
    fn error_at(&self, span: Span, message: impl Into<String>) -> Diagnostic {
        Diagnostic::error(span, self.line_of(span.start), Code::SYNTAX, message)
    }

    #[inline(never)]
    fn expect_punct(&mut self, p: Punct) -> PResult<()> {
        if !self.test_punct(p)? {
            return Err(self.error_expected(&format!("'{}'", p.as_str())));
        }
        Ok(())
    }

    #[inline(never)]
    fn expect_kw(&mut self, k: Keyword) -> PResult<()> {
        if !self.is_kw(k) {
            let d = self.error_expected(&format!("'{}'", k.as_str()));
            // When recovering, a missing `then` or `do` is taken as there.
            if self.recover && matches!(k, Keyword::Then | Keyword::Do) {
                self.recovered(d);
                return Ok(());
            }
            return Err(d);
        }
        self.advance()
    }

    /// Expects the token closing a construct opened by `who` at `open_line`.
    #[inline(never)]
    fn expect_match(&mut self, what: TokenKind, who: &str, open_line: u32) -> PResult<()> {
        if self.tok.kind == what {
            return self.advance();
        }
        let what_text = match what {
            TokenKind::Keyword(k) => k.as_str(),
            TokenKind::Punct(p) => p.as_str(),
            _ => unreachable!("closing token is a keyword or punctuation"),
        };
        let d = if open_line == self.cur_line() {
            self.error_expected(&format!("'{what_text}'"))
        } else {
            self.error_here(format!(
                "'{what_text}' expected (to close '{who}' at line {open_line})"
            ))
        };
        if !self.recover {
            return Err(d);
        }
        self.recovered(d);
        self.skip_to_close(what, open_line)
    }

    #[inline(never)]
    fn name(&mut self) -> PResult<Name> {
        match self.tok.kind {
            TokenKind::Name(sym) => {
                let name = Name {
                    sym,
                    span: self.tok.span,
                };
                self.advance()?;
                Ok(name)
            }
            _ => Err(self.error_expected("<name>")),
        }
    }

    #[inline(never)]
    fn enter(&mut self) -> PResult<()> {
        self.depth += 1;
        if self.depth > self.max_depth {
            return Err(self.error_at(self.tok.span, "chunk has too many syntax levels"));
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    fn func(&mut self) -> &mut FuncState {
        self.funcs.last_mut().expect("function state")
    }

    /// Brings `n` more locals into scope, failing near the current token past the limit.
    fn add_locals(&mut self, n: u32) -> PResult<()> {
        let f = self.func();
        f.active += n;
        if f.active <= MAX_LOCALS {
            return Ok(());
        }
        let place = match f.line {
            None => "main function".to_string(),
            Some(line) => format!("function at line {line}"),
        };
        Err(self.error_here(format!(
            "too many local variables (limit is {MAX_LOCALS}) in {place}"
        )))
    }

    // ---- error recovery -----------------------------------------------------------------------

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

    /// Whether the current token is the first on its line.
    fn starts_line(&self) -> bool {
        let src = self.lx.source();
        let mut i = self.tok.span.start as usize;
        while i > 0 && matches!(src[i - 1], b' ' | b'\t') {
            i -= 1;
        }
        i == 0 || matches!(src[i - 1], b'\n' | b'\r')
    }

    /// When recovering, whether the current token starts a line (after the statement's first)
    /// indented no deeper than the statement's, and so most likely starts the next statement:
    /// the current one is missing something.
    fn dedented(&self) -> bool {
        self.recover
            && self.tok.span.start > self.stmt_start
            && !matches!(
                self.tok.kind,
                TokenKind::Eof
                    | TokenKind::Punct(Punct::RParen | Punct::RBracket | Punct::RBrace)
                    | TokenKind::Keyword(
                        Keyword::End | Keyword::Until | Keyword::Else | Keyword::Elseif
                    )
            )
            && self.starts_line()
            && self.line_indent(self.tok.span.start) <= self.stmt_indent
    }

    /// How far the line holding `offset` is indented (spaces and tabs, one column each).
    fn line_indent(&self, offset: u32) -> usize {
        let src = self.lx.source();
        let mut i = (offset as usize).min(src.len());
        while i > 0 && !matches!(src[i - 1], b'\n' | b'\r') {
            i -= 1;
        }
        src[i..]
            .iter()
            .take_while(|&&c| c == b' ' || c == b'\t')
            .count()
    }

    /// When recovering, whether the current token shows that the `end` of the block opened on
    /// a line indented by `opener` is missing: it starts a line no deeper than that one (when
    /// `indented`, the block's body not being written flush with it), or it starts a function
    /// definition at the very start of a line.
    fn block_end_missing(&mut self, opener: usize, indented: bool) -> PResult<bool> {
        if !self.recover || !self.starts_line() {
            return Ok(false);
        }
        let col = self.line_indent(self.tok.span.start);
        if indented && col <= opener && !self.is_punct(Punct::ColonColon) {
            return Ok(true);
        }
        Ok(col == 0
            && match self.tok.kind {
                TokenKind::Keyword(Keyword::Function) => true,
                TokenKind::Keyword(Keyword::Local) => {
                    self.peek()? == TokenKind::Keyword(Keyword::Function)
                }
                _ => false,
            })
    }

    /// Skips the rest of a broken statement that started at `start`: through a `;`, or a
    /// block or bracket closed at the end of a line, or up to a word that ends the enclosing
    /// block, a statement keyword starting a line, a line indented no deeper than the
    /// statement, or the end of input. Blocks and brackets opened before the error are counted
    /// (by lexing the statement again). Always moves on at least one token.
    fn synchronize(&mut self, start: u32) {
        let mut moved = self.tok.span.start != start;
        let mut depth = if moved {
            open_blocks(self.lx.source(), start, self.tok.span.start)
        } else {
            0
        };
        let indent = self.line_indent(start);
        loop {
            if moved && self.starts_line() {
                let col = self.line_indent(self.tok.span.start);
                let closer = matches!(
                    self.tok.kind,
                    TokenKind::Keyword(Keyword::End | Keyword::Until)
                        | TokenKind::Punct(Punct::RParen | Punct::RBracket | Punct::RBrace)
                );
                if col < indent || col == indent && !closer {
                    return;
                }
            }
            match self.tok.kind {
                TokenKind::Eof => return,
                TokenKind::Punct(Punct::Semi) if depth == 0 => {
                    let _ = self.advance();
                    return;
                }
                TokenKind::Keyword(
                    Keyword::End | Keyword::Until | Keyword::Else | Keyword::Elseif,
                ) if depth == 0 => {
                    if moved {
                        return;
                    }
                }
                // Words that can't be part of an expression start a statement anywhere;
                // `function` and `do` only at the start of a line.
                TokenKind::Keyword(
                    Keyword::Local
                    | Keyword::If
                    | Keyword::While
                    | Keyword::For
                    | Keyword::Repeat
                    | Keyword::Return
                    | Keyword::Goto
                    | Keyword::Break,
                )
                | TokenKind::Punct(Punct::ColonColon)
                    if depth == 0 && moved =>
                {
                    return;
                }
                TokenKind::Keyword(Keyword::Function | Keyword::Do)
                    if depth == 0 && moved && self.starts_line() =>
                {
                    return;
                }
                kind => match block_delta(kind) {
                    1 => depth += 1,
                    -1 => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 && kind == TokenKind::Keyword(Keyword::End) {
                            let _ = self.advance();
                            if self.starts_line() {
                                return;
                            }
                            continue;
                        }
                    }
                    _ => {}
                },
            }
            // Lexing can't fail while recovering.
            let _ = self.advance();
            moved = true;
        }
    }

    /// After a construct opened at `open_line` was not closed by `what` where expected (and
    /// the error is recorded): skips to its closing token and consumes it, unless the input
    /// shows the closer is missing (the end, a word ending an outer block, a line indented no
    /// deeper than the opening one, or a function at the start of a line).
    fn skip_to_close(&mut self, what: TokenKind, open_line: u32) -> PResult<()> {
        let indent = self.line_indent(self.lx.line_start(open_line));
        let mut depth = 0u32;
        loop {
            if depth == 0 && self.tok.kind == what {
                return self.advance();
            }
            if self.tok.kind == TokenKind::Eof || self.block_end_missing(indent, true)? {
                return Ok(());
            }
            match block_delta(self.tok.kind) {
                1 => depth += 1,
                -1 if depth == 0 => return Ok(()),
                -1 => depth -= 1,
                _ => {}
            }
            self.advance()?;
        }
    }

    // ---- the parse loop -----------------------------------------------------------------------

    /// Parses blocks up to the end of the outermost one, in a loop: what encloses the current
    /// token is in `frames` rather than on the native stack, so nesting costs only heap.
    fn run(&mut self) -> PResult<Block> {
        self.open_block()?;
        let mut next = Next::Stmt;
        loop {
            let step = match next {
                Next::Stmt => self.next_stmt(),
                Next::Operand => self.operand(),
                Next::Suffixes(e) => self.suffixes(e),
                Next::Operators(e) => self.operators(e),
                Next::Done(body) => return Ok(body),
            };
            next = match step {
                Ok(next) => next,
                Err(d) => self.statement_failed(d)?,
            };
        }
    }

    // ---- blocks and statements ----------------------------------------------------------------

    fn block_follows(&self) -> bool {
        matches!(
            self.tok.kind,
            TokenKind::Eof
                | TokenKind::Keyword(
                    Keyword::Else | Keyword::Elseif | Keyword::End | Keyword::Until
                )
        )
    }

    /// Opens a block, whose statements [`Self::next_stmt`] then parses one by one.
    fn open_block(&mut self) -> PResult<Next> {
        self.enter()?;
        let start = self.tok.span.start;
        // The indentation of the line opening the block, and whether the body doesn't start
        // on a line of its own that is no deeper (code written flush), to spot a missing `end`
        // when recovering.
        let (opener, indented) = self.block_layout(start);
        let (loops, active) = self.func_counts();
        let block = OpenBlock {
            stmts: Vec::new(),
            start,
            active,
            opener,
            indented,
            outer: (self.stmt_start, self.stmt_indent),
            stmt_at: start,
            depth: self.depth,
            funcs: self.funcs.len(),
            counts: (loops, active),
        };
        self.blocks.push(block);
        self.frames.push(Frame::Block);
        Ok(Next::Stmt)
    }

    fn block(&mut self) -> &mut OpenBlock {
        self.blocks.last_mut().expect("open block")
    }

    /// Starts the next statement of the innermost block, or ends the block.
    fn next_stmt(&mut self) -> PResult<Next> {
        loop {
            if self.block_follows() {
                return self.end_block(None);
            }
            let start = self.tok.span.start;
            if self.recover {
                let (opener, indented) = (self.block().opener, self.block().indented);
                if self.depth > 1 && self.block_end_missing(opener, indented)? {
                    return self.end_block(None);
                }
                self.stmt_start = start;
                self.stmt_indent = self.line_indent(start);
            }
            let counts = self.func_counts();
            let block = self.block();
            block.stmt_at = start;
            block.counts = counts;
            if !self.test_punct(Punct::Semi)? {
                return self.statement(start);
            }
        }
    }

    /// Ends the statement being parsed, and goes on with the next one.
    fn end_stmt(&mut self, kind: StmtKind) -> PResult<Next> {
        let end = self.prev_end;
        let block = self.block();
        let span = span_from(block.stmt_at, end);
        block.stmts.push(Stmt { kind, span });
        Ok(Next::Stmt)
    }

    /// Ends the innermost block and goes on with the statement or function it belongs to.
    fn end_block(&mut self, ret: Option<Return>) -> PResult<Next> {
        self.leave();
        let open = self.blocks.pop().expect("open block");
        self.frames.pop();
        self.func().active = open.active;
        (self.stmt_start, self.stmt_indent) = open.outer;
        let body = Block {
            stmts: open.stmts,
            ret,
            span: span_from(open.start, self.prev_end),
        };
        match self.frames.pop() {
            None => Ok(Next::Done(body)),
            Some(Frame::Do { line }) => self.do_end(line, body),
            Some(Frame::WhileBody { line, cond }) => self.while_end(line, *cond, body),
            Some(Frame::RepeatBody { line }) => self.repeat_until(line, body),
            Some(Frame::IfArm { line, arms, cond }) => self.if_arm_end(line, arms, *cond, body),
            Some(Frame::Else { line, arms }) => self.if_end(line, arms, Some(body)),
            Some(Frame::ForBody(head)) => self.for_end(*head, body),
            Some(Frame::Function(func)) => self.func_end(*func, body),
            Some(_) => unreachable!("a block belongs to a statement or a function"),
        }
    }

    /// After the statement being parsed failed with `d`: gives `d` back, or when recovering,
    /// goes back to the innermost block as it was before the statement, reports `d`, skips the
    /// rest of the statement and adds its error node.
    #[cold]
    fn statement_failed(&mut self, d: Diagnostic) -> PResult<Next> {
        if !self.recover {
            return Err(d);
        }
        while !matches!(self.frames.last(), Some(Frame::Block)) {
            self.frames.pop();
        }
        let block = self.block();
        let (start, depth, funcs, counts) = (block.stmt_at, block.depth, block.funcs, block.counts);
        self.depth = depth;
        self.funcs.truncate(funcs);
        self.restore_func_counts(counts);
        if self.lex_error_at.map_or(true, |at| at < start) {
            self.report(d);
        }
        self.synchronize(start);
        self.end_stmt(StmtKind::Error)
    }

    /// For a block starting at `start`: the indentation of the line opening it, and whether
    /// its body doesn't start on a line of its own that is no deeper (code written flush).
    fn block_layout(&self, start: u32) -> (usize, bool) {
        if !self.recover {
            return (0, false);
        }
        let opener = self.line_indent(self.prev_end);
        let flush = self.starts_line() && self.line_indent(start) <= opener;
        (opener, self.layout || !flush)
    }

    /// The current function's loop and local counts, to restore after an error.
    fn func_counts(&mut self) -> (u32, u32) {
        let f = self.func();
        (f.loops, f.active)
    }

    fn restore_func_counts(&mut self, (loops, active): (u32, u32)) {
        let f = self.func();
        f.loops = loops;
        f.active = active;
    }

    /// Opens the body of a loop, which `frame` waits for.
    fn loop_body(&mut self, frame: Frame) -> PResult<Next> {
        self.func().loops += 1;
        self.frames.push(frame);
        self.open_block()
    }

    /// Starts the statement at `start`. The ones that hold no expression or block are parsed
    /// whole; the others leave a frame for what they wait for.
    fn statement(&mut self, start: u32) -> PResult<Next> {
        let line = self.cur_line();
        // Lua 5.4 has no `global` declarations: there it is always a name.
        let global_decl = LUA.is_5_5()
            && self.tok.kind == TokenKind::Name(self.sym_global)
            && self.starts_global_decl()?;
        match self.tok.kind {
            TokenKind::Keyword(Keyword::If) => self.if_cond(line, Vec::new()),
            TokenKind::Keyword(Keyword::While) => {
                self.advance()?;
                self.expr(Frame::WhileCond { line })
            }
            TokenKind::Keyword(Keyword::Do) => {
                self.advance()?;
                self.frames.push(Frame::Do { line });
                self.open_block()
            }
            TokenKind::Keyword(Keyword::For) => self.for_stat(line),
            TokenKind::Keyword(Keyword::Repeat) => {
                self.advance()?;
                self.loop_body(Frame::RepeatBody { line })
            }
            TokenKind::Keyword(Keyword::Function) => self.function_stat(start, line),
            TokenKind::Keyword(Keyword::Local) => self.local_stat(start, line),
            TokenKind::Keyword(Keyword::Return) => self.return_stat(),
            TokenKind::Punct(Punct::ColonColon) => self.label_stat(),
            TokenKind::Keyword(Keyword::Break) => self.break_stat(),
            TokenKind::Keyword(Keyword::Goto) => self.goto_stat(),
            TokenKind::Name(_) if global_decl => self.global_stat(start, line),
            _ => {
                self.frames.push(Frame::Target {
                    targets: Vec::new(),
                    levels: 0,
                });
                self.primary_expr()
            }
        }
    }

    // `do ... end`.

    fn do_end(&mut self, line: u32, body: Block) -> PResult<Next> {
        self.expect_match(TokenKind::Keyword(Keyword::End), "do", line)?;
        self.end_stmt(StmtKind::Do(body))
    }

    // `while cond do ... end`.

    fn while_body(&mut self, line: u32, cond: Expr) -> PResult<Next> {
        self.expect_kw(Keyword::Do)?;
        let cond = Box::new(cond);
        self.loop_body(Frame::WhileBody { line, cond })
    }

    fn while_end(&mut self, line: u32, cond: Expr, body: Block) -> PResult<Next> {
        self.func().loops -= 1;
        self.expect_match(TokenKind::Keyword(Keyword::End), "while", line)?;
        self.end_stmt(StmtKind::While { cond, body })
    }

    // `repeat ... until cond`.

    fn repeat_until(&mut self, line: u32, body: Block) -> PResult<Next> {
        self.func().loops -= 1;
        self.expect_match(TokenKind::Keyword(Keyword::Until), "repeat", line)?;
        self.expr(Frame::Until {
            body: Box::new(body),
        })
    }

    // `if cond then ... {elseif cond then ...} [else ...] end`.

    /// The condition at `if` or `elseif`, after `arms`.
    fn if_cond(&mut self, line: u32, arms: Vec<(Expr, Block)>) -> PResult<Next> {
        self.advance()?;
        self.expr(Frame::IfCond { line, arms })
    }

    fn if_arm(&mut self, line: u32, arms: Vec<(Expr, Block)>, cond: Expr) -> PResult<Next> {
        self.expect_kw(Keyword::Then)?;
        let cond = Box::new(cond);
        self.frames.push(Frame::IfArm { line, arms, cond });
        self.open_block()
    }

    fn if_arm_end(
        &mut self,
        line: u32,
        mut arms: Vec<(Expr, Block)>,
        cond: Expr,
        body: Block,
    ) -> PResult<Next> {
        arms.push((cond, body));
        match self.tok.kind {
            TokenKind::Keyword(Keyword::Elseif) => self.if_cond(line, arms),
            TokenKind::Keyword(Keyword::Else) => {
                self.advance()?;
                self.frames.push(Frame::Else { line, arms });
                self.open_block()
            }
            _ => self.if_end(line, arms, None),
        }
    }

    fn if_end(
        &mut self,
        line: u32,
        arms: Vec<(Expr, Block)>,
        else_: Option<Block>,
    ) -> PResult<Next> {
        self.expect_match(TokenKind::Keyword(Keyword::End), "if", line)?;
        self.end_stmt(StmtKind::If { arms, else_ })
    }

    // `for var = start, limit [, step] do ... end` and `for vars in exprs do ... end`.

    fn for_stat(&mut self, line: u32) -> PResult<Next> {
        let active = self.func().active;
        self.advance()?;
        let first = self.name()?;
        let mut vars = vec![first];
        match self.tok.kind {
            TokenKind::Punct(Punct::Assign) => {
                self.advance()?;
                return self.expr(Frame::ForRange(Box::new(ForRange {
                    line,
                    active,
                    var: first,
                    start: None,
                    limit: None,
                })));
            }
            TokenKind::Punct(Punct::Comma) | TokenKind::Keyword(Keyword::In) => {
                while self.test_punct(Punct::Comma)? {
                    vars.push(self.name()?);
                }
                self.expect_kw(Keyword::In)?;
            }
            _ => return Err(self.error_expected("'=' or 'in'")),
        }
        self.expr_list(ListOf::GenericFor { line, active, vars })
    }

    /// After one of a numeric `for`'s values.
    fn for_range(&mut self, mut range: Box<ForRange>, e: Expr) -> PResult<Next> {
        let step = if range.start.is_none() {
            range.start = Some(e);
            self.expect_punct(Punct::Comma)?;
            return self.expr(Frame::ForRange(range));
        } else if range.limit.is_none() {
            range.limit = Some(e);
            if self.test_punct(Punct::Comma)? {
                return self.expr(Frame::ForRange(range));
            }
            None
        } else {
            Some(e)
        };
        let do_at = self.tok.span.start;
        // Two hidden places for the loop state, then the control variable.
        self.add_locals(2)?;
        self.expect_kw(Keyword::Do)?;
        self.add_locals(1)?;
        let ForRange {
            line,
            active,
            var,
            start,
            limit,
        } = *range;
        self.loop_body(Frame::ForBody(Box::new(ForHead {
            line,
            active,
            kind: ForKind::Numeric {
                var,
                start: start.expect("for start"),
                limit: limit.expect("for limit"),
                step,
                do_at,
            },
        })))
    }

    fn generic_for(
        &mut self,
        line: u32,
        active: u32,
        vars: Vec<Name>,
        exprs: Vec<Expr>,
    ) -> PResult<Next> {
        // Three hidden places for the iterator state, then the variables.
        self.add_locals(3)?;
        self.expect_kw(Keyword::Do)?;
        self.add_locals(vars.len() as u32)?;
        self.loop_body(Frame::ForBody(Box::new(ForHead {
            line,
            active,
            kind: ForKind::Generic { vars, exprs },
        })))
    }

    fn for_end(&mut self, head: ForHead, body: Block) -> PResult<Next> {
        self.func().loops -= 1;
        self.expect_match(TokenKind::Keyword(Keyword::End), "for", head.line)?;
        self.func().active = head.active;
        self.end_stmt(match head.kind {
            ForKind::Numeric {
                var,
                start,
                limit,
                step,
                do_at,
            } => StmtKind::NumericFor {
                var,
                start,
                limit,
                step,
                do_at,
                body,
            },
            ForKind::Generic { vars, exprs } => StmtKind::GenericFor { vars, exprs, body },
        })
    }

    // `return [values] [;]`, which ends its block.

    fn return_stat(&mut self) -> PResult<Next> {
        self.advance()?;
        if self.block_follows() || self.is_punct(Punct::Semi) {
            return self.return_end(Vec::new());
        }
        self.expr_list(ListOf::Return)
    }

    fn return_end(&mut self, values: Vec<Expr>) -> PResult<Next> {
        self.test_punct(Punct::Semi)?;
        let span = span_from(self.block().stmt_at, self.prev_end);
        self.end_block(Some(Return { values, span }))
    }

    // Functions.

    /// `function a.b.c:m(...) ... end`.
    fn function_stat(&mut self, start: u32, line: u32) -> PResult<Next> {
        self.advance()?;
        let base = self.name()?;
        let mut fields = Vec::new();
        while self.test_punct(Punct::Dot)? {
            fields.push(self.name()?);
        }
        let method = if self.test_punct(Punct::Colon)? {
            Some(self.name()?)
        } else {
            None
        };
        let path = FuncPath {
            base,
            fields,
            method,
        };
        self.func_body(start, line, FuncOf::Path(path))
    }

    /// `'(' [parlist] ')' block end`. `start` and `line` are those of the `function` keyword
    /// (or `local`/`global` before it).
    fn func_body(&mut self, start: u32, line: u32, of: FuncOf) -> PResult<Next> {
        self.expect_punct(Punct::LParen)?;
        self.funcs.push(FuncState {
            vararg: false,
            loops: 0,
            active: 0,
            line: Some(line),
        });
        // A method has the implicit `self` parameter.
        let method = matches!(&of, FuncOf::Path(path) if path.method.is_some());
        let (params, vararg) = self.params(method)?;
        self.frames.push(Frame::Function(Box::new(OpenFunction {
            start,
            line,
            params,
            vararg,
            of,
        })));
        self.open_block()
    }

    fn func_end(&mut self, open: OpenFunction, body: Block) -> PResult<Next> {
        self.expect_match(TokenKind::Keyword(Keyword::End), "function", open.line)?;
        self.funcs.pop();
        let func = FuncBody {
            params: open.params,
            vararg: open.vararg,
            body,
            span: span_from(open.start, self.prev_end),
        };
        match open.of {
            FuncOf::Path(path) => self.end_stmt(StmtKind::Function { path, func }),
            FuncOf::Local(name) => self.end_stmt(StmtKind::LocalFunction { name, func }),
            FuncOf::Global(name) => self.end_stmt(StmtKind::GlobalFunction { name, func }),
            FuncOf::Expr => {
                let span = func.span;
                let kind = ExprKind::Function(Box::new(func));
                Ok(Next::Operators(Expr { kind, span }))
            }
        }
    }

    /// The parameters up to and including `)`, declared as locals.
    fn params(&mut self, method: bool) -> PResult<(Vec<Name>, Option<VarargParam>)> {
        let mut params = Vec::new();
        let mut vararg = None;
        if !self.is_punct(Punct::RParen) {
            loop {
                match self.tok.kind {
                    TokenKind::Name(_) => params.push(self.name()?),
                    TokenKind::Punct(Punct::Ellipsis) => {
                        let dots = self.tok.span;
                        self.advance()?;
                        // Lua 5.4 has no named vararg table: the `)` check reports a name.
                        let name = match self.tok.kind {
                            TokenKind::Name(_) if LUA.is_5_5() => Some(self.name()?),
                            _ => None,
                        };
                        vararg = Some(VarargParam {
                            name,
                            span: span_from(dots.start, self.prev_end),
                        });
                        break;
                    }
                    _ => return Err(self.error_expected("<name> or '...'")),
                }
                if !self.test_punct(Punct::Comma)? {
                    break;
                }
            }
        }
        // `...` takes a place, named or not.
        let n = u32::from(method) + params.len() as u32 + u32::from(vararg.is_some());
        self.add_locals(n)?;
        self.expect_punct(Punct::RParen)?;
        self.func().vararg = vararg.is_some();
        Ok((params, vararg))
    }

    // Declarations.

    /// `local function f(...) ... end` or `local names = values`.
    fn local_stat(&mut self, start: u32, line: u32) -> PResult<Next> {
        self.advance()?;
        if self.is_kw(Keyword::Function) {
            self.advance()?;
            let name = self.name()?;
            self.add_locals(1)?;
            return self.func_body(start, line, FuncOf::Local(name));
        }
        let attrib = self.opt_attrib()?;
        let names = self.att_names(attrib, true)?;
        if self.test_punct(Punct::Assign)? {
            return self.expr_list(ListOf::Local { attrib, names });
        }
        self.local_end(attrib, names, Vec::new())
    }

    fn local_end(
        &mut self,
        attrib: Option<Attrib>,
        names: Vec<AttName>,
        values: Vec<Expr>,
    ) -> PResult<Next> {
        let folded = match (names.as_slice(), values.as_slice()) {
            ([name], [value]) => {
                name.attrib.or(attrib).map(|a| a.kind) == Some(AttribKind::Const)
                    && is_constant(value)
            }
            _ => false,
        };
        self.add_locals(names.len() as u32 - u32::from(folded))?;
        self.end_stmt(StmtKind::Local {
            attrib,
            names,
            values,
        })
    }

    /// Whether the `global` at the current token starts a declaration rather than being used as
    /// a name (it is contextual in the default 5.5 build).
    fn starts_global_decl(&mut self) -> PResult<bool> {
        Ok(matches!(
            self.peek()?,
            TokenKind::Name(_)
                | TokenKind::Keyword(Keyword::Function)
                | TokenKind::Punct(Punct::Lt | Punct::Star)
        ))
    }

    fn global_stat(&mut self, start: u32, line: u32) -> PResult<Next> {
        self.advance()?;
        if self.is_kw(Keyword::Function) {
            self.advance()?;
            let name = self.name()?;
            return self.func_body(start, line, FuncOf::Global(name));
        }
        let attrib = self.opt_attrib()?;
        if self.test_punct(Punct::Star)? {
            return self.end_stmt(StmtKind::GlobalAll { attrib });
        }
        let names = self.att_names(attrib, false)?;
        if self.test_punct(Punct::Assign)? {
            return self.expr_list(ListOf::Global { attrib, names });
        }
        self.end_stmt(StmtKind::Global {
            attrib,
            names,
            values: Vec::new(),
        })
    }

    /// An optional `<name>` attribute.
    fn opt_attrib(&mut self) -> PResult<Option<Attrib>> {
        if !self.is_punct(Punct::Lt) {
            return Ok(None);
        }
        let start = self.tok.span.start;
        self.advance()?;
        let name = self.name()?;
        self.expect_punct(Punct::Gt)?;
        let kind = match self.lx.strings().get(name.sym) {
            b"const" => AttribKind::Const,
            b"close" => AttribKind::Close,
            other => {
                let message = format!("unknown attribute '{}'", String::from_utf8_lossy(other));
                return Err(self.error_at(name.span, message));
            }
        };
        Ok(Some(Attrib {
            kind,
            span: span_from(start, self.prev_end),
        }))
    }

    /// `Name [attrib] {',' Name [attrib]}`, after an optional prefix attribute.
    fn att_names(&mut self, prefix: Option<Attrib>, is_local: bool) -> PResult<Vec<AttName>> {
        let mut names = Vec::new();
        let mut closing = false;
        loop {
            let name = self.name()?;
            let attrib = self.opt_attrib()?;
            // A name's own attribute overrides the prefix one.
            if is_local
                && attrib
                    .or(prefix)
                    .is_some_and(|a| a.kind == AttribKind::Close)
            {
                if closing {
                    // Reported at the end of the second declaration, as lua5.5 does.
                    let span = span_from(name.span.start, self.prev_end);
                    let line = self.line_of(self.prev_end.saturating_sub(1).max(span.start));
                    return Err(Diagnostic::error(
                        span,
                        line,
                        Code::SYNTAX,
                        "multiple to-be-closed variables in local list",
                    ));
                }
                closing = true;
            }
            names.push(AttName { name, attrib });
            if !self.test_punct(Punct::Comma)? {
                return Ok(names);
            }
        }
    }

    // Labels and jumps.

    /// `::name::`.
    fn label_stat(&mut self) -> PResult<Next> {
        self.advance()?;
        let name = self.name()?;
        self.expect_punct(Punct::ColonColon)?;
        self.end_stmt(StmtKind::Label(name))
    }

    /// `break`.
    fn break_stat(&mut self) -> PResult<Next> {
        if self.func().loops == 0 {
            return Err(self.error_here("break outside loop"));
        }
        self.advance()?;
        self.end_stmt(StmtKind::Break)
    }

    /// `goto name`.
    fn goto_stat(&mut self) -> PResult<Next> {
        self.advance()?;
        let name = self.name()?;
        self.end_stmt(StmtKind::Goto(name))
    }

    // Calls and assignments.

    /// After the expression `e` that starts a statement, or a further assignment target. Lua
    /// 5.4 reads each further target one syntax level deeper, so a long list hits the nesting
    /// limit (ADR-14); `levels` counts them.
    fn target(&mut self, mut targets: Vec<Expr>, mut levels: u32, e: Expr) -> PResult<Next> {
        if targets.is_empty() && !self.is_punct(Punct::Assign) && !self.is_punct(Punct::Comma) {
            return match e.kind {
                ExprKind::Call { .. } | ExprKind::Method { .. } => self.end_stmt(StmtKind::Call(e)),
                _ => Err(self.error_here("syntax error")),
            };
        }
        if !matches!(e.kind, ExprKind::Name(_) | ExprKind::Index { .. }) {
            return Err(self.error_here("syntax error"));
        }
        targets.push(e);
        if self.test_punct(Punct::Comma)? {
            if LUA.is_5_4() {
                levels += 1;
                self.enter()?;
            }
            self.frames.push(Frame::Target { targets, levels });
            return self.primary_expr();
        }
        self.expect_punct(Punct::Assign)?;
        self.expr_list(ListOf::Assign { targets, levels })
    }

    // ---- expressions --------------------------------------------------------------------------

    /// Parses an expression next, for `frame` ([`Self::end_expr`]).
    fn expr(&mut self, frame: Frame) -> PResult<Next> {
        self.frames.push(frame);
        Ok(Next::Operand)
    }

    /// Goes on with what the innermost frame waited for the expression `e` for.
    fn end_expr(&mut self, e: Expr) -> PResult<Next> {
        match self.frames.pop().expect("an expression belongs somewhere") {
            Frame::Unary { op, start } => Ok(Next::Operators(Expr {
                kind: ExprKind::Unary {
                    op,
                    expr: Box::new(e),
                },
                span: span_from(start, self.prev_end),
            })),
            Frame::Binary { op, op_at, lhs } => {
                let start = lhs.span.start;
                Ok(Next::Operators(Expr {
                    kind: ExprKind::Binary {
                        op,
                        op_at,
                        lhs,
                        rhs: Box::new(e),
                    },
                    span: span_from(start, self.prev_end),
                }))
            }
            Frame::Paren { start, line } => self.paren_end(start, line, e),
            Frame::Key(obj) => self.index_end(obj, e),
            Frame::List { mut items, of } => {
                items.push(e);
                if self.test_punct(Punct::Comma)? {
                    return self.expr(Frame::List { items, of });
                }
                self.end_list(of, items)
            }
            Frame::Table(open) => self.field_end(open, e),
            Frame::IfCond { line, arms } => self.if_arm(line, arms, e),
            Frame::WhileCond { line } => self.while_body(line, e),
            Frame::Until { body } => self.end_stmt(StmtKind::Repeat {
                body: *body,
                until: e,
            }),
            Frame::ForRange(range) => self.for_range(range, e),
            _ => unreachable!("only blocks and assignment targets"),
        }
    }

    /// `e {',' e}`, for `of`.
    fn expr_list(&mut self, of: ListOf) -> PResult<Next> {
        self.expr(Frame::List {
            items: Vec::new(),
            of,
        })
    }

    fn end_list(&mut self, of: ListOf, items: Vec<Expr>) -> PResult<Next> {
        match of {
            ListOf::Args { call, line } => self.args_end(call, line, items),
            ListOf::Return => self.return_end(items),
            ListOf::Local { attrib, names } => self.local_end(attrib, names, items),
            ListOf::Global { attrib, names } => self.end_stmt(StmtKind::Global {
                attrib,
                names,
                values: items,
            }),
            ListOf::Assign { targets, levels } => {
                self.depth -= levels;
                self.end_stmt(StmtKind::Assign {
                    targets,
                    values: items,
                })
            }
            ListOf::GenericFor { line, active, vars } => {
                self.generic_for(line, active, vars, items)
            }
        }
    }

    fn unary_op(&self) -> Option<UnOp> {
        Some(match self.tok.kind {
            TokenKind::Keyword(Keyword::Not) => UnOp::Not,
            TokenKind::Punct(Punct::Minus) => UnOp::Neg,
            TokenKind::Punct(Punct::Hash) => UnOp::Len,
            TokenKind::Punct(Punct::Tilde) => UnOp::BNot,
            _ => return None,
        })
    }

    fn binary_op(&self) -> Option<BinOp> {
        Some(match self.tok.kind {
            TokenKind::Keyword(Keyword::Or) => BinOp::Or,
            TokenKind::Keyword(Keyword::And) => BinOp::And,
            TokenKind::Punct(p) => match p {
                Punct::Lt => BinOp::Lt,
                Punct::Gt => BinOp::Gt,
                Punct::LtEq => BinOp::Le,
                Punct::GtEq => BinOp::Ge,
                Punct::NotEq => BinOp::Ne,
                Punct::EqEq => BinOp::Eq,
                Punct::Pipe => BinOp::BOr,
                Punct::Tilde => BinOp::BXor,
                Punct::Amp => BinOp::BAnd,
                Punct::Shl => BinOp::Shl,
                Punct::Shr => BinOp::Shr,
                Punct::DotDot => BinOp::Concat,
                Punct::Plus => BinOp::Add,
                Punct::Minus => BinOp::Sub,
                Punct::Star => BinOp::Mul,
                Punct::Slash => BinOp::Div,
                Punct::SlashSlash => BinOp::IDiv,
                Punct::Percent => BinOp::Mod,
                Punct::Caret => BinOp::Pow,
                _ => return None,
            },
            _ => return None,
        })
    }

    /// An operand: any expression up to its first binary operator, or a unary operator, whose
    /// own operand comes next.
    fn operand(&mut self) -> PResult<Next> {
        self.enter()?;
        let span = self.tok.span;
        if let Some(op) = self.unary_op() {
            self.advance()?;
            return self.expr(Frame::Unary {
                op,
                start: span.start,
            });
        }
        if self.dedented() {
            // A missing expression before the next statement, as in `x =` on its own line.
            return Ok(Next::Operators(self.missing_expr(span)));
        }
        let kind = match self.tok.kind {
            TokenKind::Int(n) => ExprKind::Int(n),
            TokenKind::Float(x) => ExprKind::Float(x),
            TokenKind::Str(s) => ExprKind::Str(s),
            TokenKind::Keyword(Keyword::Nil) => ExprKind::Nil,
            TokenKind::Keyword(Keyword::True) => ExprKind::True,
            TokenKind::Keyword(Keyword::False) => ExprKind::False,
            TokenKind::Punct(Punct::Ellipsis) => {
                if !self.func().vararg {
                    return Err(self.error_here("cannot use '...' outside a vararg function"));
                }
                ExprKind::Vararg
            }
            TokenKind::Punct(Punct::LBrace) => return self.table(None),
            TokenKind::Keyword(Keyword::Function) => {
                let line = self.cur_line();
                self.advance()?;
                return self.func_body(span.start, line, FuncOf::Expr);
            }
            _ => return self.primary_expr(),
        };
        self.advance()?;
        Ok(Next::Operators(Expr { kind, span }))
    }

    /// Precedence climbing: after the operand `e`, takes the binary operator that follows if
    /// it binds tighter than the one waiting for `e`; otherwise `e` is complete.
    fn operators(&mut self, e: Expr) -> PResult<Next> {
        if let Some(op) = self.binary_op() {
            let limit = match self.frames.last() {
                Some(Frame::Unary { .. }) => UNARY_POWER,
                Some(Frame::Binary { op, .. }) => op.binding_power().1,
                _ => 0,
            };
            if op.binding_power().0 > limit {
                let op_at = self.tok.span.start;
                self.advance()?;
                let lhs = Box::new(e);
                return self.expr(Frame::Binary { op, op_at, lhs });
            }
        }
        self.leave();
        self.end_expr(e)
    }

    /// Reports a missing expression at `span` and stands in an error node for it (recovery
    /// only).
    #[cold]
    fn missing_expr(&mut self, span: Span) -> Expr {
        let d = self.error_here("unexpected symbol");
        self.recovered(d);
        Expr {
            kind: ExprKind::Error,
            span: Span::new(span.start, span.start),
        }
    }

    /// A name or a parenthesised expression, which suffixes may follow.
    fn primary_expr(&mut self) -> PResult<Next> {
        let span = self.tok.span;
        match self.tok.kind {
            TokenKind::Name(sym) => {
                self.advance()?;
                Ok(Next::Suffixes(Expr {
                    kind: ExprKind::Name(sym),
                    span,
                }))
            }
            TokenKind::Punct(Punct::LParen) => {
                let line = self.cur_line();
                self.advance()?;
                self.expr(Frame::Paren {
                    start: span.start,
                    line,
                })
            }
            TokenKind::Eof
            | TokenKind::Punct(
                Punct::Semi | Punct::Comma | Punct::RParen | Punct::RBracket | Punct::RBrace,
            )
            | TokenKind::Keyword(
                Keyword::End
                | Keyword::Then
                | Keyword::Do
                | Keyword::Else
                | Keyword::Elseif
                | Keyword::Until,
            ) if self.recover => {
                // A missing expression, as in `local x = )`: what's around it still parses.
                Ok(Next::Suffixes(self.missing_expr(span)))
            }
            _ => Err(self.error_here("unexpected symbol")),
        }
    }

    fn paren_end(&mut self, start: u32, line: u32, inner: Expr) -> PResult<Next> {
        self.expect_match(TokenKind::Punct(Punct::RParen), "(", line)?;
        Ok(Next::Suffixes(Expr {
            kind: ExprKind::Paren(Box::new(inner)),
            span: span_from(start, self.prev_end),
        }))
    }

    /// The `.name`, `[key]`, `:name(args)` and call suffixes after `e`.
    fn suffixes(&mut self, mut e: Expr) -> PResult<Next> {
        loop {
            let method = match self.tok.kind {
                TokenKind::Punct(Punct::Dot) => {
                    self.advance()?;
                    let name = self.name()?;
                    let key = Expr {
                        kind: ExprKind::Str(name.sym),
                        span: name.span,
                    };
                    e = self.index(Box::new(e), key);
                    continue;
                }
                TokenKind::Punct(Punct::LBracket) => {
                    self.advance()?;
                    return self.expr(Frame::Key(Box::new(e)));
                }
                TokenKind::Punct(Punct::Colon) => {
                    self.advance()?;
                    Some(self.name()?)
                }
                TokenKind::Punct(Punct::LParen | Punct::LBrace) | TokenKind::Str(_) => None,
                _ => break,
            };
            let call = OpenCall {
                callee: Box::new(e),
                method,
                args_at: self.tok.span.start,
            };
            match self.tok.kind {
                TokenKind::Str(s) => {
                    let span = self.tok.span;
                    self.advance()?;
                    let kind = ExprKind::Str(s);
                    e = self.call(call, vec![Expr { kind, span }]);
                }
                TokenKind::Punct(Punct::LBrace) => return self.table(Some(call)),
                TokenKind::Punct(Punct::LParen) => {
                    let line = self.cur_line();
                    self.advance()?;
                    if self.is_punct(Punct::RParen) || self.dedented() {
                        return self.args_end(call, line, Vec::new());
                    }
                    return self.expr_list(ListOf::Args { call, line });
                }
                _ => return Err(self.error_here("function arguments expected")),
            }
        }
        match self.frames.last() {
            // A statement starts with a suffixed expression, not with any expression.
            Some(Frame::Target { .. }) => match self.frames.pop() {
                Some(Frame::Target { targets, levels }) => self.target(targets, levels, e),
                _ => unreachable!("just seen"),
            },
            _ => Ok(Next::Operators(e)),
        }
    }

    /// `obj[key]`, up to the current token.
    fn index(&self, obj: Box<Expr>, key: Expr) -> Expr {
        let start = obj.span.start;
        Expr {
            kind: ExprKind::Index {
                obj,
                key: Box::new(key),
            },
            span: span_from(start, self.prev_end),
        }
    }

    fn index_end(&mut self, obj: Box<Expr>, key: Expr) -> PResult<Next> {
        self.expect_punct(Punct::RBracket)?;
        Ok(Next::Suffixes(self.index(obj, key)))
    }

    /// `call` with its arguments, up to the current token.
    fn call(&self, call: OpenCall, args: Vec<Expr>) -> Expr {
        let OpenCall {
            callee,
            method,
            args_at,
        } = call;
        let span = span_from(callee.span.start, self.prev_end);
        let kind = match method {
            None => ExprKind::Call {
                callee,
                args,
                args_at,
            },
            Some(name) => ExprKind::Method {
                obj: callee,
                name,
                args,
                args_at,
            },
        };
        Expr { kind, span }
    }

    fn args_end(&mut self, call: OpenCall, line: u32, args: Vec<Expr>) -> PResult<Next> {
        self.expect_match(TokenKind::Punct(Punct::RParen), "(", line)?;
        Ok(Next::Suffixes(self.call(call, args)))
    }

    // Tables.

    /// `{...}`: an operand, or the argument of `call`.
    fn table(&mut self, call: Option<OpenCall>) -> PResult<Next> {
        let open = Box::new(OpenTable {
            start: self.tok.span.start,
            line: self.cur_line(),
            fields: Vec::new(),
            field: OpenField::Positional,
            call,
        });
        self.advance()?;
        self.field(open)
    }

    /// The next field, or the end of the table.
    fn field(&mut self, mut open: Box<OpenTable>) -> PResult<Next> {
        if self.is_punct(Punct::RBrace) || self.dedented() {
            return self.table_end(*open);
        }
        let named = matches!(self.tok.kind, TokenKind::Name(_))
            && self.peek()? == TokenKind::Punct(Punct::Assign);
        open.field = match self.tok.kind {
            TokenKind::Name(sym) if named => {
                let span = self.tok.span;
                self.advance()?;
                self.advance()?;
                OpenField::Named(Name { sym, span })
            }
            TokenKind::Punct(Punct::LBracket) => {
                self.advance()?;
                OpenField::Key
            }
            _ => OpenField::Positional,
        };
        self.expr(Frame::Table(open))
    }

    /// After a field's value, or its `[key]`.
    fn field_end(&mut self, mut open: Box<OpenTable>, e: Expr) -> PResult<Next> {
        let field = match std::mem::replace(&mut open.field, OpenField::Positional) {
            OpenField::Positional => Field::Positional(e),
            OpenField::Named(name) => Field::Named(name, e),
            OpenField::Key => {
                self.expect_punct(Punct::RBracket)?;
                self.expect_punct(Punct::Assign)?;
                open.field = OpenField::Keyed(e);
                return self.expr(Frame::Table(open));
            }
            OpenField::Keyed(key) => Field::Keyed(key, e),
        };
        open.fields.push(field);
        if self.test_punct(Punct::Comma)? || self.test_punct(Punct::Semi)? {
            return self.field(open);
        }
        self.table_end(*open)
    }

    fn table_end(&mut self, open: OpenTable) -> PResult<Next> {
        self.expect_match(TokenKind::Punct(Punct::RBrace), "{", open.line)?;
        let table = Expr {
            kind: ExprKind::Table(open.fields),
            span: span_from(open.start, self.prev_end),
        };
        Ok(match open.call {
            Some(call) => Next::Suffixes(self.call(call, vec![table])),
            None => Next::Operators(table),
        })
    }
}

/// What the parse loop does next.
enum Next {
    /// Parse the next statement of the innermost block, or end the block.
    Stmt,
    /// Parse an expression, for the innermost frame.
    Operand,
    /// Parse the suffixes of this name, parenthesised expression or call.
    Suffixes(Expr),
    /// Parse the operators after this operand.
    Operators(Expr),
    /// The outermost block has ended.
    Done(Block),
}

/// A construct that has been started, and waits for the expression or block being parsed.
/// The innermost is last in [`Parser::frames`].
enum Frame {
    /// `- e`
    Unary { op: UnOp, start: u32 },
    /// `lhs + e`
    Binary {
        op: BinOp,
        op_at: u32,
        lhs: Box<Expr>,
    },
    /// `(e`
    Paren { start: u32, line: u32 },
    /// `obj[e`
    Key(Box<Expr>),
    /// `items, e`
    List { items: Vec<Expr>, of: ListOf },
    /// `{fields, e`
    Table(Box<OpenTable>),
    /// `targets, e` or a call, at the start of a statement
    Target { targets: Vec<Expr>, levels: u32 },
    /// `if e`, `elseif e`
    IfCond { line: u32, arms: Vec<(Expr, Block)> },
    /// `while e`
    WhileCond { line: u32 },
    /// `repeat body until e`
    Until { body: Box<Block> },
    /// `for var = start, e`
    ForRange(Box<ForRange>),

    /// A block, whose state is the last of [`Parser::blocks`]. The frame below it is what the
    /// block belongs to (one of the following, or nothing for the main block).
    Block,
    /// `do block`
    Do { line: u32 },
    /// `while cond do block`
    WhileBody { line: u32, cond: Box<Expr> },
    /// `repeat block`
    RepeatBody { line: u32 },
    /// `if cond then block`, `elseif cond then block`
    IfArm {
        line: u32,
        arms: Vec<(Expr, Block)>,
        cond: Box<Expr>,
    },
    /// `if ... else block`
    Else { line: u32, arms: Vec<(Expr, Block)> },
    /// `for ... do block`
    ForBody(Box<ForHead>),
    /// `function (params) block`
    Function(Box<OpenFunction>),
}

/// What a list of expressions is for.
enum ListOf {
    Args {
        call: OpenCall,
        line: u32,
    },
    Return,
    Local {
        attrib: Option<Attrib>,
        names: Vec<AttName>,
    },
    Global {
        attrib: Option<Attrib>,
        names: Vec<AttName>,
    },
    Assign {
        targets: Vec<Expr>,
        levels: u32,
    },
    GenericFor {
        line: u32,
        active: u32,
        vars: Vec<Name>,
    },
}

/// A block whose statements are being parsed.
struct OpenBlock {
    stmts: Vec<Stmt>,
    start: u32,
    /// The locals in scope before the block.
    active: u32,
    /// See [`Parser::block_layout`].
    opener: usize,
    indented: bool,
    /// [`Parser::stmt_start`] and [`Parser::stmt_indent`] outside the block.
    outer: (u32, usize),
    /// Where the statement being parsed starts, and the parser's state there, to go back to
    /// when it fails: nesting depth, open functions, and [`Parser::func_counts`].
    stmt_at: u32,
    depth: u32,
    funcs: usize,
    counts: (u32, u32),
}

/// A call whose arguments are being parsed.
struct OpenCall {
    callee: Box<Expr>,
    method: Option<Name>,
    args_at: u32,
}

/// A table constructor whose field `field` is being parsed.
struct OpenTable {
    start: u32,
    line: u32,
    fields: Vec<Field>,
    field: OpenField,
    /// The call the table is the argument of (`f{...}`).
    call: Option<OpenCall>,
}

enum OpenField {
    /// `e`
    Positional,
    /// `name = e`
    Named(Name),
    /// `[e`
    Key,
    /// `[key] = e`
    Keyed(Expr),
}

/// A numeric `for` whose values are being parsed.
struct ForRange {
    line: u32,
    /// The locals in scope before the statement.
    active: u32,
    var: Name,
    start: Option<Expr>,
    limit: Option<Expr>,
}

/// A `for` loop whose body is being parsed.
struct ForHead {
    line: u32,
    /// The locals in scope before the statement.
    active: u32,
    kind: ForKind,
}

enum ForKind {
    Numeric {
        var: Name,
        start: Expr,
        limit: Expr,
        step: Option<Expr>,
        do_at: u32,
    },
    Generic {
        vars: Vec<Name>,
        exprs: Vec<Expr>,
    },
}

/// A function whose body is being parsed.
struct OpenFunction {
    start: u32,
    line: u32,
    params: Vec<Name>,
    vararg: Option<VarargParam>,
    of: FuncOf,
}

/// What a function is part of.
enum FuncOf {
    /// `function a.b:c`
    Path(FuncPath),
    /// `local function name`
    Local(Name),
    /// `global function name`
    Global(Name),
    /// `function` in an expression
    Expr,
}

/// Whether `src` has an indented line, or no line starting with `end` (see `Parser::layout`).
fn uses_layout(src: &[u8]) -> bool {
    let mut flush_end = false;
    for line in src.split(|&c| c == b'\n') {
        match line {
            [b' ' | b'\t', ..] => return true,
            [b'e', b'n', b'd', rest @ ..] => {
                flush_end |= !rest
                    .first()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
            }
            _ => {}
        }
    }
    !flush_end
}

/// How a token changes the nesting of blocks and brackets: `function`, `if`, `do`, `repeat`
/// and opening brackets open one (`while` and `for` open theirs with `do`); `end`, `until`
/// and closing brackets close one.
fn block_delta(kind: TokenKind) -> i8 {
    match kind {
        TokenKind::Keyword(Keyword::Function | Keyword::If | Keyword::Do | Keyword::Repeat)
        | TokenKind::Punct(Punct::LParen | Punct::LBracket | Punct::LBrace) => 1,
        TokenKind::Keyword(Keyword::End | Keyword::Until)
        | TokenKind::Punct(Punct::RParen | Punct::RBracket | Punct::RBrace) => -1,
        _ => 0,
    }
}

/// How many blocks and brackets the source between `start` and `end` leaves open (for error
/// recovery; lexed again with a throwaway lexer).
fn open_blocks(src: &[u8], start: u32, end: u32) -> u32 {
    let mut lx = Lexer::new(&src[..end as usize]);
    lx.seek(start);
    let mut depth = 0u32;
    while let Ok(t) = lx.next_token() {
        match block_delta(t.kind) {
            _ if t.kind == TokenKind::Eof => break,
            1 => depth += 1,
            -1 => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    depth
}

/// Whether a `<const>` local initialized with `e` is a compile-time constant, which lua5.5
/// gives no place among the function's locals: a literal, or arithmetic folded from them.
fn is_constant(e: &Expr) -> bool {
    let mut e = e;
    while let ExprKind::Paren(inner) = &e.kind {
        e = inner;
    }
    match e.kind {
        ExprKind::Nil | ExprKind::True | ExprKind::False | ExprKind::Str(_) => true,
        _ => is_number(e),
    }
}

/// Whether `e` folds to a number constant.
fn is_number(e: &Expr) -> bool {
    let mut parts = vec![e];
    while let Some(e) = parts.pop() {
        match &e.kind {
            ExprKind::Int(_) | ExprKind::Float(_) => {}
            ExprKind::Paren(expr)
            | ExprKind::Unary {
                op: UnOp::Neg,
                expr,
            } => parts.push(expr),
            ExprKind::Binary {
                op: BinOp::Add | BinOp::Sub | BinOp::Mul,
                lhs,
                rhs,
                ..
            } => parts.extend([&**lhs, &**rhs]),
            _ => return false,
        }
    }
    true
}

/// How an error message shows `tok`, lexed by `lx`.
pub(crate) fn near_token(lx: &Lexer<'_>, tok: Token) -> Near {
    match tok.kind {
        TokenKind::Eof => Near::Eof,
        TokenKind::Keyword(k) => Near::Text(k.as_str().as_bytes().to_vec()),
        TokenKind::Punct(p) => Near::Text(p.as_str().as_bytes().to_vec()),
        TokenKind::Other(c) if c.is_ascii_graphic() => Near::Text(vec![c]),
        TokenKind::Other(c) => Near::Text(format!("<\\{c}>").into_bytes()),
        // The reference shows a string as its delimiters around the decoded contents.
        TokenKind::Str(id) => {
            let raw = lx.text(tok.span);
            let contents = lx.strings().get(id);
            let open = if raw[0] == b'[' {
                1 + raw[1..].iter().take_while(|&&c| c == b'=').count() + 1
            } else {
                1
            };
            let mut text = raw[..open].to_vec();
            text.extend_from_slice(contents);
            text.extend_from_slice(&raw[raw.len() - open..]);
            Near::Text(text)
        }
        TokenKind::Name(_) | TokenKind::Int(_) | TokenKind::Float(_) => {
            Near::Text(lx.text(tok.span).to_vec())
        }
    }
}
