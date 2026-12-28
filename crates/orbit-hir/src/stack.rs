//! A limit on the native stack compiling a program takes.

/// The lowest address the native stack may reach while a program is parsed, lowered and
/// compiled.
///
/// Those passes recurse as deep as the program nests, so a deeply nested program could overflow
/// the stack of the thread compiling it. The parsers' `max_depth` counts levels, which is enough
/// on a stack of a known, ample size. On a small one what matters is the bytes the levels take,
/// which differ by construct, target and optimisation, so each pass compares the stack pointer
/// with this floor at every level and reports an error once it is past.
///
/// The floor needs some 16 KiB of stack left below it: a pass runs on past the floor until its
/// next check, and then makes the error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StackFloor(usize);

impl StackFloor {
    /// No limit: only the parsers' `max_depth` bounds the nesting.
    pub const NONE: StackFloor = StackFloor(0);

    /// The stack may grow down to the address `addr`. (It grows down on every target we build
    /// for.)
    pub fn at(addr: usize) -> StackFloor {
        StackFloor(addr)
    }

    /// Whether the stack is past the floor now. Inlined, as it runs at every node of a program.
    #[inline(always)]
    pub fn reached(self) -> bool {
        let here = 0u8;
        (std::hint::black_box(&here) as *const u8 as usize) < self.0
    }
}
