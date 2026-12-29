//! Compiles analysed HIR (see `docs/design/hir.md`) to the register bytecode in
//! `orbit-bytecode` (see `docs/design/vm.md#compiler`).
//!
//! The output is plain data: an [`UnlinkedChunk`] whose prototypes the VM links into its heap.
//! The compiler never touches the runtime or the GC.

mod consts;
mod disasm;
mod expr;
mod func;
mod stmt;
mod walk;

use std::collections::VecDeque;
use std::fmt;

use orbit_bytecode::{CaptureSource, UnlinkedChunk, UnlinkedProto};
use orbit_hir::{CaptureFrom, Chunk, SeededMap, StmtKind};

pub use disasm::disassemble;

/// The instruction set this compiler emits.
pub use orbit_bytecode as bytecode;

/// A limit the program exceeds (too many registers, captures or constants).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileError {
    /// The chunk name, as in `script.lua:3: ...`.
    pub chunk: Box<str>,
    pub line: u32,
    pub message: String,
}

impl fmt::Display for CompileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.chunk, self.line, self.message)
    }
}

impl std::error::Error for CompileError {}

/// Compiles every function of an analysed chunk (after `orbit_hir::analyze`).
///
/// `protos[0]` of the result is the main function, and every prototype comes after its parent.
pub fn compile(chunk: &Chunk) -> Result<UnlinkedChunk, CompileError> {
    debug_assert!(
        orbit_hir::verify(chunk).is_ok(),
        "{:?}",
        orbit_hir::verify(chunk)
    );
    let consts = consts::const_locals(chunk);
    let mut protos: Vec<Option<UnlinkedProto>> = vec![None];
    // (function, proto index, capture sources computed from the parent's cell slots and the
    // captures' constant values)
    let main_captures = chunk
        .function(Chunk::MAIN)
        .captures
        .iter()
        .map(|_| (CaptureSource::Env, None))
        .unzip();
    let mut queue = VecDeque::from([(Chunk::MAIN, 0usize, main_captures, None)]);
    while let Some((id, index, (captures, const_captures), self_local)) = queue.pop_front() {
        let const_captures: Vec<Option<consts::ConstVal>> = const_captures;
        let const_locals = &consts[id.index()];
        let out =
            func::FuncState::new(chunk, id, const_locals, &const_captures, self_local).compile()?;
        let mut proto = out.proto;
        proto.captures = captures;
        // The local each `local function` statement defines, found in one pass so a
        // function with many children compiles in linear time.
        let mut local_functions = SeededMap::with_hasher(chunk.strings.seed());
        local_functions.extend(
            chunk
                .function(id)
                .stmts
                .iter()
                .filter_map(|s| match s.kind {
                    StmtKind::LocalFunction { local, func } => Some((func, local)),
                    _ => None,
                }),
        );
        for child in out.children {
            let child_index = protos.len();
            protos.push(None);
            proto.children.push(child_index as u32);
            let sources = chunk
                .function(child)
                .captures
                .iter()
                .map(|c| match c.from {
                    CaptureFrom::ParentLocal(l) => (
                        CaptureSource::Cell(
                            out.cell_of[l.index()]
                                .expect("a captured local always has a cell slot"),
                        ),
                        const_locals[l.index()],
                    ),
                    CaptureFrom::ParentCapture(c) => {
                        (CaptureSource::Capture(c.0 as u8), const_captures[c.index()])
                    }
                    CaptureFrom::Env => (CaptureSource::Env, None),
                })
                .unzip();
            queue.push_back((
                child,
                child_index,
                sources,
                local_functions.get(&child).copied(),
            ));
        }
        protos[index] = Some(proto);
    }
    Ok(UnlinkedChunk {
        name: chunk.source.name.clone(),
        source: Box::default(),
        protos: protos
            .into_iter()
            .map(|p| p.expect("every queued prototype is compiled"))
            .collect(),
    })
}
