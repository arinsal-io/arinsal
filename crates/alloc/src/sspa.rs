//! Scheduler specific pre-allocation for message references.
//!
//! Port of `erl_sched_spec_pre_alloc.c` and `erl_sched_spec_pre_alloc.h`, OTP-29.1.1.

use crate::typed::{ErtsAlcType, erts_alloc_permanent_cache_aligned};
use arinsal_thr_progress::{
    current_value, has_reached_value, is_managed_thread, later_value, mb_after_write,
};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// `ERTS_CACHE_LINE_SIZE` (sys.h), the alignment of `erts_sspa_chunk_header_t.tail`.
pub const CACHE_LINE: usize = 64;
/// `ERTS_SSPA_FORCE_THR_CHECK_PROGRESS`: allocations between two looks at thread progress.
const FORCE_PROGRESS: i32 = 10;
/// `ERTS_SSPA_MAX_GET_NEW_LOCAL`: remotely freed blocks taken back at a time.
const MAX_REMOTE: i32 = 5;

/// `erts_sspa_blk_t` (erl_sched_spec_pre_alloc.h).
#[repr(C)]
pub struct Block {
    next: AtomicUsize,
}

/// `erts_sspa_tail_t` (erl_sched_spec_pre_alloc.h).
#[repr(C, align(64))]
pub struct Tail {
    marker: Block,
    last: AtomicUsize,
    um_refc: [AtomicUsize; 2],
    um_refc_ix: AtomicU32,
}

/// The `head` member of `erts_sspa_chunk_header_t` (erl_sched_spec_pre_alloc.h).
#[repr(C)]
pub struct Head {
    no_progress_check: i32,
    used_marker: i32,
    first: usize,
    unref_end: usize,
    next_progress: u64,
    next_progress_reached: i32,
    next_um_refc_ix: i32,
    next_unref_end: usize,
}

/// `erts_sspa_local_freelist_t` (erl_sched_spec_pre_alloc.h).
#[repr(C)]
pub struct LocalFreeList {
    first: usize,
    last: usize,
    count: i32,
    limit: i32,
}

/// `erts_sspa_chunk_header_t` (erl_sched_spec_pre_alloc.h).
#[repr(C, align(64))]
pub struct ChunkHeader {
    tail: Tail,
    head: std::cell::UnsafeCell<Head>,
    local: std::cell::UnsafeCell<LocalFreeList>,
}

/// A preallocated pool with one chunk of blocks per scheduler or thread (`erts_sspa_data_t`),
/// never freed. A free block holds its link; a list ends with 0.
pub struct SspaPool {
    /// `data->start`: the first chunk.
    start: usize,
    /// `data->end`: one past the last chunk.
    end: usize,
    chunk_size: usize,
    block_size: usize,
    block_count: usize,
    threads: usize,
    /// `data->id_generator`: the last thread id handed out by `init_thread_id`.
    id_generator: AtomicUsize,
}

// SAFETY: only the owner mutates a chunk's head and local list; the tail is atomic.
unsafe impl Send for SspaPool {}
// SAFETY: shared access mutates only the atomic remote-free tail; owner state is thread-local.
unsafe impl Sync for SspaPool {}

impl SspaPool {
    /// Allocate one aligned arena and initialize the per-scheduler chunks.
    // Port of `erts_sspa_create`, erl_sched_spec_pre_alloc.c, OTP-29.1.1.
    pub fn new(block_size: usize, requested: usize, threads: usize) -> Option<Self> {
        if threads == 0 || block_size == 0 || requested == 0 {
            return None;
        }
        let block_size = align_up(block_size, 8)?;
        let block_count = if threads == 1 {
            requested
        } else {
            requested.checked_add(((requested - 1) / 4 + 1).checked_mul(threads)?)? / threads
        };
        let chunk_size = align_up(
            align_up(std::mem::size_of::<ChunkHeader>(), CACHE_LINE)?
                .checked_add(block_size.checked_mul(block_count)?)?,
            CACHE_LINE,
        )?;
        let total = chunk_size.checked_mul(threads)?;
        let base = erts_alloc_permanent_cache_aligned(ErtsAlcType::PRE_ALLOC_DATA, total);
        let start = base.as_ptr() as usize;
        let end = start + total;
        let pool = Self {
            start,
            end,
            chunk_size,
            block_size,
            block_count,
            threads,
            id_generator: AtomicUsize::new(0),
        };
        for ix in 0..threads {
            pool.init_chunk(ix);
        }
        Some(pool)
    }

    /// Allocate from the chunk `ix` of the calling thread; `None` when it has no block left and
    /// the caller must use the ordinary allocator.
    ///
    /// Contract: no other thread passes this `ix`, here or to [`Self::free`].
    // Port of `erts_sspa_alloc`, erl_sched_spec_pre_alloc.h, OTP-29.1.1 (ERTS_GLB_INLINE).
    #[inline]
    pub fn alloc(&self, ix: usize) -> Option<NonNull<u8>> {
        if ix >= self.threads {
            return None;
        }
        let header = self.header(ix);
        // SAFETY: only the owner of a chunk, the caller, uses its head and its local list.
        let head = unsafe { &mut *header.head.get() };
        // SAFETY: as above.
        let local = unsafe { &mut *header.local.get() };
        let mut block = self.pop(local);
        if local.count <= local.limit {
            block = self.process_remote_frees(&header.tail, head, local, block);
        } else if head.no_progress_check < FORCE_PROGRESS {
            head.no_progress_check += 1;
        }
        NonNull::new(block as *mut u8)
    }

    /// Take the first block of the local list, 0 when it is empty.
    #[inline(always)]
    fn pop(&self, local: &mut LocalFreeList) -> usize {
        let block = local.first;
        if block != 0 {
            local.first = self.block(block).next.load(Ordering::Relaxed);
            local.count -= 1;
            if local.first == 0 {
                local.last = 0;
            }
        }
        block
    }

    /// Return a block to its owner; false means it belongs to another allocator.
    // Port of `erts_sspa_free`, erl_sched_spec_pre_alloc.h, OTP-29.1.1 (ERTS_GLB_INLINE).
    #[inline]
    pub fn free(&self, ix: isize, block: NonNull<u8>) -> bool {
        let Some(owner) = self.ptr_to_index(block.as_ptr()) else {
            return false;
        };
        let header = self.header(owner);
        let address = block.as_ptr() as usize;
        if owner as isize != ix {
            self.remote_free(&header.tail, address, owner as isize - ix);
            return true;
        }
        // SAFETY: only the owner of a chunk, the caller, uses its local list.
        let local = unsafe { &mut *header.local.get() };
        self.block(address)
            .next
            .store(local.first, Ordering::Relaxed);
        local.first = address;
        if local.last == 0 {
            local.last = address;
        }
        local.count += 1;
        true
    }

    // Port of `erts_sspa_create` (the chunk loop), erl_sched_spec_pre_alloc.c, OTP-29.1.1.
    fn init_chunk(&self, ix: usize) {
        let first = self.chunk_start(ix);
        let last = first + (self.block_count - 1) * self.block_size;
        for address in (first..=last).step_by(self.block_size) {
            let next = if address == last {
                0
            } else {
                address + self.block_size
            };
            let block = Block {
                next: AtomicUsize::new(next),
            };
            // SAFETY: the block lies in the arena, which `new` still owns alone.
            unsafe { (address as *mut Block).write(block) };
        }
        let header = self.chunk_header_start(ix);
        let marker = header + std::mem::offset_of!(ChunkHeader, tail.marker);
        let count = self.block_count as i32;
        let chunk = ChunkHeader {
            tail: Tail {
                marker: Block {
                    next: AtomicUsize::new(0),
                },
                last: AtomicUsize::new(marker),
                um_refc: [AtomicUsize::new(0), AtomicUsize::new(0)],
                um_refc_ix: AtomicU32::new(0),
            },
            head: std::cell::UnsafeCell::new(Head {
                no_progress_check: 0,
                used_marker: 1,
                first: marker,
                unref_end: marker,
                next_progress: current_value(),
                next_progress_reached: 1,
                next_um_refc_ix: 1,
                next_unref_end: marker,
            }),
            local: std::cell::UnsafeCell::new(LocalFreeList {
                first,
                last,
                count,
                limit: count / 3,
            }),
        };
        // SAFETY: the chunk header is cache-line aligned in the arena, which `new` owns alone.
        unsafe { (header as *mut ChunkHeader).write(chunk) };
    }

    // Port of `erts_sspa_remote_free`, erl_sched_spec_pre_alloc.c, OTP-29.1.1.
    #[inline(never)]
    fn remote_free(&self, tail: &Tail, block: usize, cinit: isize) {
        if is_managed_thread() {
            self.enqueue(tail, block, cinit);
            return;
        }
        // Thread progress does not wait for this thread: a count keeps the end of the list.
        let mut ix = tail.um_refc_ix.load(Ordering::Acquire) as usize;
        loop {
            tail.um_refc[ix].fetch_add(1, Ordering::Acquire);
            // The owner sees this count, or the walk below starts behind its `unref_end`.
            mb_after_write();
            let current = tail.um_refc_ix.load(Ordering::Acquire) as usize;
            if current == ix {
                break;
            }
            tail.um_refc[ix].fetch_sub(1, Ordering::Release);
            ix = current;
        }
        self.enqueue(tail, block, cinit);
        tail.um_refc[ix].fetch_sub(1, Ordering::Release);
    }

    // Port of `enqueue_remote_managed_thread`, erl_sched_spec_pre_alloc.c, OTP-29.1.1.
    #[inline(always)]
    fn enqueue(&self, tail: &Tail, address: usize, cinit: isize) {
        let block = self.block(address);
        block.next.store(0, Ordering::Relaxed);
        let mut enq = self.block(tail.last.load(Ordering::Relaxed));
        let link = |enq: &Block, next| {
            enq.next
                .compare_exchange(next, address, Ordering::Release, Ordering::Relaxed)
        };
        let Err(mut next) = link(enq, 0) else {
            // The thread that linked the last block moves the pointer to it.
            tail.last.store(address, Ordering::Release);
            return;
        };
        // Insert somewhere between the last block read above and the actual last one.
        let mut i = cinit;
        loop {
            block.next.store(next, Ordering::Relaxed);
            let Err(observed) = link(enq, next) else {
                return;
            };
            if i & 1 == 0 {
                next = observed;
            } else {
                enq = self.block(observed);
                next = enq.next.load(Ordering::Acquire);
            }
            i += 1;
        }
    }

    /// Take remotely freed blocks back, and one of them when the caller has no `block` yet.
    // Port of `erts_sspa_process_remote_frees`, erl_sched_spec_pre_alloc.c, OTP-29.1.1.
    #[inline(never)]
    fn process_remote_frees(
        &self,
        tail: &Tail,
        head: &mut Head,
        local: &mut LocalFreeList,
        block: usize,
    ) -> usize {
        self.fetch_remote(tail, head, local);
        if block != 0 { block } else { self.pop(local) }
    }

    /// Put the marker behind the last block when no thread can still insert before it, so that
    /// the owner can take that block. Returns the last node.
    // Port of `check_insert_marker`, erl_sched_spec_pre_alloc.c, OTP-29.1.1.
    fn check_insert_marker(&self, tail: &Tail, head: &mut Head, last: usize) -> usize {
        if head.used_marker != 0 || head.unref_end != last {
            return last;
        }
        let marker = std::ptr::from_ref(&tail.marker) as usize;
        tail.marker.next.store(0, Ordering::Relaxed);
        let linked =
            self.block(last)
                .next
                .compare_exchange(0, marker, Ordering::Release, Ordering::Relaxed);
        if linked.is_err() {
            return last;
        }
        head.used_marker = 1;
        tail.last.store(marker, Ordering::Release);
        marker
    }

    // Port of `fetch_remote`, erl_sched_spec_pre_alloc.c, OTP-29.1.1.
    fn fetch_remote(&self, tail: &Tail, head: &mut Head, local: &mut LocalFreeList) {
        let marker = std::ptr::from_ref(&tail.marker) as usize;
        if head.no_progress_check < FORCE_PROGRESS {
            head.no_progress_check += 1;
        } else {
            head.no_progress_check = 0;
            let last = tail.last.load(Ordering::Relaxed);
            if last == marker && head.first == marker {
                return;
            }
            if head.next_progress_reached != 0 || has_reached_value(head.next_progress) {
                head.next_progress_reached = 1;
                let refc_ix = head.next_um_refc_ix;
                if tail.um_refc[refc_ix as usize].load(Ordering::Relaxed) == 0 {
                    std::sync::atomic::fence(Ordering::Acquire);
                    // Nobody inserts before the end noted last time any more.
                    head.unref_end = head.next_unref_end;
                    let last = self.check_insert_marker(tail, head, last);
                    if head.unref_end != last {
                        head.next_unref_end = last;
                        head.next_progress = later_value();
                        tail.um_refc_ix.store(refc_ix as u32, Ordering::Release);
                        head.next_um_refc_ix = refc_ix ^ 1;
                        head.next_progress_reached = 0;
                    }
                }
            }
        }

        let mut taken = 0;
        while taken < MAX_REMOTE && head.first != head.unref_end {
            let address = head.first;
            let block = self.block(address);
            head.first = block.next.load(Ordering::Relaxed);
            if address == marker {
                head.used_marker = 0;
                continue;
            }
            block.next.store(0, Ordering::Relaxed);
            if local.last == 0 {
                local.first = address;
            } else {
                self.block(local.last)
                    .next
                    .store(address, Ordering::Relaxed);
            }
            local.last = address;
            local.count += 1;
            taken += 1;
        }
    }

    // Port of `erts_sspa_ptr2cix`, erl_sched_spec_pre_alloc.h, OTP-29.1.1.
    #[inline]
    fn ptr_to_index(&self, pointer: *mut u8) -> Option<usize> {
        let address = pointer as usize;
        if address < self.start || address >= self.end {
            return None;
        }
        Some((address - self.start) / self.chunk_size)
    }

    /// Hand out the next thread id (1..=threads) of a thread-preferred pool, `None` when more
    /// threads registered than the pool was created for.
    // Port of erts/emulator/beam/erl_alloc.h (ERTS_THR_PREF_PRE_ALLOC_IMPL:
    // erts_##NAME##_alloc_init_thread, the id_generator increment and bound check), OTP-29.1.1.
    pub fn init_thread_id(&self) -> Option<usize> {
        let id = self.id_generator.fetch_add(1, Ordering::Relaxed) + 1;
        (id <= self.threads).then_some(id)
    }

    /// Size of each preallocated block.
    pub fn block_size(&self) -> usize {
        self.block_size
    }

    fn chunk_start(&self, ix: usize) -> usize {
        self.chunk_header_start(ix)
            + align_up(std::mem::size_of::<ChunkHeader>(), CACHE_LINE).unwrap()
    }

    // Port of `erts_sspa_cix2chunk`, erl_sched_spec_pre_alloc.h, OTP-29.1.1.
    #[inline]
    fn chunk_header_start(&self, ix: usize) -> usize {
        self.start + ix * self.chunk_size
    }

    /// The header of the chunk `ix`.
    #[inline]
    fn header(&self, ix: usize) -> &ChunkHeader {
        debug_assert!(ix < self.threads);
        // SAFETY: `init_chunk` wrote the header of every chunk of the arena, which is never
        // freed; its fields shared between threads are atomic, the others in cells.
        unsafe { &*(self.chunk_header_start(ix) as *const ChunkHeader) }
    }

    /// The node at `address` of a list: a free block of the arena or the marker of a chunk.
    #[inline(always)]
    fn block(&self, address: usize) -> &Block {
        debug_assert!((self.start..self.end).contains(&address));
        // SAFETY: the arena is never freed, and a node of a list is initialized and only
        // accessed as its atomic link.
        unsafe { &*(address as *const Block) }
    }
}

fn align_up(value: usize, alignment: usize) -> Option<usize> {
    value
        .checked_add(alignment - 1)
        .map(|v| v & !(alignment - 1))
}
