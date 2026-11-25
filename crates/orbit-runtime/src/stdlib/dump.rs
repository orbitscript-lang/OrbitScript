//! `string.dump`: a Lua function as a binary chunk in our own format
//! (`orbit_bytecode::format`), which `load` reads back after verifying it.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use crate::object::{Gc, HashSeed, LuaHeap, Proto, Value};
use crate::stack::{Buffer, LibraryRow, Stack, StackResult, library_row};
use crate::vm::op::{CaptureSource, Constant, UnlinkedChunk, UnlinkedProto, format};
use orbit_macros::native;

pub(crate) const FUNCTIONS: &[LibraryRow] = &[library_row::<dump>()];

#[native(crate = crate, name = "string.dump")]
fn dump(s: &mut Stack<'_>) -> StackResult<Buffer> {
    let Some(root) = s.lua_function_proto(1) else {
        return Err(s.arg_error(1, "Lua function expected"));
    };
    let strip = s.to_boolean(2);
    let chunk = unlink(s.heap(), root);
    let seed = HashSeed::of(s.heap());
    Ok(Buffer(format::encode_with(&chunk, strip, seed)))
}

/// Rebuild the plain-data chunk whose main function is `root`. Prototypes
/// are numbered breadth-first, so children come after their parents.
pub(crate) fn unlink(heap: &LuaHeap, root: Gc<Proto>) -> UnlinkedChunk {
    let name: Box<str> = heap.get(root).chunk.as_ref().into();
    let mut protos = Vec::new();
    // One copy of each string's bytes however many constants use it, so a
    // dump costs no more memory than the function it copies.
    let mut strings: HashMap<Gc<crate::object::LuaStr>, Arc<[u8]>, HashSeed> =
        HashMap::with_hasher(HashSeed::of(heap));
    let mut queue = VecDeque::from([root]);
    while let Some(p) = queue.pop_front() {
        let p = heap.get(p);
        let code = &p.code;
        let first_child = protos.len() + queue.len() + 1;
        let children = (0..p.children.len())
            .map(|i| (first_child + i) as u32)
            .collect();
        queue.extend(p.children.iter().copied());
        protos.push(UnlinkedProto {
            name: p.name.clone(),
            line_defined: p.line_defined,
            last_line: p.last_line,
            nparams: code.nparams,
            is_vararg: code.is_vararg,
            nregs: code.nregs,
            ncells: code.ncells,
            ncaches: code.caches.len() as u16,
            code: code.code.to_vec(),
            consts: code
                .consts
                .iter()
                .map(|&k| match k {
                    Value::Int(i) => Constant::Int(i),
                    Value::Float(f) => Constant::Float(f),
                    Value::Str(s) => Constant::Str(Arc::clone(
                        strings
                            .entry(s)
                            .or_insert_with(|| heap.get(s).as_bytes().into()),
                    )),
                    _ => unreachable!("constants are numbers and strings"),
                })
                .collect(),
            children,
            captures: p.captures.to_vec(),
            self_capture: p.self_capture,
            debug: (*p.debug).clone(),
        });
    }
    // The dumped function becomes a main function, and its captures' old
    // sources mean nothing without its parent. Loading gives the first
    // capture the environment and every other one a fresh cell, so none
    // may say `Env`.
    let main = &mut protos[0];
    // Its own closure no longer lives in any capture once loaded.
    main.self_capture = None;
    main.captures = (0..main.captures.len())
        .map(|i| CaptureSource::Capture(i as u8))
        .collect();
    let source = heap.get(root).source.as_ref().into();
    UnlinkedChunk {
        name,
        source,
        protos,
    }
}
