//! The walk over a module's source.
//!
//! Parsing a construct has work to do between and after its parts, which is naturally a
//! recursion. Here it is a loop over a stack of [`Task`]s instead, so that how deeply a program
//! nests is limited by memory and not by the native stack.
//!
//! A method that parses an expression, a block or a statement therefore only *starts* it, and
//! takes what comes after as a closure:
//!
//! ```ignore
//! /// `e[key]`, at `[`.
//! fn index_suffix(&mut self, e: Expr, ctx: Ctx) -> PResult<Next> {
//!     self.advance()?;
//!     self.expr(move |p, key| {
//!         p.expect(Punct::RBracket)?;
//!         // ...
//!     })
//! }
//! ```
//!
//! Such a method says what to parse [`Next`], and must be the last thing its caller does.
//! Types and patterns hold no expressions, so `type_of` (a loop of its own) and `pattern` (whose
//! depth is limited) have parsed them when they return.
//!
//! The constructs that parsing can resume in after an error (a block, an `impl`, a `match`, a
//! template) stay on the stack, as tasks of their own, while their statements, members, arms
//! or holes are parsed. An error drops the tasks above the innermost of them, which then
//! reports it and goes on ([`Parser::resume`]).

use super::*;

/// What to parse next.
pub(super) enum Next {
    /// The rest of the innermost block.
    Stmts,
    /// A statement, or a block's tail expression, for [`Parser::end_stmt`].
    Stmt,
    /// The rest of the innermost `impl`.
    Members,
    /// An expression, including a trailing range (`a..b`).
    Expr(Ctx),
    /// An expression of operators that bind at least this tightly.
    Binary(u8, Ctx),
    /// An operand with its prefix operators and suffixes.
    Operand(Ctx),
    /// The suffixes of this expression.
    Suffixes(Expr, Ctx),
    /// Nothing: this is the whole expression being parsed, for the innermost task.
    Give(Expr),
    /// Nothing: this is the module.
    Done(Block),
}

/// What to do after a part of a construct, which is a `T`.
pub(super) type Then<'a, T> = Box<dyn FnOnce(&mut Parser<'a>, T) -> PResult<Next>>;

/// A construct that has been started. The innermost is last in [`Parser::tasks`].
pub(super) enum Task<'a> {
    // Waiting for an expression.
    /// `lhs`, before its operators.
    Operators(Level),
    /// `lhs op rhs`.
    Rhs {
        level: Level,
        lhs: Box<Expr>,
        op: BinOp,
        op_at: u32,
    },
    /// An operand, before its suffixes.
    Suffixes(Ctx),
    /// `items, item` up to `close`.
    List {
        items: Vec<Expr>,
        close: Punct,
        then: Then<'a, Items>,
    },
    /// Anything else that waits for an expression.
    Then(Then<'a, Expr>),

    // Constructs to resume in after an error.
    /// A block or the module, waiting for a statement.
    Block(Box<OpenBlock<'a>>),
    /// An `impl`, waiting for a member.
    Impl(Box<OpenImpl>),
    /// A `match`, waiting for an arm.
    Match(Box<OpenMatch>),
    /// A template, waiting for a hole's expression.
    Template(Box<OpenTemplate>),

    /// `scope stmt`, waiting for the statement.
    Scope { start: u32 },
}

/// Operators being parsed: `lhs op rhs op rhs ...`.
#[derive(Clone, Copy)]
pub(super) struct Level {
    /// Where the first operand starts.
    pub start: u32,
    /// How tightly the operators have to bind.
    pub min_bp: u8,
    /// The last comparison, to reject chained ones.
    pub last_cmp: Option<BinOp>,
    pub ctx: Ctx,
    /// Whether a range (`lhs..end`) may follow.
    pub range: bool,
}

/// Expressions between brackets.
pub(super) struct Items {
    pub items: Vec<Expr>,
    pub trailing_comma: bool,
}

pub(super) struct OpenBlock<'a> {
    pub stmts: Vec<Stmt>,
    /// The `{`, except for the module.
    pub open: Option<u32>,
    /// Where the statement being parsed starts.
    pub stmt_start: u32,
    pub then: Then<'a, Block>,
}

pub(super) struct OpenImpl {
    pub head: ItemHead,
    pub decl: ImplDecl,
    /// The `{`.
    pub open: u32,
    /// Where the member being parsed starts.
    pub member_start: u32,
}

pub(super) struct OpenMatch {
    pub start: u32,
    pub scrutinee: Box<Expr>,
    /// The `{`.
    pub open: u32,
    pub arms: Vec<Arm>,
    /// Where the arm being parsed starts.
    pub arm_start: u32,
}

pub(super) struct OpenTemplate {
    pub span: Span,
    pub pieces: Vec<TemplatePiece>,
    pub parts: std::vec::IntoIter<TemplatePart>,
    /// The hole being parsed.
    pub hole: Option<OpenHole>,
}

/// A template hole, and the parser's position after the template.
pub(super) struct OpenHole {
    pub span: Span,
    pub spec: Option<FormatSpec>,
    pub tok: Token,
    pub ahead: Option<Token>,
    pub prev_end: u32,
    pub lexer: (usize, usize),
}

impl<'a> Parser<'a> {
    /// Parses the module, from its first token.
    pub(super) fn run(&mut self) -> PResult<Block> {
        let mut next = self.open_block(None, |_, module| Ok(Next::Done(module)))?;
        loop {
            let step = match next {
                _ if self.tasks.len() > self.max_depth => Err(self.too_deep()),
                Next::Stmts => self.stmts(),
                Next::Stmt => self.statement(),
                Next::Members => self.members(),
                Next::Expr(ctx) => self.level(0, ctx, true),
                Next::Binary(min_bp, ctx) => self.level(min_bp, ctx, false),
                Next::Operand(ctx) => self.operand(ctx),
                Next::Suffixes(e, ctx) => self.suffixes(e, ctx),
                Next::Give(e) => self.give(e),
                Next::Done(module) => return Ok(module),
            };
            next = match step {
                Ok(next) => next,
                Err(d) => self.resume(d)?,
            };
        }
    }

    #[cold]
    pub(super) fn too_deep(&mut self) -> Diagnostic {
        self.gave_up = true;
        self.error(self.tok.span, "expression or block nested too deeply")
    }

    /// Goes on with the innermost task, which waits for the expression `e`.
    fn give(&mut self, e: Expr) -> PResult<Next> {
        match self.tasks.pop().expect("an expression belongs somewhere") {
            Task::Operators(level) => self.operators(level, e),
            Task::Rhs {
                level,
                lhs,
                op,
                op_at,
            } => {
                let kind = ExprKind::Binary {
                    op,
                    op_at,
                    lhs,
                    rhs: Box::new(e),
                };
                let span = self.span_from(level.start);
                self.operators(level, Expr { kind, span })
            }
            Task::Suffixes(ctx) => self.suffixes(e, ctx),
            Task::List {
                mut items,
                close,
                then,
            } => {
                items.push(e);
                let trailing_comma = self.eat(Punct::Comma)?;
                if trailing_comma && !self.is(close) {
                    self.tasks.push(Task::List { items, close, then });
                    return self.level(0, Ctx::Normal, true);
                }
                self.expect(close)?;
                then(
                    self,
                    Items {
                        items,
                        trailing_comma,
                    },
                )
            }
            Task::Then(then) => then(self, e),
            Task::Template(t) => self.hole_end(t, Ok(e)),
            _ => unreachable!("the innermost task waits for something else"),
        }
    }

    /// After the error `d`: gives it back, or when recovering, goes on after what is broken, in
    /// the innermost construct that can.
    #[cold]
    fn resume(&mut self, mut d: Diagnostic) -> PResult<Next> {
        if !self.recover || self.gave_up {
            return Err(d);
        }
        loop {
            let step = match self.tasks.last().expect("the module's block") {
                Task::Block(_) => self.broken_stmt(d),
                Task::Impl(_) => self.broken_member(d),
                Task::Match(_) => self.broken_arm(d),
                _ => match self.tasks.pop() {
                    Some(Task::Template(t)) => self.hole_end(t, Err(d)),
                    _ => Err(d),
                },
            };
            match step {
                Ok(next) => return Ok(next),
                Err(another) => d = another,
            }
        }
    }

    /// Runs `then` with the expression that is started next.
    pub(super) fn then(&mut self, then: impl FnOnce(&mut Self, Expr) -> PResult<Next> + 'static) {
        self.tasks.push(Task::Then(Box::new(then)));
    }

    pub(super) fn open_block(
        &mut self,
        open: Option<u32>,
        then: impl FnOnce(&mut Self, Block) -> PResult<Next> + 'static,
    ) -> PResult<Next> {
        self.tasks.push(Task::Block(Box::new(OpenBlock {
            stmts: Vec::new(),
            open,
            stmt_start: self.tok.span.start,
            then: Box::new(then),
        })));
        Ok(Next::Stmts)
    }

    /// The innermost task, when it is a block.
    pub(super) fn innermost_block(&mut self) -> &mut OpenBlock<'a> {
        match self.tasks.last_mut() {
            Some(Task::Block(b)) => b,
            _ => unreachable!("in a block"),
        }
    }

    /// The innermost task, when it is an `impl`.
    pub(super) fn innermost_impl(&mut self) -> &mut OpenImpl {
        match self.tasks.last_mut() {
            Some(Task::Impl(i)) => i,
            _ => unreachable!("in an `impl`"),
        }
    }

    /// The innermost task, when it is a `match`.
    pub(super) fn innermost_match(&mut self) -> &mut OpenMatch {
        match self.tasks.last_mut() {
            Some(Task::Match(m)) => m,
            _ => unreachable!("in a `match`"),
        }
    }
}
