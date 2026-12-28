//! The syntax-only AST.
//!
//! Every construct is kept as written, with spans, so tools can use the parser without the
//! compiler. Names are not resolved here; lowering does that. The tree is short-lived (dropped
//! after lowering), so it favours simplicity over layout.

use orbit_hir::{SourceInfo, Span, StrId, StringPool};

/// A parsed chunk plus the pools its tokens were interned into.
#[derive(Debug)]
pub struct Ast {
    pub chunk: Chunk,
    pub strings: StringPool,
    pub source: SourceInfo,
    /// Every comment in source order, when
    /// [`ParseOptions::keep_trivia`](crate::ParseOptions) is set (empty otherwise).
    pub comments: Vec<Comment>,
}

/// One comment. The span covers all of it, `--` and any long brackets included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Comment {
    pub kind: CommentKind,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommentKind {
    /// `-- ...`.
    Line,
    /// `--[[ ... ]]` (any level).
    Block,
    /// `--- ...`, the documentation and annotation comments Lua tools use (`---@param`).
    /// `----` is not one.
    Doc,
}

#[derive(Debug)]
pub struct Chunk {
    pub body: Block,
    pub span: Span,
}

#[derive(Debug)]
pub struct Block {
    pub stmts: Vec<Stmt>,
    pub ret: Option<Return>,
    pub span: Span,
}

#[derive(Debug)]
pub struct Return {
    pub values: Vec<Expr>,
    pub span: Span,
}

/// An identifier as written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Name {
    pub sym: StrId,
    pub span: Span,
}

/// A declared name with an optional attribute: `x <const>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttName {
    pub name: Name,
    pub attrib: Option<Attrib>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attrib {
    pub kind: AttribKind,
    /// Covers `<name>`.
    pub span: Span,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttribKind {
    Const,
    Close,
}

#[derive(Debug)]
pub struct Stmt {
    pub kind: StmtKind,
    pub span: Span,
}

#[derive(Debug)]
pub enum StmtKind {
    /// `local [<attrib>] a [<attrib>], b = ...`. `attrib` is the prefix attribute (5.5), which
    /// applies to every name.
    Local {
        attrib: Option<Attrib>,
        names: Vec<AttName>,
        values: Vec<Expr>,
    },
    Assign {
        targets: Vec<Expr>,
        values: Vec<Expr>,
    },
    /// A function or method call used as a statement.
    Call(Expr),
    Do(Block),
    While {
        cond: Expr,
        body: Block,
    },
    Repeat {
        body: Block,
        until: Expr,
    },
    If {
        arms: Vec<(Expr, Block)>,
        else_: Option<Block>,
    },
    NumericFor {
        var: Name,
        start: Expr,
        limit: Expr,
        step: Option<Expr>,
        /// Where `do` starts: the loop's checks report errors at its line.
        do_at: u32,
        body: Block,
    },
    GenericFor {
        vars: Vec<Name>,
        exprs: Vec<Expr>,
        body: Block,
    },
    /// `function a.b:c () end`.
    Function {
        path: FuncPath,
        func: FuncBody,
    },
    LocalFunction {
        name: Name,
        func: FuncBody,
    },
    Break,
    Goto(Name),
    Label(Name),
    /// `global [<attrib>] a [<attrib>], b [= ...]` (5.5).
    Global {
        attrib: Option<Attrib>,
        names: Vec<AttName>,
        values: Vec<Expr>,
    },
    /// `global function f () end` (5.5).
    GlobalFunction {
        name: Name,
        func: FuncBody,
    },
    /// `global [<attrib>] *` (5.5).
    GlobalAll {
        attrib: Option<Attrib>,
    },
    /// A statement that failed to parse (only with
    /// [`ParseOptions::recover`](crate::ParseOptions)); the span covers what was skipped.
    Error,
}

/// The name of a `function` statement: `a.b.c:m`.
#[derive(Debug)]
pub struct FuncPath {
    pub base: Name,
    pub fields: Vec<Name>,
    pub method: Option<Name>,
}

#[derive(Debug)]
pub struct FuncBody {
    pub params: Vec<Name>,
    /// Present when the parameter list ends in `...` (or `...name`, a 5.5 named vararg).
    pub vararg: Option<VarargParam>,
    pub body: Block,
    /// From `function` (or the name after it) to `end`.
    pub span: Span,
}

#[derive(Clone, Copy, Debug)]
pub struct VarargParam {
    pub name: Option<Name>,
    pub span: Span,
}

#[derive(Debug)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

impl Expr {
    /// The left operand of a chain link: the object of an index or method call, the callee
    /// of a call, the left side of a binary operator. The parser builds chains (`a + b + c`,
    /// `a.b(c)[d]`) in a loop, but they become trees as deep as they are long, so passes over
    /// the tree walk them with a loop rather than recursing once per link.
    pub fn chain_lhs(&self) -> Option<&Expr> {
        match &self.kind {
            ExprKind::Index { obj, .. } | ExprKind::Method { obj, .. } => Some(obj),
            ExprKind::Call { callee, .. } => Some(callee),
            ExprKind::Binary { lhs, .. } => Some(lhs),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum ExprKind {
    Nil,
    True,
    False,
    Int(i64),
    Float(f64),
    Str(StrId),
    Vararg,
    Name(StrId),
    Index {
        obj: Box<Expr>,
        key: Box<Expr>,
    },
    /// `args_at` is where the arguments start (`(`, `{` or a string): the call reports
    /// errors at its line.
    Call {
        callee: Box<Expr>,
        args: Vec<Expr>,
        args_at: u32,
    },
    Method {
        obj: Box<Expr>,
        name: Name,
        args: Vec<Expr>,
        args_at: u32,
    },
    Function(Box<FuncBody>),
    Table(Vec<Field>),
    /// `op_at` is where the operator token starts.
    Binary {
        op: BinOp,
        op_at: u32,
        lhs: Box<Expr>,
        rhs: Box<Expr>,
    },
    Unary {
        op: UnOp,
        expr: Box<Expr>,
    },
    Paren(Box<Expr>),
    /// A missing expression (only with [`ParseOptions::recover`](crate::ParseOptions)), as
    /// in `local x = )`. The span is empty, at the token where the expression should start.
    Error,
}

#[derive(Debug)]
pub enum Field {
    /// `v`
    Positional(Expr),
    /// `name = v`
    Named(Name, Expr),
    /// `[k] = v`
    Keyed(Expr, Expr),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Or,
    And,
    Lt,
    Gt,
    Le,
    Ge,
    Ne,
    Eq,
    BOr,
    BXor,
    BAnd,
    Shl,
    Shr,
    Concat,
    Add,
    Sub,
    Mul,
    Div,
    IDiv,
    Mod,
    Pow,
}

impl BinOp {
    /// Left and right binding power, from the manual's precedence table (low to high):
    /// `or`, `and`, comparison, `|`, `~`, `&`, shift, `..` (right), `+ -`, `* / // %`,
    /// unary operators, `^` (right).
    pub fn binding_power(self) -> (u8, u8) {
        use BinOp::*;
        match self {
            Or => (1, 1),
            And => (2, 2),
            Lt | Gt | Le | Ge | Ne | Eq => (3, 3),
            BOr => (4, 4),
            BXor => (5, 5),
            BAnd => (6, 6),
            Shl | Shr => (7, 7),
            Concat => (9, 8),
            Add | Sub => (10, 10),
            Mul | Div | IDiv | Mod => (11, 11),
            Pow => (14, 13),
        }
    }

    pub fn as_str(self) -> &'static str {
        use BinOp::*;
        match self {
            Or => "or",
            And => "and",
            Lt => "<",
            Gt => ">",
            Le => "<=",
            Ge => ">=",
            Ne => "~=",
            Eq => "==",
            BOr => "|",
            BXor => "~",
            BAnd => "&",
            Shl => "<<",
            Shr => ">>",
            Concat => "..",
            Add => "+",
            Sub => "-",
            Mul => "*",
            Div => "/",
            IDiv => "//",
            Mod => "%",
            Pow => "^",
        }
    }

    pub fn is_bitwise(self) -> bool {
        matches!(
            self,
            BinOp::BOr | BinOp::BXor | BinOp::BAnd | BinOp::Shl | BinOp::Shr
        )
    }
}

/// Binding power of the unary operators' operand.
pub const UNARY_POWER: u8 = 12;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Neg,
    Not,
    Len,
    BNot,
}

impl UnOp {
    pub fn as_str(self) -> &'static str {
        match self {
            UnOp::Neg => "-",
            UnOp::Not => "not",
            UnOp::Len => "#",
            UnOp::BNot => "~",
        }
    }
}

// ---- dropping ---------------------------------------------------------------------------------
//
// A tree is as deep as the source nests, so dropping it must not recurse: a node's `Drop` first
// moves everything below it that has parts of its own into a list, and takes those apart one at a
// time. The nodes left in place have only leaves below them.

impl Drop for Expr {
    fn drop(&mut self) {
        if !self.kind.is_leaf() {
            let mut parts = Parts::default();
            parts.of_expr(self);
            parts.drop_all();
        }
    }
}

impl Drop for Block {
    fn drop(&mut self) {
        let mut parts = Parts::default();
        parts.of_block(self);
        parts.drop_all();
    }
}

impl ExprKind {
    fn is_leaf(&self) -> bool {
        matches!(
            self,
            ExprKind::Nil
                | ExprKind::True
                | ExprKind::False
                | ExprKind::Int(_)
                | ExprKind::Float(_)
                | ExprKind::Str(_)
                | ExprKind::Vararg
                | ExprKind::Name(_)
                | ExprKind::Error
        )
    }
}

/// Parts of a tree being dropped.
#[derive(Default)]
struct Parts {
    exprs: Vec<Expr>,
    blocks: Vec<Block>,
}

impl Parts {
    fn drop_all(&mut self) {
        loop {
            if let Some(mut e) = self.exprs.pop() {
                self.of_expr(&mut e);
            } else if let Some(mut b) = self.blocks.pop() {
                self.of_block(&mut b);
            } else {
                return;
            }
        }
    }

    fn take(&mut self, e: &mut Expr) {
        if !e.kind.is_leaf() {
            let kind = std::mem::replace(&mut e.kind, ExprKind::Nil);
            self.exprs.push(Expr { kind, span: e.span });
        }
    }

    fn take_all(&mut self, exprs: &mut [Expr]) {
        exprs.iter_mut().for_each(|e| self.take(e));
    }

    fn take_block(&mut self, b: &mut Block) {
        if !b.stmts.is_empty() || b.ret.is_some() {
            self.blocks.push(Block {
                stmts: std::mem::take(&mut b.stmts),
                ret: b.ret.take(),
                span: b.span,
            });
        }
    }

    fn of_expr(&mut self, e: &mut Expr) {
        match &mut e.kind {
            ExprKind::Index { obj: a, key: b } | ExprKind::Binary { lhs: a, rhs: b, .. } => {
                self.take(a);
                self.take(b);
            }
            ExprKind::Call {
                callee: e, args, ..
            }
            | ExprKind::Method { obj: e, args, .. } => {
                self.take(e);
                self.take_all(args);
            }
            ExprKind::Function(f) => self.take_block(&mut f.body),
            ExprKind::Table(fields) => {
                for field in fields {
                    match field {
                        Field::Positional(v) | Field::Named(_, v) => self.take(v),
                        Field::Keyed(k, v) => {
                            self.take(k);
                            self.take(v);
                        }
                    }
                }
            }
            ExprKind::Unary { expr, .. } | ExprKind::Paren(expr) => self.take(expr),
            _ => {}
        }
    }

    fn of_block(&mut self, b: &mut Block) {
        for s in &mut b.stmts {
            match &mut s.kind {
                StmtKind::Local { values, .. } | StmtKind::Global { values, .. } => {
                    self.take_all(values)
                }
                StmtKind::Assign { targets, values } => {
                    self.take_all(targets);
                    self.take_all(values);
                }
                StmtKind::Call(e) => self.take(e),
                StmtKind::Do(body) => self.take_block(body),
                StmtKind::While { cond: e, body } | StmtKind::Repeat { body, until: e } => {
                    self.take(e);
                    self.take_block(body);
                }
                StmtKind::If { arms, else_ } => {
                    for (cond, body) in arms {
                        self.take(cond);
                        self.take_block(body);
                    }
                    if let Some(body) = else_ {
                        self.take_block(body);
                    }
                }
                StmtKind::NumericFor {
                    start,
                    limit,
                    step,
                    body,
                    ..
                } => {
                    self.take(start);
                    self.take(limit);
                    if let Some(step) = step {
                        self.take(step);
                    }
                    self.take_block(body);
                }
                StmtKind::GenericFor { exprs, body, .. } => {
                    self.take_all(exprs);
                    self.take_block(body);
                }
                StmtKind::Function { func, .. }
                | StmtKind::LocalFunction { func, .. }
                | StmtKind::GlobalFunction { func, .. } => self.take_block(&mut func.body),
                StmtKind::Break
                | StmtKind::Goto(_)
                | StmtKind::Label(_)
                | StmtKind::GlobalAll { .. }
                | StmtKind::Error => {}
            }
        }
        if let Some(ret) = &mut b.ret {
            self.take_all(&mut ret.values);
        }
    }
}
