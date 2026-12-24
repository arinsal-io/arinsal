//! Port of erts/emulator/sys/common/erl_mmap.c (struct ErtsMemMapper_, erts_mtx_lock(&mm->mtx),
//! os_mmap, os_munmap, os_mmap_aligned, os_mremap, os_reserve_physical, os_unreserve_physical,
//! os_mmap_virtual) and erl_mmap.h (erts_mem_discard), OTP-29.1.1.

mod free_segments;
pub(crate) use free_segments::{Descriptor, FreeSegMap, Order};

use crate::ethread::{ErtsMtx, EthrMutexGuard};
use crate::mmap::{ErtsMemMapperFixed, ErtsMemMapperLocked};
use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// `struct ErtsMemMapper_`. The fields `erts_mmap_init` sets once and every caller then reads
/// without the lock (`reserve_physical`, `unreserve_physical`, `supercarrier`, `no_os_mmap`,
/// `sa.bot`, `sua.top`, `desc.reserved`, `size.supercarrier.total`) are `fixed`; the fields
/// touched under `mtx` are `locked`; `size.os.used`, which erts updates outside the lock, is
/// `os_used`.
pub struct ErtsMemMapper {
    mtx: ErtsMtx,
    is_init: AtomicBool,
    fixed: UnsafeCell<ErtsMemMapperFixed>,
    locked: UnsafeCell<ErtsMemMapperLocked>,
    /// `mm->size.os.used`.
    pub(crate) os_used: AtomicUsize,
}

// SAFETY: `locked` is reached only through `ErtsMemMapperGuard` (under `mtx`); `fixed` is
// written only by `init_fixed`, once, during the single-threaded `erts_alloc_init`
// (`erts_mseg_init`), before any other thread maps memory, and only read afterwards.
unsafe impl Sync for ErtsMemMapper {}

impl ErtsMemMapper {
    /// The zero-initialised C global, before `erts_mmap_init`: no supercarrier, OS mappings.
    pub(crate) const fn new() -> Self {
        Self {
            mtx: ErtsMtx::new(),
            is_init: AtomicBool::new(false),
            fixed: UnsafeCell::new(ErtsMemMapperFixed::ZERO),
            locked: UnsafeCell::new(ErtsMemMapperLocked::ZERO),
            os_used: AtomicUsize::new(0),
        }
    }

    /// The fields fixed by `erts_mmap_init`.
    #[inline]
    pub(crate) fn fixed(&self) -> &ErtsMemMapperFixed {
        // SAFETY: `fixed` is only written by `init_fixed` during single-threaded boot; no
        // reference into it is held across that write (see `unsafe impl Sync`).
        unsafe { &*self.fixed.get() }
    }

    /// `erts_mmap_init`'s stores into `mm`. Runs once per mapper, in `erts_mseg_init`.
    pub(crate) fn init_fixed(
        &'static self,
        fixed: ErtsMemMapperFixed,
        locked: ErtsMemMapperLocked,
    ) {
        assert!(
            !self.is_init.swap(true, Ordering::Relaxed),
            "erts_mmap_init ran twice"
        );
        let mut guard = self.lock();
        *guard = locked;
        // SAFETY: the first and only call (checked above), from the single-threaded
        // `erts_alloc_init`: no other thread reads `fixed` yet.
        unsafe { *self.fixed.get() = fixed };
        drop(guard);
    }

    /// `erts_mtx_lock(&mm->mtx)`; dropping the guard is `erts_mtx_unlock(&mm->mtx)`.
    #[inline]
    pub(crate) fn lock(&'static self) -> ErtsMemMapperGuard {
        let lock = Pin::static_ref(&self.mtx).lock();
        ErtsMemMapperGuard {
            _lock: lock,
            locked: &self.locked,
        }
    }
}

/// The fields of `ErtsMemMapper` while `mm->mtx` is held.
pub(crate) struct ErtsMemMapperGuard {
    _lock: EthrMutexGuard<'static>,
    locked: &'static UnsafeCell<ErtsMemMapperLocked>,
}

impl Deref for ErtsMemMapperGuard {
    type Target = ErtsMemMapperLocked;

    fn deref(&self) -> &ErtsMemMapperLocked {
        // SAFETY: `mm->mtx` is held for the guard's lifetime and the guard is the only path to
        // `locked`.
        unsafe { &*self.locked.get() }
    }
}

impl DerefMut for ErtsMemMapperGuard {
    fn deref_mut(&mut self) -> &mut ErtsMemMapperLocked {
        // SAFETY: as in `deref`; `&mut self` makes the borrow exclusive.
        unsafe { &mut *self.locked.get() }
    }
}

#[cfg(target_os = "freebsd")]
const NORESERVE: libc::c_int = 0;
#[cfg(not(target_os = "freebsd"))]
const NORESERVE: libc::c_int = libc::MAP_NORESERVE;

/// `ERTS_MMAP_FLAGS`.
const ERTS_MMAP_FLAGS: libc::c_int = libc::MAP_PRIVATE | libc::MAP_ANON;
/// `ERTS_MMAP_PROT`.
const ERTS_MMAP_PROT: libc::c_int = libc::PROT_READ | libc::PROT_WRITE;

/// Every address of a mapping fits in this many bits. A `persistent_term` bucket keeps the
/// address of a literal below 16 bits of its key's hash (crates/pterm/src/raw.rs), and
/// `literal_alloc` has no memory but the mappings made here.
///
/// The kernels keep to it unless a mapping is asked for at a higher address, which no caller here
/// does: Linux on x86-64 with 5-level paging returns addresses below 2^47
/// (Documentation/arch/x86/x86_64/5level-paging.rst), on arm64 with 52-bit addresses below 2^48
/// (Documentation/arch/arm64/memory.rst), and macOS ends the user address space at 2^47 on both
/// (`MACH_VM_MAX_ADDRESS`).
const ADDRESS_BITS: u32 = 48;

/// The start of the `size` bytes that `mmap` or `mremap` returned, 0 on failure.
fn obtained(res: *mut libc::c_void, size: usize) -> usize {
    if res == libc::MAP_FAILED {
        return 0;
    }
    if !fits_address_bits(res as usize, size) {
        eprintln!("erts_mmap: the system returned memory above the {ADDRESS_BITS}-bit range");
        std::process::abort();
    }
    res as usize
}

fn fits_address_bits(start: usize, size: usize) -> bool {
    start
        .checked_add(size)
        .is_some_and(|end| end <= 1 << ADDRESS_BITS)
}

/// `os_mmap`: a fresh anonymous read-write mapping of `size` bytes near `hint`, 0 on failure.
pub(crate) fn os_mmap(hint: usize, size: usize) -> usize {
    // SAFETY: a non-fixed anonymous mapping; the kernel picks a free range (`hint` is advisory).
    let res = unsafe {
        libc::mmap(
            hint as *mut libc::c_void,
            size,
            ERTS_MMAP_PROT,
            ERTS_MMAP_FLAGS,
            -1,
            0,
        )
    };
    obtained(res, size)
}

/// `os_munmap`. Callers pass a range the mapper owns (from `os_mmap`/`os_mmap_aligned`/
/// `os_mremap`, released by its last user).
pub(crate) fn os_munmap(ptr: usize, size: usize) {
    // SAFETY: by the caller contract the range is a mapping (or the unused part of one) owned by
    // the mapper that no one references any more.
    let res = unsafe { libc::munmap(ptr as *mut libc::c_void, size) };
    debug_assert_eq!(res, 0);
}

/// `os_mmap_aligned`: like `os_mmap`, but the start is a multiple of `alignment` (a power-of-2
/// multiple of the page size).
pub(crate) fn os_mmap_aligned(size: usize, alignment: usize) -> usize {
    let result = os_mmap(0, size);
    if result == 0 {
        return 0;
    }
    if result & (alignment - 1) == 0 {
        return result;
    }
    os_munmap(result, size);
    let result = os_mmap(0, size + alignment);
    if result == 0 {
        return 0;
    }
    let diff = ((result + alignment - 1) & !(alignment - 1)) - result;
    if diff != 0 {
        os_munmap(result, diff);
    }
    let result = result + diff;
    os_munmap(result + size, alignment - diff);
    result
}

/// `os_mremap` (`MREMAP_MAYMOVE`), 0 on failure.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) fn os_mremap(ptr: usize, old_size: usize, new_size: usize) -> usize {
    // SAFETY: `ptr`/`old_size` is an OS mapping the caller owns; on success the kernel moves it
    // to the returned address, preserving the contents.
    let res = unsafe {
        libc::mremap(
            ptr as *mut libc::c_void,
            old_size,
            new_size,
            libc::MREMAP_MAYMOVE,
        )
    };
    obtained(res, new_size)
}

/// `os_reserve_physical`: commit `[ptr, ptr+size)` of the supercarrier's virtual range.
pub(crate) fn os_reserve_physical(ptr: usize, size: usize) -> bool {
    // SAFETY: the range lies in a supercarrier reservation, unused by anyone (the mapper holds
    // `mm->mtx` and hands it out only after this returns).
    let res = unsafe {
        libc::mmap(
            ptr as *mut libc::c_void,
            size,
            ERTS_MMAP_PROT,
            ERTS_MMAP_FLAGS | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    res != libc::MAP_FAILED
}

/// `os_unreserve_physical`: return `[ptr, ptr+size)` of the supercarrier to virtual-only.
pub(crate) fn os_unreserve_physical(ptr: usize, size: usize) {
    // SAFETY: the range lies in a supercarrier reservation and its last user released it.
    let res = unsafe {
        libc::mmap(
            ptr as *mut libc::c_void,
            size,
            libc::PROT_NONE,
            ERTS_MMAP_FLAGS | NORESERVE | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    if res == libc::MAP_FAILED {
        // erts_exit(ERTS_ABORT_EXIT, "Failed to unreserve memory")
        eprintln!("Failed to unreserve memory");
        std::process::abort();
    }
}

/// `os_mmap_virtual`: reserve address space without physical memory, 0 on failure.
pub(crate) fn os_mmap_virtual(ptr: usize, size: usize) -> usize {
    // SAFETY: a non-fixed `PROT_NONE` reservation; `ptr` is advisory.
    let res = unsafe {
        libc::mmap(
            ptr as *mut libc::c_void,
            size,
            libc::PROT_NONE,
            ERTS_MMAP_FLAGS | NORESERVE,
            -1,
            0,
        )
    };
    obtained(res, size)
}

/// Zeroes the private block `[ptr, ptr+size)` of a carrier with fresh zero pages under its whole
/// pages, which take no memory until they are written; false when the kernel refuses them.
// Beyond erts, whose tables write their zeros (docs/runtime/resident-memory.md).
pub(crate) fn zero_block(ptr: usize, size: usize) -> bool {
    let page = crate::raw::page_size();
    let first = ptr.next_multiple_of(page).min(ptr + size);
    let last = ((ptr + size) & !(page - 1)).max(first);
    // SAFETY: both ranges lie in the caller's block, which no one else refers to yet.
    unsafe {
        std::ptr::write_bytes(ptr as *mut u8, 0, first - ptr);
        std::ptr::write_bytes(last as *mut u8, 0, ptr + size - last);
    }
    if first == last {
        return true;
    }
    // SAFETY: carriers are private anonymous read-write memory, so the new mapping only replaces
    // the contents of pages that lie wholly in the caller's block.
    let res = unsafe {
        libc::mmap(
            first as *mut libc::c_void,
            last - first,
            ERTS_MMAP_PROT,
            ERTS_MMAP_FLAGS | libc::MAP_FIXED,
            -1,
            0,
        )
    };
    res != libc::MAP_FAILED
}

/// `madvise(start, sz, MADV_HUGEPAGE)` of `erts_mmap_init` (`HAVE_LINUX_THP`).
#[cfg(target_os = "linux")]
pub(crate) fn madvise_hugepage(start: usize, size: usize) -> bool {
    // SAFETY: advice only, on the supercarrier mapping just created.
    unsafe { libc::madvise(start as *mut libc::c_void, size, libc::MADV_HUGEPAGE) == 0 }
}

/// `sys_memcpy(new_ptr, ptr, size)` of `remap_move`.
pub(crate) fn sys_memcpy(dst: usize, src: usize, size: usize) {
    // SAFETY: `remap_move` copies between two distinct live mappings it owns, each at least
    // `size` bytes.
    unsafe { std::ptr::copy_nonoverlapping(src as *const u8, dst as *mut u8, size) };
}

/// `erts_mem_discard` (erl_mmap.h): `madvise(ptr, size, erts_madvise_discard_advice)`.
pub(crate) fn erts_mem_discard(ptr: usize, size: usize, advice: libc::c_int) {
    // SAFETY: advice only, on whole pages inside a free block of a live carrier.
    unsafe { libc::madvise(ptr as *mut libc::c_void, size, advice) };
}

/// Gives the pages `[ptr, ptr + size)` back at once: they read as zero, or as before when the
/// system keeps them (macOS until memory runs short; locked pages).
// Beyond erts, whose `erts_mem_discard` frees the pages when memory runs short
// (docs/runtime/resident-memory.md).
pub(crate) fn discard_pages(ptr: usize, size: usize) {
    let advice = if cfg!(target_os = "linux") {
        libc::MADV_DONTNEED
    } else {
        libc::MADV_FREE
    };
    erts_mem_discard(ptr, size, advice);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirty(pages: usize) -> (usize, &'static mut [u8]) {
        let size = pages * crate::raw::page_size();
        let start = os_mmap(0, size);
        assert_ne!(start, 0);
        // SAFETY: a fresh private mapping of `size` bytes that is never unmapped.
        let bytes = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, size) };
        bytes.fill(0xa5);
        (start, bytes)
    }

    #[test]
    fn a_mapping_ends_below_the_address_limit() {
        let limit = 1 << ADDRESS_BITS;
        assert!(fits_address_bits(limit - 4096, 4096));
        assert!(!fits_address_bits(limit - 4096, 4097));
        assert!(!fits_address_bits(limit, 4096));
        assert!(!fits_address_bits(usize::MAX - 4095, 4096));
    }

    /// The kernel gives a mapping above the limit to one who asks for it there, if it has such
    /// addresses at all; without a hint it does not.
    #[test]
    fn a_mapping_without_a_hint_is_below_the_limit() {
        for _ in 0..64 {
            let start = os_mmap_virtual(0, 1 << 30);
            assert!(start != 0 && fits_address_bits(start, 1 << 30));
        }
    }

    /// Blocks that hold whole pages, only parts of pages, and exactly one page.
    #[test]
    fn zero_block_clears_the_block_and_nothing_around_it() {
        let page = crate::raw::page_size();
        for (from, to) in [
            (40, 3 * page + 24),
            (page, 3 * page),
            (page + 8, 2 * page),
            (8, 72),
            (page - 8, page + 8),
            (page - 8, 2 * page + 8),
        ] {
            let (start, bytes) = dirty(4);
            assert!(zero_block(start + from, to - from));
            assert!(bytes[..from].iter().all(|&b| b == 0xa5), "{from}..{to}");
            assert!(bytes[from..to].iter().all(|&b| b == 0), "{from}..{to}");
            assert!(bytes[to..].iter().all(|&b| b == 0xa5), "{from}..{to}");
            bytes[from..to].fill(1);
        }
    }
}
