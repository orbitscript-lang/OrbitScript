use std::any::Any;
use std::cell::{Cell, RefCell};

/// How many syntax tree nodes drop inside each other before the rest is put off.
const MAX_NESTED: u32 = 32;

thread_local! {
    /// How many [`drop_nested`] calls are running.
    static NESTED: Cell<u32> = const { Cell::new(0) };
    static PUT_OFF: RefCell<Vec<Box<dyn Any>>> = const { RefCell::new(Vec::new()) };
}

/// Drops what `slot` holds and leaves `empty` there, for the `Drop` of a syntax tree node that
/// other nodes nest in.
///
/// Dropping a tree is a recursion the compiler writes, which a deeply nested program would
/// overflow the native stack with. So nodes deep inside the one being dropped are put off, and
/// the outermost call drops them one after the other.
pub fn drop_nested<T: 'static>(slot: &mut T, empty: T) {
    let node = std::mem::replace(slot, empty);
    let depth = NESTED.get();
    if depth == MAX_NESTED {
        PUT_OFF.with_borrow_mut(|nodes| nodes.push(Box::new(node)));
        return;
    }
    NESTED.set(depth + 1);
    drop(node);
    if depth == 0 {
        while let Some(node) = PUT_OFF.with_borrow_mut(Vec::pop) {
            drop(node);
        }
    }
    NESTED.set(depth);
}
