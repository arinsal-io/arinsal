//! Tests for executable memory, JIT allocation, W^X toggling, and cache invalidation.

use arinsal_a64::exec::{CodeMemory, ExecError};
use arinsal_asmjit::{JitAllocator, init_allocator};
use similar_asserts::assert_eq;

fn init() {
    init_allocator(
        JitAllocator::new(!cfg!(all(target_os = "macos", target_arch = "aarch64"))).unwrap(),
    );
}

#[test]
fn code_memory_spans_share_allocator_block() {
    init();
    let first = CodeMemory::new(4096).expect("allocate first code span");
    let second = CodeMemory::new(4096).expect("allocate second code span");
    let first_ptr = first.as_ptr() as usize;
    let second_ptr = second.as_ptr() as usize;

    assert_ne!(first_ptr, second_ptr);
    assert!(first_ptr.abs_diff(second_ptr) < 32 * 1024 * 1024);
}

/// The primary acceptance test required for Task p3_exec:
/// 1. Write the 2-instruction function `add x0, x0, x1; ret` (words `0x8b010000`, `0xd65f03c0`) into a block.
/// 2. Call it as `extern "C" fn(u64, u64) -> u64`, check 2+3=5.
/// 3. Write a second block after the first is executing.
/// 4. Patch the first (change `add` to `sub` `0xcb010000`), flush icache.
/// 5. Call again and check the new result.
///
/// Executes AArch64 instructions; the x86_64 counterpart is
/// `arinsal_x64::exec::tests::writes_through_rw_alias_and_executes_through_rx_alias`
/// (and the patch/multithreaded tests next to it).
#[cfg(target_arch = "aarch64")]
#[test]
fn test_exec_add_execute_patch_sub() {
    init();
    let mut mem = CodeMemory::new(8).expect("allocate first code span");

    // 1. Allocate an AsmJit span with 64-byte alignment.
    assert_eq!(mem.as_ptr().addr() % 64, 0);

    // Write `add x0, x0, x1; ret` into block 1.
    // Word 0: 0x8b010000 -> add x0, x0, x1
    // Word 1: 0xd65f03c0 -> ret
    mem.write(0, 8, |bytes| {
        bytes[0..4].copy_from_slice(&0x8b01_0000u32.to_le_bytes());
        bytes[4..8].copy_from_slice(&0xd65f_03c0u32.to_le_bytes());
    })
    .expect("write block 1");

    // 2. Call it as `extern "C" fn(u64, u64) -> u64`, check 2 + 3 = 5.
    type BinOp = extern "C" fn(u64, u64) -> u64;
    // SAFETY: the first span contains machine code with the BinOp signature.
    let bin_fn: BinOp = unsafe { mem.entry::<BinOp>(0).get() };
    let res = bin_fn(2, 3);
    assert_eq!(res, 5, "add(2, 3) must equal 5");

    // 3. Write a second block after the first is executing.
    let mut second = CodeMemory::new(8).expect("allocate second code span");
    assert_eq!(second.as_ptr(), mem.as_ptr().wrapping_add(64));

    second
        .write(0, 8, |bytes| {
            bytes[0..4].copy_from_slice(&0x8b01_0000u32.to_le_bytes());
            bytes[4..8].copy_from_slice(&0xd65f_03c0u32.to_le_bytes());
        })
        .expect("write block 2");

    // SAFETY: the second span contains machine code with the BinOp signature.
    let fn2: BinOp = unsafe { second.entry::<BinOp>(0).get() };
    assert_eq!(fn2(10, 20), 30, "second block add(10, 20) must equal 30");

    // 4. Patch the first (change word 0 to `sub x0, x0, x1` = 0xcb010000), flush.
    mem.write(0, 4, |bytes| {
        bytes[0..4].copy_from_slice(&0xcb01_0000u32.to_le_bytes());
    })
    .expect("patch block 1 to sub");

    mem.flush(0, 4).expect("flush patched block 1");

    // 5. Call again and check the new result.
    let res_sub1 = bin_fn(10, 3);
    assert_eq!(res_sub1, 7, "patched sub(10, 3) must equal 7");

    let res_sub2 = bin_fn(2, 3);
    assert_eq!(
        res_sub2,
        2u64.wrapping_sub(3),
        "patched sub(2, 3) must equal 2 - 3 wrapping"
    );
}

#[test]
fn test_span_allocation_alignment() {
    init();
    let spans = [1, 5, 12, 16, 17, 33, 64, 65].map(|size| CodeMemory::new(size).unwrap());
    for (first, second) in spans.iter().zip(spans.iter().skip(1)) {
        assert_eq!(first.as_ptr().addr() % 64, 0);
        assert_eq!(first.capacity(), 64);
        assert_eq!(
            first.as_ptr().wrapping_add(first.capacity()),
            second.as_ptr()
        );
    }
    assert_eq!(spans[7].capacity(), 128);
}

#[test]
fn test_invalid_span_size() {
    init();
    assert!(matches!(CodeMemory::new(0), Err(ExecError::InvalidSize)));
    assert!(matches!(
        CodeMemory::new(u32::MAX as usize / 2),
        Err(ExecError::RequestTooLarge)
    ));
}

#[test]
fn test_out_of_bounds_write() {
    init();
    let mut mem = CodeMemory::new(4096).expect("allocate CodeMemory");
    let cap = mem.capacity();

    let err = mem.write(cap, 4, |_| ()).unwrap_err();
    match err {
        ExecError::OutOfBounds {
            offset,
            len,
            capacity,
        } => {
            assert_eq!(offset, cap);
            assert_eq!(len, 4);
            assert_eq!(capacity, cap);
        }
        other => panic!("expected OutOfBounds, got {other:?}"),
    }
}

#[cfg(target_arch = "aarch64")]
#[test]
fn test_write_helpers() {
    init();
    let mut mem = CodeMemory::new(8).expect("allocate CodeMemory");

    // Write via write_bytes helper
    let code: [u32; 2] = [0x8b01_0000, 0xd65f_03c0];
    let mut bytes = [0u8; 8];
    bytes[0..4].copy_from_slice(&code[0].to_le_bytes());
    bytes[4..8].copy_from_slice(&code[1].to_le_bytes());

    mem.write_bytes(0, &bytes).expect("write_bytes");

    type BinOp = extern "C" fn(u64, u64) -> u64;
    // SAFETY: the span contains the emitted add function.
    let f: BinOp = unsafe { mem.entry::<BinOp>(0).get() };
    assert_eq!(f(50, 25), 75);

    // Patch through the writable alias.
    let sub_code: [u32; 2] = [0xcb01_0000, 0xd65f_03c0];
    mem.write(0, 8, |dest| {
        dest[0..4].copy_from_slice(&sub_code[0].to_le_bytes());
        dest[4..8].copy_from_slice(&sub_code[1].to_le_bytes());
    })
    .expect("write");

    assert_eq!(f(50, 25), 25);
}

#[cfg(target_arch = "aarch64")]
#[test]
fn test_multithreaded_execution() {
    init();
    use std::sync::Arc;
    use std::thread;

    let mut mem = CodeMemory::new(8).expect("allocate CodeMemory");
    mem.write(0, 8, |bytes| {
        bytes[0..4].copy_from_slice(&0x8b01_0000u32.to_le_bytes());
        bytes[4..8].copy_from_slice(&0xd65f_03c0u32.to_le_bytes());
    })
    .expect("write block");

    type BinOp = extern "C" fn(u64, u64) -> u64;
    // SAFETY: the span contains the emitted add function and lives until all threads join.
    let bin_fn: BinOp = unsafe { mem.entry::<BinOp>(0).get() };

    let mem_arc = Arc::new(mem);
    let mut handles = Vec::new();

    for i in 0..8 {
        let _mem_ref = Arc::clone(&mem_arc);
        handles.push(thread::spawn(move || {
            for j in 0..1000 {
                let res = bin_fn(i, j);
                assert_eq!(res, i + j);
            }
        }));
    }

    for h in handles {
        h.join().expect("thread panicked");
    }
}

/// Patching code must not take execute permission away from the page it is on: other
/// scheduler threads keep running code there (erts writes breakpoint flags through the RW
/// alias of its dual mapping, `erts_asm_bp_set_flag(ci_rw, ci_exec, ..)`). Running a function
/// from inside `write` of a block on the same page is the single-threaded form of that race.
/// macOS has per-thread W^X instead (MAP_JIT), where the writing thread itself cannot execute.
#[cfg(all(target_arch = "aarch64", target_os = "linux"))]
#[test]
fn code_on_a_page_runs_while_the_page_is_written() {
    init();
    let mut add = CodeMemory::new(8).expect("allocate add span");
    let mut patched = CodeMemory::new(8).expect("allocate patched span");
    assert_eq!(patched.as_ptr(), add.as_ptr().wrapping_add(64));
    add.write(0, 8, |bytes| {
        bytes[0..4].copy_from_slice(&0x8b01_0000u32.to_le_bytes());
        bytes[4..8].copy_from_slice(&0xd65f_03c0u32.to_le_bytes());
    })
    .expect("write add block");

    type BinOp = extern "C" fn(u64, u64) -> u64;
    // SAFETY: add holds the emitted AArch64 add function of type BinOp.
    let add_fn: BinOp = unsafe { add.entry::<BinOp>(0).get() };

    let during = patched
        .write(0, 8, |bytes| {
            bytes[0..4].copy_from_slice(&0xcb01_0000u32.to_le_bytes());
            bytes[4..8].copy_from_slice(&0xd65f_03c0u32.to_le_bytes());
            add_fn(40, 2)
        })
        .expect("write patched block");
    assert_eq!(during, 42);
    // SAFETY: patched holds the emitted AArch64 sub function of type BinOp.
    let sub_fn: BinOp = unsafe { patched.entry::<BinOp>(0).get() };
    assert_eq!(sub_fn(40, 2), 38);
}
