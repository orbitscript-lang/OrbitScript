//! Expressions: values into registers, multiple results, calls and conditions.

use orbit_bytecode::{Const, Constant, MULTI, Op, Origin, cast};
use orbit_hir::{
    BinOp, CaptureId, Cast, CastKind, ExprId, ExprKind, ExprList, LocalId, StrId, TableEntry, UnOp,
};

use crate::consts::{self, ConstVal};
use crate::func::{FuncState, Label, Result, Slot};
use crate::walk::{Step, Task};

/// How many values an expression list must produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Want {
    Exact(usize),
    /// Every value; the count is only known at run time if the list ends in a call or `...`.
    All,
}

/// Positional table entries are stored in batches of this many.
const SETLIST_BATCH: usize = 50;

/// The register a value is in, and where the value came from, for messages.
pub(crate) type Value = (u8, Option<Origin>);

/// A table constructor being compiled.
#[derive(Clone, Copy)]
struct Table {
    dst: u8,
    /// The first register of the positional values waiting to be stored.
    base: usize,
    /// How many wait, and the first one's index in the table.
    pending: usize,
    next_index: u32,
}

/// A chain of `..` being compiled.
struct Concat {
    dst: u8,
    first: u8,
    parts: Vec<ExprId>,
    /// Where each operator is.
    ops: Vec<u32>,
    origins: Vec<Option<Origin>>,
}

impl<'a> FuncState<'a> {
    /// The compile-time value of `e`, if it has one.
    pub(crate) fn const_of(&self, e: ExprId) -> Option<ConstVal> {
        match &self.f.expr(e).kind {
            ExprKind::Local(l) => match self.slots[l.index()] {
                Slot::Const(v) => Some(v),
                _ => None,
            },
            ExprKind::Capture(c) => self.capture_const(*c),
            ExprKind::Binary { .. } | ExprKind::Unary { .. } => self.folded[e.index()],
            kind => consts::literal(kind),
        }
    }

    /// Whether evaluating `e` evaluates no other expression, so that it needs no task.
    fn is_simple(&self, e: ExprId) -> bool {
        match self.f.expr(e).kind {
            ExprKind::Binary { .. } | ExprKind::Unary { .. } => self.folded[e.index()].is_some(),
            ExprKind::VarargIndex(_)
            | ExprKind::Index { .. }
            | ExprKind::Call { .. }
            | ExprKind::MethodCall { .. }
            | ExprKind::Table(_)
            | ExprKind::And { .. }
            | ExprKind::Or { .. }
            | ExprKind::First(_)
            | ExprKind::Cast { .. } => false,
            _ => true,
        }
    }

    fn is_multi(&self, e: ExprId) -> bool {
        self.f.expr(e).kind.is_multi()
    }

    /// Evaluates `e` into some register: an uncaptured local's own register, or a new
    /// temporary on top of the stack.
    pub(crate) fn expr_any(
        &mut self,
        e: ExprId,
        then: impl FnOnce(&mut Self, Value) -> Result<Step> + 'a,
    ) -> Result<Step> {
        if let ExprKind::Local(l) = self.f.expr(e).kind {
            if let Slot::Reg(r) = self.slots[l.index()] {
                let origin = self.local_origin(l);
                return then(self, (r, origin));
            }
        }
        self.expr_temp(e, then)
    }

    /// Like [`Self::expr_any`], but a value that needs a temporary is computed straight into
    /// `dst` when `dst` is the top temporary (the instruction that consumes it writes `dst`
    /// last, so nothing else can observe the early write).
    fn operand(
        &mut self,
        e: ExprId,
        dst: u8,
        then: impl FnOnce(&mut Self, Value) -> Result<Step> + 'a,
    ) -> Result<Step> {
        let is_reg_local = matches!(self.f.expr(e).kind, ExprKind::Local(l) if matches!(self.slots[l.index()], Slot::Reg(_)));
        if !is_reg_local && dst as usize + 1 == self.free && dst as usize >= self.active {
            return self.expr_to(e, dst, move |c, origin| then(c, (dst, origin)));
        }
        self.expr_any(e, then)
    }

    /// [`Self::operand`] for an instruction that may have no destination.
    fn scratch_operand(
        &mut self,
        e: ExprId,
        dst: Option<u8>,
        then: impl FnOnce(&mut Self, Value) -> Result<Step> + 'a,
    ) -> Result<Step> {
        match dst {
            Some(dst) => self.operand(e, dst, then),
            None => self.expr_any(e, then),
        }
    }

    /// Evaluates `e` into a new temporary register, even if it's a local.
    pub(crate) fn expr_temp(
        &mut self,
        e: ExprId,
        then: impl FnOnce(&mut Self, Value) -> Result<Step> + 'a,
    ) -> Result<Step> {
        let r = self.alloc()?;
        self.expr_to(e, r, move |c, origin| then(c, (r, origin)))
    }

    /// Whether writing `dst` before the whole expression is evaluated could change what it
    /// reads (only matters when `dst` is a live local).
    fn writes_dst_early(&self, mut e: ExprId) -> bool {
        while let ExprKind::First(inner) = self.f.expr(e).kind {
            e = inner;
        }
        matches!(
            self.f.expr(e).kind,
            ExprKind::Table(_) | ExprKind::And { .. } | ExprKind::Or { .. }
        )
    }

    fn load_const(&mut self, v: ConstVal, dst: u8) -> Result<Option<Origin>> {
        match v {
            ConstVal::Nil => {
                self.emit(Op::LoadNil { dst, count: 1 });
            }
            ConstVal::Bool(value) => {
                self.emit(Op::LoadBool { dst, value });
            }
            ConstVal::Int(i) => match i32::try_from(i) {
                Ok(value) => {
                    self.emit(Op::LoadInt { dst, value });
                }
                Err(_) => self.load_constant(dst, Constant::Int(i))?,
            },
            ConstVal::Float(x) => self.load_constant(dst, Constant::Float(x))?,
            ConstVal::Str(s) => {
                self.load_str(dst, s)?;
                return Ok(Some(Origin::Constant(self.name_bytes(s))));
            }
        }
        Ok(None)
    }

    /// Evaluates `e` (truncated to one value) into register `dst`, which the caller has
    /// allocated or which is a live local. `then` gets where the value came from, for messages.
    pub(crate) fn expr_to(
        &mut self,
        e: ExprId,
        dst: u8,
        then: impl FnOnce(&mut Self, Option<Origin>) -> Result<Step> + 'a,
    ) -> Result<Step> {
        if self.is_simple(e) {
            let origin = self.simple_to(e, dst)?;
            return then(self, origin);
        }
        self.then(move |c| {
            let origin = c.last_origin.take();
            then(c, origin)
        });
        self.start(Task::Expr(e, dst))
    }

    /// [`Self::expr_to`] for an expression that [`Self::is_simple`].
    fn simple_to(&mut self, e: ExprId, dst: u8) -> Result<Option<Origin>> {
        self.at(self.f.expr(e).span);
        if let Some(v) = self.const_of(e) {
            // A `<const>` local that folds to a string keeps its name as a constant; other
            // folded values have no name to report.
            return self.load_const(v, dst);
        }
        match self.f.expr(e).kind {
            ExprKind::Vararg => self.vararg(dst, 1).map(|()| None),
            ExprKind::Local(l) => self.local_to(dst, l),
            ExprKind::Capture(c) => self.capture_to(dst, c),
            ExprKind::Env => {
                self.emit(Op::CapGet { dst, cap: 0 });
                Ok(Some(Origin::Upvalue(b"_ENV".as_slice().into())))
            }
            ExprKind::Global(name) => self.global_to(dst, name),
            ExprKind::Closure(func) => self.emit_closure(dst, func).map(|()| None),
            ExprKind::Outer { .. } => Err(self.error("internal error: HIR not analysed")),
            _ => unreachable!("not a simple expression"),
        }
    }

    /// [`Self::expr_to`] for an expression with parts, leaving the value's origin in
    /// `last_origin`.
    pub(crate) fn compound_to(&mut self, e: ExprId, dst: u8) -> Result<Step> {
        let expr = self.f.expr(e);
        let at = expr.at;
        self.at(expr.span);
        self.tasks.push(Task::Free(self.free));
        if (dst as usize) < self.active && self.writes_dst_early(e) {
            let src = self.alloc()?;
            self.tasks.push(Task::Move { dst, src });
            return self.start(Task::Expr(e, src));
        }
        match expr.kind {
            ExprKind::VarargIndex(key) => self.vararg_index_to(dst, key),
            ExprKind::Index { obj, key } => self.index(dst, obj, key, at),
            ExprKind::Call { .. } | ExprKind::MethodCall { .. } => self.call_to(e, dst),
            ExprKind::Table(ref entries) => self.table(dst, entries),
            ExprKind::Binary { op, lhs, rhs } => self.binary(dst, op, lhs, rhs, at),
            ExprKind::Unary { op, expr } => self.unary_to(dst, op, expr, at),
            ExprKind::And { lhs, rhs } => self.and_or_to(dst, true, lhs, rhs),
            ExprKind::Or { lhs, rhs } => self.and_or_to(dst, false, lhs, rhs),
            ExprKind::First(inner) => self.last_to(inner, dst),
            ExprKind::Cast { expr, ty, cast } => self.cast_to(dst, expr, ty, cast, at),
            _ => unreachable!("a simple expression"),
        }
    }

    /// Evaluates `e` into `dst` as the last part of another expression, which has the same value.
    fn last_to(&mut self, e: ExprId, dst: u8) -> Result<Step> {
        if self.is_simple(e) {
            let origin = self.simple_to(e, dst)?;
            return self.finish(origin);
        }
        self.start(Task::Expr(e, dst))
    }

    /// `R[dst] = ...[key]`, a field of the vararg table.
    fn vararg_index_to(&mut self, dst: u8, key: ExprId) -> Result<Step> {
        let name: Box<[u8]> = match self.const_of(key) {
            Some(ConstVal::Str(s)) => self.name_bytes(s),
            // Lua names no integer key of a vararg table.
            _ => b"?".as_slice().into(),
        };
        match self.const_of(key) {
            Some(ConstVal::Str(_)) if &*name == b"n" => {
                self.emit(Op::VarargLen { dst });
            }
            Some(ConstVal::Int(i @ 1..=255)) => {
                let index = i as u8;
                self.emit(Op::VarargGetInt { dst, index });
            }
            _ => {
                return self.operand(key, dst, move |c, (key, _)| {
                    c.emit(Op::VarargGet { dst, key });
                    c.finish(Some(Origin::Field(name)))
                });
            }
        }
        self.finish(Some(Origin::Field(name)))
    }

    /// `R[dst] = l`.
    fn local_to(&mut self, dst: u8, l: LocalId) -> Result<Option<Origin>> {
        match self.slots[l.index()] {
            Slot::Reg(r) => {
                if r != dst {
                    self.emit(Op::Move { dst, src: r });
                }
            }
            Slot::Cell(cell) => {
                self.emit(Op::CellGet { dst, cell });
            }
            Slot::Const(_) => unreachable!("consts fold"),
            Slot::Unset => {
                return Err(self.error("internal error: local used out of scope"));
            }
        }
        Ok(self.local_origin(l))
    }

    /// `R[dst] = c`.
    fn capture_to(&mut self, dst: u8, c: CaptureId) -> Result<Option<Origin>> {
        if self.self_capture == Some(c) {
            self.emit(Op::CapSelf { dst });
        } else {
            self.emit(Op::CapGet {
                dst,
                cap: c.0 as u8,
            });
        }
        Ok(Some(Origin::Upvalue(
            self.name_bytes(self.f.capture(c).name),
        )))
    }

    /// `R[dst] = name`, a global.
    fn global_to(&mut self, dst: u8, name: StrId) -> Result<Option<Origin>> {
        if let Some(k) = self.str_key(name)? {
            let ic = self.cache();
            self.emit(Op::GetGlobal { dst, name: k, ic });
        } else {
            // `_ENV` is capture 0 wherever a global is read.
            self.emit(Op::CapGet { dst, cap: 0 });
            self.with_temps(|c| {
                let key = c.alloc()?;
                c.load_str(key, name)?;
                let pc = c.emit(Op::GetIndex { dst, obj: dst, key });
                c.origin(pc, 0, Some(Origin::Upvalue(b"_ENV".as_slice().into())));
                Ok(())
            })?;
        }
        Ok(Some(Origin::Global(self.name_bytes(name))))
    }

    /// `R[dst] =` the first result of the call `e`.
    fn call_to(&mut self, e: ExprId, dst: u8) -> Result<Step> {
        // Reuse `dst` as the call's base when it is the top temporary.
        if dst as usize + 1 == self.free && dst as usize >= self.active {
            self.free = dst as usize;
        }
        let func = self.alloc()?;
        self.then(move |c| {
            if func != dst {
                c.emit(Op::Move { dst, src: func });
            }
            c.finish(None)
        });
        self.call(e, func, 1, false)
    }

    /// `R[dst] = op inner`.
    fn unary_to(&mut self, dst: u8, op: UnOp, inner: ExprId, at: u32) -> Result<Step> {
        self.operand(inner, dst, move |c, (src, origin)| {
            c.at_offset(at);
            let pc = match op {
                UnOp::Neg => c.emit(Op::Neg { dst, src }),
                UnOp::Not => c.emit(Op::Not { dst, src }),
                UnOp::Len => c.emit(Op::Len { dst, src }),
                UnOp::BNot => c.emit(Op::BNot { dst, src }),
            };
            if op != UnOp::Not {
                c.origin(pc, 0, origin);
            }
            c.finish(None)
        })
    }

    /// `R[dst] = lhs and rhs` (`is_and`) or `R[dst] = lhs or rhs`.
    fn and_or_to(&mut self, dst: u8, is_and: bool, lhs: ExprId, rhs: ExprId) -> Result<Step> {
        self.expr_to(lhs, dst, move |c, _| {
            let end = c.label();
            let off = 0;
            let jump = if is_and {
                Op::JumpIfFalse { src: dst, off }
            } else {
                Op::JumpIfTrue { src: dst, off }
            };
            c.jump(jump, end);
            c.expr_to(rhs, dst, move |c, _| {
                c.place(end);
                c.finish(None)
            })
        })
    }

    /// `R[dst] = inner as ty`.
    fn cast_to(
        &mut self,
        dst: u8,
        inner: ExprId,
        ty: Option<ExprId>,
        cast: Cast,
        at: u32,
    ) -> Result<Step> {
        let mode = cast_mode(cast);
        self.operand(inner, dst, move |c, (src, _)| {
            let end = move |c: &mut Self, (ty, _): Value| {
                c.at_offset(at);
                c.emit(Op::Cast { dst, src, ty, mode });
                c.finish(None)
            };
            match ty {
                Some(ty) => c.expr_any(ty, end),
                None => end(c, (0, None)),
            }
        })
    }

    /// Whether `e` is a variable named `_ENV`, whose fields Lua calls globals in messages.
    pub(crate) fn is_env_variable(&self, e: ExprId) -> bool {
        let name = match self.f.expr(e).kind {
            ExprKind::Env => return true,
            ExprKind::Local(l) => self.f.local(l).name,
            ExprKind::Capture(c) => Some(self.f.capture(c).name),
            _ => None,
        };
        name.is_some_and(|n| &*self.name_bytes(n) == b"_ENV")
    }

    /// `R[dst] = obj[key]`.
    fn index(&mut self, dst: u8, obj: ExprId, key: ExprId, at: u32) -> Result<Step> {
        self.operand(obj, dst, move |c, (o, obj_origin)| {
            let vararg_table =
                matches!(c.f.expr(obj).kind, ExprKind::Local(l) if Some(l) == c.f.vararg_table);
            let key_const = c.const_of(key);
            let short_key = match key_const {
                Some(ConstVal::Str(s)) => c.str_key(s)?,
                _ => None,
            };
            let origin = match key_const {
                Some(ConstVal::Str(s)) if c.is_env_variable(obj) => Origin::Global(c.name_bytes(s)),
                Some(ConstVal::Str(s)) => Origin::Field(c.name_bytes(s)),
                Some(ConstVal::Int(_)) if !vararg_table => {
                    Origin::Field(b"integer index".as_slice().into())
                }
                _ => Origin::Field(b"?".as_slice().into()),
            };
            let op = if let Some(key) = short_key {
                let ic = c.cache();
                Op::GetField {
                    dst,
                    obj: o,
                    key,
                    ic,
                }
            } else if let Some(key) = key_const.and_then(ConstVal::u16_key) {
                Op::GetIndexInt { dst, obj: o, key }
            } else {
                // Any other key, a string one past the `Const` operands' range too.
                return c.expr_any(key, move |c, (key, _)| {
                    c.at_offset(at);
                    let pc = c.emit(Op::GetIndex { dst, obj: o, key });
                    c.origin(pc, 0, obj_origin);
                    c.finish(Some(origin))
                });
            };
            c.at_offset(at);
            let pc = c.emit(op);
            c.origin(pc, 0, obj_origin);
            c.finish(Some(origin))
        })
    }

    /// `e`'s value as a constant operand, when it is a number known at compile time and its
    /// index fits a `Const`.
    fn number_operand(&mut self, e: ExprId) -> Result<Option<Const>> {
        match self.const_of(e) {
            Some(ConstVal::Int(i)) => self.short_constant(Constant::Int(i)),
            Some(ConstVal::Float(x)) => self.short_constant(Constant::Float(x)),
            _ => Ok(None),
        }
    }

    fn binary(&mut self, dst: u8, op: BinOp, lhs: ExprId, rhs: ExprId, at: u32) -> Result<Step> {
        match op {
            BinOp::Concat => return self.concat(dst, lhs, rhs, at),
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
                let is_false = self.label();
                self.then(move |c| {
                    let end = c.label();
                    c.emit(Op::LoadBool { dst, value: true });
                    c.jump(Op::Jump { off: 0 }, end);
                    c.place(is_false);
                    c.emit(Op::LoadBool { dst, value: false });
                    c.place(end);
                    c.finish(None)
                });
                // A chain `a < b < c` holds each result in `dst`, however long it is.
                let chain = matches!(
                    self.f.expr(lhs).kind,
                    ExprKind::Binary {
                        op: BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge,
                        ..
                    }
                );
                return self.compare_jump(op, lhs, rhs, at, false, is_false, chain.then_some(dst));
            }
            // `k op x` with a numeric literal on the left reads it from the constant table.
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
                if let Some(k) = self.number_operand(lhs)? {
                    return self.expr_any(rhs, move |c, (b, b_origin)| {
                        c.at_offset(at);
                        let pc = c.emit(match op {
                            BinOp::Add => Op::KAdd { dst, k, b },
                            BinOp::Sub => Op::KSub { dst, k, b },
                            BinOp::Mul => Op::KMul { dst, k, b },
                            _ => Op::KDiv { dst, k, b },
                        });
                        c.origin(pc, 1, b_origin);
                        c.finish(None)
                    });
                }
            }
            _ => {}
        }
        let from = self.next_pc();
        self.operand(lhs, dst, move |c, (a, a_origin)| {
            c.consumed_at(lhs, from, at);
            if let Some(op) = c.constant_rhs(dst, op, a, rhs)? {
                c.at_offset(at);
                let pc = c.emit(op);
                c.origin(pc, 0, a_origin);
                return c.finish(None);
            }
            c.expr_any(rhs, move |c, (b, b_origin)| {
                c.at_offset(at);
                let pc = c.emit(match op {
                    BinOp::Add => Op::Add { dst, a, b },
                    BinOp::Sub => Op::Sub { dst, a, b },
                    BinOp::Mul => Op::Mul { dst, a, b },
                    BinOp::Div => Op::Div { dst, a, b },
                    BinOp::IDiv => Op::IDiv { dst, a, b },
                    BinOp::Mod => Op::Mod { dst, a, b },
                    BinOp::Pow => Op::Pow { dst, a, b },
                    BinOp::BAnd => Op::BAnd { dst, a, b },
                    BinOp::BOr => Op::BOr { dst, a, b },
                    BinOp::BXor => Op::BXor { dst, a, b },
                    BinOp::Shl => Op::Shl { dst, a, b },
                    BinOp::Shr => Op::Shr { dst, a, b },
                    _ => unreachable!("handled above"),
                });
                c.origin(pc, 0, a_origin);
                c.origin(pc, 1, b_origin);
                c.finish(None)
            })
        })
    }

    /// The instruction for `R[dst] = R[a] op rhs` when `rhs` is a numeric literal that fits it.
    fn constant_rhs(&mut self, dst: u8, op: BinOp, a: u8, rhs: ExprId) -> Result<Option<Op>> {
        // `x + k` and `x - k` with a small integer literal use the immediate forms.
        if let (BinOp::Add | BinOp::Sub, Some(ConstVal::Int(k))) = (op, self.const_of(rhs)) {
            if let Ok(imm) = i16::try_from(k) {
                return Ok(Some(if op == BinOp::Add {
                    Op::AddInt { dst, a, imm }
                } else {
                    Op::SubInt { dst, a, imm }
                }));
            }
        }
        // `x op k` with any other numeric literal reads it from the constant table.
        if !matches!(
            op,
            BinOp::Add
                | BinOp::Sub
                | BinOp::Mul
                | BinOp::Div
                | BinOp::IDiv
                | BinOp::Mod
                | BinOp::Pow
        ) {
            return Ok(None);
        }
        Ok(self.number_operand(rhs)?.map(|k| match op {
            BinOp::Add => Op::AddK { dst, a, k },
            BinOp::Sub => Op::SubK { dst, a, k },
            BinOp::Mul => Op::MulK { dst, a, k },
            BinOp::Div => Op::DivK { dst, a, k },
            BinOp::IDiv => Op::IDivK { dst, a, k },
            BinOp::Mod => Op::ModK { dst, a, k },
            _ => Op::PowK { dst, a, k },
        }))
    }

    /// `R[dst] = lhs .. rhs`, where `rhs` may be a chain of more.
    fn concat(&mut self, dst: u8, lhs: ExprId, rhs: ExprId, at: u32) -> Result<Step> {
        let mut parts = vec![lhs];
        let mut ops = vec![at];
        let mut rest = rhs;
        while let ExprKind::Binary {
            op: BinOp::Concat,
            lhs,
            rhs,
        } = self.f.expr(rest).kind
        {
            parts.push(lhs);
            ops.push(self.f.expr(rest).at);
            rest = rhs;
        }
        parts.push(rest);
        if u8::try_from(parts.len()).is_err() {
            return Err(self.too_many_registers());
        }
        let origins = Vec::with_capacity(parts.len());
        self.concat_parts(Concat {
            dst,
            first: self.free as u8,
            parts,
            ops,
            origins,
        })
    }

    /// Evaluates the parts that have no origin yet, then concatenates them all.
    fn concat_parts(&mut self, mut concat: Concat) -> Result<Step> {
        while let Some(&part) = concat.parts.get(concat.origins.len()) {
            let r = self.alloc()?;
            let from = self.next_pc();
            if !self.is_simple(part) {
                self.then(move |c| {
                    let origin = c.last_origin.take();
                    c.concat_part(&mut concat, part, from, origin);
                    c.concat_parts(concat)
                });
                return self.start(Task::Expr(part, r));
            }
            let origin = self.simple_to(part, r)?;
            self.concat_part(&mut concat, part, from, origin);
        }
        // A chain reports the position of its last operator.
        self.at_offset(concat.ops[concat.ops.len() - 1]);
        let pc = self.emit(Op::Concat {
            dst: concat.dst,
            first: concat.first,
            count: concat.parts.len() as u8,
        });
        for (i, origin) in concat.origins.into_iter().enumerate() {
            self.origin(pc, i as u8, origin);
        }
        self.finish(None)
    }

    /// `part` of `concat` is evaluated, by the instructions from `from` on.
    fn concat_part(
        &mut self,
        concat: &mut Concat,
        part: ExprId,
        from: usize,
        origin: Option<Origin>,
    ) {
        if let Some(&op_at) = concat.ops.get(concat.origins.len()) {
            self.consumed_at(part, from, op_at);
        }
        concat.origins.push(origin);
    }

    /// `R[dst] = { entries }`.
    fn table(&mut self, dst: u8, entries: &'a [TableEntry]) -> Result<Step> {
        let npos = entries
            .iter()
            .filter(|e| matches!(e, TableEntry::Positional(_)))
            .count();
        let array_hint = u16::try_from(npos).unwrap_or(u16::MAX);
        let hash_hint = u16::try_from(entries.len() - npos).unwrap_or(u16::MAX);
        self.emit(Op::NewTable {
            dst,
            array_hint,
            hash_hint,
        });
        let table = Table {
            dst,
            base: self.free,
            pending: 0,
            next_index: 1,
        };
        self.table_entries(entries, table)
    }

    fn table_entries(&mut self, entries: &'a [TableEntry], mut table: Table) -> Result<Step> {
        let mut rest = entries;
        while let Some((&entry, after)) = rest.split_first() {
            rest = after;
            match entry {
                TableEntry::Positional(v) if rest.is_empty() && self.is_multi(v) => {
                    let r = self.alloc()?;
                    self.then(move |c| {
                        c.emit(Op::SetList {
                            table: table.dst,
                            first: table.base as u8,
                            count: MULTI,
                            start: table.next_index,
                        });
                        c.finish(None)
                    });
                    return self.start(Task::Multi(v, r, MULTI));
                }
                TableEntry::Positional(v) => {
                    let r = self.alloc()?;
                    if !self.is_simple(v) {
                        self.then(move |c| {
                            c.positional_done(&mut table);
                            c.table_entries(rest, table)
                        });
                        return self.start(Task::Expr(v, r));
                    }
                    self.simple_to(v, r)?;
                    self.positional_done(&mut table);
                }
                TableEntry::Keyed(k, v) => {
                    self.then(move |c| c.table_entries(rest, table));
                    self.tasks.push(Task::Free(self.free));
                    return self.keyed_entry(table.dst, k, v);
                }
            }
        }
        if table.pending > 0 {
            self.flush(&mut table);
        }
        self.finish(None)
    }

    /// `R[obj][k] = v`, in a constructor.
    fn keyed_entry(&mut self, obj: u8, k: ExprId, v: ExprId) -> Result<Step> {
        let short_key = match self.const_of(k) {
            Some(ConstVal::Str(s)) => self.str_key(s)?,
            _ => None,
        };
        if let Some(key) = short_key {
            return self.expr_any(v, move |c, (src, _)| {
                let ic = c.cache();
                c.emit(Op::SetField { obj, key, src, ic });
                c.done()
            });
        }
        self.expr_any(k, move |c, (key, _)| {
            c.expr_any(v, move |c, (src, _)| {
                c.emit(Op::SetIndex { obj, key, src });
                c.done()
            })
        })
    }

    /// One more positional value is evaluated.
    fn positional_done(&mut self, table: &mut Table) {
        table.pending += 1;
        if table.pending == SETLIST_BATCH {
            self.flush(table);
        }
    }

    fn flush(&mut self, table: &mut Table) {
        self.emit(Op::SetList {
            table: table.dst,
            first: table.base as u8,
            count: table.pending as u8,
            start: table.next_index,
        });
        table.next_index += table.pending as u32;
        table.pending = 0;
        self.free = table.base;
    }

    /// `...` into `dst..dst+count` (all of it for [`MULTI`]). A function that keeps its
    /// vararg table reads the table, since writes to it show up in `...`.
    fn vararg(&mut self, dst: u8, count: u8) -> Result<()> {
        let table = self.f.vararg_table.filter(|_| !self.f.vararg_table_elided);
        let Some(t) = table else {
            self.emit(Op::Vararg { dst, count });
            return Ok(());
        };
        self.with_temps(|c| {
            let table = match c.slots[t.index()] {
                Slot::Reg(r) => r,
                Slot::Cell(cell) => {
                    let r = c.alloc()?;
                    c.emit(Op::CellGet { dst: r, cell });
                    r
                }
                _ => return Err(c.error("internal error: vararg table out of scope")),
            };
            c.emit(Op::VarargUnpack { dst, table, count });
            Ok(())
        })
    }

    /// Evaluates a call or `...` at the top of the stack (`base == self.free - 1`), leaving
    /// `nresults` values from `base` (or all of them, setting top, for [`MULTI`]).
    pub(crate) fn multi(&mut self, e: ExprId, base: u8, nresults: u8) -> Result<Step> {
        if matches!(self.f.expr(e).kind, ExprKind::Vararg) {
            self.at(self.f.expr(e).span);
            self.vararg(base, nresults)?;
            if nresults != MULTI {
                self.reserve_to(base as usize + nresults as usize)?;
            }
            self.done()
        } else {
            self.call(e, base, nresults, false)
        }
    }

    /// Compiles a call with its function in register `func`, the top of the stack. With
    /// `tail`, emits `TailCall` instead of `Call`.
    pub(crate) fn call(&mut self, e: ExprId, func: u8, nresults: u8, tail: bool) -> Result<Step> {
        debug_assert_eq!(func as usize + 1, self.free);
        let f = self.f;
        let at = f.expr(e).at;
        // With the function and `extra` arguments in place: the others, then the call itself.
        let rest = move |c: &mut Self, args: &'a ExprList, extra: usize, origin: Option<Origin>| {
            c.expr_list(args, Want::All, move |c, n| {
                let nargs = match n {
                    None => MULTI,
                    Some(n) => u8::try_from(n + extra)
                        .ok()
                        .filter(|&n| n != MULTI)
                        .ok_or_else(|| c.too_many_registers())?,
                };
                c.at_offset(at);
                let pc = if tail {
                    c.emit(Op::TailCall { func, nargs })
                } else {
                    c.emit(Op::Call {
                        func,
                        nargs,
                        nresults,
                    })
                };
                c.origin(pc, 0, origin);
                c.free = func as usize + 1;
                if nresults != MULTI {
                    c.reserve_to(func as usize + nresults as usize)?;
                }
                c.done()
            })
        };
        match &f.expr(e).kind {
            ExprKind::Call { callee, args } => {
                self.expr_to(*callee, func, move |c, origin| rest(c, args, 0, origin))
            }
            &ExprKind::MethodCall {
                obj,
                name,
                ref args,
            } => {
                self.free = func as usize;
                self.expr_any(obj, move |c, obj| {
                    c.method_callee(func, obj, name, at)?;
                    let origin = Some(Origin::Method(c.name_bytes(name)));
                    rest(c, args, 1, origin)
                })
            }
            _ => unreachable!("not a call"),
        }
    }

    /// Puts `obj`'s method `name` in `func` and `obj` in `func + 1`, for a method call.
    fn method_callee(&mut self, func: u8, obj: Value, name: StrId, at: u32) -> Result<()> {
        let (o, obj_origin) = obj;
        self.free = func as usize;
        self.alloc()?;
        self.alloc()?;
        let pc = if let Some(key) = self.str_key(name)? {
            self.at_offset(at);
            let ic = self.caches(4);
            self.emit(Op::SelfCall {
                dst: func,
                obj: o,
                key,
                ic,
            })
        } else {
            // A name past the `Const` operands' range: `SelfCall`'s
            // two steps, the method name going through `func`.
            self.emit(Op::Move {
                dst: func + 1,
                src: o,
            });
            self.load_str(func, name)?;
            self.at_offset(at);
            self.emit(Op::GetIndex {
                dst: func,
                obj: func + 1,
                key: func,
            })
        };
        self.origin(pc, 0, obj_origin);
        Ok(())
    }

    /// Evaluates a list into consecutive registers starting at the top of the stack. With
    /// `Want::Exact(n)`, leaves exactly `n` values; with `Want::All`, gives `then` the number of
    /// values, or `None` if the list ends in a call or `...` that set top.
    pub(crate) fn expr_list(
        &mut self,
        list: &'a ExprList,
        want: Want,
        then: impl FnOnce(&mut Self, Option<usize>) -> Result<Step> + 'a,
    ) -> Result<Step> {
        let first = self.free;
        let i = self.simple_items(list, 0, want)?;
        if i == list.len() {
            let n = self.end_list(list, first, want)?;
            return then(self, n);
        }
        self.then(move |c| {
            let n = c.last_count;
            then(c, n)
        });
        self.list_items(list, i, first, want)
    }

    /// Evaluates the items of `list` from `i` on that are simple, up to the first that isn't or
    /// that doesn't give exactly one value, and returns its index.
    fn simple_items(&mut self, list: &ExprList, mut i: usize, want: Want) -> Result<usize> {
        while let Some(&item) = list.items.get(i) {
            let last = i + 1 == list.len();
            let extra = matches!(want, Want::Exact(n) if i >= n);
            if extra || last && self.is_multi(item) || !self.is_simple(item) {
                break;
            }
            let r = self.alloc()?;
            self.simple_to(item, r)?;
            i += 1;
        }
        Ok(i)
    }

    /// [`Self::expr_list`] from item `i` on, leaving the count in `last_count`.
    fn list_items(
        &mut self,
        list: &'a ExprList,
        i: usize,
        first: usize,
        want: Want,
    ) -> Result<Step> {
        let i = self.simple_items(list, i, want)?;
        let Some(&item) = list.items.get(i) else {
            self.last_count = self.end_list(list, first, want)?;
            return self.done();
        };
        let multi = self.is_multi(item);
        match want {
            Want::Exact(n) if i >= n => {
                // Past the values wanted: evaluated for its side effects only.
                self.then(move |c| c.list_items(list, i + 1, first, want));
                self.tasks.push(Task::Free(self.free));
                let r = self.alloc()?;
                if multi {
                    self.start(Task::Multi(item, r, 0))
                } else {
                    self.last_to(item, r)
                }
            }
            Want::Exact(n) if multi && i + 1 == list.len() => {
                let r = self.alloc()?;
                let Some(count) = u8::try_from(n - i).ok().filter(|&c| c != MULTI) else {
                    return Err(self.too_many_registers());
                };
                self.then(move |c| {
                    c.free = first + n;
                    c.reserve_to(c.free)?;
                    c.last_count = Some(n);
                    c.done()
                });
                self.start(Task::Multi(item, r, count))
            }
            Want::All if multi && i + 1 == list.len() => {
                let r = self.alloc()?;
                self.then(|c| {
                    c.last_count = None;
                    c.done()
                });
                self.start(Task::Multi(item, r, MULTI))
            }
            _ => {
                let r = self.alloc()?;
                self.then(move |c| c.list_items(list, i + 1, first, want));
                self.start(Task::Expr(item, r))
            }
        }
    }

    /// After the last item of a list that starts at register `first`, which gives one value:
    /// pads the values with nils if more are wanted, and gives their number.
    fn end_list(&mut self, list: &ExprList, first: usize, want: Want) -> Result<Option<usize>> {
        let len = list.len();
        let Want::Exact(n) = want else {
            return Ok(Some(len));
        };
        if len < n {
            let dst = (first + len) as u8;
            let count = (n - len) as u8;
            self.free = first + n;
            self.reserve_to(self.free)?;
            self.emit(Op::LoadNil { dst, count });
        }
        self.free = first + n;
        self.reserve_to(self.free)?;
        Ok(Some(n))
    }

    /// Jumps to `target` if `e` is truthy (`jump_if`) or falsy (`!jump_if`), without
    /// materialising booleans for `not`, `and`, `or` and comparisons.
    pub(crate) fn cond(&mut self, e: ExprId, jump_if: bool, target: Label) -> Result<Step> {
        let expr = self.f.expr(e);
        self.at(expr.span);
        if let Some(v) = self.const_of(e) {
            if v.truthy() == jump_if {
                self.jump(Op::Jump { off: 0 }, target);
            }
            return self.done();
        }
        match expr.kind {
            ExprKind::Unary {
                op: UnOp::Not,
                expr: inner,
            } => self.start(Task::Cond(inner, !jump_if, target)),
            // Either operand decides alone: `a or b` jumping when true, `a and b` when false.
            ExprKind::Or { lhs, rhs } if jump_if => {
                self.tasks.push(Task::Cond(rhs, true, target));
                self.start(Task::Cond(lhs, true, target))
            }
            ExprKind::And { lhs, rhs } if !jump_if => {
                self.tasks.push(Task::Cond(rhs, false, target));
                self.start(Task::Cond(lhs, false, target))
            }
            ExprKind::And { lhs, rhs } | ExprKind::Or { lhs, rhs } => {
                let skip = self.label();
                self.tasks.push(Task::Place(skip));
                self.tasks.push(Task::Cond(rhs, jump_if, target));
                self.start(Task::Cond(lhs, !jump_if, skip))
            }
            ExprKind::Binary {
                op: op @ (BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge),
                lhs,
                rhs,
            } => self.compare_jump(op, lhs, rhs, expr.at, jump_if, target, None),
            _ => {
                self.tasks.push(Task::Free(self.free));
                self.expr_any(e, move |c, (src, _)| {
                    let op = if jump_if {
                        Op::JumpIfTrue { src, off: 0 }
                    } else {
                        Op::JumpIfFalse { src, off: 0 }
                    };
                    c.jump(op, target);
                    c.done()
                })
            }
        }
    }

    /// Evaluates `lhs op rhs` (left operand first) and jumps to `target` when the comparison's
    /// result equals `jump_if`. `a > b` is tested as `b < a`.
    #[allow(clippy::too_many_arguments)]
    fn compare_jump(
        &mut self,
        op: BinOp,
        lhs: ExprId,
        rhs: ExprId,
        at: u32,
        jump_if: bool,
        target: Label,
        dst: Option<u8>,
    ) -> Result<Step> {
        self.tasks.push(Task::Free(self.free));
        // A small integer literal on either side uses an immediate form.
        let small = |c: Option<ConstVal>| match c {
            Some(ConstVal::Int(k)) => i8::try_from(k).ok(),
            _ => None,
        };
        let (rk, lk) = (small(self.const_of(rhs)), small(self.const_of(lhs)));
        // `k op x` is tested as `x op' k`, with the same operand order in error messages.
        let (x, imm, op) = match (rk, lk) {
            (Some(imm), _) => (lhs, imm, op),
            (None, Some(imm)) => {
                let flipped = match op {
                    BinOp::Lt => BinOp::Gt,
                    BinOp::Le => BinOp::Ge,
                    BinOp::Gt => BinOp::Lt,
                    BinOp::Ge => BinOp::Le,
                    other => other,
                };
                (rhs, imm, flipped)
            }
            (None, None) => {
                return self.scratch_operand(lhs, dst, move |c, (x, _)| {
                    c.expr_any(rhs, move |c, (y, _)| {
                        c.at_offset(at);
                        let off = 0;
                        let jump = match (op, jump_if) {
                            (BinOp::Eq, true) | (BinOp::Ne, false) => {
                                Op::JumpEq { a: x, b: y, off }
                            }
                            (BinOp::Eq, false) | (BinOp::Ne, true) => {
                                Op::JumpNe { a: x, b: y, off }
                            }
                            (BinOp::Lt, true) => Op::JumpLt { a: x, b: y, off },
                            (BinOp::Lt, false) => Op::JumpNotLt { a: x, b: y, off },
                            (BinOp::Le, true) => Op::JumpLe { a: x, b: y, off },
                            (BinOp::Le, false) => Op::JumpNotLe { a: x, b: y, off },
                            (BinOp::Gt, true) => Op::JumpLt { a: y, b: x, off },
                            (BinOp::Gt, false) => Op::JumpNotLt { a: y, b: x, off },
                            (BinOp::Ge, true) => Op::JumpLe { a: y, b: x, off },
                            (BinOp::Ge, false) => Op::JumpNotLe { a: y, b: x, off },
                            _ => unreachable!("not a comparison"),
                        };
                        c.jump(jump, target);
                        c.done()
                    })
                });
            }
        };
        self.scratch_operand(x, dst, move |c, (a, _)| {
            c.at_offset(at);
            let off = 0;
            let want = jump_if;
            let jump = match op {
                BinOp::Eq => Op::JumpEqInt { a, imm, want, off },
                BinOp::Ne => Op::JumpEqInt {
                    a,
                    imm,
                    want: !want,
                    off,
                },
                BinOp::Lt => Op::JumpLtInt { a, imm, want, off },
                BinOp::Le => Op::JumpLeInt { a, imm, want, off },
                BinOp::Gt => Op::JumpGtInt { a, imm, want, off },
                BinOp::Ge => Op::JumpGeInt { a, imm, want, off },
                _ => unreachable!("not a comparison"),
            };
            c.jump(jump, target);
            c.done()
        })
    }
}

/// The [`Op::Cast`] mode for a cast.
fn cast_mode(c: Cast) -> u8 {
    let kind = match c.kind {
        CastKind::Int => cast::INT,
        CastKind::Float => cast::FLOAT,
        CastKind::Number => cast::NUMBER,
        CastKind::String => cast::STRING,
        CastKind::Bool => cast::BOOL,
        CastKind::Nil => cast::NIL,
        CastKind::Named => cast::NAMED,
        CastKind::Fail => cast::FAIL,
    };
    let flag = |on: bool, bit: u8| if on { bit } else { 0 };
    kind | flag(c.nilable, cast::NILABLE) | flag(c.soft, cast::SOFT) | flag(c.test, cast::TEST)
}
