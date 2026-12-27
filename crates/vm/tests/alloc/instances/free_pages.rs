//! The looks at free blocks that give their pages back (docs/runtime/resident-memory.md).

use super::*;
use arinsal_alloc::alloc_util::{BlockscanOp, FREE_PAGES_STEP, FreePagesLook};
use arinsal_alloc::typed::{
    BlockscanState, allocator_for, erts_alloc_begin_free_pages_look,
    erts_alloc_give_back_free_pages,
};
use similar_asserts::assert_eq;

const PAGE: usize = 4096;
const FILLED: u64 = 0x5a5a;

/// Two instances with carriers of `carrier` bytes. No block is discarded when it is freed, and
/// carriers with blocks in use stay out of the pool, where no look goes (`random` has both).
fn instances(carrier: usize) -> Arc<ThreadSpecificAllocators> {
    instances_with(carrier, carrier)
}

/// The same with a main carrier, which never leaves, of `main` bytes, or without one.
fn instances_with(carrier: usize, main: usize) -> Arc<ThreadSpecificAllocators> {
    start();
    Arc::new(ThreadSpecificAllocators::new_for_type(
        2,
        Strategy::AoffCbf,
        AllocUtilOptions {
            atags: 1,
            sbct: 32 * 1024 * 1024,
            mmbcs: main,
            smbcs: carrier,
            lmbcs: carrier,
            acul: 1,
            acful: 0,
            acnl: 1000,
            cpool: Some('H'),
            ..AllocUtilOptions::default()
        },
        "test_alloc",
    ))
}

#[derive(Clone, Copy)]
struct Block {
    handle: InstanceAllocation,
    ptr: *mut u64,
    size: usize,
    /// The address of its carrier.
    carrier: usize,
}

impl Block {
    fn new(a: &ThreadSpecificAllocators, size: usize) -> Self {
        let (handle, ptr) = a.alloc_with_ptr(size).unwrap();
        let carrier = erts_ablk_to_mbc(ptr as usize - ABLK_HDR_SZ);
        let block = Self {
            handle,
            ptr,
            size,
            carrier,
        };
        block.fill();
        block
    }

    /// Writes a word of the block, which is in use.
    fn write(self, word: usize, value: u64) {
        assert!(word < self.size / 8);
        // SAFETY: the word lies in a block in use of `size` bytes.
        unsafe { self.ptr.add(word).write_volatile(value) };
    }

    /// Reads a word of the block, in use or free.
    fn read(self, word: usize) -> u64 {
        assert!(word < self.size / 8);
        // SAFETY: the tests read only blocks whose carrier holds a block in use, so it is mapped.
        unsafe { self.ptr.add(word).read_volatile() }
    }

    fn fill(self) {
        for word in 0..self.size / 8 {
            self.write(word, FILLED);
        }
    }

    /// Whether the page in the middle of the block, in use or free, lost its contents.
    fn gone(self) -> bool {
        let word = self.read(self.size / 16);
        assert!(word == FILLED || word == 0, "{word:#x}");
        word == 0
    }

    /// The first words of the whole pages of the block.
    fn pages(self) -> impl Iterator<Item = usize> {
        let first = (self.ptr as usize).next_multiple_of(PAGE);
        let last = (self.ptr as usize + self.size) & !(PAGE - 1);
        (first..last)
            .step_by(PAGE)
            .map(move |page| (page - self.ptr as usize) / 8)
    }
}

/// The whole pages of the block, in use or free, that lost their contents.
fn pages_gone(block: Block) -> usize {
    block.pages().filter(|&word| block.read(word) == 0).count()
}

/// Writes the first word of each whole page of the block, which is in use.
fn touch_pages(block: Block) {
    block.pages().for_each(|word| block.write(word, FILLED));
}

/// `n` blocks of `size` bytes, then every third of them freed: a hole between two blocks in use.
fn holes(a: &ThreadSpecificAllocators, n: usize, size: usize) -> (Vec<Block>, Vec<Block>) {
    let blocks: Vec<_> = (0..n).map(|_| Block::new(a, size)).collect();
    let (holes, kept): (Vec<_>, Vec<_>) = blocks
        .into_iter()
        .enumerate()
        .partition(|(i, _)| i % 3 == 1);
    let holes: Vec<_> = holes.into_iter().map(|(_, block)| block).collect();
    for hole in &holes {
        a.free(hole.handle);
    }
    (holes, kept.into_iter().map(|(_, block)| block).collect())
}

fn gone(blocks: &[Block]) -> usize {
    blocks.iter().filter(|block| block.gone()).count()
}

fn step(a: &ThreadSpecificAllocators) -> FreePagesLook {
    let state = a.give_back_free_pages_at(1, &mut { FREE_PAGES_STEP });
    a.validate(1);
    state
}

/// A whole look; returns whether another one is to follow.
fn look(a: &ThreadSpecificAllocators) -> bool {
    look_in_steps(a, FREE_PAGES_STEP)
}

fn look_in_steps(a: &ThreadSpecificAllocators, step: isize) -> bool {
    a.begin_free_pages_look_at(1);
    loop {
        match a.give_back_free_pages_at(1, &mut { step }) {
            FreePagesLook::Unfinished => {}
            state => return state == FreePagesLook::Again,
        }
    }
}

/// The address of the carrier of the block at `ptr`.
fn carrier_of(ptr: *mut u64) -> usize {
    erts_ablk_to_mbc(ptr as usize - ABLK_HDR_SZ)
}

/// `n` carriers of 256 KB without a free block, in the order of the carrier list: the handles
/// of the blocks of each.
fn full_carriers(a: &ThreadSpecificAllocators, n: usize) -> Vec<Vec<InstanceAllocation>> {
    let large: Vec<_> = (0..n)
        .map(|_| a.alloc_with_ptr(200 * 1024).unwrap())
        .collect();
    let mut carriers: std::collections::HashMap<_, _> = large
        .iter()
        .map(|&(handle, ptr)| (carrier_of(ptr), vec![handle]))
        .collect();
    assert_eq!(carriers.len(), n);
    // The smallest block fits into any free block: a new carrier means that none is left.
    for size in [1024, 1] {
        loop {
            let (handle, ptr) = a.alloc_with_ptr(size).unwrap();
            let Some(blocks) = carriers.get_mut(&carrier_of(ptr)) else {
                a.free(handle);
                break;
            };
            blocks.push(handle);
        }
    }
    large
        .iter()
        .map(|&(_, ptr)| carriers.remove(&carrier_of(ptr)).unwrap())
        .collect()
}

/// A free block unchanged between two looks loses its whole pages, a block used between them and
/// the blocks in use keep theirs.
#[test]
fn cold_free_blocks_give_their_pages_back() {
    const SIZE: usize = 128 * 1024;
    let allocators = instances(4 * 1024 * 1024);
    on_owner(&allocators, 1, |a| {
        let blocks: Vec<_> = (0..8).map(|_| Block::new(a, SIZE)).collect();
        assert_eq!(look(a), false);
        let (cold, late) = ([1, 3], 5);
        for ix in cold {
            a.free(blocks[ix].handle);
        }
        assert_eq!(look(a), true);
        assert_eq!(cold.map(|ix| blocks[ix].gone()), [false; 2]);
        a.free(blocks[late].handle);
        assert_eq!(look(a), true);
        assert_eq!(cold.map(|ix| blocks[ix].gone()), [true; 2]);
        assert_eq!(blocks[late].gone(), false);
        // The three blocks are used again; one of them once more between two looks.
        let again: Vec<_> = (0..3).map(|_| Block::new(a, SIZE)).collect();
        let hot = again[2];
        a.free(hot.handle);
        assert_eq!(look(a), true);
        let used = Block::new(a, SIZE);
        assert_eq!(used.ptr, hot.ptr);
        a.free(used.handle);
        assert_eq!(look(a), true);
        assert_eq!(hot.gone(), false);
        assert_eq!(look(a), false);
        assert_eq!(hot.gone(), true);
        // Nothing follows until a block is freed again.
        assert_eq!(look(a), false);
        assert_eq!([0, 2, 4, 6, 7].map(|ix| blocks[ix].gone()), [false; 5]);
    });
}

/// The work of a step does not grow with the number of carriers or free blocks: a look at more of
/// them takes more steps. It gives back as much as one without steps would. With eight holes in
/// a carrier, and with 85, which are more than one step gives back.
#[test]
fn a_look_takes_steps_of_bounded_work() {
    for (carrier, pages) in [(512 * 1024, 5), (4096 * 1024, 4)] {
        // A block looked at, a system call and the whole pages of the block.
        let most = FREE_PAGES_STEP as usize / (2 + 10 + pages - 2) + 1;
        let allocators = instances(carrier);
        let steps = [600, 2400].map(|n| {
            on_owner(&allocators, 1, move |a| {
                let (holes, kept) = holes(a, n, pages * PAGE);
                // Steps that end inside a carrier: the blocks marked before are not old yet.
                assert_eq!(look_in_steps(a, 333), true);
                assert_eq!(gone(&holes), 0);
                a.begin_free_pages_look_at(1);
                let (mut steps, mut before) = (1, 0);
                loop {
                    let state = step(a);
                    let now = gone(&holes);
                    assert!(now - before <= most, "{} blocks in a step", now - before);
                    before = now;
                    if state != FreePagesLook::Unfinished {
                        assert_eq!(state, FreePagesLook::Done);
                        break;
                    }
                    steps += 1;
                }
                assert_eq!((gone(&holes), gone(&kept)), (n / 3, 0));
                for block in kept {
                    a.free(block.handle);
                }
                while look(a) {}
                steps
            })
        });
        assert!(steps[0] >= 2 && steps[1] >= 4 * steps[0] - 3, "{steps:?}");
    }
}

/// Between two steps the instance is used as ever: the carrier where the look stands can go, a
/// hole can be used, and new ones come.
#[test]
fn an_instance_changes_between_the_steps_of_a_look() {
    const SIZE: usize = 5 * PAGE;
    let allocators = instances(512 * 1024);
    on_owner(&allocators, 1, |a| {
        let (holes, mut kept) = holes(a, 2400, SIZE);
        assert_eq!(look(a), true);
        a.begin_free_pages_look_at(1);
        let mut freed = std::collections::HashSet::new();
        let mut steps = 0;
        while step(a) == FreePagesLook::Unfinished {
            steps += 1;
            // The carriers a look stands at or comes to next lose their last block.
            let first = holes
                .iter()
                .filter(|hole| !freed.contains(&hole.carrier))
                .find(|hole| !hole.gone())
                .map(|hole| hole.carrier);
            let next = holes
                .iter()
                .map(|hole| hole.carrier)
                .skip_while(|&at| Some(at) != first);
            let next = next.clone().find(|&at| Some(at) != first);
            for at in first.into_iter().chain(next) {
                kept.retain(|block| {
                    let goes = block.carrier == at;
                    if goes {
                        a.free(block.handle);
                    }
                    !goes
                });
                freed.insert(at);
            }
            // A hole taken and left again is new: it keeps its pages.
            let used = Block::new(a, SIZE);
            a.validate(1);
            a.free(used.handle);
        }
        assert!(steps > 3, "{steps} steps");
        assert!(freed.len() > 3, "{} carriers", freed.len());
        assert_eq!(gone(&kept), 0);
        // The looks end once every hole has been seen twice.
        let more = (0..4).take_while(|_| look(a)).count();
        assert!(more < 4);
        let left: Vec<_> = holes
            .into_iter()
            .filter(|hole| !freed.contains(&hole.carrier))
            .collect();
        assert_eq!(gone(&left), left.len());
        assert_eq!(gone(&kept), 0);
    });
}

/// A block freed during a look, behind the place where it stands, is seen by another one.
#[test]
fn a_block_freed_during_a_look_asks_for_another() {
    const SIZE: usize = 5 * PAGE;
    let allocators = instances(512 * 1024);
    on_owner(&allocators, 1, |a| {
        let (holes, kept) = holes(a, 1200, SIZE);
        assert_eq!(look(a), true);
        a.begin_free_pages_look_at(1);
        assert_eq!(step(a), FreePagesLook::Unfinished);
        // Beside a hole that lost its pages: the look is past it.
        let late = kept[0];
        assert_eq!(holes[0].gone(), true);
        a.free(late.handle);
        while step(a) == FreePagesLook::Unfinished {}
        assert_eq!(late.gone(), false);
        assert_eq!(look(a), true);
        assert_eq!(look(a), false);
        assert_eq!(late.gone(), true);
        assert_eq!(gone(&kept[1..]), 0);
    });
}

/// `instrument` scans the carriers of the instance at the same time and marks its place among
/// them with a carrier of its own (`dummy_carriers`), which goes elsewhere with the next part of
/// the scan. When the carrier where a look stands leaves, the look goes on with the next real one.
#[test]
fn a_look_never_stands_at_the_place_of_a_block_scan() {
    const SIZE: usize = 5 * PAGE;
    // Passes the eight holes of a carrier and gives back one: a step ends in every carrier.
    const ONE: isize = 2 + 8 * 2 + 1;
    // As long as the runtime, for the scan.
    let allocators: &'static ThreadSpecificAllocators =
        Box::leak(Box::new(Arc::into_inner(instances(512 * 1024)).unwrap()));
    run_on_scheduler(1, move || {
        let a = allocators;
        // The first part of the scan ends after some 400 blocks, in one of these carriers.
        for victim in 10..24 {
            let (holes, kept) = holes(a, 1800, SIZE);
            let mut order: Vec<_> = holes.iter().map(|hole| hole.carrier).collect();
            order.dedup();
            let (here, other): (Vec<_>, Vec<_>) = holes
                .into_iter()
                .partition(|hole| hole.carrier == order[victim]);
            assert_eq!(look(a), true);
            let mut scan = BlockscanState::dispatch(a, 1).unwrap();
            assert!(scan.step_sweep(false, |_, _| {}, &mut 0)); // the pool
            assert!(scan.step_sweep(false, |_, _| {}, &mut 0));
            assert_eq!(scan.next_op(), Some(BlockscanOp::SweepMbcs));
            a.begin_free_pages_look_at(1);
            while gone(&here) == 0 {
                let state = a.give_back_free_pages_at(1, &mut { ONE });
                assert_eq!(state, FreePagesLook::Unfinished);
            }
            let (leaving, kept): (Vec<_>, Vec<_>) = kept
                .into_iter()
                .partition(|block| block.carrier == order[victim]);
            for block in leaving {
                a.free(block.handle);
            }
            while scan.next_op() != Some(BlockscanOp::Finish) {
                assert!(scan.step_sweep(false, |_, _| {}, &mut 0));
            }
            while a.give_back_free_pages_at(1, &mut { FREE_PAGES_STEP })
                == FreePagesLook::Unfinished
            {}
            assert_eq!(gone(&other), other.len(), "carrier {victim}");
            assert_eq!(gone(&kept), 0);
            a.validate(1);
            for block in kept {
                a.free(block.handle);
            }
            while look(a) {}
        }
    });
}

/// A carrier without a free block is work too: a look over many of them takes more than one
/// step, and no step does more than its work and the carrier that uses it up. (Without
/// `validate`, which takes a minute for this many carriers.)
#[test]
fn carriers_without_free_blocks_take_steps_too() {
    const CARRIERS: usize = 1200;
    let allocators = instances(256 * 1024);
    on_owner(&allocators, 1, |a| {
        let mut carriers = full_carriers(a, CARRIERS);
        // One hole in the carrier made last, so that a look begins and passes all of them.
        a.free(carriers[CARRIERS - 1].remove(0));
        a.begin_free_pages_look_at(1);
        let mut steps = 0;
        loop {
            let mut left = FREE_PAGES_STEP;
            let state = a.give_back_free_pages_at(1, &mut left);
            steps += 1;
            // A carrier and a block looked at.
            assert!(
                left >= -4,
                "{} units of work in a step",
                FREE_PAGES_STEP - left
            );
            if state != FreePagesLook::Unfinished {
                assert_eq!(state, FreePagesLook::Again);
                break;
            }
        }
        assert!(
            steps >= 2 * CARRIERS / FREE_PAGES_STEP as usize,
            "{steps} steps"
        );
        for handle in carriers.into_iter().flatten() {
            a.free(handle);
        }
        while look(a) {}
    });
}

/// A step that ends between two carriers goes on behind the place of a block scan that lies
/// there, and a look that begins when such a place is the first of the list begins behind it.
/// The carriers have no free block, so a step of two units ends after each of them.
#[test]
fn a_look_passes_the_place_of_a_block_scan() {
    const CARRIERS: usize = 40;
    // As long as the runtime, for the scan. Without a main carrier: the first one can leave.
    let allocators: &'static ThreadSpecificAllocators = Box::leak(Box::new(
        Arc::into_inner(instances_with(256 * 1024, 0)).unwrap(),
    ));
    run_on_scheduler(1, move || {
        let a = allocators;
        let mut carriers = full_carriers(a, CARRIERS);
        let hole = Block::new(a, 64 * 1024);
        let last = Block::new(a, 64 * 1024);
        a.free(hole.handle);
        // The first part of the scan ends after some 400 blocks, behind one of the first
        // carriers.
        let mut scan = BlockscanState::dispatch(a, 1).unwrap();
        assert!(scan.step_sweep(false, |_, _| {}, &mut 0)); // the pool
        assert!(scan.step_sweep(false, |_, _| {}, &mut 0));
        assert_eq!(scan.next_op(), Some(BlockscanOp::SweepMbcs));
        a.begin_free_pages_look_at(1);
        for _ in 0..CARRIERS {
            let state = a.give_back_free_pages_at(1, &mut { 2 });
            assert_eq!(state, FreePagesLook::Unfinished);
            a.validate(1);
        }
        assert_eq!(step(a), FreePagesLook::Again);
        // The first carriers leave: the place of the scan is the first of the list.
        for handle in carriers.drain(..CARRIERS / 2).flatten() {
            a.free(handle);
        }
        a.validate(1);
        a.begin_free_pages_look_at(1);
        a.validate(1);
        assert_eq!(hole.gone(), false);
        while step(a) == FreePagesLook::Unfinished {}
        assert_eq!(hole.gone(), true);
        while scan.next_op() != Some(BlockscanOp::Finish) {
            assert!(scan.step_sweep(false, |_, _| {}, &mut 0));
        }
        a.validate(1);
        assert_eq!(last.gone(), false);
        a.free(last.handle);
        for handle in carriers.into_iter().flatten() {
            a.free(handle);
        }
        while look(a) {}
    });
}

/// A free block of many pages goes back over several steps, a step's worth of pages in each,
/// also when it is the last one of its carrier. Used between two of them it is a new block.
#[test]
fn a_large_block_goes_back_in_parts() {
    const SIZE: usize = 9 * 1024 * 1024;
    const STEP: usize = FREE_PAGES_STEP as usize;
    let allocators = instances(16 * 1024 * 1024);
    on_owner(&allocators, 1, |a| {
        let before = Block::new(a, 64 * 1024);
        let large = Block::new(a, SIZE);
        let after = Block::new(a, 64 * 1024);
        let whole = SIZE / PAGE - 1;
        a.free(large.handle);
        // The other free block is the rest of the carrier, nearly as large and never used.
        assert_eq!(look(a), true);
        assert_eq!(pages_gone(large), 0);
        a.begin_free_pages_look_at(1);
        for part in 1..=2 {
            assert_eq!(step(a), FreePagesLook::Unfinished);
            assert_eq!(pages_gone(large), part * STEP);
        }
        // The end of the block, and the first part of the rest of the carrier.
        assert_eq!(step(a), FreePagesLook::Unfinished);
        assert_eq!(pages_gone(large), whole);
        assert_eq!(step(a), FreePagesLook::Done);
        assert_eq!(look(a), false);
        // Taken and left again with every word written, the block is as new as any other.
        for words in [0, 1] {
            let used = Block::new(a, SIZE);
            assert_eq!(used.ptr, large.ptr);
            a.free(used.handle);
            assert_eq!(look(a), true);
            assert_eq!(pages_gone(large), 0);
            a.begin_free_pages_look_at(1);
            assert_eq!(step(a), FreePagesLook::Unfinished);
            assert_eq!(pages_gone(large), STEP);
            // Taken while part of its pages are gone, by a user that writes every other word
            // at its start, the word of the mark or the one after it, and all of its pages.
            let (handle, ptr) = a.alloc_with_ptr(SIZE).unwrap();
            assert_eq!(ptr, large.ptr);
            for word in (words..64).step_by(2) {
                large.write(word, FILLED);
            }
            touch_pages(large);
            assert_eq!(pages_gone(large), 0);
            a.free(handle);
            // With its mark it goes on losing pages, without it starts anew; all go in the end.
            while step(a) == FreePagesLook::Unfinished {}
            while look(a) {}
            assert_eq!(pages_gone(large), whole, "words {words}");
        }
        assert_eq!(gone(&[before, after]), 0);
    });
}

/// The two words of a look lie below the pages given back, wherever in a page the block
/// starts: a block of more pages than one step gives back loses all of them in a few.
#[test]
fn a_large_block_at_any_place_in_a_page_goes_back() {
    const PAGES: usize = FREE_PAGES_STEP as usize + 100;
    let allocators = instances(8 * 1024 * 1024);
    on_owner(&allocators, 1, |a| {
        for pad in (0..PAGE).step_by(8) {
            let before = a.alloc_with_ptr(PAGE + pad).unwrap();
            let (handle, ptr) = a.alloc_with_ptr(PAGES * PAGE).unwrap();
            let after = a.alloc_with_ptr(PAGE).unwrap();
            let large = Block {
                handle,
                ptr,
                size: PAGES * PAGE,
                carrier: carrier_of(ptr),
            };
            touch_pages(large);
            assert_eq!(pages_gone(large), 0);
            a.free(handle);
            assert_eq!(look(a), true);
            a.begin_free_pages_look_at(1);
            let mut steps = 1;
            while step(a) == FreePagesLook::Unfinished {
                steps += 1;
                assert!(steps < 10, "pad {pad}");
            }
            assert!(steps >= 2, "pad {pad}");
            assert!(pages_gone(large) >= PAGES - 2, "pad {pad}");
            a.free(before.0);
            a.free(after.0);
            while look(a) {}
        }
    });
}

/// What the last user left in a free block can be taken for the words of a look: the block
/// then loses its pages early. It never reaches the pages of another block, whatever the
/// words say.
#[test]
fn words_left_in_a_block_give_back_pages_of_that_block_only() {
    const SIZE: usize = 64 * PAGE;
    let allocators = instances(4 * 1024 * 1024);
    on_owner(&allocators, 1, |a| {
        let below = Block::new(a, SIZE);
        let left: Vec<_> = (0..4)
            .map(|_| (Block::new(a, SIZE), Block::new(a, SIZE)))
            .collect();
        let above = Block::new(a, SIZE);
        let last = Block::new(a, SIZE);
        // The size of the free block that such a block becomes.
        let size = left[0].1.ptr as usize - left[0].0.ptr as usize;
        // "Seen by the look before the first one", and a page of another block in use as the
        // place to go on at, below or above the block. In both orders, for the two words lie
        // side by side.
        let seen = size | 1;
        for (n, &(block, _)) in left.iter().enumerate() {
            let place = if n < 2 { below } else { above };
            let place = (place.ptr as usize + 8 * PAGE) & !(PAGE - 1);
            for word in 0..block.size / 8 {
                let value = if word % 2 == n % 2 { seen } else { place };
                block.write(word, value as u64);
            }
        }
        for &(block, _) in &left {
            a.free(block.handle);
        }
        // Two of them lose their pages with the first look, the others with the second one.
        assert_eq!(look(a), true);
        let early: Vec<_> = left.iter().map(|&(block, _)| pages_gone(block)).collect();
        assert_eq!(early.iter().filter(|&&pages| pages == 0).count(), 2);
        assert_eq!(look(a), false);
        a.validate(1);
        for &(block, kept) in &left {
            assert_eq!(pages_gone(block), SIZE / PAGE - 1);
            assert_eq!(pages_gone(kept), 0);
        }
        for block in [below, above, last] {
            assert_eq!(pages_gone(block), 0);
        }
    });
}

/// The work of a step is that of all allocators of the scheduler together: with free blocks in
/// two of them a step gives back no more than with one. On the instances of the runtime, as
/// its schedulers look at them.
#[test]
fn a_step_is_shared_by_the_allocators_of_a_scheduler() {
    const SIZE: usize = 5 * PAGE;
    const MOST: usize = FREE_PAGES_STEP as usize / (3 + 10) + 1;
    start();
    run_on_scheduler(1, || {
        let allocators = [ErtsAlcType::BINARY, ErtsAlcType::DB_TERM].map(|ty| {
            let a = allocator_for(ty).unwrap();
            (a, holes(a, 600, SIZE))
        });
        let count = |allocators: &[(_, (Vec<Block>, Vec<Block>)); 2]| {
            allocators
                .iter()
                .map(|(_, (holes, _))| gone(holes))
                .sum::<usize>()
        };
        // Blocks of the first and of the last allocator of a step, for a free between two steps.
        let spares = [ErtsAlcType::SL_MPATHS, ErtsAlcType::DRV].map(|ty| {
            let a = allocator_for(ty).unwrap();
            (a, Block::new(a, SIZE), Block::new(a, SIZE))
        });
        let mut spare = true;
        // Whatever look was under way ends, then one that sees the holes, then one in steps.
        let mut before = 0;
        for _ in 0..3 {
            erts_alloc_begin_free_pages_look(1);
            while erts_alloc_give_back_free_pages(1) == FreePagesLook::Unfinished {
                let now = count(&allocators);
                assert!(now - before <= MOST, "{} blocks in a step", now - before);
                before = now;
                // An allocator that the look has nothing to do in gets a free block. That asks
                // for another look; the one under way still goes on with its next step.
                if spare && now > 0 {
                    spare = false;
                    for (a, block, _) in spares {
                        a.free(block.handle);
                    }
                    assert_eq!(
                        erts_alloc_give_back_free_pages(1),
                        FreePagesLook::Unfinished
                    );
                    before = count(&allocators);
                }
            }
        }
        assert!(!spare);
        for (a, _, kept) in spares {
            a.free(kept.handle);
        }
        // All but the holes in carriers that were given up to the pool meanwhile.
        for (a, (holes, kept)) in allocators {
            assert!(gone(&holes) > 100, "{} holes", gone(&holes));
            assert_eq!(gone(&kept), 0);
            for block in kept {
                a.free(block.handle);
            }
        }
    });
}
