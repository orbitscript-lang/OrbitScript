//! `if`, `match`, loops, `break` and `continue`.

use orbit_hir as hir;
use orbit_hir::{BlockId, ExprId, LabelId, LocalId, LocalKind, Span};

use super::expr::Part;
use super::mode::{Mode, Reporter};
use super::observe::{Local, Observer};
use super::pattern::Access;
use super::walk::{Step, Task};
use super::{Dest, LResult, LoopCtx, Lowerer};
use crate::ast::{self, ExprKind as K};
use crate::code;

/// A numeric `for` header: `a..=b`, `(a..=b).rev()`, `(a..=b).step_by(s)`,
/// `(a..=b).rev().step_by(s)`.
struct RangeHeader<'a> {
    start: &'a ast::Expr,
    end: &'a ast::Expr,
    inclusive: bool,
    rev: bool,
    step: Option<&'a ast::Expr>,
    span: Span,
}

/// A `match` whose arms are being lowered.
struct Match<'a> {
    /// The arms still to come.
    arms: &'a [ast::Arm],
    /// The values the patterns match.
    subjects: Vec<LocalId>,
    dest: Dest,
    span: Span,
    /// The end of the `match`, when some arm has a guard.
    done: Option<LabelId>,
    /// The arms with a test, when none has a guard.
    tested: Vec<(ExprId, BlockId)>,
    /// The first arm that always matches.
    catch_all: Option<BlockId>,
}

impl<'a, M: Mode<'a>> Lowerer<'a, M> {
    pub(super) fn if_expr(&mut self, e: &'a ast::Expr, dest: Dest) -> LResult<Step> {
        let K::If { cond, then, else_ } = &e.kind else {
            unreachable!("an `if`")
        };
        let else_ = else_.as_deref();
        self.expr(cond, move |lx, c| {
            lx.if_arm(Vec::new(), c, then, else_, e.span, dest)
        })
    }

    /// The arm of an `if` whose condition is lowered, and those after it. Further `else if`
    /// arms join the same HIR `If` unless their condition needs statements, which then go in
    /// the `else` block.
    fn if_arm(
        &mut self,
        mut arms: Vec<(ExprId, BlockId)>,
        cond: ExprId,
        then: &'a ast::Block,
        else_: Option<&'a ast::Expr>,
        span: Span,
        dest: Dest,
    ) -> LResult<Step> {
        self.block(then, dest, move |lx, then| {
            arms.push((cond, then));
            let Some(e) = else_ else {
                return lx.end_if(arms, None, span);
            };
            match &e.kind {
                K::If { cond, then, else_ } => {
                    let else_ = else_.as_deref();
                    lx.open_list();
                    lx.expr(cond, move |lx, c| {
                        if lx.out.is_empty() {
                            lx.close_list();
                            return lx.if_arm(arms, c, then, else_, span, dest);
                        }
                        lx.then(move |lx| {
                            let block = lx.close_block(e.span);
                            lx.end_if(arms, Some(block), span)
                        });
                        lx.if_arm(Vec::new(), c, then, else_, e.span, dest)
                    })
                }
                K::Block(b) => {
                    lx.block(b, dest, move |lx, block| lx.end_if(arms, Some(block), span))
                }
                _ => unreachable!("`else` is a block or an `if`"),
            }
        })
    }

    fn end_if(
        &mut self,
        arms: Vec<(ExprId, BlockId)>,
        else_: Option<BlockId>,
        span: Span,
    ) -> LResult<Step> {
        self.push(hir::StmtKind::If { arms, else_ }, span);
        self.done()
    }

    pub(super) fn match_expr(
        &mut self,
        scrutinee: &'a ast::Expr,
        arms: &'a [ast::Arm],
        span: Span,
        dest: Dest,
    ) -> LResult<Step> {
        // A tuple pattern matches several results of the scrutinee.
        let width = arms.iter().map(|a| tuple_width(&a.pat)).max().unwrap_or(1);
        self.open_list();
        let start = move |lx: &mut Self, values| {
            let subjects: Vec<LocalId> = (0..width)
                .map(|_| lx.new_local(None, scrutinee.span, LocalKind::Hidden))
                .collect();
            let locals = subjects.clone();
            lx.push(hir::StmtKind::Let { locals, values }, scrutinee.span);
            // With guards, an arm whose guard fails falls through to the next arm: each arm
            // jumps to the end once its body has run.
            let guards = arms.iter().any(|a| a.guard.is_some());
            let done = guards.then(|| {
                let name = lx.syms.result;
                lx.f().add_label(hir::Label { name, span })
            });
            lx.next_arm(Match {
                arms,
                subjects,
                dest,
                span,
                done,
                tested: Vec::new(),
                catch_all: None,
            })
        };
        if width > 1 {
            self.values(scrutinee, start)
        } else {
            self.single(scrutinee, move |lx, v| start(lx, vec![v].into()))
        }
    }

    /// The arms of a `match` still to be lowered, then its end.
    ///
    /// The arms after one that always matches never run, and the compiler drops them unread.
    /// A collecting walk reads them, for their errors and their names.
    fn next_arm(&mut self, mut m: Match<'a>) -> LResult<Step> {
        let unreached = m.catch_all.is_some();
        let arm = match m.arms.split_first() {
            Some((arm, rest)) if !unreached || M::Reporter::RECOVERS => {
                m.arms = rest;
                arm
            }
            _ => return self.end_match(m),
        };
        let test = self.arm_test(&arm.pat, &m.subjects)?;
        self.open_scope(arm.span);
        self.open_list();
        self.arm_binds(&arm.pat, &m.subjects)?;
        let done = m.done.filter(|_| !unreached);
        self.arm_body(arm, m.dest, done, move |lx, block| {
            match test {
                _ if unreached => {}
                Some(t) if m.done.is_some() => {
                    let arms = vec![(t, block)];
                    lx.push(hir::StmtKind::If { arms, else_: None }, arm.span);
                }
                Some(t) => m.tested.push((t, block)),
                None if m.done.is_some() => {
                    lx.push(hir::StmtKind::Block(block), arm.span);
                    if arm.guard.is_none() {
                        m.catch_all = Some(block);
                    }
                }
                None => m.catch_all = Some(block),
            }
            lx.next_arm(m)
        })
    }

    fn end_match(&mut self, m: Match<'a>) -> LResult<Step> {
        let span = m.span;
        if let Some(done) = m.done {
            if m.catch_all.is_none() {
                self.no_match(m.subjects[0], span);
            }
            self.push(hir::StmtKind::Label(done), span);
        } else {
            // An `if` chain, the first catch-all arm (if any) as its `else`.
            let else_ = match m.catch_all {
                Some(block) => block,
                None => {
                    self.open_list();
                    self.no_match(m.subjects[0], span);
                    self.close_block(span)
                }
            };
            let kind = if m.tested.is_empty() {
                hir::StmtKind::Block(else_)
            } else {
                hir::StmtKind::If {
                    arms: m.tested,
                    else_: Some(else_),
                }
            };
            self.push(kind, span);
        }
        let block = self.close_block(span);
        self.push(hir::StmtKind::Block(block), span);
        self.done()
    }

    /// The test for an arm's pattern (`None` if it always matches).
    fn arm_test(&mut self, pat: &'a ast::Pat, subjects: &[LocalId]) -> LResult<Option<ExprId>> {
        if let ast::PatKind::Or(alts) = &pat.kind {
            if alts
                .iter()
                .any(|a| matches!(a.kind, ast::PatKind::Tuple(_)))
            {
                // `(0, _) | (_, 0)`: alternatives over all the subjects.
                let mut test: Option<ExprId> = None;
                for (i, alt) in alts.iter().enumerate() {
                    let mut binds = Vec::new();
                    match &alt.kind {
                        ast::PatKind::Tuple(items) => {
                            for (item, &s) in items.iter().zip(subjects) {
                                self.pattern_binds(item, &Access::Local(s), &mut binds)?;
                            }
                        }
                        _ => self.pattern_binds(alt, &Access::Local(subjects[0]), &mut binds)?,
                    }
                    if !binds.is_empty() {
                        self.report(
                            alt.span,
                            code::OR_PATTERN_BINDING,
                            "bindings inside `|` patterns are not supported yet",
                        )?;
                    }
                    let Some(t) = self.arm_test(alt, subjects)? else {
                        // As for an alternative of one value that always matches.
                        if M::Reporter::RECOVERS {
                            for unreached in &alts[i + 1..] {
                                self.arm_test(unreached, subjects)?;
                            }
                        }
                        return Ok(None);
                    };
                    test = Some(match test {
                        None => t,
                        Some(prev) => {
                            self.add_expr(hir::ExprKind::Or { lhs: prev, rhs: t }, pat.span)
                        }
                    });
                }
                return Ok(test);
            }
        }
        if let ast::PatKind::Tuple(items) = &pat.kind {
            let mut test = None;
            for (item, &s) in items.iter().zip(subjects) {
                let t = self.pattern_test(item, &Access::Local(s))?;
                test = self.and_tests(test, t, pat.span);
            }
            return Ok(test);
        }
        self.pattern_test(pat, &Access::Local(subjects[0]))
    }

    /// Declares what an arm's pattern binds.
    fn arm_binds(&mut self, pat: &'a ast::Pat, subjects: &[LocalId]) -> LResult<()> {
        let mut binds = Vec::new();
        if let ast::PatKind::Tuple(items) = &pat.kind {
            for (item, &s) in items.iter().zip(subjects) {
                self.pattern_binds(item, &Access::Local(s), &mut binds)?;
            }
        } else {
            self.pattern_binds(pat, &Access::Local(subjects[0]), &mut binds)?;
        }
        self.emit_binds(binds, None);
        Ok(())
    }

    /// An arm's guard and body, in the scope and the statement list opened for it, which end
    /// here. With `done`, the body jumps there when it finishes.
    fn arm_body(
        &mut self,
        arm: &'a ast::Arm,
        dest: Dest,
        done: Option<LabelId>,
        then: impl FnOnce(&mut Self, BlockId) -> LResult<Step> + 'a,
    ) -> LResult<Step> {
        self.then(move |lx| {
            lx.close_scope(arm.span);
            let block = lx.close_block(arm.span);
            then(lx, block)
        });
        self.open_list();
        self.then(move |lx| {
            if let Some(done) = done {
                lx.push(hir::StmtKind::Goto(done), arm.span);
            }
            let body = lx.close_list();
            let Some(guard) = &arm.guard else {
                lx.out.extend(body);
                return lx.done();
            };
            lx.expr(guard, move |lx, c| {
                let block = lx.new_block(body, arm.body.span);
                let arms = vec![(c, block)];
                lx.push(hir::StmtKind::If { arms, else_: None }, arm.span);
                lx.done()
            })
        });
        self.start(Task::Tail(&arm.body, dest))
    }

    /// `error("no match arm for value of type " .. <name>)`, the name being the value's
    /// `__name` or its Lua type.
    fn no_match(&mut self, subject: LocalId, span: Span) {
        let s = self.local_expr(subject, span);
        let mt = self.call_global(self.syms.getmetatable, vec![s], span);
        let empty = self.add_expr(hir::ExprKind::Table(Vec::new()), span);
        let mt = self.add_expr(
            hir::ExprKind::Or {
                lhs: mt,
                rhs: empty,
            },
            span,
        );
        let name = self.field(mt, self.syms.name, span);
        let s = self.local_expr(subject, span);
        let ty = self.call_global(self.syms.type_, vec![s], span);
        let ty = self.add_expr(hir::ExprKind::First(ty), span);
        let name = self.add_expr(hir::ExprKind::Or { lhs: name, rhs: ty }, span);
        let prefix = self.intern(b"no match arm for value of type ");
        let prefix = self.str_expr(prefix, span);
        let msg = self.add_expr(
            hir::ExprKind::Binary {
                op: hir::BinOp::Concat,
                lhs: prefix,
                rhs: name,
            },
            span,
        );
        let call = self.call_global(self.syms.error, vec![msg], span);
        self.push(hir::StmtKind::Eval(call), span);
    }

    // ---- loops --------------------------------------------------------------------------------

    /// `loop` (no `cond`) or `while cond`.
    pub(super) fn loop_(
        &mut self,
        label: Option<ast::Name>,
        cond: Option<&'a ast::Expr>,
        body: &'a ast::Block,
        span: Span,
        dest: Dest,
    ) -> LResult<Step> {
        // The loop's own statements: a condition that needs statements is checked inside.
        self.open_list();
        let is_loop = cond.is_none();
        let start = move |lx: &mut Self, mut cond| {
            lx.cur().loops.push(LoopCtx {
                label: label.map(|l| l.sym),
                is_loop,
                dest,
                brk: None,
                cont: None,
            });
            if !lx.out.is_empty() {
                let not = lx.add_expr(
                    hir::ExprKind::Unary {
                        op: hir::UnOp::Not,
                        expr: cond,
                    },
                    span,
                );
                lx.open_list();
                lx.push(hir::StmtKind::Break, span);
                let brk = lx.close_block(span);
                lx.push(
                    hir::StmtKind::If {
                        arms: vec![(not, brk)],
                        else_: None,
                    },
                    span,
                );
                cond = lx.add_expr(hir::ExprKind::Bool(true), span);
            }
            lx.block(body, Dest::Discard, move |lx, inner| {
                let (body, brk) = lx.end_loop(inner, body.span);
                lx.push(hir::StmtKind::While { cond, body }, span);
                lx.break_label(brk, span)
            })
        };
        match cond {
            None => {
                let always = self.add_expr(hir::ExprKind::Bool(true), span);
                start(self, always)
            }
            Some(c) => self.expr(c, start),
        }
    }

    /// Ends the innermost loop. Gives its HIR body (the statements of the list opened for it,
    /// which ends here, then the source body `inner`, then the `continue` label), and the label
    /// its `break`s jump to, which goes after the loop.
    fn end_loop(&mut self, inner: BlockId, span: Span) -> (BlockId, Option<LabelId>) {
        let ctx = self.cur().loops.pop().expect("loop");
        if self.out.is_empty() && ctx.cont.is_none() {
            self.close_list();
            return (inner, ctx.brk);
        }
        self.push(hir::StmtKind::Block(inner), span);
        if let Some(cont) = ctx.cont {
            self.push(hir::StmtKind::Label(cont), span);
        }
        (self.close_block(span), ctx.brk)
    }

    fn break_label(&mut self, brk: Option<LabelId>, span: Span) -> LResult<Step> {
        if let Some(brk) = brk {
            self.push(hir::StmtKind::Label(brk), span);
        }
        self.done()
    }

    pub(super) fn for_(
        &mut self,
        label: Option<ast::Name>,
        pat: &'a ast::Pat,
        iter: &'a ast::Expr,
        body: &'a ast::Block,
        span: Span,
    ) -> LResult<Step> {
        let header = self.range_header(iter)?;
        // After an error in the pattern, the names it meant to bind are declared in the loop
        // as plain variables.
        let mut recovered: Vec<&'a ast::Pat> = Vec::new();
        // The loop variables, checked before anything is lowered.
        let names: Vec<Option<ast::Name>> = match &pat.kind {
            ast::PatKind::Bind { name, mutable } => {
                if *mutable {
                    self.report(
                        pat.span,
                        code::MUT_LOOP_VARIABLE,
                        "loop variables can't be `mut`; copy into a `let mut` in the body",
                    )?;
                    recovered.push(pat);
                    vec![None]
                } else {
                    vec![Some(*name)]
                }
            }
            ast::PatKind::Wild => vec![None],
            ast::PatKind::Tuple(items) if header.is_none() => {
                let mut names = Vec::new();
                for item in items {
                    match &item.kind {
                        ast::PatKind::Bind {
                            name,
                            mutable: false,
                        } => names.push(Some(*name)),
                        ast::PatKind::Wild => names.push(None),
                        _ => {
                            self.report(
                                item.span,
                                code::FOR_PATTERN,
                                "a `for` pattern holds names or `_`",
                            )?;
                            recovered.push(item);
                            names.push(None);
                        }
                    }
                }
                names
            }
            _ => {
                self.report(
                    pat.span,
                    code::FOR_PATTERN,
                    "a `for` pattern holds a name, `_` or a tuple of them",
                )?;
                recovered.push(pat);
                vec![None]
            }
        };
        // The loop variables' scope, as the observer is told of it.
        let extent = pat.span.to(body.span);
        let loop_var = move |name: ast::Name| Local {
            full: name.span,
            let_end: None,
            def: None,
        };

        let Some(h) = header else {
            return self.values(iter, move |lx, iter| {
                let hidden = [(); 4].map(|_| lx.new_local(None, span, LocalKind::Hidden));
                lx.open_scope(extent);
                lx.declare_recovered(&recovered);
                let mut vars = Vec::with_capacity(names.len());
                for (i, n) in names.iter().enumerate() {
                    // Only the first variable is the control variable (as in Lua 5.5); all
                    // are immutable here.
                    let kind = if i == 0 {
                        LocalKind::ForControl
                    } else {
                        LocalKind::Normal
                    };
                    let local =
                        lx.new_local(n.map(|n| n.sym), n.map_or(pat.span, |n| n.span), kind);
                    if let Some(n) = *n {
                        let id = lx.observer.local(n, loop_var(n));
                        lx.bind_local(n.sym, local, false, id);
                    }
                    vars.push(local);
                }
                lx.for_body(label, body, span, move |body| hir::StmtKind::GenericFor {
                    vars,
                    iter,
                    hidden,
                    body,
                })
            });
        };
        let mut parts = vec![Part::Expr(h.start), Part::Expr(h.end)];
        parts.extend(h.step.map(Part::Expr));
        self.parts(parts, move |lx, ids| {
            let (start, limit, step) = lx.range_bounds(&h, &ids);
            lx.open_scope(extent);
            lx.declare_recovered(&recovered);
            let var = lx.new_local(
                names[0].map(|n| n.sym),
                names[0].map_or(pat.span, |n| n.span),
                LocalKind::ForControl,
            );
            if let Some(n) = names[0] {
                let id = lx.observer.local(n, loop_var(n));
                lx.bind_local(n.sym, var, false, id);
            }
            let exclusive = !h.inclusive && !h.rev;
            lx.for_body(label, body, span, move |body| hir::StmtKind::NumericFor {
                var,
                start,
                limit,
                step,
                exclusive,
                body,
            })
        })
    }

    /// The start, limit and step of a numeric `for`, from the lowered operands of its header.
    fn range_bounds(
        &mut self,
        h: &RangeHeader<'a>,
        ids: &[ExprId],
    ) -> (ExprId, ExprId, Option<ExprId>) {
        let step = ids.get(2).copied();
        if !h.rev {
            return (ids[0], ids[1], step);
        }
        // Counting down from the end: the start is evaluated first, as written.
        let first = self.stable(ids[0]);
        let end = if h.inclusive {
            ids[1]
        } else {
            // `(a..b).rev()` counts down from `b - 1`, as Rust's does.
            let one = self.add_expr(hir::ExprKind::Int(1), h.span);
            self.add_expr(
                hir::ExprKind::Binary {
                    op: hir::BinOp::Sub,
                    lhs: ids[1],
                    rhs: one,
                },
                h.span,
            )
        };
        let step = match step {
            None => hir::ExprKind::Int(-1),
            Some(expr) => hir::ExprKind::Unary {
                op: hir::UnOp::Neg,
                expr,
            },
        };
        let step = self.add_expr(step, h.span);
        (end, first, Some(step))
    }

    /// Declares in the loop's scope the names of the patterns it couldn't have as loop
    /// variables. Only a collecting walk has any, and its HIR is dropped.
    fn declare_recovered(&mut self, pats: &[&'a ast::Pat]) {
        for pat in pats {
            self.declare_pattern_names(pat, None);
        }
    }

    /// A `for` loop's body, and the label its `break`s jump to, which goes after the loop. The
    /// scope of the loop's variables ends with it.
    fn for_body(
        &mut self,
        label: Option<ast::Name>,
        body: &'a ast::Block,
        span: Span,
        kind: impl FnOnce(BlockId) -> hir::StmtKind + 'a,
    ) -> LResult<Step> {
        self.cur().loops.push(LoopCtx {
            label: label.map(|l| l.sym),
            is_loop: false,
            dest: Dest::Discard,
            brk: None,
            cont: None,
        });
        self.open_list();
        self.block(body, Dest::Discard, move |lx, inner| {
            let (body, brk) = lx.end_loop(inner, body.span);
            lx.close_scope(span);
            lx.push(kind(body), span);
            lx.break_label(brk, span)
        })
    }

    /// Recognises a numeric `for` header.
    fn range_header(&mut self, iter: &'a ast::Expr) -> LResult<Option<RangeHeader<'a>>> {
        let mut e = iter;
        let mut step = None;
        let mut rev = false;
        if let K::MethodCall {
            obj, name, args, ..
        } = &e.kind
        {
            if name.sym == self.syms.step_by {
                if args.len() != 1 {
                    self.report(e.span, code::RANGE_ADAPTER, "`step_by` takes one step")?;
                }
                step = args.first();
                e = obj;
            }
        }
        if let K::MethodCall {
            obj, name, args, ..
        } = &e.kind
        {
            if name.sym == self.syms.rev {
                if !args.is_empty() {
                    self.report(e.span, code::RANGE_ADAPTER, "`rev` takes no arguments")?;
                }
                rev = true;
                e = obj;
            }
        }
        if let K::Paren(inner) = &e.kind {
            e = inner;
        }
        match &e.kind {
            K::Range {
                start,
                end,
                inclusive,
            } => Ok(Some(RangeHeader {
                start,
                end,
                inclusive: *inclusive,
                rev,
                step,
                span: e.span,
            })),
            _ => {
                if rev || step.is_some() {
                    self.report(
                        iter.span,
                        code::RANGE_ADAPTER,
                        "`.rev()` and `.step_by(s)` apply to a range in a `for` header, in that order",
                    )?;
                    // Goes on with the range these calls are on, if there is one.
                    while let K::MethodCall { obj: inner, .. } | K::Paren(inner) = &e.kind {
                        e = inner;
                    }
                    if let K::Range {
                        start,
                        end,
                        inclusive,
                    } = &e.kind
                    {
                        return Ok(Some(RangeHeader {
                            start,
                            end,
                            inclusive: *inclusive,
                            rev,
                            step,
                            span: e.span,
                        }));
                    }
                }
                Ok(None)
            }
        }
    }

    /// The loop a `break` or `continue` leaves. `None` is the recovery from the errors here:
    /// there is no such loop.
    fn find_loop(
        &mut self,
        label: Option<ast::Name>,
        span: Span,
        what: &str,
    ) -> LResult<Option<usize>> {
        let ctx = self.funcs.last().expect("function");
        let found = match label {
            None => ctx.loops.len().checked_sub(1),
            Some(l) => ctx.loops.iter().rposition(|c| c.label == Some(l.sym)),
        };
        if found.is_some() {
            return Ok(found);
        }
        if ctx.scope_action {
            self.report(
                span,
                code::LEAVES_SCOPE_ACTION,
                format!("`{what}` can't leave a `scope` action"),
            )?;
            return Ok(None);
        }
        match label {
            None => self.report(
                span,
                code::OUTSIDE_LOOP,
                format!("`{what}` outside of a loop"),
            )?,
            Some(l) => self.report(
                l.span,
                code::UNDECLARED_LABEL,
                format!("use of undeclared label `'{}`", self.text(l.sym)),
            )?,
        };
        Ok(None)
    }

    pub(super) fn break_(
        &mut self,
        label: Option<ast::Name>,
        value: Option<&'a ast::Expr>,
        span: Span,
    ) -> LResult<Step> {
        let Some(i) = self.find_loop(label, span, "break")? else {
            return match value {
                Some(v) => self.only_check(v),
                None => self.done(),
            };
        };
        let leave = move |lx: &mut Self| {
            if i + 1 == lx.cur().loops.len() {
                lx.push(hir::StmtKind::Break, span);
            } else {
                let label = lx.loop_label(i, true, span);
                lx.push(hir::StmtKind::Goto(label), span);
            }
            lx.done()
        };
        let Some(v) = value else {
            return leave(self);
        };
        if !self.cur().loops[i].is_loop {
            self.report(
                v.span,
                code::BREAK_VALUE,
                "`break` with a value is only allowed in `loop`",
            )?;
            return self.only_check(v);
        }
        match self.cur().loops[i].dest {
            // The loop is the function's result: returning is the same as breaking.
            Dest::Return => self.values(v, move |lx, values| {
                lx.push(hir::StmtKind::Return(values), span);
                lx.done()
            }),
            dest => {
                self.then(leave);
                self.start(Task::Tail(v, dest))
            }
        }
    }

    pub(super) fn continue_(&mut self, label: Option<ast::Name>, span: Span) -> LResult<()> {
        let Some(i) = self.find_loop(label, span, "continue")? else {
            return Ok(());
        };
        let label = self.loop_label(i, false, span);
        self.push(hir::StmtKind::Goto(label), span);
        Ok(())
    }

    /// The label after loop `i` (`brk`) or at the end of its body.
    fn loop_label(&mut self, i: usize, brk: bool, span: Span) -> LabelId {
        let existing = if brk {
            self.cur().loops[i].brk
        } else {
            self.cur().loops[i].cont
        };
        if let Some(l) = existing {
            return l;
        }
        let name = self.cur().loops[i].label.unwrap_or(self.syms.result);
        let l = self.f().add_label(hir::Label { name, span });
        if brk {
            self.cur().loops[i].brk = Some(l);
        } else {
            self.cur().loops[i].cont = Some(l);
        }
        l
    }
}

/// How many results a pattern matches (a tuple pattern's length, else 1).
fn tuple_width(p: &ast::Pat) -> usize {
    match &p.kind {
        ast::PatKind::Tuple(items) => items.len(),
        ast::PatKind::Or(alts) => alts.iter().map(tuple_width).max().unwrap_or(1),
        _ => 1,
    }
}
