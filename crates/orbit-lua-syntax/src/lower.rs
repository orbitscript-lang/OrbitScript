//! Lowering: resolves Lua's scoping rules and builds the shared HIR.
//!
//! One walk over the AST builds one `hir::Function` per function body. Names resolve to a local
//! of the current function, a local of an enclosing function (`Outer`, which the HIR's capture
//! analysis turns into captures), or a global, following Lua 5.5's `global` declarations and
//! `_ENV`.

use orbit_hir as hir;
use orbit_hir::{
    BlockId, ExprId, FuncId, FunctionName, LabelId, LocalId, LocalKind, Span, StackFloor, StrId,
};
use orbit_lua_version::LUA;

use crate::ast::{self, Ast, AttribKind, ExprKind, Field, StmtKind};
use crate::lexer::Lexer;
use crate::parser::{TOO_DEEP, near_token};
use orbit_hir::{Code, Diagnostic};

/// Most upvalues one function may have, as in lua5.5 (`_ENV` counts when the function uses a
/// global).
const MAX_UPVALUES: usize = 255;

/// Lowers a parsed chunk to HIR, before the HIR's shared analysis (`orbit_hir::analyze`).
/// `src` is the chunk's source text, which error messages quote.
pub fn lower(ast: Ast, src: &[u8]) -> Result<hir::Chunk, Diagnostic> {
    lower_within(ast, src, StackFloor::NONE)
}

/// [`lower`], giving an error instead of taking the native stack past `stack_floor`.
pub(crate) fn lower_within(
    ast: Ast,
    src: &[u8],
    stack_floor: StackFloor,
) -> Result<hir::Chunk, Diagnostic> {
    let Ast {
        chunk,
        strings,
        source,
        ..
    } = ast;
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
        chain_depth: 0,
        stack_floor,
    };
    lx.sym_self = lx.chunk.strings.intern(b"self");
    lx.sym_env = lx.chunk.strings.intern(b"_ENV");
    let main = lx.begin_function(FunctionName::Main, chunk.span);
    lx.cur().f.is_vararg = true;
    let end_line = lx.block_end_line(&chunk.body);
    let body = lx.labelled_block(&chunk.body, false, end_line, None)?;
    lx.cur().f.body = body;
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

/// What `goto` resolution needs to know about one block.
struct LabelBlock {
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
    /// How many chain links [`Lowerer::expr`] is lowering, one inside the other.
    chain_depth: u32,
    stack_floor: StackFloor,
}

/// How deep [`Lowerer::expr`] recurses into chains (`a + b + c`, `a.b(c)[d]`) before it
/// lowers the rest of a chain in a loop. A chain is a tree as deep as it is long, so
/// recursing all the way could overflow the stack.
const CHAIN_DEPTH: u32 = 32;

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

impl Lowerer<'_> {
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
        let ctx = self.funcs.pop().expect("function being lowered");
        debug_assert_eq!(ctx.id, id);
        self.chunk.finish_function(id, ctx.f);
    }

    fn line_of(&self, span: Span) -> u32 {
        self.chunk.source.line_of(span.start)
    }

    fn error(&self, span: Span, message: impl Into<String>) -> Diagnostic {
        Diagnostic::error(span, self.line_of(span), Code::COMPILE, message)
    }

    /// Checked by the functions every level of nesting goes through: [`Lowerer::expr`] and
    /// [`Lowerer::stmt`].
    #[inline]
    fn check_stack(&self, span: Span) -> LResult<()> {
        if self.stack_floor.reached() {
            return Err(self.too_deep(span));
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn too_deep(&self, span: Span) -> Diagnostic {
        self.error(span, TOO_DEEP)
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

    fn add_stmt(&mut self, stmts: &mut Vec<hir::StmtId>, kind: hir::StmtKind, span: Span) {
        let id = self.f().add_stmt(kind, span);
        stmts.push(id);
    }

    /// A block in its own scope.
    fn block(&mut self, b: &ast::Block) -> LResult<BlockId> {
        self.open_scope();
        let block = self.block_contents(b);
        self.close_scope();
        block
    }

    /// A block's statements in the current scope.
    fn block_contents(&mut self, b: &ast::Block) -> LResult<BlockId> {
        let end_line = self.block_end_line(b);
        self.labelled_block(b, false, end_line, None)
    }

    /// A block's statements with its own label scope. A `repeat` body passes its `until`
    /// condition, which belongs to the block for `goto` purposes; its HIR id comes back
    /// through `until_out`.
    fn labelled_block(
        &mut self,
        b: &ast::Block,
        repeat: bool,
        end_line: u32,
        until: Option<(&ast::Expr, &mut Option<ExprId>)>,
    ) -> LResult<BlockId> {
        self.begin_labels(b, repeat, end_line);
        let mut stmts = Vec::new();
        self.stmts_into(b, &mut stmts)?;
        if let Some((cond, out)) = until {
            *out = Some(self.expr(cond)?);
        }
        self.end_labels()?;
        Ok(self.f().add_block(hir::Block {
            stmts,
            span: b.span,
        }))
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

    fn goto(&mut self, name: ast::Name, span: Span, stmts: &mut Vec<hir::StmtId>) {
        let line = self.line_of(span);
        let target = self.visible_label(name.sym).map(|(l, _)| l.id);
        // A forward goto gets its label when the label is placed.
        let label = target.unwrap_or(LabelId(u32::MAX));
        let stmt = self.f().add_stmt(hir::StmtKind::Goto(label), span);
        stmts.push(stmt);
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

    fn stmts_into(&mut self, b: &ast::Block, stmts: &mut Vec<hir::StmtId>) -> LResult<()> {
        for (i, s) in b.stmts.iter().enumerate() {
            self.cur().blocks.last_mut().expect("label block").current = i;
            self.stmt(s, stmts)?;
        }
        if let Some(ret) = &b.ret {
            let values = self.expr_list(&ret.values)?;
            self.add_stmt(stmts, hir::StmtKind::Return(values), ret.span);
        }
        Ok(())
    }

    #[inline(never)]
    fn stmt(&mut self, s: &ast::Stmt, stmts: &mut Vec<hir::StmtId>) -> LResult<()> {
        self.check_stack(s.span)?;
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
        // The larger kinds are lowered out of line so that this frame, which every level of
        // nested blocks passes through, stays small (in debug builds especially).
        let kind = match &s.kind {
            StmtKind::Local {
                attrib,
                names,
                values,
            } => self.local_stmt(*attrib, names, values),
            StmtKind::Assign { targets, values } => self.assign_stmt(targets, values),
            StmtKind::Call(e) => self.expr(e).map(hir::StmtKind::Eval),
            StmtKind::Do(b) => self.block(b).map(hir::StmtKind::Block),
            StmtKind::While { cond, body } => self.while_stmt(cond, body),
            StmtKind::Repeat { body, until } => self.repeat_stmt(body, until),
            StmtKind::If { arms, else_ } => self.if_stmt(arms, else_.as_ref()),
            StmtKind::NumericFor {
                var,
                start,
                limit,
                step,
                body,
                ..
            } => self.numeric_for(*var, start, limit, step.as_ref(), body),
            StmtKind::GenericFor { vars, exprs, body } => {
                self.generic_for(vars, exprs, body, s.span)
            }
            StmtKind::Function { path, func } => self.function_stmt(path, func),
            StmtKind::LocalFunction { name, func } => self.local_function(*name, func),
            StmtKind::Break => Ok(hir::StmtKind::Break),
            StmtKind::Error => Err(self.unparsed(s.span)),
            StmtKind::Goto(name) => {
                self.goto(*name, s.span, stmts);
                return Ok(());
            }
            StmtKind::Label(name) => self.label(*name, s.span),
            StmtKind::Global {
                attrib,
                names,
                values,
            } => match self.global_stmt(*attrib, names, values)? {
                Some(kind) => Ok(kind),
                None => return Ok(()),
            },
            StmtKind::GlobalFunction { name, func } => self.global_function(*name, func, s.span),
            StmtKind::GlobalAll { attrib } => {
                let constant = self.global_attrib(*attrib)?;
                self.declare(Entry::GlobalAll { constant });
                return Ok(());
            }
        }?;
        stmts.push(self.f().add_stmt_at(kind, s.span, at));
        Ok(())
    }

    /// `local names = values`.
    fn local_stmt(
        &mut self,
        attrib: Option<ast::Attrib>,
        names: &[ast::AttName],
        values: &[ast::Expr],
    ) -> LResult<hir::StmtKind> {
        // The parser allows at most one `Close` per list.
        let kinds: Vec<_> = names
            .iter()
            .map(|n| match n.attrib.or(attrib) {
                None => LocalKind::Normal,
                Some(a) if a.kind == AttribKind::Const => LocalKind::Const,
                Some(_) => LocalKind::Close,
            })
            .collect();
        let values = self.expr_list(values)?;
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
        Ok(hir::StmtKind::Let { locals, values })
    }

    /// `targets = values`.
    fn assign_stmt(
        &mut self,
        targets: &[ast::Expr],
        values: &[ast::Expr],
    ) -> LResult<hir::StmtKind> {
        let mut places = Vec::with_capacity(targets.len());
        for t in targets {
            places.push(self.place(t)?);
        }
        let values = self.expr_list(values)?;
        Ok(hir::StmtKind::Assign {
            targets: places,
            values,
        })
    }

    /// `while cond do body end`.
    fn while_stmt(&mut self, cond: &ast::Expr, body: &ast::Block) -> LResult<hir::StmtKind> {
        let cond = self.expr(cond)?;
        Ok(hir::StmtKind::While {
            cond,
            body: self.block(body)?,
        })
    }

    /// `repeat body until cond`.
    fn repeat_stmt(&mut self, body: &ast::Block, until: &ast::Expr) -> LResult<hir::StmtKind> {
        // The condition sees the body's locals, and belongs to the body for `goto`.
        self.open_scope();
        let end_line = self.end_line_of(until.span);
        let mut cond = None;
        let result = self.labelled_block(body, true, end_line, Some((until, &mut cond)));
        self.close_scope();
        let body = result?;
        let until = cond.expect("until condition");
        Ok(hir::StmtKind::Repeat { body, until })
    }

    /// `if cond then ... {elseif cond then ...} [else ...] end`.
    fn if_stmt(
        &mut self,
        arms: &[(ast::Expr, ast::Block)],
        else_: Option<&ast::Block>,
    ) -> LResult<hir::StmtKind> {
        let mut hir_arms = Vec::with_capacity(arms.len());
        for (cond, body) in arms {
            let cond = self.expr(cond)?;
            hir_arms.push((cond, self.block(body)?));
        }
        let else_ = match else_ {
            Some(b) => Some(self.block(b)?),
            None => None,
        };
        Ok(hir::StmtKind::If {
            arms: hir_arms,
            else_,
        })
    }

    /// `for var = start, limit [, step] do body end`.
    fn numeric_for(
        &mut self,
        var: ast::Name,
        start: &ast::Expr,
        limit: &ast::Expr,
        step: Option<&ast::Expr>,
        body: &ast::Block,
    ) -> LResult<hir::StmtKind> {
        let start = self.expr(start)?;
        let limit = self.expr(limit)?;
        let step = match step {
            Some(e) => Some(self.expr(e)?),
            None => None,
        };
        self.open_scope();
        let local = self.new_local(Some(var.sym), var.span, LocalKind::ForControl);
        self.bind(var.sym, local);
        let body = self.block(body);
        self.close_scope();
        Ok(hir::StmtKind::NumericFor {
            var: local,
            start,
            limit,
            step,
            exclusive: false,
            body: body?,
        })
    }

    /// `for vars in exprs do body end`, the statement spanning `span`.
    fn generic_for(
        &mut self,
        vars: &[ast::Name],
        exprs: &[ast::Expr],
        body: &ast::Block,
        span: Span,
    ) -> LResult<hir::StmtKind> {
        let iter = self.expr_list(exprs)?;
        let hidden = [(); 4].map(|_| self.new_local(None, span, LocalKind::Hidden));
        self.open_scope();
        let mut locals = Vec::with_capacity(vars.len());
        for (i, v) in vars.iter().enumerate() {
            // Only the first variable is read-only (5.5; none in 5.4, where lowering lets
            // assignments to it through).
            let kind = if i == 0 {
                LocalKind::ForControl
            } else {
                LocalKind::Normal
            };
            let local = self.new_local(Some(v.sym), v.span, kind);
            self.bind(v.sym, local);
            locals.push(local);
        }
        let body = self.block(body);
        self.close_scope();
        Ok(hir::StmtKind::GenericFor {
            vars: locals,
            iter,
            hidden,
            body: body?,
        })
    }

    /// `function a.b:c (...) ... end`.
    fn function_stmt(
        &mut self,
        path: &ast::FuncPath,
        func: &ast::FuncBody,
    ) -> LResult<hir::StmtKind> {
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
        let (place, name) = match (target, last_key) {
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
        };
        let closure = self.function(func, name, path.method.is_some())?;
        let value = self.add_expr(hir::ExprKind::Closure(closure), func.span);
        Ok(hir::StmtKind::Assign {
            targets: vec![place],
            values: vec![value].into(),
        })
    }

    /// `local function name (...) ... end`.
    fn local_function(&mut self, name: ast::Name, func: &ast::FuncBody) -> LResult<hir::StmtKind> {
        // In scope inside its own body, so it can recurse.
        let local = self.new_local(Some(name.sym), name.span, LocalKind::Normal);
        self.bind(name.sym, local);
        let func = self.function(func, FunctionName::Local(name.sym), false)?;
        Ok(hir::StmtKind::LocalFunction { local, func })
    }

    /// `global names [= values]`: `None` when there are no values, which only declares.
    fn global_stmt(
        &mut self,
        attrib: Option<ast::Attrib>,
        names: &[ast::AttName],
        values: &[ast::Expr],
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
        let values = if values.is_empty() {
            None
        } else {
            Some(self.expr_list(values)?)
        };
        entries.into_iter().for_each(|e| self.declare(e));
        let Some(values) = values else {
            return Ok(None);
        };
        let mut targets = Vec::with_capacity(names.len());
        for n in names {
            targets.push(self.global_place(n.name)?);
        }
        Ok(Some(hir::StmtKind::Define { targets, values }))
    }

    /// `global function name (...) ... end`, the statement spanning `span`.
    fn global_function(
        &mut self,
        name: ast::Name,
        func: &ast::FuncBody,
        span: Span,
    ) -> LResult<hir::StmtKind> {
        // `global f; global f = function ... end`: in scope inside its own body.
        self.declare(Entry::Global {
            name: name.sym,
            constant: false,
        });
        let place = self.global_place(name)?;
        let func = self.function(func, FunctionName::Global(name.sym), false)?;
        let value = self.add_expr(hir::ExprKind::Closure(func), span);
        Ok(hir::StmtKind::Define {
            targets: vec![place],
            values: vec![value].into(),
        })
    }

    /// Whether a `global` declaration's attribute makes it read-only.
    fn global_attrib(&self, attrib: Option<ast::Attrib>) -> LResult<bool> {
        match attrib {
            None => Ok(false),
            Some(a) if a.kind == AttribKind::Const => Ok(true),
            Some(a) => Err(self.error(a.span, "global variables cannot be to-be-closed")),
        }
    }

    fn place(&mut self, target: &ast::Expr) -> LResult<hir::Place> {
        match &target.kind {
            ExprKind::Name(sym) => self.place_for_name(ast::Name {
                sym: *sym,
                span: target.span,
            }),
            ExprKind::Index { obj, key } => {
                let obj = self.expr(obj)?;
                let key = self.expr(key)?;
                Ok(hir::Place::Index { obj, key })
            }
            // The parser only accepts names and indexing as targets.
            _ => unreachable!("assignment target is a name or an index"),
        }
    }

    /// Lowers a function body into a new HIR function and returns its id.
    fn function(
        &mut self,
        body: &ast::FuncBody,
        name: FunctionName,
        is_method: bool,
    ) -> LResult<FuncId> {
        let id = self.begin_function(name, body.span);
        let result = self.function_contents(body, is_method);
        self.end_function(id);
        result.map(|()| id)
    }

    fn function_contents(&mut self, body: &ast::FuncBody, is_method: bool) -> LResult<()> {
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
        let block = self.labelled_block(&body.body, false, end_line, None)?;
        self.f().body = block;
        Ok(())
    }

    // ---- expressions --------------------------------------------------------------------------

    fn expr_list(&mut self, exprs: &[ast::Expr]) -> LResult<hir::ExprList> {
        let mut items = Vec::with_capacity(exprs.len());
        for e in exprs {
            items.push(self.expr(e)?);
        }
        Ok(hir::ExprList::new(items))
    }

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

    /// Lowers `e`. The composite kinds are lowered out of line so that this frame, which
    /// every level of a nested expression passes through, stays small (in debug builds
    /// especially). Chains of operators and suffixes (`a + b + c`, `a.b(c)[d]`) are left-deep
    /// trees as deep as they are long: this recurses into the first [`CHAIN_DEPTH`] links and
    /// lowers the rest of a longer chain in a loop, innermost link first.
    ///
    /// Each expression records where a runtime error from its own operation is reported.
    /// lua5.5 uses the line of the last token read when it emits the instruction, except that
    /// arithmetic, bitwise and concatenation use their operator token and calls the token
    /// opening their arguments.
    fn expr(&mut self, e: &ast::Expr) -> LResult<ExprId> {
        let span = e.span;
        self.check_stack(span)?;
        let kind = match &e.kind {
            ExprKind::Nil => hir::ExprKind::Nil,
            ExprKind::True => hir::ExprKind::Bool(true),
            ExprKind::False => hir::ExprKind::Bool(false),
            ExprKind::Int(n) => hir::ExprKind::Int(*n),
            ExprKind::Float(x) => hir::ExprKind::Float(*x),
            ExprKind::Str(s) => hir::ExprKind::Str(*s),
            ExprKind::Vararg => hir::ExprKind::Vararg,
            ExprKind::Error => return Err(self.unparsed(span)),
            ExprKind::Name(sym) => return self.name_expr(ast::Name { sym: *sym, span }),
            ExprKind::Index { obj, key } => {
                let obj = self.chain_operand(obj)?;
                return self.index_expr(obj, key, span);
            }
            ExprKind::Call {
                callee,
                args,
                args_at,
            } => {
                let callee = self.chain_operand(callee)?;
                return self.call_expr(callee, None, args, span, *args_at);
            }
            ExprKind::Method {
                obj,
                name,
                args,
                args_at,
            } => {
                let obj = self.chain_operand(obj)?;
                return self.call_expr(obj, Some(*name), args, span, *args_at);
            }
            ExprKind::Binary {
                op,
                op_at,
                lhs,
                rhs,
            } => {
                let lhs = self.chain_operand(lhs)?;
                return self.binary_expr(*op, lhs, rhs, span, *op_at);
            }
            ExprKind::Function(body) => return self.function_expr(body, span),
            ExprKind::Table(fields) => return self.table_expr(fields, span),
            ExprKind::Unary { op, expr } => return self.unary_expr(*op, expr, span),
            ExprKind::Paren(inner) => return self.paren_expr(inner, span),
        };
        Ok(self.f().add_expr_at(kind, span, span.start))
    }

    /// The left operand of a chain link: by recursion for the first [`CHAIN_DEPTH`] links of a
    /// chain, then the rest of it in a loop, innermost link first.
    #[inline]
    fn chain_operand(&mut self, lhs: &ast::Expr) -> LResult<ExprId> {
        if self.chain_depth == CHAIN_DEPTH {
            return self.rest_of_chain(lhs);
        }
        self.chain_depth += 1;
        let id = self.expr(lhs);
        self.chain_depth -= 1;
        id
    }

    #[inline(never)]
    fn rest_of_chain(&mut self, e: &ast::Expr) -> LResult<ExprId> {
        let mut links = Vec::new();
        let mut base = e;
        while let Some(lhs) = base.chain_lhs() {
            links.push(base);
            base = lhs;
        }
        let mut id = self.expr(base)?;
        for link in links.into_iter().rev() {
            id = self.link_expr(link, id)?;
        }
        Ok(id)
    }

    /// The chain link `e` (see [`ast::Expr::chain_lhs`]), whose left operand lowered to `lhs`.
    fn link_expr(&mut self, e: &ast::Expr, lhs: ExprId) -> LResult<ExprId> {
        let span = e.span;
        match &e.kind {
            ExprKind::Index { key, .. } => self.index_expr(lhs, key, span),
            ExprKind::Call { args, args_at, .. } => self.call_expr(lhs, None, args, span, *args_at),
            ExprKind::Method {
                name,
                args,
                args_at,
                ..
            } => self.call_expr(lhs, Some(*name), args, span, *args_at),
            ExprKind::Binary { op, op_at, rhs, .. } => {
                self.binary_expr(*op, lhs, rhs, span, *op_at)
            }
            _ => unreachable!("not a chain link"),
        }
    }

    /// `obj[key]`, with `obj` lowered.
    fn index_expr(&mut self, obj: ExprId, key: &ast::Expr, span: Span) -> LResult<ExprId> {
        let key = self.expr(key)?;
        let kind = hir::ExprKind::Index { obj, key };
        Ok(self.f().add_expr_at(kind, span, span.last_byte()))
    }

    /// `callee(args)`, or the method call `callee:name(args)` when `method` is given, with
    /// `callee` lowered.
    fn call_expr(
        &mut self,
        callee: ExprId,
        method: Option<ast::Name>,
        args: &[ast::Expr],
        span: Span,
        args_at: u32,
    ) -> LResult<ExprId> {
        let args = self.expr_list(args)?;
        let kind = match method {
            None => hir::ExprKind::Call { callee, args },
            Some(name) => hir::ExprKind::MethodCall {
                obj: callee,
                name: name.sym,
                args,
            },
        };
        Ok(self.f().add_expr_at(kind, span, args_at))
    }

    /// `function (...) ... end`.
    fn function_expr(&mut self, body: &ast::FuncBody, span: Span) -> LResult<ExprId> {
        let kind = hir::ExprKind::Closure(self.function(body, FunctionName::Anonymous, false)?);
        Ok(self.f().add_expr_at(kind, span, span.start))
    }

    /// `{ fields }`.
    fn table_expr(&mut self, fields: &[Field], span: Span) -> LResult<ExprId> {
        let mut entries = Vec::with_capacity(fields.len());
        for field in fields {
            entries.push(match field {
                Field::Positional(v) => hir::TableEntry::Positional(self.expr(v)?),
                Field::Named(n, v) => {
                    let key = self.add_expr(hir::ExprKind::Str(n.sym), n.span);
                    hir::TableEntry::Keyed(key, self.expr(v)?)
                }
                Field::Keyed(k, v) => {
                    let key = self.expr(k)?;
                    hir::TableEntry::Keyed(key, self.expr(v)?)
                }
            });
        }
        let kind = hir::ExprKind::Table(entries);
        Ok(self.f().add_expr_at(kind, span, span.start))
    }

    /// `lhs op rhs`, the operator at `op_at`.
    fn binary_expr(
        &mut self,
        op: ast::BinOp,
        lhs: ExprId,
        rhs: &ast::Expr,
        span: Span,
        op_at: u32,
    ) -> LResult<ExprId> {
        let rhs = self.expr(rhs)?;
        use ast::BinOp as A;
        use hir::BinOp as H;
        let op = match op {
            A::And => return Ok(self.add_expr(hir::ExprKind::And { lhs, rhs }, span)),
            A::Or => return Ok(self.add_expr(hir::ExprKind::Or { lhs, rhs }, span)),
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
        Ok(self
            .f()
            .add_expr_at(hir::ExprKind::Binary { op, lhs, rhs }, span, at))
    }

    /// `op expr`.
    fn unary_expr(&mut self, op: ast::UnOp, expr: &ast::Expr, span: Span) -> LResult<ExprId> {
        let op = match op {
            ast::UnOp::Neg => hir::UnOp::Neg,
            ast::UnOp::Not => hir::UnOp::Not,
            ast::UnOp::Len => hir::UnOp::Len,
            ast::UnOp::BNot => hir::UnOp::BNot,
        };
        let expr = self.expr(expr)?;
        let kind = hir::ExprKind::Unary { op, expr };
        Ok(self.f().add_expr_at(kind, span, span.start))
    }

    /// `(inner)`, which truncates a call or `...` to one value.
    fn paren_expr(&mut self, inner: &ast::Expr, span: Span) -> LResult<ExprId> {
        let multi = matches!(
            inner.kind,
            ExprKind::Call { .. } | ExprKind::Method { .. } | ExprKind::Vararg
        );
        let inner = self.expr(inner)?;
        if !multi {
            return Ok(inner);
        }
        // `(f())` is exactly one value.
        Ok(self
            .f()
            .add_expr_at(hir::ExprKind::First(inner), span, span.start))
    }
}
