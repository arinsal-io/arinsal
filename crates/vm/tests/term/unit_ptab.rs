//! Unit tests of `arinsal_term::ptab` (erl_ptab.h/.c), on the runtime of the one VM image.

use arinsal_alloc::typed::{ErtsAlcType, allocator_info};
use arinsal_term::ptab::{
    ErtsPTabElementCommon, INVALID_PID, PTAB_INVALID_DATA, PTAB_MAX_SIZE, PtabIdRing, PtabLayout,
};
use similar_asserts::assert_eq;
use std::sync::atomic::Ordering;

static INVALID: ErtsPTabElementCommon = ErtsPTabElementCommon::invalid(INVALID_PID);

/// Block bytes of `ll_alloc`, whose one instance (`thr_spec = 0`, erl_alloc.c
/// `set_default_ll_alloc_opts`) every thread shares (`erlang:system_info({allocator, ll_alloc})`).
fn ll_alloc_blocks_size() -> usize {
    let info = allocator_info("ll_alloc", 0, false).unwrap();
    info.mbcs.blocks_size() + info.sbcs.blocks_size()
}

/// `ll_alloc` block bytes a table creation added: the one `erts_alloc_permanent_cache_aligned`
/// block of `erts_ptab_init_table`, at most one cache line of alignment and the block header
/// above its `alloc_sz`.
fn table_block_bytes(create: impl FnOnce() -> PtabIdRing) -> (PtabIdRing, usize) {
    let before = ll_alloc_blocks_size();
    let table = create();
    (table, ll_alloc_blocks_size() - before)
}

/// The tables are created where erl_init's `erts_init_process` and `init_io` create them: after
/// `erl_init`, before `erts_start_schedulers` starts the scheduler, aux, poll and dirty threads
/// whose thread-progress data (`ERTS_ALC_T_THR_PRGR_DATA`) also lands on `ll_alloc`.
#[test]
fn table_words_match_erts_aligned_allocation_sizes() {
    arinsal_vm::nif_test_support::erl_init_test_runtime();
    let (process, process_bytes) =
        table_block_bytes(|| PtabIdRing::new_table(ErtsAlcType::PROC_TABLE, 1 << 20, &INVALID));
    let (port, port_bytes) = table_block_bytes(|| {
        PtabIdRing::new_legacy_table(ErtsAlcType::PORT_TABLE, 1 << 20, &INVALID)
    });
    // `tab` plus the word-sized `free_id_data` ring; the legacy port table has only `tab`.
    assert!(
        (16 << 20..(16 << 20) + 128).contains(&process_bytes),
        "{process_bytes}"
    );
    assert!(
        (8 << 20..(8 << 20) + 128).contains(&port_bytes),
        "{port_bytes}"
    );
    assert_eq!(process.mem_size(), 12 << 20);
    assert_eq!(port.mem_size(), 8 << 20);
    assert_eq!(process.process_slot_count(), 1 << 20);
    assert_eq!(port.process_slot_count(), 1 << 20);
    assert_eq!(port.free_id_bytes(), 0);
    assert_eq!((process.process_slot(0).unwrap().as_ptr() as usize) % 64, 0);
    assert_eq!((port.process_slot(0).unwrap().as_ptr() as usize) % 64, 0);
}

#[test]
fn legacy_allocator_restarts_from_last_data_after_slot_contention() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let table = PtabIdRing::new_legacy_table(ErtsAlcType::PORT_TABLE, 16, &INVALID);
    assert!(table.reserve_count());
    assert_eq!(table.reserve_legacy_slot(Some(1)), Some(0));
    table.test_next_legacy_id(true, 15);
    assert!(table.reserve_count());
    assert_eq!(table.reserve_legacy_slot(Some(1)), None);
    assert_eq!(table.reserve_legacy_slot(None), Some(17));
    assert_eq!(table.count(), 2);
}

#[test]
fn slot_chunks_walk_the_table_words_in_index_order() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let table = PtabIdRing::new_table(ErtsAlcType::PROC_TABLE, 64, &INVALID);
    for (marker, pix) in (1_usize..).zip([0, 5, 8, 13, 63]) {
        table.process_slot_store(pix, marker as *mut (), Ordering::Relaxed);
    }
    for first in [0_u32, 5, 8, 13, 60] {
        let seen: Vec<(u32, usize)> = table
            .process_slot_chunks(first)
            .flatten()
            .zip(first..table.process_slot_count())
            .filter_map(|(slot, pix)| {
                let word = slot.load(Ordering::Relaxed) as usize;
                (word != 0).then_some((pix, word))
            })
            .collect();
        let want: Vec<(u32, usize)> = [(0, 1), (5, 2), (8, 3), (13, 4), (63, 5)]
            .into_iter()
            .filter(|&(pix, _)| pix >= first)
            .collect();
        assert_eq!(seen, want, "scan from {first}");
    }
    let ports = PtabIdRing::new(ErtsAlcType::PORT_TABLE, 64);
    assert_eq!(ports.process_slot_chunks(0).count(), 0);
}

#[test]
fn permutation_round_trips() {
    for size in [16, 1024, 1 << 20, PTAB_MAX_SIZE] {
        let layout = PtabLayout::new(size);
        for data in [
            0,
            1,
            7,
            8,
            131_071,
            131_072,
            1_048_585,
            PTAB_INVALID_DATA - 5,
        ] {
            let pixdata = layout.data2pixdata(data);
            assert_eq!(layout.pixdata2data(pixdata), data);
            assert_eq!(layout.pixdata2pix(pixdata), layout.data2pix(data));
        }
        let mut seen = vec![false; layout.max() as usize];
        for dix in 0..layout.max().min(1 << 16) {
            let data = layout.initial_free_id_data(dix);
            assert!(!std::mem::replace(
                &mut seen[layout.data2pix(data) as usize],
                true
            ));
        }
    }
}

#[test]
fn ring_hands_out_sequential_then_recycled_data() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let ring = PtabIdRing::new(ErtsAlcType::PROC_TABLE, 16);
    let first: Vec<u64> = (0..16).map(|_| ring.reserve().unwrap()).collect();
    assert_eq!(first, (0..16).collect::<Vec<_>>());
    assert_eq!(ring.reserve(), None);
    ring.release(5);
    assert_eq!(ring.reserve(), Some(21));
    assert_eq!(
        ring.test_next_id(true, 99, |pix| pix != ring.layout().data2pix(5)),
        101
    );
}

#[test]
fn rounding_matches_erts() {
    assert_eq!(PtabLayout::new(1_048_576).max(), 1_048_576);
    assert_eq!(PtabLayout::new(1000).max(), 1024);
    assert_eq!(PtabLayout::new(1025).max(), 2048);
    assert_eq!(PtabLayout::new(u32::MAX).max(), PTAB_MAX_SIZE);
}

#[test]
fn init_table_populates_free_ring_and_zeroes_slots() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    for size in [16, 64, 1024, 1 << 16] {
        let table = PtabIdRing::new_table(ErtsAlcType::PROC_TABLE, size, &INVALID);
        let layout = table.layout();
        for pix in 0..layout.max() {
            assert!(
                table
                    .process_slot_load(pix, Ordering::Relaxed)
                    .unwrap()
                    .is_null()
            );
        }
        for dix in 0..layout.max() {
            assert_eq!(
                table.load_ring_word(dix, Ordering::Relaxed),
                layout.initial_free_id_data(dix)
            );
        }
    }
}
