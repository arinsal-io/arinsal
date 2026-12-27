//! Refusals of the system calls that map memory, for the tests of the segment allocator.
//!
//! The test binary defines `mmap`, `mremap` and `munmap` itself, so every call the allocators
//! make comes here, and goes on to the system unless a test asked for refusals on its thread.

use std::cell::Cell;
use std::ffi::{c_int, c_void};

thread_local! {
    /// Of 256 calls of `mmap`, `mremap` and `munmap` on this thread, how many are refused.
    static REFUSED: Cell<[u8; 3]> = const { Cell::new([0; 3]) };
    static RANDOM: Cell<u64> = const { Cell::new(0x9e37_79b9_7f4a_7c15) };
}

/// Runs `test` on scheduler 1 with these numbers of refused calls out of 256, of `mmap`, `mremap`
/// and `munmap`, for the calls that scheduler makes.
pub(crate) fn refuse(of_256: [u8; 3], test: impl FnOnce()) {
    arinsal_vm::nif_test_support::run_on_scheduler(1, move || REFUSED.set(of_256));
    test();
    arinsal_vm::nif_test_support::run_on_scheduler(1, || REFUSED.set([0; 3]));
}

/// Whether this call is refused, with `ENOMEM` as the system would.
fn refused(call: usize) -> bool {
    let of_256 = REFUSED.get()[call];
    if of_256 == 0 {
        return false;
    }
    // xorshift64
    let mut x = RANDOM.get();
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    RANDOM.set(x);
    if (x >> 32) as u8 >= of_256 {
        return false;
    }
    nix::errno::Errno::ENOMEM.set();
    true
}

/// The system call itself: the result, or -1 with `errno` set.
fn system(call: libc::c_long, args: [usize; 6]) -> isize {
    let [a, b, c, d, e, f] = args;
    // SAFETY: only the three calls below come here, each with the arguments its caller gave to
    // the function of the C library that it stands for.
    unsafe { libc::syscall(call, a, b, c, d, e, f) as isize }
}

/// `mmap(2)`.
#[unsafe(no_mangle)]
extern "C" fn mmap(
    addr: *mut c_void,
    len: usize,
    prot: c_int,
    flags: c_int,
    fd: c_int,
    offset: libc::off_t,
) -> *mut c_void {
    if refused(0) {
        return libc::MAP_FAILED;
    }
    let args = [
        addr as usize,
        len,
        prot as usize,
        flags as usize,
        fd as usize,
        offset as usize,
    ];
    system(libc::SYS_mmap, args) as *mut c_void
}

/// `mremap(2)` without a new address (`MREMAP_FIXED` is not used by the allocators).
#[unsafe(no_mangle)]
extern "C" fn mremap(addr: *mut c_void, len: usize, new_len: usize, flags: c_int) -> *mut c_void {
    assert_eq!(flags & libc::MREMAP_FIXED, 0);
    if refused(1) {
        return libc::MAP_FAILED;
    }
    system(
        libc::SYS_mremap,
        [addr as usize, len, new_len, flags as usize, 0, 0],
    ) as *mut c_void
}

/// `munmap(2)`.
#[unsafe(no_mangle)]
extern "C" fn munmap(addr: *mut c_void, len: usize) -> c_int {
    if refused(2) {
        return -1;
    }
    system(libc::SYS_munmap, [addr as usize, len, 0, 0, 0, 0]) as c_int
}
