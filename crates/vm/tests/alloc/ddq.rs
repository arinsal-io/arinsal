//! Tests of the delayed-dealloc queue of an allocator instance (`ErtsAllctrDDQueue_t`,
//! erl_alloc_util.c `ddq_enqueue`, `ddq_dequeue`, `ddq_check_incoming`), on the runtime of the
//! one VM image: frees from other threads go through `erts_alcu_free_thr_pref` to the owner's
//! queue and come back through its `erts_alcu_check_delayed_dealloc`.

use arinsal_alloc::DdStatus;
use arinsal_alloc::instances::thread_alloc_ix;
use arinsal_alloc::typed::{
    ErtsAlcType, MAGIC_INDIRECTION_SIZE, MONITOR_SIZE, allocator_for, erts_alloc_fnf, erts_free,
    fix_bytes,
};
use arinsal_vm::nif_test_support::{
    run_on_scheduler, start_test_schedulers, wait_for_thread_progress,
};
use similar_asserts::assert_eq;
use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The fix_alloc types the tests free through one queue, each with its payload size.
const FIX_TYPES: [(ErtsAlcType, usize); 2] = [
    (ErtsAlcType::MINDIRECTION, MAGIC_INDIRECTION_SIZE),
    (ErtsAlcType::MONITOR, MONITOR_SIZE),
];

/// Bytes in use of every [`FIX_TYPES`] fix list on scheduler 1.
fn fix_used_on_1() -> Vec<usize> {
    FIX_TYPES
        .iter()
        .map(|&(ty, _)| fix_bytes(ty, 1).unwrap().1)
        .collect()
}

/// Run `free` on scheduler `ix` and wait for it, from a job of another scheduler.
fn free_on(ix: usize, free: impl FnOnce() + Send + 'static) {
    let (done, freed) = mpsc::channel();
    arinsal_drv::misc_aux_work::schedule_owned(ix, move || {
        free();
        done.send(()).unwrap();
    });
    freed.recv_timeout(Duration::from_secs(60)).unwrap();
}

/// Wait until scheduler 1's fix lists are back to `used`: its delayed-dealloc aux work handled
/// every queued block.
fn wait_for_fix_used_on_1(used: &[usize]) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while run_on_scheduler(1, fix_used_on_1) != used {
        assert!(Instant::now() < deadline, "scheduler 1 kept queued frees");
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Every queued node keeps the allocation type it was enqueued with (`ddq_enqueue` stores it
/// in the block), so each block returns to the fix list of its own type.
#[test]
fn queue_delivers_in_order_after_the_unref_protocol() {
    start_test_schedulers(2);
    let used = run_on_scheduler(1, || {
        let used = fix_used_on_1();
        let blocks: Vec<(ErtsAlcType, usize)> = (0..5)
            .map(|index| {
                let (ty, size) = FIX_TYPES[index % FIX_TYPES.len()];
                (ty, erts_alloc_fnf(ty, size).unwrap().as_ptr() as usize)
            })
            .collect();
        let allocated = fix_used_on_1();
        assert_eq!(allocated[0], used[0] + 3 * MAGIC_INDIRECTION_SIZE);
        assert_eq!(allocated[1], used[1] + 2 * MONITOR_SIZE);
        free_on(2, move || {
            for (ty, address) in blocks {
                erts_free(ty, NonNull::new(address as *mut u8).unwrap());
            }
        });
        assert_eq!(fix_used_on_1(), allocated);
        used
    });
    wait_for_thread_progress();
    wait_for_fix_used_on_1(&used);
}

/// A queued node waits for the thread progress value later than its enqueue
/// (`ddq_check_incoming`), and the owner's pass reports that value as the earliest it needs.
#[test]
fn a_node_stays_queued_until_progress_passes() {
    start_test_schedulers(2);
    const TY: ErtsAlcType = ErtsAlcType::MINDIRECTION;
    let used = run_on_scheduler(1, || {
        let used = fix_used_on_1();
        let address = erts_alloc_fnf(TY, MAGIC_INDIRECTION_SIZE).unwrap().as_ptr() as usize;
        free_on(2, move || {
            assert_eq!(thread_alloc_ix(), 2);
            erts_free(TY, NonNull::new(address as *mut u8).unwrap());
        });
        let allocators = allocator_for(TY).unwrap();
        // This scheduler confirms no progress while it runs this job, so no pass can free it.
        for _ in 0..5 {
            let mut status = DdStatus::default();
            allocators.handle_owner_work(1, &mut status).unwrap();
            assert!(status.need_thr_progress);
            let earliest = status.earliest_thr_progress.unwrap();
            assert!(!arinsal_thr_progress::has_reached_value(earliest));
            assert!(earliest <= arinsal_thr_progress::later_value());
            assert!(earliest > arinsal_thr_progress::current_value());
            assert_eq!(fix_used_on_1()[0], used[0] + MAGIC_INDIRECTION_SIZE);
        }
        used
    });
    wait_for_thread_progress();
    wait_for_fix_used_on_1(&used);
}

/// Producers on three schedulers and on a thread without an instance enqueue concurrently
/// (`ddq_enqueue`'s `cinit` spreads them); the owner delivers every block once.
#[test]
fn concurrent_producers_lose_nothing() {
    const PER_THREAD: usize = 20_000;
    const TY: ErtsAlcType = ErtsAlcType::MINDIRECTION;
    start_test_schedulers(4);
    let (used, batches) = run_on_scheduler(1, || {
        let used = fix_used_on_1();
        let batches: Vec<Vec<usize>> = (0..4)
            .map(|_| {
                (0..PER_THREAD)
                    .map(|_| erts_alloc_fnf(TY, MAGIC_INDIRECTION_SIZE).unwrap().as_ptr() as usize)
                    .collect()
            })
            .collect();
        assert_eq!(
            fix_used_on_1()[0],
            used[0] + 4 * PER_THREAD * MAGIC_INDIRECTION_SIZE
        );
        (used, batches)
    });
    let free_all = |batch: Vec<usize>| {
        move || {
            for address in batch {
                erts_free(TY, NonNull::new(address as *mut u8).unwrap());
            }
        }
    };
    let mut batches = batches.into_iter();
    let mut done = Vec::new();
    for ix in 2..=4 {
        let (sent, finished) = mpsc::channel();
        let free = free_all(batches.next().unwrap());
        arinsal_drv::misc_aux_work::schedule_owned(ix, move || {
            free();
            sent.send(()).unwrap();
        });
        done.push(finished);
    }
    let unmanaged = std::thread::spawn(free_all(batches.next().unwrap()));
    for finished in done {
        finished.recv_timeout(Duration::from_secs(60)).unwrap();
    }
    unmanaged.join().unwrap();
    wait_for_fix_used_on_1(&used);
}
