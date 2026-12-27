//! Tests of `arinsal_alloc::typed` (erl_alloc.h typed allocation API), on allocators the test
//! configures without booting the VM.

use arinsal_alloc::typed::{
    AllocBlock, BinaryBlock, ErtsAlcType, FixAllocArc, FixAllocRefCount, MONITOR_SIZE, configure,
    fix_bytes, is_binary_size_ok, nomem_slogan,
};
use arinsal_test_child::CommandExt;
use similar_asserts::assert_eq;
use std::os::unix::process::ExitStatusExt;
use std::sync::atomic::{AtomicBool, Ordering};

#[repr(C)]
struct MonitorPayload {
    references: std::sync::atomic::AtomicU32,
    drops: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    _payload: [u8; MONITOR_SIZE - 2 * std::mem::size_of::<usize>()],
}

impl FixAllocRefCount for MonitorPayload {
    const ALLOCATION_TYPE: ErtsAlcType = ErtsAlcType::MONITOR;

    fn reference_count(&self) -> &std::sync::atomic::AtomicU32 {
        &self.references
    }
}

impl Drop for MonitorPayload {
    fn drop(&mut self) {
        self.drops.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn packed_allocation_types_follow_otp_fixed_range() {
    let mut fixed_count = 0;
    for entry in arinsal_alloc::types::ALLOCATION_TYPES {
        let ty = ErtsAlcType::from_number(entry.value).unwrap();
        assert_eq!(ty.name(), entry.name);
        assert_eq!(ty.number(), entry.value);
        if entry.allocator == "FIXED_SIZE" {
            let index = ty.fix_index().unwrap();
            assert_eq!(ErtsAlcType::from_fix_type_ix(index), ty);
            fixed_count += 1;
        } else {
            assert_eq!(ty.fix_index(), None);
        }
    }
    assert_eq!(fixed_count, arinsal_alloc::instances::FIX_TYPES);
    assert_eq!(ErtsAlcType::BINARY.allocator_name(), "binary_alloc");
    assert_eq!(ErtsAlcType::DRV_BINARY.allocator_name(), "binary_alloc");
}

#[test]
fn new_with_builds_the_value_in_the_block_and_drops_it_once() {
    configure(1, 0);
    let drops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = drops.clone();
    // A block of `ERTS_ALC_T_RECV_MARK_BLK`'s size.
    const WORDS: usize = arinsal_alloc::typed::RECV_MARK_BLK_SIZE / 8 - 1;
    struct Counted([u64; WORDS], std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.1.fetch_add(1, Ordering::Relaxed);
        }
    }
    let boxed =
        arinsal_alloc::typed::FixAllocBox::<Counted, { ErtsAlcType::RECV_MARK_BLK.number() }>::new_with(
            || Counted([7; WORDS], counter),
        );
    similar_asserts::assert_eq!(boxed.0.iter().sum::<u64>(), 7 * WORDS as u64);
    similar_asserts::assert_eq!(drops.load(Ordering::Relaxed), 0);
    drop(boxed);
    similar_asserts::assert_eq!(drops.load(Ordering::Relaxed), 1);
}

#[test]
fn monitor_pair_uses_one_fixed_allocation_and_releases_after_last_owner() {
    const { assert!(std::mem::size_of::<MonitorPayload>() == MONITOR_SIZE) };
    configure(1, 0);
    let drops = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (origin, target) = FixAllocArc::new_pair_with(|| MonitorPayload {
        references: std::sync::atomic::AtomicU32::new(0),
        drops: drops.clone(),
        _payload: [0; MONITOR_SIZE - 2 * std::mem::size_of::<usize>()],
    });
    similar_asserts::assert_eq!(
        fix_bytes(ErtsAlcType::MONITOR, 0),
        Some((MONITOR_SIZE, MONITOR_SIZE))
    );
    similar_asserts::assert_eq!(origin.as_ptr(), target.as_ptr());
    similar_asserts::assert_eq!(origin.reference_count().load(Ordering::Relaxed), 2);
    let signal = origin.clone();
    similar_asserts::assert_eq!(origin.reference_count().load(Ordering::Relaxed), 3);

    drop(origin);
    drop(target);
    similar_asserts::assert_eq!(drops.load(Ordering::Relaxed), 0);
    drop(signal);
    similar_asserts::assert_eq!(drops.load(Ordering::Relaxed), 1);
    similar_asserts::assert_eq!(fix_bytes(ErtsAlcType::MONITOR, 0), Some((0, 0)));

    let (next_origin, next_target) = FixAllocArc::new_pair_with(|| MonitorPayload {
        references: std::sync::atomic::AtomicU32::new(0),
        drops: drops.clone(),
        _payload: [0; MONITOR_SIZE - 2 * std::mem::size_of::<usize>()],
    });
    similar_asserts::assert_eq!(next_origin.as_ptr(), next_target.as_ptr());
    FixAllocArc::release_pair(next_origin, next_target);
    similar_asserts::assert_eq!(drops.load(Ordering::Relaxed), 2);
}

#[test]
fn typed_block_views_survive_reallocation() {
    configure(1, 0);
    let mut block = AllocBlock::new(ErtsAlcType::HEAP, 8);
    assert_eq!(block.as_mut_ptr() as usize % std::mem::align_of::<u64>(), 0);
    block
        .as_mut_slice()
        .copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    block.realloc(1024);
    assert_eq!(&block.as_slice()[..8], &[1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(block.allocation_type(), ErtsAlcType::HEAP);
    assert_eq!(block.len(), 1024);
}

#[test]
fn typed_block_can_be_dropped_on_another_thread() {
    configure(1, 0);
    let block = AllocBlock::new(ErtsAlcType::HEAP_FRAG, 8);
    std::thread::spawn(move || drop(block)).join().unwrap();
}

#[test]
fn fixed_size_blocks_come_back_from_the_free_list() {
    configure(1, 0);
    use arinsal_alloc::typed::{ErtsAlcType, fix_alloc_at, fix_free_at};
    let ix = arinsal_alloc::instances::thread_alloc_ix();
    let size = arinsal_alloc::typed::PROC_SIZE;
    let (first, first_ptr) = fix_alloc_at(ix, ErtsAlcType::PROC, size);
    fix_free_at(ix, ErtsAlcType::PROC, first);
    let (second, second_ptr) = fix_alloc_at(ix, ErtsAlcType::PROC, size);
    assert_eq!(first_ptr, second_ptr);
    let handle = std::thread::spawn(move || {
        let ix = arinsal_alloc::instances::thread_alloc_ix();
        fix_free_at(ix, ErtsAlcType::PROC, second);
    });
    handle.join().unwrap();
    let (third, third_ptr) = fix_alloc_at(ix, ErtsAlcType::PROC, size);
    assert_eq!(third_ptr, second_ptr);
    fix_free_at(ix, ErtsAlcType::PROC, third);
}

#[test]
fn fix_alloc_with_a_nonfixed_type_aborts() {
    const CHILD: &str = "ARINSAL_TEST_FIX_ALLOC_NONFIXED_TYPE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        configure(1, 0);
        let ix = arinsal_alloc::instances::thread_alloc_ix();
        arinsal_alloc::typed::fix_alloc_at(ix, ErtsAlcType::HEAP, 8);
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "typed::fix_alloc_with_a_nonfixed_type_aborts"])
        .env(CHILD, "1")
        .output_polled()
        .unwrap();
    assert_eq!(output.status.signal(), Some(libc::SIGABRT));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Expected a fixed-size allocator type"),
        "{stderr}"
    );
}

#[test]
fn fatal_and_fnf_realloc_handle_impossible_sizes() {
    use arinsal_alloc::typed::{erts_alloc, erts_free, erts_realloc, erts_realloc_fnf};

    const CHILD: &str = "ARINSAL_TEST_FATAL_REALLOC_CHILD";
    configure(1, 0);
    let ty = ErtsAlcType::HEAP;
    let block = erts_alloc(ty, 8);
    if std::env::var_os(CHILD).is_some() {
        erts_realloc(ty, block, usize::MAX);
        return;
    }

    words(block.as_ptr().cast(), 1)[0] = 0x5a;
    assert!(erts_realloc_fnf(ty, block, usize::MAX).is_err());
    assert_eq!(words(block.as_ptr().cast(), 1)[0], 0x5a);
    erts_free(ty, block);

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "typed::fatal_and_fnf_realloc_handle_impossible_sizes",
        ])
        .env(CHILD, "1")
        .output_polled()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&nomem_slogan(ty, usize::MAX, true)),
        "{stderr}"
    );
}

#[test]
fn thread_queue_element_type_uses_fix_alloc() {
    configure(1, 0);
    use arinsal_alloc::typed::ErtsAlcType;

    let ty = ErtsAlcType::THR_Q_EL_SL;
    similar_asserts::assert_eq!(ty.name(), "THR_Q_EL_SL");
    similar_asserts::assert_eq!(ty.allocator_name(), "fix_alloc");
    // erts_thr_q_init runs init_sl_element_alloc before any element is allocated.
    let bytes = 2 * std::mem::size_of::<usize>();
    assert!(arinsal_alloc::typed::init_thr_q_element_alloc(bytes, 1));
    let block = arinsal_alloc::typed::thr_q_element_alloc(bytes);
    arinsal_alloc::typed::thr_q_element_free(block);
}

#[test]
fn periodic_nocpool_shrink_gives_back_blocks_above_the_new_limit() {
    configure(1, 0);
    use arinsal_alloc::instances::{
        ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC, ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM,
    };
    use arinsal_alloc::typed::{
        ErtsAlcType, erts_alloc_fix_alloc_shrink, fix_alloc_at, fix_free_at,
    };
    let ix = arinsal_alloc::instances::thread_alloc_ix();
    let allocators = arinsal_alloc::typed::allocator_for(ErtsAlcType::PROC).unwrap();
    let fix_ix = ErtsAlcType::PROC.fix_type_ix();
    let size = arinsal_alloc::typed::PROC_SIZE;
    let blocks: Vec<_> = (0..40)
        .map(|_| fix_alloc_at(ix, ErtsAlcType::PROC, size).0)
        .collect();
    for block in blocks {
        fix_free_at(ix, ErtsAlcType::PROC, block);
    }
    // The first free equals the previous peak and is released. The next interval has
    // no live blocks, so lowering the limit releases 30 cached blocks per pass.
    similar_asserts::assert_eq!(allocators.fix_info(ix, fix_ix), (0, 39));
    let both = ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM | ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC;
    let first = erts_alloc_fix_alloc_shrink(ix, both);
    similar_asserts::assert_eq!(first, 0);
    similar_asserts::assert_eq!(allocators.fix_info(ix, fix_ix), (0, 39));
    let second = erts_alloc_fix_alloc_shrink(ix, both);
    similar_asserts::assert_eq!(second, ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC);
    similar_asserts::assert_eq!(allocators.fix_info(ix, fix_ix), (0, 9));
    let third = erts_alloc_fix_alloc_shrink(ix, ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC);
    similar_asserts::assert_eq!(third, 0);
    similar_asserts::assert_eq!(allocators.fix_info(ix, fix_ix), (0, 0));
}

#[test]
fn binary_nomem_slogan_matches_erts() {
    similar_asserts::assert_eq!(
        nomem_slogan(ErtsAlcType::BINARY, 32, false),
        "binary_alloc: Cannot allocate 32 bytes of memory (of type \"binary\")."
    );
    similar_asserts::assert_eq!(
        nomem_slogan(ErtsAlcType::DRV_BINARY, 8, true),
        "binary_alloc: Cannot reallocate 8 bytes of memory (of type \"drv_binary\")."
    );
}

#[test]
fn binary_fnf_rejects_a_size_whose_bit_length_does_not_fit_a_word() {
    assert!(is_binary_size_ok(usize::MAX / 8));
    assert!(!is_binary_size_ok(usize::MAX / 8 + 1));
    assert!(BinaryBlock::new_fnf(usize::MAX / 8 + 1, 0, 0).is_err());
    assert!(BinaryBlock::drv_alloc_fnf(usize::MAX / 8 + 1).is_err());
}

#[test]
fn binary_block_alloc_and_realloc_succeed_for_a_live_size() {
    configure(1, 0);
    let mut block = BinaryBlock::new(16, 0, 16);
    assert_eq!(block.size(), 16);
    block.realloc(64);
    assert_eq!(block.size(), 64);
    assert!(block.realloc_fnf(usize::MAX / 8 + 1).is_err());
    let drv = BinaryBlock::drv_alloc(8);
    assert_eq!(drv.size(), 8);
    assert_eq!(drv.flags() & 2, 2);
}

/// `Binary2ErlDrvBinary` / `ErlDrvBinary2Binary`: the driver view starts at `orig_size`, and
/// its bytes are the Binary's own `orig_bytes`.
#[test]
#[allow(unsafe_code)]
fn driver_binary_overlaps_orig_size() {
    configure(1, 0);
    let block = BinaryBlock::drv_alloc(24);
    let view = block.view();
    let driver = view.driver_binary_ptr();
    assert_eq!(driver as usize - block.header_ptr() as usize, 24);
    // SAFETY: `driver` points at the live header's `orig_size` word.
    assert_eq!(unsafe { driver.cast::<u64>().read() }, 24);
    assert_eq!(driver as usize + 8, block.bytes().as_ptr() as usize);
    assert_eq!(
        arinsal_alloc::raw::header_of_driver_binary(driver),
        block.header_ptr()
    );
}

#[test]
fn binary_realloc_with_multiple_owners_aborts() {
    const CHILD: &str = "ARINSAL_TEST_SHARED_BINARY_REALLOC_CHILD";
    if std::env::var_os(CHILD).is_some() {
        configure(1, 0);
        let mut block = BinaryBlock::new(8, 0, 8);
        let _other = block.clone();
        assert_eq!(block.reference_count(), 2);
        let _result = block.realloc_fnf(64);
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "typed::binary_realloc_with_multiple_owners_aborts",
        ])
        .env(CHILD, "1")
        .output_polled()
        .unwrap();
    assert_eq!(output.status.signal(), Some(libc::SIGABRT));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Cannot reallocate a binary with multiple owners"),
        "{stderr}"
    );
}

/// `erts_bin_realloc_fnf` reallocates the payload and updates `orig_size` alone.
#[test]
fn binary_realloc_keeps_apparent_size() {
    configure(1, 0);
    let mut block = BinaryBlock::new(8, 0, 8);
    assert_eq!(block.size(), 8);
    assert_eq!(block.reference_count(), 1);
    block.realloc_fnf(64).unwrap();
    assert_eq!(block.size(), 64);
    assert_eq!(block.apparent_size(), 8);
    assert_eq!(block.view().capacity(), Some(64));
}

#[test]
fn erts_alloc_init_mea_min_routes_disabled_allocators_to_sys_alloc() {
    use arinsal_alloc::typed::{
        AllocBlock, BinaryBlock, ErtsAlcType, allocator_info_entry, allocator_is_enabled,
        driver_alloc, driver_free, driver_realloc, erts_alloc_fnf, erts_alloc_init, erts_free,
        erts_realloc, ets_alloc_words, fix_alloc_at, fix_alloc_payload_at, fix_free_at,
        fix_free_payload_at, heap_frag_alloc, heap_frag_free, instance_count,
        lock_all_physical_memory, msg_alloc, msg_free, nif_alloc, nif_free, nif_realloc,
        nomem_slogan,
    };

    erts_alloc_init(
        2,
        0,
        &mut ["beam", "-Mea", "min", "-Mlpm", "no"]
            .map(String::from)
            .to_vec(),
    );
    assert!(!lock_all_physical_memory());
    assert!(allocator_is_enabled("sys_alloc"));
    assert!(allocator_is_enabled("temp_alloc"));
    assert!(allocator_is_enabled("literal_alloc"));
    similar_asserts::assert_eq!(allocator_info_entry("sys_alloc").unwrap().alloc_util, 0);
    similar_asserts::assert_eq!(allocator_info_entry("temp_alloc").unwrap().alloc_util, 1);
    similar_asserts::assert_eq!(allocator_info_entry("literal_alloc").unwrap().alloc_util, 1);

    for disabled in [
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "binary_alloc",
        "driver_alloc",
        "test_alloc",
    ] {
        let info = allocator_info_entry(disabled).unwrap();
        similar_asserts::assert_eq!(
            info.enabled,
            0,
            "{disabled} must be disabled under +Mea min"
        );
        similar_asserts::assert_eq!(info.alloc_util, 0, "{disabled} must not report alloc_util");
        assert_eq!(info.thr_spec, 0, "{disabled} must have thr_spec == 0");
        assert!(instance_count(disabled).is_none());
    }

    // Disabled allocators report sys_alloc in OOM slogans (erl_alloc.c:2048-2052).
    similar_asserts::assert_eq!(
        nomem_slogan(ErtsAlcType::BINARY, 32, false),
        "sys_alloc: Cannot allocate 32 bytes of memory (of type \"binary\")."
    );
    similar_asserts::assert_eq!(
        nomem_slogan(ErtsAlcType::LOADER_TMP, 16, false),
        "temp_alloc: Cannot allocate 16 bytes of memory (of type \"loader_tmp\")."
    );

    // Exercise every disabled allocator route through sys_alloc.
    let mut blk = AllocBlock::new(ErtsAlcType::HEAP, 8);
    blk.as_mut_slice().fill(0xdead_beef);
    blk.realloc(16);
    similar_asserts::assert_eq!(blk.as_slice()[0], 0xdead_beef);
    drop(blk);

    const HEAP_BYTES: usize = size_of::<[u64; 8]>();
    let heap = erts_alloc_fnf(ErtsAlcType::HEAP, HEAP_BYTES).unwrap();
    words(heap.as_ptr().cast(), 8).fill(0xdead_beef);
    let heap = erts_realloc(ErtsAlcType::HEAP, heap, size_of::<[u64; 16]>());
    similar_asserts::assert_eq!(&*words(heap.as_ptr().cast(), 8), &[0xdead_beef; 8]);
    erts_free(ErtsAlcType::HEAP, heap);

    let mut bin = BinaryBlock::new(24, 0, 24);
    bin.bytes_mut_unique().unwrap().fill(0x5a);
    bin.realloc(64);
    similar_asserts::assert_eq!(bin.bytes()[0], 0x5a);
    drop(bin);

    let (fix_handle, fix_ptr) = fix_alloc_at(0, ErtsAlcType::PROC, 128);
    assert!(!fix_ptr.is_null());
    fix_free_at(0, ErtsAlcType::PROC, fix_handle);

    let fix_payload = fix_alloc_payload_at(0, ErtsAlcType::MONITOR, MONITOR_SIZE);
    assert!(!fix_payload.is_null());
    fix_free_payload_at(ErtsAlcType::MONITOR, fix_payload);

    let drv = driver_alloc(32);
    assert!(!drv.is_null());
    let drv = driver_realloc(drv, 96);
    assert!(!drv.is_null());
    driver_free(drv);

    let nif = nif_alloc(32);
    assert!(!nif.is_null());
    let nif = nif_realloc(nif, 96);
    assert!(!nif.is_null());
    nif_free(nif);

    let ets_ptr = ets_alloc_words(12);
    assert!(!ets_ptr.is_null());
    erts_free(
        ErtsAlcType::DB_TERM,
        std::ptr::NonNull::new(ets_ptr.cast::<u8>()).unwrap(),
    );

    let std_ptr = erts_alloc_fnf(ErtsAlcType::ETHR_STD, 48).unwrap();
    let std_ptr = erts_realloc(ErtsAlcType::ETHR_STD, std_ptr, 128);
    erts_free(ErtsAlcType::ETHR_STD, std_ptr);

    let msg = msg_alloc(64);
    msg_free(msg);

    let frag = heap_frag_alloc(64);
    heap_frag_free(frag);
}

#[test]
fn erts_alloc_init_respects_flag_order_for_enable_and_disable() {
    use arinsal_alloc::typed::{allocator_is_enabled, erts_alloc_init, instance_count};

    erts_alloc_init(
        2,
        0,
        &mut ["beam", "-Mea", "min", "-MEe", "true", "-MZe", "true"]
            .map(String::from)
            .to_vec(),
    );
    assert!(allocator_is_enabled("temp_alloc"));
    assert!(allocator_is_enabled("literal_alloc"));
    assert!(allocator_is_enabled("ets_alloc"));
    assert!(allocator_is_enabled("test_alloc"));
    assert!(!allocator_is_enabled("binary_alloc"));
    assert!(!allocator_is_enabled("std_alloc"));
    assert_eq!(instance_count("ets_alloc"), Some(3));
    assert_eq!(instance_count("test_alloc"), Some(3));
    assert_eq!(instance_count("binary_alloc"), None);
}

// The tests below run on the booted runtime: `erl_init` configured the allocators and every
// scheduler registered its allocator instance (`erts_alloc_register_scheduler`).

use arinsal_alloc::typed::{
    BIN_FLAG_DRV, MAGIC_INDIRECTION_SIZE, allocator_for, driver_alloc, driver_free, driver_realloc,
    erts_alloc_fnf, erts_free, erts_realloc, ets_alloc_words, fix_alloc_at, fix_free_payload_at,
};
use arinsal_alloc::{DdStatus, instances::thread_alloc_ix};
use arinsal_vm::nif_test_support::{
    run_on_scheduler, start_test_schedulers, wait_for_thread_progress,
};
use std::ptr::NonNull;
use std::time::{Duration, Instant};

/// `len` words at `ptr`, a live block of at least that many words the caller owns.
fn words<'a>(ptr: *mut u64, len: usize) -> &'a mut [u64] {
    // SAFETY: every caller passes the payload of a live allocation of at least `len` words that
    // nothing else accesses while the slice lives.
    unsafe { std::slice::from_raw_parts_mut(ptr, len) }
}

#[test]
fn monitor_fix_list_uses_the_startup_payload_size() {
    run_on_scheduler(1, || {
        assert_eq!(thread_alloc_ix(), 1);
        let (_, used) = fix_bytes(ErtsAlcType::MONITOR, 1).unwrap();
        let (_, payload) = fix_alloc_at(1, ErtsAlcType::MONITOR, MONITOR_SIZE);
        let (allocated, now_used) = fix_bytes(ErtsAlcType::MONITOR, 1).unwrap();
        assert_eq!(now_used, used + MONITOR_SIZE);
        assert!(allocated >= now_used);
        fix_free_payload_at(ErtsAlcType::MONITOR, payload);
        assert_eq!(fix_bytes(ErtsAlcType::MONITOR, 1).unwrap().1, used);
    });
    for allocation_type in [
        ErtsAlcType::MONITOR_TAG,
        ErtsAlcType::MONITOR_EXT,
        ErtsAlcType::MONITOR_SUSPEND,
        ErtsAlcType::ALIAS,
    ] {
        assert_eq!(allocation_type.allocator_name(), "std_alloc");
        assert_eq!(allocation_type.fix_index(), None);
    }
}

const MIND: ErtsAlcType = ErtsAlcType::MINDIRECTION;

fn mindirection_used_on_1() -> usize {
    fix_bytes(MIND, 1).unwrap().1
}

/// A free from another scheduler queues the block for its owner (`erts_alcu_free_thr_pref`);
/// the owner's `erts_alcu_check_delayed_dealloc` lists it again only after thread progress
/// (`ddq_check_incoming`), which cannot pass while the owner runs.
#[test]
fn erts_free_of_a_fixed_size_type_returns_the_block_to_its_list() {
    start_test_schedulers(2);
    let (address, used) = run_on_scheduler(1, move || {
        let first = erts_alloc_fnf(MIND, MAGIC_INDIRECTION_SIZE).unwrap();
        erts_free(MIND, first);
        let second = erts_alloc_fnf(MIND, MAGIC_INDIRECTION_SIZE).unwrap();
        assert_eq!(first, second);
        let used = mindirection_used_on_1();
        let address = second.as_ptr() as usize;
        run_on_scheduler(2, move || {
            assert_eq!(thread_alloc_ix(), 2);
            erts_free(MIND, NonNull::new(address as *mut u8).unwrap());
        });
        // Queued on this owner, still counted as used.
        assert_eq!(mindirection_used_on_1(), used);
        let mut status = DdStatus::default();
        allocator_for(MIND)
            .unwrap()
            .handle_owner_work(1, &mut status);
        assert!(status.need_thr_progress);
        assert_eq!(mindirection_used_on_1(), used);
        (address, used)
    });
    wait_for_thread_progress();
    let deadline = Instant::now() + Duration::from_secs(30);
    while run_on_scheduler(1, mindirection_used_on_1) != used - MAGIC_INDIRECTION_SIZE {
        assert!(Instant::now() < deadline, "the owner kept the foreign free");
        std::thread::sleep(Duration::from_millis(1));
    }
    run_on_scheduler(1, move || {
        let third = erts_alloc_fnf(MIND, MAGIC_INDIRECTION_SIZE).unwrap();
        assert_eq!(third.as_ptr() as usize, address);
        erts_free(MIND, third);
    });
}

#[test]
fn ets_and_driver_blocks_round_trip_without_prefix() {
    run_on_scheduler(1, || {
        const SMALL_BYTES: usize = size_of::<[u64; 8]>();
        const LARGE_BYTES: usize = size_of::<[u64; 96 * 1024]>();
        let mut ets_ptrs = Vec::new();
        for i in 0..80_u64 {
            let p = ets_alloc_words(8);
            for (w, word) in words(p, 8).iter_mut().enumerate() {
                *word = i * 100 + w as u64;
            }
            ets_ptrs.push(NonNull::new(p.cast::<u8>()).unwrap());
        }
        let grown = erts_realloc(ErtsAlcType::DB_TERM, ets_ptrs[0], LARGE_BYTES);
        ets_ptrs[0] = grown;
        for (w, word) in words(grown.as_ptr().cast(), 8).iter().enumerate() {
            assert_eq!(*word, w as u64);
        }
        let shrunk = erts_realloc(ErtsAlcType::DB_TERM, ets_ptrs[0], SMALL_BYTES);
        ets_ptrs[0] = shrunk;
        for (w, word) in words(shrunk.as_ptr().cast(), 8).iter().enumerate() {
            assert_eq!(*word, w as u64);
        }
        for block in ets_ptrs {
            erts_free(ErtsAlcType::DB_TERM, block);
        }

        let drv = driver_alloc(24);
        assert!(!drv.is_null());
        let values = [
            0x1122_3344_5566_7788,
            0x99aa_bbcc_ddee_ff00,
            0xdead_beef_cafe_babe,
        ];
        words(drv.cast(), 3).copy_from_slice(&values);
        let drv2 = driver_realloc(drv, 768 * 1024);
        assert!(!drv2.is_null());
        assert_eq!(&*words(drv2.cast(), 3), &values);
        // A thread without an allocator instance frees it: queued for this scheduler.
        let addr = drv2 as usize;
        std::thread::spawn(move || driver_free(addr as *mut u8))
            .join()
            .unwrap();
    });
}

/// `struct binary_internals` and `orig_size` sit at the allocator payload address of
/// every Binary variant, the bytes right after them (`offsetof(Binary, orig_bytes)`).
#[test]
fn binary_header_is_the_allocator_payload() {
    run_on_scheduler(1, || {
        let allocators = allocator_for(ErtsAlcType::BINARY).unwrap();
        let blocks = |info: &arinsal_alloc::alloc_util::AllocatorInfo| {
            (
                info.mbcs.blocks_no() + info.sbcs.blocks_no(),
                info.mbcs.blocks_size() + info.sbcs.blocks_size(),
            )
        };
        for (flags, size) in [(0, 40), (BIN_FLAG_DRV, 40)] {
            let (count, bytes) = blocks(&allocators.info(1, false));
            let block = BinaryBlock::new(size, flags, size);
            let header = block.header_ptr();
            assert_eq!(header as usize % 8, 0);
            let word = |index: usize| block.view().load(index, Ordering::Relaxed).unwrap();
            assert_eq!(word(0), flags);
            assert_eq!(word(1), size as u64);
            assert_eq!(word(2), 1);
            assert_eq!(word(3), size as u64);
            assert_eq!(block.bytes().as_ptr() as usize - header as usize, 32);
            // The one block allocated is at least the header and the bytes.
            let (now_count, now_bytes) = blocks(&allocators.info(1, false));
            assert_eq!(now_count, count + 1);
            assert!(now_bytes - bytes >= 32 + size);
        }
    });
}

/// One type of each delayed-dealloc allocator: sl, std, ll, eheap, ets, fix, binary, driver.
const DD_TYPES: [ErtsAlcType; 8] = [
    ErtsAlcType::SAVED_ESTACK,
    ErtsAlcType::REG_PROC,
    ErtsAlcType::MODULE_TABLE,
    ErtsAlcType::HEAP,
    ErtsAlcType::DB_TERM,
    ErtsAlcType::PROC,
    ErtsAlcType::BINARY,
    ErtsAlcType::DRV,
];

/// The size of a test block of `ty`: a fixed-size type is allocated with its type size, as
/// `fix_cpool_alloc` asserts (`size == fix->type_size`).
fn dd_block_size(ty: ErtsAlcType) -> usize {
    if ty == ErtsAlcType::PROC {
        arinsal_alloc::typed::PROC_SIZE
    } else {
        64
    }
}

/// Blocks of each [`DD_TYPES`] allocator on instance `ix`.
fn dd_blocks(ix: usize) -> Vec<usize> {
    DD_TYPES
        .iter()
        .map(|&ty| {
            let info = allocator_for(ty).unwrap().info(ix, false);
            info.mbcs.blocks_no() + info.sbcs.blocks_no()
        })
        .collect()
}

fn dd_blocks_on_1() -> Vec<usize> {
    dd_blocks(1)
}

/// The free blocks of a fixed-size type go back to their carrier some seconds after their last use,
/// also while the scheduler always has other aux work (`handle_fix_alloc`, erl_process.c).
#[test]
fn a_busy_scheduler_gives_back_free_fixed_size_blocks() {
    let before = run_on_scheduler(1, || dd_blocks(1));
    run_on_scheduler(1, || {
        let size = dd_block_size(ErtsAlcType::PROC);
        let blocks = [(); 40].map(|()| erts_alloc_fnf(ErtsAlcType::PROC, size).unwrap());
        for block in blocks {
            erts_free(ErtsAlcType::PROC, block);
        }
    });
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    run_on_scheduler(1, || ());
                }
            });
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut now = run_on_scheduler(1, dd_blocks_on_1);
        while now != before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
            now = run_on_scheduler(1, dd_blocks_on_1);
        }
        done.store(true, Ordering::Relaxed);
        assert_eq!(now, before);
    });
}

/// Port of `erts_alloc_register_scheduler` / `erts_alloc_register_delayed_dealloc_handler_thread`
/// (`erl_alloc.c:1927-1971`), OTP-29.1.1: `deallctr[]` of a scheduler and of the aux thread holds
/// the `tspec->enabled && tspec->dd` allocators, so a free queued on their instance is handled
/// by their delayed-dealloc aux work.
#[test]
fn deallctr_registers_only_dd_allocators_and_drains_foreign_frees() {
    let expected = [
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "binary_alloc",
        "driver_alloc",
    ];
    for (ty, name) in DD_TYPES.iter().zip(expected) {
        assert_eq!(ty.allocator_name(), name);
    }
    // Scheduler 1 owns the blocks; a thread without an instance frees them.
    let (before, addresses) = run_on_scheduler(1, || {
        let before = dd_blocks(1);
        let addresses: Vec<usize> = DD_TYPES
            .iter()
            .map(|&ty| erts_alloc_fnf(ty, dd_block_size(ty)).unwrap().as_ptr() as usize)
            .collect();
        (before, addresses)
    });
    std::thread::spawn(move || {
        for (&ty, address) in DD_TYPES.iter().zip(addresses) {
            erts_free(ty, NonNull::new(address as *mut u8).unwrap());
        }
    })
    .join()
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while run_on_scheduler(1, dd_blocks_on_1) != before {
        assert!(Instant::now() < deadline, "scheduler 1 kept foreign frees");
        std::thread::sleep(Duration::from_millis(1));
    }
    // Instance 0 belongs to the aux thread, which handles frees a scheduler queued there. The
    // other threads without an instance share it, so its counts only bound ours from above.
    let before = dd_blocks(0);
    let addresses: Vec<usize> = DD_TYPES
        .iter()
        .map(|&ty| erts_alloc_fnf(ty, dd_block_size(ty)).unwrap().as_ptr() as usize)
        .collect();
    run_on_scheduler(1, move || {
        for (&ty, address) in DD_TYPES.iter().zip(addresses) {
            erts_free(ty, NonNull::new(address as *mut u8).unwrap());
        }
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    while dd_blocks(0)
        .iter()
        .zip(&before)
        .any(|(now, before)| now > before)
    {
        assert!(
            Instant::now() < deadline,
            "the aux thread kept foreign frees: {before:?} -> {:?}",
            dd_blocks(0)
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// temp_alloc has no delayed dealloc: a block goes back to the calling thread's instance at once.
#[test]
fn erts_free_returns_tmp_blocks_to_the_current_instance() {
    run_on_scheduler(1, || {
        let ty = ErtsAlcType::TMP;
        let ix = thread_alloc_ix();
        let allocators = allocator_for(ty).unwrap();
        let blocks_size = || {
            let info = allocators.info(ix, false);
            info.mbcs.blocks_size() + info.sbcs.blocks_size()
        };
        let bytes = blocks_size();
        for size in [160, 1024 * 1024] {
            let block = erts_alloc_fnf(ty, size).unwrap();
            assert!(blocks_size() > bytes);
            erts_free(ty, block);
            assert_eq!(blocks_size(), bytes);
        }
    });
}

#[test]
fn binary_alloc_reuses_a_block_freed_on_its_scheduler() {
    run_on_scheduler(1, || {
        let ty = ErtsAlcType::BINARY;
        let allocators = allocator_for(ty).unwrap();
        let bytes = BinaryBlock::HEADER_WORDS * size_of::<u64>() + 1024;
        let before = allocators.info(1, false).mbcs.blocks_no();
        let first = erts_alloc_fnf(ty, bytes).unwrap();
        erts_free(ty, first);
        // Freed on its own instance at once, nothing queued.
        assert_eq!(allocators.info(1, false).mbcs.blocks_no(), before);
        let second = erts_alloc_fnf(ty, bytes).unwrap();
        assert_eq!(second, first);
        erts_free(ty, second);
    });
}
