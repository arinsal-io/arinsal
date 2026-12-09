//! Tests of `arinsal_alloc::alloc_util` carriers (erl_alloc_util.c carrier pool, abandonment,
//! `ABLK_TO_MBC`, delayed carrier deallocation and the yielding blockscan of
//! `erts_alcu_gather_*`), on the schedulers of the one VM image. Each instance is used by the
//! scheduler that owns it, through short misc aux work jobs.

use arinsal_alloc::alloc_util::{
    AllocUtilOptions, AllocatorInfo, BlockscanOp, CRR_ALCTR_FLG_HOMECOMING, CRR_ALCTR_FLG_IN_POOL,
    CRR_ALCTR_FLG_MASK, Strategy, erts_ablk_to_mbc, erts_alc_cc_giga_val, erts_alc_cc_val,
    erts_alcu_test, erts_crr_allctr,
};
use arinsal_alloc::instances::{InstanceAllocation, ThreadSpecificAllocators};
use arinsal_alloc::typed::BlockscanState;
use arinsal_alloc::{ALLOCATOR_COUNT, AM_SYSTEM_ATOM_INDEX, DdStatus};
use arinsal_vm::nif_test_support::{
    run_on_scheduler, start_test_schedulers, wait_for_thread_progress,
};
use std::sync::Arc;

/// Normal schedulers of the test runtime (`+S 3`): scheduler `n` owns instance `n`.
const SCHEDULERS: usize = 3;

/// `erts_alcu_test` op 0x016: `ABLK_HDR_SZ`.
fn ablk_hdr_sz() -> usize {
    erts_alcu_test(0x016, 0, 0)
}

/// `1 << ERTS_MMAP_SUPERALIGNED_BITS` (erl_mmap.h): the `SACRR_UNIT_SZ` of carrier offsets.
const SACRR_UNIT_SZ: usize = 1 << arinsal_alloc::raw::ERTS_MMAP_SUPERALIGNED_BITS;

fn allocators(options: AllocUtilOptions) -> Arc<ThreadSpecificAllocators> {
    start_test_schedulers(SCHEDULERS);
    Arc::new(ThreadSpecificAllocators::new(
        SCHEDULERS + 1,
        true,
        Strategy::AoffCbf,
        options,
    ))
}

/// Run `f` on scheduler `ix`, the owner of instance `ix`.
fn on<R: Send + 'static>(
    allocators: &Arc<ThreadSpecificAllocators>,
    ix: usize,
    f: impl FnOnce(&ThreadSpecificAllocators) -> R + Send + 'static,
) -> R {
    let allocators = Arc::clone(allocators);
    run_on_scheduler(ix, move || f(&allocators))
}

fn payload(allocators: &ThreadSpecificAllocators, handle: InstanceAllocation) -> usize {
    allocators.allocation_ptr(handle).unwrap() as usize
}

/// The carrier of the live block at `payload`: `ABLK_TO_MBC(UMEM2BLK(payload))`.
fn carrier_of(payload: usize) -> usize {
    erts_ablk_to_mbc(payload - ablk_hdr_sz())
}

/// `(owner Allctr_t, ERTS_CRR_ALCTR_FLG_*)` of `crr->allctr`.
fn crr_owner(crr: usize) -> (usize, usize) {
    let word = erts_crr_allctr(crr);
    (word & !CRR_ALCTR_FLG_MASK, word & CRR_ALCTR_FLG_MASK)
}

fn pooled(info: &AllocatorInfo) -> usize {
    info.mbcs_pool.unwrap().carriers
}

/// Carrier deallocations the instance made (`sys_free` + `mseg_dealloc` calls).
fn carrier_frees(info: &AllocatorInfo) -> u64 {
    info.calls.sys_free + info.calls.mseg_dealloc
}

/// One `erts_alcu_check_delayed_dealloc` pass on the owner.
fn owner_pass(allocators: &Arc<ThreadSpecificAllocators>, ix: usize) -> DdStatus {
    on(allocators, ix, move |a| {
        let mut status = DdStatus::default();
        a.handle_owner_work(ix, &mut status).unwrap();
        status
    })
}

/// Owner passes, with thread progress between them, until a pass needs neither more work nor
/// thread progress.
fn drain_on_owner(allocators: &Arc<ThreadSpecificAllocators>, ix: usize) {
    for _ in 0..10_000 {
        let status = owner_pass(allocators, ix);
        if !status.more_work && !status.need_thr_progress {
            return;
        }
        if status.need_thr_progress {
            wait_for_thread_progress();
        }
    }
    panic!("the delayed-dealloc queue of instance {ix} never became idle");
}

#[test]
fn call_counters_are_reported_as_erts_giga_pairs() {
    // `CallCounter_t` (erl_alloc_util.h) is a `Uint64` bumped by `INC_CC`; `erts_alcu_info`
    // reports it as `{alloc, ERTS_ALC_CC_GIGA_VAL(CC), ERTS_ALC_CC_VAL(CC)}`.
    let allocators = allocators(AllocUtilOptions::default());
    let counts = on(&allocators, 1, |a| {
        let before = a.info(1, false).calls;
        let blocks: Vec<_> = (0..1001).map(|_| a.alloc(64).unwrap()).collect();
        for block in blocks {
            a.free(block).unwrap();
        }
        let after = a.info(1, false).calls;
        (before, after)
    });
    let (before, after) = counts;
    similar_asserts::assert_eq!(after.alloc - before.alloc, 1001);
    similar_asserts::assert_eq!(after.free - before.free, 1001);
    similar_asserts::assert_eq!(after.realloc, before.realloc);
    let cc = 3 * 1_000_000_000 + 7;
    similar_asserts::assert_eq!((erts_alc_cc_giga_val(cc), erts_alc_cc_val(cc)), (3, 7));
    similar_asserts::assert_eq!(
        (erts_alc_cc_giga_val(u64::MAX), erts_alc_cc_val(u64::MAX)),
        (18_446_744_073, 709_551_615)
    );
}

fn abandon_options() -> AllocUtilOptions {
    AllocUtilOptions {
        sbct: 1 << 20,
        mmbcs: 64 << 10,
        smbcs: 64 << 10,
        lmbcs: 64 << 10,
        mbcgs: 1,
        acul: 60,
        acful: 40,
        acnl: 1000,
        acfml: 64,
        cpool: Some('H'),
        ..AllocUtilOptions::default()
    }
}

#[test]
fn abandon_limits_come_from_the_acul_options() {
    // `acul`/`acnl`/`acfml` are what `allctr_abandon_limit` and `cpool_init_carrier_limit`
    // compute the limits from; `erts_alcu_info` reports them as given.
    let allocators = allocators(abandon_options());
    let options = on(&allocators, 1, |a| a.info(1, false).options);
    similar_asserts::assert_eq!(
        (options.acul, options.acful, options.acnl, options.acfml),
        (60, 40, 1000, 64)
    );
}

#[test]
fn abandon_decision_from_counters_pools_and_fetches_carriers() {
    let allocators = allocators(abandon_options());
    let (abandoned, plain_frees, fetches, left) = on(&allocators, 1, |a| {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut live: Vec<InstanceAllocation> = Vec::new();
        let (mut abandoned, mut plain_frees) = (0, 0);
        for step in 0..30_000_usize {
            let grow_bias = if (step / 1500) % 2 == 0 { 75 } else { 25 };
            let roll = next() % 100;
            if live.is_empty() || roll < grow_bias {
                let size = 16 + (next() % 3000) as usize;
                live.push(a.alloc(size).unwrap());
            } else if roll % 9 == 0 {
                let at = (next() as usize) % live.len();
                let size = 16 + (next() % 3000) as usize;
                // A block of a carrier in the pool is not reallocated in place.
                if crr_owner(carrier_of(payload(a, live[at]))).1 == 0
                    && let Ok(moved) = a.realloc(live[at], size)
                {
                    live[at] = moved;
                }
            } else {
                let at = (next() as usize) % live.len();
                let victim = live.swap_remove(at);
                let before = pooled(&a.info(1, false));
                a.free(victim).unwrap();
                let after = pooled(&a.info(1, false));
                if after == before {
                    plain_frees += 1;
                } else if after > before {
                    abandoned += 1;
                }
            }
        }
        let fetches = a.info(1, false).mbcs_pool.unwrap().fetch;
        for allocation in live {
            a.free(allocation).unwrap();
        }
        (abandoned, plain_frees, fetches, pooled(&a.info(1, false)))
    });
    assert!(abandoned >= 3, "{abandoned}");
    assert!(plain_frees >= 3000, "{plain_frees}");
    assert!(fetches > 0, "pooled carriers are fetched back");
    similar_asserts::assert_eq!(left, 0);
}

#[test]
#[ignore = "timing: cargo nextest run --release -p arinsal_vm --test alloc abandon_check_bench --run-ignored only --no-capture"]
fn abandon_check_bench() {
    let allocators = allocators(AllocUtilOptions {
        acul: 45,
        acful: 25,
        acnl: 1000,
        acfml: 0,
        mmmbc: 0,
        ..abandon_options()
    });
    let blocks = on(&allocators, 1, |a| {
        let blocks: Vec<_> = (0..2300).map(|_| a.alloc(100).unwrap()).collect();
        let main = carrier_of(payload(a, blocks[0]));
        let mut kept = Vec::new();
        for (index, allocation) in blocks.into_iter().enumerate() {
            if index % 4 == 1 && carrier_of(payload(a, allocation)) != main {
                a.free(allocation).unwrap();
            } else {
                kept.push(allocation);
            }
        }
        similar_asserts::assert_eq!(pooled(&a.info(1, false)), 0);
        kept
    });
    let cycles: usize = std::env::var("FRAG_CYCLES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(500_000);
    let (nanos, carriers, pooled_carriers) = on(&allocators, 1, move |a| {
        let started = std::time::Instant::now();
        for _ in 0..cycles {
            let allocation = a.alloc(100).unwrap();
            a.free(allocation).unwrap();
        }
        let nanos = started.elapsed().as_nanos() as f64;
        let info = a.info(1, false);
        (nanos, info.mbcs.carriers, pooled(&info))
    });
    eprintln!(
        "abandon check: {:.1} ns per alloc+free pair, {carriers} carriers, {pooled_carriers} pooled",
        nanos / cycles as f64,
    );
    on(&allocators, 1, move |a| {
        for block in blocks {
            a.free(block).unwrap();
        }
    });
}

fn migration_options() -> AllocUtilOptions {
    AllocUtilOptions {
        sbct: 256 * 1024,
        mmbcs: 128 * 1024,
        smbcs: 512 * 1024,
        lmbcs: 512 * 1024,
        acul: 60,
        acnl: 8,
        cpool: Some('J'),
        ..Default::default()
    }
}

/// Scheduler 1 fills its main carrier and a 512 KiB carrier with 150 blocks of 4 KiB, then
/// frees from the end until the second carrier is abandoned into the pool. Returns the blocks
/// still live.
fn abandon_second_carrier(allocators: &Arc<ThreadSpecificAllocators>) -> Vec<InstanceAllocation> {
    on(allocators, 1, |a| {
        let mut blocks: Vec<_> = (0..150).map(|_| a.alloc(4096).unwrap()).collect();
        while pooled(&a.info(1, false)) == 0 {
            a.free(blocks.pop().unwrap()).unwrap();
        }
        blocks
    })
}

#[test]
fn ablk_to_mbc_recovers_carrier_across_multi_unit_mbc_and_sbc() {
    let allocators = allocators(migration_options());
    let (one, two) = (allocators.allctr(1), allocators.allctr(2));
    let hdr = ablk_hdr_sz();
    // Blocks past the first superaligned unit of an MBC find their carrier through the offset
    // in their header; every block names instance 1.
    let mut blocks = on(&allocators, 1, move |a| {
        let blocks: Vec<_> = (0..150).map(|_| a.alloc(4096).unwrap()).collect();
        let mut past_first_unit = false;
        for &block in &blocks {
            let user = payload(a, block);
            similar_asserts::assert_eq!(erts_alcu_test(0x025, user, 0), user - hdr);
            let blk = user - hdr;
            let crr = erts_ablk_to_mbc(blk);
            similar_asserts::assert_eq!(erts_alcu_test(0x01c, blk, 0), crr);
            similar_asserts::assert_eq!(crr_owner(crr), (one, 0));
            assert!(erts_alcu_test(0x001, blk, 0) >= 4096);
            past_first_unit |= crr != blk & !(SACRR_UNIT_SZ - 1);
        }
        assert!(
            past_first_unit,
            "expected blocks past the first 16 KiB superaligned unit of an MBC"
        );
        // An SBC block: `BLK_TO_SBC` (op 0x00d) + `crr->allctr`.
        let sbc = a.alloc(300 * 1024).unwrap();
        let blk = payload(a, sbc) - hdr;
        similar_asserts::assert_eq!(erts_alcu_test(0x008, blk, 0), 1);
        let crr = erts_alcu_test(0x00d, 0, blk);
        similar_asserts::assert_eq!(crr_owner(crr), (one, 0));
        assert!(erts_alcu_test(0x001, blk, 0) >= 300 * 1024);
        a.free(sbc).unwrap();
        // Free from the end until the second carrier is abandoned into the pool.
        let mut blocks = blocks;
        while pooled(&a.info(1, false)) == 0 {
            a.free(blocks.pop().unwrap()).unwrap();
        }
        blocks
    });
    // Once pooled, `crr->allctr` names origin 1 with IN_POOL.
    let survivor = blocks.pop().unwrap();
    let survivor_crr = carrier_of(payload(&allocators, survivor));
    similar_asserts::assert_eq!(crr_owner(survivor_crr), (one, CRR_ALCTR_FLG_IN_POOL));
    // Instance 2 has no room for a large block and fetches the carrier from the pool, once
    // thread progress has passed its abandonment.
    wait_for_thread_progress();
    let (occupy, big, fillers, fetches) = on(&allocators, 2, move |a| {
        // The main carrier of instance 2 has no room left for `big`.
        let occupy = a.alloc(110 * 1024).unwrap();
        let big = a.alloc(100 * 1024).unwrap();
        similar_asserts::assert_eq!(carrier_of(payload(a, big)), survivor_crr);
        let fillers: Vec<_> = (0..100).map(|_| a.alloc(1024).unwrap()).collect();
        (
            occupy,
            big,
            fillers,
            a.info(2, false).mbcs_pool.unwrap().fetch,
        )
    });
    similar_asserts::assert_eq!(fetches, 1);
    similar_asserts::assert_eq!(crr_owner(survivor_crr), (two, 0));
    similar_asserts::assert_eq!(on(&allocators, 1, |a| pooled(&a.info(1, false))), 0);
    // Instance 2 frees until it abandons the carrier: back in the pool and sent home, so
    // `crr->allctr` names origin 1 with IN_POOL and HOMECOMING.
    wait_for_thread_progress();
    let last_filler = on(&allocators, 2, move |a| {
        a.free(big).unwrap();
        a.free(occupy).unwrap();
        let mut fillers = fillers;
        let last = fillers.pop().unwrap();
        for filler in fillers {
            a.free(filler).unwrap();
        }
        last
    });
    similar_asserts::assert_eq!(
        crr_owner(survivor_crr),
        (one, CRR_ALCTR_FLG_IN_POOL | CRR_ALCTR_FLG_HOMECOMING)
    );
    similar_asserts::assert_eq!(on(&allocators, 1, |a| pooled(&a.info(1, false))), 1);
    // The origin takes the homecoming carrier and pools it again.
    drain_on_owner(&allocators, 1);
    similar_asserts::assert_eq!(crr_owner(survivor_crr), (one, CRR_ALCTR_FLG_IN_POOL));
    // The origin frees its blocks in place: the emptied carrier leaves the pool.
    let left = on(&allocators, 1, move |a| {
        a.free(survivor).unwrap();
        a.free(last_filler).unwrap();
        for block in blocks {
            a.free(block).unwrap();
        }
        pooled(&a.info(1, false))
    });
    similar_asserts::assert_eq!(left, 0);
}

#[test]
fn emptied_pooled_carrier_waits_on_dc_list_for_thread_progress() {
    let allocators = allocators(migration_options());
    let blocks = abandon_second_carrier(&allocators);
    let (in_pool, home): (Vec<_>, Vec<_>) = blocks
        .into_iter()
        .partition(|&b| crr_owner(carrier_of(payload(&allocators, b))).1 != 0);
    let carrier = carrier_of(payload(&allocators, in_pool[0]));
    // The origin empties its pooled carrier in place: `cpool_delete` stamps it with a later
    // thread progress value, so it waits on `dc_list` instead of being released.
    let (calls, status) = on(&allocators, 1, move |a| {
        let calls = carrier_frees(&a.info(1, false));
        for block in in_pool {
            a.free(block).unwrap();
        }
        let info = a.info(1, false);
        similar_asserts::assert_eq!(pooled(&info), 0);
        similar_asserts::assert_eq!(carrier_frees(&info), calls);
        // A miss in the free blocks takes it back from dc_list.
        let big = a.alloc(200 * 1024).unwrap();
        similar_asserts::assert_eq!(carrier_of(payload(a, big)), carrier);
        a.free(big).unwrap();
        similar_asserts::assert_eq!(carrier_frees(&a.info(1, false)), calls);
        let mut status = DdStatus::default();
        a.handle_owner_work(1, &mut status).unwrap();
        (calls, status)
    });
    // The pending carrier asks for thread progress before it is released.
    assert!(status.need_thr_progress);
    assert!(status.earliest_thr_progress.is_some());
    similar_asserts::assert_eq!(
        on(&allocators, 1, |a| carrier_frees(&a.info(1, false))),
        calls
    );
    drain_on_owner(&allocators, 1);
    similar_asserts::assert_eq!(
        on(&allocators, 1, |a| carrier_frees(&a.info(1, false))),
        calls + 1
    );
    on(&allocators, 1, move |a| {
        for block in home {
            a.free(block).unwrap();
        }
    });
}

#[test]
fn carrier_emptied_by_another_instance_is_sent_home_and_released() {
    let allocators = allocators(migration_options());
    let one = allocators.allctr(1);
    let blocks = abandon_second_carrier(&allocators);
    let (in_pool, home): (Vec<_>, Vec<_>) = blocks
        .into_iter()
        .partition(|&b| crr_owner(carrier_of(payload(&allocators, b))).1 != 0);
    assert!(!in_pool.is_empty());
    let carrier = carrier_of(payload(&allocators, in_pool[0]));
    // `cpool_fetch` takes a carrier only once thread progress has passed its abandonment.
    wait_for_thread_progress();
    // Instance 2 fetches the carrier and frees every block in it inside the window in which a
    // fetched carrier is not abandoned again (`CPOOL_MAX_DISABLE_ABANDON` frees): the empty
    // carrier goes home with HOMECOMING and no IN_POOL.
    let fetches = on(&allocators, 2, move |a| {
        // The main carrier of instance 2 has no room left for `big`.
        let occupy = a.alloc(110 * 1024).unwrap();
        let big = a.alloc(100 * 1024).unwrap();
        similar_asserts::assert_eq!(carrier_of(payload(a, big)), carrier);
        let fetches = a.info(2, false).mbcs_pool.unwrap().fetch;
        a.free(big).unwrap();
        for block in in_pool {
            a.free(block).unwrap();
        }
        a.free(occupy).unwrap();
        fetches
    });
    similar_asserts::assert_eq!(fetches, 1);
    similar_asserts::assert_eq!(crr_owner(carrier), (one, CRR_ALCTR_FLG_HOMECOMING));
    // The origin takes it home and releases it.
    let calls = on(&allocators, 1, |a| {
        let info = a.info(1, false);
        similar_asserts::assert_eq!(pooled(&info), 0);
        carrier_frees(&info)
    });
    drain_on_owner(&allocators, 1);
    similar_asserts::assert_eq!(
        on(&allocators, 1, |a| carrier_frees(&a.info(1, false))),
        calls + 1
    );
    on(&allocators, 1, move |a| {
        for block in home {
            a.free(block).unwrap();
        }
    });
}

/// An allocator of type `name` with one tagged instance per scheduler, living as long as the
/// runtime, as the scan holds `Allctr_t *`.
fn scanned_allocators(
    name: &'static str,
    options: AllocUtilOptions,
) -> &'static ThreadSpecificAllocators {
    start_test_schedulers(SCHEDULERS);
    Box::leak(Box::new(ThreadSpecificAllocators::new_for_type(
        SCHEDULERS + 1,
        true,
        Strategy::AoffCbf,
        options,
        name,
    )))
}

fn on_static<R: Send + 'static>(
    allocators: &'static ThreadSpecificAllocators,
    f: impl FnOnce(&'static ThreadSpecificAllocators) -> R + Send + 'static,
) -> R {
    run_on_scheduler(1, move || f(allocators))
}

/// Run `f` on the test thread, which has no instance of its own and so uses instance 0, the
/// thread-safe instance (`allctr->thread_safe`): a scan of it yields after each carrier.
fn on_instance_zero<R>(
    allocators: &'static ThreadSpecificAllocators,
    f: impl FnOnce(&'static ThreadSpecificAllocators) -> R,
) -> R {
    f(allocators)
}

/// `(atag id, type number, atag term, block size)` of one block a scan visited.
type ScannedBlock = (u32, usize, u64, usize);

/// One `gather_ahist_scan` tick on scheduler 1, the owner of the scanned instance.
fn ahist_tick(
    mut scan: BlockscanState,
    exiting: bool,
) -> (BlockscanState, bool, Vec<ScannedBlock>, usize) {
    run_on_scheduler(1, move || {
        let mut seen = Vec::new();
        let mut unscanned = 0;
        let ran = scan.step_sweep(
            exiting,
            |tag, size| {
                seen.push((tag.id_atom_index(), tag.type_number(), tag.term, size));
            },
            &mut unscanned,
        );
        (scan, ran, seen, unscanned)
    })
}

#[test]
fn set_alloc_tag_and_scan_match_erts() {
    // Blocks allocated in aux work have no current process, port or NIF: `set_alloc_tag`
    // tags them `system` / THE_NON_VALUE, and the scan reports the MBC and the SBC in separate
    // sweeps.
    let allocators = scanned_allocators(
        "test_alloc",
        AllocUtilOptions {
            atags: 1,
            sbct: 4096,
            ..AllocUtilOptions::default()
        },
    );
    let (small, sbc) = on_static(allocators, |a| {
        (a.alloc(128).unwrap(), a.alloc(8192).unwrap())
    });
    let mut scan = BlockscanState::dispatch(allocators, 1).unwrap();
    let (mut scanned, mut ticks, mut unscanned) = (Vec::new(), 0, 0);
    loop {
        let (next, ran, seen, missed) = ahist_tick(scan, false);
        scan = next;
        scanned.extend(seen);
        unscanned += missed;
        if !ran {
            break;
        }
        ticks += 1;
    }
    assert!(
        ticks >= 2,
        "must yield between mbc_list and sbc_list sweeps"
    );
    similar_asserts::assert_eq!(scan.next_op(), Some(BlockscanOp::Finish));
    similar_asserts::assert_eq!(unscanned, 0);
    similar_asserts::assert_eq!(scanned.len(), 2);
    assert!(
        scanned
            .iter()
            .all(|&(id, _, term, _)| id == AM_SYSTEM_ATOM_INDEX && term == 0)
    );
    assert!(scanned.iter().any(|&(_, _, _, size)| size < 4096));
    assert!(scanned.iter().any(|&(_, _, _, size)| size >= 8192));

    on_static(allocators, move |a| {
        a.free(small).unwrap();
        a.free(sbc).unwrap();
    });
    let mut scan = BlockscanState::dispatch(allocators, 1).unwrap();
    let mut after_free = 0;
    loop {
        let (next, ran, seen, _) = ahist_tick(scan, false);
        scan = next;
        after_free += seen.len();
        if !ran {
            break;
        }
    }
    similar_asserts::assert_eq!(after_free, 0);
}

#[test]
fn blockscan_yielding_cursor_survives_interleaved_alloc_free_and_abort() {
    let allocators = scanned_allocators(
        "test_alloc",
        AllocUtilOptions {
            atags: 1,
            sbct: 4096,
            lmbcs: 64 * 1024,
            smbcs: 64 * 1024,
            ..AllocUtilOptions::default()
        },
    );
    // More tagged blocks than one tick scans (`BLOCKSCAN_REDUCTIONS`), over several MBCs, plus
    // three SBCs.
    let (mbc_blocks, mut sbc_blocks) = on_instance_zero(allocators, |a| {
        let mbc: Vec<_> = (0..600).map(|_| a.alloc(512).unwrap()).collect();
        let sbc: Vec<_> = (0..3).map(|_| a.alloc(8192).unwrap()).collect();
        (mbc, sbc)
    });

    // Each tick runs in its own job; between SBC ticks the instance allocates and frees while
    // the scan's dummy carrier is linked.
    let mut scan = BlockscanState::dispatch(allocators, 0).unwrap();
    let (mut mbc_ticks, mut sbc_ticks, mut small, mut large, mut unscanned) = (0, 0, 0, 0, 0);
    let mut extra_sbc = None;
    while scan.next_op() != Some(BlockscanOp::Finish) {
        let op_before = scan.next_op();
        let (next, ran, seen, missed) = ahist_tick(scan, false);
        scan = next;
        assert!(ran);
        unscanned += missed;
        for (_, _, _, size) in seen {
            if size >= 8192 {
                large += 1;
            } else {
                small += 1;
            }
        }
        match op_before {
            Some(BlockscanOp::SweepMbcs) => mbc_ticks += 1,
            Some(BlockscanOp::SweepSbcs) => {
                sbc_ticks += 1;
                if sbc_ticks == 1 {
                    let freed = sbc_blocks.remove(0);
                    extra_sbc = Some(on_instance_zero(allocators, |a| {
                        a.free(freed).unwrap();
                        a.alloc(8192).unwrap()
                    }));
                }
            }
            _ => {}
        }
    }
    assert!(
        mbc_ticks >= 3,
        "expected multi-tick MBC scan, got {mbc_ticks}"
    );
    assert!(
        sbc_ticks >= 4,
        "expected multi-tick SBC scan, got {sbc_ticks}"
    );
    similar_asserts::assert_eq!(small, 600);
    similar_asserts::assert_eq!(large, 4);
    similar_asserts::assert_eq!(unscanned, 0);

    // Abort mid-scan (`exiting`): the dummy carrier is unlinked and the scan reaches Finish.
    let scan = BlockscanState::dispatch(allocators, 0).unwrap();
    let (mut scan, ran, _, _) = ahist_tick(scan, false);
    assert!(ran);
    similar_asserts::assert_eq!(scan.next_op(), Some(BlockscanOp::SweepMbcs));
    while scan.next_op() != Some(BlockscanOp::Finish) {
        let (next, ran, _, _) = ahist_tick(scan, true);
        scan = next;
        assert!(ran);
    }

    on_instance_zero(allocators, |a| {
        for block in mbc_blocks.into_iter().chain(sbc_blocks).chain(extra_sbc) {
            a.free(block).unwrap();
        }
        similar_asserts::assert_eq!(
            a.info(0, false).mbcs.blocks_no() + a.info(0, false).sbcs.blocks_no(),
            0
        );
    });
}

/// One `gather_cinfo_scan` tick on scheduler 1.
fn cinfo_tick(
    mut scan: BlockscanState,
    exiting: bool,
) -> (
    BlockscanState,
    bool,
    Vec<arinsal_alloc::alloc_util::CarrierInfoNode>,
) {
    run_on_scheduler(1, move || {
        let mut nodes = Vec::new();
        // hist_start = 512 -> hist_slot_start = 1024 (erl_alloc_util.c:8321), width = 14.
        let ran = scan.step_sweep_carriers(exiting, 512 * 2, 14, |node| nodes.push(node));
        (scan, ran, nodes)
    })
}

#[test]
fn blockscan_carrier_info_reports_mbc_sbc_free_hist_and_yielding_abort() {
    let allocators = scanned_allocators(
        "binary_alloc",
        AllocUtilOptions {
            sbct: 4096,
            mmbcs: 64 * 1024,
            lmbcs: 64 * 1024,
            smbcs: 64 * 1024,
            ..AllocUtilOptions::default()
        },
    );
    // The statistics slot is `alloc_no - ERTS_ALC_A_MIN`: `sys_alloc` is slot 0.
    let bin_ix = 1 + arinsal_alloc::typed::ALLOCATOR_NAMES
        .iter()
        .position(|&name| name == "binary_alloc")
        .unwrap();
    // Free every other block of 300, leaving free blocks of known size, plus three SBCs.
    let (kept, sbc_blocks) = on_instance_zero(allocators, |a| {
        let blocks: Vec<_> = (0..300).map(|_| a.alloc(512).unwrap()).collect();
        let mut kept = Vec::new();
        for (i, block) in blocks.into_iter().enumerate() {
            if i % 2 == 0 {
                a.free(block).unwrap();
            } else {
                kept.push(block);
            }
        }
        let sbc: Vec<_> = (0..3).map(|_| a.alloc(8192).unwrap()).collect();
        (kept, sbc)
    });

    let mut scan = BlockscanState::dispatch(allocators, 0).unwrap();
    let (mut nodes, mut ticks) = (Vec::new(), 0);
    while scan.next_op() != Some(BlockscanOp::Finish) {
        let (next, ran, seen) = cinfo_tick(scan, false);
        scan = next;
        assert!(ran);
        nodes.extend(seen);
        ticks += 1;
    }
    assert!(ticks >= 5, "expected yielding across carriers, got {ticks}");
    assert!(
        nodes.len() >= 5,
        "expected >= 2 MBC + 3 SBC carriers, got {}",
        nodes.len()
    );
    let (mut mbc_blocks, mut sbc_count, mut free_blocks) = (0, 0, 0);
    for node in &nodes {
        assert!(!node.in_pool);
        assert!(node.carrier_size >= 8192);
        similar_asserts::assert_eq!(node.unscanned_size, 0);
        similar_asserts::assert_eq!(node.free_histogram.len(), 14);
        // erl_alloc_util.c:8087: slot = min(get_hist_slot(sz / (2*start)) + 1, width - 1) >= 1
        similar_asserts::assert_eq!(node.free_histogram[0], 0);
        for ix in (0..ALLOCATOR_COUNT).filter(|&ix| ix != bin_ix) {
            similar_asserts::assert_eq!(node.alloc_count[ix], 0);
            similar_asserts::assert_eq!(node.alloc_size[ix], 0);
        }
        let free_sum: usize = node.free_histogram.iter().sum();
        let alloc_count = node.alloc_count[bin_ix];
        assert!(alloc_count + free_sum >= 1);
        assert!(free_sum <= alloc_count + 1);
        if free_sum == 0 && alloc_count == 1 && node.alloc_size[bin_ix] == node.carrier_size {
            sbc_count += 1;
        } else {
            mbc_blocks += alloc_count;
            free_blocks += free_sum;
        }
    }
    similar_asserts::assert_eq!(sbc_count, 3);
    similar_asserts::assert_eq!(mbc_blocks, kept.len());
    assert!(
        free_blocks >= 100,
        "expected freed holes in MBC free histograms, got {free_blocks}"
    );

    // Abort mid-scan (`exiting`) unlinks the dummy carrier.
    let scan = BlockscanState::dispatch(allocators, 0).unwrap();
    let (mut scan, ran, _) = cinfo_tick(scan, false);
    assert!(ran);
    while scan.next_op() != Some(BlockscanOp::Finish) {
        let (next, ran, _) = cinfo_tick(scan, true);
        scan = next;
        assert!(ran);
    }

    on_instance_zero(allocators, |a| {
        for block in sbc_blocks.into_iter().chain(kept) {
            a.free(block).unwrap();
        }
        similar_asserts::assert_eq!(
            a.info(0, false).mbcs.blocks_no() + a.info(0, false).sbcs.blocks_no(),
            0
        );
    });
}

#[test]
fn carrier_pool_test_ops_insert_find_and_delete_a_carrier() {
    // erts_alcu_test ops 0x01d-0x024 (ADD_MBC, REMOVE_MBC, ZERO_CRR_SIZE, CPOOL_INSERT,
    // CPOOL_DELETE, CPOOL_IS_EMPTY, CPOOL_IS_IN_POOL of alloc_SUITE's allocator_test.h) on a
    // live carrier of instance 1, in the order `cpool_insert` / `cpool_delete` use them.
    let allocators = allocators(abandon_options());
    let one = allocators.allctr(1);
    // sizeof(ErtsAlcCrrPool_t): one cache-line aligned `ErtsAlcCPoolData_t`.
    let zero_crr_size = erts_alcu_test(0x01f, 0, 0);
    assert!(zero_crr_size > 4 * std::mem::size_of::<usize>());
    similar_asserts::assert_eq!(zero_crr_size % 64, 0);
    let steps = on(&allocators, 1, move |a| {
        // Past the 64 KiB main carrier: the block lands in a carrier of its own.
        let blocks: Vec<_> = (0..20).map(|_| a.alloc(8 << 10).unwrap()).collect();
        let crr = carrier_of(payload(a, *blocks.last().unwrap()));
        let mut steps = vec![erts_alcu_test(0x023, one, 0)];
        erts_alcu_test(0x01e, one, crr);
        similar_asserts::assert_eq!(erts_alcu_test(0x021, one, crr), crr);
        steps.push(erts_alcu_test(0x024, one, crr));
        steps.push(erts_alcu_test(0x023, one, 0));
        similar_asserts::assert_eq!(erts_alcu_test(0x022, one, crr), crr);
        steps.push(erts_alcu_test(0x024, one, crr));
        steps.push(erts_alcu_test(0x023, one, 0));
        erts_alcu_test(0x01d, one, crr);
        for block in blocks {
            a.free(block).unwrap();
        }
        steps
    });
    similar_asserts::assert_eq!(steps, vec![1, 1, 0, 0, 1]);
}

/// alloc_SUITE `cpool` (alloc_SUITE_data/cpool.c): `TEST_NO_THREADS` threads each insert and
/// delete their own `TEST_NO_CARRIERS_PER_THREAD` zero carriers (`ZERO_CRR_INIT`, op 0x020)
/// in one pool at the same time, `TEST_CARRIERS_OFFSET` behind, checking membership every
/// eighth carrier; the pool ends empty.
#[test]
fn cpool_concurrent_insert_and_delete_of_zero_carriers() {
    const TEST_NO_THREADS: usize = 10;
    const TEST_NO_CARRIERS_PER_THREAD: usize = 100_000;
    const TEST_CARRIERS_OFFSET: usize = 5;
    const ZERO_CRR_SIZE: usize = 0x01f;
    const ZERO_CRR_INIT: usize = 0x020;
    const CPOOL_INSERT: usize = 0x021;
    const CPOOL_DELETE: usize = 0x022;
    const CPOOL_IS_EMPTY: usize = 0x023;
    const CPOOL_IS_IN_POOL: usize = 0x024;

    let allocators = allocators(abandon_options());
    let alloc = allocators.allctr(1);
    let zcrr_sz = erts_alcu_test(ZERO_CRR_SIZE, 0, 0);
    assert_eq!(zcrr_sz % std::mem::size_of::<u64>(), 0);
    // `block = ALLOC(alloc, zcrr_sz*TEST_NO_THREADS*TEST_NO_CARRIERS_PER_THREAD)`.
    let words =
        zcrr_sz / std::mem::size_of::<u64>() * TEST_NO_THREADS * TEST_NO_CARRIERS_PER_THREAD;
    let block = vec![0u64; words];
    let base = block.as_ptr() as usize;
    let threads: Vec<Vec<usize>> = (0..TEST_NO_THREADS)
        .map(|t| {
            (0..TEST_NO_CARRIERS_PER_THREAD)
                .map(|c| {
                    let crr = base + (t * TEST_NO_CARRIERS_PER_THREAD + c) * zcrr_sz;
                    assert_eq!(erts_alcu_test(ZERO_CRR_INIT, alloc, crr), crr);
                    crr
                })
                .collect()
        })
        .collect();
    let handles: Vec<_> = threads
        .into_iter()
        .map(|crr| {
            std::thread::spawn(move || {
                for i in 0..TEST_NO_CARRIERS_PER_THREAD + TEST_CARRIERS_OFFSET {
                    if i < TEST_NO_CARRIERS_PER_THREAD {
                        erts_alcu_test(CPOOL_INSERT, alloc, crr[i]);
                        if i & 0x7 == 0 {
                            assert_eq!(erts_alcu_test(CPOOL_IS_IN_POOL, alloc, crr[i]), 1);
                        }
                    }
                    if let Some(d) = i.checked_sub(TEST_CARRIERS_OFFSET) {
                        erts_alcu_test(CPOOL_DELETE, alloc, crr[d]);
                        if d & 0x7 == 0 {
                            assert_eq!(erts_alcu_test(CPOOL_IS_IN_POOL, alloc, crr[d]), 0);
                        }
                    }
                }
                for &c in &crr {
                    assert_eq!(erts_alcu_test(CPOOL_IS_IN_POOL, alloc, c), 0);
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().unwrap();
    }
    assert_eq!(erts_alcu_test(CPOOL_IS_EMPTY, alloc, 0), 1);
    drop(block);
}
