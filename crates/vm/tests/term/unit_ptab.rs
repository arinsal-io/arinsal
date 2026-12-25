//! Unit tests of `arinsal_term::ptab` (erl_ptab.h/.c), on the runtime of the one VM image.

use arinsal_alloc::typed::{ErtsAlcType, allocator_info};
use arinsal_term::Term;
use arinsal_term::ptab::{ErtsPTab, ErtsPTabElementCommon, INVALID_PID, PTAB_INVALID_DATA};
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
fn table_block_bytes(create: impl FnOnce() -> ErtsPTab) -> (ErtsPTab, usize) {
    let before = ll_alloc_blocks_size();
    let table = create();
    (table, ll_alloc_blocks_size() - before)
}

pub(crate) fn table(size: u32, legacy: bool) -> ErtsPTab {
    ErtsPTab::erts_ptab_init_table(ErtsAlcType::PROC_TABLE, &INVALID, size, legacy)
}

/// `erts_ptab_new_element` of a fresh element whose `init_ptab_el` writes the pid of the
/// identifier data, as `erl_create_process` does; the identifier data, or `None` when full.
fn new_element(table: &ErtsPTab) -> Option<u64> {
    let element = Box::into_raw(Box::new(ErtsPTabElementCommon::new()));
    let mut data = None;
    let init_ptab_el = |d| {
        data = Some(d);
        let id = Term::pid_from_pixdata(table.r.o.data2pixdata(d));
        // SAFETY: the element is still unpublished.
        unsafe { ErtsPTabElementCommon::init_id(element, id.tagged_word()) };
    };
    // SAFETY: the leaked element is ours and never freed.
    let entered = unsafe { table.erts_ptab_new_element(element, init_ptab_el) };
    assert_eq!(entered, data.is_some());
    data
}

/// The tables are created where erl_init's `erts_init_process` and `init_io` create them: after
/// `erl_init`, before `erts_start_schedulers` starts the scheduler, aux, poll and dirty threads
/// whose thread-progress data (`ERTS_ALC_T_THR_PRGR_DATA`) also lands on `ll_alloc`.
#[test]
fn table_words_match_erts_aligned_allocation_sizes() {
    arinsal_vm::nif_test_support::erl_init_test_runtime();
    let (process, process_bytes) = table_block_bytes(|| table(1 << 20, false));
    let (port, port_bytes) = table_block_bytes(|| {
        ErtsPTab::erts_ptab_init_table(ErtsAlcType::PORT_TABLE, &INVALID, 1 << 20, true)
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
    assert_eq!(process.erts_ptab_mem_size(), 12 << 20);
    assert_eq!(port.erts_ptab_mem_size(), 8 << 20);
    assert_eq!(process.r.o.tab().len(), 1 << 20);
    assert_eq!(port.r.o.tab().len(), 1 << 20);
    assert_eq!(process.r.o.tab().as_ptr().addr() % 64, 0);
    assert_eq!(port.r.o.tab().as_ptr().addr() % 64, 0);
}

/// The legacy allocator searches from `last_data`; `erts_ptab_test_next_id` moves it, and the
/// slot of the next data still being in use sends the search to the next free slot.
#[test]
fn legacy_allocator_searches_from_last_data() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let table = table(16, true);
    assert_eq!(new_element(&table), Some(0));
    assert_eq!(table.erts_ptab_test_next_id(true, 15), 17);
    assert_eq!(new_element(&table), Some(17));
    assert_eq!(table.erts_ptab_count(), 2);
}

#[test]
fn permutation_round_trips() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    for size in [16, 1024, 1 << 20] {
        let table = table(size, false);
        let o = &table.r.o;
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
            let pixdata = o.data2pixdata(data);
            assert_eq!(o.pixdata2data(pixdata), data);
            assert_eq!(o.pixdata2pix(pixdata), o.data2pix(data));
        }
        let mut seen = vec![false; o.max() as usize];
        for data in 0..u64::from(o.max().min(1 << 16)) {
            assert!(!std::mem::replace(
                &mut seen[o.data2pix(data) as usize],
                true
            ));
        }
    }
}

#[test]
fn ring_hands_out_sequential_then_recycled_data() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let table = table(16, false);
    let first: Vec<u64> = (0..16).map(|_| new_element(&table).unwrap()).collect();
    assert_eq!(first, (0..16).collect::<Vec<_>>());
    assert_eq!(new_element(&table), None);
    let pid = |data: u64| Term::pid_from_pixdata(table.r.o.data2pixdata(data));
    table.erts_ptab_delete_element(pid(5));
    assert_eq!(new_element(&table), Some(21));
    table.erts_ptab_delete_element(pid(21));
    assert_eq!(table.erts_ptab_test_next_id(true, 99), 101);
    assert_eq!(new_element(&table), Some(101));
}

#[test]
fn rounding_matches_erts() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    assert_eq!(table(1_048_576, false).r.o.max(), 1_048_576);
    assert_eq!(table(1000, false).r.o.max(), 1024);
    assert_eq!(table(1025, false).r.o.max(), 2048);
    assert_eq!(table(1025, false).erts_ptab_max(), 2048);
}

#[test]
fn init_table_zeroes_slots_and_starts_the_ring_at_zero() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    for size in [16, 64, 1024, 1 << 16] {
        let table = table(size, false);
        assert!(
            table
                .r
                .o
                .tab()
                .iter()
                .all(|slot| slot.load(Ordering::Relaxed).is_null())
        );
        assert_eq!(table.erts_ptab_test_next_id(false, 0), 0);
        assert_eq!(table.erts_ptab_count(), 0);
    }
}

/// Resident bytes of this process.
#[cfg(target_os = "linux")]
fn resident() -> usize {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
    let pages: usize = statm.split(' ').nth(1).unwrap().parse().unwrap();
    pages * arinsal_alloc::raw::page_size()
}

/// Resident bytes that a process and a port table of 2^20 slots (24 MiB) add with 1000
/// identifiers each, after every slot was read.
#[cfg(target_os = "linux")]
fn resident_of_big_tables() -> usize {
    let before = resident();
    let process = table(1 << 20, false);
    let port = table(1 << 20, true);
    for data in 0..1000 {
        assert_eq!(new_element(&process), Some(data));
        assert_eq!(new_element(&port), Some(data));
    }
    for table in [&process, &port] {
        let used = table
            .r
            .o
            .tab()
            .iter()
            .filter(|slot| !slot.load(Ordering::Relaxed).is_null())
            .count();
        assert_eq!(used, 1000);
    }
    resident().saturating_sub(before)
}

/// docs/runtime/resident-memory.md: a table takes memory for the slots its identifiers used.
#[cfg(target_os = "linux")]
#[test]
fn unused_slots_take_no_memory() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    // The first round also counts the code it runs for the first time (translated code when the
    // test runs in an emulator).
    let first = resident_of_big_tables();
    let added = resident_of_big_tables();
    assert!(added < 2 << 20, "{added}, first {first}");
}

/// Several laps of the ring with elements deleted out of order: every identifier is the one the
/// ring of erts, which holds the data itself, hands out.
#[test]
fn ring_words_follow_erts_over_several_laps() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let table = table(64, false);
    let mut ring: std::collections::VecDeque<u64> = (0..64).collect();
    let mut live = Vec::new();
    let mut state = 1_u64;
    for _ in 0..2000 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        if live.is_empty() || (live.len() < 64 && state >> 63 == 0) {
            let data = new_element(&table).unwrap();
            assert_eq!(Some(data), ring.pop_front());
            live.push(data);
        } else {
            let data = live.swap_remove((state >> 40) as usize % live.len());
            table.erts_ptab_delete_element(Term::pid_from_pixdata(table.r.o.data2pixdata(data)));
            ring.push_back(data + 64);
        }
        let next = ring.front().map(|&data| i64::try_from(data).unwrap());
        assert_eq!(
            table.erts_ptab_test_next_id(false, 0),
            next.unwrap_or(i64::try_from(PTAB_INVALID_DATA).unwrap())
        );
    }
}

pub(crate) fn delete(table: &ErtsPTab, data: u64) {
    table.erts_ptab_delete_element(Term::pid_from_pixdata(table.r.o.data2pixdata(data)));
}

/// A whole release pass.
pub(crate) fn release(table: &ErtsPTab) {
    let mut next = Some(0);
    while let Some(first) = next {
        next = table.release_unused(first);
    }
}

/// Release passes between inserts and deletes out of order, over several laps of a ring of
/// eight blocks: blocks turn to their short form and back, and every identifier is the one the
/// ring of erts hands out.
#[test]
fn ring_order_survives_release_passes() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    const SIZE: u64 = 1 << 16;
    let table = table(SIZE as u32, false);
    let mut ring: std::collections::VecDeque<u64> = (0..SIZE).collect();
    let mut live = Vec::new();
    let mut state = 1_u64;
    for step in 0..400_000 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        if live.is_empty() || (live.len() < 300 && state >> 63 == 0) {
            let data = new_element(&table).unwrap();
            assert_eq!(Some(data), ring.pop_front());
            live.push(data);
        } else {
            let data = live.swap_remove((state >> 40) as usize % live.len());
            delete(&table, data);
            ring.push_back(data + SIZE);
        }
        if step % 9001 == 0 {
            release(&table);
            assert_eq!(table.erts_ptab_count(), live.len());
        }
    }
    release(&table);
    assert_eq!(
        table.erts_ptab_test_next_id(false, 0),
        i64::try_from(ring[0]).unwrap()
    );
}

/// Tables smaller than a page of slots or a ring block.
#[test]
fn release_passes_leave_small_tables_alone() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    for (size, legacy) in [(16, false), (1024, false), (1024, true), (4096, false)] {
        let table = table(size, legacy);
        let size = u64::from(size);
        for data in 0..size {
            assert_eq!(new_element(&table), Some(data));
            delete(&table, data);
            release(&table);
        }
        assert_eq!(new_element(&table), Some(size));
        release(&table);
        assert_eq!(table.erts_ptab_count(), 1);
    }
}

/// A block whose identifiers lie too far apart for the short form keeps its words.
#[test]
fn a_block_of_scattered_identifiers_stays_open() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    const SIZE: u64 = 1 << 14;
    let table = table(SIZE as u32, false);
    let low: Vec<u64> = (0..SIZE / 2)
        .map(|_| new_element(&table).unwrap())
        .collect();
    table.erts_ptab_test_next_id(true, 1 << 40);
    let high: Vec<u64> = (0..SIZE / 2)
        .map(|_| new_element(&table).unwrap())
        .collect();
    assert_eq!(new_element(&table), None);
    let mut expected = Vec::new();
    for (&low, &high) in low.iter().zip(&high) {
        for data in [low, high] {
            delete(&table, data);
            expected.push(data + SIZE);
        }
    }
    release(&table);
    let again: Vec<u64> = (0..SIZE).map(|_| new_element(&table).unwrap()).collect();
    assert_eq!(again, expected);
}

/// Elements enter and leave on four threads while another runs release passes: no slot and no
/// identifier is lost.
#[test]
fn release_passes_run_beside_inserts_and_deletes() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let table = &table(1 << 16, false);
    let done = &std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(move || {
                let mut live = std::collections::VecDeque::new();
                for n in 0..200_000_u64 {
                    let data = new_element(table).unwrap();
                    let slot = table.erts_ptab_pix2intptr(table.r.o.data2pix(data));
                    live.push_back((data, slot, slot.load(Ordering::Relaxed)));
                    if live.len() > (n % 97) as usize {
                        let (data, slot, element) = live.pop_front().unwrap();
                        assert_eq!(slot.load(Ordering::Relaxed), element);
                        delete(table, data);
                    }
                }
                for (data, ..) in live {
                    delete(table, data);
                }
                done.fetch_add(1, Ordering::Relaxed);
            });
        }
        while done.load(Ordering::Relaxed) < 4 {
            release(table);
        }
    });
    assert_eq!(table.erts_ptab_count(), 0);
    let mut seen = vec![false; 1 << 16];
    for _ in 0..1 << 16 {
        let data = new_element(table).unwrap();
        assert!(!std::mem::replace(
            &mut seen[table.r.o.data2pix(data) as usize],
            true
        ));
    }
    assert_eq!(new_element(table), None);
}

/// docs/runtime/resident-memory.md: a table whose every slot was used once takes memory for the
/// elements it holds.
#[cfg(target_os = "linux")]
#[test]
fn slots_used_once_give_their_memory_back() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let lap = || {
        let before = resident();
        let (process, port) = (table(1 << 20, false), table(1 << 20, true));
        let kept: Vec<u64> = (0..500).map(|_| new_element(&process).unwrap()).collect();
        // One element for all the slots: they are deleted before the next is entered.
        for _ in 0..(1 << 20) + 1000 {
            for table in [&process, &port] {
                let element = Box::new(ErtsPTabElementCommon::new());
                let element = Box::leak(element) as *mut ErtsPTabElementCommon;
                let mut entered = 0;
                let init = |data| {
                    entered = data;
                    let id = Term::pid_from_pixdata(table.r.o.data2pixdata(data));
                    // SAFETY: the element is still unpublished.
                    unsafe { ErtsPTabElementCommon::init_id(element, id.tagged_word()) };
                };
                // SAFETY: the element is ours until it is deleted below.
                assert!(unsafe { table.erts_ptab_new_element(element, init) });
                delete(table, entered);
                // SAFETY: the table no longer refers to the element, and no one else saw it.
                drop(unsafe { Box::from_raw(element) });
            }
        }
        let used = resident().saturating_sub(before);
        release(&process);
        release(&port);
        for data in &kept {
            let slot = process.erts_ptab_pix2intptr(process.r.o.data2pix(*data));
            assert!(!slot.load(Ordering::Relaxed).is_null());
        }
        (used, resident().saturating_sub(before))
    };
    lap();
    let (used, left) = lap();
    assert!(used > 20 << 20, "{used}");
    assert!(left < 4 << 20, "{left} of {used}");
}
