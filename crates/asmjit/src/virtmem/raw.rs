//! Port of erts/emulator/asmjit/core/virtmem.cpp, OTP-29.1.1.

use crate::ExecError;

#[cfg(target_os = "linux")]
mod file;
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
mod mach;

// Port of erts/emulator/asmjit/core/virtmem.h (VirtMem::DualMapping), OTP-29.1.1.
#[repr(C)]
pub(crate) struct DualMapping {
    pub(crate) rx: *mut u8,
    pub(crate) rw: *mut u8,
}

/// Maps `size` bytes of RWX memory. `rx_hint` is null (erts) or, for a block of tier-2 region
/// code, the address the caller would like the mapping at: a hint the kernel may ignore.
// Port of erts/emulator/asmjit/core/virtmem.cpp (alloc), OTP-29.1.1.
pub(crate) fn alloc(size: usize, rx_hint: *mut u8) -> Result<DualMapping, ExecError> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let map_jit = libc::MAP_JIT;
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    let map_jit = mach::map_jit_flag();
    #[cfg(not(target_os = "macos"))]
    let map_jit = 0;
    let rx = map_memory(
        rx_hint,
        size,
        libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
        libc::MAP_PRIVATE | libc::MAP_ANON | map_jit,
        -1,
    )?;
    Ok(DualMapping { rx, rw: rx })
}

/// Maps the two aliases of `size` bytes, the RX one at `rx_hint` as [`alloc`] does.
// Port of erts/emulator/asmjit/core/virtmem.cpp (alloc_dual_mapping), OTP-29.1.1.
pub(crate) fn alloc_dual_mapping(size: usize, rx_hint: *mut u8) -> Result<DualMapping, ExecError> {
    #[cfg(target_os = "linux")]
    return file::alloc_dual_mapping_using_file(size, rx_hint);
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    return mach::alloc_dual_mapping_using_mach_vm_remap(size, rx_hint);
    #[cfg(not(any(target_os = "linux", all(target_os = "macos", target_arch = "x86_64"))))]
    {
        let _ = (size, rx_hint);
        Err(ExecError::UnsupportedTarget)
    }
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (unmap_dual_mapping, release), OTP-29.1.1.
pub(crate) fn release(mapping: &DualMapping, size: usize) {
    unmap_memory(mapping.rx, size);
    if mapping.rw != mapping.rx {
        unmap_memory(mapping.rw, size);
    }
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (map_memory, unmap_memory), OTP-29.1.1.
fn map_memory(
    hint: *mut u8,
    size: usize,
    protection: i32,
    flags: i32,
    fd: i32,
) -> Result<*mut u8, ExecError> {
    // SAFETY: without MAP_FIXED the kernel selects a new mapping and takes `hint` (null in
    // erts) only as a hint, never replacing a live mapping. fd is either live or -1 for
    // MAP_ANON.
    let address = unsafe { libc::mmap(hint.cast(), size, protection, flags, fd, 0) };
    if address == libc::MAP_FAILED {
        Err(ExecError::MappingFailed(std::io::Error::last_os_error()))
    } else {
        Ok(address.cast())
    }
}

/// Maps the first `size` bytes of `file` readable and executable and leaves them mapped: the
/// executable file mapping `perf record` stores, by which `perf inject --jit` finds a dump file.
/// `Err` is the `errno`.
// Port of erts/emulator/beam/jit/beam_jit_metadata.cpp:343-363 (JitPerfDump::init), OTP-29.1.1.
pub fn map_file_executable(file: &std::fs::File, size: usize) -> Result<(), i32> {
    use std::os::fd::AsRawFd;
    let protection = libc::PROT_READ | libc::PROT_EXEC;
    let fd = file.as_raw_fd();
    match map_memory(
        std::ptr::null_mut(),
        size,
        protection,
        libc::MAP_PRIVATE,
        fd,
    ) {
        Ok(_) => Ok(()),
        Err(ExecError::MappingFailed(error)) => Err(error.raw_os_error().unwrap_or_default()),
        Err(_) => unreachable!("map_memory fails with an errno"),
    }
}

fn unmap_memory(address: *mut u8, size: usize) {
    // SAFETY: the caller owns this live mapping and passes its original length.
    unsafe { libc::munmap(address.cast(), size) };
}

/// Drops the pages of a dual-mapped span's writable alias, `[rw, rw+size)`, from the process: the
/// code stays in the memory file, where `rx` maps it, and the next write maps its page again. A
/// span mapped once is its own only copy and stays.
// Beyond erts, which keeps both aliases resident (docs/runtime/resident-memory.md).
pub fn discard_writable_alias(rx: *const u8, rw: *mut u8, size: usize) {
    if rx == rw.cast_const() {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: sysconf only reads a constant.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        let start = rw.addr() & !(page - 1);
        let len = (rw.addr() + size).next_multiple_of(page) - start;
        // SAFETY: the pages belong to the live shared file mapping behind `rw`, for which
        // MADV_DONTNEED unmaps pages without changing their contents, also those a writer of a
        // neighbouring span is using.
        let res = unsafe { libc::madvise(rw.with_addr(start).cast(), len, libc::MADV_DONTNEED) };
        debug_assert_eq!(res, 0);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = size;
}

/// Changes per-thread MAP_JIT access on Apple Silicon.
// Port of erts/emulator/asmjit/core/virtmem.cpp (protect_jit_memory), OTP-29.1.1.
pub fn protect_jit_memory(read_execute: bool) {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        // SAFETY: the declaration matches libSystem.
        unsafe extern "C" {
            fn pthread_jit_write_protect_np(enabled: libc::c_int);
        }
        // SAFETY: this changes only the calling thread's access to MAP_JIT pages.
        unsafe { pthread_jit_write_protect_np(i32::from(read_execute)) };
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    let _ = read_execute;
}

#[cfg(any(target_os = "linux", all(target_os = "macos", target_arch = "x86_64")))]
// Port of erts/emulator/asmjit/core/virtmem.cpp (get_kernel_version), OTP-29.1.1.
fn kernel_version() -> (u32, u32) {
    let mut name = core::mem::MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: uname initializes the complete structure on success.
    if unsafe { libc::uname(name.as_mut_ptr()) } != 0 {
        return (0, 0);
    }
    // SAFETY: uname succeeded and release is a NUL-terminated string inside name.
    let release = unsafe { core::ffi::CStr::from_ptr((*name.as_ptr()).release.as_ptr()) };
    let mut parts = release.to_bytes().split(|byte| !byte.is_ascii_digit());
    let mut part = || {
        parts.next().map_or(0, |digits| {
            digits
                .iter()
                .fold(0_u32, |value, digit| value * 10 + u32::from(digit - b'0'))
        })
    };
    (part(), part())
}
