//! Port of erts/emulator/asmjit/core/jitallocator.cpp, OTP-29.1.1.

use super::{
    BLOCK_SIZE, BitVectorRangeIterator, ExecError, GRANULARITY, GRANULARITY_LOG2,
    INITIAL_AREA_START, MAX_BLOCK_SIZE, MAX_REQUEST_SIZE, WORD_BITS, set_range, stop_area,
};
use crate::virtmem::{self, DualMapping};
use arinsal_thr_progress::ethread::EthrMutex;
use core::cell::UnsafeCell;
use core::mem::{ManuallyDrop, size_of};
use core::ops::Range;
use core::pin::Pin;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicPtr, Ordering};

mod tree;
use tree::{ArenaTree, TreeNode};

const INITIAL_PADDING: u32 = 1;
const EMPTY: u32 = 2;
const DIRTY: u32 = 4;
const INCREMENTAL: u32 = 8;
const DUAL_MAPPED: u32 = 32;

// Port of erts/emulator/beam/jit/beam_jit_main.cpp (jit_allocator), OTP-29.1.1.
static JIT_ALLOCATOR: JitAllocator = JitAllocator(AtomicPtr::new(ptr::null_mut()));

/// Publishes the allocator chosen by BeamAsm startup, before any code is allocated.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp (beamasm_init), OTP-29.1.1.
pub fn init_allocator(mut allocator: JitAllocator) {
    let imp = *allocator.0.get_mut();
    assert!(
        JIT_ALLOCATOR
            .0
            .compare_exchange(ptr::null_mut(), imp, Ordering::Release, Ordering::Relaxed)
            .is_ok(),
        "beamasm_init initializes jit_allocator once"
    );
    *allocator.0.get_mut() = ptr::null_mut();
}

/// Returns the allocator published by BeamAsm startup.
pub fn allocator() -> &'static JitAllocator {
    &JIT_ALLOCATOR
}

/// The executable-memory allocator, owning its stable AsmJit implementation.
pub struct JitAllocator(AtomicPtr<AllocatorImpl>);

struct AllocatorImpl {
    lock: EthrMutex,
    state: UnsafeCell<AllocatorState>,
    pool: UnsafeCell<Pool>,
}

struct AllocatorState {
    dual_mapping: bool,
    allocation_count: usize,
    tree: ArenaTree,
}

// Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocatorPool), OTP-29.1.1.
struct Pool {
    first: *mut Block,
    last: *mut Block,
    cursor: *mut Block,
    block_count: u32,
    empty_block_count: u8,
    total_area_size: usize,
    total_area_used: usize,
    total_overhead_bytes: usize,
}

// Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocatorBlock), OTP-29.1.1.
#[repr(C)]
struct Block {
    tree: TreeNode,
    prev: *mut Self,
    next: *mut Self,
    pool: *mut Pool,
    mapping: DualMapping,
    block_size: usize,
    flags: u32,
    area_size: u32,
    area_used: u32,
    largest_unused_area: u32,
    search_start: u32,
    search_end: u32,
    used_bit_vector: *mut u64,
    stop_bit_vector: *mut u64,
}

impl JitAllocator {
    /// Creates an empty allocator with the options used by BeamAsm.
    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator_new_impl), OTP-29.1.1.
    pub fn new(dual_mapping: bool) -> Result<Self, ExecError> {
        // SAFETY: malloc returns storage aligned for AllocatorImpl or null.
        let ptr = NonNull::new(unsafe {
            libc::malloc(size_of::<AllocatorImpl>()).cast::<AllocatorImpl>()
        })
        .ok_or(ExecError::OutOfMemory)?;
        // SAFETY: ptr is exclusively owned, contains space for AllocatorImpl, and is uninitialized.
        unsafe {
            ptr.write(AllocatorImpl {
                lock: EthrMutex::new(),
                state: UnsafeCell::new(AllocatorState {
                    dual_mapping,
                    allocation_count: 0,
                    tree: ArenaTree::new(),
                }),
                pool: UnsafeCell::new(Pool {
                    first: ptr::null_mut(),
                    last: ptr::null_mut(),
                    cursor: ptr::null_mut(),
                    block_count: 0,
                    empty_block_count: 0,
                    total_area_size: 0,
                    total_area_used: 0,
                    total_overhead_bytes: 0,
                }),
            });
        }
        Ok(Self(AtomicPtr::new(ptr.as_ptr())))
    }

    fn implementation(&self) -> Result<&AllocatorImpl, ExecError> {
        let imp = self.0.load(Ordering::Acquire);
        // SAFETY: a published implementation stays at this address until its owner is dropped.
        unsafe { imp.as_ref() }.ok_or(ExecError::NotInitialized)
    }

    /// Allocates a span of at least `size` bytes.
    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator::alloc), OTP-29.1.1.
    pub fn alloc(&self, size: usize) -> Result<Span<'_>, ExecError> {
        self.alloc_in(size, None)
    }

    /// Beyond erts: allocates a span of at least `size` bytes whose executable alias lies in
    /// `window`. A tier-2 region is entered from its function's prologue and left through its
    /// resume points by direct branches (`jmp rel32`, `b`), so it must lie within branch reach
    /// of its module. Module code is mapped anywhere, as erts maps it ([`Self::alloc`]); only
    /// the blocks wholly inside `window` serve this request, and a new block is mapped with an
    /// address hint next to one of them. `OutOfReach` when no block lands inside.
    pub fn alloc_within(&self, size: usize, window: Range<usize>) -> Result<Span<'_>, ExecError> {
        self.alloc_in(size, Some(&window))
    }

    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator::alloc), OTP-29.1.1.
    #[inline]
    fn alloc_in(&self, size: usize, window: Option<&Range<usize>>) -> Result<Span<'_>, ExecError> {
        let size = size.wrapping_add(GRANULARITY - 1) & !(GRANULARITY - 1);
        if size.wrapping_sub(1) >= MAX_REQUEST_SIZE {
            return Err(if size == 0 {
                ExecError::InvalidSize
            } else {
                ExecError::RequestTooLarge
            });
        }
        let imp = self.implementation()?;
        // SAFETY: the mutex stays pinned inside the implementation until its destruction.
        let _lock = unsafe { Pin::new_unchecked(&imp.lock) }.lock();
        // SAFETY: the lock grants exclusive access to both disjoint fields.
        let (state, pool) = unsafe { (&mut *imp.state.get(), &mut *imp.pool.get()) };
        let (block, start) = state.alloc(pool, (size >> GRANULARITY_LOG2) as u32, size, window)?;
        // SAFETY: alloc returned a live block with a span beginning at start.
        Ok(unsafe { self.span(block, start, size) })
    }

    /// Looks up the RX and RW addresses and size of an allocation. The caller must keep
    /// the allocation live while using the returned addresses.
    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator::query), OTP-29.1.1.
    pub fn query(&self, rx: *const u8) -> Result<(*const u8, *mut u8, usize), ExecError> {
        let imp = self.implementation()?;
        // SAFETY: the mutex stays pinned inside the implementation until its destruction.
        let _lock = unsafe { Pin::new_unchecked(&imp.lock) }.lock();
        // SAFETY: the lock serializes all access to the state and its list/tree.
        let state = unsafe { &*imp.state.get() };
        let block = state.tree.get(rx);
        // SAFETY: a non-null tree result points to a block linked under the lock.
        let block_ref = unsafe { block.as_ref() }.ok_or(ExecError::InvalidSpan)?;
        let start = ((rx.addr() - block_ref.mapping.rx.addr()) >> GRANULARITY_LOG2) as u32;
        if block_ref.used()[start as usize / WORD_BITS as usize] & (1 << (start % WORD_BITS)) == 0 {
            return Err(ExecError::InvalidSpan);
        }
        let end = stop_area(block_ref.stop(), start).ok_or(ExecError::InvalidSpan)?;
        let offset = start as usize * GRANULARITY;
        Ok((
            block_ref.mapping.rx.wrapping_add(offset),
            block_ref.mapping.rw.wrapping_add(offset),
            (end - start) as usize * GRANULARITY,
        ))
    }

    /// Releases an allocation by its RX address.
    ///
    /// # Safety
    /// The address must be the start of an owned, detached span on this allocator, and
    /// all readers and writers must have stopped using it.
    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator::release), OTP-29.1.1.
    pub unsafe fn release(&self, rx: *const u8) -> Result<(), ExecError> {
        let imp = self.implementation()?;
        // SAFETY: the mutex stays pinned inside the implementation until its destruction.
        let _lock = unsafe { Pin::new_unchecked(&imp.lock) }.lock();
        // SAFETY: the lock grants exclusive access to both disjoint fields.
        let (state, pool) = unsafe { (&mut *imp.state.get(), &mut *imp.pool.get()) };
        let block = state.tree.get(rx);
        // SAFETY: a non-null tree result points to a block linked under the lock.
        let block_ref = unsafe { block.as_mut() }.ok_or(ExecError::InvalidSpan)?;
        let start = ((rx.addr() - block_ref.mapping.rx.addr()) >> GRANULARITY_LOG2) as u32;
        let end = stop_area(block_ref.stop(), start).ok_or(ExecError::InvalidSpan)?;
        state.allocation_count -= 1;
        block_ref.mark_released_area(pool, start, end);

        if block_ref.flags & EMPTY != 0 {
            if pool.empty_block_count != 0 {
                state.remove_block(pool, block);
            } else {
                pool.empty_block_count += 1;
            }
        }
        Ok(())
    }

    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator::alloc span output).
    unsafe fn span(&self, block: *mut Block, start: u32, size: usize) -> Span<'_> {
        // SAFETY: the caller holds the lock and block owns the allocation at start.
        let mapping = unsafe { &(*block).mapping };
        let offset = start as usize * GRANULARITY;
        Span {
            rx: mapping.rx.wrapping_add(offset),
            rw: mapping.rw.wrapping_add(offset),
            size,
            block,
            allocator: self,
        }
    }
}

impl Drop for JitAllocator {
    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator::~JitAllocator, reset).
    fn drop(&mut self) {
        let Some(mut ptr) = NonNull::new(*self.0.get_mut()) else {
            return;
        };
        // SAFETY: &mut self excludes other allocator operations and borrowed spans.
        unsafe {
            let imp = ptr.as_mut();
            let mut block = imp.pool.get_mut().first;
            while !block.is_null() {
                let next = (*block).next;
                Block::delete(block);
                block = next;
            }
            ptr.as_ptr().drop_in_place();
            libc::free(ptr.as_ptr().cast());
        }
    }
}

/// An owned executable allocation, with its RX and RW aliases.
pub struct Span<'a> {
    rx: *mut u8,
    rw: *mut u8,
    size: usize,
    block: *mut Block,
    allocator: &'a JitAllocator,
}

// SAFETY: the span owns this portion of the mapping and the allocator serializes its release.
unsafe impl Send for Span<'_> {}
// SAFETY: access to the writable bytes requires an exclusive borrow of the span.
unsafe impl Sync for Span<'_> {}

impl Span<'_> {
    /// Start of the executable alias.
    pub fn rx(&self) -> *const u8 {
        self.rx
    }

    /// Start of the writable alias.
    pub fn rw(&self) -> *mut u8 {
        self.rw
    }

    /// Size after rounding to the allocation granularity.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Transfers ownership to the executable address for later query or release.
    pub fn into_raw(self) -> (*const u8, *mut u8) {
        let span = ManuallyDrop::new(self);
        (span.rx, span.rw)
    }
}

impl Drop for Span<'_> {
    fn drop(&mut self) {
        debug_assert!(!self.block.is_null());
        // SAFETY: this handle owns the live span and its allocator outlives it.
        drop(unsafe { self.allocator.release(self.rx) });
    }
}

impl AllocatorState {
    /// Beyond erts: with a `window` ([`JitAllocator::alloc_within`]) only blocks wholly inside
    /// it serve the request, and a new block is mapped with a hint right after or right before
    /// each of them, then anywhere, and kept only when it lands inside.
    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator::alloc), OTP-29.1.1.
    fn alloc(
        &mut self,
        pool: &mut Pool,
        area_size: u32,
        size: usize,
        window: Option<&Range<usize>>,
    ) -> Result<(*mut Block, u32), ExecError> {
        let initial = pool.cursor;
        let mut block = initial;
        let mut neighbours = Vec::new();
        while !block.is_null() {
            // SAFETY: block is reached from this pool's list and the allocator is locked.
            let current = unsafe { &mut *block };
            if window.is_none_or(|window| current.inside(window)) {
                if let Some(start) = current.find_area(area_size) {
                    if current.flags & EMPTY != 0 {
                        pool.empty_block_count -= 1;
                        current.flags &= !EMPTY;
                    }
                    self.allocation_count += 1;
                    current.mark_allocated_area(pool, start, start + area_size);
                    return Ok((block, start));
                }
                if window.is_some() {
                    neighbours.push(
                        current.mapping.rx.addr()..current.mapping.rx.addr() + current.block_size,
                    );
                }
            }
            block = if current.next.is_null() {
                pool.first
            } else {
                current.next
            };
            if block == initial {
                break;
            }
        }

        let block_size = Self::ideal_block_size(pool, size);
        let mapping = match window {
            None => Block::map(block_size, self.dual_mapping, ptr::null_mut())?,
            Some(window) => Block::map_within(block_size, self.dual_mapping, window, &neighbours)?,
        };
        block = Block::new(ptr::from_mut(pool), block_size, self.dual_mapping, mapping)?;
        self.insert_block(pool, block);
        // SAFETY: the newly linked block is live and accessible under the allocator lock.
        let current = unsafe { &mut *block };
        current.search_start += area_size;
        current.largest_unused_area -= area_size;
        self.allocation_count += 1;
        current.mark_allocated_area(pool, INITIAL_AREA_START, INITIAL_AREA_START + area_size);
        Ok((block, INITIAL_AREA_START))
    }

    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator_calculate_ideal_block_size).
    fn ideal_block_size(pool: &Pool, size: usize) -> usize {
        // SAFETY: the lock protects the pool tail, if there is one.
        let last = unsafe { pool.last.as_ref() };
        let mut block_size = last.map_or(BLOCK_SIZE, |block| block.block_size);
        let size = size + GRANULARITY;
        if block_size < MAX_BLOCK_SIZE {
            block_size *= 2;
        }
        if size > block_size {
            block_size = size.next_multiple_of(BLOCK_SIZE);
        }
        block_size
    }

    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocatorImpl_insertBlock).
    fn insert_block(&mut self, pool: &mut Pool, block: *mut Block) {
        if pool.cursor.is_null() {
            pool.cursor = block;
        }
        self.tree.insert(block);
        // SAFETY: block is new and the existing tail, if any, belongs to the locked pool.
        let current = unsafe {
            (*block).prev = pool.last;
            if pool.last.is_null() {
                pool.first = block;
            } else {
                (*pool.last).next = block;
            }
            pool.last = block;
            &*block
        };
        pool.block_count += 1;
        pool.total_area_size += current.area_size as usize;
        pool.total_area_used += current.area_used as usize;
        pool.total_overhead_bytes += Block::allocation_size(current.area_size);
    }

    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocatorImpl_removeBlock/deleteBlock).
    fn remove_block(&mut self, pool: &mut Pool, block: *mut Block) {
        // SAFETY: block is linked in the locked pool.
        let (prev, next) = unsafe { ((*block).prev, (*block).next) };
        if pool.cursor == block {
            pool.cursor = if prev.is_null() { next } else { prev };
        }
        self.tree.remove(block);
        // SAFETY: the linked neighbors, when present, belong to the same locked pool.
        unsafe {
            if prev.is_null() {
                pool.first = next;
            } else {
                (*prev).next = next;
            }
            if next.is_null() {
                pool.last = prev;
            } else {
                (*next).prev = prev;
            }
            pool.block_count -= 1;
            pool.total_area_size -= (*block).area_size as usize;
            pool.total_area_used -= (*block).area_used as usize;
            pool.total_overhead_bytes -= Block::allocation_size((*block).area_size);
            Block::delete(block);
        }
    }
}

impl Block {
    /// The mapping of a new block: `rx_hint` is null as in erts, or where
    /// [`Self::map_within`] would like the executable alias.
    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator_new_block), OTP-29.1.1.
    fn map(size: usize, dual_mapping: bool, rx_hint: *mut u8) -> Result<DualMapping, ExecError> {
        if dual_mapping {
            virtmem::alloc_dual_mapping(size, rx_hint)
        } else {
            virtmem::alloc(size, rx_hint)
        }
    }

    /// Beyond erts: the mapping of a new block whose executable alias lies wholly in `window`,
    /// tried right after and right before each of the `neighbours` (blocks inside it), then
    /// anywhere. `OutOfReach` when none lands inside.
    fn map_within(
        size: usize,
        dual_mapping: bool,
        window: &Range<usize>,
        neighbours: &[Range<usize>],
    ) -> Result<DualMapping, ExecError> {
        let hints = neighbours
            .iter()
            .flat_map(|block| [block.end, block.start.wrapping_sub(size)])
            .chain([0]);
        for hint in hints {
            let mapping = Self::map(size, dual_mapping, ptr::without_provenance_mut(hint))?;
            let rx = mapping.rx.addr();
            if window.start <= rx && rx + size <= window.end {
                return Ok(mapping);
            }
            virtmem::release(&mapping, size);
        }
        Err(ExecError::OutOfReach)
    }

    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator_new_block, clear_block).
    fn new(
        pool: *mut Pool,
        size: usize,
        dual_mapping: bool,
        mapping: DualMapping,
    ) -> Result<*mut Self, ExecError> {
        let area_size = (size >> GRANULARITY_LOG2) as u32;
        // SAFETY: malloc returns storage aligned for Block and its trailing u64 words.
        let block = unsafe { libc::malloc(Self::allocation_size(area_size)).cast::<Self>() };
        if block.is_null() {
            virtmem::release(&mapping, size);
            return Err(ExecError::OutOfMemory);
        }
        // SAFETY: the allocation holds the block followed by both bitmaps, all exclusively owned.
        unsafe {
            let used_bit_vector = block.add(1).cast::<u64>();
            let word_count = Self::word_count(area_size);
            let stop_bit_vector = used_bit_vector.add(word_count);
            used_bit_vector.write_bytes(0, word_count);
            stop_bit_vector.write_bytes(0, word_count);
            used_bit_vector.write(1);
            stop_bit_vector.write(1);
            block.write(Self {
                tree: TreeNode::new(),
                prev: ptr::null_mut(),
                next: ptr::null_mut(),
                pool,
                mapping,
                block_size: size,
                flags: INITIAL_PADDING
                    | EMPTY
                    | INCREMENTAL
                    | if dual_mapping { DUAL_MAPPED } else { 0 },
                area_size,
                area_used: INITIAL_AREA_START,
                largest_unused_area: area_size - INITIAL_AREA_START,
                search_start: INITIAL_AREA_START,
                search_end: area_size,
                used_bit_vector,
                stop_bit_vector,
            });
        }
        Ok(block)
    }

    unsafe fn delete(block: *mut Self) {
        // SAFETY: the caller unlinked the block or is destroying the allocator, which owns it.
        unsafe {
            virtmem::release(&(*block).mapping, (*block).block_size);
            libc::free(block.cast());
        }
    }

    /// Whether the whole executable alias lies in `window`.
    fn inside(&self, window: &Range<usize>) -> bool {
        let rx = self.mapping.rx.addr();
        window.start <= rx && rx + self.block_size <= window.end
    }

    fn word_count(area_size: u32) -> usize {
        area_size.div_ceil(WORD_BITS) as usize
    }

    fn allocation_size(area_size: u32) -> usize {
        size_of::<Self>() + 2 * Self::word_count(area_size) * size_of::<u64>()
    }

    fn used(&self) -> &[u64] {
        // SAFETY: Block::new allocated and initialized the trailing bitmap.
        unsafe {
            core::slice::from_raw_parts(self.used_bit_vector, Self::word_count(self.area_size))
        }
    }

    fn stop(&self) -> &[u64] {
        // SAFETY: Block::new allocated and initialized the trailing bitmap.
        unsafe {
            core::slice::from_raw_parts(self.stop_bit_vector, Self::word_count(self.area_size))
        }
    }

    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocator::alloc block search).
    fn find_area(&mut self, area_size: u32) -> Option<u32> {
        if self.flags & INCREMENTAL != 0 && self.largest_unused_area >= area_size {
            self.largest_unused_area -= area_size;
            return Some(self.search_start);
        }
        if self.area_size - self.area_used < area_size
            || (self.flags & DIRTY == 0 && self.largest_unused_area < area_size)
        {
            return None;
        }
        let mut ranges =
            BitVectorRangeIterator::new(self.used(), self.search_start, self.search_end);
        let mut search_start = u32::MAX;
        let mut search_end = self.area_size;
        let mut largest_area = 0;
        while let Some((start, end)) = ranges.next_range(area_size) {
            let size = end - start;
            if size >= area_size {
                return Some(start);
            }
            search_start = search_start.min(start);
            search_end = end;
            largest_area = largest_area.max(size);
        }
        if search_start != u32::MAX {
            self.search_start = search_start;
            self.search_end = search_end;
            self.largest_unused_area = largest_area;
            self.flags &= !DIRTY;
        }
        None
    }

    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocatorBlock::mark_allocated_area).
    fn mark_allocated_area(&mut self, pool: &mut Pool, start: u32, end: u32) {
        debug_assert_eq!(self.pool, ptr::from_mut(pool));
        let size = end - start;
        // SAFETY: this block owns both bitmaps and its pool is locked. The area is inside the block.
        unsafe {
            let used = core::slice::from_raw_parts_mut(
                self.used_bit_vector,
                Self::word_count(self.area_size),
            );
            set_range(used, start, end, true);
            *self.stop_bit_vector.add(((end - 1) / WORD_BITS) as usize) |=
                1 << ((end - 1) % WORD_BITS);
        }
        pool.total_area_used += size as usize;
        self.area_used += size;
        if self.area_used == self.area_size {
            self.search_start = self.area_size;
            self.search_end = 0;
            self.largest_unused_area = 0;
            self.flags &= !(DIRTY | EMPTY);
        } else {
            if self.search_start == start {
                self.search_start = end;
            }
            if self.search_end == end {
                self.search_end = start;
            }
            self.flags = (self.flags | DIRTY) & !EMPTY;
        }
    }

    // Port of erts/emulator/asmjit/core/jitallocator.cpp (JitAllocatorBlock::mark_released_area).
    fn mark_released_area(&mut self, pool: &mut Pool, start: u32, end: u32) {
        debug_assert_eq!(self.pool, ptr::from_mut(pool));
        let size = end - start;
        pool.total_area_used -= size as usize;
        self.area_used -= size;
        // SAFETY: this block owns both bitmaps and its pool is locked. The area is inside the block.
        unsafe {
            let used = core::slice::from_raw_parts_mut(
                self.used_bit_vector,
                Self::word_count(self.area_size),
            );
            set_range(used, start, end, false);
            *self.stop_bit_vector.add(((end - 1) / WORD_BITS) as usize) &=
                !(1 << ((end - 1) % WORD_BITS));
        }
        if self.flags & INCREMENTAL != 0 && self.search_start == end {
            self.search_start -= size;
            self.largest_unused_area += size;
        } else {
            self.search_start = self.search_start.min(start);
            self.search_end = self.search_end.max(end);
            self.flags &= !(DIRTY | INCREMENTAL);
            if self.area_used == INITIAL_AREA_START {
                self.search_start = INITIAL_AREA_START;
                self.search_end = self.area_size;
                self.largest_unused_area = self.area_size - INITIAL_AREA_START;
                self.flags |= EMPTY;
            } else {
                self.flags |= DIRTY;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spans_within_a_window_come_from_blocks_inside_it() {
        let allocator = JitAllocator::new(false).unwrap();
        let module = allocator.alloc(GRANULARITY).unwrap();
        let reach = 128 << 20;
        let window = module.rx().addr() - reach..module.rx().addr() + reach;
        let inside = |span: &Span<'_>| {
            window.start <= span.rx().addr() && span.rx().addr() + span.size() <= window.end
        };
        // An area of the module's block, then a new block mapped next to it.
        let small = allocator.alloc_within(GRANULARITY, window.clone()).unwrap();
        let large = allocator.alloc_within(BLOCK_SIZE, window.clone()).unwrap();
        assert!(inside(&small) && inside(&large));
        assert!(matches!(
            allocator.alloc_within(GRANULARITY, 0..GRANULARITY),
            Err(ExecError::OutOfReach)
        ));
    }

    /// A span with a second mapping keeps its bytes, and those of the spans on its pages, in the
    /// memory file; a span mapped once is left alone.
    #[test]
    fn discarding_the_writable_alias_keeps_the_code() {
        for dual_mapping in [true, false] {
            let Ok(allocator) = JitAllocator::new(dual_mapping) else {
                continue;
            };
            let spans: [_; 3] = core::array::from_fn(|_| allocator.alloc(20_000).unwrap());
            #[cfg(target_os = "linux")]
            assert_eq!(spans[0].rx() != spans[0].rw().cast_const(), dual_mapping);
            crate::protect_jit_memory(false);
            for (i, span) in spans.iter().enumerate() {
                // SAFETY: the span owns its writable alias.
                unsafe { span.rw().write_bytes(i as u8 + 1, span.size()) };
            }
            let check = |values: [u8; 3]| {
                for (span, value) in spans.iter().zip(values) {
                    for view in [span.rx(), span.rw().cast_const()] {
                        // SAFETY: both aliases stay mapped while the span lives.
                        let bytes = unsafe { core::slice::from_raw_parts(view, span.size()) };
                        assert!(bytes.iter().all(|&byte| byte == value));
                    }
                }
            };
            virtmem::discard_writable_alias(spans[1].rx(), spans[1].rw(), spans[1].size());
            check([1, 2, 3]);
            // The next write maps the pages again.
            // SAFETY: as above.
            unsafe { spans[1].rw().write_bytes(9, spans[1].size()) };
            check([1, 9, 3]);
        }
    }

    #[test]
    fn fragmented_span_reuses_a_run_crossing_bitmap_words() {
        let allocator = JitAllocator::new(false).unwrap();
        let first = allocator.alloc(GRANULARITY * 62).unwrap();
        let hole = allocator.alloc(GRANULARITY * 4).unwrap();
        let tail = allocator.alloc(GRANULARITY).unwrap();
        let address = hole.rx();
        drop(hole);

        let replacement = allocator.alloc(GRANULARITY * 3).unwrap();
        assert_eq!(replacement.rx(), address);
        assert_eq!(replacement.size(), GRANULARITY * 3);
        assert_ne!(replacement.rx(), first.rx());
        assert_ne!(replacement.rx(), tail.rx());
    }

    #[test]
    fn rx_queries_survive_block_removals_and_pool_cursor_movement() {
        let allocator = JitAllocator::new(false).unwrap();
        let block_size = MAX_BLOCK_SIZE - 2 * GRANULARITY;
        let mut blocks = core::array::from_fn::<_, 8, _>(|_| {
            let first = allocator.alloc(1).unwrap();
            let body = allocator.alloc(block_size).unwrap();
            assert_eq!(first.rx().wrapping_add(GRANULARITY), body.rx());
            Some((first, body))
        });
        for index in [4, 2, 0, 3, 5, 1, 7, 6] {
            let (first, body) = blocks[index].take().unwrap();
            assert_eq!(
                allocator.query(body.rx()).unwrap(),
                (body.rx(), body.rw(), block_size),
            );
            drop(first);
            drop(body);
        }
        let imp = allocator.implementation().unwrap();
        // SAFETY: this test is the only thread using its local allocator.
        let pool = unsafe { &*imp.pool.get() };
        assert_eq!(pool.block_count, 1);
        assert_eq!(pool.empty_block_count, 1);
        assert_eq!(allocator.alloc(block_size).unwrap().size(), block_size);
    }
}
