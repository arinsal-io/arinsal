//! Every instance used at once with random requests: three schedulers on their own instances,
//! two threads that are no scheduler on instance 0, all of them passing blocks to each other.
//!
//! Each block is filled to its last byte with a pattern of its own, looked at when it changes
//! hands and before it is freed, so memory handed out twice, or taken back while it is in use
//! (a cached block, a carrier on its way between instances, pages given back), shows as a broken
//! pattern. When all threads stand still the statistics have to name exactly the blocks still
//! held, and nothing once these are freed. Strategy, options and requests come from the seed.
//!
//! The short run has fixed seeds. By hand, for as long as wanted and with a new seed per round:
//!
//! ```text
//! SEED=1 SECONDS=2700 cargo nextest run --release -p arinsal_vm --test alloc \
//!     random_use_of_every_instance_for_long --run-ignored only --no-capture
//! ```

use super::*;
use crate::interrupt::{Interrupted, with_interruptions};
use arinsal_alloc::alloc_util::{FREE_PAGES_STEP, FreePagesLook};
use arinsal_alloc::instances::{
    ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC, ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM,
};
use arinsal_alloc::typed::{LINK_SIZE, MONITOR_SIZE, PROC_SIZE};
use similar_asserts::assert_eq;
use std::sync::Mutex;
use std::time::Instant;

/// `xorshift64`.
#[derive(Clone)]
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        // Neighbouring seeds start far apart.
        Self((seed ^ 0x9e37_79b9_7f4a_7c15).wrapping_mul(0xd129_0b26_9d5c_8e6b) | 1)
    }

    fn below(&mut self, below: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 20) as usize % below
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[self.below(from.len())]
    }
}

/// A block in use, filled with the words `mark`, `mark + 1`, ... and a tail of `mark` bytes.
struct Block {
    handle: InstanceAllocation,
    address: usize,
    size: usize,
    mark: u64,
    /// Index of its fixed-size type.
    fixed: Option<usize>,
}

impl Block {
    fn new((handle, ptr): (InstanceAllocation, *mut u64), size: usize, mark: u64) -> Self {
        let mut block = Self {
            handle,
            address: ptr as usize,
            size,
            mark,
            fixed: None,
        };
        block.fill();
        block
    }

    fn bytes(&mut self) -> &mut [u8] {
        crate::bytes_in_use(self.address, self.size)
    }

    fn fill(&mut self) {
        let mark = self.mark;
        let (words, tail) = self.bytes().as_chunks_mut::<8>();
        for (word, n) in words.iter_mut().zip(0_u64..) {
            *word = mark.wrapping_add(n).to_ne_bytes();
        }
        tail.fill(mark as u8);
    }

    /// The first `size` bytes are as they were written.
    fn check(&mut self, size: usize) {
        let (mark, address, whole) = (self.mark, self.address, self.size);
        let intact = |at: usize, seen: &[u8], expected: &[u8]| {
            assert!(
                seen == expected,
                "byte {at} of the {whole} byte block at {address:#x}: {seen:x?}, not {expected:x?}"
            );
        };
        for (word, n) in self.bytes()[..size].chunks(8).zip(0_usize..) {
            if word.len() == 8 {
                intact(n * 8, word, &mark.wrapping_add(n as u64).to_ne_bytes());
            } else if size == whole {
                intact(n * 8, word, &[mark as u8; 8][..word.len()]);
            }
        }
    }

    /// Frees the block, which was looked at.
    fn free(self, a: &ThreadSpecificAllocators) {
        match self.fixed {
            Some(fix_ix) => a.fix_free_at(thread_alloc_ix(), fix_ix, self.handle),
            None => a.free(self.handle),
        }
    }
}

/// How often each mechanism ran: a run that missed one proves nothing about it.
#[derive(Clone, Copy, Debug, Default)]
struct Seen {
    /// The block freed last served the next request of its size.
    reused_at_once: usize,
    grown_in_place: usize,
    moved: usize,
    freed_elsewhere: usize,
    freed_by_no_scheduler: usize,
    single_block_carriers: usize,
    pooled_carriers: usize,
    fetched_carriers: usize,
    looks_for_cold_pages: usize,
    looks_interrupted: usize,
}

impl Seen {
    fn add(&mut self, other: Self) {
        self.reused_at_once += other.reused_at_once;
        self.grown_in_place += other.grown_in_place;
        self.moved += other.moved;
        self.freed_elsewhere += other.freed_elsewhere;
        self.freed_by_no_scheduler += other.freed_by_no_scheduler;
        self.single_block_carriers += other.single_block_carriers;
        self.pooled_carriers += other.pooled_carriers;
        self.fetched_carriers += other.fetched_carriers;
        self.looks_for_cold_pages += other.looks_for_cold_pages;
        self.looks_interrupted += other.looks_interrupted;
    }
}

/// One thread's part of the run, moved to its scheduler for every job.
struct Worker {
    /// The instance it allocates on; 0 for a thread that is no scheduler.
    own: usize,
    random: Random,
    held: Vec<Block>,
    seen: Seen,
    fixed_sizes: bool,
    largest: usize,
    /// A look at the free blocks of the instance is under way.
    looking: bool,
}

/// Blocks on their way to another thread.
type Passed = Arc<Mutex<Vec<Block>>>;

impl Worker {
    fn size(&mut self) -> usize {
        8 + match self.random.below(16) {
            0 => self.random.below(self.largest),
            1 => self.random.below(12_000),
            2..=4 => self.random.below(2100),
            _ => self.random.below(24) * 8,
        }
    }

    fn alloc(&mut self, a: &ThreadSpecificAllocators) {
        let mark = (self.random.0 << 8) | self.own as u64;
        if self.fixed_sizes {
            let (fix_ix, size) = self.random.pick(&[
                (ErtsAlcType::PROC.fix_type_ix(), PROC_SIZE),
                (ErtsAlcType::MONITOR.fix_type_ix(), MONITOR_SIZE),
                (ErtsAlcType::LINK.fix_type_ix(), LINK_SIZE),
            ]);
            let block = a
                .fix_alloc_with_ptr_at(thread_alloc_ix(), fix_ix, size)
                .unwrap();
            let mut block = Block::new(block, size, mark);
            block.fixed = Some(fix_ix);
            self.held.push(block);
            return;
        }
        let size = self.size();
        let block = Block::new(a.alloc_with_ptr(size).unwrap(), size, mark);
        assert_eq!(block.handle.instance(), self.own);
        self.held.push(block);
    }

    fn free(&mut self, a: &ThreadSpecificAllocators, mut block: Block) {
        block.check(block.size);
        self.count_free(&block);
        let (address, size, reuse) = (block.address, block.size, block.fixed.is_none());
        block.free(a);
        if reuse && self.random.below(4) == 0 {
            let again = a.alloc_with_ptr(size).unwrap();
            self.seen.reused_at_once += usize::from(again.1 as usize == address);
            let mark = self.random.0;
            self.held.push(Block::new(again, size, mark));
        }
    }

    fn count_free(&mut self, block: &Block) {
        let elsewhere = block.handle.instance() != self.own;
        self.seen.freed_elsewhere += usize::from(elsewhere);
        self.seen.freed_by_no_scheduler += usize::from(elsewhere && self.own == 0);
    }

    fn realloc(&mut self, a: &ThreadSpecificAllocators, mut block: Block) {
        let size = match self.random.below(3) {
            0 => self.size(),
            1 => block.size + 8 * self.random.below(40),
            _ => block.size - self.random.below(block.size),
        };
        block.check(block.size);
        let (handle, ptr) = a.realloc_with_ptr(block.handle, size).unwrap();
        let grown = size > block.size;
        let kept = block.size.min(size);
        if ptr as usize != block.address {
            self.seen.moved += 1;
        } else if grown {
            self.seen.grown_in_place += 1;
        }
        let whole = kept == block.size;
        block.handle = handle;
        block.address = ptr as usize;
        if whole {
            block.check(kept);
        }
        block.size = size;
        if !whole {
            block.check(kept & !7);
        }
        block.mark = block.mark.wrapping_mul(31).wrapping_add(size as u64);
        block.fill();
        self.held.push(block);
    }

    fn steps(&mut self, a: &ThreadSpecificAllocators, passed: &Passed, target: usize) {
        let _interrupted = Interrupted::here();
        for _ in 0..200 {
            let held = self.held.len();
            let op = self.random.below(16);
            if held == 0 || held < target && op < 9 || held <= 2 * target && op < 5 {
                self.alloc(a);
                continue;
            }
            let ix = self.random.below(held);
            let block = self.held.swap_remove(ix);
            match op {
                0..=1 => passed.lock().unwrap().push(block),
                2..=3 if block.fixed.is_none() => self.realloc(a, block),
                _ => self.free(a, block),
            }
        }
        // Take what others passed: as much as they left there, one lock for all.
        let mut taken = {
            let mut passed = passed.lock().unwrap();
            let keep = passed.len() / 2;
            passed.split_off(keep)
        };
        for block in &mut taken {
            block.check(block.size);
        }
        // Half of them go at once, with nothing between two frees: a thread that is stopped is
        // then most likely stopped inside one.
        let kept = taken.split_off(taken.len() / 2);
        self.held.extend(kept);
        for block in taken {
            self.count_free(&block);
            block.free(a);
        }
        match self.random.below(8) {
            0..=2 => a.handle_owner_work(self.own, &mut DdStatus::default()),
            3 if self.own != 0 => {
                // A step of any size that gets on, mostly a small one, since few carriers have
                // something new; the look goes on in a later round.
                if !self.looking {
                    a.begin_free_pages_look_at(self.own);
                }
                let mut left = self.random.pick(&[250, 250, 250, FREE_PAGES_STEP]);
                let state = a.give_back_free_pages_at(self.own, &mut left);
                self.looking = state == FreePagesLook::Unfinished;
                self.seen.looks_for_cold_pages += usize::from(state == FreePagesLook::Again);
                self.seen.looks_interrupted += usize::from(self.looking);
            }
            4 => a.validate(self.own),
            5 if self.fixed_sizes => {
                // Everything, or what the list did not need since the last time.
                let flags = [
                    0,
                    ERTS_SSI_AUX_WORK_FIX_ALLOC_LOWER_LIM | ERTS_SSI_AUX_WORK_FIX_ALLOC_DEALLOC,
                ][self.random.below(2)];
                a.fix_shrink_at(self.own, flags);
            }
            _ => {}
        }
    }
}

/// Strategy and options, as `+M` flags set them, of the allocator the seed asks for.
fn random_allocator(random: &mut Random) -> (Strategy, AllocUtilOptions, bool) {
    // The carrier pool exists only for the address order family.
    let pooling = random.below(4) != 0;
    let strategy = if pooling {
        random.pick(&[
            Strategy::Aoff,
            Strategy::AoffCbf,
            Strategy::AoffCaobf,
            Strategy::AgeffCaoff,
            Strategy::AgeffCbf,
            Strategy::AgeffCaobf,
        ])
    } else {
        random.pick(&[
            Strategy::BestFit,
            Strategy::AddressOrderBestFit,
            Strategy::GoodFit,
            Strategy::Afit,
            Strategy::AoffCbf,
        ])
    };
    let defaults = AllocUtilOptions::default();
    let options = AllocUtilOptions {
        sbct: random.pick(&[16 * 1024, defaults.sbct, 32 * 1024 * 1024]),
        mmbcs: random.pick(&[4096, defaults.mmbcs]),
        smbcs: random.pick(&[4096, defaults.smbcs]),
        lmbcs: random.pick(&[4096, 512 * 1024, defaults.lmbcs]),
        mbcgs: random.pick(&[1, defaults.mbcgs]),
        rsbcmt: random.pick(&[0, defaults.rsbcmt, 100]),
        rmbcmt: random.pick(&[0, defaults.rmbcmt, 100]),
        rsbcst: random.pick(&[0, defaults.rsbcst, 100]),
        acul: if pooling {
            random.pick(&[45, 60, 99])
        } else {
            0
        },
        acful: if pooling {
            random.pick(&[0, 50, 90])
        } else {
            0
        },
        acnl: if pooling {
            random.pick(&[1, 8, 1000])
        } else {
            0
        },
        acfml: random.pick(&[0, 16, 4096]),
        cpool: pooling.then_some('H'),
        atags: random.pick(&[0, 0, 1]),
        ramv: random.below(8) == 0,
        ..defaults
    };
    (strategy, options, random.below(3) == 0)
}

/// The blocks `held` and no others are in the statistics, with the bytes they take.
fn assert_statistics(allocators: &Arc<ThreadSpecificAllocators>, held: &[Block], fixed: bool) {
    // A block of a carrier that moved needs a round per instance it passes on its way.
    for _ in 0..3 {
        for instance in 0..=SCHEDULERS {
            if fixed {
                // Blocks on a list for the next request of the type count as in use.
                on_owner(allocators, instance, move |a| a.fix_shrink_at(instance, 0));
            }
            drain_on_owner(allocators, instance);
        }
    }
    let (mut blocks, mut bytes) = (0, 0);
    for instance in 0..=SCHEDULERS {
        on_owner(allocators, instance, move |a| a.validate(instance));
        let info = info(allocators, instance);
        blocks += live_blocks(&info);
        bytes += info.mbcs.blocks_size()
            + info.sbcs.blocks_size()
            + info.mbcs_pool.map_or(0, |pool| pool.blocks_size());
    }
    assert_eq!(blocks, held.len());
    let asked: usize = held.iter().map(|b| b.size + ABLK_HDR_SZ).sum();
    // A tag, the rounding to words and a rest too small for a block of its own.
    let most = asked + held.len() * 128 + single_block_slack(allocators);
    assert!(
        (asked..=most).contains(&bytes),
        "{bytes} bytes of blocks for {asked} bytes in {blocks} blocks"
    );
}

/// A single block carrier counts its block with what it was rounded up to.
fn single_block_slack(allocators: &Arc<ThreadSpecificAllocators>) -> usize {
    (0..=SCHEDULERS)
        .map(|instance| info(allocators, instance).sbcs.carriers_size)
        .sum()
}

fn random_round(seed: u64) -> Seen {
    start();
    let mut random = Random::new(seed);
    let (strategy, options, fixed_sizes) = random_allocator(&mut random);
    let name = if fixed_sizes {
        "fix_alloc"
    } else {
        "eheap_alloc"
    };
    eprintln!("seed {seed}: {name} {strategy:?} {options:?}");
    let allocators = Arc::new(ThreadSpecificAllocators::new_for_type(
        4, strategy, options, name,
    ));
    let passed = Passed::default();
    let largest = random.pick(&[4000, 40_000, 120_000]);
    let mut workers: Vec<_> = [1, 2, 3, 0, 0]
        .into_iter()
        .enumerate()
        .map(|(n, own)| Worker {
            own,
            random: Random::new(seed.wrapping_mul(1000).wrapping_add(n as u64)),
            held: Vec::new(),
            seen: Seen::default(),
            fixed_sizes,
            largest,
            looking: false,
        })
        .collect();
    for phase in 0..6 {
        // Full carriers, then carriers with few blocks left, which move between instances.
        let target = [400, 20][phase % 2];
        let drivers: Vec<_> = workers
            .drain(..)
            .map(|mut worker| {
                let (allocators, passed) = (Arc::clone(&allocators), Arc::clone(&passed));
                thread::spawn(move || {
                    for _ in 0..12 {
                        let passed = Arc::clone(&passed);
                        if worker.own == 0 {
                            worker.steps(&allocators, &passed, target);
                        } else {
                            worker = on_owner(&allocators, worker.own, move |a| {
                                worker.steps(a, &passed, target);
                                worker
                            });
                        }
                    }
                    worker
                })
            })
            .collect();
        workers.extend(drivers.into_iter().map(|driver| driver.join().unwrap()));
        let mut held: Vec<_> = workers.iter_mut().flat_map(|w| w.held.drain(..)).collect();
        held.append(&mut passed.lock().unwrap());
        for block in &mut held {
            block.check(block.size);
        }
        for instance in 1..=SCHEDULERS {
            let info = info(&allocators, instance);
            let pool = info.mbcs_pool.unwrap_or_default();
            workers[0].seen.pooled_carriers += pool.carriers;
            workers[0].seen.single_block_carriers += info.sbcs.carriers;
        }
        assert_statistics(&allocators, &held, fixed_sizes);
        for (n, block) in held.into_iter().enumerate() {
            let taker = n % workers.len();
            workers[taker].held.push(block);
        }
    }
    // The last blocks are freed by whoever holds them.
    for worker in &mut workers {
        let held = std::mem::take(&mut worker.held);
        on_owner(&allocators, worker.own, move |a| {
            for mut block in held {
                block.check(block.size);
                block.free(a);
            }
        });
    }
    assert_statistics(&allocators, &[], fixed_sizes);
    let mut seen = Seen::default();
    for instance in 0..=SCHEDULERS {
        let info = info(&allocators, instance);
        let pool = info.mbcs_pool.unwrap_or_default();
        seen.fetched_carriers += pool.fetch as usize;
        // Only the main carrier stays without a block.
        assert_eq!(
            (info.mbcs.carriers, info.sbcs.carriers, pool.carriers),
            (1, 0, 0),
            "carriers of instance {instance}"
        );
        on_owner(&allocators, instance, move |a| a.stop(instance));
    }
    for worker in &workers {
        seen.add(worker.seen);
    }
    seen
}

#[test]
fn random_use_of_every_instance() {
    let (seen, stops) = with_interruptions(Duration::from_micros(50), || {
        let mut seen = Seen::default();
        for seed in 1..=12 {
            seen.add(random_round(seed));
        }
        seen
    });
    eprintln!("{stops} stops, {seen:?}");
    let Seen {
        reused_at_once,
        grown_in_place,
        moved,
        freed_elsewhere,
        freed_by_no_scheduler,
        single_block_carriers,
        pooled_carriers,
        fetched_carriers,
        looks_for_cold_pages,
        looks_interrupted,
    } = seen;
    for (mechanism, times) in [
        ("reused at once", reused_at_once),
        ("grown in place", grown_in_place),
        ("moved", moved),
        ("freed elsewhere", freed_elsewhere),
        ("freed by no scheduler", freed_by_no_scheduler),
        ("single block carriers", single_block_carriers),
        ("pooled carriers", pooled_carriers),
        ("fetched carriers", fetched_carriers),
        ("looks for cold pages", looks_for_cold_pages),
        ("looks interrupted", looks_interrupted),
        ("threads stopped", stops),
    ] {
        assert!(times > 10, "{mechanism}: {times}");
    }
}

#[test]
#[ignore = "long run by hand, see the module"]
fn random_use_of_every_instance_for_long() {
    let number = |name: &str, default| {
        std::env::var(name).map_or(default, |value| value.parse::<u64>().unwrap())
    };
    let (seed, end) = (
        number("SEED", 1),
        Instant::now() + Duration::from_secs(number("SECONDS", 600)),
    );
    let mut seen = Seen::default();
    let mut rounds = 0;
    let ((), stops) = with_interruptions(Duration::from_micros(50), || {
        while Instant::now() < end {
            seen.add(random_round(seed.wrapping_mul(1_000_000) + rounds));
            rounds += 1;
        }
    });
    eprintln!("{rounds} rounds, {stops} stops: {seen:?}");
}
