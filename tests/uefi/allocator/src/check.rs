//! Checks the allocator in a running program. A program that copies the
//! allocator can leave this file out.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use uefi::Event;

use crate::BlockAllocator;
use uefi::boot::{self, EventType, MemoryType, TimerTrigger, Tpl};
use uefi::mem::memory_map::MemoryMap;

/// How often [`interrupt`] ran.
static INTERRUPTS: AtomicUsize = AtomicUsize::new(0);

/// Allocates in an event callback, which can come while the program is
/// allocating too.
extern "efiapi" fn interrupt(_: Event, _: Option<NonNull<c_void>>) {
    let n = INTERRUPTS.fetch_add(1, Ordering::Relaxed);
    let boxes: Vec<Box<usize>> = (n..n + 50).map(Box::new).collect();
    assert!(boxes.iter().enumerate().all(|(i, b)| **b == n + i));
}

/// Allocates, grows and frees blocks of many sizes while a timer's callback
/// does so too, and panics if any loses its content.
pub fn survives_interrupts() {
    // SAFETY: the callback is a plain function and stays in memory until the
    // event is closed below.
    let timer = unsafe {
        boot::create_event(
            EventType::TIMER | EventType::NOTIFY_SIGNAL,
            Tpl::CALLBACK,
            Some(interrupt),
            None,
        )
    }
    .expect("the firmware makes an event");
    let often = TimerTrigger::Periodic(Duration::from_millis(1));
    boot::set_timer(&timer, often).expect("the timer starts");

    let mut blocks: Vec<Vec<u8>> = vec![Vec::new(); 256];
    let mut n = 0usize;
    while INTERRUPTS.load(Ordering::Relaxed) < 50 {
        n += 1;
        assert!(n < 100_000_000, "the timer does not run");
        let mark = |i: usize| i as u8;
        let i = n.wrapping_mul(0x9e37_79b9) >> 7 & 0xff;
        let block = &mut blocks[i];
        assert!(block.iter().all(|b| *b == mark(i)), "block {i} changed");
        if block.len() > 4000 {
            *block = Vec::new();
        }
        block.resize(block.len() + 1 + n % 700, mark(i));
    }
    boot::close_event(timer).expect("the event closes");
}

/// Uses a lot of memory in small pieces, frees it and panics if `release`
/// doesn't give it back to the firmware.
pub fn gives_memory_back(allocator: &BlockAllocator) {
    allocator.release();
    let before = free_bytes();
    let boxes: Vec<Box<[u8; 256]>> = (0..400_000).map(|_| Box::new([1; 256])).collect();
    // Some of the 100 MB fits in blocks the program already had.
    let used = before.saturating_sub(free_bytes());
    assert!(used > 50 << 20, "only {used} bytes came from the firmware");
    drop(boxes);
    allocator.release();
    let kept = before.saturating_sub(free_bytes());
    assert!(kept < 2 << 20, "{kept} bytes were not given back");
}

/// How much memory the firmware has left.
fn free_bytes() -> u64 {
    let map = boot::memory_map(MemoryType::LOADER_DATA).expect("the firmware has a map");
    map.entries()
        .filter(|e| e.ty == MemoryType::CONVENTIONAL)
        .map(|e| e.page_count * boot::PAGE_SIZE as u64)
        .sum()
}
