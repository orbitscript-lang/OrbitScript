//! Per-function compiler state: emission, registers, cell slots, labels, constants and debug
//! info. Expressions and statements are in `expr.rs` and `stmt.rs`.

use orbit_bytecode::{
    Const, Constant, DebugInfo, FunctionName, LocalInfo, LocalSlot, MAX_CAPTURES, MAX_CONSTS,
    MAX_REGS, Offset, Op, OperandOrigin, UnlinkedProto,
};
use orbit_hir::{
    CaptureFrom, CaptureId, Chunk, ExprId, ExprKind, FuncId, Function, LocalId, SeededMap, Span,
    StmtKind, StrId, StringPool,
};

use crate::CompileError;
use crate::consts::{self, ConstVal};
use crate::walk::Task;

pub(crate) type Result<T> = std::result::Result<T, CompileError>;

/// Where a local lives while it's in scope.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Slot {
    /// Not declared yet (or out of scope).
    Unset,
    Reg(u8),
    Cell(u8),
    /// A `<const>` local with a compile-time value; it occupies nothing at run time.
    Const(ConstVal),
}

/// A jump target inside the function being compiled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Label(usize);

#[derive(Default)]
struct LabelState {
    pos: Option<usize>,
    pending: Vec<usize>,
}

/// A constant, before a string's bytes are copied into the function's table.
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
pub(crate) enum ConstKey {
    Int(i64),
    /// A float's bits.
    Float(u64),
    Str(StrId),
}

/// Where a value was read from, for error messages. The name's bytes are only copied when an
/// instruction records it.
#[derive(Clone, Copy)]
pub(crate) enum Origin {
    Local(Name),
    Global(Name),
    Field(Name),
    Upvalue(Name),
    Method(Name),
    Constant(Name),
}

#[derive(Clone, Copy)]
pub(crate) enum Name {
    Id(StrId),
    Text(&'static str),
}

impl From<StrId> for Name {
    fn from(id: StrId) -> Name {
        Name::Id(id)
    }
}

/// The function's constant table, each value in it once.
struct ConstPool {
    list: Vec<Constant>,
    index: SeededMap<ConstKey, u32>,
}

impl ConstPool {
    /// `key`'s index, adding it if it is new; `None` when the table is full.
    fn index_of(&mut self, key: ConstKey, strings: &StringPool) -> Option<u32> {
        if let Some(&k) = self.index.get(&key) {
            return Some(k);
        }
        if self.list.len() >= MAX_CONSTS {
            return None;
        }
        let k = self.list.len() as u32;
        self.list.push(match key {
            ConstKey::Int(i) => Constant::Int(i),
            ConstKey::Float(bits) => Constant::Float(f64::from_bits(bits)),
            ConstKey::Str(s) => Constant::Str(strings.get(s).into()),
        });
        self.index.insert(key, k);
        Some(k)
    }
}

/// What the compiler tracks for one HIR `goto` label.
#[derive(Default, Clone)]
struct GotoTarget {
    /// Its jump target, made on first use.
    label: Option<Label>,
    /// Once it is placed: the to-be-closed locals open at it.
    open_tbc: Option<Vec<LocalId>>,
    /// Until it is placed: the `Close` placeholders of the gotos aimed at it, with the
    /// to-be-closed locals open at each goto.
    pending_closes: Vec<GotoClose>,
}

/// What compiling one function produces.
pub(crate) struct Compiled {
    pub proto: UnlinkedProto,
    /// Child functions, in the order of the `proto` operands of their `Closure` instructions.
    pub children: Vec<FuncId>,
    /// The cell slot each captured local was given (for the children's capture sources).
    pub cell_of: Vec<Option<u8>>,
}

pub(crate) struct FuncState<'a> {
    // What is being compiled.
    pub chunk: &'a Chunk,
    pub id: FuncId,
    pub f: &'a Function,
    /// `<const>` values of every function's locals, for folding captured constants too.
    pub const_locals: &'a [Vec<Option<ConstVal>>],
    /// The constant value of each operator expression that has one ([`consts::operators`]).
    pub folded: Vec<Option<ConstVal>>,
    /// The capture that always holds the running closure, if any (see [`self_capture`]).
    pub self_capture: Option<CaptureId>,

    // The prototype being built.
    code: Vec<Op>,
    consts: ConstPool,
    /// Inline-cache slots handed out so far.
    ncaches: u32,
    pub children: Vec<FuncId>,
    /// Each child's index in `children`.
    child_index: SeededMap<FuncId, u16>,

    // Debug info.
    /// The line instructions emitted from now on belong to.
    pub(crate) line: u32,
    /// (first pc, line) for each run of instructions on one line.
    lines: Vec<(u32, u32)>,
    /// A `CellClear` whose line is still to be set to the next instruction's.
    clear_pending: Option<usize>,
    origins: Vec<OperandOrigin>,
    debug_locals: Vec<LocalInfo>,

    // Registers.
    /// Next free register.
    pub free: usize,
    /// Registers below this belong to live locals (or loop state); above are temporaries.
    pub active: usize,
    /// The frame size: the most registers in use at once.
    nregs: usize,

    // Cell slots, for captured locals.
    /// Next free cell slot.
    free_cell: usize,
    /// The most cell slots in use at once since the innermost open scope started.
    cell_hw: usize,
    /// The most cell slots in use at once in the whole function.
    ncells: usize,

    // Locals and scopes, indexed by `LocalId`.
    pub slots: Vec<Slot>,
    /// The cell slot each captured local was given.
    cell_of: Vec<Option<u8>>,
    /// A captured local's home: the register its initial value was computed in, which
    /// stays reserved for it while it is in scope.
    pub home: Vec<Option<u8>>,
    /// Locals declared in the open scopes, with their `debug_locals` index.
    /// Hidden loop state has no `LocalId`.
    scope: Vec<(Option<LocalId>, Option<usize>)>,
    /// The open to-be-closed locals (`<close>` locals and generic-for closing values) and
    /// their registers, oldest first.
    pub tbc: Vec<(LocalId, u8)>,

    // Control flow.
    labels: Vec<LabelState>,
    /// One for each HIR label.
    goto_targets: Vec<GotoTarget>,
    /// Break targets of the enclosing loops, with how many to-be-closed locals were open
    /// when each loop started.
    pub loops: Vec<(Label, usize)>,

    // The walk (see `walk.rs`).
    /// What is left to do, the next task last.
    pub(crate) tasks: Vec<Task<'a>>,
    /// Where the value of the last expression evaluated came from.
    pub(crate) last_origin: Option<Origin>,
    /// How many values the last expression list left (`None`: only known at run time).
    pub(crate) last_count: Option<usize>,
    /// The registers of the locals the multiple assignment being compiled assigns.
    pub(crate) assigned: Vec<u8>,
}

/// A goto's `Close` placeholder (its pc) and the to-be-closed locals open at the goto.
type GotoClose = (usize, Vec<(LocalId, u8)>);

/// Saved allocation state at the start of a scope.
pub(crate) struct ScopeMark {
    scope: usize,
    free: usize,
    active: usize,
    free_cell: usize,
    cell_hw: usize,
    tbc: usize,
}

impl ScopeMark {
    /// How many to-be-closed locals were open when the scope started.
    pub fn tbc(&self) -> usize {
        self.tbc
    }
}

impl<'a> FuncState<'a> {
    /// `self_local` is the parent's local this function is bound to by a `local function`
    /// statement, if any.
    pub fn new(
        chunk: &'a Chunk,
        id: FuncId,
        const_locals: &'a [Vec<Option<ConstVal>>],
        self_local: Option<LocalId>,
    ) -> Self {
        let f = chunk.function(id);
        FuncState {
            chunk,
            id,
            f,
            const_locals,
            self_capture: self_local.and_then(|l| self_capture(chunk, id, l)),
            code: Vec::new(),
            consts: ConstPool {
                list: Vec::new(),
                index: SeededMap::with_hasher(chunk.strings.seed()),
            },
            ncaches: 0,
            children: Vec::new(),
            child_index: SeededMap::with_hasher(chunk.strings.seed()),
            line: chunk.source.line_of(f.span.start),
            lines: Vec::new(),
            clear_pending: None,
            origins: Vec::new(),
            debug_locals: Vec::new(),
            free: 0,
            active: 0,
            nregs: 0,
            free_cell: 0,
            cell_hw: 0,
            ncells: 0,
            slots: vec![Slot::Unset; f.locals.len()],
            cell_of: vec![None; f.locals.len()],
            home: vec![None; f.locals.len()],
            scope: Vec::new(),
            tbc: Vec::new(),
            labels: Vec::new(),
            goto_targets: vec![GotoTarget::default(); f.labels.len()],
            loops: Vec::new(),
            tasks: Vec::new(),
            last_origin: None,
            last_count: None,
            assigned: Vec::new(),
            folded: Vec::new(),
        }
    }

    pub fn compile(mut self) -> Result<Compiled> {
        let f = self.f;
        if f.captures.len() > MAX_CAPTURES {
            return Err(self.error("too many upvalues"));
        }
        if f.params.len() > MAX_REGS {
            return Err(self.error("too many parameters"));
        }
        for &p in &f.params {
            let r = self.alloc()?;
            self.active = self.free;
            self.declare(p, r)?;
            let local = f.local(p);
            if local.captured && local.assigned_in_closure {
                // An inner function's assignments change only the cell (see `let_`).
                self.emit(Op::LoadNil { dst: r, count: 1 });
            }
        }
        if let Some(t) = f.vararg_table {
            if !f.vararg_table_elided {
                let r = self.alloc()?;
                self.emit(Op::VarargTable { dst: r });
                self.active = self.free;
                self.declare(t, r)?;
            }
        }
        self.folded = consts::operators(f, |kind| match *kind {
            ExprKind::Local(l) => self.const_local(l),
            ExprKind::Capture(c) => self.capture_const(c),
            _ => None,
        });
        let prologue = self.code.len();
        self.tasks.push(Task::Stmts(f.body, 0));
        self.run()?;
        self.prologue_lines(prologue);
        let body = f.block(f.body);
        let ends_in_return = body
            .stmts
            .last()
            .is_some_and(|&s| matches!(f.stmt(s).kind, StmtKind::Return(_)));
        if !ends_in_return {
            // A function's final return belongs to its `end`. A main chunk
            // has none: the reference reports its last statement's last line
            // (trailing blank lines and comments don't count), or line 1.
            let line = if f.parent.is_none() {
                body.stmts.last().map_or(1, |&s| {
                    let span = f.stmt(s).span;
                    self.chunk.source.line_of(span.last_byte())
                })
            } else {
                self.last_line()
            };
            self.at_line(line);
            self.emit_close(0);
            self.emit(Op::Return0);
        }
        self.close_scope_locals(0);
        debug_assert!(
            self.labels.iter().all(|l| l.pending.is_empty()),
            "unplaced label"
        );

        // Ordered by (pc, operand), keeping the first origin recorded for each. Sorting packed
        // keys, with the push index last, shares one small `u128` sort with `orbit_hir::analyze`
        // instead of instantiating a stable sort for `OperandOrigin`.
        let mut order: Vec<u128> = self
            .origins
            .iter()
            .enumerate()
            .map(|(i, o)| (o.pc as u128) << 64 | (o.operand as u128) << 32 | i as u128)
            .collect();
        order.sort_unstable();
        order.dedup_by_key(|k| *k >> 32);
        let mut recorded: Vec<_> = std::mem::take(&mut self.origins)
            .into_iter()
            .map(Some)
            .collect();
        let origins: Vec<OperandOrigin> = order
            .iter()
            .map(|&k| recorded[k as u32 as usize].take().expect("origin"))
            .collect();
        let names = &self.chunk.strings;
        let bytes = |s: StrId| -> Box<[u8]> { names.get(s).into() };
        let name = match f.name {
            orbit_hir::FunctionName::Main => FunctionName::Main,
            orbit_hir::FunctionName::Global(s) => FunctionName::Global(bytes(s)),
            orbit_hir::FunctionName::Local(s) => FunctionName::Local(bytes(s)),
            orbit_hir::FunctionName::Field(s) => FunctionName::Field(bytes(s)),
            orbit_hir::FunctionName::Method(s) => FunctionName::Method(bytes(s)),
            orbit_hir::FunctionName::Anonymous => FunctionName::Anonymous,
        };
        let is_main = f.parent.is_none();
        let proto = UnlinkedProto {
            name,
            line_defined: if is_main {
                0
            } else {
                self.chunk.source.line_of(f.span.start)
            },
            last_line: if is_main { 0 } else { self.last_line() },
            nparams: f.params.len() as u8,
            is_vararg: f.is_vararg,
            nregs: self.nregs as u8,
            ncells: self.ncells as u8,
            ncaches: self.ncaches.min(u16::MAX as u32) as u16,
            code: self.code,
            consts: self.consts.list,
            children: Vec::new(),
            captures: Vec::new(),
            self_capture: self.self_capture.map(|c| c.index() as u8),
            debug: DebugInfo {
                lines: self.lines,
                locals: self.debug_locals,
                capture_names: f.captures.iter().map(|c| bytes(c.name)).collect(),
                env_debug_index: f.env_debug_index,
                origins,
            },
        };
        Ok(Compiled {
            proto,
            children: self.children,
            cell_of: self.cell_of,
        })
    }

    /// The instructions before `end` set up parameters (their cells, the
    /// vararg table). They belong to the first line of the body, so the
    /// header line is neither an active line nor a line event unless the
    /// body starts on it, as in the reference.
    fn prologue_lines(&mut self, end: usize) {
        if end == 0 || end >= self.code.len() {
            return;
        }
        let first_body = self
            .lines
            .iter()
            .rev()
            .find(|&&(pc, _)| pc as usize <= end)
            .map(|&(_, line)| line);
        let Some(line) = first_body else { return };
        self.lines.retain(|&(pc, _)| pc as usize > end);
        self.lines.insert(0, (0, line));
    }

    fn last_line(&self) -> u32 {
        end_line(self.chunk, self.f)
    }

    /// `local function name() ... end`. As in the reference, its instructions are on the
    /// function's last line, and the debug info shows the local only once the closure
    /// exists (never the register's previous value, or `nil` for a recursive one).
    pub fn local_function(&mut self, local: LocalId, func: FuncId) -> Result<()> {
        let r = self.alloc()?;
        self.active = self.free;
        let line = std::mem::replace(
            &mut self.line,
            end_line(self.chunk, self.chunk.function(func)),
        );
        if self.f.local(local).captured {
            // The cell must exist before the closure, which captures it to recurse.
            self.emit(Op::LoadNil { dst: r, count: 1 });
            self.declare(local, r)?;
            let Slot::Cell(cell) = self.slots[local.index()] else {
                unreachable!()
            };
            self.emit_closure(r, func)?;
            self.emit(Op::CellSet { cell, src: r });
            if let Some(&(_, Some(i))) = self.scope.last() {
                self.debug_locals[i].start_pc = self.code.len() as u32;
            }
        } else {
            self.emit_closure(r, func)?;
            self.declare(local, r)?;
        }
        self.line = line;
        Ok(())
    }

    /// Emits the `Closure` instruction for child `func`. It belongs to the
    /// function's last line, as `debug` line events in the reference
    /// report it.
    pub fn emit_closure(&mut self, dst: u8, func: FuncId) -> Result<()> {
        let proto = self.child(func)?;
        let line = std::mem::replace(
            &mut self.line,
            end_line(self.chunk, self.chunk.function(func)),
        );
        self.emit(Op::Closure { dst, proto });
        self.line = line;
        Ok(())
    }

    // ---- errors and lines ----

    // Small helpers called from many places are kept out of line (`#[inline(never)]`):
    // inlined they cost binary size for little compile speed
    // (docs/design/orbitscript-front-end.md, "Binary size").
    #[inline(never)]
    pub fn error(&self, message: &str) -> CompileError {
        CompileError {
            chunk: self.chunk.source.name.clone(),
            line: self.line,
            message: message.into(),
        }
    }

    /// The error for a function or expression that runs out of registers.
    pub fn too_many_registers(&self) -> CompileError {
        self.error("function or expression needs too many registers")
    }

    /// Instructions emitted from now on are attributed to the line of `span`.
    pub fn at(&mut self, span: Span) {
        self.line = self.chunk.source.line_of(span.start);
    }

    /// Instructions emitted from now on are attributed to the line of source offset `off`.
    pub fn at_offset(&mut self, off: u32) {
        self.line = self.chunk.source.line_of(off);
    }

    pub fn at_line(&mut self, line: u32) {
        self.line = line;
    }

    /// The pc of the next instruction.
    pub fn next_pc(&self) -> usize {
        self.code.len()
    }

    /// `e`, compiled from `from` on, is the left operand of an operator at
    /// source offset `at`. When `e` reads a global, an upvalue or a field,
    /// the instruction that reads it belongs to the operator's line: the
    /// reference reports it there in line hooks and active lines, as if
    /// the read waited for the operator.
    pub fn consumed_at(&mut self, e: ExprId, from: usize, at: u32) {
        let deferred = matches!(
            self.f.expr(e).kind,
            ExprKind::Global(_)
                | ExprKind::Capture(_)
                | ExprKind::Index { .. }
                | ExprKind::VarargIndex(_)
        );
        let Some(pc) = self.code.len().checked_sub(1) else {
            return;
        };
        if !deferred || pc < from {
            return;
        }
        let line = self.chunk.source.line_of(at);
        match self.lines.last_mut() {
            Some((start, l)) if *start as usize == pc => *l = line,
            Some(&mut (_, l)) if l == line => return,
            _ => self.lines.push((pc as u32, line)),
        }
        // Merge with the run before when the lines now agree.
        let n = self.lines.len();
        if n >= 2 && self.lines[n - 2].1 == self.lines[n - 1].1 {
            self.lines.pop();
        }
    }

    // ---- emission ----

    #[inline(never)]
    pub fn emit(&mut self, op: Op) -> usize {
        let pc = self.code.len();
        let start = self.clear_pending.take().unwrap_or(pc);
        if self
            .lines
            .last()
            .map_or(true, |&(_, line)| line != self.line)
        {
            self.lines.push((start as u32, self.line));
        }
        self.code.push(op);
        pc
    }

    /// Records where operand `operand` of the instruction at `pc` came from.
    #[inline(never)]
    pub fn origin(&mut self, pc: usize, operand: u8, origin: Option<Origin>) {
        if let Some(origin) = origin {
            self.origins.push(OperandOrigin {
                pc: pc as u32,
                operand,
                origin: self.recorded(origin),
            });
        }
    }

    fn recorded(&self, origin: Origin) -> orbit_bytecode::Origin {
        use orbit_bytecode::Origin as Recorded;
        let bytes = |name| match name {
            Name::Id(id) => self.chunk.strings.get(id).into(),
            Name::Text(text) => text.as_bytes().into(),
        };
        match origin {
            Origin::Local(n) => Recorded::Local(bytes(n)),
            Origin::Global(n) => Recorded::Global(bytes(n)),
            Origin::Field(n) => Recorded::Field(bytes(n)),
            Origin::Upvalue(n) => Recorded::Upvalue(bytes(n)),
            Origin::Method(n) => Recorded::Method(bytes(n)),
            Origin::Constant(n) => Recorded::Constant(bytes(n)),
        }
    }

    // ---- labels and jumps ----

    #[inline(never)]
    pub fn label(&mut self) -> Label {
        self.labels.push(LabelState::default());
        Label(self.labels.len() - 1)
    }

    /// The jump target for HIR label `l`.
    pub fn goto_label(&mut self, l: orbit_hir::LabelId) -> Label {
        if let Some(label) = self.goto_targets[l.index()].label {
            return label;
        }
        let label = self.label();
        self.goto_targets[l.index()].label = Some(label);
        label
    }

    /// Marks local `l`, in register `r`, to be closed when its scope ends.
    pub fn mark_tbc(&mut self, l: LocalId, r: u8) {
        let pc = self.emit(Op::Tbc { reg: r });
        // A generic `for`'s closing value has no name; lua5.5 calls it `(for state)`.
        let origin = self
            .local_origin(l)
            .or_else(|| Some(Origin::Local(Name::Text("(for state)"))));
        self.origin(pc, 0, origin);
        self.tbc.push((l, r));
    }

    /// Emits a `Close` for the to-be-closed locals past the first `depth`, if any (for an
    /// exit from their scopes).
    #[inline(never)]
    pub fn emit_close(&mut self, depth: usize) {
        if let Some(&(_, from)) = self.tbc.get(depth) {
            self.emit(Op::Close { from });
        }
    }

    /// Before a `goto` to HIR label `l`: closes the to-be-closed locals that are open here
    /// but not at the label. For a label not placed yet, emits a placeholder that
    /// [`place_goto_label`](Self::place_goto_label) fills in.
    pub fn goto_close(&mut self, l: orbit_hir::LabelId) {
        if self.tbc.is_empty() {
            return;
        }
        match &self.goto_targets[l.index()].open_tbc {
            Some(at_label) => {
                let depth = common_prefix(&self.tbc, at_label);
                self.emit_close(depth);
            }
            None => {
                let pc = self.emit(Op::Close { from: 0 });
                let open = self.tbc.clone();
                self.goto_targets[l.index()].pending_closes.push((pc, open));
            }
        }
    }

    /// Places HIR label `l` here, finishing the `Close` placeholders of the gotos before it.
    pub fn place_goto_label(&mut self, l: orbit_hir::LabelId) {
        let label = self.goto_label(l);
        self.place(label);
        let at_label: Vec<LocalId> = self.tbc.iter().map(|&(id, _)| id).collect();
        let pending = std::mem::take(&mut self.goto_targets[l.index()].pending_closes);
        for (pc, open) in pending {
            let depth = common_prefix(&open, &at_label);
            self.code[pc] = match open.get(depth) {
                Some(&(_, from)) => Op::Close { from },
                // Nothing to close: a jump to the next instruction.
                None => Op::Jump { off: 0 },
            };
        }
        self.goto_targets[l.index()].open_tbc = Some(at_label);
    }

    /// A label placed at the current position (a backward jump target).
    #[inline(never)]
    pub fn here(&mut self) -> Label {
        let l = self.label();
        self.place(l);
        l
    }

    #[inline(never)]
    pub fn place(&mut self, label: Label) {
        let pos = self.code.len();
        let state = &mut self.labels[label.0];
        debug_assert!(state.pos.is_none(), "label placed twice");
        state.pos = Some(pos);
        for pc in std::mem::take(&mut state.pending) {
            let off = pos as Offset - (pc as Offset + 1);
            set_offset(&mut self.code[pc], off);
        }
    }

    /// Emits a jump instruction (built with a placeholder offset) aimed at `label`.
    #[inline(never)]
    pub fn jump(&mut self, op: Op, label: Label) -> usize {
        let pc = self.emit(op);
        match self.labels[label.0].pos {
            Some(pos) => set_offset(&mut self.code[pc], pos as Offset - (pc as Offset + 1)),
            None => self.labels[label.0].pending.push(pc),
        }
        pc
    }

    // ---- registers ----

    /// Runs `f`, which evaluates no expression, then frees the registers it allocated.
    // Always inlined: left out of line, compiling runs about 0.1% more instructions.
    #[inline(always)]
    pub fn with_temps<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let mark = self.free;
        let r = f(self)?;
        self.free = mark;
        Ok(r)
    }

    #[inline(never)]
    pub fn alloc(&mut self) -> Result<u8> {
        let r = self.free;
        self.free += 1;
        if self.free > MAX_REGS {
            return Err(self.too_many_registers());
        }
        self.nregs = self.nregs.max(self.free);
        Ok(r as u8)
    }

    /// Makes sure the frame has room for registers up to (not including) `top`, for
    /// instructions that write beyond the allocated registers.
    #[inline(never)]
    pub fn reserve_to(&mut self, top: usize) -> Result<()> {
        if top > MAX_REGS {
            return Err(self.too_many_registers());
        }
        self.nregs = self.nregs.max(top);
        Ok(())
    }

    // ---- constants and caches ----

    /// Constant `c`'s index. Only `LoadConstX` reaches one past `Const`'s
    /// range; [`Self::short_constant`] is for the other instructions.
    #[inline(never)]
    pub fn constant(&mut self, c: ConstKey) -> Result<u32> {
        match self.consts.index_of(c, &self.chunk.strings) {
            Some(k) => Ok(k),
            None => Err(self.error("too many constants")),
        }
    }

    /// Constant `c`'s index if an instruction's `Const` operand can hold
    /// it, else `None` (the caller loads it with `LoadConstX` instead).
    #[inline(never)]
    pub fn short_constant(&mut self, c: ConstKey) -> Result<Option<Const>> {
        Ok(Const::try_from(self.constant(c)?).ok())
    }

    /// The string constant `s` as a `Const` operand, if it fits.
    #[inline(never)]
    pub fn str_key(&mut self, s: StrId) -> Result<Option<Const>> {
        self.short_constant(ConstKey::Str(s))
    }

    /// `R[dst] = c`, with whichever load instruction reaches its index.
    #[inline(never)]
    pub fn load_constant(&mut self, dst: u8, c: ConstKey) -> Result<()> {
        let k = self.constant(c)?;
        match Const::try_from(k) {
            Ok(k) => self.emit(Op::LoadConst { dst, k }),
            Err(_) => self.emit(Op::LoadConstX { dst, k }),
        };
        Ok(())
    }

    /// `R[dst] = s`, the string constant.
    #[inline(never)]
    pub fn load_str(&mut self, dst: u8, s: StrId) -> Result<()> {
        self.load_constant(dst, ConstKey::Str(s))
    }

    /// A fresh inline-cache slot. Past `u16::MAX` slots, the last one is shared (a cache miss
    /// is only slower, never wrong).
    #[inline(never)]
    pub fn cache(&mut self) -> u16 {
        self.caches(1)
    }

    /// `n` consecutive inline-cache slots; past the operand range, the last
    /// `n` (shared, so they never fill).
    pub fn caches(&mut self, n: u16) -> u16 {
        let last = u16::MAX - n;
        let ic = self.ncaches.min(last as u32) as u16;
        self.ncaches += n as u32;
        ic
    }

    pub fn child(&mut self, func: FuncId) -> Result<u16> {
        if let Some(&i) = self.child_index.get(&func) {
            return Ok(i);
        }
        let Ok(i) = u16::try_from(self.children.len()) else {
            return Err(self.error("too many functions"));
        };
        self.children.push(func);
        self.child_index.insert(func, i);
        Ok(i)
    }

    // ---- locals and scopes ----

    pub fn local_origin(&self, l: LocalId) -> Option<Origin> {
        self.f.local(l).name.map(|n| Origin::Local(n.into()))
    }

    pub fn open_scope(&mut self) -> ScopeMark {
        let mark = ScopeMark {
            scope: self.scope.len(),
            free: self.free,
            active: self.active,
            free_cell: self.free_cell,
            cell_hw: self.cell_hw,
            tbc: self.tbc.len(),
        };
        self.cell_hw = self.free_cell;
        mark
    }

    /// Ends a scope opened by [`open_scope`](Self::open_scope), closing its to-be-closed
    /// locals.
    pub fn close_scope(&mut self, mark: ScopeMark) {
        self.emit_close(mark.tbc);
        self.tbc.truncate(mark.tbc);
        self.close_scope_locals(mark.scope);
        self.free = mark.free;
        self.active = mark.active;
        self.free_cell = mark.free_cell;
        let used = self.cell_hw;
        self.cell_hw = mark.cell_hw.max(used);
        // The scope's cell slots would keep their cells, and the values in them, alive
        // until the frame ends or a later local reuses the slot. Drop them, but only
        // outside loops, where this runs once per run of the scope: a loop body's slots
        // are reused by the next iteration, and the outermost loop's exit drops them
        // (every loop statement is a scope of its own).
        if self.loops.is_empty() && used > mark.free_cell {
            // (Past 255 slots the last one keeps its cell.)
            let count = (used - mark.free_cell).min(u8::MAX as usize);
            self.emit_cell_clear(mark.free_cell as u8, count as u8);
        }
    }

    /// Emits a `CellClear`. It takes the line of the instruction after it, so it never
    /// starts a line of its own (no line event, no active line, as if it weren't there).
    fn emit_cell_clear(&mut self, from: u8, count: u8) {
        let pc = self.code.len();
        self.code.push(Op::CellClear { from, count });
        self.clear_pending.get_or_insert(pc);
    }

    fn close_scope_locals(&mut self, from: usize) {
        let end = self.code.len() as u32;
        for (l, debug) in self.scope.drain(from..) {
            if let Some(l) = l {
                self.slots[l.index()] = Slot::Unset;
            }
            if let Some(i) = debug {
                self.debug_locals[i].end_pc = end;
            }
        }
    }

    /// Brings local `l`, whose value is in register `r`, into scope. A captured local gets a
    /// fresh cell holding the value; a `<const>` with a compile-time value needs nothing.
    pub fn declare(&mut self, l: LocalId, r: u8) -> Result<()> {
        let local = self.f.local(l);
        let slot = if let Some(v) = self.const_local(l) {
            Slot::Const(v)
        } else if local.captured {
            let cell = self.free_cell;
            self.free_cell += 1;
            // `ncells` is a `u8`, so cells are numbered 0..=254.
            if self.free_cell > u8::MAX as usize {
                return Err(self.error("too many captured local variables"));
            }
            self.cell_hw = self.cell_hw.max(self.free_cell);
            self.ncells = self.ncells.max(self.free_cell);
            let cell = cell as u8;
            self.cell_of[l.index()] = Some(cell);
            self.home[l.index()] = Some(r);
            self.emit(Op::CellNew { cell, src: r });
            Slot::Cell(cell)
        } else {
            Slot::Reg(r)
        };
        self.slots[l.index()] = slot;
        self.push_scope(l, slot);
        Ok(())
    }

    /// Local `l`'s compile-time value, if it needs no register or cell for having one.
    fn const_local(&self, l: LocalId) -> Option<ConstVal> {
        self.const_locals[self.id.index()][l.index()].filter(|_| !self.f.local(l).captured)
    }

    /// Records `l` as declared in the current scope with `slot` (for scope exit and the
    /// debug info's local list).
    pub fn push_scope(&mut self, l: LocalId, slot: Slot) {
        let local_slot = match slot {
            Slot::Reg(r) => Some(LocalSlot::Reg(r)),
            Slot::Cell(c) => Some(LocalSlot::Cell(c)),
            Slot::Const(_) | Slot::Unset => None,
        };
        let debug = match (self.f.local(l).name, local_slot) {
            (Some(name), Some(slot)) => {
                self.debug_locals.push(LocalInfo {
                    name: self.chunk.strings.get(name).into(),
                    slot,
                    start_pc: self.code.len() as u32,
                    end_pc: 0,
                });
                Some(self.debug_locals.len() - 1)
            }
            _ => None,
        };
        self.scope.push((Some(l), debug));
    }

    /// Records register `r` as hidden loop state, which `debug.getlocal` reports as
    /// `(for state)`, as the reference does.
    pub fn push_loop_state(&mut self, r: u8) {
        self.debug_locals.push(LocalInfo {
            name: b"(for state)".as_slice().into(),
            slot: LocalSlot::Reg(r),
            start_pc: self.code.len() as u32,
            end_pc: 0,
        });
        self.scope.push((None, Some(self.debug_locals.len() - 1)));
    }

    /// The compile-time value of capture `c` of this function, if it resolves to a `<const>`
    /// local of an enclosing function with a constant value.
    pub fn capture_const(&self, c: orbit_hir::CaptureId) -> Option<ConstVal> {
        let mut func = self.id;
        let mut cap = c;
        loop {
            let f = self.chunk.function(func);
            let parent = f.parent?;
            match f.capture(cap).from {
                orbit_hir::CaptureFrom::ParentLocal(l) => {
                    return self.const_locals[parent.index()][l.index()];
                }
                orbit_hir::CaptureFrom::ParentCapture(pc) => {
                    func = parent;
                    cap = pc;
                }
                orbit_hir::CaptureFrom::Env => return None,
            }
        }
    }
}

fn set_offset(op: &mut Op, new: Offset) {
    match op.jump_offset_mut() {
        Some(off) => *off = new,
        None => unreachable!("not a jump: {op:?}"),
    }
}

/// The line holding the end of `f`'s source.
fn end_line(chunk: &Chunk, f: &Function) -> u32 {
    chunk.source.line_of(f.span.last_byte())
}

/// The capture of `id` that always holds `id`'s own closure: the one for `local`, which a
/// parent's `local function` statement binds `id` to, when nothing ever assigns that local.
/// The statement stores the closure in the local's cell before anything can call it, so reading
/// the capture is the same as reading the running closure, and `CapSelf` does that without
/// going through the closure's captures and the cell.
fn self_capture(chunk: &Chunk, id: FuncId, local: LocalId) -> Option<CaptureId> {
    let parent = chunk.function(chunk.function(id).parent?);
    if parent.locals[local.index()].reassigned {
        return None;
    }
    let f = chunk.function(id);
    let i = f
        .captures
        .iter()
        .position(|c| c.from == CaptureFrom::ParentLocal(local))?;
    Some(CaptureId::from_index(i))
}

/// How many of the to-be-closed locals `open` (at a goto) are also open at a label.
fn common_prefix(open: &[(LocalId, u8)], at_label: &[LocalId]) -> usize {
    open.iter()
        .zip(at_label)
        .take_while(|((a, _), b)| a == *b)
        .count()
}
