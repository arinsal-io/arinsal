//! Port of erts/emulator/beam/jit/beam_jit_main.cpp and
//! erts/emulator/asmjit/core/virtmem.cpp, OTP-29.1.1.

use super::{CodeMemory, DualMapping, ExecError, JitAllocator};
#[cfg(target_os = "linux")]
use rustix::fd::OwnedFd;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use rustix::mm::{MapFlags, ProtFlags};
#[cfg(target_os = "linux")]
use rustix::{io::Errno, param::page_size, shm};
use std::ptr;
use std::sync::Mutex;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicU8;
use std::sync::atomic::{AtomicPtr, Ordering};

// Port of erts/emulator/beam/jit/beam_jit_main.cpp:77,313 (jit_allocator), OTP-29.1.1.
static ALLOCATOR: AtomicPtr<Mutex<JitAllocator>> = AtomicPtr::new(ptr::null_mut());

pub(super) fn init_allocator(allocator: JitAllocator) {
    let allocator = Box::into_raw(Box::new(Mutex::new(allocator)));
    if ALLOCATOR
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
    let allocator = ALLOCATOR.load(Ordering::Acquire);
    // SAFETY: a published allocator stays allocated for the life of the runtime.
    unsafe { allocator.as_ref() }.expect("beamasm_init must initialize jit_allocator")
}

// SAFETY: the allocator owns the aliases until the block is released under its mutex.
unsafe impl Send for DualMapping {}

// SAFETY: moving the handle moves ownership of the live span whose aliases stay mapped.
unsafe impl Send for CodeMemory {}

// SAFETY: writes to the owned span require an exclusive borrow.
unsafe impl Sync for CodeMemory {}

impl CodeMemory {
    /// Borrows bytes of the owned span through its writable alias.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:126 (span.rw), OTP-29.1.1.
    pub fn writable(&mut self, offset: usize, len: usize) -> Result<&mut [u8], ExecError> {
        let end = offset.checked_add(len).ok_or(ExecError::InvalidSize)?;
        if end > self.capacity {
            return Err(ExecError::OutOfBounds {
                offset,
                len,
                capacity: self.capacity,
            });
        }
        // SAFETY: the mapping is initialized and writable for the lifetime of the live span.
        // The span is borrowed exclusively and the checked range is inside its mapping.
        Ok(unsafe { core::slice::from_raw_parts_mut(self.rw.add(offset), len) })
    }

    /// Copies bytes out of the span through the RW alias (the patch sites' placeholders the
    /// loader `ASSERT`s before patching).
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp (BeamModuleAssembler::patchImport),
    // OTP-29.1.1.
    pub fn read(&self, offset: usize, bytes: &mut [u8]) -> Result<(), ExecError> {
        let end = offset
            .checked_add(bytes.len())
            .ok_or(ExecError::InvalidSize)?;
        if end > self.capacity {
            return Err(ExecError::OutOfBounds {
                offset,
                len: bytes.len(),
                capacity: self.capacity,
            });
        }
        if !bytes.is_empty() {
            // SAFETY: this live span owns the checked range of the readable RW alias.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    self.rw.add(offset),
                    bytes.as_mut_ptr(),
                    bytes.len(),
                );
            }
        }
        Ok(())
    }

    /// Takes back a live span from [`CodeMemory::into_raw`] by its executable address.
    ///
    /// # Safety
    /// `rx` came from [`CodeMemory::into_raw`] and is taken back once.
    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator::query), OTP-29.1.1.
    pub unsafe fn from_raw(rx: *const u8) -> Result<Self, ExecError> {
        let allocator = allocator()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (rw, capacity) = allocator.query(rx)?;
        Ok(Self {
            rx: rx.cast_mut(),
            rw,
            capacity,
        })
    }

    /// Returns the address at `offset` as a function pointer.
    ///
    /// # Safety
    /// The caller must choose the emitted function ABI and signature and use a valid entry offset.
    // Port of erts/emulator/beam/jit/beam_jit_main.cpp (process_main), OTP-29.1.1.
    pub unsafe fn entry<F: Copy>(&self, offset: usize) -> F {
        assert!(
            offset < self.capacity,
            "entry offset exceeds executable span"
        );
        assert_eq!(core::mem::size_of::<F>(), core::mem::size_of::<*const ()>());
        let address = self.rx.wrapping_add(offset);
        // SAFETY: the caller guarantees that the code at this address matches F.
        unsafe { core::mem::transmute_copy(&address) }
    }
}

impl Drop for CodeMemory {
    fn drop(&mut self) {
        release(self.rx);
    }
}

/// Releases the span that owns the executable address.
///
/// # Safety
/// The caller owns the span returned by `CodeMemory::into_raw` and has excluded all readers.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:581-586 (beamasm_purge_module), OTP-29.1.1.
pub unsafe fn beamasm_purge_module(
    executable_region: *const u8,
    _writable_region: *mut u8,
    _size: usize,
) {
    release(executable_region.cast_mut());
}

// Port of erts/emulator/beam/jit/beam_jit_main.cpp:585 (jit_allocator->release), OTP-29.1.1.
fn release(rx: *mut u8) {
    let mut allocator = allocator()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = allocator.release(rx);
}

#[cfg(target_os = "linux")]
// Port of erts/emulator/asmjit/core/virtmem.cpp (alloc), OTP-29.1.1.
pub(super) fn linux_single_mapping(size: usize) -> Result<DualMapping, ExecError> {
    let rx = anonymous_mapping(size, ProtFlags::READ | ProtFlags::WRITE | ProtFlags::EXEC)?;
    Ok(DualMapping { rx, rw: rx, size })
}

#[cfg(target_os = "linux")]
// Port of erts/emulator/asmjit/core/virtmem.cpp:1087-1113 (alloc_dual_mapping_using_file), OTP-29.1.1.
pub(super) fn linux_dual_mapping(size: usize) -> Result<DualMapping, ExecError> {
    let fd = super::anonymous_fd(size)?;
    let rx = map_fd(&fd, size, ProtFlags::READ | ProtFlags::EXEC)?;
    let rw = match map_fd(&fd, size, ProtFlags::READ | ProtFlags::WRITE) {
        Ok(rw) => rw,
        Err(error) => {
            unmap_aliases(rx, ptr::null_mut(), size);
            return Err(error);
        }
    };
    Ok(DualMapping { rx, rw, size })
}

#[cfg(target_os = "linux")]
static SHM_PREFERS_TMP: AtomicU8 = AtomicU8::new(0);

#[cfg(target_os = "linux")]
// Port of erts/emulator/asmjit/core/virtmem.cpp (get_anonymous_memory_strategy), OTP-29.1.1.
pub(super) fn shm_prefers_tmp() -> Result<bool, ExecError> {
    match SHM_PREFERS_TMP.load(Ordering::Relaxed) {
        1 => return Ok(false),
        2 => return Ok(true),
        _ => {}
    }
    let page_size = page_size();
    let (fd, name, is_tmp) = super::open_anonymous_file(false)?;
    if is_tmp {
        let _ = rustix::fs::unlink(name.as_str());
    } else {
        let _ = shm::unlink(name.as_str());
    }
    super::resize_fd(&fd, page_size)?;
    let map_result = map_fd(&fd, page_size, ProtFlags::READ | ProtFlags::EXEC);
    drop(fd);
    let prefer_tmp = match map_result {
        Ok(pointer) => {
            unmap_aliases(pointer, ptr::null_mut(), page_size);
            false
        }
        Err(ExecError::MappingFailed(error))
            if error.raw_os_error() == Some(Errno::INVAL.raw_os_error()) =>
        {
            true
        }
        Err(error) => return Err(error),
    };
    SHM_PREFERS_TMP.store(if prefer_tmp { 2 } else { 1 }, Ordering::Relaxed);
    Ok(prefer_tmp)
}

#[cfg(target_os = "linux")]
// Port of erts/emulator/asmjit/core/virtmem.cpp (map_memory), OTP-29.1.1.
fn map_fd(fd: &OwnedFd, size: usize, protection: ProtFlags) -> Result<*mut u8, ExecError> {
    // SAFETY: the descriptor is open and offset zero and size describe its shared backing object.
    unsafe { rustix::mm::mmap(ptr::null_mut(), size, protection, MapFlags::SHARED, fd, 0) }
        .map(|pointer| pointer.cast())
        .map_err(|error| ExecError::MappingFailed(error.into()))
}

impl Drop for DualMapping {
    fn drop(&mut self) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if !self.rx.is_null() {
            unmap_aliases(self.rx, self.rw, self.size);
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
// Port of erts/emulator/asmjit/core/virtmem.cpp (unmap_dual_mapping), OTP-29.1.1.
fn unmap_aliases(rx: *mut u8, rw: *mut u8, size: usize) {
    unmap_alias(rx, size);
    if !rw.is_null() && rw != rx {
        unmap_alias(rw, size);
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
// Port of erts/emulator/asmjit/core/virtmem.cpp (unmap_memory), OTP-29.1.1.
fn unmap_alias(address: *mut u8, size: usize) {
    // SAFETY: the caller passes a live alias and its mapped size and owns the mapping.
    unsafe {
        let _ = rustix::mm::munmap(address.cast(), size);
    }
}

#[cfg(target_os = "macos")]
// SAFETY: these declarations match the Mach VM ABI used by AsmJit.
unsafe extern "C" {
    static mut mach_task_self_: u32;
    fn mach_vm_remap(
        target_task: u32,
        target_address: *mut u64,
        size: u64,
        mask: u64,
        flags: i32,
        source_task: u32,
        source_address: u64,
        copy: i32,
        current_protection: *mut i32,
        maximum_protection: *mut i32,
        inheritance: u32,
    ) -> i32;
    fn vm_protect(task: u32, address: u64, size: u64, set_maximum: i32, protection: i32) -> i32;
}

#[cfg(target_os = "macos")]
// Port of erts/emulator/asmjit/core/virtmem.cpp (alloc), OTP-29.1.1.
pub(super) fn macos_x86_single_mapping(size: usize) -> Result<DualMapping, ExecError> {
    let rx = anonymous_mapping(size, ProtFlags::READ | ProtFlags::WRITE | ProtFlags::EXEC)?;
    Ok(DualMapping { rx, rw: rx, size })
}

#[cfg(target_os = "macos")]
// Port of erts/emulator/asmjit/core/virtmem.cpp:999-1083 (alloc_dual_mapping_using_mach_vm_remap),
// OTP-29.1.1.
pub(super) fn macos_x86_dual_mapping(size: usize) -> Result<DualMapping, ExecError> {
    const VM_PROT_READ: i32 = 1;
    const VM_PROT_WRITE: i32 = 2;
    const VM_PROT_EXECUTE: i32 = 4;
    const VM_FLAGS_ANYWHERE: i32 = 1;
    const VM_FLAGS_RANDOM_ADDR: i32 = 0x0008;
    const VM_INHERIT_DEFAULT: u32 = 0;

    let rx = anonymous_mapping(size, ProtFlags::READ | ProtFlags::WRITE)?;
    // SAFETY: `mach_task_self_` is the current Mach task port exported by libSystem.
    let task = unsafe { mach_task_self_ };
    let mut rw_address = 0_u64;
    let mut current = 0_i32;
    let mut maximum = 0_i32;
    // SAFETY: `rx` is the live source mapping and the out-pointers are valid locals.
    let remap_result = unsafe {
        mach_vm_remap(
            task,
            &mut rw_address,
            size as u64,
            0,
            VM_FLAGS_ANYWHERE | VM_FLAGS_RANDOM_ADDR,
            task,
            rx as u64,
            0,
            &mut current,
            &mut maximum,
            VM_INHERIT_DEFAULT,
        )
    };
    if remap_result != 0 {
        unmap_aliases(rx, ptr::null_mut(), size);
        return Err(ExecError::ProtectionFailed(remap_result));
    }
    let rw = rw_address as *mut u8;
    for (address, protection) in [
        (rx as u64, VM_PROT_READ | VM_PROT_EXECUTE),
        (rw_address, VM_PROT_READ | VM_PROT_WRITE),
    ] {
        let maximum_result = mach_vm_protect(task, address, size as u64, 1, protection);
        if maximum_result != 0 {
            unmap_aliases(rx, rw, size);
            return Err(ExecError::ProtectionFailed(maximum_result));
        }
        let current_result = mach_vm_protect(task, address, size as u64, 0, protection);
        if current_result != 0 {
            unmap_aliases(rx, rw, size);
            return Err(ExecError::ProtectionFailed(current_result));
        }
    }
    Ok(DualMapping { rx, rw, size })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
// Port of erts/emulator/asmjit/core/virtmem.cpp (map_memory), OTP-29.1.1.
fn anonymous_mapping(size: usize, protection: ProtFlags) -> Result<*mut u8, ExecError> {
    // SAFETY: a fresh private mapping is requested at any address and retained until unmapping.
    unsafe { rustix::mm::mmap_anonymous(ptr::null_mut(), size, protection, MapFlags::PRIVATE) }
        .map(|pointer| pointer.cast())
        .map_err(|error| ExecError::MappingFailed(error.into()))
}

#[cfg(target_os = "macos")]
// Port of erts/emulator/asmjit/core/virtmem.cpp (alloc_dual_mapping_using_mach_vm_remap), OTP-29.1.1.
fn mach_vm_protect(task: u32, address: u64, size: u64, set_maximum: i32, protection: i32) -> i32 {
    // SAFETY: address and size identify a live alias returned by mach_vm_remap.
    unsafe { vm_protect(task, address, size, set_maximum, protection) }
}

/// Writes bytes through the writable alias (`erts_writable_code_ptr`).
///
/// # Safety
/// `rx` and `rw` are the two views of a live span of at least `bytes.len()` bytes.
/// The caller holds the code modification or load permission, excluding other writers.
// Port of erts/emulator/beam/module.c:177-201 (erts_writable_code_ptr), OTP-29.1.1.
pub unsafe fn write_code(_rx: *const u8, rw: *mut u8, bytes: &[u8]) {
    // SAFETY: the caller guarantees a live writable range and excludes concurrent writers.
    unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), rw, bytes.len()) };
}

/// Enters the bytes the test wrote at offset zero as `F`.
#[cfg(test)]
pub(super) fn enter<F: Copy>(memory: &CodeMemory) -> F {
    // SAFETY: each test writes valid SysV machine code for F at offset zero before entering.
    unsafe { memory.entry(0) }
}
