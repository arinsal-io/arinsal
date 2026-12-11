//! Tests for the BeamAsm code-span interface and VirtMem aliases.

use super::{CodeMemory, ExecError};
use arinsal_asmjit::{JitAllocator, init_allocator};
use similar_asserts::assert_eq;

#[cfg(target_arch = "x86_64")]
use super::raw::enter;

#[cfg(target_arch = "x86_64")]
#[test]
fn writes_through_rw_alias_and_executes_through_rx_alias() {
    init_allocator(JitAllocator::new(true).unwrap());
    let mut memory = CodeMemory::new(16).unwrap();
    assert_eq!(memory.as_ptr() == memory.as_rw_ptr(), false);
    memory.write(0, &[0xb8, 42, 0, 0, 0, 0xc3]).unwrap();
    let function: extern "C" fn() -> u32 = enter(&memory);
    assert_eq!(function(), 42);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn write_execute_patch_execute() {
    init_allocator(JitAllocator::new(true).unwrap());
    let mut memory = CodeMemory::new(16).unwrap();
    memory.write(0, &[0xb8, 42, 0, 0, 0, 0xc3]).unwrap();
    let function: extern "C" fn() -> u32 = enter(&memory);
    assert_eq!(function(), 42);
    memory.write(0, &[0xb8, 7, 0, 0, 0, 0xc3]).unwrap();
    assert_eq!(function(), 7);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn multithreaded_execution() {
    init_allocator(JitAllocator::new(true).unwrap());
    let mut memory = CodeMemory::new(16).unwrap();
    // mov eax, edi; add eax, esi; ret.
    memory.write(0, &[0x89, 0xf8, 0x01, 0xf0, 0xc3]).unwrap();
    let function: extern "C" fn(u32, u32) -> u32 = enter(&memory);
    std::thread::scope(|scope| {
        for i in 0..8 {
            scope.spawn(move || {
                for j in 0..1000 {
                    assert_eq!(function(i, j), i + j);
                }
            });
        }
    });
}

#[test]
fn allocator_reuses_a_released_span() {
    init_allocator(
        JitAllocator::new(!cfg!(all(target_os = "macos", target_arch = "aarch64"))).unwrap(),
    );
    let first = CodeMemory::new(16).unwrap();
    let address = first.as_ptr();
    drop(first);
    let second = CodeMemory::new(16).unwrap();
    assert_eq!(second.as_ptr(), address);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn single_mapped_allocator_shares_rx_and_rw_and_executes() {
    init_allocator(JitAllocator::new(false).unwrap());
    let mut memory = CodeMemory::new(16).unwrap();
    assert_eq!(memory.as_ptr(), memory.as_rw_ptr());
    memory.write(0, &[0xb8, 42, 0, 0, 0, 0xc3]).unwrap();
    let function: extern "C" fn() -> u32 = enter(&memory);
    assert_eq!(function(), 42);
    memory.write(0, &[0xb8, 9, 0, 0, 0, 0xc3]).unwrap();
    assert_eq!(function(), 9);
}

#[test]
fn rejects_empty_mapping_and_out_of_bounds_write() {
    let dual_mapping = !cfg!(all(target_os = "macos", target_arch = "aarch64"));
    init_allocator(JitAllocator::new(dual_mapping).unwrap());
    assert!(matches!(CodeMemory::new(0), Err(ExecError::InvalidSize)));
    let mut memory = CodeMemory::new(1).unwrap();
    assert_eq!(memory.capacity(), 64);
    assert!(matches!(
        memory.write(memory.capacity(), &[1]),
        Err(ExecError::OutOfBounds { .. })
    ));
}
