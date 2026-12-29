//! The binary chunk format `string.dump` writes and `load` reads.
//!
//! ```text
//! "\x1bOrbit"   signature (its first byte is how `load` tells binary from text)
//! u8            format version, bumped whenever the encoding or the
//!               instruction set changes
//! u8            flags; bit 0: debug information stripped
//! ...           the chunk name, then each prototype in order
//! u32           FNV-1a checksum of every byte before it, little-endian
//! ```
//!
//! Unsigned integers are LEB128 varints, signed ones zig-zag varints, floats
//! their IEEE bits in 8 little-endian bytes, byte strings a length and the
//! bytes. Each [`Op`] is a tag byte and its operands. A string constant
//! equal to one written earlier in the chunk refers back to it. Nothing
//! depends on the host's word size or byte order.
//!
//! The checksum catches a damaged chunk (any single changed byte) before it
//! is loaded. Decoding checks only that the bytes spell an
//! [`UnlinkedChunk`]; whether that chunk is safe to run is
//! [`crate::verify`]'s job.

use core::fmt;
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::sync::Arc;

use crate::{
    CaptureSource, Constant, DebugInfo, FunctionName, LocalInfo, LocalSlot, Op, OperandOrigin,
    Origin, UnlinkedChunk, UnlinkedProto,
};

/// The first bytes of every binary chunk.
pub const SIGNATURE: &[u8] = b"\x1bOrbit";

/// The format version this build reads and writes.
pub const VERSION: u8 = 5;

const FLAG_STRIPPED: u8 = 1;

/// Why bytes don't decode as a chunk. The first three are the reference
/// interpreter's phrases, which `load` puts in `bad binary format (...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatError {
    /// The bytes don't start with [`SIGNATURE`].
    NotBinary,
    /// The bytes end before the chunk does.
    Truncated,
    /// Another format version.
    VersionMismatch,
    /// Something no encoder writes: an unknown tag, an out-of-range number,
    /// bytes after the end, a checksum that doesn't match.
    Malformed(&'static str),
}

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            FormatError::NotBinary => f.write_str("not a binary chunk"),
            FormatError::Truncated => f.write_str("truncated chunk"),
            FormatError::VersionMismatch => f.write_str("version mismatch"),
            FormatError::Malformed(what) => write!(f, "malformed chunk: {what}"),
        }
    }
}

type Result<T> = core::result::Result<T, FormatError>;

/// Encode `chunk`. With `strip`, debug information is left out and the
/// chunk is named `?`, as the reference names a stripped chunk.
pub fn encode(chunk: &UnlinkedChunk, strip: bool) -> Vec<u8> {
    encode_with(chunk, strip, RandomState::new())
}

/// [`encode`], finding repeated strings with this hasher rather than one
/// with random keys from `std`. Scripts pick the strings, so give it a seed
/// they can't know. The bytes written don't depend on it.
pub fn encode_with<S: BuildHasher + Clone>(
    chunk: &UnlinkedChunk,
    strip: bool,
    hasher: S,
) -> Vec<u8> {
    let mut w = Writer(Vec::new());
    w.0.extend_from_slice(SIGNATURE);
    w.0.push(VERSION);
    w.0.push(if strip { FLAG_STRIPPED } else { 0 });
    w.bytes(if strip { b"?" } else { chunk.name.as_bytes() });
    w.bytes(if strip { b"=?" } else { &chunk.source });
    w.uint(chunk.protos.len() as u64);
    let mut strings = Written {
        by_address: HashMap::with_hasher(hasher.clone()),
        by_content: HashMap::with_hasher(hasher),
    };
    for p in &chunk.protos {
        proto(&mut w, p, strip, &mut strings);
    }
    let sum = checksum(&w.0);
    w.0.extend_from_slice(&sum.to_le_bytes());
    w.0
}

/// 32-bit FNV-1a. Each step is a bijection of the state, so changing any
/// one byte changes the result.
fn checksum(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5, |h: u32, &b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
}

/// Decode a chunk [`encode`] wrote.
pub fn decode(bytes: &[u8]) -> Result<UnlinkedChunk> {
    // Too short to hold the signature is a truncated chunk, as in the
    // reference; a different signature isn't one of ours.
    if bytes.len() < SIGNATURE.len() {
        return Err(FormatError::Truncated);
    }
    if !bytes.starts_with(SIGNATURE) {
        return Err(FormatError::NotBinary);
    }
    let mut r = Reader {
        bytes,
        at: SIGNATURE.len(),
        strings: Vec::new(),
    };
    if r.byte()? != VERSION {
        return Err(FormatError::VersionMismatch);
    }
    if r.byte()? & !FLAG_STRIPPED != 0 {
        return Err(FormatError::Malformed("unknown flags"));
    }
    let name = String::from_utf8(r.bytes()?.into_vec())
        .map_err(|_| FormatError::Malformed("chunk name"))?
        .into_boxed_str();
    let source = r.bytes()?;
    let protos = r.list(read_proto)?;
    let end = r.at;
    let mut sum = [0; 4];
    for b in &mut sum {
        *b = r.byte()?;
    }
    if r.at != bytes.len() {
        return Err(FormatError::Malformed("bytes after the chunk"));
    }
    if u32::from_le_bytes(sum) != checksum(&bytes[..end]) {
        return Err(FormatError::Malformed("checksum mismatch"));
    }
    Ok(UnlinkedChunk {
        name,
        source,
        protos,
    })
}

struct Writer(Vec<u8>);

// The varint and operand helpers are kept out of line: `put_op` and `get_op` call them for
// every operand of every instruction, and inlined they cost binary size for little speed.
impl Writer {
    #[inline(never)]
    fn uint(&mut self, mut v: u64) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                self.0.push(b);
                return;
            }
            self.0.push(b | 0x80);
        }
    }

    #[inline(never)]
    fn int(&mut self, v: i64) {
        self.uint(((v << 1) ^ (v >> 63)) as u64);
    }

    fn bytes(&mut self, b: &[u8]) {
        self.uint(b.len() as u64);
        self.0.extend_from_slice(b);
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
    /// The string constants read so far, for back-references, which share
    /// them rather than copying.
    strings: Vec<Arc<[u8]>>,
}

impl Reader<'_> {
    #[inline(never)]
    fn byte(&mut self) -> Result<u8> {
        let b = *self.bytes.get(self.at).ok_or(FormatError::Truncated)?;
        self.at += 1;
        Ok(b)
    }

    #[inline(never)]
    fn uint(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.byte()?;
            let bits = u64::from(b & 0x7f);
            if shift == 63 && bits > 1 {
                return Err(FormatError::Malformed("varint overflow"));
            }
            v |= bits << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(FormatError::Malformed("varint overflow"))
    }

    #[inline(never)]
    fn int(&mut self) -> Result<i64> {
        let u = self.uint()?;
        Ok((u >> 1) as i64 ^ -((u & 1) as i64))
    }

    /// An element count. Every element takes at least one byte, so a count
    /// past the end of the input is a truncated chunk; this also keeps a
    /// corrupt count from reserving a huge allocation.
    #[inline(never)]
    fn count(&mut self) -> Result<usize> {
        let n = self.uint()?;
        if n > (self.bytes.len() - self.at) as u64 {
            return Err(FormatError::Truncated);
        }
        Ok(n as usize)
    }

    #[inline(never)]
    fn bytes(&mut self) -> Result<Box<[u8]>> {
        let n = self.count()?;
        let b = &self.bytes[self.at..self.at + n];
        self.at += n;
        Ok(b.into())
    }

    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Result<T>) -> Result<Vec<T>> {
        let n = self.count()?;
        let mut v = Vec::with_capacity(n);
        for _ in 0..n {
            v.push(item(self)?);
        }
        Ok(v)
    }
}

/// An operand type and its encoding.
trait Field: Sized {
    fn put(self, w: &mut Writer);
    fn get(r: &mut Reader<'_>) -> Result<Self>;
}

impl Field for u8 {
    fn put(self, w: &mut Writer) {
        w.0.push(self);
    }
    fn get(r: &mut Reader<'_>) -> Result<Self> {
        r.byte()
    }
}

impl Field for bool {
    fn put(self, w: &mut Writer) {
        w.0.push(self as u8);
    }
    fn get(r: &mut Reader<'_>) -> Result<Self> {
        match r.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(FormatError::Malformed("boolean")),
        }
    }
}

macro_rules! unsigned_field {
    ($($t:ty),*) => {$(
        impl Field for $t {
            fn put(self, w: &mut Writer) {
                w.uint(self.into());
            }
            #[inline(never)]
            fn get(r: &mut Reader<'_>) -> Result<Self> {
                <$t>::try_from(r.uint()?).map_err(|_| FormatError::Malformed("operand out of range"))
            }
        }
    )*};
}

macro_rules! signed_field {
    ($($t:ty),*) => {$(
        impl Field for $t {
            fn put(self, w: &mut Writer) {
                w.int(self.into());
            }
            #[inline(never)]
            fn get(r: &mut Reader<'_>) -> Result<Self> {
                <$t>::try_from(r.int()?).map_err(|_| FormatError::Malformed("operand out of range"))
            }
        }
    )*};
}

unsigned_field!(u16, u32);
signed_field!(i8, i16, i32);

/// The instruction encoding: one tag per [`Op`] variant and its operands in
/// order. The matches it generates are exhaustive, so a new instruction
/// doesn't compile until it has a row here. Changing a row means bumping
/// [`VERSION`].
macro_rules! op_table {
    ($($tag:literal $name:ident $({ $($f:ident),* })?;)*) => {
        fn put_op(w: &mut Writer, op: Op) {
            match op {
                $(Op::$name $({ $($f),* })? => {
                    w.0.push($tag);
                    $($(Field::put($f, w);)*)?
                })*
            }
        }

        fn get_op(r: &mut Reader<'_>) -> Result<Op> {
            let op = match r.byte()? {
                $($tag => Op::$name $({ $($f: Field::get(r)?),* })?,)*
                _ => return Err(FormatError::Malformed("unknown instruction")),
            };
            // Only the VM makes native stubs. In a chunk, at any verification
            // level or none, it would call any native by number, whatever
            // the script was given.
            if let Op::NativeEntry { .. } = op {
                return Err(FormatError::Malformed("VM-internal instruction"));
            }
            Ok(op)
        }
    };
}

op_table! {
    0 Move { dst, src };
    1 LoadNil { dst, count };
    2 LoadBool { dst, value };
    3 LoadInt { dst, value };
    4 LoadConst { dst, k };
    5 CellNew { cell, src };
    6 CellGet { dst, cell };
    7 CellSet { cell, src };
    8 CapGet { dst, cap };
    9 CapSet { cap, src };
    10 CapSelf { dst };
    11 GetGlobal { dst, name, ic };
    12 SetGlobal { src, name, ic };
    13 NewTable { dst, array_hint, hash_hint };
    14 GetField { dst, obj, key, ic };
    15 SetField { obj, key, src, ic };
    16 GetIndex { dst, obj, key };
    17 SetIndex { obj, key, src };
    18 GetIndexInt { dst, obj, key };
    19 SetIndexInt { obj, key, src };
    20 SetList { table, first, count, start };
    21 SelfCall { dst, obj, key, ic };
    22 Add { dst, a, b };
    23 Sub { dst, a, b };
    24 Mul { dst, a, b };
    25 Div { dst, a, b };
    26 IDiv { dst, a, b };
    27 Mod { dst, a, b };
    28 Pow { dst, a, b };
    29 AddInt { dst, a, imm };
    30 Neg { dst, src };
    31 Not { dst, src };
    32 Len { dst, src };
    33 Concat { dst, first, count };
    34 Jump { off };
    35 JumpIfTrue { src, off };
    36 JumpIfFalse { src, off };
    37 JumpLt { a, b, off };
    38 JumpNotLt { a, b, off };
    39 JumpLe { a, b, off };
    40 JumpNotLe { a, b, off };
    41 JumpEq { a, b, off };
    42 JumpNe { a, b, off };
    43 JumpEqInt { a, imm, want, off };
    44 JumpLtInt { a, imm, want, off };
    45 JumpLeInt { a, imm, want, off };
    46 JumpGtInt { a, imm, want, off };
    47 JumpGeInt { a, imm, want, off };
    48 Call { func, nargs, nresults };
    49 TailCall { func, nargs };
    50 Return { first, count };
    51 Return0;
    52 Return1 { src };
    53 Vararg { dst, count };
    54 ForPrep { base, exit };
    55 ForLoop { base, back };
    56 GenericCall { base, nvars };
    57 GenericLoop { base, back };
    58 Closure { dst, proto };
    59 CheckUndefined { src, name };
    60 BAnd { dst, a, b };
    61 BOr { dst, a, b };
    62 BXor { dst, a, b };
    63 Shl { dst, a, b };
    64 Shr { dst, a, b };
    65 BNot { dst, src };
    66 VarargTable { dst };
    67 VarargGet { dst, key };
    68 VarargUnpack { dst, table, count };
    69 NativeEntry { id };
    70 Tbc { reg };
    71 Close { from };
    72 SubInt { dst, a, imm };
    73 LoadConstX { dst, k };
    74 AddK { dst, a, k };
    75 SubK { dst, a, k };
    76 MulK { dst, a, k };
    77 DivK { dst, a, k };
    78 IDivK { dst, a, k };
    79 ModK { dst, a, k };
    80 PowK { dst, a, k };
    81 KAdd { dst, k, b };
    82 KSub { dst, k, b };
    83 KMul { dst, k, b };
    84 KDiv { dst, k, b };
    85 CellClear { from, count };
    86 ForPrepExclusive { base, exit };
    87 VarargLen { dst };
    88 VarargGetInt { dst, index };
    89 Cast { dst, src, ty, mode };
}

/// One instruction's encoding (for tests and fuzzing).
pub fn encode_op(op: Op) -> Vec<u8> {
    let mut w = Writer(Vec::new());
    put_op(&mut w, op);
    w.0
}

/// Decode one instruction from the start of `bytes` (for tests and fuzzing).
pub fn decode_op(bytes: &[u8]) -> Result<Op> {
    get_op(&mut Reader {
        bytes,
        at: 0,
        strings: Vec::new(),
    })
}

/// The string constants written so far, each with its position in that
/// sequence. Constants sharing one allocation are found by address first,
/// so a string referred to many times is hashed once, not once per use.
struct Written<'a, S> {
    by_address: HashMap<*const u8, u64, S>,
    by_content: HashMap<&'a [u8], u64, S>,
}

impl<'a, S: BuildHasher> Written<'a, S> {
    /// The position of a string equal to `s` written earlier, or `None`
    /// after recording `s` as the next one.
    fn find_or_add(&mut self, s: &'a Arc<[u8]>) -> Option<u64> {
        let address = s.as_ptr();
        if let Some(&i) = self.by_address.get(&address) {
            return Some(i);
        }
        let next = self.by_content.len() as u64;
        let i = *self.by_content.entry(s).or_insert(next);
        self.by_address.insert(address, i);
        (i != next).then_some(i)
    }
}

fn proto<'a, S: BuildHasher>(
    w: &mut Writer,
    p: &'a UnlinkedProto,
    strip: bool,
    strings: &mut Written<'a, S>,
) {
    match &p.name {
        FunctionName::Main => w.0.push(0),
        FunctionName::Anonymous => w.0.push(1),
        FunctionName::Global(n) => named(w, 2, n),
        FunctionName::Local(n) => named(w, 3, n),
        FunctionName::Field(n) => named(w, 4, n),
        FunctionName::Method(n) => named(w, 5, n),
    }
    w.uint(p.line_defined.into());
    w.uint(p.last_line.into());
    w.0.extend_from_slice(&[p.nparams, p.is_vararg as u8, p.nregs, p.ncells]);
    w.uint(p.ncaches.into());
    w.uint(p.code.len() as u64);
    for &op in &p.code {
        put_op(w, op);
    }
    w.uint(p.consts.len() as u64);
    for k in &p.consts {
        match k {
            Constant::Int(i) => {
                w.0.push(0);
                w.int(*i);
            }
            Constant::Float(f) => {
                w.0.push(1);
                w.0.extend_from_slice(&f.to_bits().to_le_bytes());
            }
            Constant::Str(s) => match strings.find_or_add(s) {
                Some(i) => {
                    w.0.push(3);
                    w.uint(i);
                }
                None => named(w, 2, s),
            },
        }
    }
    w.uint(p.children.len() as u64);
    for &c in &p.children {
        w.uint(c.into());
    }
    w.uint(p.captures.len() as u64);
    for c in &p.captures {
        match *c {
            CaptureSource::Cell(i) => w.0.extend_from_slice(&[0, i]),
            CaptureSource::Capture(i) => w.0.extend_from_slice(&[1, i]),
            CaptureSource::Env => w.0.push(2),
        }
    }
    put_opt(w, p.self_capture);
    let empty = DebugInfo::default();
    let d = if strip { &empty } else { &p.debug };
    w.uint(d.lines.len() as u64);
    for &(pc, line) in &d.lines {
        w.uint(pc.into());
        w.uint(line.into());
    }
    w.uint(d.locals.len() as u64);
    for l in &d.locals {
        w.bytes(&l.name);
        match l.slot {
            LocalSlot::Reg(r) => w.0.extend_from_slice(&[0, r]),
            LocalSlot::Cell(c) => w.0.extend_from_slice(&[1, c]),
        }
        w.uint(l.start_pc.into());
        w.uint(l.end_pc.into());
    }
    w.uint(d.capture_names.len() as u64);
    for n in &d.capture_names {
        w.bytes(n);
    }
    put_opt(w, d.env_debug_index);
    w.uint(d.origins.len() as u64);
    for o in &d.origins {
        w.uint(o.pc.into());
        w.0.push(o.operand);
        match &o.origin {
            Origin::Local(n) => named(w, 0, n),
            Origin::Global(n) => named(w, 1, n),
            Origin::Field(n) => named(w, 2, n),
            Origin::Upvalue(n) => named(w, 3, n),
            Origin::Method(n) => named(w, 4, n),
            Origin::Constant(n) => named(w, 5, n),
        }
    }
}

fn put_opt(w: &mut Writer, v: Option<u8>) {
    match v {
        None => w.0.push(0),
        Some(x) => w.0.extend_from_slice(&[1, x]),
    }
}

fn get_opt(r: &mut Reader<'_>) -> Result<Option<u8>> {
    match r.byte()? {
        0 => Ok(None),
        1 => Ok(Some(r.byte()?)),
        _ => Err(FormatError::Malformed("optional byte")),
    }
}

fn named(w: &mut Writer, tag: u8, bytes: &[u8]) {
    w.0.push(tag);
    w.bytes(bytes);
}

fn read_proto(r: &mut Reader<'_>) -> Result<UnlinkedProto> {
    let name = match r.byte()? {
        0 => FunctionName::Main,
        1 => FunctionName::Anonymous,
        2 => FunctionName::Global(r.bytes()?),
        3 => FunctionName::Local(r.bytes()?),
        4 => FunctionName::Field(r.bytes()?),
        5 => FunctionName::Method(r.bytes()?),
        _ => return Err(FormatError::Malformed("function name")),
    };
    let line_defined = u32::get(r)?;
    let last_line = u32::get(r)?;
    let nparams = r.byte()?;
    let is_vararg = bool::get(r)?;
    let nregs = r.byte()?;
    let ncells = r.byte()?;
    let ncaches = u16::get(r)?;
    let code = r.list(get_op)?;
    let consts = r.list(|r| {
        Ok(match r.byte()? {
            0 => Constant::Int(r.int()?),
            1 => {
                let mut b = [0; 8];
                for x in &mut b {
                    *x = r.byte()?;
                }
                Constant::Float(f64::from_bits(u64::from_le_bytes(b)))
            }
            2 => {
                let s: Arc<[u8]> = r.bytes()?.into();
                r.strings.push(Arc::clone(&s));
                Constant::Str(s)
            }
            3 => {
                let i = r.uint()?;
                let s = usize::try_from(i)
                    .ok()
                    .and_then(|i| r.strings.get(i))
                    .ok_or(FormatError::Malformed("string reference"))?;
                Constant::Str(Arc::clone(s))
            }
            _ => return Err(FormatError::Malformed("constant")),
        })
    })?;
    let children = r.list(u32::get)?;
    let captures = r.list(|r| {
        Ok(match r.byte()? {
            0 => CaptureSource::Cell(r.byte()?),
            1 => CaptureSource::Capture(r.byte()?),
            2 => CaptureSource::Env,
            _ => return Err(FormatError::Malformed("capture")),
        })
    })?;
    let self_capture = get_opt(r)?;
    let lines = r.list(|r| Ok((u32::get(r)?, u32::get(r)?)))?;
    let locals = r.list(|r| {
        let name = r.bytes()?;
        let slot = match r.byte()? {
            0 => LocalSlot::Reg(r.byte()?),
            1 => LocalSlot::Cell(r.byte()?),
            _ => return Err(FormatError::Malformed("local slot")),
        };
        Ok(LocalInfo {
            name,
            slot,
            start_pc: u32::get(r)?,
            end_pc: u32::get(r)?,
        })
    })?;
    let capture_names = r.list(Reader::bytes)?;
    let env_debug_index = get_opt(r)?;
    let origins = r.list(|r| {
        let pc = u32::get(r)?;
        let operand = r.byte()?;
        let tag = r.byte()?;
        let n = r.bytes()?;
        let origin = match tag {
            0 => Origin::Local(n),
            1 => Origin::Global(n),
            2 => Origin::Field(n),
            3 => Origin::Upvalue(n),
            4 => Origin::Method(n),
            5 => Origin::Constant(n),
            _ => return Err(FormatError::Malformed("operand origin")),
        };
        Ok(OperandOrigin {
            pc,
            operand,
            origin,
        })
    })?;
    Ok(UnlinkedProto {
        name,
        line_defined,
        last_line,
        nparams,
        is_vararg,
        nregs,
        ncells,
        ncaches,
        code,
        consts,
        children,
        captures,
        self_capture,
        debug: DebugInfo {
            lines,
            locals,
            capture_names,
            env_debug_index,
            origins,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> UnlinkedChunk {
        let s = |x: &str| -> Box<[u8]> { x.as_bytes().into() };
        let main = UnlinkedProto {
            name: FunctionName::Main,
            line_defined: 0,
            last_line: 3,
            nparams: 0,
            is_vararg: true,
            nregs: 3,
            ncells: 1,
            ncaches: 1,
            code: vec![
                Op::LoadInt {
                    dst: 0,
                    value: -70_000,
                },
                Op::CellNew { cell: 0, src: 0 },
                Op::Closure { dst: 1, proto: 0 },
                Op::GetGlobal {
                    dst: 2,
                    name: 0,
                    ic: 0,
                },
                Op::JumpLtInt {
                    a: 0,
                    imm: -3,
                    want: true,
                    off: -2,
                },
                Op::Return0,
            ],
            consts: vec![
                Constant::Str(b"print".as_slice().into()),
                Constant::Float(-0.0),
                Constant::Int(i64::MIN),
            ],
            children: vec![1],
            captures: vec![CaptureSource::Env],
            debug: DebugInfo {
                lines: vec![(0, 1), (3, 2)],
                locals: vec![LocalInfo {
                    name: s("x"),
                    slot: LocalSlot::Cell(0),
                    start_pc: 1,
                    end_pc: 6,
                }],
                capture_names: vec![s("_ENV")],
                origins: vec![OperandOrigin {
                    pc: 3,
                    operand: 0,
                    origin: Origin::Global(s("print")),
                }],
                env_debug_index: Some(0),
            },
            self_capture: None,
        };
        let child = UnlinkedProto {
            name: FunctionName::Local(s("f")),
            line_defined: 2,
            last_line: 2,
            nparams: 1,
            is_vararg: false,
            nregs: 1,
            ncells: 0,
            ncaches: 0,
            code: vec![Op::CapGet { dst: 0, cap: 0 }, Op::Return1 { src: 0 }],
            consts: vec![],
            children: vec![],
            captures: vec![CaptureSource::Cell(0)],
            debug: DebugInfo::default(),
            self_capture: Some(0),
        };
        UnlinkedChunk {
            name: "sample.lua".into(),
            source: s("@sample.lua"),
            protos: vec![main, child],
        }
    }

    #[test]
    fn round_trip() {
        let c = sample();
        let bytes = encode(&c, false);
        assert!(bytes.starts_with(SIGNATURE));
        let back = decode(&bytes).unwrap();
        // -0.0 == 0.0 under PartialEq, so compare float bits separately.
        assert_eq!(back, c);
        let Constant::Float(f) = back.protos[0].consts[1] else {
            panic!()
        };
        assert!(f.is_sign_negative());
    }

    #[test]
    fn strip_drops_debug_information() {
        let back = decode(&encode(&sample(), true)).unwrap();
        assert_eq!(&*back.name, "?");
        assert!(back.protos.iter().all(|p| p.debug == DebugInfo::default()));
        assert_eq!(back.protos[0].code, sample().protos[0].code);
    }

    #[test]
    fn errors() {
        let bytes = encode(&sample(), false);
        assert_eq!(decode(b""), Err(FormatError::Truncated));
        assert_eq!(decode(b"\x1bOr"), Err(FormatError::Truncated));
        assert_eq!(decode(b"\x1bLua"), Err(FormatError::Truncated));
        assert_eq!(decode(b"\x1bLua\x55\0"), Err(FormatError::NotBinary));
        assert_eq!(decode(b"return 1"), Err(FormatError::NotBinary));
        let mut v = bytes.clone();
        v[SIGNATURE.len()] = VERSION + 1;
        assert_eq!(decode(&v), Err(FormatError::VersionMismatch));
        for n in SIGNATURE.len()..bytes.len() {
            assert_eq!(decode(&bytes[..n]), Err(FormatError::Truncated), "{n}");
        }
        let mut v = bytes.clone();
        v.push(0);
        assert!(matches!(decode(&v), Err(FormatError::Malformed(_))));
    }

    #[test]
    fn any_changed_byte_is_an_error() {
        let bytes = encode(&sample(), false);
        for i in 0..bytes.len() {
            let mut v = bytes.clone();
            v[i] = v[i].wrapping_add(1);
            assert!(decode(&v).is_err(), "byte {i}");
        }
    }

    #[test]
    fn repeated_strings_are_written_once() {
        let mut c = sample();
        let s: Arc<[u8]> = b"a string written only once".as_slice().into();
        let mut p = c.protos[0].clone();
        // Once sharing the first constant's bytes, once an equal copy.
        p.consts.push(Constant::Str(Arc::clone(&s)));
        p.consts.push(Constant::Str(s.to_vec().into()));
        c.protos[0].consts.push(Constant::Str(Arc::clone(&s)));
        c.protos.push(p);
        let bytes = encode(&c, true);
        let count = bytes.windows(s.len()).filter(|w| *w == &*s).count();
        assert_eq!(count, 1);
        assert_eq!(decode(&bytes).unwrap().protos, encode_strip_round(&c));
    }

    /// A chunk of one long string and many back-references to it decodes
    /// to constants sharing that string's bytes, so decoding costs no more
    /// than the chunk's own size, and encoding it again writes them once.
    #[test]
    fn back_references_share_one_string() {
        let long = vec![b'x'; 1 << 16];
        let mut c = sample();
        let s: Arc<[u8]> = long.as_slice().into();
        c.protos[0].consts = (0..1000).map(|_| Constant::Str(Arc::clone(&s))).collect();
        let bytes = encode(&c, true);
        assert!(bytes.len() < 2 * long.len());
        let decoded = decode(&bytes).unwrap();
        let strs: Vec<&Arc<[u8]>> = decoded.protos[0]
            .consts
            .iter()
            .map(|k| match k {
                Constant::Str(s) => s,
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(strs.len(), 1000);
        assert!(strs.iter().all(|s| Arc::ptr_eq(s, strs[0])));
        assert_eq!(encode(&decoded, true), bytes);
    }

    fn encode_strip_round(c: &UnlinkedChunk) -> Vec<UnlinkedProto> {
        let mut protos = c.protos.clone();
        for p in &mut protos {
            p.debug = DebugInfo::default();
        }
        protos
    }

    #[test]
    fn huge_counts_are_truncation() {
        let mut w = Writer(Vec::new());
        w.0.extend_from_slice(SIGNATURE);
        w.0.extend_from_slice(&[VERSION, 0]);
        w.bytes(b"x");
        w.uint(u64::MAX);
        assert_eq!(decode(&w.0), Err(FormatError::Truncated));
    }
}
