//! Low-level OS virtual memory operations for Unix and Windows.
//!
//! UEFI has no virtual memory to manage: its memory map is flat, and an
//! application can neither reserve addresses without memory behind them nor
//! give part of an allocation back. There a reservation is an ordinary
//! allocation, committed from the start, and committing and decommitting do
//! nothing. Callers keep reservations small there and let them grow.

use std::ptr::NonNull;
use std::sync::OnceLock;

/// Returns the system virtual memory page size in bytes.
#[must_use]
pub fn page_size() -> usize {
    static PAGE_SIZE: OnceLock<usize> = OnceLock::new();
    *PAGE_SIZE.get_or_init(|| {
        #[cfg(unix)]
        {
            // sysconf FFI to query OS page size
            #[allow(unsafe_code)]
            let sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            if sz > 0 { sz as usize } else { 4096 }
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
            // GetSystemInfo FFI to query OS page size
            #[allow(unsafe_code)]
            unsafe {
                let mut info = std::mem::zeroed::<SYSTEM_INFO>();
                GetSystemInfo(&mut info);
                info.dwPageSize as usize
            }
        }
        // The UEFI specification's page, whatever the processor's.
        #[cfg(target_os = "uefi")]
        {
            4096
        }
    })
}

#[inline]
#[must_use]
pub fn align_up(val: usize, align: usize) -> usize {
    (val + align - 1) & !(align - 1)
}

#[inline]
#[must_use]
pub fn align_down(val: usize, align: usize) -> usize {
    val & !(align - 1)
}

/// The address `bytes` past `base`, which must lie within (or one past the
/// end of) the same reservation.
#[inline]
#[must_use]
pub fn offset(base: NonNull<u8>, bytes: usize) -> NonNull<u8> {
    NonNull::new(base.as_ptr().wrapping_add(bytes)).expect("orbit-virtmem: address overflow")
}

/// Reserves `bytes` of contiguous virtual address space with no access
/// permissions, or returns `None` if the operating system refuses, for
/// example because a process address-space limit (`ulimit -v`) would be
/// exceeded.
#[must_use]
pub fn try_reserve_address_space(bytes: usize) -> Option<NonNull<u8>> {
    assert!(bytes > 0, "cannot reserve 0 bytes");
    let bytes = align_up(bytes, page_size());

    #[cfg(unix)]
    {
        // mmap to reserve address space with PROT_NONE
        #[allow(unsafe_code)]
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                bytes,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        NonNull::new(ptr.cast::<u8>())
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Memory::{MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc};
        // VirtualAlloc to reserve address space with PAGE_NOACCESS
        #[allow(unsafe_code)]
        let ptr = unsafe { VirtualAlloc(std::ptr::null_mut(), bytes, MEM_RESERVE, PAGE_NOACCESS) };
        NonNull::new(ptr.cast::<u8>())
    }

    #[cfg(target_os = "uefi")]
    {
        let layout = reservation_layout(bytes)?;
        // `bytes` is not 0, checked above, and rounding up kept it so.
        #[allow(unsafe_code)]
        let ptr = unsafe { std::alloc::alloc(layout) };
        NonNull::new(ptr)
    }
}

/// How a reservation of `bytes` (whole pages) is allocated on UEFI.
#[cfg(target_os = "uefi")]
fn reservation_layout(bytes: usize) -> Option<std::alloc::Layout> {
    std::alloc::Layout::from_size_align(bytes, page_size()).ok()
}

/// The process's address-space limit in bytes (`RLIMIT_AS`, set by
/// `ulimit -v`), or `None` when there is none. Reserved but uncommitted
/// address space counts against this limit, unlike against physical memory.
#[must_use]
pub fn address_space_limit() -> Option<usize> {
    #[cfg(unix)]
    {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // getrlimit FFI to read the address-space limit
        #[allow(unsafe_code)]
        let res = unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut lim) };
        if res != 0 || lim.rlim_cur == libc::RLIM_INFINITY {
            return None;
        }
        Some(usize::try_from(lim.rlim_cur).unwrap_or(usize::MAX))
    }

    #[cfg(any(windows, target_os = "uefi"))]
    {
        None
    }
}

/// Commits virtual memory from `start_offset` up to `end_offset` bytes from `base`.
/// Makes the region readable and writable.
#[cfg(not(target_os = "uefi"))]
pub fn commit_pages(base: NonNull<u8>, start_offset: usize, end_offset: usize) {
    if start_offset >= end_offset {
        return;
    }
    let ps = page_size();
    let start_aligned = align_down(start_offset, ps);
    let end_aligned = align_up(end_offset, ps);
    let len = end_aligned - start_aligned;
    // pointer arithmetic within reserved range
    #[allow(unsafe_code)]
    let ptr = unsafe { base.as_ptr().add(start_aligned) };

    #[cfg(unix)]
    {
        // mprotect to commit read/write pages
        #[allow(unsafe_code)]
        let res = unsafe {
            libc::mprotect(
                ptr as *mut libc::c_void,
                len,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        if res != 0 {
            panic!("orbit-virtmem: failed to commit {len} bytes of virtual memory");
        }
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, PAGE_READWRITE, VirtualAlloc};
        // VirtualAlloc to commit pages with PAGE_READWRITE
        #[allow(unsafe_code)]
        let res = unsafe { VirtualAlloc(ptr as *mut _, len, MEM_COMMIT, PAGE_READWRITE) };
        if res.is_null() {
            panic!("orbit-virtmem: failed to commit {len} bytes of virtual memory");
        }
    }
}

/// Decommits virtual memory from `start_offset` up to `end_offset` bytes from `base`.
/// Returns physical backing pages to the operating system and resets permissions to no-access.
#[cfg(not(target_os = "uefi"))]
pub fn decommit_pages(base: NonNull<u8>, start_offset: usize, end_offset: usize) {
    if start_offset >= end_offset {
        return;
    }
    let ps = page_size();
    let start_aligned = align_up(start_offset, ps);
    let end_aligned = align_up(end_offset, ps);
    if start_aligned >= end_aligned {
        return;
    }
    let len = end_aligned - start_aligned;
    // pointer arithmetic within reserved range
    #[allow(unsafe_code)]
    let ptr = unsafe { base.as_ptr().add(start_aligned) };

    #[cfg(unix)]
    {
        // mmap MAP_FIXED with PROT_NONE to immediately decommit physical pages
        #[allow(unsafe_code)]
        unsafe {
            let res = libc::mmap(
                ptr as *mut libc::c_void,
                len,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_FIXED,
                -1,
                0,
            );
            if res == libc::MAP_FAILED {
                panic!("orbit-virtmem: failed to decommit {len} bytes of virtual memory");
            }
        }
    }

    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Memory::{MEM_DECOMMIT, VirtualFree};
        // VirtualFree to decommit pages
        #[allow(unsafe_code)]
        unsafe {
            VirtualFree(ptr as *mut _, len, MEM_DECOMMIT);
        }
    }
}

/// A reservation is readable and writable from the start on UEFI.
#[cfg(target_os = "uefi")]
pub fn commit_pages(_base: NonNull<u8>, _start_offset: usize, _end_offset: usize) {}

/// A part of an allocation can't be given back on UEFI.
#[cfg(target_os = "uefi")]
pub fn decommit_pages(_base: NonNull<u8>, _start_offset: usize, _end_offset: usize) {}

/// Moves the first `bytes` (committed) of the reservation at `old` to the
/// start of the larger reservation at `new`, without copying, leaving that
/// part of `old` unmapped: it no longer belongs to the caller, and another
/// thread's mapping can land in it straight away. Returns `false`, changing nothing, where the
/// system can't (everywhere but Linux, or when the pages aren't one
/// mapping); the caller then copies.
pub fn move_pages(old: NonNull<u8>, new: NonNull<u8>, bytes: usize) -> bool {
    let bytes = align_up(bytes, page_size());
    if bytes == 0 {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        // mremap moves the page mappings of `old` over the start of the
        // reservation at `new`, which the caller owns and has nothing in.
        #[allow(unsafe_code)]
        let res = unsafe {
            libc::mremap(
                old.as_ptr().cast(),
                bytes,
                bytes,
                libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
                new.as_ptr().cast::<libc::c_void>(),
            )
        };
        res == new.as_ptr().cast()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (old, new);
        false
    }
}

/// Releases the entire virtual address range previously reserved.
pub fn free_address_space(base: NonNull<u8>, bytes: usize) {
    #[cfg(unix)]
    {
        let bytes = align_up(bytes, page_size());
        // munmap to release reserved virtual address range
        #[allow(unsafe_code)]
        unsafe {
            libc::munmap(base.as_ptr() as *mut libc::c_void, bytes);
        }
    }

    // MEM_RELEASE frees the whole reservation and takes no size.
    #[cfg(windows)]
    {
        let _ = bytes;
        use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
        // VirtualFree to release address range
        #[allow(unsafe_code)]
        unsafe {
            VirtualFree(base.as_ptr() as *mut _, 0, MEM_RELEASE);
        }
    }

    #[cfg(target_os = "uefi")]
    {
        let layout = reservation_layout(align_up(bytes, page_size()))
            .expect("orbit-virtmem: not a reservation's size");
        // The allocation `try_reserve_address_space` made with this layout:
        // a reservation is always released whole here, as `move_pages`
        // never takes a part of one.
        #[allow(unsafe_code)]
        unsafe {
            std::alloc::dealloc(base.as_ptr(), layout);
        }
    }
}
