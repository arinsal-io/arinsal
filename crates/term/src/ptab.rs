//! Process and port table identifier layout.
//!
//! erts stores a local pid/port as `pixdata`: the 60-bit identifier data with
//! its low table-index bits permuted so consecutive identifiers land in
//! different cache lines. Printing, ordering, hashing and the external format
//! use the unpermuted `data`; the tagged word (seen by the internal hash) uses
//! `pixdata`. The permutation depends on the table size, so the layout of the
//! one process table and the one port table of this OS process is global, as
//! `erts_proc` and `erts_port` are in erts.

mod raw;

use arinsal_alloc::typed::ErtsAlcType;
use std::sync::atomic::{AtomicPtr, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// Bits of identifier data in a local pid or port word.
// Port of erts/emulator/beam/erl_ptab.h:171 (ERTS_PTAB_ID_DATA_SIZE), OTP-29.1.1.
pub const PTAB_ID_DATA_SIZE: u32 = 60;
/// Mask of identifier data.
pub const PTAB_ID_DATA_MASK: u64 = (1 << PTAB_ID_DATA_SIZE) - 1;
/// Data of the invalid element; never handed out.
pub const PTAB_INVALID_DATA: u64 = PTAB_ID_DATA_MASK;
/// Slot value for an invalid element or a slot reserved by legacy insertion.
pub const PTAB_INVALID_SLOT: *mut () = std::ptr::without_provenance_mut(usize::MAX);
/// The tagged invalid process identifier, used by a phony process.
// Port of erts/emulator/beam/erl_node_container_utils.h (ERTS_INVALID_PID), OTP-29.1.1.
pub const INVALID_PID: crate::Term = crate::Term::pid_from_pixdata(PTAB_INVALID_DATA);
/// Largest table size.
// Port of erts/emulator/beam/erl_ptab.h:174 (ERTS_PTAB_MAX_SIZE), OTP-29.1.1.
pub const PTAB_MAX_SIZE: u32 = 1 << 27;
/// Bits of a pid's number; the remaining 32 data bits are its serial.
// Port of erts/emulator/beam/erl_term.h:646 (_PID_NUM_SIZE), OTP-29.1.1.
pub const PID_NUM_SIZE: u32 = 28;
/// Largest local pid number.
pub const MAX_INTERNAL_PID_NUMBER: u32 = (1 << PID_NUM_SIZE) - 1;

/// Table entries per 64-byte cache line (`ERTS_CACHE_LINE_SIZE / sizeof(erts_atomic_t)`).
const IX_PER_CACHE_LINE: u32 = 8;
/// Smallest table whose erts index permutation is a bijection.
const MIN_BITS: u32 = 4;

/// Eight table words share each 64-byte allocation cache line, as in `erts_alloc_permanent_cache_aligned`.
#[repr(align(64))]
struct PtabCacheLine([AtomicPtr<()>; IX_PER_CACHE_LINE as usize]);

/// Geometry of a process or port table (`ErtsPTab.r.o` index masks).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PtabLayout {
    bits: u32,
}

/// `erts_fit_in_bits_int32`: bits needed for `value`, at least 1.
fn fit_in_bits(value: u32) -> u32 {
    (32 - value.leading_zeros()).max(1)
}

impl PtabLayout {
    /// Layout of a table asked to hold `size` elements: rounded up to a power of
    /// two and capped at [`PTAB_MAX_SIZE`].
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:383 (erts_ptab_init_table), OTP-29.1.1.
    /// erts never builds tables below `ERTS_MIN_PROCESSES` (1024); smaller requests
    /// are raised to 16 entries, the least size whose index permutation is a bijection.
    pub fn new(size: u32) -> Self {
        let mut bits = fit_in_bits(size.max(1) - 1);
        if (1_u64 << bits) > u64::from(PTAB_MAX_SIZE) {
            bits = fit_in_bits(PTAB_MAX_SIZE - 1);
        }
        Self {
            bits: bits.max(MIN_BITS),
        }
    }

    const fn from_bits(bits: u32) -> Self {
        Self { bits }
    }

    /// Number of index bits.
    pub const fn bits(self) -> u32 {
        self.bits
    }

    /// Table size (`r.o.max`).
    pub const fn max(self) -> u32 {
        1 << self.bits
    }

    const fn pix_mask(self) -> u64 {
        (1 << self.bits) - 1
    }

    /// `pix_cl_mask`: cache lines in the table minus one.
    const fn cl_mask(self) -> u64 {
        (1 << (self.bits - 3)) - 1
    }

    /// `pix_cli_shift`.
    const fn cli_shift(self) -> u32 {
        self.bits - 3
    }

    /// Table index of identifier data.
    ///
    /// Port of erts/emulator/beam/erl_ptab.h:301 (erts_ptab_data2pix), OTP-29.1.1.
    #[inline]
    pub const fn data2pix(self, data: u64) -> u32 {
        (((data & self.cl_mask()) << 3) + ((data >> self.cli_shift()) & 7)) as u32
    }

    /// Permuted data stored in the tagged word.
    ///
    /// Port of erts/emulator/beam/erl_ptab.h:311 (erts_ptab_data2pixdata), OTP-29.1.1.
    #[inline]
    pub const fn data2pixdata(self, data: u64) -> u64 {
        (data & !self.pix_mask()) | self.data2pix(data) as u64
    }

    /// Identifier data of a tagged word's payload.
    ///
    /// Port of erts/emulator/beam/erl_ptab.h:288 (erts_ptab_pixdata2data), OTP-29.1.1.
    #[inline]
    pub const fn pixdata2data(self, pixdata: u64) -> u64 {
        (pixdata & !self.pix_mask())
            | ((pixdata >> 3) & self.cl_mask())
            | ((pixdata & 7) << self.cli_shift())
    }

    /// Table index of a tagged word's payload.
    #[inline]
    pub const fn pixdata2pix(self, pixdata: u64) -> u32 {
        (pixdata & self.pix_mask()) as u32
    }

    /// Index into the free identifier ring for a ring position.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:338 (ix_to_free_id_data_ix), OTP-29.1.1.
    #[inline]
    pub const fn ix_to_free_id_data_ix(self, ix: u32) -> u32 {
        // The free-id ring has the same size and cache-line geometry as the table.
        self.data2pix(ix as u64)
    }

    /// Initial content of free identifier ring slot `dix`.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:446 (erts_ptab_init_table free_id_data), OTP-29.1.1.
    #[inline]
    pub const fn initial_free_id_data(self, dix: u32) -> u64 {
        let cl = dix / IX_PER_CACHE_LINE;
        let cli = dix % IX_PER_CACHE_LINE;
        cli as u64 * (self.cl_mask() + 1) + cl as u64
    }
}

impl Default for PtabLayout {
    /// Layout for `ERTS_DEFAULT_MAX_PROCESSES` (2^20).
    fn default() -> Self {
        Self::from_bits(20)
    }
}

static PROCESS_TABLE_BITS: AtomicU8 = AtomicU8::new(20);
// `erts_init_io` sets the node's geometry after resolving its size and descriptor limit.
static PORT_TABLE_BITS: AtomicU8 = AtomicU8::new(16);

/// Layout of this OS process's Erlang process table (`erts_proc`).
#[inline]
pub fn process_table_layout() -> PtabLayout {
    PtabLayout::from_bits(u32::from(PROCESS_TABLE_BITS.load(Ordering::Relaxed)))
}

/// Install the process table layout; done once when the emulator sizes its table.
pub fn set_process_table_layout(layout: PtabLayout) {
    PROCESS_TABLE_BITS.store(layout.bits as u8, Ordering::Relaxed);
}

/// Layout of this OS process's port table (`erts_port`).
#[inline]
pub fn port_table_layout() -> PtabLayout {
    PtabLayout::from_bits(u32::from(PORT_TABLE_BITS.load(Ordering::Relaxed)))
}

/// Install the port table layout; done once when the emulator sizes its table.
pub fn set_port_table_layout(layout: PtabLayout) {
    PORT_TABLE_BITS.store(layout.bits as u8, Ordering::Relaxed);
}

/// Identifier allocator of a process or port table: the element count and the
/// free identifier ring (`free_id_data`, `aid_ix`, `fid_ix`) of erts' non-legacy
/// `ErtsPTab`. Slot storage stays with the owner, which serializes
/// [`PtabIdRing::test_next_id`] against reservations and releases as erts' table
/// rwlock does. The whole ring is allocated and initialized when the table is created, as
/// erts_ptab_init_table does: a reservation is one exchange and never stalls on a first touch,
/// so a release that runs right behind it finds the slot it emptied.
pub struct PtabIdRing {
    layout: PtabLayout,
    limit: u32,
    count: AtomicU32,
    aid_ix: AtomicU32,
    fid_ix: AtomicU32,
    last_data: AtomicU64,
    words: &'static [PtabCacheLine],
    slot_count: u32,
    legacy: bool,
    invalid_pix: Option<u32>,
}

// Port of erts/emulator/beam/erl_ptab.c (last_data_cmp), OTP-29.1.1.
fn last_data_before(left: u64, right: u64) -> bool {
    let midpoint = left.wrapping_add(1 << 63);
    if left < midpoint {
        left < right && right < midpoint
    } else {
        left != right && !(midpoint <= right && right < left)
    }
}

impl PtabIdRing {
    /// Bytes `erts_ptab_mem_size` reports: the slot array (`max * sizeof(erts_atomic_t)`) plus,
    /// when non-legacy, one `erts_atomic32_t` per table index (although erts stores the ring in
    /// word-sized `erts_atomic_t` entries).
    // Port of erts/emulator/beam/erl_ptab.c:349 (erts_ptab_mem_size), OTP-29.1.1.
    pub fn mem_size(&self) -> usize {
        self.slot_count as usize * std::mem::size_of::<AtomicPtr<()>>() + self.free_id_bytes()
    }

    /// Bytes `erts_ptab_mem_size` counts for the free identifier ring: one `erts_atomic32_t` per
    /// table index, although erts stores the ring in word sized `erts_atomic_t` entries.
    // Port of erts/emulator/beam/erl_ptab.c:349 (erts_ptab_mem_size), OTP-29.1.1.
    pub fn free_id_bytes(&self) -> usize {
        if self.legacy {
            0
        } else {
            self.layout.max() as usize * std::mem::size_of::<u32>()
        }
    }

    /// Allocator for a table asked to hold `capacity` elements. At most
    /// `capacity` elements are live at once even when the table rounds up.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:359 (erts_ptab_init_table), OTP-29.1.1.
    pub fn new(allocation_type: ErtsAlcType, capacity: u32) -> Self {
        Self::init_table(allocation_type, capacity, false, false)
    }

    /// Allocate the `tab` and `free_id_data` arrays in a single aligned block.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:359 (erts_ptab_init_table), OTP-29.1.1.
    pub fn new_table(allocation_type: ErtsAlcType, capacity: u32) -> Self {
        Self::init_table(allocation_type, capacity, true, false)
    }

    /// Allocate the legacy `tab` array, with `free_id_data` unset.
    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_init_table), OTP-29.1.1.
    pub fn new_legacy_table(allocation_type: ErtsAlcType, capacity: u32) -> Self {
        Self::init_table(allocation_type, capacity, true, true)
    }

    fn init_table(
        allocation_type: ErtsAlcType,
        capacity: u32,
        has_slots: bool,
        legacy: bool,
    ) -> Self {
        let layout = PtabLayout::new(capacity);
        let slot_count = if has_slots { layout.max() } else { 0 };
        let word_count = (slot_count + u32::from(!legacy) * layout.max()) as usize;
        // A full-size table parks the invalid element in its slot so only
        // ERTS_PTAB_MAX_SIZE-1 identifiers are ever handed out (erl_ptab.c:470).
        let invalid_pix =
            (layout.max() == PTAB_MAX_SIZE).then(|| layout.data2pix(PTAB_INVALID_DATA));
        let total_lines = word_count / IX_PER_CACHE_LINE as usize;
        let slot_lines = (slot_count / IX_PER_CACHE_LINE) as usize;
        let tab_cache_lines = (layout.max() / IX_PER_CACHE_LINE) as usize;
        let words = raw::alloc_table_words(
            allocation_type,
            total_lines,
            slot_lines,
            tab_cache_lines,
            legacy,
        );
        Self {
            layout,
            limit: capacity.clamp(1, layout.max()),
            count: AtomicU32::new(u32::from(invalid_pix.is_some())),
            aid_ix: AtomicU32::new(u32::MAX),
            fid_ix: AtomicU32::new(u32::MAX),
            last_data: AtomicU64::new(u64::MAX),
            words,
            slot_count,
            legacy,
            invalid_pix,
        }
    }

    /// Number of live elements.
    ///
    /// Port of erts/emulator/beam/erl_ptab.h:273 (erts_ptab_count), OTP-29.1.1.
    pub fn count(&self) -> usize {
        let mut max = self.layout.max();
        let mut res = self.count.load(Ordering::Relaxed);
        if max == PTAB_MAX_SIZE {
            max -= 1;
            res = res.saturating_sub(1);
        }
        res.min(max) as usize
    }

    /// Table geometry.
    pub fn layout(&self) -> PtabLayout {
        self.layout
    }

    /// Slot permanently taken by the invalid element, if any.
    pub fn invalid_pix(&self) -> Option<u32> {
        self.invalid_pix
    }

    fn word(&self, index: u32) -> &AtomicPtr<()> {
        let index = index as usize;
        &self.words[index / IX_PER_CACHE_LINE as usize].0[index % IX_PER_CACHE_LINE as usize]
    }

    fn slot(&self, dix: u32) -> &AtomicPtr<()> {
        self.word(self.slot_count + dix)
    }

    fn store_ring_word(&self, dix: u32, value: u64, ordering: Ordering) {
        self.slot(dix).store(value as usize as *mut (), ordering);
    }

    fn swap_ring_word(&self, dix: u32, value: u64, ordering: Ordering) -> u64 {
        self.slot(dix).swap(value as usize as *mut (), ordering) as usize as u64
    }

    fn load_ring_word(&self, dix: u32, ordering: Ordering) -> u64 {
        self.slot(dix).load(ordering) as usize as u64
    }

    fn compare_exchange_ring_word(
        &self,
        dix: u32,
        current: u64,
        new: u64,
        success: Ordering,
        failure: Ordering,
    ) -> Result<u64, u64> {
        self.slot(dix)
            .compare_exchange(
                current as usize as *mut (),
                new as usize as *mut (),
                success,
                failure,
            )
            .map(|value| value as usize as u64)
            .map_err(|value| value as usize as u64)
    }

    /// Number of process-table slots in a combined `tab`/`free_id_data` allocation.
    pub fn process_slot_count(&self) -> u32 {
        self.slot_count
    }

    /// Read a process pointer word from the `tab` array.
    pub fn process_slot_load(&self, pix: u32, ordering: Ordering) -> Option<*mut ()> {
        self.process_slot(pix).map(|slot| slot.load(ordering))
    }

    /// Atomic `tab` entry for process-table operations that need compare, swap, or a borrowed slot.
    pub fn process_slot(&self, pix: u32) -> Option<&AtomicPtr<()>> {
        (pix < self.process_slot_count()).then(|| self.word(pix))
    }

    /// The pointer array in physical table index order, excluding the free ID ring.
    pub fn table_slots(&self) -> impl Iterator<Item = &AtomicPtr<()>> {
        self.words[..self.slot_count as usize / IX_PER_CACHE_LINE as usize]
            .iter()
            .flat_map(|line| line.0.iter())
    }

    /// The `tab` words from index `first` on, one slice per cache line (the first one starts at
    /// `first`), for a scan of consecutive slots: erts reads `tab[pix]` of a flat array per
    /// slot (`ptab_pix2el` in `erts_ptab_processes_next`), so the scan pays no per-slot index
    /// arithmetic or bounds check. Words at or past `process_slot_count` are not table slots.
    pub fn process_slot_chunks(&self, first: u32) -> impl Iterator<Item = &[AtomicPtr<()>]> {
        let line = (first / IX_PER_CACHE_LINE) as usize;
        let skip = (first % IX_PER_CACHE_LINE) as usize;
        let slot_lines = self.slot_count as usize / IX_PER_CACHE_LINE as usize;
        let words = &self.words[line.min(slot_lines)..slot_lines];
        words
            .iter()
            .enumerate()
            .map(move |(n, words)| &words.0[if n == 0 { skip } else { 0 }..])
    }

    /// Write a process pointer word to the `tab` array.
    pub fn process_slot_store(&self, pix: u32, value: *mut (), ordering: Ordering) {
        assert!(pix < self.process_slot_count());
        self.word(pix).store(value, ordering);
    }

    /// Reserve an element and take the next free identifier data; `None` when the
    /// table is full.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:500 (erts_ptab_new_element), OTP-29.1.1.
    pub fn reserve(&self) -> Option<u64> {
        self.reserve_count().then(|| self.next_free_id())
    }

    /// Increment `ptab->vola.tile.count` while holding the listing lock.
    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_new_element), OTP-29.1.1.
    pub fn reserve_count(&self) -> bool {
        let mut count = self.count.fetch_add(1, Ordering::Acquire) + 1;
        if count > self.limit {
            loop {
                match self.count.compare_exchange(
                    count,
                    count - 1,
                    Ordering::Release,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return false,
                    Err(actual) => count = actual,
                }
                if count <= self.limit {
                    break;
                }
            }
        }
        true
    }

    /// Whether this table uses the legacy slot reservation algorithm.
    pub fn is_legacy(&self) -> bool {
        self.legacy
    }

    /// Take one item from `free_id_data` after reserving the count.
    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_new_element), OTP-29.1.1.
    pub fn next_free_id(&self) -> u64 {
        loop {
            let ix = self.aid_ix.fetch_add(1, Ordering::Acquire).wrapping_add(1);
            let dix = self.layout.ix_to_free_id_data_ix(ix);
            let data = self.swap_ring_word(dix, PTAB_INVALID_DATA, Ordering::Relaxed);
            if data != PTAB_INVALID_DATA {
                return data;
            }
        }
    }

    /// Reserve a legacy slot. After the read-lock miss limit, the caller restarts under
    /// the write lock without a limit or another count reservation.
    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_new_element), OTP-29.1.1.
    pub fn reserve_legacy_slot(&self, mut misses: Option<u32>) -> Option<u64> {
        let mut last_data = self.last_data.load(Ordering::Acquire);
        loop {
            last_data = last_data.wrapping_add(1);
            let pix = self.layout.data2pix(last_data & PTAB_ID_DATA_MASK);
            let slot = self.word(pix);
            if slot.load(Ordering::Relaxed).is_null()
                && slot
                    .compare_exchange(
                        std::ptr::null_mut(),
                        PTAB_INVALID_SLOT,
                        Ordering::Release,
                        Ordering::Relaxed,
                    )
                    .is_ok()
            {
                break;
            }
            if let Some(remaining) = &mut misses {
                *remaining -= 1;
                if *remaining == 0 {
                    return None;
                }
            }
        }

        last_data = self.valid_last_data(last_data);
        let mut expected = self.last_data.load(Ordering::Relaxed);
        while !last_data_before(last_data, expected) {
            match self.last_data.compare_exchange(
                expected,
                last_data,
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => expected = actual,
            }
        }
        Some(last_data & PTAB_ID_DATA_MASK)
    }

    fn valid_last_data(&self, last: u64) -> u64 {
        if last & PTAB_ID_DATA_MASK == PTAB_INVALID_DATA {
            last.wrapping_add(u64::from(self.layout.max()))
        } else {
            last
        }
    }

    /// Inspect or set the legacy allocator's last ID under the listing write lock.
    // Port of erts/emulator/beam/erl_ptab.c (erts_ptab_test_next_id), OTP-29.1.1.
    pub fn test_next_legacy_id(&self, set: bool, next: u64) -> i64 {
        let last = if set {
            let last = self.valid_last_data(next);
            self.last_data.store(last, Ordering::Release);
            last
        } else {
            self.last_data.load(Ordering::Relaxed)
        };
        let mask = u64::from(self.layout.max() - 1);
        for offset in 1..=self.layout.max() {
            let candidate = last.wrapping_add(u64::from(offset));
            let pix = (candidate & mask) as u32;
            if self.word(pix).load(Ordering::Relaxed).is_null() {
                return (self.valid_last_data(candidate) & PTAB_ID_DATA_MASK) as i64;
            }
        }
        -1
    }

    /// Release the element identified by `data` after its slot was cleared; the
    /// slot's next identifier is `data` plus the table size.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:675 (erts_ptab_delete_element), OTP-29.1.1.
    pub fn release(&self, data: u64) {
        if self.legacy {
            self.count.fetch_sub(1, Ordering::Release);
            return;
        }
        let max = u64::from(self.layout.max());
        let mut data = (data + max) & PTAB_ID_DATA_MASK;
        if data == PTAB_INVALID_DATA {
            data = (data + max) & PTAB_ID_DATA_MASK;
        }
        loop {
            let ix = self.fid_ix.fetch_add(1, Ordering::Release).wrapping_add(1);
            let dix = self.layout.ix_to_free_id_data_ix(ix);
            if self
                .compare_exchange_ring_word(
                    dix,
                    PTAB_INVALID_DATA,
                    data,
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                break;
            }
        }
        self.count.fetch_sub(1, Ordering::Release);
    }

    /// Inspect, or with `set` restart the free ring after `next`, returning the data
    /// the next reservation takes. `occupied(pix)` reports live table slots; the
    /// caller excludes concurrent reservations and releases.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:1356 (erts_ptab_test_next_id), OTP-29.1.1.
    pub fn test_next_id(&self, set: bool, next: u64, occupied: impl Fn(u32) -> bool) -> u64 {
        let max_ix = self.layout.max() - 1;
        if set {
            let max = u64::from(self.layout.max());
            let mut num = next;
            let mut id_ix = self.aid_ix.load(Ordering::Relaxed);
            for _ in 0..=max_ix {
                num = num.wrapping_add(1) & PTAB_ID_DATA_MASK;
                if num == PTAB_INVALID_DATA {
                    num = (num + max) & PTAB_ID_DATA_MASK;
                }
                let pix = self.layout.data2pix(num);
                if self.invalid_pix != Some(pix) && !occupied(pix) {
                    id_ix = id_ix.wrapping_add(1);
                    let dix = self.layout.ix_to_free_id_data_ix(id_ix);
                    self.store_ring_word(dix, num, Ordering::Relaxed);
                }
            }
            self.fid_ix.store(id_ix, Ordering::Relaxed);
            // Write invalid data in the rest of the ring.
            let stop_id_ix = self.aid_ix.load(Ordering::Relaxed).wrapping_add(1) & max_ix;
            loop {
                id_ix = id_ix.wrapping_add(1) & max_ix;
                if id_ix == stop_id_ix {
                    break;
                }
                let dix = self.layout.ix_to_free_id_data_ix(id_ix);
                self.store_ring_word(dix, PTAB_INVALID_DATA, Ordering::Relaxed);
            }
        }
        let id_ix = self.aid_ix.load(Ordering::Relaxed).wrapping_add(1);
        self.load_ring_word(self.layout.ix_to_free_id_data_ix(id_ix), Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn table_words_match_erts_aligned_allocation_sizes() {
        arinsal_alloc::typed::start_test_allocators();
        let before = arinsal_alloc::typed::allocator_blocks_bytes("ll_alloc").unwrap();
        let process = PtabIdRing::new_table(ErtsAlcType::PROC_TABLE, 1 << 20);
        let port = PtabIdRing::new_legacy_table(ErtsAlcType::PORT_TABLE, 1 << 20);
        let after = arinsal_alloc::typed::allocator_blocks_bytes("ll_alloc").unwrap();
        assert_eq!(std::mem::size_of_val(process.words), 16 << 20);
        assert_eq!(std::mem::size_of_val(port.words), 8 << 20);
        assert!(after - before >= (24 << 20));
        assert_eq!(process.mem_size(), 12 << 20);
        assert_eq!(port.mem_size(), 8 << 20);
        assert_eq!(process.process_slot_count(), 1 << 20);
        assert_eq!(port.process_slot_count(), 1 << 20);
        assert_eq!(port.free_id_bytes(), 0);
        assert_eq!((process.words.as_ptr() as usize) % 64, 0);
        assert_eq!((port.words.as_ptr() as usize) % 64, 0);
    }

    #[test]
    fn legacy_allocator_restarts_from_last_data_after_slot_contention() {
        arinsal_alloc::typed::start_test_allocators();
        let table = PtabIdRing::new_legacy_table(ErtsAlcType::PORT_TABLE, 16);
        assert!(table.reserve_count());
        assert_eq!(table.reserve_legacy_slot(Some(1)), Some(0));
        table.test_next_legacy_id(true, 15);
        assert!(table.reserve_count());
        assert_eq!(table.reserve_legacy_slot(Some(1)), None);
        assert_eq!(table.reserve_legacy_slot(None), Some(17));
        assert_eq!(table.count(), 2);
    }

    #[test]
    fn slot_chunks_walk_the_table_words_in_index_order() {
        arinsal_alloc::typed::start_test_allocators();
        let table = PtabIdRing::new_table(ErtsAlcType::PROC_TABLE, 64);
        for (marker, pix) in (1_usize..).zip([0, 5, 8, 13, 63]) {
            table.process_slot_store(pix, marker as *mut (), Ordering::Relaxed);
        }
        for first in [0_u32, 5, 8, 13, 60] {
            let seen: Vec<(u32, usize)> = table
                .process_slot_chunks(first)
                .flatten()
                .zip(first..table.process_slot_count())
                .filter_map(|(slot, pix)| {
                    let word = slot.load(Ordering::Relaxed) as usize;
                    (word != 0).then_some((pix, word))
                })
                .collect();
            let want: Vec<(u32, usize)> = [(0, 1), (5, 2), (8, 3), (13, 4), (63, 5)]
                .into_iter()
                .filter(|&(pix, _)| pix >= first)
                .collect();
            assert_eq!(seen, want, "scan from {first}");
        }
        let ports = PtabIdRing::new(ErtsAlcType::PORT_TABLE, 64);
        assert_eq!(ports.process_slot_chunks(0).count(), 0);
    }

    #[test]
    fn permutation_round_trips() {
        for size in [16, 1024, 1 << 20, PTAB_MAX_SIZE] {
            let layout = PtabLayout::new(size);
            for data in [
                0,
                1,
                7,
                8,
                131_071,
                131_072,
                1_048_585,
                PTAB_INVALID_DATA - 5,
            ] {
                let pixdata = layout.data2pixdata(data);
                assert_eq!(layout.pixdata2data(pixdata), data);
                assert_eq!(layout.pixdata2pix(pixdata), layout.data2pix(data));
            }
            let mut seen = vec![false; layout.max() as usize];
            for dix in 0..layout.max().min(1 << 16) {
                let data = layout.initial_free_id_data(dix);
                assert!(!std::mem::replace(
                    &mut seen[layout.data2pix(data) as usize],
                    true
                ));
            }
        }
    }

    #[test]
    fn ring_hands_out_sequential_then_recycled_data() {
        arinsal_alloc::typed::start_test_allocators();
        let ring = PtabIdRing::new(ErtsAlcType::PROC_TABLE, 16);
        let first: Vec<u64> = (0..16).map(|_| ring.reserve().unwrap()).collect();
        assert_eq!(first, (0..16).collect::<Vec<_>>());
        assert_eq!(ring.reserve(), None);
        ring.release(5);
        assert_eq!(ring.reserve(), Some(21));
        assert_eq!(
            ring.test_next_id(true, 99, |pix| pix != ring.layout().data2pix(5)),
            101
        );
    }

    #[test]
    fn rounding_matches_erts() {
        assert_eq!(PtabLayout::new(1_048_576).max(), 1_048_576);
        assert_eq!(PtabLayout::new(1000).max(), 1024);
        assert_eq!(PtabLayout::new(1025).max(), 2048);
        assert_eq!(PtabLayout::new(u32::MAX).max(), PTAB_MAX_SIZE);
    }

    #[test]
    fn init_table_populates_free_ring_and_zeroes_slots() {
        arinsal_alloc::typed::start_test_allocators();
        for size in [16, 64, 1024, 1 << 16] {
            let table = PtabIdRing::new_table(ErtsAlcType::PROC_TABLE, size);
            let layout = table.layout();
            for pix in 0..layout.max() {
                assert!(table.word(pix).load(Ordering::Relaxed).is_null());
            }
            for dix in 0..layout.max() {
                assert_eq!(
                    table.load_ring_word(dix, Ordering::Relaxed),
                    layout.initial_free_id_data(dix)
                );
            }
        }
    }
}
