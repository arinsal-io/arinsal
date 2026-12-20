//! Port of erts/emulator/beam/jit/beam_jit_main.cpp and
//! erts/emulator/asmjit/core/virtmem.cpp, OTP-29.1.1.

use super::{CodeMemory, Entry, ExecError};

#[cfg(all(unix, target_arch = "aarch64", not(target_os = "macos")))]
use std::sync::atomic::{AtomicUsize, Ordering};

// SAFETY: AsmJit's cache flush functions take a live range as its start and length on
// Apple Silicon, or start and end on Linux AArch64.
unsafe extern "C" {
    #[cfg(target_os = "macos")]
    fn sys_icache_invalidate(start: *mut libc::c_void, len: libc::size_t);
    #[cfg(all(target_arch = "aarch64", not(target_os = "macos")))]
    fn __clear_cache(start: *mut libc::c_void, end: *mut libc::c_void);
}

impl CodeMemory {
    /// Borrows the writable alias for codegen. The caller seals the code before execution.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:126-133 (codegen), OTP-29.1.1.
    pub fn writable(&mut self) -> &mut [u8] {
        super::protect_jit_memory(false);
        // SAFETY: this span exclusively owns its writable mapping and writes are enabled
        // for the current thread where the mapping uses per-thread protection.
        unsafe { core::slice::from_raw_parts_mut(self.0.rw(), self.capacity()) }
    }

    /// Copies bytes out through the writable alias, which is always readable.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp (BeamModuleAssembler::patchImport).
    pub fn read(&self, offset: usize, bytes: &mut [u8]) -> Result<(), ExecError> {
        let len = bytes.len();
        self.check_range(offset, len)?;
        // SAFETY: this span owns the checked readable range and bytes is a separate buffer.
        unsafe { core::ptr::copy_nonoverlapping(self.0.rw().add(offset), bytes.as_mut_ptr(), len) };
        Ok(())
    }

    /// Modifies a byte range through the writable alias and flushes the executable alias.
    // Port of erts/emulator/asmjit/core/virtmem.h (ProtectJitReadWriteScope), OTP-29.1.1.
    pub fn write<R>(
        &mut self,
        offset: usize,
        len: usize,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> Result<R, ExecError> {
        self.check_range(offset, len)?;
        if len == 0 {
            return Ok(f(&mut []));
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        let guard = JitWriteGuard::enter();
        // SAFETY: the live span exclusively owns this checked writable range. On Apple
        // Silicon the guard has enabled writes for this thread.
        let slice = unsafe { core::slice::from_raw_parts_mut(self.0.rw().add(offset), len) };
        let result = f(slice);
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        drop(guard);
        // SAFETY: the corresponding executable range belongs to this live span.
        unsafe { flush_instruction_cache(self.0.rx().cast_mut().add(offset), len) };
        Ok(result)
    }

    /// Flushes the instruction cache for the given executable byte range.
    pub fn flush(&self, offset: usize, len: usize) -> Result<(), ExecError> {
        self.check_range(offset, len)?;
        if len != 0 {
            // SAFETY: the checked executable range belongs to this live span.
            unsafe { flush_instruction_cache(self.0.rx().cast_mut().add(offset), len) };
        }
        Ok(())
    }

    fn check_range(&self, offset: usize, len: usize) -> Result<(), ExecError> {
        let end = offset.checked_add(len).ok_or(ExecError::InvalidSize)?;
        let capacity = self.capacity();
        if end > capacity {
            return Err(ExecError::OutOfBounds {
                offset,
                len,
                capacity,
            });
        }
        Ok(())
    }
}

impl<F: Copy> Entry<'_, F> {
    /// Materializes the generated function pointer for use while the span is live.
    ///
    /// # Safety
    /// `F` must match the generated function's ABI and signature at this entry.
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp (process_main).
    pub unsafe fn get(&self) -> F {
        let ptr = self.memory.ptr_at(self.offset);
        // SAFETY: the caller selects a function pointer type with the emitted code's ABI.
        unsafe { core::mem::transmute_copy(&ptr) }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
struct JitWriteGuard;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl JitWriteGuard {
    fn enter() -> Self {
        super::protect_jit_memory(false);
        Self
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
impl Drop for JitWriteGuard {
    fn drop(&mut self) {
        super::protect_jit_memory(true);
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
/// BeamAsm must be initialized and `address` must cover `size` live executable bytes.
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
/// Both pointers identify a live span covering `bytes`. The caller excludes other writers.
// Port of erts/emulator/beam/module.c (erts_writable_code_ptr), OTP-29.1.1.
pub unsafe fn write_code(_rx: *const u8, rw: *mut u8, bytes: &[u8]) {
    // SAFETY: the caller guarantees a live writable range and excludes concurrent writers.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), rw, bytes.len()) };
}
