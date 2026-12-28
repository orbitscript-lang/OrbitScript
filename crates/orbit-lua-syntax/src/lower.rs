//! Lowering: resolves Lua's scoping rules and builds the shared HIR.
//!
//! One walk over the AST builds one `hir::Function` per function body. The walk is a loop over a
//! stack of [`Task`]s, not a recursion, so that how deeply a chunk nests is limited by memory and
//! not by the native stack: starting a construct pushes a task for each of its parts and one
//! that finishes it, which finds the parts' results on the result stacks. Names resolve to a local
//! of the current function, a local of an enclosing function (`Outer`, which the HIR's capture
//! analysis turns into captures), or a global, following Lua 5.5's `global` declarations and
//! `_ENV`.

use orbit_hir as hir;
use orbit_hir::{BlockId, ExprId, FuncId, FunctionName, LabelId, LocalId, LocalKind, Span, StrId};
use orbit_lua_version::LUA;

use crate::ast::{self, Ast, AttribKind, ExprKind, Field, StmtKind};
use crate::lexer::Lexer;
use crate::parser::near_token;
use orbit_hir::{Code, Diagnostic};

/// Most upvalues one function may have, as in lua5.5 (`_ENV` counts when the function uses a
/// global).
const MAX_UPVALUES: usize = 255;

/// Lowers a parsed chunk to HIR, before the HIR's shared analysis (`orbit_hir::analyze`).
/// `src` is the chunk's source text, which error messages quote.
pub fn lower(ast: Ast, src: &[u8]) -> Result<hir::Chunk, Diagnostic> {
    let Ast {
        chunk,
        strings,
        source,
        ..
    } = ast;
    let body = &chunk.body;
    let mut lx = Lowerer {
        chunk: hir::Chunk {
            source,
            strings,
            functions: Vec::new(),
        },
        funcs: Vec::new(),
        src,
        sym_self: StrId(0),
        sym_env: StrId(0),
        tasks: Vec::new(),
        exprs: Vec::new(),
        places: Vec::new(),
        blocks: Vec::new(),
    };
    lx.sym_self = lx.chunk.strings.intern(b"self");
    lx.sym_env = lx.chunk.strings.intern(b"_ENV");
    let main = lx.begin_function(FunctionName::Main, chunk.span);
    lx.cur().f.is_vararg = true;
    lx.block(body);
    lx.run()?;
    lx.end_function(main);
    Ok(lx.chunk)
}

struct FnCtx {
    id: FuncId,
    f: hir::Function,
    /// The enclosing functions' variables this one uses, as lua5.5 counts its upvalues.
    upvalues: hir::SeededSet<Upvalue>,
    /// Innermost last. Each scope lists the declarations made in it, in order.
    scopes: Vec<Vec<Entry>>,
    /// `goto` bookkeeping for each block being lowered, innermost last.
    blocks: Vec<LabelBlock>,
}

/// A block being lowered, with what `goto` resolution needs to know about it.
struct LabelBlock {
    stmts: Vec<hir::StmtId>,
    /// Labels placed so far.
    labels: Vec<PlacedLabel>,
    /// Gotos waiting for a label further on, in this block or an enclosing one.
    pending: Vec<PendingGoto>,
    /// The declarations in the block: statement index and the first name declared.
    decls: Vec<(usize, String)>,
    /// A label at this statement index or later is at the end of the block (only labels
    /// follow it), so it is outside the scope of the block's declarations.
    void_tail: usize,
    /// For each statement, where its run of consecutive labels starts.
    run_start: Vec<usize>,
    /// The statement being lowered.
    current: usize,
    /// The line of the block's last token, where its `goto` errors are reported.
    end_line: u32,
    /// The `goto` that jumps into a declaration's scope, reported when the block closes, with
    /// the run of labels its target is in.
    scope_error: Option<(String, usize)>,
}

struct PlacedLabel {
    name: StrId,
    id: LabelId,
    index: usize,
    line: u32,
}

struct PendingGoto {
    name: StrId,
    stmt: hir::StmtId,
    line: u32,
    /// The statement of the block it waits in that contains the `goto`.
    index: usize,
}

/// A variable a function reaches in an enclosing function.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Upvalue {
    /// The chunk's `_ENV`, used for globals.
    Env,
    Local(FuncId, LocalId),
}

/// One declaration in a scope.
#[derive(Clone, Copy)]
enum Entry {
    Local(StrId, LocalId),
    /// `global x`, read-only with `<const>`.
    Global {
        name: StrId,
        constant: bool,
    },
    /// `global *`: every name not declared otherwise is a global.
    GlobalAll {
        constant: bool,
    },
}

struct Lowerer<'a> {
    chunk: hir::Chunk,
    /// Functions being lowered, innermost last.
    funcs: Vec<FnCtx>,
    src: &'a [u8],
    sym_self: StrId,
    sym_env: StrId,
    /// What is left to do, the next task last.
    tasks: Vec<Task<'a>>,
    // The results of the tasks done, for the tasks that finish the constructs they are part of.
    exprs: Vec<ExprId>,
    places: Vec<hir::Place>,
    blocks: Vec<BlockId>,
}

/// A step of the walk over the AST.
enum Task<'a> {
    /// Lowers an expression to an id on [`Lowerer::exprs`].
    Expr(&'a ast::Expr),
    /// Finishes an expression whose parts are lowered.
    EndExpr(&'a ast::Expr),
    /// A string constant: the key of a `name = value` table field.
    Key(ast::Name),
    /// An assignment target, whose object and key (if it is an index) are lowered.
    Place(&'a ast::Expr),
    /// Lowers a block in its own scope to an id on [`Lowerer::blocks`].
    Block(&'a ast::Block),
    /// The statements of the innermost open block from this one on.
    Stmts(&'a ast::Block, usize),
    /// Finishes a block.
    EndBlock(&'a ast::Block),
    /// Finishes a statement whose parts are lowered.
    EndStmt(&'a ast::Stmt),
    EndReturn(&'a ast::Return),
    /// Declares a `for` loop's variables, its expressions being lowered, and lowers its body.
    ForBody(&'a ast::Stmt),
    EndNumericFor(&'a ast::Stmt, LocalId),
    EndGenericFor(&'a ast::Stmt, Vec<LocalId>, [LocalId; 4]),
    /// Finishes a function and what it is part of.
    EndFunction(FuncId, FuncUse<'a>),
}

/// What a function being lowered is part of.
enum FuncUse<'a> {
    /// A function expression with this span.
    Expr(Span),
    /// `function a.b.c()`, the value of this place.
    Path(&'a ast::Stmt, hir::Place),
    /// `local function`.
    Local(&'a ast::Stmt, LocalId),
    /// `global function`.
    Global(&'a ast::Stmt, hir::Place),
}

type LResult<T> = Result<T, Diagnostic>;

/// Where a name refers to.
enum Resolved {
    Local(LocalId),
    Outer {
        func: FuncId,
        local: LocalId,
    },
    Global {
        constant: bool,
    },
    /// A `global` declaration is in scope, and none covers the name.
    Undeclared,
}

/// Which `_ENV` a global access goes through.
enum Env {
    /// The chunk's own environment.
    Chunk,
    /// A local (or enclosing function's local) named `_ENV`.
    Local(hir::ExprKind),
    /// `global _ENV` is in scope.
    Declared,
}

impl<'a> Lowerer<'a> {
    // ---- functions, scopes and names ----------------------------------------------------------

    fn cur(&mut self) -> &mut FnCtx {
        self.funcs.last_mut().expect("function being lowered")
    }

    fn f(&mut self) -> &mut hir::Function {
        &mut self.cur().f
    }

    /// Reserves a function id (so children can name their parent) and starts building it.
    fn begin_function(&mut self, name: FunctionName, span: Span) -> FuncId {
        let parent = self.funcs.last().map(|c| c.id);
        let (id, f) = self.chunk.begin_function(name, span, parent);
        self.funcs.push(FnCtx {
            id,
            f,
            upvalues: hir::SeededSet::with_hasher(self.chunk.strings.seed()),
            scopes: vec![Vec::new()],
            blocks: Vec::new(),
        });
        id
    }

    fn end_function(&mut self, id: FuncId) {
        let body = self.take_block();
        let mut ctx = self.funcs.pop().expect("function being lowered");
        debug_assert_eq!(ctx.id, id);
        ctx.f.body = body;
        self.chunk.finish_function(id, ctx.f);
    }

    fn line_of(&self, span: Span) -> u32 {
        self.chunk.source.line_of(span.start)
    }

    fn error(&self, span: Span, message: impl Into<String>) -> Diagnostic {
        Diagnostic::error(span, self.line_of(span), Code::COMPILE, message)
    }

    /// The error for an `Error` node, which only an error-recovering parse makes.
    #[cold]
    fn unparsed(&self, span: Span) -> Diagnostic {
        self.error(span, "this code has a syntax error, so it can't run")
    }

    fn name_text(&self, sym: StrId) -> String {
        String::from_utf8_lossy(self.chunk.strings.get(sym)).into_owned()
    }

    fn open_scope(&mut self) {
        self.cur().scopes.push(Vec::new());
    }

    fn close_scope(&mut self) {
        self.cur().scopes.pop();
    }

    fn new_local(&mut self, name: Option<StrId>, span: Span, kind: LocalKind) -> LocalId {
        self.f().add_local(hir::Local::new(name, span, kind))
    }

    /// Brings a local into scope under `name`.
    fn bind(&mut self, name: StrId, local: LocalId) {
        self.cur()
            .scopes
            .last_mut()
            .expect("scope")
            .push(Entry::Local(name, local));
    }

    fn declare(&mut self, entry: Entry) {
        self.cur().scopes.last_mut().expect("scope").push(entry);
    }

    /// Resolves a name: the innermost local or `global` declaration of it wins; otherwise the
    /// innermost `global *` makes it a global; otherwise it is undeclared if any `global`
    /// declaration is in scope, and a global if none is. Scopes span function boundaries.
    fn resolve(&self, sym: StrId) -> Resolved {
        let mut fallback = None;
        let mut declared = false;
        for (depth, ctx) in self.funcs.iter().enumerate().rev() {
            let entries = ctx.scopes.iter().rev().flat_map(|scope| scope.iter().rev());
            for entry in entries {
                match *entry {
                    Entry::Local(s, local) if s == sym => {
                        return if depth == self.funcs.len() - 1 {
                            Resolved::Local(local)
                        } else {
                            Resolved::Outer {
                                func: ctx.id,
                                local,
                            }
                        };
                    }
                    Entry::Global { name, constant } if name == sym => {
                        return Resolved::Global { constant };
                    }
                    Entry::Global { .. } => declared = true,
                    // `global *` never covers `_ENV`.
                    Entry::GlobalAll { constant } if fallback.is_none() && sym != self.sym_env => {
                        fallback = Some(constant)
                    }
                    _ => {}
                }
            }
        }
        match fallback {
            Some(constant) => Resolved::Global { constant },
            None if declared && sym != self.sym_env => Resolved::Undeclared,
            None => Resolved::Global { constant: false },
        }
    }

    /// The `_ENV` visible here: a local named `_ENV`, an explicit `global _ENV`, or the
    /// chunk's environment.
    fn env(&self) -> Env {
        match self.resolve(self.sym_env) {
            Resolved::Local(l) => Env::Local(hir::ExprKind::Local(l)),
            Resolved::Outer { func, local } => Env::Local(hir::ExprKind::Outer { func, local }),
            Resolved::Global { .. } | Resolved::Undeclared => {
                let explicit = self.funcs.iter().any(|ctx| {
                    ctx.scopes
                        .iter()
                        .flatten()
                        .any(|e| matches!(*e, Entry::Global { name, .. } if name == self.sym_env))
                });
                if explicit { Env::Declared } else { Env::Chunk }
            }
        }
    }

    fn undeclared(&self, name: ast::Name) -> Diagnostic {
        let message = format!("variable '{}' not declared", self.name_text(name.sym));
        self.error(name.span, message)
    }

    fn env_is_global(&self, name: ast::Name) -> Diagnostic {
        let message = format!(
            "_ENV is global when accessing variable '{}'",
            self.name_text(name.sym)
        );
        self.error(name.span, message)
    }

    fn assign_to_const(&self, name: ast::Name) -> Diagnostic {
        let message = format!(
            "attempt to assign to const variable '{}'",
            self.name_text(name.sym)
        );
        self.error(name.span, message)
    }

    /// The global `name` as a place: `Global`, or a field of a user `_ENV`.
    fn global_place(&mut self, name: ast::Name) -> LResult<hir::Place> {
        match self.env() {
            Env::Chunk => Ok(hir::Place::Global(name.sym)),
            Env::Local(env) => {
                let obj = self.add_expr(env, name.span);
                let key = self.add_expr(hir::ExprKind::Str(name.sym), name.span);
                Ok(hir::Place::Index { obj, key })
            }
            Env::Declared => Err(self.env_is_global(name)),
        }
    }

    /// Records the upvalues a use of `name` gives the current function and the ones between it
    /// and the variable's function, failing as lua5.5 does past [`MAX_UPVALUES`].
    fn count_upvalues(&mut self, name: ast::Name) -> LResult<()> {
        let (upvalue, owner) = match self.resolve(name.sym) {
            Resolved::Outer { func, local } => (Upvalue::Local(func, local), func),
            Resolved::Global { .. } if name.sym != self.sym_env => match self.env() {
                Env::Chunk => (Upvalue::Env, self.funcs[0].id),
                Env::Local(hir::ExprKind::Outer { func, local }) => {
                    (Upvalue::Local(func, local), func)
                }
                _ => return Ok(()),
            },
            Resolved::Global { .. } => (Upvalue::Env, self.funcs[0].id),
            _ => return Ok(()),
        };
        let from = self
            .funcs
            .iter()
            .position(|c| c.id == owner)
            .expect("enclosing function")
            + 1;
        // Outermost first: that is the function lua5.5 reports.
        for depth in from..self.funcs.len() {
            let ctx = &mut self.funcs[depth];
            if ctx.upvalues.insert(upvalue) && ctx.upvalues.len() > MAX_UPVALUES {
                let line = self.chunk.source.line_of(ctx.f.span.start);
                let message = format!(
                    "too many upvalues (limit is {MAX_UPVALUES}) in function at line {line}"
                );
                return Err(self.error_after(name.span, message));
            }
        }
        Ok(())
    }

    /// An error near the token after `span`, as lua5.5 reports errors found once it has read
    /// past a name.
    fn error_after(&self, span: Span, message: String) -> Diagnostic {
        let mut lx = Lexer::new(self.src);
        lx.seek(span.end);
        match lx.next_token() {
            Ok(tok) => Diagnostic::error(
                tok.span,
                self.chunk.source.line_of(tok.span.start),
                Code::COMPILE,
                message,
            )
            .near(Some(near_token(&lx, tok))),
            Err(_) => self.error(span, message),
        }
    }

    fn local_kind(&self, func: FuncId, local: LocalId) -> LocalKind {
        let ctx = self
            .funcs
            .iter()
            .find(|c| c.id == func)
            .expect("enclosing function");
        ctx.f.local(local).kind
    }

    /// The assignment target for a name, checking it isn't read-only.
    fn place_for_name(&mut self, name: ast::Name) -> LResult<hir::Place> {
        self.count_upvalues(name)?;
        let current = self.cur().id;
        let (place, kind) = match self.resolve(name.sym) {
            Resolved::Local(l) => (hir::Place::Local(l), self.local_kind(current, l)),
            Resolved::Outer { func, local } => (
                hir::Place::Outer { func, local },
                self.local_kind(func, local),
            ),
            Resolved::Undeclared => return Err(self.undeclared(name)),
            Resolved::Global { constant: true } => return Err(self.assign_to_const(name)),
            Resolved::Global { constant: false } if name.sym == self.sym_env => {
                return match self.env() {
                    Env::Declared => Err(self.env_is_global(name)),
                    _ => Ok(hir::Place::Env),
                };
            }
            Resolved::Global { constant: false } => return self.global_place(name),
        };
        let read_only = match kind {
            LocalKind::Const | LocalKind::Close => true,
            // Lua 5.4's `for` variables are ordinary locals.
            LocalKind::ForControl => LUA.is_5_5(),
            _ => false,
        };
        if read_only {
            return Err(self.assign_to_const(name));
        }
        Ok(place)
    }

    // ---- blocks and statements ----------------------------------------------------------------

    fn add_expr(&mut self, kind: hir::ExprKind, span: Span) -> ExprId {
        self.f().add_expr(kind, span)
    }

    // ---- the walk -----------------------------------------------------------------------------

    fn run(&mut self) -> LResult<()> {
        while let Some(task) = self.tasks.pop() {
            match task {
                Task::Expr(e) => self.expr(e)?,
                Task::EndExpr(e) => self.end_expr(e),
                Task::Key(name) => {
                    let key = self.add_expr(hir::ExprKind::Str(name.sym), name.span);
                    self.exprs.push(key);
                }
                Task::Place(target) => self.place(target)?,
                Task::Block(b) => self.block(b),
                Task::Stmts(b, i) => self.stmts(b, i)?,
                Task::EndBlock(b) => self.end_block(b)?,
                Task::EndStmt(s) => self.end_stmt(s)?,
                Task::EndReturn(ret) => {
                    let values = self.take_list(ret.values.len());
                    let id = self.f().add_stmt(hir::StmtKind::Return(values), ret.span);
                    self.push_stmt(id);
                }
                Task::ForBody(s) => self.for_body(s),
                Task::EndNumericFor(s, var) => self.end_numeric_for(s, var),
                Task::EndGenericFor(s, vars, hidden) => self.end_generic_for(s, vars, hidden),
                Task::EndFunction(id, of) => self.end_function_body(id, of),
            }
        }
        Ok(())
    }

    /// Lowers `exprs` in order next, before the tasks already waiting.
    fn push_exprs(&mut self, exprs: &'a [ast::Expr]) {
        self.tasks.extend(exprs.iter().rev().map(Task::Expr));
    }

    fn take_expr(&mut self) -> ExprId {
        self.exprs.pop().expect("a lowered expression")
    }

    /// The last `n` lowered expressions, in order.
    fn take_list(&mut self, n: usize) -> hir::ExprList {
        hir::ExprList::new(self.exprs.split_off(self.exprs.len() - n))
    }

    fn take_block(&mut self) -> BlockId {
        self.blocks.pop().expect("a lowered block")
    }

    fn push_stmt(&mut self, id: hir::StmtId) {
        self.open_block().stmts.push(id);
    }

    fn open_block(&mut self) -> &mut LabelBlock {
        self.cur().blocks.last_mut().expect("open block")
    }

    /// A block in its own scope.
    fn block(&mut self, b: &'a ast::Block) {
        let end_line = self.block_end_line(b);
        self.open_labelled(b, false, end_line);
        self.tasks.push(Task::EndBlock(b));
        self.tasks.push(Task::Stmts(b, 0));
    }

    /// Opens a block with its own scope and labels. A `repeat` body's end includes its `until`
    /// condition, which belongs to the block for `goto` purposes.
    fn open_labelled(&mut self, b: &'a ast::Block, repeat: bool, end_line: u32) {
        self.open_scope();
        self.begin_labels(b, repeat, end_line);
    }

    fn end_block(&mut self, b: &'a ast::Block) -> LResult<()> {
        let stmts = std::mem::take(&mut self.open_block().stmts);
        self.end_labels()?;
        let span = b.span;
        let id = self.f().add_block(hir::Block { stmts, span });
        self.blocks.push(id);
        self.close_scope();
        Ok(())
    }

    /// The line of a block's last token.
    fn block_end_line(&self, b: &ast::Block) -> u32 {
        let last = match (&b.ret, b.stmts.last()) {
            (Some(ret), _) => ret.span,
            (None, Some(s)) => s.span,
            (None, None) => return self.line_of(b.span),
        };
        self.end_line_of(last)
    }

    fn end_line_of(&self, span: Span) -> u32 {
        self.chunk.source.line_of(span.last_byte())
    }

    // ---- goto and labels ----------------------------------------------------------------------

    fn begin_labels(&mut self, b: &ast::Block, repeat: bool, end_line: u32) {
        let n = b.stmts.len();
        let is_label = |i: usize| matches!(b.stmts[i].kind, StmtKind::Label(_));
        let mut void_tail = n;
        if repeat || b.ret.is_some() {
            void_tail = usize::MAX;
        } else {
            while void_tail > 0 && is_label(void_tail - 1) {
                void_tail -= 1;
            }
        }
        let mut run_start = Vec::with_capacity(n);
        for i in 0..n {
            let start = if i > 0 && is_label(i) && is_label(i - 1) {
                run_start[i - 1]
            } else {
                i
            };
            run_start.push(start);
        }
        let mut decls = Vec::new();
        for (i, st) in b.stmts.iter().enumerate() {
            let name = match &st.kind {
                StmtKind::Local { names, .. } | StmtKind::Global { names, .. } => {
                    names.first().map(|n| n.name.sym)
                }
                StmtKind::LocalFunction { name, .. } | StmtKind::GlobalFunction { name, .. } => {
                    Some(name.sym)
                }
                StmtKind::GlobalAll { .. } => {
                    decls.push((i, "*".to_string()));
                    None
                }
                _ => None,
            };
            if let Some(name) = name {
                decls.push((i, self.name_text(name)));
            }
        }
        self.cur().blocks.push(LabelBlock {
            stmts: Vec::with_capacity(n + usize::from(b.ret.is_some())),
            labels: Vec::new(),
            pending: Vec::new(),
            decls,
            void_tail,
            run_start,
            current: 0,
            end_line,
            scope_error: None,
        });
    }

    /// Closes a block's label scope: reports a `goto` into a declaration's scope, and hands
    /// unresolved gotos to the enclosing block (or reports them at the end of the function).
    fn end_labels(&mut self) -> LResult<()> {
        let block = self.cur().blocks.pop().expect("label block");
        let end_line = block.end_line;
        let error =
            |message: String| Diagnostic::error(Span::new(0, 0), end_line, Code::COMPILE, message);
        if let Some((message, _)) = block.scope_error {
            return Err(error(message));
        }
        match self.cur().blocks.last_mut() {
            Some(parent) => {
                let index = parent.current;
                for mut p in block.pending {
                    p.index = index;
                    parent.pending.push(p);
                }
                Ok(())
            }
            None => match block.pending.first() {
                Some(p) => {
                    let message = format!(
                        "no visible label '{}' for <goto> at line {}",
                        self.name_text(p.name),
                        p.line
                    );
                    Err(error(message))
                }
                None => Ok(()),
            },
        }
    }

    /// The innermost label `name` placed so far in this block or an enclosing one, with
    /// whether it is in the current block.
    fn visible_label(&self, name: StrId) -> Option<(&PlacedLabel, bool)> {
        let blocks = &self.funcs.last().expect("function").blocks;
        let last = blocks.len() - 1;
        blocks.iter().enumerate().rev().find_map(|(depth, b)| {
            b.labels
                .iter()
                .rev()
                .find(|l| l.name == name)
                .map(|l| (l, depth == last))
        })
    }

    fn goto(&mut self, name: ast::Name, span: Span) {
        let line = self.line_of(span);
        let target = self.visible_label(name.sym).map(|(l, _)| l.id);
        // A forward goto gets its label when the label is placed.
        let label = target.unwrap_or(LabelId(u32::MAX));
        let stmt = self.f().add_stmt(hir::StmtKind::Goto(label), span);
        self.push_stmt(stmt);
        if target.is_none() {
            let block = self.cur().blocks.last_mut().expect("label block");
            let index = block.current;
            block.pending.push(PendingGoto {
                name: name.sym,
                stmt,
                line,
                index,
            });
        }
    }

    fn label(&mut self, name: ast::Name, span: Span) -> LResult<hir::StmtKind> {
        let line = self.line_of(span);
        let index = self.cur().blocks.last().expect("label block").current;
        if let Some((prev, same_block)) = self.visible_label(name.sym) {
            // Lua takes a run of consecutive labels last to first, so a repeat within one
            // run is reported as defined on the later label's line.
            let block = self
                .funcs
                .last()
                .expect("function")
                .blocks
                .last()
                .expect("block");
            let same_run = same_block && block.run_start[prev.index] == block.run_start[index];
            let defined = if same_run { line } else { prev.line };
            let message = format!(
                "label '{}' already defined on line {defined}",
                self.name_text(name.sym)
            );
            return Err(self.error(span, message));
        }
        let id = self.f().add_label(hir::Label {
            name: name.sym,
            span,
        });
        let label_name = self.name_text(name.sym);
        let ctx = self.cur();
        let block = ctx.blocks.last_mut().expect("label block");
        block.labels.push(PlacedLabel {
            name: name.sym,
            id,
            index,
            line,
        });
        let at_end = index >= block.void_tail;
        let run = block.run_start[index];
        // Lua takes a run of labels last to first, so a later label's error in the same run
        // replaces an earlier one's.
        let mut found = false;
        let mut waiting = Vec::new();
        block.pending.retain(|p| {
            let matches = p.name == name.sym;
            if matches {
                waiting.push((p.stmt, p.line, p.index));
            }
            !matches
        });
        for (stmt, goto_line, from) in waiting {
            ctx.f.stmts[stmt.index()].kind = hir::StmtKind::Goto(id);
            let earlier = block.scope_error.as_ref().is_some_and(|(_, r)| *r != run);
            if at_end || found || earlier {
                continue;
            }
            if let Some((_, var)) = block.decls.iter().find(|(d, _)| from < *d && *d < index) {
                let message = format!(
                    "<goto {label_name}> at line {goto_line} jumps into the scope of {}'{var}'",
                    // Lua 5.4's message says `local`.
                    if LUA.is_5_4() { "local " } else { "" }
                );
                block.scope_error = Some((message, run));
                found = true;
            }
        }
        Ok(hir::StmtKind::Label(id))
    }

    /// Lowers statement `i` of the open block `b`, then the rest.
    fn stmts(&mut self, b: &'a ast::Block, i: usize) -> LResult<()> {
        if let Some(s) = b.stmts.get(i) {
            self.open_block().current = i;
            self.tasks.push(Task::Stmts(b, i + 1));
            return self.stmt(s);
        }
        if let Some(ret) = &b.ret {
            self.tasks.push(Task::EndReturn(ret));
            self.push_exprs(&ret.values);
        }
        Ok(())
    }

    /// Starts a statement: pushes its parts, and the task that finishes it.
    fn stmt(&mut self, s: &'a ast::Stmt) -> LResult<()> {
        match &s.kind {
            StmtKind::Local { values, .. } | StmtKind::Global { values, .. } => {
                if let StmtKind::Global { attrib, names, .. } = &s.kind {
                    // The attributes are checked before the values.
                    for n in names {
                        self.global_attrib(n.attrib.or(*attrib))?;
                    }
                }
                self.tasks.push(Task::EndStmt(s));
                self.push_exprs(values);
            }
            StmtKind::Assign { targets, values } => {
                self.tasks.push(Task::EndStmt(s));
                self.push_exprs(values);
                for t in targets.iter().rev() {
                    self.tasks.push(Task::Place(t));
                    if let ExprKind::Index { obj, key } = &t.kind {
                        self.tasks.extend([Task::Expr(key), Task::Expr(obj)]);
                    }
                }
            }
            StmtKind::Call(e) => self.tasks.extend([Task::EndStmt(s), Task::Expr(e)]),
            StmtKind::Do(b) => self.tasks.extend([Task::EndStmt(s), Task::Block(b)]),
            StmtKind::While { cond, body } => {
                self.tasks
                    .extend([Task::EndStmt(s), Task::Block(body), Task::Expr(cond)])
            }
            StmtKind::Repeat { body, until } => {
                // The condition sees the body's locals, and belongs to the body for `goto`.
                let end_line = self.end_line_of(until.span);
                self.open_labelled(body, true, end_line);
                self.tasks.extend([
                    Task::EndStmt(s),
                    Task::EndBlock(body),
                    Task::Expr(until),
                    Task::Stmts(body, 0),
                ]);
            }
            StmtKind::If { arms, else_ } => {
                self.tasks.push(Task::EndStmt(s));
                self.tasks.extend(else_.iter().map(Task::Block));
                for (cond, body) in arms.iter().rev() {
                    self.tasks.extend([Task::Block(body), Task::Expr(cond)]);
                }
            }
            StmtKind::NumericFor {
                start, limit, step, ..
            } => {
                self.tasks.push(Task::ForBody(s));
                self.tasks.extend(step.iter().map(Task::Expr));
                self.tasks.extend([Task::Expr(limit), Task::Expr(start)]);
            }
            StmtKind::GenericFor { exprs, .. } => {
                self.tasks.push(Task::ForBody(s));
                self.push_exprs(exprs);
            }
            StmtKind::Function { path, func } => {
                let (place, name) = self.function_place(path)?;
                self.function(func, name, path.method.is_some(), FuncUse::Path(s, place));
            }
            StmtKind::LocalFunction { name, func } => {
                // In scope inside its own body, so it can recurse.
                let local = self.new_local(Some(name.sym), name.span, LocalKind::Normal);
                self.bind(name.sym, local);
                let of = FuncUse::Local(s, local);
                self.function(func, FunctionName::Local(name.sym), false, of);
            }
            StmtKind::GlobalFunction { name, func } => {
                // `global f; global f = function ... end`: in scope inside its own body.
                self.declare(Entry::Global {
                    name: name.sym,
                    constant: false,
                });
                let of = FuncUse::Global(s, self.global_place(*name)?);
                self.function(func, FunctionName::Global(name.sym), false, of);
            }
            StmtKind::GlobalAll { attrib } => {
                let constant = self.global_attrib(*attrib)?;
                self.declare(Entry::GlobalAll { constant });
            }
            StmtKind::Goto(name) => self.goto(*name, s.span),
            StmtKind::Label(name) => {
                let kind = self.label(*name, s.span)?;
                self.add_stmt(s, kind);
            }
            StmtKind::Break => self.add_stmt(s, hir::StmtKind::Break),
            StmtKind::Error => return Err(self.unparsed(s.span)),
        }
        Ok(())
    }

    /// Finishes a statement whose parts are lowered.
    fn end_stmt(&mut self, s: &'a ast::Stmt) -> LResult<()> {
        let kind = match &s.kind {
            StmtKind::Local {
                attrib,
                names,
                values,
            } => {
                let values = self.take_list(values.len());
                self.local_stmt(*attrib, names, values)
            }
            StmtKind::Global {
                attrib,
                names,
                values,
            } => {
                let values = self.take_list(values.len());
                match self.global_stmt(*attrib, names, values)? {
                    Some(kind) => kind,
                    None => return Ok(()),
                }
            }
            StmtKind::Assign { targets, values } => hir::StmtKind::Assign {
                targets: self.places.split_off(self.places.len() - targets.len()),
                values: self.take_list(values.len()),
            },
            StmtKind::Call(_) => hir::StmtKind::Eval(self.take_expr()),
            StmtKind::Do(_) => hir::StmtKind::Block(self.take_block()),
            StmtKind::While { .. } => hir::StmtKind::While {
                cond: self.take_expr(),
                body: self.take_block(),
            },
            StmtKind::Repeat { .. } => hir::StmtKind::Repeat {
                body: self.take_block(),
                until: self.take_expr(),
            },
            StmtKind::If { arms, else_ } => {
                let else_ = else_.is_some().then(|| self.take_block());
                let conds = self.exprs.drain(self.exprs.len() - arms.len()..);
                let bodies = self.blocks.drain(self.blocks.len() - arms.len()..);
                let arms = conds.zip(bodies).collect();
                hir::StmtKind::If { arms, else_ }
            }
            _ => unreachable!("finished by its own task, or has no parts"),
        };
        self.add_stmt(s, kind);
        Ok(())
    }

    /// Adds `s`, lowered to `kind`, to the open block.
    fn add_stmt(&mut self, s: &'a ast::Stmt, kind: hir::StmtKind) {
        // Like `Expr::at`: an assignment's stores and a declaration's checks report the
        // statement's last line, a numeric `for` the line of `do`, and a generic `for` the
        // line its iterator expressions start on.
        let at = match &s.kind {
            StmtKind::Local { .. } | StmtKind::Assign { .. } => s.span.last_byte(),
            StmtKind::NumericFor { do_at, .. } => *do_at,
            StmtKind::GenericFor { exprs, .. } => {
                exprs.first().map_or(s.span.start, |e| e.span.start)
            }
            _ => s.span.start,
        };
        let id = self.f().add_stmt_at(kind, s.span, at);
        self.push_stmt(id);
    }

    /// `local names = values`, the values lowered.
    fn local_stmt(
        &mut self,
        attrib: Option<ast::Attrib>,
        names: &[ast::AttName],
        values: hir::ExprList,
    ) -> hir::StmtKind {
        // The parser allows at most one `Close` per list.
        let kinds: Vec<_> = names
            .iter()
            .map(|n| match n.attrib.or(attrib) {
                None => LocalKind::Normal,
                Some(a) if a.kind == AttribKind::Const => LocalKind::Const,
                Some(_) => LocalKind::Close,
            })
            .collect();
        let mut locals = Vec::with_capacity(names.len());
        let mut bindings = Vec::with_capacity(names.len());
        for (n, kind) in names.iter().zip(kinds) {
            let local = self.new_local(Some(n.name.sym), n.name.span, kind);
            locals.push(local);
            bindings.push((n.name.sym, local));
        }
        // The names come into scope after the whole statement.
        for (sym, local) in bindings {
            self.bind(sym, local);
        }
        hir::StmtKind::Let { locals, values }
    }

    fn for_body(&mut self, s: &'a ast::Stmt) {
        match &s.kind {
            StmtKind::NumericFor { var, body, .. } => {
                self.open_scope();
                let local = self.new_local(Some(var.sym), var.span, LocalKind::ForControl);
                self.bind(var.sym, local);
                self.tasks.push(Task::EndNumericFor(s, local));
                self.block(body);
            }
            StmtKind::GenericFor { vars, body, .. } => {
                let hidden = [(); 4].map(|_| self.new_local(None, s.span, LocalKind::Hidden));
                self.open_scope();
                let mut locals = Vec::with_capacity(vars.len());
                for (i, v) in vars.iter().enumerate() {
                    // Only the first variable is read-only (5.5; none in 5.4, where lowering
                    // lets assignments to it through).
                    let kind = if i == 0 {
                        LocalKind::ForControl
                    } else {
                        LocalKind::Normal
                    };
                    let local = self.new_local(Some(v.sym), v.span, kind);
                    self.bind(v.sym, local);
                    locals.push(local);
                }
                self.tasks.push(Task::EndGenericFor(s, locals, hidden));
                self.block(body);
            }
            _ => unreachable!("a `for` loop"),
        }
    }

    fn end_numeric_for(&mut self, s: &'a ast::Stmt, var: LocalId) {
        self.close_scope();
        let has_step = matches!(s.kind, StmtKind::NumericFor { step: Some(_), .. });
        let step = has_step.then(|| self.take_expr());
        let limit = self.take_expr();
        let start = self.take_expr();
        let kind = hir::StmtKind::NumericFor {
            var,
            start,
            limit,
            step,
            exclusive: false,
            body: self.take_block(),
        };
        self.add_stmt(s, kind);
    }

    fn end_generic_for(&mut self, s: &'a ast::Stmt, vars: Vec<LocalId>, hidden: [LocalId; 4]) {
        self.close_scope();
        let StmtKind::GenericFor { exprs, .. } = &s.kind else {
            unreachable!("a generic `for`")
        };
        let kind = hir::StmtKind::GenericFor {
            vars,
            iter: self.take_list(exprs.len()),
            hidden,
            body: self.take_block(),
        };
        self.add_stmt(s, kind);
    }

    /// Where the function of `function a.b:c (...) ... end` is stored, and its name.
    fn function_place(&mut self, path: &ast::FuncPath) -> LResult<(hir::Place, FunctionName)> {
        let mut target = if path.fields.is_empty() && path.method.is_none() {
            None
        } else {
            Some(self.name_expr(path.base)?)
        };
        let mut fields = path.fields.iter().chain(path.method.iter()).peekable();
        let mut last_key = None;
        while let Some(field) = fields.next() {
            let key = self.add_expr(hir::ExprKind::Str(field.sym), field.span);
            if fields.peek().is_none() {
                last_key = Some(key);
                break;
            }
            let obj = target.expect("object for a field");
            let span = self.f().expr(obj).span.to(field.span);
            target = Some(self.add_expr(hir::ExprKind::Index { obj, key }, span));
        }
        Ok(match (target, last_key) {
            (Some(obj), Some(key)) => {
                let last = path.method.or(path.fields.last().copied()).expect("field");
                let name = if path.method.is_some() {
                    FunctionName::Method(last.sym)
                } else {
                    FunctionName::Field(last.sym)
                };
                (hir::Place::Index { obj, key }, name)
            }
            _ => {
                let place = self.place_for_name(path.base)?;
                let name = match place {
                    hir::Place::Local(_) | hir::Place::Outer { .. } => {
                        FunctionName::Local(path.base.sym)
                    }
                    _ => FunctionName::Global(path.base.sym),
                };
                (place, name)
            }
        })
    }

    /// `global names [= values]`, the values lowered: `None` when there are no values, which only declares.
    fn global_stmt(
        &mut self,
        attrib: Option<ast::Attrib>,
        names: &[ast::AttName],
        values: hir::ExprList,
    ) -> LResult<Option<hir::StmtKind>> {
        let mut entries = Vec::with_capacity(names.len());
        for n in names {
            let constant = self.global_attrib(n.attrib.or(attrib))?;
            entries.push(Entry::Global {
                name: n.name.sym,
                constant,
            });
        }
        // Like `local`, the names come into scope after the whole statement.
        entries.into_iter().for_each(|e| self.declare(e));
        if values.is_empty() {
            return Ok(None);
        }
        let mut targets = Vec::with_capacity(names.len());
        for n in names {
            targets.push(self.global_place(n.name)?);
        }
        Ok(Some(hir::StmtKind::Define { targets, values }))
    }

    /// Whether a `global` declaration's attribute makes it read-only.
    fn global_attrib(&self, attrib: Option<ast::Attrib>) -> LResult<bool> {
        match attrib {
            None => Ok(false),
            Some(a) if a.kind == AttribKind::Const => Ok(true),
            Some(a) => Err(self.error(a.span, "global variables cannot be to-be-closed")),
        }
    }

    /// An assignment target, its object and key lowered if it is an index.
    fn place(&mut self, target: &ast::Expr) -> LResult<()> {
        let place = match &target.kind {
            ExprKind::Name(sym) => self.place_for_name(ast::Name {
                sym: *sym,
                span: target.span,
            })?,
            ExprKind::Index { .. } => {
                let key = self.take_expr();
                let obj = self.take_expr();
                hir::Place::Index { obj, key }
            }
            // The parser only accepts names and indexing as targets.
            _ => unreachable!("assignment target is a name or an index"),
        };
        self.places.push(place);
        Ok(())
    }

    /// Lowers a function body into a new HIR function, for `of`.
    fn function(
        &mut self,
        body: &'a ast::FuncBody,
        name: FunctionName,
        is_method: bool,
        of: FuncUse<'a>,
    ) {
        let id = self.begin_function(name, body.span);
        if is_method {
            let sym = self.sym_self;
            let local = self.f().add_param(Some(sym), body.span);
            self.bind(sym, local);
        }
        for p in &body.params {
            let local = self.f().add_param(Some(p.sym), p.span);
            self.bind(p.sym, local);
        }
        if let Some(v) = body.vararg {
            self.f().is_vararg = true;
            if let Some(name) = v.name {
                // Read-only, like `<const>`; declared after the parameters.
                let local = self.new_local(Some(name.sym), name.span, LocalKind::Const);
                self.bind(name.sym, local);
                self.f().vararg_table = Some(local);
            }
        }
        // A function's `goto` errors are reported at its `end`.
        let end_line = self.end_line_of(body.span);
        self.open_labelled(&body.body, false, end_line);
        self.tasks.extend([
            Task::EndFunction(id, of),
            Task::EndBlock(&body.body),
            Task::Stmts(&body.body, 0),
        ]);
    }

    fn end_function_body(&mut self, id: FuncId, of: FuncUse<'a>) {
        self.end_function(id);
        let closure = hir::ExprKind::Closure(id);
        match of {
            FuncUse::Expr(span) => {
                let e = self.add_expr(closure, span);
                self.exprs.push(e);
            }
            FuncUse::Local(s, local) => {
                self.add_stmt(s, hir::StmtKind::LocalFunction { local, func: id });
            }
            FuncUse::Path(s, place) => {
                let StmtKind::Function { func, .. } = &s.kind else {
                    unreachable!("a function statement")
                };
                let values = vec![self.add_expr(closure, func.span)].into();
                let targets = vec![place];
                self.add_stmt(s, hir::StmtKind::Assign { targets, values });
            }
            FuncUse::Global(s, place) => {
                let values = vec![self.add_expr(closure, s.span)].into();
                let targets = vec![place];
                self.add_stmt(s, hir::StmtKind::Define { targets, values });
            }
        }
    }

    // ---- expressions --------------------------------------------------------------------------

    fn name_expr(&mut self, name: ast::Name) -> LResult<ExprId> {
        self.count_upvalues(name)?;
        let kind = match self.resolve(name.sym) {
            Resolved::Local(l) => hir::ExprKind::Local(l),
            Resolved::Outer { func, local } => hir::ExprKind::Outer { func, local },
            Resolved::Undeclared => return Err(self.undeclared(name)),
            Resolved::Global { .. } => match self.env() {
                Env::Declared => return Err(self.env_is_global(name)),
                Env::Chunk if name.sym == self.sym_env => hir::ExprKind::Env,
                Env::Chunk => hir::ExprKind::Global(name.sym),
                Env::Local(env) => {
                    let obj = self.add_expr(env, name.span);
                    let key = self.add_expr(hir::ExprKind::Str(name.sym), name.span);
                    hir::ExprKind::Index { obj, key }
                }
            },
        };
        Ok(self.add_expr(kind, name.span))
    }

    /// Lowers `e`, or if it has parts, pushes them and the task that finishes `e`.
    fn expr(&mut self, e: &'a ast::Expr) -> LResult<()> {
        let kind = match &e.kind {
            ExprKind::Nil => hir::ExprKind::Nil,
            ExprKind::True => hir::ExprKind::Bool(true),
            ExprKind::False => hir::ExprKind::Bool(false),
            ExprKind::Int(n) => hir::ExprKind::Int(*n),
            ExprKind::Float(x) => hir::ExprKind::Float(*x),
            ExprKind::Str(s) => hir::ExprKind::Str(*s),
            ExprKind::Vararg => hir::ExprKind::Vararg,
            ExprKind::Error => return Err(self.unparsed(e.span)),
            ExprKind::Name(sym) => {
                let (sym, span) = (*sym, e.span);
                let id = self.name_expr(ast::Name { sym, span })?;
                self.exprs.push(id);
                return Ok(());
            }
            ExprKind::Function(body) => {
                let of = FuncUse::Expr(e.span);
                self.function(body, FunctionName::Anonymous, false, of);
                return Ok(());
            }
            ExprKind::Paren(inner) => {
                // `(f())` is exactly one value; other parentheses change nothing.
                if matches!(
                    inner.kind,
                    ExprKind::Call { .. } | ExprKind::Method { .. } | ExprKind::Vararg
                ) {
                    self.tasks.push(Task::EndExpr(e));
                }
                self.tasks.push(Task::Expr(inner));
                return Ok(());
            }
            ExprKind::Unary { expr, .. } => {
                self.tasks.extend([Task::EndExpr(e), Task::Expr(expr)]);
                return Ok(());
            }
            ExprKind::Index { obj: a, key: b } | ExprKind::Binary { lhs: a, rhs: b, .. } => {
                self.tasks
                    .extend([Task::EndExpr(e), Task::Expr(b), Task::Expr(a)]);
                return Ok(());
            }
            ExprKind::Call { callee, args, .. }
            | ExprKind::Method {
                obj: callee, args, ..
            } => {
                self.tasks.push(Task::EndExpr(e));
                self.push_exprs(args);
                self.tasks.push(Task::Expr(callee));
                return Ok(());
            }
            ExprKind::Table(fields) => {
                self.tasks.push(Task::EndExpr(e));
                for field in fields.iter().rev() {
                    match field {
                        Field::Positional(v) => self.tasks.push(Task::Expr(v)),
                        Field::Named(n, v) => {
                            self.tasks.extend([Task::Expr(v), Task::Key(*n)]);
                        }
                        Field::Keyed(k, v) => {
                            self.tasks.extend([Task::Expr(v), Task::Expr(k)]);
                        }
                    }
                }
                return Ok(());
            }
        };
        let id = self.f().add_expr_at(kind, e.span, e.span.start);
        self.exprs.push(id);
        Ok(())
    }

    /// Finishes `e`, whose parts are lowered.
    ///
    /// Each expression records where a runtime error from its own operation is reported.
    /// lua5.5 uses the line of the last token read when it emits the instruction, except that
    /// arithmetic, bitwise and concatenation use their operator token and calls the token
    /// opening their arguments.
    fn end_expr(&mut self, e: &'a ast::Expr) {
        let span = e.span;
        let (kind, at) = match &e.kind {
            ExprKind::Index { .. } => {
                let key = self.take_expr();
                let obj = self.take_expr();
                (hir::ExprKind::Index { obj, key }, span.last_byte())
            }
            ExprKind::Call { args, args_at, .. } => {
                let args = self.take_list(args.len());
                let callee = self.take_expr();
                (hir::ExprKind::Call { callee, args }, *args_at)
            }
            ExprKind::Method {
                name,
                args,
                args_at,
                ..
            } => {
                let args = self.take_list(args.len());
                let obj = self.take_expr();
                let name = name.sym;
                (hir::ExprKind::MethodCall { obj, name, args }, *args_at)
            }
            ExprKind::Binary { op, op_at, .. } => {
                let rhs = self.take_expr();
                let lhs = self.take_expr();
                binary(*op, lhs, rhs, span, *op_at)
            }
            ExprKind::Unary { op, .. } => {
                let op = match op {
                    ast::UnOp::Neg => hir::UnOp::Neg,
                    ast::UnOp::Not => hir::UnOp::Not,
                    ast::UnOp::Len => hir::UnOp::Len,
                    ast::UnOp::BNot => hir::UnOp::BNot,
                };
                let expr = self.take_expr();
                (hir::ExprKind::Unary { op, expr }, span.start)
            }
            ExprKind::Paren(_) => (hir::ExprKind::First(self.take_expr()), span.start),
            ExprKind::Table(fields) => {
                let ids = |f: &Field| 2 - usize::from(matches!(f, Field::Positional(_)));
                let n = fields.iter().map(ids).sum::<usize>();
                let mut parts = self.exprs.drain(self.exprs.len() - n..);
                let mut part = || parts.next().expect("a table field's part");
                let entries = fields
                    .iter()
                    .map(|f| match f {
                        Field::Positional(_) => hir::TableEntry::Positional(part()),
                        _ => hir::TableEntry::Keyed(part(), part()),
                    })
                    .collect();
                (hir::ExprKind::Table(entries), span.start)
            }
            _ => unreachable!("has no parts"),
        };
        let id = self.f().add_expr_at(kind, span, at);
        self.exprs.push(id);
    }
}

/// `lhs op rhs`, the operator at `op_at`, and where it reports errors.
fn binary(
    op: ast::BinOp,
    lhs: ExprId,
    rhs: ExprId,
    span: Span,
    op_at: u32,
) -> (hir::ExprKind, u32) {
    use ast::BinOp as A;
    use hir::BinOp as H;
    let op = match op {
        A::And => return (hir::ExprKind::And { lhs, rhs }, span.start),
        A::Or => return (hir::ExprKind::Or { lhs, rhs }, span.start),
        A::Add => H::Add,
        A::Sub => H::Sub,
        A::Mul => H::Mul,
        A::Div => H::Div,
        A::IDiv => H::IDiv,
        A::Mod => H::Mod,
        A::Pow => H::Pow,
        A::Concat => H::Concat,
        A::Eq => H::Eq,
        A::Ne => H::Ne,
        A::Lt => H::Lt,
        A::Le => H::Le,
        A::Gt => H::Gt,
        A::Ge => H::Ge,
        A::BAnd => H::BAnd,
        A::BOr => H::BOr,
        A::BXor => H::BXor,
        A::Shl => H::Shl,
        A::Shr => H::Shr,
    };
    let at = match op {
        H::Eq | H::Ne | H::Lt | H::Le | H::Gt | H::Ge => span.last_byte(),
        _ => op_at,
    };
    (hir::ExprKind::Binary { op, lhs, rhs }, at)
}
