//! Port of erts/emulator/beam/jit/beam_jit_main.cpp and
//! erts/emulator/asmjit/core/virtmem.cpp, OTP-29.1.1.

use super::{CodeMemory, Entry, ExecError, JitAllocator};
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, Ordering};

#[cfg(all(unix, target_arch = "aarch64", not(target_os = "macos")))]
use std::sync::atomic::AtomicUsize;

// SAFETY: AsmJit's cache flush functions take a live range as its start and length on
// Apple Silicon, or start and end on Linux AArch64.
unsafe extern "C" {
    #[cfg(target_os = "macos")]
    fn sys_icache_invalidate(start: *mut libc::c_void, len: libc::size_t);
    #[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
    fn __clear_cache(start: *mut libc::c_void, end: *mut libc::c_void);
}

// Port of erts/emulator/beam/jit/beam_jit_main.cpp:77,313 (jit_allocator), OTP-29.1.1.
static JIT_BLOCKS: AtomicPtr<Mutex<JitAllocator>> = AtomicPtr::new(ptr::null_mut());

pub(super) fn init_allocator(allocator: JitAllocator) {
    let allocator = Box::into_raw(Box::new(Mutex::new(allocator)));
    if JIT_BLOCKS
        .compare_exchange(
            ptr::null_mut(),
            allocator,
            Ordering::Release,
            Ordering::Relaxed,
        )
        .is_err()
    {
        // SAFETY: the failed exchange left the new allocation owned by this call.
        drop(unsafe { Box::from_raw(allocator) });
        panic!("beamasm_init initializes jit_allocator once");
    }
}

pub(super) fn allocator() -> &'static Mutex<JitAllocator> {
    let allocator = JIT_BLOCKS.load(Ordering::Acquire);
    // SAFETY: a published allocator stays allocated for the life of the runtime.
    unsafe { allocator.as_ref() }.expect("beamasm_init must initialize jit_allocator")
}

// SAFETY: the owner can move the handle without moving its mapping, and the allocator
// serializes changes to block metadata and mapping lifetime.
unsafe impl Send for CodeMemory {}

// SAFETY: mutation of an owned span requires an exclusive borrow. The span's handle keeps its
// backing mapping live.
unsafe impl Sync for CodeMemory {}

impl CodeMemory {
    /// Modifies the checked byte range through the writable view and flushes the executable view.
    // Port of erts/emulator/asmjit/core/virtmem.h (ProtectJitReadWriteScope), OTP-29.1.1.
    pub fn write<R>(
        &mut self,
        offset: usize,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> Result<R, ExecError> {
        let end = offset
            .checked_add(len)
            .ok_or(ExecError::InvalidSize("write range overflow"))?;
        if end > self.capacity {
            return Err(ExecError::OutOfBounds {
                offset,
                len,
                capacity: self.capacity,
            });
        }
        if len == 0 {
            return Ok(f(&mut []));
        }
        #[cfg(target_os = "macos")]
        let guard = JitWriteGuard::enter();
        // SAFETY: the range is inside the exclusively borrowed span, and either the RW alias
        // or the active MAP_JIT write permission makes it writable.
        let slice = unsafe { core::slice::from_raw_parts_mut(self.rw.add(offset), len) };
        let result = f(slice);
        #[cfg(target_os = "macos")]
        drop(guard);
        self.flush(offset, len)?;
        Ok(result)
    }

    /// Flushes the instruction cache for the range `[offset, offset + len)`.
    // Port of erts/emulator/asmjit/core/virtmem.cpp (flush_instruction_cache), OTP-29.1.1.
    pub fn flush(&self, offset: usize, len: usize) -> Result<(), ExecError> {
        let end = offset
            .checked_add(len)
            .ok_or(ExecError::InvalidSize("flush range overflow"))?;
        if end > self.capacity {
            return Err(ExecError::OutOfBounds {
                offset,
                len,
                capacity: self.capacity,
            });
        }
        if len != 0 {
            // SAFETY: the owned span contains the checked range.
            unsafe { flush_instruction_cache(self.ptr.add(offset), len) };
        }
        Ok(())
    }

    /// Takes back a live span from [`CodeMemory::into_raw`] by its executable address.
    ///
    /// # Safety
    /// `rx` came from [`CodeMemory::into_raw`] and is taken back once.
    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator::query), OTP-29.1.1.
    pub unsafe fn from_raw(rx: *const u8) -> Result<Self, ExecError> {
        let pool = allocator();
        let allocator = pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (index, block, rw) = allocator.query(rx)?;
        Ok(Self::from_shared(pool, index, block, rx.cast_mut(), rw))
    }

    // Port of erts/emulator/asmjit/core/virtmem.cpp (unmap_dual_mapping), OTP-29.1.1.
    pub(super) fn unmap(&mut self) {
        // SAFETY: Drop passes the owned mapping rather than a subspan of a shared mapping.
        unsafe {
            libc::munmap(self.ptr.cast(), self.capacity);
            if self.rw != self.ptr {
                libc::munmap(self.rw.cast(), self.capacity);
            }
        }
    }
}

impl<F: Copy> Entry<'_, F> {
    /// Materializes the native function pointer for immediate use.
    ///
    /// # Safety
    /// `F` must be a function pointer whose signature matches the generated code. The returned
    /// pointer is usable only while the mapping is live and accessible for execution.
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp (process_main), OTP-29.1.1.
    pub unsafe fn get(&self) -> F {
        let ptr = self.memory.ptr_at(self.offset);
        // SAFETY: the caller selects a function pointer type with the emitted code's ABI.
        unsafe { core::mem::transmute_copy(&ptr) }
    }
}

/// Releases an executable span after its last reader is gone.
///
/// # Safety
/// The caller owns the span returned by `CodeMemory::into_raw` and has excluded all readers.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:581-586 (beamasm_purge_module), OTP-29.1.1.
pub unsafe fn beamasm_purge_module(
    executable_region: *const u8,
    _writable_region: *mut u8,
    _size: usize,
) {
    let mut allocator = allocator()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Ok((index, block, _)) = allocator.query(executable_region) {
        allocator.release_span(index, block.offset, block.size);
    }
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (alloc, alloc_dual_mapping), OTP-29.1.1.
pub(super) fn map_memory(
    size: usize,
    single_mapped: bool,
) -> Result<(*mut u8, *mut u8), ExecError> {
    #[cfg(not(target_os = "macos"))]
    if !single_mapped {
        return linux_dual_mapping(size);
    }
    #[cfg(target_os = "macos")]
    debug_assert!(single_mapped);
    let prot = libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC;
    let flags = libc::MAP_PRIVATE | libc::MAP_ANON;
    #[cfg(target_os = "macos")]
    let flags = flags | libc::MAP_JIT;
    // SAFETY: a new anonymous mapping is requested at any address with no backing descriptor.
    let raw = unsafe { libc::mmap(ptr::null_mut(), size, prot, flags, -1, 0) };
    if raw == libc::MAP_FAILED {
        return Err(ExecError::MmapFailed(std::io::Error::last_os_error()));
    }
    let address = raw.cast();
    Ok((address, address))
}

#[cfg(not(target_os = "macos"))]
// Port of erts/emulator/asmjit/core/virtmem.cpp (alloc_dual_mapping_using_file), OTP-29.1.1.
fn linux_dual_mapping(size: usize) -> Result<(*mut u8, *mut u8), ExecError> {
    // SAFETY: the name is NUL-terminated, mappings use only the open descriptor and its sized
    // backing object, and each successful mapping is either transferred or unmapped on error.
    unsafe {
        let name = c"vmem".as_ptr();
        let mut fd = libc::memfd_create(name, libc::MFD_CLOEXEC | libc::MFD_EXEC);
        if fd < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL) {
            fd = libc::memfd_create(name, libc::MFD_CLOEXEC);
        }
        if fd < 0 {
            return Err(ExecError::MmapFailed(std::io::Error::last_os_error()));
        }
        let mapped = (|| {
            if libc::ftruncate(fd, size as libc::off_t) != 0 {
                return Err(ExecError::MmapFailed(std::io::Error::last_os_error()));
            }
            let map = |prot| {
                let raw = libc::mmap(ptr::null_mut(), size, prot, libc::MAP_SHARED, fd, 0);
                if raw == libc::MAP_FAILED {
                    Err(ExecError::MmapFailed(std::io::Error::last_os_error()))
                } else {
                    Ok(raw.cast::<u8>())
                }
            };
            let rx = map(libc::PROT_READ | libc::PROT_EXEC)?;
            match map(libc::PROT_READ | libc::PROT_WRITE) {
                Ok(rw) => Ok((rx, rw)),
                Err(error) => {
                    libc::munmap(rx.cast(), size);
                    Err(error)
                }
            }
        })();
        // The aliases keep the backing object alive.
        libc::close(fd);
        mapped
    }
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (VirtMem::info), OTP-29.1.1.
pub(super) fn get_page_size() -> usize {
    // SAFETY: sysconf(_SC_PAGESIZE) reads the system's page size without pointer arguments.
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if size > 0 { size as usize } else { 4096 }
}

#[cfg(target_os = "macos")]
// Port of erts/emulator/asmjit/core/virtmem.cpp (protect_jit_memory), OTP-29.1.1.
pub(super) fn protect_jit_memory(read_execute: bool) {
    // SAFETY: the setting applies only to the calling thread.
    unsafe { libc::pthread_jit_write_protect_np(i32::from(read_execute)) };
}

#[cfg(target_os = "macos")]
struct JitWriteGuard;

#[cfg(target_os = "macos")]
impl JitWriteGuard {
    // Port of erts/emulator/asmjit/core/virtmem.h (ProtectJitReadWriteScope), OTP-29.1.1.
    fn enter() -> Self {
        protect_jit_memory(false);
        Self
    }
}

#[cfg(target_os = "macos")]
impl Drop for JitWriteGuard {
    fn drop(&mut self) {
        protect_jit_memory(true);
    }
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (flush_instruction_cache), OTP-29.1.1.
unsafe fn flush_instruction_cache(address: *mut u8, size: usize) {
    #[cfg(target_os = "macos")]
    // SAFETY: the caller passes a live mapped range of size bytes.
    unsafe {
        sys_icache_invalidate(address.cast(), size)
    };
    #[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
    // SAFETY: the caller passes a live mapped range of size bytes.
    unsafe {
        __clear_cache(address.cast(), address.add(size).cast())
    };
    #[cfg(all(not(target_arch = "aarch64"), not(target_os = "macos")))]
    let _ = (address, size);
}

#[cfg(all(unix, target_arch = "aarch64", not(target_os = "macos")))]
static MIN_DCACHE_LINE_SIZE: AtomicUsize = AtomicUsize::new(0);
#[cfg(all(unix, target_arch = "aarch64", not(target_os = "macos")))]
static MIN_ICACHE_LINE_SIZE: AtomicUsize = AtomicUsize::new(0);

/// Initializes cache geometry before BeamAsm publishes executable code.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:95-108 (init_cache_info), OTP-29.1.1.
pub fn init_cache_info() {
    #[cfg(all(unix, target_arch = "aarch64", not(target_os = "macos")))]
    {
        let ctr_el0: usize;
        // SAFETY: CTR_EL0 is readable from user space and this instruction only reads it.
        unsafe {
            core::arch::asm!("mrs {value}, ctr_el0", value = out(reg) ctr_el0, options(nostack, preserves_flags));
        }
        MIN_DCACHE_LINE_SIZE.store(4 << ((ctr_el0 >> 16) & 0xF), Ordering::Relaxed);
        MIN_ICACHE_LINE_SIZE.store(4 << (ctr_el0 & 0xF), Ordering::Relaxed);
    }
}

/// Flushes the instruction cache before the runtime seals loaded code.
///
/// # Safety
/// BeamAsm must be initialized and `address` must identify a live executable mapping covering
/// `size` bytes. The runtime arranges the code barrier for scheduler threads.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:450-495 (beamasm_flush_icache), OTP-29.1.1.
pub unsafe fn beamasm_flush_icache(address: *const u8, size: usize) {
    #[cfg(target_os = "macos")]
    // SAFETY: the caller passes a live mapped range of size bytes.
    unsafe {
        sys_icache_invalidate(address.cast_mut().cast(), size)
    };

    #[cfg(all(unix, target_arch = "aarch64", not(target_os = "macos")))]
    {
        use core::arch::asm;
        let start = address.addr();
        let end = start + size;
        let stride = MIN_DCACHE_LINE_SIZE.load(Ordering::Relaxed);
        for line in (start & !(stride - 1)..end).step_by(stride) {
            // SAFETY: the line covers a portion of the mapped executable range.
            unsafe {
                asm!("dc cvau, {line}", line = in(reg) line, options(nostack, preserves_flags))
            };
        }
        // SAFETY: this barrier orders the D-cache clean before I-cache invalidation.
        unsafe { asm!("dsb ish", options(nostack, preserves_flags)) };
        let stride = MIN_ICACHE_LINE_SIZE.load(Ordering::Relaxed);
        for line in (start & !(stride - 1)..end).step_by(stride) {
            // SAFETY: the line covers a portion of the mapped executable range.
            unsafe {
                asm!("ic ivau, {line}", line = in(reg) line, options(nostack, preserves_flags))
            };
        }
        // SAFETY: invalidate must complete before schedulers issue their instruction barriers.
        unsafe { asm!("dsb ish", options(nostack, preserves_flags)) };
    }

    #[cfg(all(not(target_arch = "aarch64"), not(target_os = "macos")))]
    let _ = (address, size);
}

/// Writes bytes through the writable alias of unsealed loaded code.
///
/// # Safety
/// `rx` and `rw` are the two views of a live span of at least `bytes.len()` bytes.
/// The caller holds the code modification or load permission, excluding other writers.
// Port of erts/emulator/beam/module.c:177-201 (erts_writable_code_ptr), OTP-29.1.1.
pub unsafe fn write_code(_rx: *const u8, rw: *mut u8, bytes: &[u8]) {
    // SAFETY: the caller guarantees a live writable range and excludes concurrent writers.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), rw, bytes.len()) };
}
