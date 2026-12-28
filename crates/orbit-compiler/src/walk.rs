//! The walk over a function's statements and expressions.
//!
//! Compiling a construct needs the code of its parts in between its own instructions, which is
//! naturally a recursion. Here it is a loop over a stack of [`Task`]s instead, so that how deeply
//! a program nests is limited by memory and not by the native stack.
//!
//! A method that evaluates an expression or compiles a block therefore only *starts* it, and
//! takes what comes after as a closure:
//!
//! ```ignore
//! self.expr_any(lhs, move |c, (a, _)| {
//!     c.expr_any(rhs, move |c, (b, _)| {
//!         c.emit(Op::Add { dst, a, b });
//!         c.finish(None)
//!     })
//! })
//! ```
//!
//! Such a method returns a [`Step`], and must be the last thing its caller does: code after the
//! call would run before the expression is compiled. The compiler checks that, because a function
//! that returns `Step` has to get it from somewhere, and an ignored one is a warning.

use orbit_bytecode::{Op, Origin};
use orbit_hir::{BlockId, ExprId};

use crate::func::{FuncState, Label, Result};

/// Proof that a construct is done or that the tasks finishing it are on the stack.
#[must_use = "what follows a started expression goes into its closure"]
pub(crate) struct Step(());

/// A step of the walk.
pub(crate) enum Task<'a> {
    /// Evaluates a compound expression into a register.
    Expr(ExprId, u8),
    /// Evaluates a call or `...` at the top of the stack into a register and those after it,
    /// giving this many values (all of them for `MULTI`).
    Multi(ExprId, u8, u8),
    /// Jumps to a label if an expression is truthy (or falsy).
    Cond(ExprId, bool, Label),
    /// The statements of a block from this one on.
    Stmts(BlockId, usize),
    /// Frees the registers from this one on.
    Free(usize),
    /// Places a label.
    Place(Label),
    /// Emits a move that keeps the value's origin.
    Move { dst: u8, src: u8 },
    /// Anything else.
    Then(Then<'a>),
}

type Then<'a> = Box<dyn FnOnce(&mut FuncState<'a>) -> Result<Step> + 'a>;

impl<'a> FuncState<'a> {
    pub(crate) fn run(&mut self) -> Result<()> {
        while let Some(task) = self.tasks.pop() {
            let Step(()) = match task {
                Task::Expr(e, dst) => self.compound_to(e, dst)?,
                Task::Multi(e, base, nresults) => self.multi(e, base, nresults)?,
                Task::Cond(e, jump_if, target) => self.cond(e, jump_if, target)?,
                Task::Stmts(b, i) => self.stmts(b, i)?,
                Task::Free(mark) => {
                    self.free = mark;
                    Step(())
                }
                Task::Place(label) => {
                    self.place(label);
                    Step(())
                }
                Task::Move { dst, src } => {
                    self.emit(Op::Move { dst, src });
                    Step(())
                }
                Task::Then(then) => then(self)?,
            };
        }
        Ok(())
    }

    /// Runs `then` after what is started next.
    pub(crate) fn then(&mut self, then: impl FnOnce(&mut Self) -> Result<Step> + 'a) {
        self.tasks.push(Task::Then(Box::new(then)));
    }

    /// Starts `task`, the last thing to do here.
    pub(crate) fn start(&mut self, task: Task<'a>) -> Result<Step> {
        self.tasks.push(task);
        self.done()
    }

    /// Nothing more to do here.
    pub(crate) fn done(&mut self) -> Result<Step> {
        Ok(Step(()))
    }

    /// The expression is evaluated; its value came from `origin`.
    pub(crate) fn finish(&mut self, origin: Option<Origin>) -> Result<Step> {
        self.last_origin = origin;
        self.done()
    }
}
