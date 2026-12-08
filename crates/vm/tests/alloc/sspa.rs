//! Tests of `arinsal_alloc::sspa` (erl_sched_spec_pre_alloc.h) on the booted runtime: the pool
//! owner is normal scheduler 1, a managed thread, as `erts_sspa_alloc`'s owner is in erts.

use arinsal_alloc::sspa::{Block, CACHE_LINE, ChunkHeader, Head, LocalFreeList, SspaPool, Tail};
use arinsal_vm::nif_test_support::{
    run_on_normal_scheduler, start_nif_test_scheduler, wait_for_thread_progress,
};
use similar_asserts::assert_eq;
use std::collections::HashSet;
use std::ptr::NonNull;
use std::sync::Arc;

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
