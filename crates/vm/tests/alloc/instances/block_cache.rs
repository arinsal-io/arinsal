//! The cache of freed blocks of a scheduler instance (docs/runtime/block-cache.md).

use super::*;
use similar_asserts::assert_eq;

/// Largest payload whose block is cached: 256 classes of 8 bytes, less the block header.
const MAX_CACHED: usize = 255 * 8 - ABLK_HDR_SZ;

fn blocks(allocators: &ThreadSpecificAllocators, instance: usize) -> (usize, usize) {
    let mbcs = allocators.info(instance, false).mbcs;
    (mbcs.blocks_no(), mbcs.blocks_size())
}

/// Three adjacent blocks of `size` bytes, then one more that keeps the last from the free tail.
fn adjacent(allocators: &ThreadSpecificAllocators, size: usize) -> [InstanceAllocation; 4] {
    let handles = [(); 4].map(|()| allocators.alloc(size).unwrap());
    let step = size + ABLK_HDR_SZ;
    for pair in handles.windows(2) {
        assert_eq!(
            payload(allocators, pair[0]) + step,
            payload(allocators, pair[1])
        );
    }
    handles
}

#[test]
fn a_freed_block_serves_the_next_request_of_its_size() {
    let allocators = four_instances();
    on_owner(&allocators, 1, |a| {
        let [first, second, third, guard] = adjacent(a, 88);
        let (addresses, before) = ([first, second].map(|h| payload(a, h)), blocks(a, 1));
        a.free(first);
        a.free(second);
        // Free in the statistics, but not merged: neither block may serve a larger request.
        assert_eq!(blocks(a, 1), (before.0 - 2, before.1 - 2 * 96));
        a.validate(1);
        let large = a.alloc(180).unwrap();
        assert!(!addresses.contains(&payload(a, large)));
        // The last one freed comes first. 72 bytes of a 96 byte block leave too little to split.
        let again = [a.alloc(88).unwrap(), a.alloc(64).unwrap()];
        assert_eq!(again.map(|h| payload(a, h)), [addresses[1], addresses[0]]);
        a.free(large);
        assert_eq!(blocks(a, 1), before);
        a.validate(1);
        for handle in [third, guard, again[0], again[1]] {
            a.free(handle);
        }
        assert_eq!(blocks(a, 1), (0, 0));
        a.validate(1);
    });
}

#[test]
fn a_smaller_request_that_would_split_the_block_does_not_take_it() {
    let allocators = four_instances();
    on_owner(&allocators, 1, |a| {
        let [first, second, third, guard] = adjacent(a, 200);
        let address = payload(a, second);
        a.free(second);
        let small = a.alloc(80).unwrap();
        assert_ne!(payload(a, small), address);
        for handle in [first, third, guard, small] {
            a.free(handle);
        }
        a.validate(1);
    });
}

/// Two adjacent freed blocks serve one request of both their sizes.
fn merges_at_once(a: &ThreadSpecificAllocators, instance: usize, size: usize) {
    let [first, second, third, guard] = adjacent(a, size);
    assert_eq!(first.instance(), instance);
    let address = payload(a, first);
    a.free(first);
    a.free(second);
    a.validate(instance);
    let merged = a.alloc(2 * size + ABLK_HDR_SZ).unwrap();
    assert_eq!(payload(a, merged), address);
    for handle in [merged, third, guard] {
        a.free(handle);
    }
    assert_eq!(blocks(a, instance), (0, 0));
    a.validate(instance);
}

#[test]
fn large_blocks_and_shared_instances_merge_at_once() {
    let allocators = four_instances();
    on_owner(&allocators, 1, |a| merges_at_once(a, 1, MAX_CACHED + 8));
    // A thread that is no scheduler uses instance 0, which is shared under a lock.
    merges_at_once(&allocators, 0, 88);
}

#[test]
fn a_block_grows_into_its_cached_neighbour() {
    let allocators = four_instances();
    on_owner(&allocators, 1, |a| {
        let [first, second, third, guard] = adjacent(a, 104);
        let address = payload(a, first);
        a.write(first, 0, &[7; 104]).unwrap();
        a.free(second);
        a.free(third);
        // Two more of the size, so the neighbour is not the first of its list.
        let (grown, ptr) = a.realloc_with_ptr(first, 210).unwrap();
        assert_eq!(ptr as usize, address);
        let mut kept = [0; 104];
        a.read(grown, 0, &mut kept).unwrap();
        assert_eq!(kept, [7; 104]);
        a.validate(1);
        a.free(grown);
        a.free(guard);
        a.validate(1);
        assert_eq!(blocks(a, 1), (0, 0));
    });
}

#[test]
fn cached_blocks_keep_no_carrier() {
    let allocators = four_instances();
    // The last live block of a carrier is cached itself, or too large for that.
    for last in [40, 4000] {
        on_owner(&allocators, 1, move |a| {
            let carriers = |a: &ThreadSpecificAllocators| a.info(1, false).mbcs.carriers;
            let start = carriers(a);
            let mut fill = Vec::new();
            while carriers(a) == start {
                fill.push(a.alloc(4000).unwrap());
            }
            let new = fill.pop().unwrap();
            let carrier = |h| erts_ablk_to_mbc(payload(a, h) - ABLK_HDR_SZ);
            // What is left of an older carrier comes first when its address is lower.
            let mut alloc_in_new = |size| {
                loop {
                    let handle = a.alloc(size).unwrap();
                    if carrier(handle) == carrier(new) {
                        return handle;
                    }
                    fill.push(handle);
                }
            };
            let small: Vec<_> = (0..20).map(|_| alloc_in_new(120)).collect();
            let kept = alloc_in_new(last);
            a.free(new);
            for handle in small {
                a.free(handle);
            }
            a.validate(1);
            assert_eq!(carriers(a), start + 1);
            a.free(kept);
            assert_eq!(carriers(a), start);
            a.validate(1);
            for handle in fill {
                a.free(handle);
            }
            a.validate(1);
        });
    }
}

#[test]
fn random_blocks_across_schedulers() {
    // Every kind of free index, then the options that let carriers move between instances.
    let kinds = [
        Strategy::AoffCbf,
        Strategy::Aoff,
        Strategy::BestFit,
        Strategy::AddressOrderBestFit,
        Strategy::GoodFit,
        Strategy::Afit,
    ];
    for kind in 0..=kinds.len() {
        let allocators = kinds.get(kind).map_or_else(
            || pooling_allocators(4),
            |&strategy| {
                start();
                let options = AllocUtilOptions::default();
                Arc::new(ThreadSpecificAllocators::new(4, strategy, options))
            },
        );
        let mut held: Vec<(InstanceAllocation, u8)> = Vec::new();
        for round in 0..24_u64 {
            let instance = 1 + (round % 3) as usize;
            held = on_owner(&allocators, instance, move |a| {
                let mut state = 0x9e37_79b9_7f4a_7c15_u64 ^ (round << 20) ^ kind as u64;
                let mut next = move |below: usize| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    (state >> 20) as usize % below
                };
                let check = |handle: InstanceAllocation, mark: u8| {
                    let mut bytes = vec![0; 24];
                    a.read(handle, 0, &mut bytes).unwrap();
                    assert_eq!(bytes, [mark; 24]);
                };
                let target = if round % 6 < 3 { 600 } else { 50 };
                for step in 0..1500 {
                    let size = 24
                        + match next(8) {
                            0 => next(12_000),
                            1 | 2 => next(MAX_CACHED),
                            _ => next(20) * 8,
                        };
                    if held.len() < target && next(3) != 0 {
                        let handle = a.alloc(size).unwrap();
                        a.write(handle, 0, &vec![step as u8; size]).unwrap();
                        held.push((handle, step as u8));
                    } else if !held.is_empty() {
                        let (handle, mark) = held.swap_remove(next(held.len()));
                        check(handle, mark);
                        if next(6) == 0 {
                            let handle = a.realloc(handle, size).unwrap();
                            check(handle, mark);
                            held.push((handle, mark));
                        } else {
                            a.free(handle);
                        }
                    }
                    if step % 500 == 0 {
                        a.validate(instance);
                    }
                }
                a.validate(instance);
                held
            });
        }
        on_owner(&allocators, 1, move |a| {
            for (handle, _) in held {
                a.free(handle);
            }
        });
        for _ in 0..3 {
            for instance in 1..=SCHEDULERS {
                drain_on_owner(&allocators, instance);
            }
        }
        for instance in 1..=SCHEDULERS {
            let info = info(&allocators, instance);
            assert_eq!(live_blocks(&info), 0);
            on_owner(&allocators, instance, move |a| a.validate(instance));
        }
    }
}

#[test]
fn a_long_run_of_frees_goes_past_a_full_cache() {
    let allocators = four_instances();
    on_owner(&allocators, 1, |a| {
        // 19,200 bytes of one size: the cache holds 16 KB.
        let fill: Vec<_> = (0..200).map(|_| a.alloc(88).unwrap()).collect();
        for handle in fill {
            a.free(handle);
        }
        a.validate(1);
        let mut merged = [false; 200];
        for merged in &mut merged {
            let [first, second, third, guard] = [(); 4].map(|()| a.alloc(200).unwrap());
            let address = payload(a, first);
            let adjacent = address + 200 + ABLK_HDR_SZ == payload(a, second);
            a.free(first);
            a.free(second);
            let both = a.alloc(400 + ABLK_HDR_SZ).unwrap();
            *merged = adjacent && payload(a, both) == address;
            for handle in [both, third, guard] {
                a.free(handle);
            }
        }
        a.validate(1);
        // Refused at first, so the two blocks merge; cached once the old size was given up.
        assert!(merged[0]);
        assert!(!merged[199]);
        assert_eq!(blocks(a, 1), (0, 0));
    });
}

#[test]
fn a_full_cache_in_use_is_emptied_for_the_next_block() {
    let allocators = four_instances();
    on_owner(&allocators, 1, |a| {
        // 19,200 bytes of one size: the cache holds 16 KB.
        let fill: Vec<_> = (0..200).map(|_| a.alloc(88).unwrap()).collect();
        for handle in fill {
            a.free(handle);
        }
        a.validate(1);
        // One block of the old size is taken, then another size finds room at once.
        let used = a.alloc(88).unwrap();
        let filler = a.alloc(88).unwrap();
        for handle in [used, filler] {
            a.free(handle);
        }
        for _ in 0..200 {
            let [first, guard] = [(); 2].map(|()| a.alloc(200).unwrap());
            let address = payload(a, first);
            a.free(first);
            let again = a.alloc(200).unwrap();
            assert_eq!(payload(a, again), address);
            a.free(again);
            a.free(guard);
        }
        a.validate(1);
        assert_eq!(blocks(a, 1), (0, 0));
    });
}
