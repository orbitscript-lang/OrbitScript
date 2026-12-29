//! The walk over a module's statements and expressions.
//!
//! Lowering a construct has work to do between and after its parts, which is naturally a
//! recursion. Here it is a loop over a stack of [`Task`]s instead, so that how deeply a program
//! nests is limited by memory and not by the native stack.
//!
//! A method that lowers an expression or a block therefore only *starts* it, and takes what
//! comes after as a closure:
//!
//! ```ignore
//! self.single(operand, move |lx, operand| {
//!     let kind = hir::ExprKind::Unary { op, expr: operand };
//!     lx.give(kind, span)
//! })
//! ```
//!
//! Such a method returns a [`Step`], and must be the last thing its caller does: code after the
//! call would run before the expression is lowered. The compiler checks that, because a function
//! that returns `Step` has to get it from somewhere, and an ignored one is a warning.

use orbit_hir as hir;
use orbit_hir::{BlockId, ExprId, Span, StmtId};

use super::mode::Mode;
use super::{Dest, LResult, Lowerer};
use crate::ast;

/// Proof that a construct is done or that the tasks finishing it are on the stack.
#[must_use = "what follows a started expression goes into its closure"]
pub(super) struct Step(());

/// A step of the walk.
pub(super) enum Task<'a, M: Mode<'a>> {
    /// Lowers an expression and gives it.
    Expr(&'a ast::Expr),
    /// Lowers an expression in a final position.
    Tail(&'a ast::Expr, Dest),
    /// Lowers statements in order.
    Stmts(&'a [ast::Stmt]),
    /// Anything else.
    Then(Then<'a, M>),
}

type Then<'a, M> = Box<dyn FnOnce(&mut Lowerer<'a, M>) -> LResult<Step> + 'a>;

impl<'a, M: Mode<'a>> Lowerer<'a, M> {
    pub(super) fn run(&mut self) -> LResult<()> {
        while let Some(task) = self.tasks.pop() {
            let Step(()) = match task {
                Task::Expr(e) => self.compound(e)?,
                Task::Tail(e, dest) => self.tail(e, dest)?,
                Task::Stmts(stmts) => {
                    let Some((first, rest)) = stmts.split_first() else {
                        continue;
                    };
                    self.tasks.push(Task::Stmts(rest));
                    self.stmt(first)?
                }
                Task::Then(then) => then(self)?,
            };
        }
        Ok(())
    }

    /// Runs `then` after what is started next.
    pub(super) fn then(&mut self, then: impl FnOnce(&mut Self) -> LResult<Step> + 'a) {
        self.tasks.push(Task::Then(Box::new(then)));
    }

    /// Starts `task`, the last thing to do here.
    pub(super) fn start(&mut self, task: Task<'a, M>) -> LResult<Step> {
        self.tasks.push(task);
        self.done()
    }

    /// Nothing more to do here.
    pub(super) fn done(&mut self) -> LResult<Step> {
        Ok(Step(()))
    }

    /// The expression being lowered is `id`.
    pub(super) fn give_id(&mut self, id: ExprId) -> LResult<Step> {
        self.given = id;
        self.done()
    }

    /// The expression being lowered is a new one.
    pub(super) fn give(&mut self, kind: hir::ExprKind, span: Span) -> LResult<Step> {
        let id = self.add_expr(kind, span);
        self.give_id(id)
    }

    // ---- statement lists ----------------------------------------------------------------------

    /// Starts a new list of statements, which [`Self::push`] adds to until it is closed.
    pub(super) fn open_list(&mut self) {
        self.outer.push(std::mem::take(&mut self.out));
    }

    /// Ends the innermost list and gives its statements.
    pub(super) fn close_list(&mut self) -> Vec<StmtId> {
        let outer = self.outer.pop().expect("an open statement list");
        std::mem::replace(&mut self.out, outer)
    }

    /// Ends the innermost list and makes a block of it.
    pub(super) fn close_block(&mut self, span: Span) -> BlockId {
        let stmts = self.close_list();
        self.new_block(stmts, span)
    }
}
