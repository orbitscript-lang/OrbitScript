//! Lets a UEFI program use both `std`, with an ordinary `fn main`, and the
//! `uefi` crate.
//!
//! Each wants to be the one the firmware starts. `std` learns the system
//! table and the image's handle in the entry point rustc makes for
//! `fn main`, and the `uefi` crate in the one its `#[entry]` makes; started
//! by the other's, `std`'s output, clock and files crash, and the `uefi`
//! crate panics. So this is the program's entry point instead: it gives the
//! `uefi` crate the two, then goes on to rustc's entry.
//!
//! To use it, a program
//!
//! - calls [`link`] in `main`, so that the linker keeps this crate;
//! - names the entry point in its `build.rs`:
//!   `println!("cargo:rustc-link-arg-bins=/entry:uefi_std_entry")`;
//! - leaves off the `uefi` crate's `panic_handler` and `global_allocator`
//!   features, as `std` has its own.
//!
//! It must be a crate apart from the program's: rustc takes any `efi_main`
//! declared beside `fn main` for a second entry point.
//!
//! `std::os::uefi::env` will make this unnecessary: it hands out both
//! pointers, but is not stable yet (rust-lang/rust#100499).

use std::ffi::c_void;

extern "efiapi" {
    /// The entry point rustc makes for `fn main` on UEFI targets.
    fn efi_main(image: *mut c_void, table: *mut c_void) -> usize;
}

/// The program's entry point.
///
/// # Safety
/// For the firmware to call, with the arguments the UEFI specification
/// gives an image's entry point.
#[no_mangle]
pub unsafe extern "efiapi" fn uefi_std_entry(image: *mut c_void, table: *mut c_void) -> usize {
    // SAFETY: the firmware passes a valid system table and this image's
    // handle, which is never null, and nothing else has run yet.
    unsafe {
        uefi::table::set_system_table(table.cast());
        if let Some(handle) = uefi::Handle::from_ptr(image) {
            uefi::boot::set_image_handle(handle);
        }
        efi_main(image, table)
    }
}

/// Keeps [`uefi_std_entry`] in the program.
pub fn link() {}
