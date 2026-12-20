//! Port of erts/emulator/asmjit/core/virtmem.cpp (AnonymousMemory), OTP-29.1.1.

use super::{DualMapping, ExecError, kernel_version, map_memory, unmap_memory};
use core::ffi::{CStr, c_char};
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;

#[derive(Clone, Copy)]
#[repr(u32)]
enum AnonymousMemoryStrategy {
    DevShm = 1,
    TmpDir = 2,
}

struct AnonymousMemory {
    fd: OwnedFd,
    name: Option<(AnonymousMemoryStrategy, CString)>,
}

impl AnonymousMemory {
    // Port of erts/emulator/asmjit/core/virtmem.cpp (AnonymousMemory::open), OTP-29.1.1.
    fn open(strategy: AnonymousMemoryStrategy) -> Result<Self, ExecError> {
        static MEMFD_CREATE_NOT_SUPPORTED: AtomicBool = AtomicBool::new(false);
        if !MEMFD_CREATE_NOT_SUPPORTED.load(Ordering::Relaxed) {
            // SAFETY: memfd_create receives a static C string and valid flags.
            let fd = unsafe {
                libc::syscall(
                    libc::SYS_memfd_create,
                    c"vmem".as_ptr(),
                    libc::MFD_CLOEXEC | mfd_exec_flag(),
                )
            };
            if fd >= 0 {
                // SAFETY: a successful memfd_create returned a new owned fd.
                let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
                return Ok(Self { fd, name: None });
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ENOSYS) {
                return Err(ExecError::MappingFailed(error));
            }
            MEMFD_CREATE_NOT_SUPPORTED.store(true, Ordering::Relaxed);
        }

        let stack = &raw const strategy as usize;
        for attempt in 0..100 {
            let suffix = format!("/shm-id-{:016X}", generate_random_bits(stack, attempt));
            let name = match strategy {
                AnonymousMemoryStrategy::DevShm => CString::new(suffix).expect("ASCII shm name"),
                AnonymousMemoryStrategy::TmpDir => {
                    let directory = std::env::var_os("TMPDIR").unwrap_or_else(|| "/tmp".into());
                    let mut path = directory.as_bytes().to_vec();
                    path.extend_from_slice(suffix.as_bytes());
                    CString::new(path).expect("environment and suffix contain no NUL")
                }
            };
            let fd = open_file(strategy, &name);
            if fd >= 0 {
                // SAFETY: successful open/shm_open returned a new owned fd.
                let fd = unsafe { OwnedFd::from_raw_fd(fd) };
                return Ok(Self {
                    fd,
                    name: Some((strategy, name)),
                });
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EEXIST) {
                return Err(ExecError::MappingFailed(error));
            }
        }
        Err(ExecError::MappingFailed(std::io::Error::from_raw_os_error(
            libc::EEXIST,
        )))
    }

    // Port of erts/emulator/asmjit/core/virtmem.cpp (AnonymousMemory::allocate), OTP-29.1.1.
    fn allocate(&self, size: usize) -> Result<(), ExecError> {
        // SAFETY: the fd is owned by self and the allocator's block size fits off_t.
        if unsafe { libc::ftruncate(self.fd.as_raw_fd(), size as libc::off_t) } != 0 {
            return Err(ExecError::MappingFailed(std::io::Error::last_os_error()));
        }
        Ok(())
    }
}

impl Drop for AnonymousMemory {
    // Port of erts/emulator/asmjit/core/virtmem.cpp (AnonymousMemory::~AnonymousMemory).
    fn drop(&mut self) {
        if let Some((strategy, name)) = &self.name {
            // SAFETY: name is a live, NUL-terminated name of the file this handle created.
            unsafe {
                match strategy {
                    AnonymousMemoryStrategy::DevShm => libc::shm_unlink(name.as_ptr()),
                    AnonymousMemoryStrategy::TmpDir => libc::unlink(name.as_ptr()),
                }
            };
        }
    }
}

fn open_file(strategy: AnonymousMemoryStrategy, name: &CStr) -> i32 {
    let flags = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL;
    let name: *const c_char = name.as_ptr();
    // SAFETY: the name remains NUL-terminated and available during the call, and mode is supplied.
    unsafe {
        match strategy {
            AnonymousMemoryStrategy::DevShm => {
                libc::shm_open(name, flags, libc::S_IRUSR | libc::S_IWUSR)
            }
            AnonymousMemoryStrategy::TmpDir => libc::open(name, flags, 0 as libc::mode_t),
        }
    }
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (get_mfd_exec_flag), OTP-29.1.1.
fn mfd_exec_flag() -> u32 {
    const MFD_EXEC: u32 = 0x0010;
    static MFD_EXEC_SUPPORTED: AtomicU32 = AtomicU32::new(0);
    let mut support = MFD_EXEC_SUPPORTED.load(Ordering::SeqCst);
    if support == 0 {
        support = u32::from(kernel_version() >= (6, 3)) + 1;
        MFD_EXEC_SUPPORTED.store(support, Ordering::SeqCst);
    }
    if support == 2 { MFD_EXEC } else { 0 }
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (generate_random_bits), OTP-29.1.1.
fn generate_random_bits(stack: usize, attempt: u32) -> u64 {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    #[cfg(target_arch = "x86_64")]
    // SAFETY: RDTSC is available on x86-64.
    let mix = unsafe { core::arch::x86_64::_rdtsc() };
    #[cfg(not(target_arch = "x86_64"))]
    let mix = {
        let mut time = core::mem::MaybeUninit::<libc::timeval>::uninit();
        // SAFETY: gettimeofday initializes time on success and the timezone pointer may be null.
        if unsafe { libc::gettimeofday(time.as_mut_ptr(), core::ptr::null_mut()) } == 0 {
            // SAFETY: gettimeofday succeeded and initialized the whole timeval.
            let time = unsafe { time.assume_init() };
            (time.tv_usec ^ time.tv_sec) as u64
        } else {
            1
        }
    };
    let bits = (stack as u64 & 0x1010_5050_0005_5590).wrapping_sub(mix.wrapping_mul(773_703_683));
    let bits = (bits >> 33) ^ (bits << 7) ^ (u64::from(attempt) * 87_178_291_199);
    bits.wrapping_add(
        u64::from(COUNTER.fetch_add(1, Ordering::SeqCst).wrapping_add(1)) * 10_619_863,
    )
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (get_anonymous_memory_strategy), OTP-29.1.1.
fn get_anonymous_memory_strategy() -> Result<AnonymousMemoryStrategy, ExecError> {
    static STRATEGY: AtomicU32 = AtomicU32::new(0);
    match STRATEGY.load(Ordering::SeqCst) {
        1 => Ok(AnonymousMemoryStrategy::DevShm),
        2 => Ok(AnonymousMemoryStrategy::TmpDir),
        _ => {
            let strategy = detect_anonymous_memory_strategy()?;
            STRATEGY.store(strategy as u32, Ordering::SeqCst);
            Ok(strategy)
        }
    }
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (detect_anonymous_memory_strategy), OTP-29.1.1.
fn detect_anonymous_memory_strategy() -> Result<AnonymousMemoryStrategy, ExecError> {
    let memory = AnonymousMemory::open(AnonymousMemoryStrategy::DevShm)?;
    // SAFETY: sysconf has no pointer arguments and SC_PAGESIZE is always available on Linux.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    memory.allocate(page_size)?;
    match map_memory(
        core::ptr::null_mut(),
        page_size,
        libc::PROT_READ | libc::PROT_EXEC,
        libc::MAP_SHARED,
        memory.fd.as_raw_fd(),
    ) {
        Ok(address) => {
            unmap_memory(address, page_size);
            Ok(AnonymousMemoryStrategy::DevShm)
        }
        Err(ExecError::MappingFailed(error)) if error.raw_os_error() == Some(libc::EINVAL) => {
            Ok(AnonymousMemoryStrategy::TmpDir)
        }
        Err(error) => Err(error),
    }
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (alloc_dual_mapping_using_file), OTP-29.1.1.
pub(super) fn alloc_dual_mapping_using_file(
    size: usize,
    rx_hint: *mut u8,
) -> Result<DualMapping, ExecError> {
    let strategy = get_anonymous_memory_strategy()?;
    let memory = AnonymousMemory::open(strategy)?;
    memory.allocate(size)?;
    let fd = memory.fd.as_raw_fd();
    let rx = map_memory(
        rx_hint,
        size,
        libc::PROT_READ | libc::PROT_EXEC,
        libc::MAP_SHARED,
        fd,
    )?;
    match map_memory(
        core::ptr::null_mut(),
        size,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_SHARED,
        fd,
    ) {
        Ok(rw) => Ok(DualMapping { rx, rw }),
        Err(error) => {
            unmap_memory(rx, size);
            Err(error)
        }
    }
}
