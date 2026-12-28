//! Expressions, value lists, and hoisting with left-to-right spills.

use orbit_hir as hir;
use orbit_hir::{ExprId, LocalKind, Span};

use super::items::{FnBody, FnSource};
use super::mode::{Mode, Sym};
use super::observe::Observer;
use super::walk::{Step, Task};
use super::{Dest, LResult, Lowerer, Resolved};
use crate::ast::{self, ExprKind as K};
use crate::code;

/// One operand of a construct whose operands are lowered in order (see [`Lowerer::parts`]).
pub(super) enum Part<'a> {
    /// One value.
    Expr(&'a ast::Expr),
    /// A name read as a value: a struct literal's shorthand field.
    Name(ast::Name),
    /// An item of a call's arguments or a table's positional entries: one value, or all of a
    /// spread's values when `last`.
    Item(&'a ast::Expr, bool),
}

/// Whether `e` has no expressions or statements inside, so lowering it needs no walk.
pub(super) fn is_leaf(e: &ast::Expr) -> bool {
    matches!(
        e.kind,
        K::Nil
            | K::True
            | K::False
            | K::Int(_)
            | K::Float(_)
            | K::Str(_)
            | K::Error
            | K::Name(_)
            | K::SelfValue
            | K::SelfType
    )
}

/// A path without its `::name`s.
fn path_base(mut e: &ast::Expr) -> &ast::Expr {
    while let K::Path { base, .. } = &e.kind {
        e = base;
    }
    e
}

/// The items of a call's arguments, an array or a tuple, as operands.
fn item_parts(items: &[ast::Expr]) -> impl Iterator<Item = Part<'_>> {
    let last = items.len().saturating_sub(1);
    items
        .iter()
        .enumerate()
        .map(move |(i, e)| Part::Item(e, i == last))
}

pub(super) fn bin_op(op: ast::BinOp) -> hir::BinOp {
    use ast::BinOp as A;
    use hir::BinOp as H;
    match op {
        A::Eq => H::Eq,
        A::Ne => H::Ne,
        A::Lt => H::Lt,
        A::Le => H::Le,
        A::Gt => H::Gt,
        A::Ge => H::Ge,
        A::BOr => H::BOr,
        A::BXor => H::BXor,
        A::BAnd => H::BAnd,
        A::Shl => H::Shl,
        A::Shr => H::Shr,
        A::Add => H::Add,
        A::Sub => H::Sub,
        A::Concat => H::Concat,
        A::Mul => H::Mul,
        A::Div => H::Div,
        A::IDiv => H::IDiv,
        A::Mod => H::Mod,
        A::Pow => H::Pow,
        A::And | A::Or => unreachable!("`&&` and `||` are lowered to `And`/`Or`"),
    }
}

/// What an expression does with its lowered operands.
type WithParts<'a, M> = Box<dyn FnOnce(&mut Lowerer<'a, M>, Vec<ExprId>) -> LResult<Step> + 'a>;

impl<'a, M: Mode<'a>> Lowerer<'a, M> {
    /// Lowers operands in order and gives them to `then`. When an operand hoists statements, the
    /// operands before it that a statement could change are first saved in temporaries, so they
    /// are still evaluated first.
    pub(super) fn parts(
        &mut self,
        parts: Vec<Part<'a>>,
        then: impl FnOnce(&mut Self, Vec<ExprId>) -> LResult<Step> + 'a,
    ) -> LResult<Step> {
        let mut ids = Vec::with_capacity(parts.len());
        let mut parts = parts.into_iter();
        match self.leading_leaves(&mut parts, &mut ids)? {
            Some(part) => self.compound_part(part, parts, ids, Box::new(then)),
            None => then(self, ids),
        }
    }

    /// Lowers operands from `parts` on to `ids`, up to the first that isn't a leaf, which it
    /// gives.
    fn leading_leaves(
        &mut self,
        parts: &mut std::vec::IntoIter<Part<'a>>,
        ids: &mut Vec<ExprId>,
    ) -> LResult<Option<Part<'a>>> {
        for part in parts {
            ids.push(match part {
                Part::Name(name) => self.name_expr(name)?,
                Part::Expr(e) | Part::Item(e, _) if is_leaf(e) => self.leaf(e)?,
                Part::Expr(_) | Part::Item(..) => return Ok(Some(part)),
            });
        }
        Ok(None)
    }

    /// [`Self::parts`] from `part`, which isn't a leaf, on, with the operands before it lowered
    /// to `ids`.
    fn compound_part(
        &mut self,
        part: Part<'a>,
        mut parts: std::vec::IntoIter<Part<'a>>,
        mut ids: Vec<ExprId>,
        then: WithParts<'a, M>,
    ) -> LResult<Step> {
        let mark = self.out.len();
        self.then(move |lx| {
            lx.spill(&mut ids, mark);
            ids.push(lx.given);
            match lx.leading_leaves(&mut parts, &mut ids)? {
                Some(part) => lx.compound_part(part, parts, ids, then),
                None => then(lx, ids),
            }
        });
        match part {
            Part::Name(_) => unreachable!("a name is a leaf"),
            Part::Expr(e) => self.start(Task::Expr(e)),
            Part::Item(e, last) => self.item_value(e, last),
        }
    }

    /// Saves the operands `ids` in temporaries before the statements from `mark` on, if there
    /// are any and they could change the operands' values.
    pub(super) fn spill(&mut self, ids: &mut [ExprId], mark: usize) {
        if self.out.len() == mark {
            return;
        }
        let mut spills = Vec::new();
        for id in ids {
            if !self.is_stable(*id) {
                let span = self.f().expr(*id).span;
                let local = self.new_local(None, span, LocalKind::Hidden);
                let stmt = self.f().add_stmt(
                    hir::StmtKind::Let {
                        locals: vec![local],
                        values: vec![*id].into(),
                    },
                    span,
                );
                spills.push(stmt);
                *id = self.local_expr(local, span);
            }
        }
        self.out.splice(mark..mark, spills);
    }

    /// Whether no statement lowering emits can change the expression's value: constants,
    /// closures, and locals that are never reassigned.
    fn is_stable(&mut self, id: ExprId) -> bool {
        match self.f().expr(id).kind {
            hir::ExprKind::Nil
            | hir::ExprKind::Bool(_)
            | hir::ExprKind::Int(_)
            | hir::ExprKind::Float(_)
            | hir::ExprKind::Str(_)
            | hir::ExprKind::Closure(_) => true,
            hir::ExprKind::Local(l) => matches!(
                self.f().local(l).kind,
                LocalKind::Const | LocalKind::ForControl | LocalKind::Hidden | LocalKind::Close
            ),
            _ => false,
        }
    }

    /// The expression itself if it is stable, otherwise a temporary holding it.
    pub(super) fn stable(&mut self, id: ExprId) -> ExprId {
        if self.is_stable(id) {
            return id;
        }
        let span = self.f().expr(id).span;
        let local = self.temp(Some(id), span);
        self.local_expr(local, span)
    }

    /// A second node reading the same stable expression.
    pub(super) fn copy_stable(&mut self, id: ExprId) -> ExprId {
        let e = self.f().expr(id).clone();
        self.f().add_expr_at(e.kind, e.span, e.at)
    }

    /// One value: a call or `...` is truncated to its first result.
    pub(super) fn single(
        &mut self,
        e: &'a ast::Expr,
        then: impl FnOnce(&mut Self, ExprId) -> LResult<Step> + 'a,
    ) -> LResult<Step> {
        self.expr(e, move |lx, id| {
            let id = lx.first(id);
            then(lx, id)
        })
    }

    fn first(&mut self, id: ExprId) -> ExprId {
        let e = self.f().expr(id);
        if e.kind.is_multi() {
            let span = e.span;
            self.add_expr(hir::ExprKind::First(id), span)
        } else {
            id
        }
    }

    /// A list of values: a tuple's items, all of a call's results, or one value.
    pub(super) fn values(
        &mut self,
        e: &'a ast::Expr,
        then: impl FnOnce(&mut Self, hir::ExprList) -> LResult<Step> + 'a,
    ) -> LResult<Step> {
        match &e.kind {
            K::Tuple(items) => self.list(items, then),
            K::Spread(inner) => {
                self.then(move |lx| then(lx, vec![lx.given].into()));
                self.spread(inner)
            }
            // A bare call keeps all its results: `return f()`, `let (a, b) = f()`.
            K::Call { .. } | K::MethodCall { .. } => {
                self.expr(e, move |lx, id| then(lx, vec![id].into()))
            }
            _ => self.single(e, move |lx, id| then(lx, vec![id].into())),
        }
    }

    /// Items of a call's arguments, an array or a tuple: one value each, except a spread in
    /// the last place.
    pub(super) fn list(
        &mut self,
        items: &'a [ast::Expr],
        then: impl FnOnce(&mut Self, hir::ExprList) -> LResult<Step> + 'a,
    ) -> LResult<Step> {
        let parts = item_parts(items).collect();
        self.parts(parts, move |lx, ids| then(lx, ids.into()))
    }

    /// A list item: a spread keeps all values (only in the last place).
    fn item_value(&mut self, e: &'a ast::Expr, last: bool) -> LResult<Step> {
        match &e.kind {
            K::Spread(inner) => {
                if !last {
                    self.report(
                        e.span,
                        code::SPREAD_NOT_LAST,
                        "a spread `...` must be the last item of its list",
                    )?;
                }
                self.spread(inner)
            }
            _ => self.single(e, Self::give_id),
        }
    }

    /// `...e`: all of a call's results, or the rest parameter's values.
    fn spread(&mut self, inner: &'a ast::Expr) -> LResult<Step> {
        if let K::Name(sym) = inner.kind {
            let name = ast::Name {
                sym,
                span: inner.span,
            };
            let (r, id) = self.lookup(name)?;
            if let Resolved::Local { depth, local, .. } = r {
                let top = self.funcs.len() - 1;
                if self.funcs[depth].rest == Some(local) {
                    self.observer.reference(name.span, id);
                    if depth != top {
                        self.report(
                            inner.span,
                            code::INVALID_SPREAD,
                            "only the enclosing function's own rest parameter can be spread",
                        )?;
                    }
                    return self.give(hir::ExprKind::Vararg, inner.span);
                }
            }
        }
        self.expr(inner, move |lx, id| {
            if !lx.f().expr(id).kind.is_multi() {
                lx.report(
                    inner.span,
                    code::INVALID_SPREAD,
                    "only a call or the rest parameter can be spread with `...`",
                )?;
            }
            lx.give_id(id)
        })
    }

    /// Lowers an expression to one HIR expression (a call may still give several values;
    /// see [`Lowerer::single`]), adding any statements it needs to the open list.
    pub(super) fn expr(
        &mut self,
        e: &'a ast::Expr,
        then: impl FnOnce(&mut Self, ExprId) -> LResult<Step> + 'a,
    ) -> LResult<Step> {
        if is_leaf(e) {
            let id = self.leaf(e)?;
            return then(self, id);
        }
        self.then(move |lx| then(lx, lx.given));
        self.start(Task::Expr(e))
    }

    /// Lowers an expression that has no expressions or statements inside (see [`is_leaf`]).
    pub(super) fn leaf(&mut self, e: &'a ast::Expr) -> LResult<ExprId> {
        let span = e.span;
        let kind = match e.kind {
            K::Nil => hir::ExprKind::Nil,
            K::True => hir::ExprKind::Bool(true),
            K::False => hir::ExprKind::Bool(false),
            K::Int(v) => hir::ExprKind::Int(v),
            K::Float(v) => hir::ExprKind::Float(v),
            K::Str(s) => hir::ExprKind::Str(s),
            K::Error => {
                self.unparsed(span)?;
                hir::ExprKind::Nil
            }
            K::Name(sym) => return self.name_expr(ast::Name { sym, span }),
            K::SelfValue => return self.self_value(span),
            K::SelfType => return self.self_type(span),
            _ => unreachable!("not a leaf"),
        };
        Ok(self.add_expr(kind, span))
    }

    /// Lowers an expression that isn't a leaf, and gives it (see [`Lowerer::give`]).
    pub(super) fn compound(&mut self, e: &'a ast::Expr) -> LResult<Step> {
        let span = e.span;
        match &e.kind {
            K::Template(pieces) => self.template(pieces, span),
            K::Path { .. } => self.path_expr(e, |lx, id, _| lx.give_id(id)),
            K::Closure(c) => self.closure(c, span),
            K::Array(items) => self.array(items, span),
            K::Map(entries) => self.map(entries, span),
            K::StructLit { path, fields } => self.struct_lit(path, fields, span),
            K::Field { obj, name } => self.single(obj, move |lx, obj| {
                let id = lx.field(obj, name.sym, span);
                lx.give_id(id)
            }),
            K::Index { obj, key } => self.index_expr(obj, key, span),
            K::Call {
                callee,
                args,
                args_at,
            } => self.call_expr(callee, None, args, span, *args_at),
            K::MethodCall {
                obj,
                name,
                args,
                args_at,
            } => self.call_expr(obj, Some(name), args, span, *args_at),
            K::Binary {
                op: ast::BinOp::Concat,
                ..
            } => self.concat(e),
            K::Binary {
                op: op @ (ast::BinOp::And | ast::BinOp::Or),
                op_at,
                lhs,
                rhs,
            } => self.logical(*op == ast::BinOp::And, lhs, rhs, span, *op_at),
            K::Binary {
                op,
                op_at,
                lhs,
                rhs,
            } => self.binary(*op, lhs, rhs, span, *op_at),
            K::Unary { op, expr } => self.unary(*op, expr, span),
            K::As { expr, ty, optional } => self.single(expr, move |lx, value| {
                let id = lx.cast(value, ty, *optional, span)?;
                lx.give_id(id)
            }),
            K::Try(inner) => self.values(inner, move |lx, values| lx.try_(values, span)),
            K::Paren(inner) => self.single(inner, Self::give_id),
            // After each of these errors the operands are still lowered, for their own.
            K::Tuple(items) => {
                self.report(
                    span,
                    code::TUPLE_AS_VALUE,
                    "tuples are multiple results, not values; use `[a, b]` for a table",
                )?;
                self.list(items, move |lx, _| lx.give(hir::ExprKind::Nil, span))
            }
            K::Spread(inner) => {
                self.report(
                    span,
                    code::INVALID_SPREAD,
                    "`...` spreads values into a call, an array or a list of results",
                )?;
                self.then(move |lx| lx.give(hir::ExprKind::Nil, span));
                self.only_check(inner)
            }
            K::Range { start, end, .. } => {
                self.report(
                    span,
                    code::RANGE_AS_VALUE,
                    "ranges are only allowed in `for` headers and patterns",
                )?;
                self.then(move |lx| lx.give(hir::ExprKind::Nil, span));
                self.then(move |lx| lx.only_check(end));
                self.only_check(start)
            }
            // A block, `if`, `match` or loop used as a value.
            K::If { .. } | K::Match { .. } | K::Block(_) | K::Loop { .. } => {
                let local = self.temp(None, span);
                self.then(move |lx| lx.give(hir::ExprKind::Local(local), span));
                self.start(Task::Tail(e, Dest::Local(local)))
            }
            // Statements whose value, if any is used, is nil.
            K::While { .. }
            | K::For { .. }
            | K::Return(_)
            | K::Break { .. }
            | K::Continue { .. } => {
                self.then(move |lx| lx.give(hir::ExprKind::Nil, span));
                self.start(Task::Tail(e, Dest::Discard))
            }
            K::Nil
            | K::True
            | K::False
            | K::Int(_)
            | K::Float(_)
            | K::Str(_)
            | K::Error
            | K::Name(_)
            | K::SelfValue
            | K::SelfType => unreachable!("a leaf"),
        }
    }

    /// `self`.
    fn self_value(&mut self, span: Span) -> LResult<ExprId> {
        if !self.is_bound(self.syms.self_) {
            self.report(
                span,
                code::SELF_OUTSIDE_METHOD,
                "`self` is only available in methods",
            )?;
            return Ok(self.error_expr(span));
        }
        self.name_expr(ast::Name {
            sym: self.syms.self_,
            span,
        })
    }

    /// A path (`a`, `Self`, `a::b`), with the observer's handle for what it names. Another
    /// expression where a path is expected is lowered as it is, and names nothing.
    pub(super) fn path_expr(
        &mut self,
        e: &'a ast::Expr,
        then: impl FnOnce(&mut Self, ExprId, Sym<'a, M>) -> LResult<Step> + 'a,
    ) -> LResult<Step> {
        let base = path_base(e);
        if let K::Name(_) | K::SelfType = base.kind {
            let (id, sym) = self.plain_path(e)?;
            return then(self, id, sym);
        }
        self.expr(base, move |lx, value| {
            let (id, sym) = lx.path_members(e, value, M::Observer::NOTHING);
            then(lx, id, sym)
        })
    }

    /// [`Self::path_expr`] for a path whose base is a name or `Self`, such as a pattern's.
    pub(super) fn plain_path(&mut self, e: &'a ast::Expr) -> LResult<(ExprId, Sym<'a, M>)> {
        let base = path_base(e);
        let name = match base.kind {
            K::Name(sym) => Some(ast::Name {
                sym,
                span: base.span,
            }),
            K::SelfType => self.self_type_name(base.span)?,
            _ => unreachable!("a path's base"),
        };
        let (value, id) = match name {
            Some(name) => {
                let (r, id) = self.resolve_observed(name)?;
                (self.resolved_expr(r, base.span), id)
            }
            None => (self.error_expr(base.span), M::Observer::NOTHING),
        };
        Ok(self.path_members(e, value, id))
    }

    /// The members of path `e` after its base, which lowered to `value` and which the observer
    /// knows as `id`.
    fn path_members(
        &mut self,
        e: &'a ast::Expr,
        mut value: ExprId,
        mut id: Sym<'a, M>,
    ) -> (ExprId, Sym<'a, M>) {
        let mut names = Vec::new();
        let mut base = e;
        while let K::Path { base: lhs, name } = &base.kind {
            names.push((name, base.span));
            base = lhs;
        }
        let mut self_base = matches!(base.kind, K::SelfType);
        for (name, span) in names.into_iter().rev() {
            let obj = self.first(value);
            id = self.observer.member(id, self_base, *name);
            value = self.field(obj, name.sym, span);
            self_base = false;
        }
        (value, id)
    }

    /// `obj[key]`.
    fn index_expr(&mut self, obj: &'a ast::Expr, key: &'a ast::Expr, span: Span) -> LResult<Step> {
        self.parts(vec![Part::Expr(obj), Part::Expr(key)], move |lx, ids| {
            let obj = lx.first(ids[0]);
            let key = lx.first(ids[1]);
            lx.give(hir::ExprKind::Index { obj, key }, span)
        })
    }

    /// `callee(args)`, or the method call `callee.name(args)` when `method` is given.
    fn call_expr(
        &mut self,
        callee: &'a ast::Expr,
        method: Option<&'a ast::Name>,
        args: &'a [ast::Expr],
        span: Span,
        args_at: u32,
    ) -> LResult<Step> {
        let mut parts = Vec::with_capacity(args.len() + 1);
        parts.push(Part::Expr(callee));
        parts.extend(item_parts(args));
        self.parts(parts, move |lx, mut ids| {
            let callee = lx.first(ids.remove(0));
            let args = ids.into();
            let kind = match method {
                None => hir::ExprKind::Call { callee, args },
                Some(name) => hir::ExprKind::MethodCall {
                    obj: callee,
                    name: name.sym,
                    args,
                },
            };
            let id = lx.add_expr_at(kind, span, args_at);
            lx.give_id(id)
        })
    }

    /// `|params| body`.
    fn closure(&mut self, c: &'a ast::Closure, span: Span) -> LResult<Step> {
        let source = FnSource {
            sig: &c.sig,
            generics: &[],
            body: FnBody::Expr(&c.body),
            item: M::Observer::NOTHING,
            extent: c.span,
        };
        self.function(
            source,
            hir::FunctionName::Anonymous,
            c.span,
            move |lx, func| lx.give(hir::ExprKind::Closure(func), span),
        )
    }

    /// `[a, b, ...]`.
    fn array(&mut self, items: &'a [ast::Expr], span: Span) -> LResult<Step> {
        self.list(items, move |lx, list| {
            let entries = list.items.into_iter().map(hir::TableEntry::Positional);
            let entries = entries.collect();
            lx.give(hir::ExprKind::Table(entries), span)
        })
    }

    /// `lhs op rhs`, for the operators that map to one HIR operator.
    fn binary(
        &mut self,
        op: ast::BinOp,
        lhs: &'a ast::Expr,
        rhs: &'a ast::Expr,
        span: Span,
        op_at: u32,
    ) -> LResult<Step> {
        self.parts(vec![Part::Expr(lhs), Part::Expr(rhs)], move |lx, ids| {
            let lhs = lx.first(ids[0]);
            let rhs = lx.first(ids[1]);
            let op = bin_op(op);
            let id = lx.add_expr_at(hir::ExprKind::Binary { op, lhs, rhs }, span, op_at);
            lx.give_id(id)
        })
    }

    /// `op expr`.
    fn unary(&mut self, op: ast::UnOp, expr: &'a ast::Expr, span: Span) -> LResult<Step> {
        self.single(expr, move |lx, expr| {
            let op = match op {
                ast::UnOp::Neg => hir::UnOp::Neg,
                ast::UnOp::Not => hir::UnOp::Not,
                ast::UnOp::Len => hir::UnOp::Len,
                ast::UnOp::BNot => hir::UnOp::BNot,
            };
            lx.give(hir::ExprKind::Unary { op, expr }, span)
        })
    }

    fn is_bound(&self, sym: hir::StrId) -> bool {
        self.names.of(sym).any(|at| at.entry.is_some())
    }

    /// `Self` inside an `impl` block: the struct or enum being implemented.
    fn self_type(&mut self, span: Span) -> LResult<ExprId> {
        match self.self_type_name(span)? {
            Some(target) => self.name_expr(target),
            None => Ok(self.error_expr(span)),
        }
    }

    /// The name `Self` at `span` stands for: the enclosing `impl` block's target, as if it
    /// were written there. `None` once the error for a `Self` outside one is reported.
    pub(super) fn self_type_name(&mut self, span: Span) -> LResult<Option<ast::Name>> {
        let Some(ctx) = self.impls.last() else {
            self.report(
                span,
                code::SELF_TYPE_OUTSIDE_IMPL,
                "`Self` is only available in `impl` blocks",
            )?;
            return Ok(None);
        };
        let sym = ctx.target.sym;
        Ok(Some(ast::Name { sym, span }))
    }

    /// `a && b` and `a || b`, returning an operand as Lua does. When `b` needs statements,
    /// they run only when `b` is evaluated.
    fn logical(
        &mut self,
        is_and: bool,
        lhs: &'a ast::Expr,
        rhs: &'a ast::Expr,
        span: Span,
        op_at: u32,
    ) -> LResult<Step> {
        self.single(lhs, move |lx, l| {
            lx.open_list();
            lx.single(rhs, move |lx, r| {
                if lx.out.is_empty() {
                    lx.close_list();
                    let kind = if is_and {
                        hir::ExprKind::And { lhs: l, rhs: r }
                    } else {
                        hir::ExprKind::Or { lhs: l, rhs: r }
                    };
                    let id = lx.add_expr_at(kind, span, op_at);
                    return lx.give_id(id);
                }
                let pre = lx.close_list();
                let t = lx.temp(Some(l), span);
                let read = lx.local_expr(t, span);
                let cond = if is_and {
                    read
                } else {
                    let op = hir::UnOp::Not;
                    lx.add_expr(hir::ExprKind::Unary { op, expr: read }, span)
                };
                lx.open_list();
                lx.out = pre;
                lx.push(
                    hir::StmtKind::Assign {
                        targets: vec![hir::Place::Local(t)],
                        values: vec![r].into(),
                    },
                    span,
                );
                let block = lx.close_block(rhs.span);
                lx.push(
                    hir::StmtKind::If {
                        arms: vec![(cond, block)],
                        else_: None,
                    },
                    span,
                );
                lx.give(hir::ExprKind::Local(t), span)
            })
        })
    }

    /// `a ~ b ~ c`, written left-associative, lowered right-nested so the compiler fuses the
    /// chain into one concatenation (as for Lua's `a .. b .. c`). Parentheses are kept.
    fn concat(&mut self, e: &'a ast::Expr) -> LResult<Step> {
        // The operands from the last to the first, and the operator before each but the first.
        let mut operands = Vec::new();
        let mut ops = Vec::new();
        let mut cur = e;
        while let K::Binary {
            op: ast::BinOp::Concat,
            op_at,
            lhs,
            rhs,
        } = &cur.kind
        {
            operands.push(&**rhs);
            ops.push(*op_at);
            cur = lhs;
        }
        operands.push(cur);
        let parts = operands.iter().rev().map(|e| Part::Expr(e)).collect();
        self.parts(parts, move |lx, mut ids| {
            for id in &mut ids {
                *id = lx.first(*id);
            }
            let mut acc = ids.pop().expect("operand");
            for ((lhs, operand), op_at) in ids.into_iter().rev().zip(&operands[1..]).zip(ops) {
                let kind = hir::ExprKind::Binary {
                    op: hir::BinOp::Concat,
                    lhs,
                    rhs: acc,
                };
                acc = lx.add_expr_at(kind, operand.span.to(e.span), op_at);
            }
            lx.give_id(acc)
        })
    }

    /// `e?`, with `e` lowered to `values`: if the first value is nil, the function returns
    /// `nil, <second value>`.
    fn try_(&mut self, values: hir::ExprList, span: Span) -> LResult<Step> {
        self.check_not_scope_action(span, "?")?;
        let value = self.new_local(None, span, LocalKind::Hidden);
        let err = self.new_local(None, span, LocalKind::Hidden);
        self.push(
            hir::StmtKind::Let {
                locals: vec![value, err],
                values,
            },
            span,
        );
        let read = self.local_expr(value, span);
        let nil = self.add_expr(hir::ExprKind::Nil, span);
        let cond = self.add_expr(
            hir::ExprKind::Binary {
                op: hir::BinOp::Eq,
                lhs: read,
                rhs: nil,
            },
            span,
        );
        let nil = self.add_expr(hir::ExprKind::Nil, span);
        let e = self.local_expr(err, span);
        self.open_list();
        self.push(hir::StmtKind::Return(vec![nil, e].into()), span);
        let block = self.close_block(span);
        self.push(
            hir::StmtKind::If {
                arms: vec![(cond, block)],
                else_: None,
            },
            span,
        );
        self.give(hir::ExprKind::Local(value), span)
    }

    /// `#{ ... }`.
    fn map(&mut self, entries: &'a [ast::MapEntry], span: Span) -> LResult<Step> {
        let last_positional = entries
            .iter()
            .rposition(|e| matches!(e, ast::MapEntry::Positional(_)));
        let mut parts = Vec::new();
        for (i, entry) in entries.iter().enumerate() {
            match entry {
                ast::MapEntry::Positional(v) => {
                    // Only the constructor's last entry may expand to several values.
                    let last = Some(i) == last_positional && i + 1 == entries.len();
                    if matches!(v.kind, K::Spread(_)) && !last {
                        self.report(
                            v.span,
                            code::SPREAD_NOT_LAST,
                            "a spread `...` must be the last entry of a table",
                        )?;
                    }
                    parts.push(Part::Item(v, last));
                }
                ast::MapEntry::Named(_, _, v) => parts.push(Part::Expr(v)),
                ast::MapEntry::Keyed(k, v) => {
                    parts.push(Part::Expr(k));
                    parts.push(Part::Expr(v));
                }
            }
        }
        self.parts(parts, move |lx, ids| {
            let mut ids = ids.into_iter();
            let mut table = Vec::with_capacity(entries.len());
            for entry in entries {
                let te = match entry {
                    ast::MapEntry::Positional(_) => {
                        hir::TableEntry::Positional(ids.next().expect("value"))
                    }
                    ast::MapEntry::Named(sym, kspan, _) => {
                        let k = lx.str_expr(*sym, *kspan);
                        let v = ids.next().expect("value");
                        let v = lx.first(v);
                        hir::TableEntry::Keyed(k, v)
                    }
                    ast::MapEntry::Keyed(..) => {
                        let k = ids.next().expect("key");
                        let k = lx.first(k);
                        let v = ids.next().expect("value");
                        let v = lx.first(v);
                        hir::TableEntry::Keyed(k, v)
                    }
                };
                table.push(te);
            }
            lx.give(hir::ExprKind::Table(table), span)
        })
    }
}
