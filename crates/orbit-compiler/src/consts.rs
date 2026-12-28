//! Compile-time constants: literal folding and `<const>` locals.

use orbit_bytecode::number::{ArithOp, BitOp, Number};
use orbit_hir::{BinOp, Chunk, ExprId, ExprKind, Function, LocalKind, StmtKind, StrId, UnOp};

/// A value known at compile time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum ConstVal {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(StrId),
}

impl ConstVal {
    /// An integer that fits a 16-bit key operand (`GetIndexInt`, `SetIndexInt`).
    pub(crate) fn u16_key(self) -> Option<u16> {
        match self {
            ConstVal::Int(k) => u16::try_from(k).ok(),
            _ => None,
        }
    }

    pub(crate) fn truthy(self) -> bool {
        !matches!(self, ConstVal::Nil | ConstVal::Bool(false))
    }
}

/// For every function, the compile-time value of each `Const` local whose initialiser is a
/// constant expression (`None` for every other local).
pub(crate) fn const_locals(chunk: &Chunk) -> Vec<Vec<Option<ConstVal>>> {
    chunk
        .functions
        .iter()
        .map(|f| {
            // Only a value that lines up with its own expression counts: a local filled from a
            // multi-value call is not constant.
            let mut inits = vec![None; f.locals.len()];
            let mut any = false;
            for s in &f.stmts {
                let StmtKind::Let { locals, values } = &s.kind else {
                    continue;
                };
                for (&l, &e) in locals.iter().zip(&values.items) {
                    let local = f.local(l);
                    if local.kind == LocalKind::Const && !local.reassigned {
                        inits[l.index()] = Some(e);
                        any = true;
                    }
                }
            }
            if !any {
                return vec![None; f.locals.len()];
            }
            // An expression comes after its operands, and after the constants it reads.
            let mut values: Vec<Option<ConstVal>> = vec![None; f.exprs.len()];
            for (i, e) in f.exprs.iter().enumerate() {
                values[i] = match e.kind {
                    ExprKind::Local(l) => inits[l.index()].and_then(|init| values[init.index()]),
                    _ => fold(&e.kind, |operand| values[operand.index()]),
                };
            }
            let value = |init: &Option<ExprId>| init.and_then(|init| values[init.index()]);
            inits.iter().map(value).collect()
        })
        .collect()
}

/// The constant value of each of `f`'s operators whose operands are constant, given the value of
/// a local or a capture. An expression comes after its operands in [`Function::exprs`], so one
/// pass over them is enough, however deep they nest.
pub(crate) fn operators(
    f: &Function,
    variable: impl Fn(&ExprKind) -> Option<ConstVal>,
) -> Vec<Option<ConstVal>> {
    let mut values = vec![None; f.exprs.len()];
    for (i, e) in f.exprs.iter().enumerate() {
        if matches!(e.kind, ExprKind::Binary { .. } | ExprKind::Unary { .. }) {
            values[i] = fold(&e.kind, |e| {
                let kind = &f.expr(e).kind;
                values[e.index()]
                    .or_else(|| literal(kind))
                    .or_else(|| variable(kind))
            });
        }
    }
    values
}

pub(crate) fn literal(kind: &ExprKind) -> Option<ConstVal> {
    Some(match *kind {
        ExprKind::Nil => ConstVal::Nil,
        ExprKind::Bool(b) => ConstVal::Bool(b),
        ExprKind::Int(i) => ConstVal::Int(i),
        ExprKind::Float(x) => ConstVal::Float(x),
        ExprKind::Str(s) => ConstVal::Str(s),
        _ => return None,
    })
}

/// The constant value of a literal or an operator, given its operands' values.
fn fold(kind: &ExprKind, operand: impl Fn(ExprId) -> Option<ConstVal>) -> Option<ConstVal> {
    match *kind {
        ExprKind::Binary { op, lhs, rhs } => fold_arith(op, operand(lhs)?, operand(rhs)?),
        ExprKind::Unary { op, expr } => fold_unary(op, operand(expr)?),
        _ => literal(kind),
    }
}

/// Folds `-x` and `~x` on a number, only where it can't raise an error.
pub(crate) fn fold_unary(op: UnOp, v: ConstVal) -> Option<ConstVal> {
    match (op, v) {
        (UnOp::Neg, ConstVal::Int(i)) => Some(ConstVal::Int(i.wrapping_neg())),
        (UnOp::Neg, ConstVal::Float(x)) => Some(ConstVal::Float(-x)),
        (UnOp::BNot, ConstVal::Int(i)) => Some(ConstVal::Int(!i)),
        (UnOp::BNot, ConstVal::Float(x)) => {
            Number::Float(x).to_int_exact().map(|i| ConstVal::Int(!i))
        }
        _ => None,
    }
}

/// Folds arithmetic on two numbers, only where the operation can't raise an error. Strings are
/// never coerced at compile time.
pub(crate) fn fold_arith(op: BinOp, a: ConstVal, b: ConstVal) -> Option<ConstVal> {
    let number = |v: ConstVal| match v {
        ConstVal::Int(i) => Some(Number::Int(i)),
        ConstVal::Float(x) => Some(Number::Float(x)),
        _ => None,
    };
    let (x, y) = (number(a)?, number(b)?);
    let bit = match op {
        BinOp::BAnd => Some(BitOp::And),
        BinOp::BOr => Some(BitOp::Or),
        BinOp::BXor => Some(BitOp::Xor),
        BinOp::Shl => Some(BitOp::Shl),
        BinOp::Shr => Some(BitOp::Shr),
        _ => None,
    };
    if let Some(bit) = bit {
        // A float without an integer value is a runtime error: don't fold it.
        return Some(ConstVal::Int(
            bit.apply(x.to_int_exact()?, y.to_int_exact()?),
        ));
    }
    // `x - k` with an integer constant `k` adds `-k`, as the VM's `SubInt` does; that is
    // visible only for `-0.0 - 0`, which lua5.5 makes `0.0`.
    if let (BinOp::Sub, Number::Float(f), Number::Int(0)) = (op, x, y) {
        return Some(ConstVal::Float(f + 0.0));
    }
    let op = match op {
        BinOp::Add => ArithOp::Add,
        BinOp::Sub => ArithOp::Sub,
        BinOp::Mul => ArithOp::Mul,
        BinOp::Div => ArithOp::Div,
        BinOp::IDiv => ArithOp::IDiv,
        // Float modulo has sign and infinity corner cases; leave it to the VM.
        BinOp::Mod if matches!((x, y), (Number::Int(_), Number::Int(_))) => ArithOp::Mod,
        BinOp::Pow => ArithOp::Pow,
        _ => return None,
    };
    // Integer division by zero is a runtime error: don't fold it.
    match x.arith(op, y).ok()? {
        Number::Int(i) => Some(ConstVal::Int(i)),
        Number::Float(f) => Some(ConstVal::Float(f)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ConstVal::{Float, Int};

    #[test]
    fn integer_folding_follows_lua() {
        assert_eq!(fold_arith(BinOp::IDiv, Int(7), Int(-2)), Some(Int(-4)));
        assert_eq!(fold_arith(BinOp::Mod, Int(-7), Int(3)), Some(Int(2)));
        assert_eq!(fold_arith(BinOp::Mod, Int(7), Int(-3)), Some(Int(-2)));
        assert_eq!(
            fold_arith(BinOp::IDiv, Int(i64::MIN), Int(-1)),
            Some(Int(i64::MIN))
        );
        assert_eq!(fold_arith(BinOp::Mod, Int(i64::MIN), Int(-1)), Some(Int(0)));
        assert_eq!(
            fold_arith(BinOp::Add, Int(i64::MAX), Int(1)),
            Some(Int(i64::MIN))
        );
        assert_eq!(fold_arith(BinOp::Div, Int(1), Int(2)), Some(Float(0.5)));
    }

    #[test]
    fn errors_are_not_folded() {
        assert_eq!(fold_arith(BinOp::IDiv, Int(1), Int(0)), None);
        assert_eq!(fold_arith(BinOp::Mod, Int(1), Int(0)), None);
        assert_eq!(fold_arith(BinOp::Concat, Int(1), Int(2)), None);
        assert_eq!(fold_arith(BinOp::Lt, Int(1), Int(2)), None);
        assert_eq!(fold_arith(BinOp::Mod, Float(1.0), Int(2)), None);
    }

    #[test]
    fn bitwise_folding() {
        assert_eq!(fold_arith(BinOp::BAnd, Int(7), Int(3)), Some(Int(3)));
        assert_eq!(fold_arith(BinOp::Shl, Int(1), Int(64)), Some(Int(0)));
        assert_eq!(fold_arith(BinOp::BOr, Float(2.0), Int(1)), Some(Int(3)));
        assert_eq!(fold_arith(BinOp::BOr, Float(1.5), Int(1)), None);
        assert_eq!(fold_unary(UnOp::BNot, Int(0)), Some(Int(-1)));
        assert_eq!(fold_unary(UnOp::BNot, Float(0.5)), None);
    }

    #[test]
    fn float_folding() {
        assert_eq!(
            fold_arith(BinOp::Div, Int(1), Int(0)),
            Some(Float(f64::INFINITY))
        );
        assert_eq!(
            fold_arith(BinOp::IDiv, Float(7.0), Int(2)),
            Some(Float(3.0))
        );
        assert_eq!(fold_arith(BinOp::Pow, Int(2), Int(10)), Some(Float(1024.0)));
    }
}
