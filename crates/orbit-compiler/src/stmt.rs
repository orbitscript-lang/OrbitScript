//! Statements and blocks.

use orbit_bytecode::{MULTI, Op};
use orbit_hir::{BlockId, ExprId, ExprKind, ExprList, LocalId, LocalKind, Place, StmtId, StmtKind};
use orbit_lua_version::LUA;

use crate::consts::ConstVal;
use crate::expr::Want;
use crate::func::{FuncState, Label, Result, ScopeMark, Slot};
use crate::walk::{Step, Task};

/// An assignment target with its object and key already evaluated.
enum Target {
    Reg(u8),
    /// A captured local's cell, and its home register, which follows the cell's value.
    Cell(u8, Option<u8>),
    Capture(u8),
    Global(orbit_hir::StrId),
    Field {
        obj: u8,
        key: u16,
        origin: Option<orbit_bytecode::Origin>,
    },
    Index {
        obj: u8,
        key: u8,
        origin: Option<orbit_bytecode::Origin>,
    },
    IndexInt {
        obj: u8,
        key: u16,
        origin: Option<orbit_bytecode::Origin>,
    },
}

/// An assignment of several values being compiled.
struct Assign<'a> {
    places: &'a [Place],
    values: &'a [ExprId],
    /// The places' targets, as far as they are evaluated.
    targets: Vec<Target>,
    /// The values' registers, as far as they are evaluated (`None`: in its target already).
    srcs: Vec<Option<u8>>,
}

impl<'a> FuncState<'a> {
    /// Compiles a block in its own scope.
    fn block(
        &mut self,
        b: BlockId,
        then: impl FnOnce(&mut Self) -> Result<Step> + 'a,
    ) -> Result<Step> {
        let mark = self.open_scope();
        self.then(move |c| {
            c.close_scope(mark);
            then(c)
        });
        self.start(Task::Stmts(b, 0))
    }

    /// Compiles the statements of `b` from `i` on in the current scope.
    pub(crate) fn stmts(&mut self, b: BlockId, i: usize) -> Result<Step> {
        if i > 0 {
            debug_assert!(self.free >= self.active);
            self.free = self.active;
        }
        match self.f.block(b).stmts.get(i) {
            Some(&s) => {
                self.tasks.push(Task::Stmts(b, i + 1));
                self.stmt(s)
            }
            None => self.done(),
        }
    }

    fn stmt(&mut self, s: StmtId) -> Result<Step> {
        let stmt = self.f.stmt(s);
        self.at(stmt.span);
        match &stmt.kind {
            StmtKind::Let { locals, values } => self.let_(locals, values, stmt.at),
            &StmtKind::LocalFunction { local, func } => {
                self.local_function(local, func)?;
                self.done()
            }
            StmtKind::Assign { targets, values } => match (&targets[..], &values.items[..]) {
                (&[target], &[value]) => self.assign_one(target, value, stmt.at),
                _ => self.assign(targets, values, stmt.at),
            },
            StmtKind::Define { targets, values } => self.define(targets, values),
            &StmtKind::Eval(e) => {
                if matches!(
                    self.f.expr(e).kind,
                    ExprKind::Call { .. } | ExprKind::MethodCall { .. }
                ) {
                    let func = self.alloc()?;
                    self.call(e, func, 0, false)
                } else {
                    self.expr_temp(e, |c, _| c.done())
                }
            }
            &StmtKind::Block(b) => self.block(b, |c| c.done()),
            StmtKind::If { arms, else_ } => {
                let end = self.label();
                self.if_arms(arms, *else_, end)
            }
            &StmtKind::While { cond, body } => self.while_(cond, body),
            &StmtKind::Repeat { body, until } => self.repeat(body, until),
            StmtKind::NumericFor { .. } => self.numeric_for(s),
            StmtKind::GenericFor {
                vars,
                iter,
                hidden,
                body,
            } => self.generic_for(vars, iter, *hidden, *body, stmt.at),
            &StmtKind::Goto(l) => {
                self.goto_close(l);
                let label = self.goto_label(l);
                self.jump(Op::Jump { off: 0 }, label);
                self.done()
            }
            &StmtKind::Label(l) => {
                self.place_goto_label(l);
                self.done()
            }
            StmtKind::Break => {
                let Some(&(exit, depth)) = self.loops.last() else {
                    return Err(self.error("internal error: break outside a loop"));
                };
                self.emit_close(depth);
                self.jump(Op::Jump { off: 0 }, exit);
                self.done()
            }
            StmtKind::Return(values) => self.return_(values),
        }
    }

    /// The arms of an `if` that ends at `end`, and its `else` block.
    fn if_arms(
        &mut self,
        arms: &'a [(ExprId, BlockId)],
        else_: Option<BlockId>,
        end: Label,
    ) -> Result<Step> {
        let Some((&(cond, body), rest)) = arms.split_first() else {
            self.tasks.push(Task::Place(end));
            return match else_ {
                Some(b) => self.block(b, |c| c.done()),
                None => self.done(),
            };
        };
        let next = self.label();
        self.then(move |c| {
            c.block(body, move |c| {
                if !rest.is_empty() || else_.is_some() {
                    c.jump(Op::Jump { off: 0 }, end);
                }
                c.place(next);
                c.if_arms(rest, else_, end)
            })
        });
        self.cond(cond, false, next)
    }

    fn while_(&mut self, cond: ExprId, body: BlockId) -> Result<Step> {
        // The loop is a scope of its own, for its exit to drop the body's cells.
        let outer = self.open_scope();
        let top = self.here();
        let exit = self.label();
        self.then(move |c| {
            c.loops.push((exit, c.tbc.len()));
            c.block(body, move |c| {
                c.loops.pop();
                c.jump(Op::Jump { off: 0 }, top);
                c.place(exit);
                c.close_scope(outer);
                c.done()
            })
        });
        self.cond(cond, false, exit)
    }

    fn repeat(&mut self, body: BlockId, until: ExprId) -> Result<Step> {
        let outer = self.open_scope();
        let top = self.here();
        let exit = self.label();
        self.loops.push((exit, self.tbc.len()));
        let mark = self.open_scope();
        self.then(move |c| {
            // Going round again leaves the body's scope too, so if it has anything to close,
            // close that first.
            let closing = c.tbc.len() > mark.tbc();
            let done = c.label();
            c.then(move |c| {
                if closing {
                    c.emit_close(mark.tbc());
                    c.jump(Op::Jump { off: 0 }, top);
                }
                c.place(done);
                c.close_scope(mark);
                c.loops.pop();
                c.place(exit);
                c.close_scope(outer);
                c.done()
            });
            if closing {
                c.cond(until, true, done)
            } else {
                c.cond(until, false, top)
            }
        });
        self.start(Task::Stmts(body, 0))
    }

    /// `at` is the offset of the statement's last token, where the `<close>` checks belong.
    fn let_(&mut self, locals: &'a [LocalId], values: &'a ExprList, at: u32) -> Result<Step> {
        let first = self.free;
        self.expr_list(values, Want::Exact(locals.len()), move |c, _| {
            c.declare_all(locals, values, first, at)?;
            c.done()
        })
    }

    /// Declares `locals`, whose values are in the registers from `first` on.
    fn declare_all(
        &mut self,
        locals: &[LocalId],
        values: &ExprList,
        first: usize,
        at: u32,
    ) -> Result<()> {
        // The new locals come into scope only after the whole statement.
        self.active = self.free;
        for (i, &l) in locals.iter().enumerate() {
            self.declare(l, (first + i) as u8)?;
        }
        for (i, &l) in locals.iter().enumerate() {
            if self.f.local(l).kind == LocalKind::Close {
                // A captured `<close>` local still has its value in the register: it is
                // read-only, so the cell never changes.
                self.at_offset(at);
                self.mark_tbc(l, (first + i) as u8);
            }
        }
        // An inner function's assignments to a captured local change only its cell, so the
        // home register would keep the initial value alive until the scope ends: clear it,
        // unless that value can't be garbage.
        let items = values.items.as_slice();
        let mut run: Option<(u8, u8)> = None;
        for (i, &l) in locals.iter().enumerate() {
            let local = self.f.local(l);
            let maybe_garbage = match items.get(i) {
                Some(&e) => !self.never_garbage(e),
                // One of the extra values of a call or `...` at the end.
                None => items
                    .last()
                    .is_some_and(|&e| self.f.expr(e).kind.is_multi()),
            };
            let clear = local.captured
                && local.assigned_in_closure
                && local.kind != LocalKind::Close
                && maybe_garbage;
            let r = (first + i) as u8;
            run = match run {
                Some((dst, count)) if clear && dst + count == r => Some((dst, count + 1)),
                Some((dst, count)) => {
                    self.emit(Op::LoadNil { dst, count });
                    clear.then_some((r, 1))
                }
                None => clear.then_some((r, 1)),
            };
        }
        if let Some((dst, count)) = run {
            self.emit(Op::LoadNil { dst, count });
        }
        Ok(())
    }

    /// The home register that follows captured local `l`'s value, if any. A local an inner
    /// function assigns has none: those assignments change only the cell, so the register is
    /// cleared at the declaration and left alone after it.
    fn cell_home(&self, l: LocalId) -> Option<u8> {
        if self.f.local(l).assigned_in_closure {
            None
        } else {
            self.home[l.index()]
        }
    }

    /// Whether `e` is a single value that is never a collectable object.
    fn never_garbage(&self, e: ExprId) -> bool {
        matches!(
            self.f.expr(e).kind,
            ExprKind::Nil | ExprKind::Bool(_) | ExprKind::Int(_) | ExprKind::Float(_)
        ) || self.const_of(e).is_some()
    }

    // For the assignments, `at` is the offset of the statement's last token: the stores belong
    // to its line.

    /// `place = value`.
    fn assign_one(&mut self, place: Place, value: ExprId, at: u32) -> Result<Step> {
        if let Place::Local(l) = place {
            match self.slots[l.index()] {
                // Evaluate straight into a local's register where possible.
                Slot::Reg(r) => return self.expr_to(value, r, |c, _| c.done()),
                // A captured local's new value goes through its home register too, so the
                // register stops holding the old one (which would keep it alive) and
                // `debug.getlocal` on stripped code reads the current value.
                Slot::Cell(cell) => {
                    if let Some(src) = self.cell_home(l) {
                        return self.expr_to(value, src, move |c, _| {
                            c.at_offset(at);
                            c.emit(Op::CellSet { cell, src });
                            c.done()
                        });
                    }
                }
                _ => {}
            }
        }
        self.target(place, move |c, target| {
            c.expr_any(value, move |c, (src, _)| {
                c.at_offset(at);
                c.store(target, src)?;
                c.done()
            })
        })
    }

    /// `places = values`, several of either: objects and keys first (left to right), then the
    /// values, then the stores right to left. A key or object held in a local that this
    /// statement assigns is copied first, so it is read before the assignment.
    fn assign(&mut self, places: &'a [Place], values: &'a ExprList, at: u32) -> Result<Step> {
        self.assigned = places
            .iter()
            .filter_map(|t| match *t {
                Place::Local(l) => match self.slots[l.index()] {
                    Slot::Reg(r) => Some(r),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        self.targets(
            places,
            Vec::with_capacity(places.len()),
            move |c, targets| {
                if values.len() == places.len() {
                    return c.assign_values(
                        Assign {
                            places,
                            values: &values.items,
                            targets,
                            srcs: Vec::with_capacity(places.len()),
                        },
                        at,
                    );
                }
                // Values to adjust (missing ones, a call's extra results, discarded extras): the
                // values go to consecutive temporaries.
                let first = c.free;
                c.expr_list(values, Want::Exact(places.len()), move |c, _| {
                    c.at_offset(at);
                    for (i, t) in targets.into_iter().enumerate().rev() {
                        c.store(t, (first + i) as u8)?;
                    }
                    c.end_assign()
                })
            },
        )
    }

    /// Evaluates the targets of `places` after the ones in `targets`.
    fn targets(
        &mut self,
        places: &'a [Place],
        mut targets: Vec<Target>,
        then: impl FnOnce(&mut Self, Vec<Target>) -> Result<Step> + 'a,
    ) -> Result<Step> {
        while let Some(&place) = places.get(targets.len()) {
            if let Place::Index { .. } = place {
                // Through a box, for this function not to call itself with ever new types.
                let then: Box<dyn FnOnce(&mut Self, Vec<Target>) -> Result<Step> + 'a> =
                    Box::new(then);
                self.then(move |c| {
                    c.target(place, move |c, target| {
                        targets.push(target);
                        c.targets(places, targets, then)
                    })
                });
                return self.done();
            }
            targets.push(self.variable_target(place)?);
        }
        then(self, targets)
    }

    /// One value per target, each truncated to one value. A value goes:
    /// - straight into its target's register when the target is an uncaptured local that
    ///   no later value reads and that the statement assigns only once (the write cannot
    ///   change any value still to be computed, and earlier values sit in temporaries or
    ///   in registers the statement does not assign);
    /// - nowhere, when it is an uncaptured local the statement does not assign: the store
    ///   reads that local's register, which nothing in the statement changes;
    /// - otherwise into a new temporary, stored once every value is computed.
    fn assign_values(&mut self, mut a: Assign<'a>, at: u32) -> Result<Step> {
        while let Some(&value) = a.values.get(a.srcs.len()) {
            let i = a.srcs.len();
            let once = |place: Place| a.places.iter().filter(|&&p| p == place).count() == 1;
            let (dst, src) = match (&a.targets[i], a.places[i]) {
                (&Target::Reg(r), place @ Place::Local(l))
                    if once(place)
                        && !a.values[i + 1..].iter().any(|&v| self.reads_local(v, l)) =>
                {
                    (r, None)
                }
                // A captured local assigned once: its value goes straight into its home register
                // (values read the local through its cell, which changes only at the store).
                (&Target::Cell(_, Some(home)), place @ Place::Local(_)) if once(place) => {
                    (home, Some(home))
                }
                _ => {
                    if let ExprKind::Local(src) = self.f.expr(value).kind {
                        if let Slot::Reg(r) = self.slots[src.index()] {
                            if !self.assigned.contains(&r) {
                                a.srcs.push(Some(r));
                                continue;
                            }
                        }
                    }
                    let r = self.alloc()?;
                    (r, Some(r))
                }
            };
            a.srcs.push(src);
            self.then(move |c| c.assign_values(a, at));
            return self.expr_to(value, dst, |c, _| c.done());
        }
        self.at_offset(at);
        for (t, src) in a.targets.into_iter().zip(a.srcs).rev() {
            if let Some(src) = src {
                self.store(t, src)?;
            }
        }
        self.end_assign()
    }

    fn end_assign(&mut self) -> Result<Step> {
        self.assigned.clear();
        self.done()
    }

    /// Whether `e` reads local `l` anywhere.
    fn reads_local(&self, e: ExprId, l: LocalId) -> bool {
        let mut parts = vec![e];
        while let Some(e) = parts.pop() {
            let kind = &self.f.expr(e).kind;
            if *kind == ExprKind::Local(l) {
                return true;
            }
            kind.for_each_child(|c| parts.push(c));
        }
        false
    }

    /// `global x, y = ...`: like a multiple assignment, but each store (right to left) first
    /// reads its target and fails unless it is nil.
    fn define(&mut self, places: &'a [Place], values: &'a ExprList) -> Result<Step> {
        self.targets(
            places,
            Vec::with_capacity(places.len()),
            move |c, targets| {
                let first = c.free;
                c.expr_list(values, Want::Exact(places.len()), move |c, _| {
                    let check = c.alloc()?;
                    for (i, t) in targets.into_iter().enumerate().rev() {
                        let name = c.load_target(&t, check)?;
                        c.emit(Op::CheckUndefined { src: check, name });
                        c.store(t, (first + i) as u8)?;
                    }
                    c.done()
                })
            },
        )
    }

    /// Reads a global or table target into `dst` and returns its name's constant.
    fn load_target(&mut self, target: &Target, dst: u8) -> Result<u16> {
        Ok(match *target {
            Target::Global(name) => {
                let Some(k) = self.str_key(name)? else {
                    unreachable!("a global target's name fits a `Const`")
                };
                let ic = self.cache();
                self.emit(Op::GetGlobal { dst, name: k, ic });
                k
            }
            // `CheckUndefined` names the global with a `Const`.
            Target::Index { .. } => return Err(self.error("too many constants")),
            Target::Field {
                obj,
                key,
                ref origin,
            } => {
                let ic = self.cache();
                let pc = self.emit(Op::GetField { dst, obj, key, ic });
                self.origin(pc, 0, origin.clone());
                key
            }
            _ => return Err(self.error("internal error: definition of a non-global")),
        })
    }

    /// Evaluates a target's object and key. Those in a register that the statement assigns
    /// (`assigned`) are copied.
    fn target(
        &mut self,
        place: Place,
        then: impl FnOnce(&mut Self, Target) -> Result<Step> + 'a,
    ) -> Result<Step> {
        let Place::Index { obj, key } = place else {
            let target = self.variable_target(place)?;
            return then(self, target);
        };
        self.expr_any(obj, move |c, (obj, origin)| {
            let obj = c.copy_if_assigned(obj)?;
            let key_const = c.const_of(key);
            if let Some(ConstVal::Str(s)) = key_const {
                if let Some(key) = c.str_key(s)? {
                    return then(c, Target::Field { obj, key, origin });
                }
            }
            if let Some(key) = key_const.and_then(ConstVal::u16_key) {
                return then(c, Target::IndexInt { obj, key, origin });
            }
            c.expr_any(key, move |c, (key, _)| {
                let key = c.copy_if_assigned(key)?;
                then(c, Target::Index { obj, key, origin })
            })
        })
    }

    fn copy_if_assigned(&mut self, r: u8) -> Result<u8> {
        if !self.assigned.contains(&r) {
            return Ok(r);
        }
        let dst = self.alloc()?;
        self.emit(Op::Move { dst, src: r });
        Ok(dst)
    }

    /// The target for a place that isn't an index.
    fn variable_target(&mut self, place: Place) -> Result<Target> {
        Ok(match place {
            Place::Local(l) => match self.slots[l.index()] {
                Slot::Reg(r) => Target::Reg(r),
                Slot::Cell(c) => Target::Cell(c, self.cell_home(l)),
                _ => {
                    return Err(
                        self.error("internal error: assignment to a constant or dead local")
                    );
                }
            },
            Place::Capture(c) => Target::Capture(c.0 as u8),
            Place::Global(name) => {
                if self.str_key(name)?.is_some() {
                    Target::Global(name)
                } else {
                    // A name past the `Const` operands' range: `_ENV[name]`
                    // (`_ENV` is capture 0 wherever a global is assigned).
                    let obj = self.alloc()?;
                    self.emit(Op::CapGet { dst: obj, cap: 0 });
                    let key = self.alloc()?;
                    self.load_str(key, name)?;
                    Target::Index {
                        obj,
                        key,
                        origin: Some(orbit_bytecode::Origin::Upvalue(b"_ENV".as_slice().into())),
                    }
                }
            }
            Place::Env => Target::Capture(0),
            Place::Outer { .. } => return Err(self.error("internal error: HIR not analysed")),
            Place::Index { .. } => unreachable!("not a variable"),
        })
    }

    fn store(&mut self, target: Target, src: u8) -> Result<()> {
        match target {
            Target::Reg(dst) => {
                if dst != src {
                    self.emit(Op::Move { dst, src });
                }
            }
            Target::Cell(cell, home) => {
                // Keep the home register from holding the old value alive.
                if let Some(h) = home {
                    if h != src {
                        self.emit(Op::Move { dst: h, src });
                    }
                }
                self.emit(Op::CellSet { cell, src });
            }
            Target::Capture(cap) => {
                self.emit(Op::CapSet { cap, src });
            }
            Target::Global(name) => {
                let Some(k) = self.str_key(name)? else {
                    unreachable!("a global target's name fits a `Const`")
                };
                let ic = self.cache();
                self.emit(Op::SetGlobal { src, name: k, ic });
            }
            Target::Field { obj, key, origin } => {
                let ic = self.cache();
                let pc = self.emit(Op::SetField { obj, key, src, ic });
                self.origin(pc, 0, origin);
            }
            Target::Index { obj, key, origin } => {
                let pc = self.emit(Op::SetIndex { obj, key, src });
                self.origin(pc, 0, origin);
            }
            Target::IndexInt { obj, key, origin } => {
                let pc = self.emit(Op::SetIndexInt { obj, key, src });
                self.origin(pc, 0, origin);
            }
        }
        Ok(())
    }

    fn numeric_for(&mut self, s: StmtId) -> Result<Step> {
        let stmt = self.f.stmt(s);
        let &StmtKind::NumericFor {
            var,
            start,
            limit,
            step,
            exclusive,
            body,
        } = &stmt.kind
        else {
            unreachable!("a numeric for")
        };
        let do_at = stmt.at;
        // The loop instruction belongs to the `for` line, as in the
        // reference (line hooks report it on every iteration). The
        // preparation, which checks the operands, belongs to the `do` line.
        let for_line = self.line;
        let mark = self.open_scope();
        let base = self.alloc()?;
        // With the start, limit and step evaluated: the loop.
        let rest =
            move |c: &mut Self| c.numeric_loop(base, var, body, exclusive, do_at, for_line, mark);
        self.expr_to(start, base, move |c, _| {
            let r = c.alloc()?;
            c.expr_to(limit, r, move |c, _| {
                let r = c.alloc()?;
                match step {
                    Some(step) => c.expr_to(step, r, move |c, _| rest(c)),
                    None => {
                        c.emit(Op::LoadInt { dst: r, value: 1 });
                        rest(c)
                    }
                }
            })
        })
    }

    /// A numeric `for` whose start, limit and step are in the registers from `base` on.
    #[allow(clippy::too_many_arguments)]
    fn numeric_loop(
        &mut self,
        base: u8,
        var: LocalId,
        body: BlockId,
        exclusive: bool,
        do_at: u32,
        for_line: u32,
        mark: ScopeMark,
    ) -> Result<Step> {
        let control = self.alloc()?;
        self.active = self.free;
        let exit = self.label();
        self.at_offset(do_at);
        let prep = if exclusive {
            Op::ForPrepExclusive { base, exit: 0 }
        } else {
            Op::ForPrep { base, exit: 0 }
        };
        self.jump(prep, exit);
        // The iteration count and the step, which is what the reference's
        // two hidden locals hold (Lua 5.4 has three, ADR-14).
        if LUA.is_5_4() {
            self.push_loop_state(base);
        }
        self.push_loop_state(base + 1);
        self.push_loop_state(base + 2);
        let top = self.here();
        self.loops.push((exit, self.tbc.len()));
        let body_mark = self.open_scope();
        self.declare(var, control)?;
        self.then(move |c| {
            c.close_scope(body_mark);
            c.loops.pop();
            c.at_line(for_line);
            c.jump(Op::ForLoop { base, back: 0 }, top);
            c.place(exit);
            c.close_scope(mark);
            c.done()
        });
        self.start(Task::Stmts(body, 0))
    }

    fn generic_for(
        &mut self,
        vars: &'a [LocalId],
        iter: &'a ExprList,
        hidden: [LocalId; 4],
        body: BlockId,
        call_at: u32,
    ) -> Result<Step> {
        let for_line = self.line;
        let mark = self.open_scope();
        let base = self.free as u8;
        // Iterator, state, control and closing value (R[base+3]).
        self.expr_list(iter, Want::Exact(4), move |c, _| {
            c.generic_loop(base, vars, hidden, body, call_at, for_line, mark)
        })
    }

    /// A generic `for` whose iterator values are in the registers from `base` on.
    #[allow(clippy::too_many_arguments)]
    fn generic_loop(
        &mut self,
        base: u8,
        vars: &[LocalId],
        hidden: [LocalId; 4],
        body: BlockId,
        call_at: u32,
        for_line: u32,
        mark: ScopeMark,
    ) -> Result<Step> {
        for (i, &h) in hidden.iter().enumerate() {
            self.slots[h.index()] = Slot::Reg(base + i as u8);
            self.push_scope(h, Slot::Reg(base + i as u8));
        }
        // The reference's hidden locals: iterator, state and closing value
        // (and the control value too in Lua 5.4, ADR-14).
        if LUA.is_5_4() {
            for r in [base, base + 1, base + 2, base + 3] {
                self.push_loop_state(r);
            }
        } else {
            for r in [base, base + 1, base + 3] {
                self.push_loop_state(r);
            }
        }
        // R[base+3]: the closing value, closed when the loop ends.
        self.mark_tbc(hidden[3], base + 3);
        let Ok(nvars) = u8::try_from(vars.len()) else {
            return Err(self.too_many_registers());
        };
        for _ in vars {
            self.alloc()?;
        }
        self.active = self.free;
        // GenericCall copies the iterator, state and control above the base to make the call.
        self.reserve_to(base as usize + 4 + vars.len().max(3))?;
        let call = self.label();
        self.jump(Op::Jump { off: 0 }, call);
        let top = self.here();
        let exit = self.label();
        self.loops.push((exit, self.tbc.len()));
        let body_mark = self.open_scope();
        for (i, &v) in vars.iter().enumerate() {
            self.declare(v, base + 4 + i as u8)?;
        }
        self.then(move |c| {
            c.close_scope(body_mark);
            c.loops.pop();
            c.place(call);
            // The iterator call belongs to the line of the first iterator expression, the loop
            // back to the `for` line.
            c.at_offset(call_at);
            c.emit(Op::GenericCall { base, nvars });
            c.at_line(for_line);
            c.jump(Op::GenericLoop { base, back: 0 }, top);
            c.place(exit);
            c.close_scope(mark);
            c.done()
        });
        self.start(Task::Stmts(body, 0))
    }

    fn return_(&mut self, values: &'a ExprList) -> Result<Step> {
        // With to-be-closed locals open, the values are computed, then the locals closed,
        // then the function returns, so a call here is not a tail call.
        let closing = !self.tbc.is_empty();
        match values.items.as_slice() {
            [] => {
                self.emit_close(0);
                self.emit(Op::Return0);
                self.done()
            }
            &[e] if matches!(
                self.f.expr(e).kind,
                ExprKind::Call { .. } | ExprKind::MethodCall { .. }
            ) =>
            {
                let func = self.alloc()?;
                self.then(move |c| {
                    // A native callee runs as an ordinary call; this passes its results on.
                    c.emit_close(0);
                    c.emit(Op::Return {
                        first: func,
                        count: MULTI,
                    });
                    c.done()
                });
                self.call(e, func, MULTI, !closing)
            }
            &[e] if !self.f.expr(e).kind.is_multi() => self.expr_any(e, |c, (src, _)| {
                c.emit_close(0);
                c.emit(Op::Return1 { src });
                c.done()
            }),
            _ => {
                let first = self.free as u8;
                self.expr_list(values, Want::All, move |c, n| {
                    let count = match n {
                        None => MULTI,
                        Some(n) => u8::try_from(n)
                            .ok()
                            .filter(|&n| n != MULTI)
                            .ok_or_else(|| c.error("too many returns (limit is 255)"))?,
                    };
                    c.emit_close(0);
                    c.emit(Op::Return { first, count });
                    c.done()
                })
            }
        }
    }
}
