//! Tests of `arinsal_alloc::instances` (erl_alloc_util.c allocator instances and delayed
//! deallocation), on the schedulers of the one VM image: every scheduler instance is used by
//! the scheduler that owns it, through short misc aux work jobs.

use arinsal_alloc::alloc_util::{
    AllocError, AllocUtilOptions, AllocatorInfo, CRR_ALCTR_FLG_HOMECOMING, CRR_ALCTR_FLG_IN_POOL,
    CRR_ALCTR_FLG_MASK, Strategy, erts_ablk_to_mbc, erts_alc_cc_giga_val, erts_crr_allctr,
};
use arinsal_alloc::instances::{InstanceAllocation, ThreadSpecificAllocators};
use arinsal_alloc::typed::{ALLOCATOR_NAMES, ErtsAlcType};
use arinsal_alloc::{
    DdStatus, ErtsThrAllocData, ThreadKind, erts_alloc_register_scheduler, thread_alloc_ix,
};
use arinsal_vm::nif_test_support::{
    run_on_scheduler, start_test_schedulers, wait_for_thread_progress,
};
use similar_asserts::assert_eq;
use std::sync::mpsc;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

mod block_cache;
mod random;

/// Normal schedulers of the test runtime (`+S 3`): scheduler `n` owns instance `n`.
const SCHEDULERS: usize = 3;

/// `ERTS_ALCU_DD_OPS_LIM_HIGH` (erl_alloc_util.c): delayed frees per owner-work pass.
const ERTS_ALCU_DD_OPS_LIM_HIGH: usize = 20;

/// `ERTS_ALCU_FIX_MAX_LIST_SZ` (erl_alloc_util.c): longest free list of one fixed-size type.
const ERTS_ALCU_FIX_MAX_LIST_SZ: usize = 1000;

/// `ABLK_HDR_SZ` (erl_alloc_util.c, `erts_alcu_test` op 0x016): one header word.
const ABLK_HDR_SZ: usize = std::mem::size_of::<usize>();

fn start() {
    start_test_schedulers(SCHEDULERS);
}

/// [`four_instances`] of `fix_alloc`, the allocator with fix lists.
fn four_fix_instances() -> Arc<ThreadSpecificAllocators> {
    start();
    Arc::new(ThreadSpecificAllocators::new_for_type(
        4,
        Strategy::AoffCbf,
        AllocUtilOptions::default(),
        "fix_alloc",
    ))
}

/// Instance 0 and the instances of schedulers 1..=3.
fn four_instances() -> Arc<ThreadSpecificAllocators> {
    start();
    Arc::new(ThreadSpecificAllocators::new(
        4,
        Strategy::AoffCbf,
        AllocUtilOptions::default(),
    ))
}

/// Run `f` where instance `instance` is used: on its owning scheduler, or for a thread-safe
/// instance on this thread, which is no scheduler as none of its users is: its carriers are
/// counted with the segments of these threads (`ERTS_MSEG_ALLCTR_SS`).
fn on_owner<A: Allocators, R: Send + 'static>(
    allocators: &A,
    instance: usize,
    f: impl FnOnce(&ThreadSpecificAllocators) -> R + Send + 'static,
) -> R {
    if allocators.thread_safe(instance) {
        return f(allocators);
    }
    let allocators = allocators.clone();
    run_on_scheduler(instance, move || f(&allocators))
}

/// Test allocators (`Arc`) or a started allocator of the runtime (`&'static`).
trait Allocators: std::ops::Deref<Target = ThreadSpecificAllocators> + Clone + Send + 'static {}

impl<A: std::ops::Deref<Target = ThreadSpecificAllocators> + Clone + Send + 'static> Allocators
    for A
{
}

fn info(allocators: &impl Allocators, instance: usize) -> AllocatorInfo {
    on_owner(allocators, instance, move |a| a.info(instance, false))
}

/// Live blocks the owner's info reports: its multiblock and singleblock carriers plus the
/// pooled carriers it abandoned (`mbcs_pool`).
fn live_blocks(info: &AllocatorInfo) -> usize {
    info.mbcs.blocks_no()
        + info.sbcs.blocks_no()
        + info.mbcs_pool.map_or(0, |pool| pool.blocks_no())
}

/// Pooled carriers that `instance` abandoned (`{mbcs_pool, [{carriers, N}]}`).
fn pooled_carriers(allocators: &impl Allocators, instance: usize) -> usize {
    info(allocators, instance).mbcs_pool.unwrap().carriers
}

/// One `erts_alcu_check_delayed_dealloc` pass on the owner: the blocks it freed according to
/// the owner's info, and its status.
fn owner_pass(allocators: &impl Allocators, instance: usize) -> (usize, DdStatus) {
    on_owner(allocators, instance, move |a| {
        let before = live_blocks(&a.info(instance, false));
        let mut status = DdStatus::default();
        a.handle_owner_work(instance, &mut status);
        (before - live_blocks(&a.info(instance, false)), status)
    })
}

/// Runs owner passes, with thread progress between them as the owner's aux work waits for it,
/// until a pass needs neither more work nor thread progress; returns the blocks freed.
fn drain_on_owner(allocators: &impl Allocators, instance: usize) -> usize {
    let mut freed = 0;
    for _ in 0..10_000 {
        let (n, status) = owner_pass(allocators, instance);
        freed += n;
        if !status.more_work && !status.need_thr_progress {
            return freed;
        }
        if status.need_thr_progress {
            wait_for_thread_progress();
        }
    }
    panic!("the delayed-dealloc queue of instance {instance} never became idle");
}

/// `(owner Allctr_t, ERTS_CRR_ALCTR_FLG_*)` of the carrier of the live block at `payload`:
/// `ABLK_TO_MBC(UMEM2BLK(payload))->allctr`.
fn carrier_owner(payload: usize) -> (usize, usize) {
    let word = erts_crr_allctr(erts_ablk_to_mbc(payload - ABLK_HDR_SZ));
    (word & !CRR_ALCTR_FLG_MASK, word & CRR_ALCTR_FLG_MASK)
}

fn payload(allocators: &ThreadSpecificAllocators, handle: InstanceAllocation) -> usize {
    allocators.allocation_ptr(handle) as usize
}

#[test]
#[ignore = "timing: cargo nextest run --release -p arinsal_vm --test alloc instance_cycle_bench --run-ignored only --no-capture"]
fn instance_cycle_bench() {
    let allocators = four_instances();
    on_owner(&allocators, 1, |allocators| {
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let cycles: usize = std::env::var("FRAG_CYCLES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(200_000);
        let mut live = Vec::with_capacity(32);
        let started = std::time::Instant::now();
        for _ in 0..cycles {
            for _ in 0..26 {
                live.push(allocators.alloc(8 + (next() % 12) as usize * 8).unwrap());
            }
            for handle in live.drain(..) {
                allocators.free(handle);
            }
        }
        let nanos = started.elapsed().as_nanos() as f64;
        eprintln!(
            "instance layer: {:.2} ns per alloc+free pair",
            nanos / (cycles as f64 * 26.0)
        );
    });
}

#[test]
#[ignore = "timing: cargo nextest run --release -p arinsal_vm --test alloc cross_thread_handle_bench --run-ignored only --no-capture"]
fn cross_thread_handle_bench() {
    // The signal node pattern: one scheduler allocates a batch, another frees it. Reports the
    // allocating side (which also drains the frees queued for it) and the freeing side apart.
    for fixed in [false, true] {
        let allocators = if fixed {
            four_fix_instances()
        } else {
            four_instances()
        };
        let (rounds, batch) = (2_000usize, 200usize);
        let (mut alloc_side, mut free_side) = (Duration::ZERO, Duration::ZERO);
        for _ in 0..rounds {
            let (blocks, took) = on_owner(&allocators, 1, move |producer| {
                let started = std::time::Instant::now();
                let blocks: Vec<_> = (0..batch)
                    .map(|_| {
                        if fixed {
                            producer
                                .fix_alloc_with_ptr_at(1, 0, arinsal_alloc::typed::PROC_SIZE)
                                .unwrap()
                                .0
                        } else {
                            producer.alloc(80).unwrap()
                        }
                    })
                    .collect();
                (blocks, started.elapsed())
            });
            alloc_side += took;
            free_side += on_owner(&allocators, 2, move |consumer| {
                let started = std::time::Instant::now();
                for handle in blocks {
                    if fixed {
                        consumer.fix_free_at(2, 0, handle);
                    } else {
                        consumer.free(handle);
                    }
                }
                started.elapsed()
            });
        }
        let per_block = |total: Duration| total.as_nanos() as f64 / (rounds * batch) as f64;
        eprintln!(
            "{}: alloc side {:.1} ns/block, free side {:.1} ns/block",
            if fixed { "fix list" } else { "general" },
            per_block(alloc_side),
            per_block(free_side)
        );
    }
}

#[test]
#[ignore = "timing: cargo nextest run --release -p arinsal_vm --test alloc same_thread_fix_cycle_bench --run-ignored only --no-capture"]
fn same_thread_fix_cycle_bench() {
    let allocators = four_fix_instances();
    on_owner(&allocators, 1, |allocators| {
        for _ in 0..10_000 {
            let (handle, _) = allocators
                .fix_alloc_with_ptr_at(1, 0, arinsal_alloc::typed::PROC_SIZE)
                .unwrap();
            allocators.fix_free_at(1, 0, handle);
        }
        let cycles = 10_000_000usize;
        let started = std::time::Instant::now();
        for index in 0..cycles {
            let (handle, payload) = allocators
                .fix_alloc_with_ptr_at(1, 0, arinsal_alloc::typed::PROC_SIZE)
                .unwrap();
            std::hint::black_box(payload);
            allocators.fix_free_at(1, 0, handle);
            std::hint::black_box(index);
        }
        let work = started.elapsed().as_secs_f64() * 1e9;
        let started = std::time::Instant::now();
        for index in 0..cycles {
            std::hint::black_box(index);
        }
        let empty = started.elapsed().as_secs_f64() * 1e9;
        eprintln!(
            "fix alloc+free: {:.2} ns/pair",
            (work - empty) / cycles as f64
        );
    });
}

#[test]
#[ignore = "timing: cargo nextest run --release -p arinsal_vm --test alloc cross_thread_cycle_bench --run-ignored only --no-capture"]
fn cross_thread_cycle_bench() {
    let allocators = four_fix_instances();
    let (rounds, batch) = (2_000usize, 200usize);
    let (mut alloc_side, mut free_side) = (Duration::ZERO, Duration::ZERO);
    for _ in 0..rounds {
        let (blocks, took) = on_owner(&allocators, 1, move |producer| {
            let started = std::time::Instant::now();
            let blocks: Vec<_> = (0..batch)
                .map(|_| {
                    producer
                        .fix_alloc_with_ptr_at(1, 0, arinsal_alloc::typed::PROC_SIZE)
                        .unwrap()
                        .0
                })
                .collect();
            (blocks, started.elapsed())
        });
        alloc_side += took;
        free_side += on_owner(&allocators, 2, move |consumer| {
            let started = std::time::Instant::now();
            for handle in blocks {
                consumer.fix_free_at(2, 0, handle);
            }
            started.elapsed()
        });
    }
    let per_block = |total: Duration| total.as_secs_f64() * 1e9 / (rounds * batch) as f64;
    eprintln!(
        "cross-thread fix: alloc {:.2} ns/block, free {:.2} ns/block",
        per_block(alloc_side),
        per_block(free_side)
    );
}

#[test]
fn owner_instance_has_no_lock() {
    let allocators = four_instances();
    assert!(allocators.thread_safe(0));
    for instance in 1..4 {
        assert!(!allocators.thread_safe(instance));
    }
    // With `allctr->mutex` of instance 2 held, its owner still allocates and frees on it: the
    // owner path takes no lock. Instance 0 is used under its mutex.
    let held = allocators.mutex(2).lock();
    let instance = on_owner(&allocators, 2, |worker| {
        let handle = worker.alloc(100).unwrap();
        worker.free(handle);
        handle.instance()
    });
    drop(held);
    assert_eq!(instance, 2);
    let held = allocators.mutex(0).lock();
    let worker = Arc::clone(&allocators);
    let (done, finished) = mpsc::channel();
    let shared = thread::spawn(move || {
        let handle = worker.alloc(100).unwrap();
        worker.free(handle);
        done.send(handle.instance()).unwrap();
    });
    assert!(finished.recv_timeout(Duration::from_millis(50)).is_err());
    drop(held);
    assert_eq!(finished.recv_timeout(Duration::from_secs(5)).unwrap(), 0);
    shared.join().unwrap();
}

#[test]
fn foreign_frees_are_never_lost() {
    const OWNERS: usize = SCHEDULERS;
    const ROUNDS: usize = 2000;
    let allocators = four_instances();
    let (senders, receivers): (Vec<_>, Vec<_>) = (0..OWNERS)
        .map(|_| mpsc::channel::<InstanceAllocation>())
        .unzip();
    let start = Arc::new(Barrier::new(OWNERS));
    // Each owner's test-side thread feeds its scheduler short jobs; the three schedulers run
    // theirs at once and pass two thirds of their blocks to the next owner to free.
    let drivers: Vec<_> = receivers
        .into_iter()
        .enumerate()
        .map(|(index, inbox)| {
            let allocators = Arc::clone(&allocators);
            let next = senders[(index + 1) % OWNERS].clone();
            let start = Arc::clone(&start);
            thread::spawn(move || {
                let own = index + 1;
                start.wait();
                for round in 0..ROUNDS {
                    let foreign: Vec<_> = inbox.try_iter().collect();
                    let passed = on_owner(&allocators, own, move |a| {
                        let mut kept = Vec::new();
                        let mut passed = Vec::new();
                        for n in 0..24 {
                            let size = if n == 0 && round % 16 == 0 {
                                300_000
                            } else {
                                8 + (n * 40 + round) % 600
                            };
                            let handle = a.alloc(size).unwrap();
                            assert_eq!(handle.instance(), own);
                            if n % 3 == 0 {
                                kept.push(handle);
                            } else {
                                passed.push(handle);
                            }
                        }
                        for handle in foreign {
                            a.free(handle);
                        }
                        for handle in kept {
                            a.free(handle);
                        }
                        if round % 7 == 0 {
                            a.handle_owner_work(own, &mut DdStatus::default());
                        }
                        passed
                    });
                    for handle in passed {
                        next.send(handle).unwrap();
                    }
                }
                drop(next);
                let rest: Vec<_> = inbox.iter().collect();
                on_owner(&allocators, own, move |a| {
                    for handle in rest {
                        a.free(handle);
                    }
                });
            })
        })
        .collect();
    drop(senders);
    for driver in drivers {
        driver.join().unwrap();
    }
    let mut blocks_size = 0;
    for own in 1..=OWNERS {
        drain_on_owner(&allocators, own);
        let info = info(&allocators, own);
        blocks_size += info.mbcs.blocks_size() + info.sbcs.blocks_size();
        on_owner(&allocators, own, move |a| a.stop(own));
    }
    drain_on_owner(&allocators, 0);
    let global = info(&allocators, 0);
    similar_asserts::assert_eq!(
        blocks_size + global.mbcs.blocks_size() + global.sbcs.blocks_size(),
        0
    );
    allocators.stop(0);
}

#[test]
fn unregistered_threads_use_instance_zero() {
    let allocators = four_instances();
    for _ in 0..3 {
        let worker_allocators = Arc::clone(&allocators);
        let handle = thread::spawn(move || {
            let handle = worker_allocators.alloc(24).unwrap();
            worker_allocators.free(handle);
            handle.instance()
        })
        .join()
        .unwrap();
        assert_eq!(handle, 0);
    }
    assert_eq!(allocators.current_instance(), 0);
}

#[test]
fn registered_scheduler_thread_gets_its_own_instance() {
    let allocators = four_instances();
    for no in [3, 1, 2] {
        // erl_process.c registers every scheduler at start (erts_alloc_register_scheduler).
        let (ix, current, instance) = on_owner(&allocators, no, |a| {
            let handle = a.alloc(24).unwrap();
            a.free(handle);
            (thread_alloc_ix(), a.current_instance(), handle.instance())
        });
        assert_eq!((ix, current, instance), (no, no, no));
    }
}

#[test]
fn scheduler_beyond_instance_count_falls_back_to_zero() {
    start();
    // Instance 0 and the instance of scheduler 1 only.
    let allocators = Arc::new(ThreadSpecificAllocators::new(
        2,
        Strategy::AoffCbf,
        AllocUtilOptions::default(),
    ));
    let worker_allocators = Arc::clone(&allocators);
    let (ix, instance) = run_on_scheduler(3, move || {
        let handle = worker_allocators.alloc(24).unwrap();
        worker_allocators.free(handle);
        (thread_alloc_ix(), handle.instance())
    });
    assert_eq!((ix, instance), (3, 0));
}

#[test]
fn duplicate_scheduler_registration_is_rejected() {
    start();
    // A registered scheduler cannot register again.
    let again = thread::spawn(|| {
        erts_alloc_register_scheduler(
            ThreadKind::Scheduler(2),
            Box::leak(Box::new(ErtsThrAllocData::new())),
        );
        erts_alloc_register_scheduler(
            ThreadKind::Scheduler(3),
            Box::leak(Box::new(ErtsThrAllocData::new())),
        );
    })
    .join();
    assert!(again.is_err(), "a scheduler cannot register twice");
    let zero = thread::spawn(|| {
        erts_alloc_register_scheduler(
            ThreadKind::Scheduler(0),
            Box::leak(Box::new(ErtsThrAllocData::new())),
        );
    })
    .join();
    assert!(zero.is_err(), "zero is not a normal scheduler number");
}

#[test]
fn dirty_threads_share_instance_zero() {
    let allocators = four_instances();
    let workers: Vec<_> = [
        ThreadKind::DirtyCpu(1),
        ThreadKind::DirtyCpu(2),
        ThreadKind::DirtyIo(1),
    ]
    .into_iter()
    .map(|kind| {
        let worker_allocators = Arc::clone(&allocators);
        thread::spawn(move || {
            let data = Box::leak(Box::new(ErtsThrAllocData::new()));
            erts_alloc_register_scheduler(kind, data);
            assert_eq!(data.alc_ix(), 0);
            assert_eq!(thread_alloc_ix(), data.alc_ix());
            let handle = worker_allocators.alloc(24).unwrap();
            worker_allocators.free(handle);
            handle.instance()
        })
    })
    .collect();
    for worker in workers {
        assert_eq!(worker.join().unwrap(), 0);
    }
}

#[test]
fn owner_notifications_set_delayed_work_on_the_addressed_sleep_info() {
    start();
    // A foreign free of a `driver_alloc` block of scheduler 3 goes to its delayed-dealloc
    // queue and `erts_alloc_notify_delayed_dealloc(3)` sets ERTS_SSI_AUX_WORK_DD on scheduler
    // 3, whose aux work frees the block without any other call.
    let blocks = || {
        run_on_scheduler(3, || {
            let info = arinsal_alloc::typed::allocator_info("driver_alloc", 3, false).unwrap();
            info.mbcs.blocks_no() + info.sbcs.blocks_no()
        })
    };
    let before = blocks();
    let block = run_on_scheduler(3, || arinsal_alloc::typed::driver_alloc(64) as usize);
    assert_eq!(blocks(), before + 1);
    arinsal_alloc::typed::driver_free(block as *mut u8);
    let mut now = blocks();
    for _ in 0..1000 {
        if now == before {
            break;
        }
        thread::sleep(Duration::from_millis(1));
        now = blocks();
    }
    assert_eq!(
        now, before,
        "the owner was not notified of its delayed free"
    );
}

#[test]
fn fixed_size_frees_from_many_threads_all_reach_the_owner() {
    // Two schedulers and an unmanaged thread free fixed-size blocks of instance 1 at once;
    // the owner finds every one back on its free list through the ddq protocol.
    let allocators = four_fix_instances();
    let per_thread = 3_000usize;
    let parts = on_owner(&allocators, 1, move |a| {
        (0..3)
            .map(|_| {
                (0..per_thread)
                    .map(|_| {
                        a.fix_alloc_with_ptr_at(1, 0, arinsal_alloc::typed::PROC_SIZE)
                            .unwrap()
                            .0
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>()
    });
    let freers: Vec<_> = parts
        .into_iter()
        .enumerate()
        .map(|(index, blocks)| {
            let allocators = Arc::clone(&allocators);
            thread::spawn(move || {
                let free = move |a: &ThreadSpecificAllocators| {
                    let ix = thread_alloc_ix();
                    for handle in blocks {
                        a.fix_free_at(ix, 0, handle);
                    }
                };
                if index < 2 {
                    on_owner(&allocators, index + 2, free);
                } else {
                    // An unmanaged enqueuer on instance 0.
                    free(&allocators);
                }
            })
        })
        .collect();
    for freer in freers {
        freer.join().unwrap();
    }
    let mut rounds = 0;
    while on_owner(&allocators, 1, |a| a.fix_bytes(1, 0).1) != 0 {
        on_owner(&allocators, 1, |a| {
            a.handle_owner_work(1, &mut DdStatus::default());
            a.drain_deallocations(1);
        });
        wait_for_thread_progress();
        rounds += 1;
        assert!(rounds < 1_000, "queued blocks never reach the owner");
    }
    let (allocated, used) = on_owner(&allocators, 1, move |a| {
        similar_asserts::assert_eq!(
            a.info(1, false).calls.free,
            (3 * per_thread) as u64,
            "logical frees include blocks kept for reuse"
        );
        let before_shrink = a.fix_bytes(1, 0);
        a.fix_shrink_at(1, 0);
        similar_asserts::assert_eq!(
            a.info(1, false).calls.free,
            (3 * per_thread) as u64,
            "shrinking the list releases blocks already counted on free"
        );
        similar_asserts::assert_eq!(a.fix_bytes(1, 0), (0, 0));
        before_shrink
    });
    similar_asserts::assert_eq!(used, 0);
    // The free list keeps at most ERTS_ALCU_FIX_MAX_LIST_SZ blocks; the others went back to
    // the carrier.
    similar_asserts::assert_eq!(
        allocated,
        arinsal_alloc::typed::PROC_SIZE * ERTS_ALCU_FIX_MAX_LIST_SZ
    );
    similar_asserts::assert_eq!(drain_on_owner(&allocators, 1), 0);
}

#[test]
fn passed_index_allocates_on_the_owner_and_queues_a_foreign_free() {
    let allocators = four_instances();
    let (handle, ptr) = on_owner(&allocators, 1, |a| {
        let ix = thread_alloc_ix();
        similar_asserts::assert_eq!(ix, 1);
        let (handle, ptr) = a.alloc_with_ptr_at(ix, 64).unwrap();
        similar_asserts::assert_eq!(handle.instance(), 1);
        assert_eq!(ptr, a.allocation_ptr(handle));
        let (second, _) = a.alloc_with_ptr_at(ix, 64).unwrap();
        a.free_at(ix, second);
        // The owner's own free is immediate.
        similar_asserts::assert_eq!(a.info(1, false).mbcs.blocks_no(), 1);
        (handle, ptr as usize)
    });
    assert_ne!(ptr, 0);
    on_owner(&allocators, 2, move |a| {
        similar_asserts::assert_eq!(thread_alloc_ix(), 2);
        a.free_at(thread_alloc_ix(), handle);
    });
    // The foreign free is queued: the block stays live on the owner until it drains.
    similar_asserts::assert_eq!(info(&allocators, 1).mbcs.blocks_no(), 1);
    similar_asserts::assert_eq!(drain_on_owner(&allocators, 1), 1);
    similar_asserts::assert_eq!(info(&allocators, 1).mbcs.blocks_no(), 0);
    for ix in 1..=3 {
        on_owner(&allocators, ix, move |a| a.stop(ix));
    }
    allocators.stop(0);
}

#[test]
fn cross_instance_free_is_delayed_until_owner_drains() {
    start();
    let allocators = Arc::new(ThreadSpecificAllocators::new(
        2,
        Strategy::AoffCbf,
        AllocUtilOptions::default(),
    ));
    let allocation = allocators.alloc(24).unwrap();
    let owner = allocation.instance();
    assert_eq!(owner, 0);
    let worker_allocators = Arc::clone(&allocators);
    let blocks = run_on_scheduler(1, move || {
        worker_allocators.free(allocation);
        worker_allocators.info(owner, false).mbcs.blocks_no()
    });
    assert_eq!(blocks, 1);
    similar_asserts::assert_eq!(drain_on_owner(&allocators, owner), 1);
}

#[test]
fn block_stats_lock_the_shared_instance() {
    let allocators = four_instances();
    let live = allocators.alloc(1000).unwrap();
    let held = allocators.mutex(0).lock();
    let worker_allocators = Arc::clone(&allocators);
    let (started_tx, started_rx) = mpsc::channel();
    let (result_tx, result_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        started_tx.send(()).unwrap();
        result_tx
            .send(worker_allocators.info(0, false).mbcs.blocks_size())
            .unwrap();
    });
    started_rx.recv().unwrap();
    assert!(result_rx.recv_timeout(Duration::from_millis(20)).is_err());
    drop(held);
    let size = result_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    worker.join().unwrap();
    assert!(size >= 1000, "blocks size {size}");
    allocators.free(live);
    similar_asserts::assert_eq!(allocators.info(0, false).mbcs.blocks_size(), 0);
    allocators.stop(0);
}

#[test]
fn dyn_sbct_applies_to_the_next_allocation_of_every_instance() {
    let allocators = four_instances();
    let before = allocators.alloc(10_000).unwrap();
    assert_eq!(allocators.info(0, false).sbcs.blocks_no(), 0);
    assert!(!allocators.try_set_dyn_sbct(100));
    assert!(allocators.try_set_dyn_sbct(8192));
    let after = allocators.alloc(10_000).unwrap();
    let info = allocators.info(0, false);
    assert_eq!(info.sbcs.blocks_no(), 1);
    assert_eq!(info.options.sbct, 8192);
    allocators.free(before);
    allocators.free(after);
    for ix in 1..=3 {
        on_owner(&allocators, ix, move |a| {
            let allocation = a.alloc(10_000).unwrap();
            let info = a.info(ix, false);
            similar_asserts::assert_eq!((info.options.sbct, info.sbcs.blocks_no()), (8192, 1));
            a.free(allocation);
            a.stop(ix);
        });
    }
    allocators.stop(0);
}

#[test]
fn info_and_drain_for_scheduler_instance_run_on_the_owner() {
    let allocators = four_instances();
    let handles = on_owner(&allocators, 1, |owner| {
        let handles = std::array::from_fn::<_, 3, _>(|_| owner.alloc(24).unwrap());
        let info = owner.info(1, false);
        similar_asserts::assert_eq!((info.instance, info.calls.alloc), (1, 3));
        handles
    });
    for handle in &handles[..2] {
        allocators.free(*handle);
    }
    similar_asserts::assert_eq!(drain_on_owner(&allocators, 1), 2);
    on_owner(&allocators, 1, move |owner| {
        similar_asserts::assert_eq!(owner.info(1, false).mbcs.blocks_no(), 1);
        owner.free(handles[2]);
        owner.stop(1);
    });
}

#[test]
fn owner_work_drains_a_bounded_number_of_frees_and_asks_again() {
    let allocators = four_instances();
    let handles = on_owner(&allocators, 1, |a| {
        (0..25).map(|_| a.alloc(24).unwrap()).collect::<Vec<_>>()
    });
    for handle in handles {
        allocators.free(handle);
    }
    similar_asserts::assert_eq!(info(&allocators, 1).mbcs.blocks_no(), 25);
    // ddq protocol: blocks become dequeueable once `unref_end` passes them, so the first
    // passes may free nothing; every pass frees at most the limit.
    let mut passes = Vec::new();
    let mut left = 25;
    while left != 0 && passes.len() < 64 {
        let (freed, status) = owner_pass(&allocators, 1);
        passes.push((freed, status.more_work));
        left -= freed;
        if status.need_thr_progress || freed == 0 {
            wait_for_thread_progress();
        }
    }
    assert_eq!(left, 0, "{passes:?}");
    assert!(
        passes
            .iter()
            .all(|(freed, _)| *freed <= ERTS_ALCU_DD_OPS_LIM_HIGH),
        "{passes:?}"
    );
    // A pass that stopped at the limit asked for another one.
    assert!(
        passes
            .iter()
            .any(|(freed, more)| *freed == ERTS_ALCU_DD_OPS_LIM_HIGH && *more),
        "{passes:?}"
    );
}

#[test]
fn failed_thread_preferred_allocation_runs_a_second_delayed_free_pass() {
    let allocators = four_instances();
    let handles = on_owner(&allocators, 1, |a| {
        (0..256).map(|_| a.alloc(24).unwrap()).collect::<Vec<_>>()
    });
    for handle in handles {
        allocators.free(handle);
    }

    // An owner-work pass makes queued nodes eligible once the producers have crossed a
    // thread-progress point. Exercise allocation in the same scheduler job as the first pass
    // that leaves eligible work, while the remaining nodes are still on this queue.
    let mut released = None;
    for _ in 0..8 {
        released = on_owner(&allocators, 1, |a| {
            let mut status = DdStatus::default();
            a.handle_owner_work(1, &mut status);
            if !status.more_work {
                return None;
            }
            let before = a.info(1, false).mbcs.blocks_no();
            assert!(matches!(a.alloc(usize::MAX), Err(AllocError::Overflow)));
            Some(before - a.info(1, false).mbcs.blocks_no())
        });
        if released.is_some() {
            break;
        }
        wait_for_thread_progress();
    }
    // ERTS_ALCU_DD_OPS_LIM_LOW is two, before allocation and again after failure.
    similar_asserts::assert_eq!(released, Some(4));
    drain_on_owner(&allocators, 1);
    on_owner(&allocators, 1, |a| a.stop(1));
}

#[test]
fn sbc_threshold_uses_the_requested_bytes() {
    let allocators = four_instances();
    let sbct = AllocUtilOptions::default().sbct;
    let below = allocators.alloc(sbct - 1).unwrap();
    let at = allocators.alloc(sbct).unwrap();
    let info = allocators.info(0, false);
    similar_asserts::assert_eq!((info.mbcs.blocks_no(), info.sbcs.blocks_no()), (1, 1));
    allocators.free(below);
    allocators.free(at);
    allocators.stop(0);
}

#[test]
fn non_thread_specific_mode_uses_instance_zero() {
    use arinsal_alloc::typed::{allocator_info, erts_alloc_fnf, erts_free, instance_count};

    start();
    let blocks = || {
        let info = allocator_info("literal_alloc", 0, false).unwrap();
        info.mbcs.blocks_no() + info.sbcs.blocks_no()
    };
    similar_asserts::assert_eq!(instance_count("literal_alloc"), Some(1));
    let initial = blocks();
    let local = erts_alloc_fnf(ErtsAlcType::LITERAL, 32).unwrap();
    let on_scheduler = run_on_scheduler(2, move || {
        let allocation = erts_alloc_fnf(ErtsAlcType::LITERAL, 32).unwrap();
        let live = blocks();
        erts_free(ErtsAlcType::LITERAL, allocation);
        live
    });
    similar_asserts::assert_eq!(on_scheduler, initial + 2);
    erts_free(ErtsAlcType::LITERAL, local);
    similar_asserts::assert_eq!(blocks(), initial);
}

fn pooling_allocators(instances: usize) -> Arc<ThreadSpecificAllocators> {
    start();
    let options = AllocUtilOptions {
        sbct: 32 * 1024 * 1024,
        mmbcs: 4096,
        smbcs: 4096,
        lmbcs: 4096,
        mbcgs: 1,
        acul: 99,
        acful: 90,
        acnl: 8,
        acfml: 16,
        cpool: Some('H'),
        ..AllocUtilOptions::default()
    };
    Arc::new(ThreadSpecificAllocators::new(
        instances,
        Strategy::AoffCbf,
        options,
    ))
}

#[test]
fn foreign_fixed_block_is_charged_to_the_neighboring_fix_allocator() {
    start();
    let ty = ErtsAlcType::PROC;
    let fix_ix = ty.fix_type_ix();
    // The runtime's `fix_alloc` and a `std_alloc` started on its carrier pool.
    let fixed = arinsal_alloc::typed::allocator_for(ty).unwrap();
    let foreign = Arc::new(ThreadSpecificAllocators::new_with_pool(
        2,
        Strategy::AoffCbf,
        AllocUtilOptions {
            mmbcs: 0,
            acul: 60,
            acnl: 1000,
            cpool: Some('F'),
            ..AllocUtilOptions::default()
        },
        "std_alloc",
        fixed.cpool(),
    ));
    let carrier = |payload: usize| erts_ablk_to_mbc(payload - ABLK_HDR_SZ);
    let live = on_owner(&fixed, 1, move |fixed| {
        // 1 MiB of `PROC` blocks, which spans several carriers.
        let mut blocks: Vec<_> = (0..(1 << 20) / arinsal_alloc::typed::PROC_SIZE)
            .map(|_| {
                fixed
                    .fix_alloc_with_ptr_at(1, fix_ix, arinsal_alloc::typed::PROC_SIZE)
                    .unwrap()
            })
            .collect();
        let main = carrier(blocks[0].1 as usize);
        let ix = blocks
            .iter()
            .position(|block| carrier(block.1 as usize) != main)
            .unwrap();
        let live = blocks.remove(ix);
        let live_carrier = carrier(live.1 as usize);
        // The list is LIFO. Shrink the other carriers first so abandonment can run on
        // the carrier still holding the live fixed-size block.
        blocks.sort_by_key(|block| carrier(block.1 as usize) != live_carrier);
        for (block, _) in blocks {
            fixed.fix_free_at(1, fix_ix, block);
        }
        fixed.fix_shrink_at(1, 0);
        similar_asserts::assert_eq!(fixed.fix_info(1, fix_ix), (1, 1));
        similar_asserts::assert_eq!(fixed.info(1, false).mbcs_pool.unwrap().carriers, 1);
        live.0
    });
    // The statistics slot is `alloc_no - ERTS_ALC_A_MIN`: `sys_alloc` is slot 0.
    let alloc_ix = |name: &str| 1 + ALLOCATOR_NAMES.iter().position(|n| *n == name).unwrap();
    let (fix_alloc, std_alloc) = (alloc_ix("fix_alloc"), alloc_ix("std_alloc"));
    let (new_block, foreign_allctr) = on_owner(&foreign, 1, move |foreign| {
        similar_asserts::assert_eq!(foreign.info(1, false).mbcs.carriers, 0);
        let new_block = foreign.alloc(4096).unwrap();
        // STAT_MBC_CPOOL_FETCH: the fetched carrier's fix_alloc block joins the fetching
        // std_alloc instance's `mbcs.blocks[fix_alloc]`, its own block `blocks[std_alloc]`.
        let blocks = foreign.info(1, false).mbcs.blocks;
        similar_asserts::assert_eq!(
            (blocks[fix_alloc].curr.no, blocks[std_alloc].curr.no),
            (1, 1)
        );
        (new_block, foreign.allctr(1))
    });
    let live_payload = payload(fixed, live);
    similar_asserts::assert_eq!(carrier_owner(live_payload), (foreign_allctr, 0));
    on_owner(&fixed, 1, move |fixed| fixed.fix_free_at(1, fix_ix, live));
    similar_asserts::assert_eq!(drain_on_owner(&foreign, 1), 1);
    // STAT_MBC_BLK_FREE takes the type's allocator number, not the freeing instance's.
    similar_asserts::assert_eq!(
        on_owner(&foreign, 1, move |foreign| {
            let blocks = foreign.info(1, false).mbcs.blocks;
            (
                blocks[fix_alloc].curr.no,
                blocks[fix_alloc].max.no,
                blocks[std_alloc].curr.no,
            )
        }),
        (0, 1, 1)
    );
    similar_asserts::assert_eq!(on_owner(&fixed, 1, move |f| f.fix_info(1, fix_ix)), (0, 0));
    on_owner(&foreign, 1, move |foreign| foreign.free(new_block));
    drain_on_owner(&fixed, 1);
    on_owner(&foreign, 1, |foreign| foreign.stop(1));
}

/// Scheduler instance 1 owns `live` in a non-main carrier, then drains 100 free operations so
/// `check_abandon_carrier` can run after the `alloc_block` counter reset.
fn pooled_carrier(
    allocators: &Arc<ThreadSpecificAllocators>,
) -> (InstanceAllocation, InstanceAllocation) {
    let (first, live) = on_owner(allocators, 1, |allocators| {
        // AoffCbf puts the triggers in the lower carrier, which is then abandoned to the
        // pool with `live` in it. mmap places carriers downward on Linux and upward on
        // Darwin, so `live` is allocated second on Linux and first on Darwin.
        #[cfg(not(target_vendor = "apple"))]
        let (first, live) = {
            let first = allocators.alloc(15_500_000).unwrap();
            (first, allocators.alloc(14_000_000).unwrap())
        };
        #[cfg(target_vendor = "apple")]
        let (first, live) = {
            let live = allocators.alloc(14_000_000).unwrap();
            (allocators.alloc(15_500_000).unwrap(), live)
        };
        assert!(payload(allocators, live) < payload(allocators, first));
        allocators.write(live, 0, b"carrier migration").unwrap();
        let triggers: Vec<_> = (0..100).map(|_| allocators.alloc(4096).unwrap()).collect();
        for trigger in triggers {
            allocators.free(trigger);
        }
        (first, live)
    });
    similar_asserts::assert_eq!(pooled_carriers(allocators, 1), 1);
    (first, live)
}

/// Scheduler 2 fetches the pooled carrier by allocating `next` and 99 triggers.
fn fetch_on_two(
    allocators: &Arc<ThreadSpecificAllocators>,
) -> (InstanceAllocation, Vec<InstanceAllocation>) {
    on_owner(allocators, 2, |a| {
        let next = a.alloc(1_500_000).unwrap();
        let triggers: Vec<_> = (0..99).map(|_| a.alloc(4096).unwrap()).collect();
        (next, triggers)
    })
}

#[test]
fn abandoned_carrier_migrates_and_its_header_names_the_owner() {
    let allocators = pooling_allocators(3);
    let (first, live) = pooled_carrier(&allocators);
    let pool_info = info(&allocators, 1).mbcs_pool.unwrap();
    assert_eq!(pool_info.carriers, 1);
    assert_eq!(pool_info.blocks_no(), 1);
    // Instance 0 is thread safe, so it has no carrier pool (erts_alcu_start, `ts`).
    assert!(allocators.info(0, false).mbcs_pool.is_none());

    let live_payload = payload(&allocators, live);
    let (one, two) = (allocators.allctr(1), allocators.allctr(2));
    similar_asserts::assert_eq!(carrier_owner(live_payload), (one, CRR_ALCTR_FLG_IN_POOL));
    let mut bytes = [0; 17];
    on_owner(&allocators, 2, move |a| {
        a.read(live, 0, &mut bytes).unwrap();
        similar_asserts::assert_eq!(&bytes, b"carrier migration");
    });
    let (next, triggers) = fetch_on_two(&allocators);
    similar_asserts::assert_eq!(pooled_carriers(&allocators, 1), 0);
    similar_asserts::assert_eq!(carrier_owner(live_payload), (two, 0));
    // The carrier can be abandoned again once thread progress passed its fetch.
    wait_for_thread_progress();
    // Abandoned by another instance: back in the pool, and sent home.
    on_owner(&allocators, 2, move |a| {
        a.free(next);
        for trigger in triggers {
            a.free(trigger);
        }
        a.read(live, 0, &mut bytes).unwrap();
        similar_asserts::assert_eq!(&bytes, b"carrier migration");
    });
    similar_asserts::assert_eq!(pooled_carriers(&allocators, 1), 1);
    similar_asserts::assert_eq!(
        carrier_owner(live_payload),
        (one, CRR_ALCTR_FLG_IN_POOL | CRR_ALCTR_FLG_HOMECOMING)
    );
    // The origin takes the homecoming carrier from its queue: no block is freed.
    similar_asserts::assert_eq!(drain_on_owner(&allocators, 1), 0);
    similar_asserts::assert_eq!(carrier_owner(live_payload), (one, CRR_ALCTR_FLG_IN_POOL));
    similar_asserts::assert_eq!(pooled_carriers(&allocators, 1), 1);
    let pool_info = on_owner(&allocators, 2, |a| a.info(2, false).mbcs_pool.unwrap());
    similar_asserts::assert_eq!(pool_info.fetch, 1);
    similar_asserts::assert_eq!(erts_alc_cc_giga_val(pool_info.fetch), 0);
    on_owner(&allocators, 1, move |home| {
        // The origin frees into its pooled carrier in place; the emptied carrier leaves
        // the pool.
        home.free(live);
        similar_asserts::assert_eq!(home.info(1, false).mbcs_pool.unwrap().carriers, 0);
        home.free(first);
    });
}

#[test]
fn foreign_free_of_pooled_block_is_queued_on_origin() {
    let allocators = pooling_allocators(3);
    let (first, live) = pooled_carrier(&allocators);
    // A foreign free does not wait for the origin.
    on_owner(&allocators, 2, move |a| a.free(live));
    let pool = info(&allocators, 1).mbcs_pool.unwrap();
    similar_asserts::assert_eq!((pool.carriers, pool.blocks_no()), (1, 1));
    similar_asserts::assert_eq!(drain_on_owner(&allocators, 1), 1);
    assert_eq!(pooled_carriers(&allocators, 1), 0);
    on_owner(&allocators, 1, move |home| home.free(first));
}

#[test]
fn foreign_free_does_not_fetch_the_pooled_carrier() {
    let allocators = pooling_allocators(3);
    let (first, live) = pooled_carrier(&allocators);
    on_owner(&allocators, 2, move |a| a.free(live));
    assert_eq!(pooled_carriers(&allocators, 1), 1);
    assert_eq!(
        on_owner(&allocators, 2, |a| a
            .info(2, false)
            .mbcs_pool
            .unwrap()
            .fetch),
        0
    );
    drain_on_owner(&allocators, 1);
    on_owner(&allocators, 1, move |home| home.free(first));
}

#[test]
fn homecoming_goes_through_the_origin_queue() {
    let allocators = pooling_allocators(3);
    let (first, live) = pooled_carrier(&allocators);
    let live_payload = payload(&allocators, live);
    let (next, triggers) = fetch_on_two(&allocators);
    wait_for_thread_progress();
    // Sending a carrier home does not wait for the origin.
    on_owner(&allocators, 2, move |a| {
        a.free(next);
        for trigger in triggers {
            a.free(trigger);
        }
    });
    similar_asserts::assert_eq!(pooled_carriers(&allocators, 1), 1);
    similar_asserts::assert_eq!(
        carrier_owner(live_payload),
        (
            allocators.allctr(1),
            CRR_ALCTR_FLG_IN_POOL | CRR_ALCTR_FLG_HOMECOMING
        )
    );
    on_owner(&allocators, 2, move |a| a.free(live));
    // The homecoming carrier and `live` both wait in the origin's queue.
    let pool = info(&allocators, 1).mbcs_pool.unwrap();
    similar_asserts::assert_eq!((pool.carriers, pool.blocks_no()), (1, 1));
    similar_asserts::assert_eq!(drain_on_owner(&allocators, 1), 1);
    similar_asserts::assert_eq!(pooled_carriers(&allocators, 1), 0);
    on_owner(&allocators, 1, move |home| home.free(first));
}

#[test]
fn homecoming_notifies_the_origin_owner() {
    let allocators = pooling_allocators(3);
    let (first, live) = pooled_carrier(&allocators);
    let (next, triggers) = fetch_on_two(&allocators);
    wait_for_thread_progress();
    on_owner(&allocators, 2, move |a| {
        a.free(next);
        for trigger in triggers {
            a.free(trigger);
        }
    });
    // The homecoming carrier waits in the origin's queue, named by its owner word; the
    // enqueue notified scheduler 1 (`erts_alloc_notify_delayed_dealloc`, whose effect on a
    // real owner `owner_notifications_set_delayed_work_on_the_addressed_sleep_info` checks).
    let live_payload = payload(&allocators, live);
    similar_asserts::assert_eq!(
        carrier_owner(live_payload),
        (
            allocators.allctr(1),
            CRR_ALCTR_FLG_IN_POOL | CRR_ALCTR_FLG_HOMECOMING
        )
    );
    similar_asserts::assert_eq!(pooled_carriers(&allocators, 1), 1);
    drain_on_owner(&allocators, 1);
    on_owner(&allocators, 1, move |home| {
        home.free(live);
        home.free(first);
    });
}

#[test]
fn last_block_of_a_carrier_abandoned_again_goes_to_the_origin() {
    let allocators = pooling_allocators(3);
    let (first, live) = pooled_carrier(&allocators);
    let (next, triggers) = fetch_on_two(&allocators);
    let next_payload = payload(&allocators, next);
    wait_for_thread_progress();
    on_owner(&allocators, 2, move |a| {
        for trigger in triggers {
            a.free(trigger);
        }
        // Instance 2 owns the carrier; freeing `live` abandons it again and sends it home.
        a.free(live);
    });
    similar_asserts::assert_eq!(
        carrier_owner(next_payload),
        (
            allocators.allctr(1),
            CRR_ALCTR_FLG_IN_POOL | CRR_ALCTR_FLG_HOMECOMING
        )
    );
    // Its last block now belongs to the origin, which gets it through its queue.
    on_owner(&allocators, 2, move |a| a.free(next));
    similar_asserts::assert_eq!(info(&allocators, 1).mbcs_pool.unwrap().blocks_no(), 1);
    similar_asserts::assert_eq!(drain_on_owner(&allocators, 1), 1);
    similar_asserts::assert_eq!(pooled_carriers(&allocators, 1), 0);
    on_owner(&allocators, 1, move |home| home.free(first));
}

#[test]
fn block_queued_on_origin_is_redirected_when_the_carrier_moved_on() {
    let allocators = pooling_allocators(4);
    let (first, live) = pooled_carrier(&allocators);
    on_owner(&allocators, 2, move |a| a.free(live));
    let next = on_owner(&allocators, 3, |a| a.alloc(1_500_000).unwrap());
    assert_eq!(pooled_carriers(&allocators, 1), 0);
    // The origin redirects the block to instance 3, which owns its carrier now.
    similar_asserts::assert_eq!(drain_on_owner(&allocators, 1), 0);
    similar_asserts::assert_eq!(drain_on_owner(&allocators, 3), 1);
    on_owner(&allocators, 3, move |a| a.free(next));
    on_owner(&allocators, 1, move |home| home.free(first));
}

/// Every place that takes an instance lock, with the reason the caller owns the instance.
#[test]
fn instance_locks_are_taken_only_by_the_owner_paths() {
    let source = include_str!("../../../alloc/src/instances.rs");
    let mut sites = Vec::new();
    let mut current = "";
    for line in source.lines() {
        let line = line.trim_start();
        if let Some(rest) = line
            .strip_prefix("pub fn ")
            .or_else(|| line.strip_prefix("pub(crate) fn "))
            .or_else(|| line.strip_prefix("fn "))
        {
            current = rest.split(['(', '<']).next().unwrap();
        }
        if (line.contains(".lock_instance(") || line.contains("lock_allctr("))
            && !line.starts_with("fn lock_allctr(")
        {
            sites.push(current);
        }
    }
    similar_asserts::assert_eq!(
        sites,
        [
            "erts_alcu_check_delayed_dealloc",
            "blockscan_step_sweep",
            "alcu_alloc",
            "realloc_allocation",
            "free_thr_spec",
            "free_thr_pref",
            "drain_deallocations",
            "flush_deallocations",
            "validate",
            "stop",
            "fix_shrink",
            // The scheduler's own aux work, as `fix_shrink`; not an instance with a mutex.
            "give_back_free_pages",
            "alcu_info",
            "alcu_info_options",
            "lock_instance",
        ]
    );
}

#[test]
fn foreign_realloc_moves_block_to_calling_instance() {
    let allocators = four_instances();
    let pattern: Vec<u8> = (0..64).collect();
    let expected = pattern.clone();
    let handle = on_owner(&allocators, 1, move |a| {
        let handle = a.alloc(64).unwrap();
        a.write(handle, 0, &pattern).unwrap();
        handle
    });
    let moved = on_owner(&allocators, 2, move |a| {
        let (moved, ptr) = a.realloc_with_ptr(handle, 256).unwrap();
        assert_eq!(ptr, a.allocation_ptr(moved));
        let mut bytes = vec![0; 64];
        a.read(moved, 0, &mut bytes).unwrap();
        assert_eq!(bytes, expected);
        moved
    });
    assert_eq!(moved.instance(), 2);
    // The old block waits in instance 1's queue.
    assert_eq!(info(&allocators, 1).mbcs.blocks_no(), 1);
    similar_asserts::assert_eq!(drain_on_owner(&allocators, 1), 1);
    assert_eq!(info(&allocators, 1).mbcs.blocks_no(), 0);
    on_owner(&allocators, 2, move |a| a.free(moved));
}

#[test]
fn same_instance_realloc_stays_on_the_owner() {
    let allocators = four_instances();
    let (instance, blocks) = on_owner(&allocators, 1, |a| {
        let handle = a.alloc(64).unwrap();
        let grown = a.realloc(handle, 256).unwrap();
        let blocks = a.info(1, false).mbcs.blocks_no();
        a.free(grown);
        (grown.instance(), blocks)
    });
    assert_eq!(instance, 1);
    // No old block waits for a delayed free.
    assert_eq!(blocks, 1);
    let (_, status) = owner_pass(&allocators, 1);
    assert_eq!(status, DdStatus::default());
}

#[test]
fn read_write_allocation_ptr_do_not_wait_for_owner_instance() {
    let allocators = four_instances();
    let handle = allocators.alloc(32).unwrap();
    assert_eq!(handle.instance(), 0);
    let guard = allocators.mutex(0).lock();
    let (tx, rx) = mpsc::channel();
    let worker_allocators = Arc::clone(&allocators);
    let worker = thread::spawn(move || {
        worker_allocators.write(handle, 8, b"pointer only").unwrap();
        let mut bytes = [0; 12];
        worker_allocators.read(handle, 8, &mut bytes).unwrap();
        let ptr = worker_allocators.allocation_ptr(handle);
        tx.send((bytes, ptr as usize)).unwrap();
    });
    let (bytes, ptr) = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("pointer-only access must not wait for the owner instance lock");
    drop(guard);
    worker.join().unwrap();
    assert_eq!(&bytes, b"pointer only");
    assert_eq!(ptr, payload(&allocators, handle));
    assert!(matches!(
        allocators.write(handle, 30, b"abc"),
        Err(AllocError::OutOfBounds)
    ));
    allocators.free(handle);
}

/// docs/runtime/resident-memory.md: a free block unchanged between two looks loses its whole
/// pages, a block used between them and the blocks in use keep theirs.
#[cfg(target_os = "linux")]
#[test]
fn cold_free_blocks_give_their_pages_back() {
    const SIZE: usize = 128 * 1024;
    start();
    let allocators = Arc::new(ThreadSpecificAllocators::new(
        2,
        Strategy::AoffCbf,
        AllocUtilOptions {
            sbct: 32 * 1024 * 1024,
            mmbcs: 4 * 1024 * 1024,
            acul: 60,
            // No block of a carrier is discarded when it is freed.
            acful: 0,
            acnl: 8,
            cpool: Some('H'),
            ..AllocUtilOptions::default()
        },
    ));
    on_owner(&allocators, 1, |allocators| {
        let fill = |ptr: *mut u64| {
            for word in 0..SIZE / 8 {
                // SAFETY: the word lies in a live block of `SIZE` bytes.
                unsafe { ptr.add(word).write_volatile(0x5a5a) };
            }
        };
        // SAFETY: the blocks stay mapped: their carrier holds blocks in use.
        let middle = |ptr: *mut u64| unsafe { ptr.add(SIZE / 16).read_volatile() };
        let blocks: Vec<_> = (0..8)
            .map(|_| allocators.alloc_with_ptr(SIZE).unwrap())
            .collect();
        for block in &blocks {
            fill(block.1);
        }
        similar_asserts::assert_eq!(allocators.give_back_free_pages_at(1), false);
        let (cold, late) = ([1, 3], 5);
        for ix in cold {
            allocators.free(blocks[ix].0);
        }
        similar_asserts::assert_eq!(allocators.give_back_free_pages_at(1), true);
        similar_asserts::assert_eq!(cold.map(|ix| middle(blocks[ix].1)), [0x5a5a; 2]);
        allocators.free(blocks[late].0);
        similar_asserts::assert_eq!(allocators.give_back_free_pages_at(1), true);
        similar_asserts::assert_eq!(cold.map(|ix| middle(blocks[ix].1)), [0; 2]);
        similar_asserts::assert_eq!(middle(blocks[late].1), 0x5a5a);
        // The three blocks are used again; one of them once more between two looks.
        let mut again: Vec<_> = (0..3)
            .map(|_| allocators.alloc_with_ptr(SIZE).unwrap())
            .collect();
        let hot = again.pop().unwrap();
        fill(hot.1);
        allocators.free(hot.0);
        similar_asserts::assert_eq!(allocators.give_back_free_pages_at(1), true);
        let used = allocators.alloc_with_ptr(SIZE).unwrap();
        similar_asserts::assert_eq!(used.1, hot.1);
        fill(used.1);
        allocators.free(used.0);
        similar_asserts::assert_eq!(allocators.give_back_free_pages_at(1), true);
        similar_asserts::assert_eq!(middle(hot.1), 0x5a5a);
        similar_asserts::assert_eq!(allocators.give_back_free_pages_at(1), false);
        similar_asserts::assert_eq!(middle(hot.1), 0);
        // Nothing follows until a block is freed again.
        similar_asserts::assert_eq!(allocators.give_back_free_pages_at(1), false);
        for ix in [0, 2, 4, 6, 7] {
            similar_asserts::assert_eq!(middle(blocks[ix].1), 0x5a5a);
        }
        allocators.validate(1);
    });
}
