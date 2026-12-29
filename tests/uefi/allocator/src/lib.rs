//! A global allocator for UEFI programs that make many small allocations,
//! as a scripting engine does.
//!
//! `std` passes every allocation on UEFI to the firmware, whose allocator is
//! made for programs that need few. This one takes pages from the firmware,
//! at least [`BLOCK`] bytes at a time, and divides them up with the
//! `dlmalloc` crate. It keeps most of what the program frees, to use again;
//! [`BlockAllocator::release`] gives the empty blocks back. A program that
//! returns to the firmware should call it last, since the firmware doesn't
//! take back a program's pages by itself.
//!
//! To use it, a program
//!
//! - sets it: `#[global_allocator] static ALLOCATOR: BlockAllocator =
//!   BlockAllocator::new();`;
//! - tells the `uefi` crate the system table before anything allocates, as
//!   the entry point in `../entry` does;
//! - as with the firmware's allocator, neither allocates nor frees after it
//!   leaves boot services.

use std::alloc::{GlobalAlloc, Layout};
use std::cell::{Cell, UnsafeCell};
use std::ptr::{self, NonNull};

use dlmalloc::Dlmalloc;
use uefi::boot::{self, AllocateType, MemoryType, PAGE_SIZE, TplGuard};

pub mod check;

/// The least to ask the firmware for.
pub const BLOCK: usize = 1 << 20;

/// See the [crate's documentation](crate).
pub struct BlockAllocator(UnsafeCell<Dlmalloc<Pages>>);

// SAFETY: a program has one thread (only one processor may use boot
// services), and `lock` keeps event callbacks out.
unsafe impl Sync for BlockAllocator {}

impl BlockAllocator {
    pub const fn new() -> BlockAllocator {
        let mut allocator = Dlmalloc::new_with_allocator(Pages {
            flags: Cell::new(0),
        });
        assert!(allocator.set_granularity(BLOCK));
        BlockAllocator(UnsafeCell::new(allocator))
    }

    /// Gives empty blocks back to the firmware. A block with anything left in
    /// it stays.
    pub fn release(&self) {
        let _lock = lock();
        // SAFETY: `lock` makes this the only reference.
        unsafe { (*self.0.get()).trim(0) };
    }
}

impl Default for BlockAllocator {
    fn default() -> BlockAllocator {
        BlockAllocator::new()
    }
}

/// Holds back event callbacks, which can interrupt the program anywhere, and
/// may allocate, until the guard is dropped. `NOTIFY` is the highest level
/// they run at, and the highest at which the firmware gives out memory.
fn lock() -> TplGuard {
    // SAFETY: code that allocates runs at `NOTIFY` or below, so this never
    // lowers the level, and it is held only for one allocator call.
    unsafe { boot::raise_tpl(boot::Tpl::NOTIFY) }
}

// SAFETY: `Dlmalloc` meets the contract of each method given pages that are
// the program's own, and `lock` makes the reference to it the only one.
unsafe impl GlobalAlloc for BlockAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _lock = lock();
        unsafe { (*self.0.get()).malloc(layout.size(), layout.align()) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let _lock = lock();
        unsafe { (*self.0.get()).free(ptr, layout.size(), layout.align()) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _lock = lock();
        unsafe { (*self.0.get()).realloc(ptr, layout.size(), layout.align(), new_size) }
    }
}

/// The firmware's pages, for `Dlmalloc`, which asks for whole [`BLOCK`]s.
struct Pages {
    /// The flags of the last block. `Dlmalloc` joins neighbouring blocks with
    /// the same flags, and could then only give them back all at once, so
    /// each gets its own.
    flags: Cell<u32>,
}

// SAFETY: the memory comes from the firmware, for this program alone, and
// goes back a whole block at a time, when `Dlmalloc` says it is unused.
unsafe impl dlmalloc::Allocator for Pages {
    fn alloc(&self, size: usize) -> (*mut u8, usize, u32) {
        let pages = size.div_ceil(PAGE_SIZE);
        match boot::allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages) {
            Ok(block) => {
                // The lowest bit has a meaning of its own.
                self.flags.set(self.flags.get().wrapping_add(2));
                (block.as_ptr(), pages * PAGE_SIZE, self.flags.get())
            }
            Err(_) => (ptr::null_mut(), 0, 0),
        }
    }

    fn remap(&self, _: *mut u8, _: usize, _: usize, _: bool) -> *mut u8 {
        ptr::null_mut()
    }

    fn free_part(&self, _: *mut u8, _: usize, _: usize) -> bool {
        false
    }

    fn free(&self, block: *mut u8, size: usize) -> bool {
        // SAFETY: see the `impl`.
        NonNull::new(block)
            .is_some_and(|b| unsafe { boot::free_pages(b, size / PAGE_SIZE) }.is_ok())
    }

    fn can_release_part(&self, _: u32) -> bool {
        true
    }

    fn allocates_zeros(&self) -> bool {
        false
    }

    fn page_size(&self) -> usize {
        PAGE_SIZE
    }
}
