//! Port of erts/emulator/asmjit/core/virtmem.cpp (Mach virtual memory), OTP-29.1.1.

use super::{DualMapping, ExecError, kernel_version, map_memory, release, unmap_memory};
use core::sync::atomic::{AtomicU32, Ordering};

// SAFETY: the declarations match the Mach VM ABI from libSystem.
unsafe extern "C" {
    static mach_task_self_: u32;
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

// Port of erts/emulator/asmjit/core/virtmem.cpp (mm_mapjit_from_memory_flags), OTP-29.1.1.
pub(super) fn map_jit_flag() -> i32 {
    if has_hardened_runtime() && has_mapjit_support() {
        libc::MAP_JIT
    } else {
        0
    }
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (has_hardened_runtime), OTP-29.1.1.
fn has_hardened_runtime() -> bool {
    static FLAG: AtomicU32 = AtomicU32::new(0);
    let mut flag = FLAG.load(Ordering::SeqCst);
    if flag == 0 {
        // SAFETY: sysconf has no pointer arguments and SC_PAGESIZE is always available on macOS.
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        flag = match map_memory(
            core::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
            libc::MAP_PRIVATE | libc::MAP_ANON,
            -1,
        ) {
            Ok(address) => {
                unmap_memory(address, size);
                1
            }
            Err(_) => 2,
        };
        FLAG.store(flag, Ordering::SeqCst);
    }
    flag == 2
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (has_mapjit_support), OTP-29.1.1.
fn has_mapjit_support() -> bool {
    static FLAG: AtomicU32 = AtomicU32::new(0);
    let mut flag = FLAG.load(Ordering::SeqCst);
    if flag == 0 {
        flag = u32::from(kernel_version() >= (18, 0)) + 1;
        FLAG.store(flag, Ordering::SeqCst);
    }
    flag == 2
}

// Port of erts/emulator/asmjit/core/virtmem.cpp (alloc_dual_mapping_using_mach_vm_remap).
pub(super) fn alloc_dual_mapping_using_mach_vm_remap(
    size: usize,
    rx_hint: *mut u8,
) -> Result<DualMapping, ExecError> {
    const VM_FLAGS_ANYWHERE: i32 = 1;
    const VM_FLAGS_RANDOM_ADDR: i32 = 8;
    const VM_INHERIT_DEFAULT: u32 = 1;

    let rx = map_memory(
        rx_hint,
        size,
        libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANON,
        -1,
    )?;
    // SAFETY: mach_task_self_ is the Mach port of the current task.
    let task = unsafe { mach_task_self_ };
    let mut rw = 0;
    let mut current = 0;
    let mut maximum = 0;
    // SAFETY: rx is the live source mapping and all out-pointers point to initialized locals.
    let result = unsafe {
        mach_vm_remap(
            task,
            &mut rw,
            size as u64,
            0,
            VM_FLAGS_ANYWHERE | VM_FLAGS_RANDOM_ADDR,
            task,
            rx.addr() as u64,
            0,
            &mut current,
            &mut maximum,
            VM_INHERIT_DEFAULT,
        )
    };
    if result != 0 {
        unmap_memory(rx, size);
        return Err(ExecError::ProtectionFailed(result));
    }
    let mapping = DualMapping {
        rx,
        rw: core::ptr::with_exposed_provenance_mut(rw as usize),
    };
    for maximum in [1, 0] {
        // SAFETY: these are both live mappings of size bytes in this task.
        unsafe {
            let result = vm_protect(
                task,
                rx.addr() as u64,
                size as u64,
                maximum,
                libc::PROT_READ | libc::PROT_EXEC,
            );
            if result != 0 {
                release(&mapping, size);
                return Err(ExecError::ProtectionFailed(result));
            }
            let result = vm_protect(
                task,
                rw,
                size as u64,
                maximum,
                libc::PROT_READ | libc::PROT_WRITE,
            );
            if result != 0 {
                release(&mapping, size);
                return Err(ExecError::ProtectionFailed(result));
            }
        }
    }
    Ok(mapping)
}
