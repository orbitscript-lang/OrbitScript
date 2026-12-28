//! Expressions, value lists, and hoisting with left-to-right spills.

use orbit_hir as hir;
use orbit_hir::{ExprId, LocalKind, Span, StmtId};

use super::items::{FnBody, FnSource};
use super::mode::{Mode, Sym};
use super::observe::Observer;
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
    /// A list of values (`return`, `let (a, b) = ...`, assignment); must be the last part.
    Values(&'a ast::Expr),
    /// One value already lowered: the left operand of a chain link.
    Lowered(ExprId),
}

/// The left operand of `e` when lowering walks it as a chain link (see
/// [`ast::Expr::chain_lhs`]). Concatenation lowers its own chain, a path is lowered with what
/// it names ([`Lowerer::path_expr`]), and `?` on a tuple or a spread takes several values.
fn link_lhs(e: &ast::Expr) -> Option<&ast::Expr> {
    match &e.kind {
        K::Binary {
            op: ast::BinOp::Concat,
            ..
        }
        | K::Path { .. } => None,
        K::Try(inner) if matches!(inner.kind, K::Tuple(_) | K::Spread(_)) => None,
        _ => e.chain_lhs(),
    }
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

impl<'a, M: Mode<'a>> Lowerer<'a, M> {
    /// Lowers operands in order. When an operand hoists statements, the operands before it
    /// that a statement could change are first saved in temporaries, so they are still
    /// evaluated first.
    pub(super) fn parts(
        &mut self,
        parts: &[Part<'a>],
        out: &mut Vec<StmtId>,
    ) -> LResult<(Vec<ExprId>, Option<hir::ExprList>)> {
        let mut ids: Vec<ExprId> = Vec::with_capacity(parts.len());
        let mut values = None;
        for part in parts {
            let mark = out.len();
            match *part {
                Part::Expr(e) => ids.push(self.expr(e, out)?),
                Part::Name(name) => ids.push(self.name_expr(name)?),
                Part::Item(e, last) => ids.push(self.item_value(e, last, out)?),
                Part::Values(e) => values = Some(self.values(e, out)?),
                Part::Lowered(id) => ids.push(id),
            }
            if out.len() > mark {
                let current = if values.is_some() {
                    ids.len()
                } else {
                    ids.len() - 1
                };
                let mut spills = Vec::new();
                for id in &mut ids[..current] {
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
                out.splice(mark..mark, spills);
            }
        }
        Ok((ids, values))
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
    pub(super) fn stable(&mut self, id: ExprId, out: &mut Vec<StmtId>) -> ExprId {
        if self.is_stable(id) {
            return id;
        }
        let span = self.f().expr(id).span;
        let local = self.temp(Some(id), span, out);
        self.local_expr(local, span)
    }

    /// A second node reading the same stable expression.
    pub(super) fn copy_stable(&mut self, id: ExprId) -> ExprId {
        let e = self.f().expr(id).clone();
        self.f().add_expr_at(e.kind, e.span, e.at)
    }

    /// One value: a call or `...` is truncated to its first result.
    pub(super) fn single(&mut self, e: &'a ast::Expr, out: &mut Vec<StmtId>) -> LResult<ExprId> {
        let id = self.expr(e, out)?;
        Ok(self.first(id))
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
        out: &mut Vec<StmtId>,
    ) -> LResult<hir::ExprList> {
        match &e.kind {
            K::Tuple(items) => self.list(items, out),
            K::Spread(inner) => Ok(vec![self.spread(inner, out)?].into()),
            // A bare call keeps all its results: `return f()`, `let (a, b) = f()`.
            K::Call { .. } | K::MethodCall { .. } => Ok(vec![self.expr(e, out)?].into()),
            _ => Ok(vec![self.single(e, out)?].into()),
        }
    }

    /// Items of a call's arguments, an array or a tuple: one value each, except a spread in
    /// the last place.
    pub(super) fn list(
        &mut self,
        items: &'a [ast::Expr],
        out: &mut Vec<StmtId>,
    ) -> LResult<hir::ExprList> {
        let parts: Vec<_> = items
            .iter()
            .enumerate()
            .map(|(i, e)| Part::Item(e, i + 1 == items.len()))
            .collect();
        Ok(self.parts(&parts, out)?.0.into())
    }

    /// A list item: a spread keeps all values (only in the last place).
    fn item_value(
        &mut self,
        e: &'a ast::Expr,
        last: bool,
        out: &mut Vec<StmtId>,
    ) -> LResult<ExprId> {
        match &e.kind {
            K::Spread(inner) => {
                if !last {
                    self.report(
                        e.span,
                        code::SPREAD_NOT_LAST,
                        "a spread `...` must be the last item of its list",
                    )?;
                }
                self.spread(inner, out)
            }
            _ => self.single(e, out),
        }
    }

    /// `...e`: all of a call's results, or the rest parameter's values.
    fn spread(&mut self, inner: &'a ast::Expr, out: &mut Vec<StmtId>) -> LResult<ExprId> {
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
                    return Ok(self.add_expr(hir::ExprKind::Vararg, inner.span));
                }
            }
        }
        let id = self.expr(inner, out)?;
        if !self.f().expr(id).kind.is_multi() {
            self.report(
                inner.span,
                code::INVALID_SPREAD,
                "only a call or the rest parameter can be spread with `...`",
            )?;
        }
        Ok(id)
    }

    /// Lowers an expression to one HIR expression (a call may still give several values;
    /// see [`Lowerer::single`]), emitting any statements it needs into `out`.
    ///
    /// Chains of operators and suffixes (`a + b + c`, `a.b(c)[d]`) are left-deep trees as deep
    /// as they are long, so they are lowered in a loop, innermost link first, and only
    /// bracketing (which the parser limits) makes this recurse.
    pub(super) fn expr(&mut self, e: &'a ast::Expr, out: &mut Vec<StmtId>) -> LResult<ExprId> {
        // Most chains are one link long: no list needed.
        match link_lhs(e) {
            None => return self.unchained(e, out),
            Some(lhs) if link_lhs(lhs).is_none() => {
                let lhs = self.unchained(lhs, out)?;
                return self.link(e, lhs, out);
            }
            Some(_) => {}
        }
        let mut links = Vec::new();
        let mut base = e;
        while let Some(lhs) = link_lhs(base) {
            links.push(base);
            base = lhs;
        }
        let mut id = self.unchained(base, out)?;
        for link in links.into_iter().rev() {
            id = self.link(link, id, out)?;
        }
        Ok(id)
    }

    /// The chain link `e` (see [`link_lhs`]), whose left operand lowered to `lhs`.
    fn link(&mut self, e: &'a ast::Expr, lhs: ExprId, out: &mut Vec<StmtId>) -> LResult<ExprId> {
        let span = e.span;
        match &e.kind {
            K::Field { name, .. } => {
                let obj = self.first(lhs);
                Ok(self.field(obj, name.sym, span))
            }
            K::Index { key, .. } => self.index_expr(lhs, key, span, out),
            K::Call { args, args_at, .. } => self.call_expr(lhs, None, args, span, *args_at, out),
            K::MethodCall {
                name,
                args,
                args_at,
                ..
            } => self.call_expr(lhs, Some(name), args, span, *args_at, out),
            K::Binary {
                op: op @ (ast::BinOp::And | ast::BinOp::Or),
                op_at,
                rhs,
                ..
            } => {
                let is_and = *op == ast::BinOp::And;
                self.logical(is_and, lhs, rhs, span, *op_at, out)
            }
            K::Binary { op, op_at, rhs, .. } => self.binary(*op, lhs, rhs, span, *op_at, out),
            K::As { ty, optional, .. } => {
                let value = self.first(lhs);
                self.cast(value, ty, *optional, span, out)
            }
            K::Try(inner) => {
                let values = match inner.kind {
                    K::Call { .. } | K::MethodCall { .. } => vec![lhs].into(),
                    _ => vec![self.first(lhs)].into(),
                };
                self.try_(values, span, out)
            }
            _ => unreachable!("not a chain link"),
        }
    }

    /// Lowers an expression that isn't a chain link. The larger kinds are lowered out of line
    /// so that this frame, which every level of a nested expression passes through, stays
    /// small (in debug builds especially).
    fn unchained(&mut self, e: &'a ast::Expr, out: &mut Vec<StmtId>) -> LResult<ExprId> {
        let span = e.span;
        self.check_stack(span)?;
        let kind = match &e.kind {
            K::Nil => hir::ExprKind::Nil,
            K::True => hir::ExprKind::Bool(true),
            K::False => hir::ExprKind::Bool(false),
            K::Int(v) => hir::ExprKind::Int(*v),
            K::Float(v) => hir::ExprKind::Float(*v),
            K::Str(s) => hir::ExprKind::Str(*s),
            K::Error => {
                self.unparsed(span)?;
                hir::ExprKind::Nil
            }
            K::Template(pieces) => return self.template(pieces, span, out),
            K::Name(sym) => return self.name_expr(ast::Name { sym: *sym, span }),
            K::SelfValue => return self.self_value(span),
            K::SelfType => return self.self_type(span),
            K::Path { .. } => return Ok(self.path_expr(e, out)?.0),
            K::Closure(c) => return self.closure(c, span),
            K::Array(items) => return self.array(items, span, out),
            K::Map(entries) => return self.map(entries, span, out),
            K::StructLit { path, fields } => return self.struct_lit(path, fields, span, out),
            K::Binary {
                op: ast::BinOp::Concat,
                ..
            } => return self.concat(e, out),
            K::Unary { op, expr } => return self.unary(*op, expr, span, out),
            K::Paren(inner) => return self.single(inner, out),
            // After each of these errors the operands are still lowered, for their own.
            K::Tuple(items) => {
                self.report(
                    span,
                    code::TUPLE_AS_VALUE,
                    "tuples are multiple results, not values; use `[a, b]` for a table",
                )?;
                self.list(items, out)?;
                hir::ExprKind::Nil
            }
            K::Spread(inner) => {
                self.report(
                    span,
                    code::INVALID_SPREAD,
                    "`...` spreads values into a call, an array or a list of results",
                )?;
                self.only_check(inner)?;
                hir::ExprKind::Nil
            }
            K::Range { start, end, .. } => {
                self.report(
                    span,
                    code::RANGE_AS_VALUE,
                    "ranges are only allowed in `for` headers and patterns",
                )?;
                self.only_check(start)?;
                self.only_check(end)?;
                hir::ExprKind::Nil
            }
            K::Try(inner) => {
                // `(a, b)?` or `...f()?`: the chain links are lowered by `link`.
                let values = self.values(inner, out)?;
                return self.try_(values, span, out);
            }
            K::Field { .. }
            | K::Index { .. }
            | K::Call { .. }
            | K::MethodCall { .. }
            | K::Binary { .. }
            | K::As { .. } => unreachable!("a chain link"),
            K::If { .. }
            | K::Match { .. }
            | K::Block(_)
            | K::Loop { .. }
            | K::While { .. }
            | K::For { .. }
            | K::Return(_)
            | K::Break { .. }
            | K::Continue { .. } => return self.control_value(e, out),
        };
        Ok(self.add_expr(kind, span))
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
        out: &mut Vec<StmtId>,
    ) -> LResult<(ExprId, Sym<'a, M>)> {
        if let K::Path { .. } = e.kind {
            // A long path is a deep tree, so it's lowered in a loop from its base.
            let mut names = Vec::new();
            let mut base = e;
            while let K::Path { base: lhs, name } = &base.kind {
                names.push((name, base.span));
                base = lhs;
            }
            let mut self_base = matches!(base.kind, K::SelfType);
            let (mut value, mut id) = self.path_expr(base, out)?;
            for (name, span) in names.into_iter().rev() {
                let obj = self.first(value);
                id = self.observer.member(id, self_base, *name);
                value = self.field(obj, name.sym, span);
                self_base = false;
            }
            return Ok((value, id));
        }
        match &e.kind {
            K::Name(sym) => {
                let (r, id) = self.resolve_observed(ast::Name {
                    sym: *sym,
                    span: e.span,
                })?;
                Ok((self.resolved_expr(r, e.span), id))
            }
            K::SelfType => {
                let Some(target) = self.self_type_name(e.span)? else {
                    return Ok((self.error_expr(e.span), M::Observer::NOTHING));
                };
                let (r, id) = self.resolve_observed(target)?;
                Ok((self.resolved_expr(r, e.span), id))
            }
            _ => Ok((self.expr(e, out)?, M::Observer::NOTHING)),
        }
    }

    /// `obj[key]`, with `obj` lowered.
    fn index_expr(
        &mut self,
        obj: ExprId,
        key: &'a ast::Expr,
        span: Span,
        out: &mut Vec<StmtId>,
    ) -> LResult<ExprId> {
        let (ids, _) = self.parts(&[Part::Lowered(obj), Part::Expr(key)], out)?;
        let obj = self.first(ids[0]);
        let key = self.first(ids[1]);
        Ok(self.add_expr(hir::ExprKind::Index { obj, key }, span))
    }

    /// `callee(args)`, or the method call `callee.name(args)` when `method` is given, with
    /// `callee` lowered.
    fn call_expr(
        &mut self,
        callee: ExprId,
        method: Option<&'a ast::Name>,
        args: &'a [ast::Expr],
        span: Span,
        args_at: u32,
        out: &mut Vec<StmtId>,
    ) -> LResult<ExprId> {
        let mut parts = vec![Part::Lowered(callee)];
        parts.extend(
            args.iter()
                .enumerate()
                .map(|(i, a)| Part::Item(a, i + 1 == args.len())),
        );
        let (mut ids, _) = self.parts(&parts, out)?;
        let callee = self.first(ids.remove(0));
        let kind = match method {
            None => hir::ExprKind::Call {
                callee,
                args: ids.into(),
            },
            Some(name) => hir::ExprKind::MethodCall {
                obj: callee,
                name: name.sym,
                args: ids.into(),
            },
        };
        Ok(self.add_expr_at(kind, span, args_at))
    }

    /// `|params| body`.
    fn closure(&mut self, c: &'a ast::Closure, span: Span) -> LResult<ExprId> {
        let source = FnSource {
            sig: &c.sig,
            generics: &[],
            body: FnBody::Expr(&c.body),
            item: M::Observer::NOTHING,
            extent: c.span,
        };
        let func = self.function(source, hir::FunctionName::Anonymous, c.span)?;
        Ok(self.add_expr(hir::ExprKind::Closure(func), span))
    }

    /// `[a, b, ...]`.
    fn array(
        &mut self,
        items: &'a [ast::Expr],
        span: Span,
        out: &mut Vec<StmtId>,
    ) -> LResult<ExprId> {
        let entries = self
            .list(items, out)?
            .items
            .into_iter()
            .map(hir::TableEntry::Positional)
            .collect();
        Ok(self.add_expr(hir::ExprKind::Table(entries), span))
    }

    /// `lhs op rhs`, for the operators that map to one HIR operator, with `lhs` lowered.
    fn binary(
        &mut self,
        op: ast::BinOp,
        lhs: ExprId,
        rhs: &'a ast::Expr,
        span: Span,
        op_at: u32,
        out: &mut Vec<StmtId>,
    ) -> LResult<ExprId> {
        let (ids, _) = self.parts(&[Part::Lowered(lhs), Part::Expr(rhs)], out)?;
        let lhs = self.first(ids[0]);
        let rhs = self.first(ids[1]);
        Ok(self.add_expr_at(
            hir::ExprKind::Binary {
                op: bin_op(op),
                lhs,
                rhs,
            },
            span,
            op_at,
        ))
    }

    /// `op expr`.
    fn unary(
        &mut self,
        op: ast::UnOp,
        expr: &'a ast::Expr,
        span: Span,
        out: &mut Vec<StmtId>,
    ) -> LResult<ExprId> {
        let inner = self.single(expr, out)?;
        let op = match op {
            ast::UnOp::Neg => hir::UnOp::Neg,
            ast::UnOp::Not => hir::UnOp::Not,
            ast::UnOp::Len => hir::UnOp::Len,
            ast::UnOp::BNot => hir::UnOp::BNot,
        };
        Ok(self.add_expr(hir::ExprKind::Unary { op, expr: inner }, span))
    }

    /// A block, `if`, `match` or loop used as a value; or `while`, `for`, `return`, `break`
    /// or `continue`, statements whose value, if any is used, is nil.
    fn control_value(&mut self, e: &'a ast::Expr, out: &mut Vec<StmtId>) -> LResult<ExprId> {
        let span = e.span;
        if let K::If { .. } | K::Match { .. } | K::Block(_) | K::Loop { .. } = e.kind {
            let local = self.temp(None, span, out);
            self.tail(e, &Dest::Locals(vec![local]), out)?;
            return Ok(self.local_expr(local, span));
        }
        self.tail(e, &Dest::Discard, out)?;
        Ok(self.add_expr(hir::ExprKind::Nil, span))
    }

    fn is_bound(&self, sym: hir::StrId) -> bool {
        self.funcs.iter().any(|f| {
            f.scopes
                .iter()
                .any(|s| s.entries.iter().any(|e| e.0 == sym))
        })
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
    /// they run only when `b` is evaluated. `a` is lowered.
    fn logical(
        &mut self,
        is_and: bool,
        lhs: ExprId,
        rhs: &'a ast::Expr,
        span: Span,
        op_at: u32,
        out: &mut Vec<StmtId>,
    ) -> LResult<ExprId> {
        let l = self.first(lhs);
        let mut pre = Vec::new();
        let r = self.single(rhs, &mut pre)?;
        if pre.is_empty() {
            let kind = if is_and {
                hir::ExprKind::And { lhs: l, rhs: r }
            } else {
                hir::ExprKind::Or { lhs: l, rhs: r }
            };
            return Ok(self.add_expr_at(kind, span, op_at));
        }
        let t = self.temp(Some(l), span, out);
        let read = self.local_expr(t, span);
        let cond = if is_and {
            read
        } else {
            self.add_expr(
                hir::ExprKind::Unary {
                    op: hir::UnOp::Not,
                    expr: read,
                },
                span,
            )
        };
        self.push(
            &mut pre,
            hir::StmtKind::Assign {
                targets: vec![hir::Place::Local(t)],
                values: vec![r].into(),
            },
            span,
        );
        let block = self.new_block(pre, rhs.span);
        self.push(
            out,
            hir::StmtKind::If {
                arms: vec![(cond, block)],
                else_: None,
            },
            span,
        );
        Ok(self.local_expr(t, span))
    }

    /// `a ~ b ~ c`, written left-associative, lowered right-nested so the compiler fuses the
    /// chain into one concatenation (as for Lua's `a .. b .. c`). Parentheses are kept.
    fn concat(&mut self, e: &'a ast::Expr, out: &mut Vec<StmtId>) -> LResult<ExprId> {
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
        operands.reverse();
        ops.reverse();
        let parts: Vec<_> = operands.iter().map(|e| Part::Expr(e)).collect();
        let (ids, _) = self.parts(&parts, out)?;
        let ids: Vec<_> = ids.into_iter().map(|id| self.first(id)).collect();
        let mut acc = *ids.last().expect("operand");
        for i in (0..ids.len() - 1).rev() {
            let span = operands[i].span.to(e.span);
            acc = self.add_expr_at(
                hir::ExprKind::Binary {
                    op: hir::BinOp::Concat,
                    lhs: ids[i],
                    rhs: acc,
                },
                span,
                ops[i],
            );
        }
        Ok(acc)
    }

    /// `e?`, with `e` lowered to `values`: if the first value is nil, the function returns
    /// `nil, <second value>`.
    fn try_(
        &mut self,
        values: hir::ExprList,
        span: Span,
        out: &mut Vec<StmtId>,
    ) -> LResult<ExprId> {
        self.check_not_scope_action(span, "?")?;
        let value = self.new_local(None, span, LocalKind::Hidden);
        let err = self.new_local(None, span, LocalKind::Hidden);
        self.push(
            out,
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
        let mut ret = Vec::new();
        self.push(&mut ret, hir::StmtKind::Return(vec![nil, e].into()), span);
        let block = self.new_block(ret, span);
        self.push(
            out,
            hir::StmtKind::If {
                arms: vec![(cond, block)],
                else_: None,
            },
            span,
        );
        Ok(self.local_expr(value, span))
    }

    /// `#{ ... }`.
    fn map(
        &mut self,
        entries: &'a [ast::MapEntry],
        span: Span,
        out: &mut Vec<StmtId>,
    ) -> LResult<ExprId> {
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
        let (ids, _) = self.parts(&parts, out)?;
        let mut ids = ids.into_iter();
        let mut table = Vec::with_capacity(entries.len());
        for entry in entries {
            let te = match entry {
                ast::MapEntry::Positional(_) => {
                    hir::TableEntry::Positional(ids.next().expect("value"))
                }
                ast::MapEntry::Named(sym, kspan, _) => {
                    let k = self.str_expr(*sym, *kspan);
                    let v = ids.next().expect("value");
                    let v = self.first(v);
                    hir::TableEntry::Keyed(k, v)
                }
                ast::MapEntry::Keyed(..) => {
                    let k = ids.next().expect("key");
                    let k = self.first(k);
                    let v = ids.next().expect("value");
                    let v = self.first(v);
                    hir::TableEntry::Keyed(k, v)
                }
            };
            table.push(te);
        }
        Ok(self.add_expr(hir::ExprKind::Table(table), span))
    }
}
