//! Tests of `arinsal_alloc::sspa` (erl_sched_spec_pre_alloc.h) on the booted runtime: the pool
//! owner is normal scheduler 1, a managed thread, as `erts_sspa_alloc`'s owner is in erts.

use crate::interrupt::{Interrupted, with_interruptions};
use arinsal_alloc::sspa::{Block, CACHE_LINE, ChunkHeader, Head, LocalFreeList, SspaPool, Tail};
use arinsal_vm::nif_test_support::{
    run_on_normal_scheduler, run_on_scheduler, start_nif_test_scheduler, start_test_schedulers,
    wait_for_thread_progress,
};
use similar_asserts::assert_eq;
use std::collections::HashSet;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::time::Duration;

#[test]
fn remote_frees_return_to_the_owner_chunk() {
    assert_eq!(std::mem::size_of::<Block>(), 8);
    assert_eq!(std::mem::size_of::<Tail>(), CACHE_LINE);
    assert_eq!(std::mem::size_of::<Head>(), 48);
    assert_eq!(std::mem::size_of::<LocalFreeList>(), 24);
    assert_eq!(std::mem::size_of::<ChunkHeader>(), 192);
    start_nif_test_scheduler();
    let pool = Arc::new(SspaPool::new(40, 12, 1).unwrap());
    let owner = Arc::clone(&pool);
    let addresses: Vec<usize> = run_on_normal_scheduler(move || {
        let blocks: Vec<_> = (0..12)
            .map(|_| owner.alloc(0).unwrap().as_ptr() as usize)
            .collect();
        assert!(owner.alloc(0).is_none());
        blocks
    });
    std::thread::scope(|scope| {
        for (scheduler, batch) in addresses.chunks(3).enumerate() {
            let pool = &pool;
            scope.spawn(move || {
                for address in batch {
                    let block = NonNull::new(*address as *mut u8).unwrap();
                    assert!(pool.free(scheduler as isize + 1, block));
                }
            });
        }
    });

    let expected: HashSet<_> = addresses.into_iter().collect();
    let mut actual = HashSet::new();
    for _ in 0..256 {
        wait_for_thread_progress();
        let owner = Arc::clone(&pool);
        if let Some(block) =
            run_on_normal_scheduler(move || owner.alloc(0).map(|b| b.as_ptr() as usize))
        {
            actual.insert(block);
            if actual.len() == expected.len() {
                break;
            }
        }
    }
    assert_eq!(actual, expected);
    let owner = Arc::clone(&pool);
    run_on_normal_scheduler(move || {
        for block in actual {
            assert!(owner.free(0, NonNull::new(block as *mut u8).unwrap()));
        }
    });
}

/// Three schedulers take blocks from their own chunks, and these and two threads that are no
/// scheduler give them back: a block has one user at a time, and in the end every chunk hands
/// out all of its blocks again.
#[test]
fn random_use_of_a_pool() {
    const SCHEDULERS: usize = 3;
    const WORDS: usize = 5;
    struct InUse(*mut u64, u64);
    // SAFETY: the holder of the value is the one user of the block.
    unsafe impl Send for InUse {}
    impl InUse {
        fn new(block: NonNull<u8>, mark: u64) -> Self {
            let block = Self(block.as_ptr().cast(), mark);
            for n in 0..WORDS {
                // SAFETY: the block holds WORDS words and is ours.
                unsafe { block.0.add(n).write(mark + n as u64) };
            }
            block
        }
        fn check(&self) {
            for n in 0..WORDS {
                // SAFETY: as above.
                assert_eq!(unsafe { self.0.add(n).read() }, self.1 + n as u64);
            }
        }
    }
    /// Look at the blocks, then free them with nothing between two frees: a thread that is
    /// stopped is then most likely stopped inside one.
    fn give_back(blocks: Vec<InUse>, pool: &SspaPool, ix: isize) {
        blocks.iter().for_each(InUse::check);
        for block in blocks {
            assert!(pool.free(ix, NonNull::new(block.0.cast()).unwrap()));
        }
    }
    start_test_schedulers(SCHEDULERS);
    let pool = Arc::new(SspaPool::new(8 * WORDS, 300, SCHEDULERS).unwrap());
    // `requested` and a quarter more for each thread, shared among them.
    let blocks = (300 + (299 / 4 + 1) * SCHEDULERS) / SCHEDULERS;
    let passed = Arc::new(Mutex::new(Vec::<InUse>::new()));
    let taken = Arc::new(AtomicUsize::new(0));
    let run = |ix: isize,
               state: &mut u64,
               steps: usize,
               pool: &SspaPool,
               passed: &Mutex<Vec<InUse>>,
               taken: &AtomicUsize| {
        let _interrupted = Interrupted::here();
        for _ in 0..steps {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            let below = |n: usize| (*state >> 20) as usize % n;
            if ix >= 0 && below(5) < 3 {
                // As free: with little between two of them, others get far while one stands still.
                let blocks: Vec<_> = (0..below(60))
                    .filter_map(|_| pool.alloc(ix as usize))
                    .map(|block| InUse::new(block, *state >> 8))
                    .collect();
                taken.fetch_add(blocks.len(), Ordering::Relaxed);
                passed.lock().unwrap().extend(blocks);
            } else {
                let blocks = {
                    let mut passed = passed.lock().unwrap();
                    let left = passed.len().saturating_sub(below(100));
                    passed.split_off(left)
                };
                give_back(blocks, pool, ix);
            }
        }
    };
    // Blocks come back after thread progress. Schedulers that have nothing but this work, as in
    // OTP, move it only when all are idle for a moment: they begin each round together.
    let round = Barrier::new(SCHEDULERS);
    let run_threads = || {
        std::thread::scope(|scope| {
            for thread in 0..SCHEDULERS + 2 {
                let (pool, passed, taken, round) = (&pool, &passed, &taken, &round);
                scope.spawn(move || {
                    let mut state = 0x9e37_79b9_7f4a_7c15_u64.wrapping_mul(thread as u64 + 1);
                    for _ in 0..800 {
                        if thread < SCHEDULERS {
                            let shared = (Arc::clone(pool), Arc::clone(passed), Arc::clone(taken));
                            round.wait();
                            state = run_on_scheduler(thread + 1, move || {
                                run(
                                    thread as isize,
                                    &mut state,
                                    400,
                                    &shared.0,
                                    &shared.1,
                                    &shared.2,
                                );
                                state
                            });
                        } else {
                            run(-1, &mut state, 400, pool, passed, taken);
                        }
                    }
                });
            }
        })
    };
    let ((), stops) = with_interruptions(Duration::from_micros(50), run_threads);
    eprintln!("{stops} stops, {} blocks", taken.load(Ordering::Relaxed));
    assert!(stops > 100, "{stops} stops");
    assert!(taken.load(Ordering::Relaxed) > 50 * SCHEDULERS * blocks);
    give_back(std::mem::take(&mut *passed.lock().unwrap()), &pool, -1);
    let mut all = HashSet::new();
    for ix in 0..SCHEDULERS {
        let mut own = 0;
        for _ in 0..200 {
            let owner = Arc::clone(&pool);
            let more = run_on_scheduler(ix + 1, move || {
                // A pool that has nothing looks for remote frees every tenth time only.
                (0..40 * blocks)
                    .filter_map(|_| owner.alloc(ix).map(|block| block.as_ptr() as usize))
                    .collect::<Vec<_>>()
            });
            own += more.len();
            for block in more {
                assert!(all.insert(block), "{block:#x} twice");
            }
            if own == blocks {
                break;
            }
            wait_for_thread_progress();
        }
        assert_eq!(own, blocks, "blocks of chunk {ix}");
    }
}
