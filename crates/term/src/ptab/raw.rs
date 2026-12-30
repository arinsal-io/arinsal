//! Permanent typed table-block allocation for `erl_ptab.c`, OTP-29.1.1.
// Port of erts/emulator/beam/erl_ptab.c:393-463 (erts_ptab_init_table), OTP-29.1.1.

use super::unused::RING_BLOCK;
use super::{
    ErtsPTab, ErtsPTabAlive, ErtsPTabData, ErtsPTabElementCommon, ErtsPTabList, ErtsPTabR,
    ErtsPTabReadOnlyData, ErtsPTabUnused, ErtsPTabVola, ErtsPTabVolatileData, IX_PER_CACHE_LINE,
    MIN_BITS, PTAB_MAX_SIZE, fit_in_bits,
};
use crate::Term;
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_permanent_cache_aligned_zeroed, erts_discard_pages,
};
use arinsal_thr_progress::ErtsCacheAligned;
use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::ops::Range;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// `ERTS_CACHE_LINE_SIZE`.
const ERTS_CACHE_LINE_SIZE: usize = 64;

mod list;

pub use list::{PtabBifInvocation, PtabListData, PtabListRead, PtabListWrite};

// SAFETY: the fields behind UnsafeCell are protected by the process locks or the port lock
// of the element that owns this erl_ptab.h header. The other mutable fields are atomic.
unsafe impl Send for ErtsPTabElementCommon {}
// SAFETY: the same lock and atomic field invariants protect all shared accesses.
unsafe impl Sync for ErtsPTabElementCommon {}

// SAFETY: `tab`, `free_id_data` and `invalid_element` point into the permanent table block and
// the static invalid element, which live for the whole run; the words they address are atomics.
unsafe impl Send for ErtsPTabReadOnlyData {}
// SAFETY: as for `Send`; `r.o` itself is written only by `erts_ptab_init_table`.
unsafe impl Sync for ErtsPTabReadOnlyData {}

impl ErtsPTab {
    /// Build a table asked to hold `size` elements: the size rounded up to a power of two and
    /// capped at [`PTAB_MAX_SIZE`], `tab` (and, unless `legacy`, `free_id_data`) in one
    /// `erts_alloc_permanent_cache_aligned` block. Both start as zeros that take no memory: a slot
    /// is `ERTS_AINT_NULL`, and the blocks of the ring get the identifiers erts writes here when
    /// they are first used (`unused.rs`).
    ///
    /// erts never builds tables below `ERTS_MIN_PROCESSES` (1024); smaller requests are raised to
    /// 16 entries, the least size whose index permutation is a bijection.
    // Port of erts/emulator/beam/erl_ptab.c:359 (erts_ptab_init_table), OTP-29.1.1.
    pub fn erts_ptab_init_table(
        atype: ErtsAlcType,
        invalid_element: &'static ErtsPTabElementCommon,
        size: u32,
        legacy: bool,
    ) -> Self {
        let line = ERTS_CACHE_LINE_SIZE;
        let word = size_of::<AtomicPtr<()>>();
        // A size that is a power of 2 is to prefer performance wise.
        let mut bits = fit_in_bits(size.max(1) - 1);
        if (1_u64 << bits) > u64::from(PTAB_MAX_SIZE) {
            bits = fit_in_bits(PTAB_MAX_SIZE - 1);
        }
        let bits = bits.max(MIN_BITS);
        let max = 1_u32 << bits;

        let tab_sz = (max as usize * word).next_multiple_of(line);
        let alloc_sz = if legacy { tab_sz } else { 2 * tab_sz };
        let block = erts_alloc_permanent_cache_aligned_zeroed(atype, alloc_sz);
        debug_assert_eq!(block.as_ptr().addr() % line, 0);
        let tab = block.as_ptr().cast::<AtomicPtr<()>>();

        // `tab_sz / ERTS_CACHE_LINE_SIZE` and `ERTS_CACHE_LINE_SIZE / sizeof(erts_atomic_t)`:
        // `max` is a power of two of at least 16, so `tab_sz` needs no padding.
        let ix_per_cache_line = IX_PER_CACHE_LINE;
        let tab_cache_lines = max / ix_per_cache_line;
        debug_assert_eq!(tab_sz, tab_cache_lines as usize * line);
        let pix_cl_mask = tab_cache_lines - 1;
        let cl_shift = fit_in_bits(ix_per_cache_line - 1);
        let cli_shift = fit_in_bits(pix_cl_mask);
        let cli_mask = (1_u64 << (bits - cli_shift)) - 1;
        debug_assert_eq!(cl_shift + cli_shift, bits);

        let mut o = ErtsPTabReadOnlyData {
            tab,
            free_id_data: std::ptr::null(),
            max,
            pix_mask: u64::from(max) - 1,
            pix_cl_mask: u64::from(pix_cl_mask),
            pix_cli_mask: cli_mask,
            pix_cl_shift: cl_shift,
            pix_cli_shift: cli_shift,
            dix_block_mask: 0,
            dix_cl_mask: 0,
            dix_cli_mask: 0,
            dix_cl_shift: 0,
            dix_cli_shift: 0,
            invalid_element,
            invalid_data: 0,
        };
        o.invalid_data = o.pixdata2data(invalid_element.id.load(Ordering::Relaxed) >> 4);

        let tile = ErtsPTabVolatileData {
            last_data: AtomicU64::new(!0),
            count: AtomicU32::new(0),
            aid_ix: AtomicU32::new(0),
            fid_ix: AtomicU32::new(0),
        };
        if !legacy {
            let free_id_data = block.as_ptr().wrapping_add(tab_sz).cast::<AtomicU64>();
            o.free_id_data = free_id_data;
            let block = max.min(RING_BLOCK);
            let block_cl_mask = block / ix_per_cache_line - 1;
            o.dix_block_mask = u64::from(max - block);
            o.dix_cl_mask = u64::from(block_cl_mask);
            o.dix_cl_shift = cl_shift;
            o.dix_cli_shift = fit_in_bits(block_cl_mask);
            o.dix_cli_mask = u64::from(ix_per_cache_line - 1);
            tile.aid_ix.store(u32::MAX, Ordering::Relaxed);
            tile.fid_ix.store(u32::MAX, Ordering::Relaxed);
        }

        let ptab = Self {
            list: ErtsCacheAligned::new(ErtsPTabList {
                data: PtabListData::new(),
            }),
            vola: ErtsCacheAligned::new(ErtsPTabVola { tile }),
            r: ErtsCacheAligned::new(ErtsPTabR { o }),
            unused: ErtsPTabUnused::new(max, legacy),
        };
        if max == PTAB_MAX_SIZE {
            // We only have ERTS_PTAB_MAX_SIZE-1 unique identifiers: the slot of the invalid data
            // points at the invalid element, which reads as a slot being modified.
            ptab.vola.tile.count.fetch_add(1, Ordering::Relaxed);
            let pix = ptab.r.o.data2pix(ptab.r.o.invalid_data);
            ptab.erts_ptab_pix2intptr(pix)
                .store(ptab.r.o.invalid_element(), Ordering::Release);
        }
        ptab
    }

    /// `&ptab->r.o.tab[ix]` (`erts_ptab_pix2intptr_*` read it with the caller's barrier).
    // Port of erts/emulator/beam/erl_ptab.h (erts_ptab_pix2intptr_nob), OTP-29.1.1.
    #[inline(always)]
    pub fn erts_ptab_pix2intptr(&self, ix: u32) -> &AtomicPtr<()> {
        // `ASSERT(0 <= ix && ix < ptab->r.o.max)`; a table not yet initialized has `max` 0.
        assert!(ix < self.r.o.max);
        // SAFETY: `tab` holds `max` entries for the life of the run.
        unsafe { &*self.r.o.tab.wrapping_add(ix as usize) }
    }
}

impl ErtsPTabReadOnlyData {
    /// `r.o.tab[0..max]`, empty while the table is not initialized.
    pub fn tab(&self) -> &[AtomicPtr<()>] {
        if self.tab.is_null() {
            return &[];
        }
        // SAFETY: an initialized `tab` holds `max` entries for the life of the run.
        unsafe { std::slice::from_raw_parts(self.tab, self.max as usize) }
    }

    /// `&ptab->r.o.free_id_data[dix]`.
    #[inline]
    pub(super) fn free_id_data(&self, dix: u32) -> &AtomicU64 {
        assert!(!self.free_id_data.is_null() && dix < self.max);
        // SAFETY: a non-null ring holds `max` entries for the life of the run.
        unsafe { &*self.free_id_data.wrapping_add(dix as usize) }
    }

    /// Give back the whole pages of `tab[slots]`, whose slots are all null.
    pub(super) fn discard_slots(&self, slots: Range<usize>) {
        assert!(slots.end <= self.max as usize);
        let start = self.tab.wrapping_add(slots.start).cast::<u8>().cast_mut();
        // SAFETY: the slots lie in the table's own block, and a slot that turns to zero stays
        // null.
        unsafe { erts_discard_pages(start, slots.len() * size_of::<AtomicPtr<()>>()) };
    }

    /// Give back the whole pages of `free_id_data[words]`, which no one reads before the block
    /// they lie in is opened.
    pub(super) fn discard_ring(&self, words: Range<usize>) {
        assert!(!self.free_id_data.is_null() && words.end <= self.max as usize);
        let start = self
            .free_id_data
            .wrapping_add(words.start)
            .cast::<u8>()
            .cast_mut();
        // SAFETY: the words lie in the table's own block and hold plain integers.
        unsafe { erts_discard_pages(start, words.len() * size_of::<AtomicU64>()) };
    }
}

impl ErtsPTabElementCommon {
    /// `common.u.alive.started_interval`, the first word of `u`. At exit the same word becomes
    /// `u.release.later`; table readers may race with that and read either value, as in
    /// erts_db.c (set_heir).
    // Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon.u), OTP-29.1.1.
    #[inline(always)]
    pub fn started_interval_word(&self) -> &AtomicU64 {
        // SAFETY: both members of `u` begin with an atomic u64, so the word is a valid
        // `AtomicU64` in either state.
        unsafe { &*self.u.get().cast::<AtomicU64>() }
    }

    /// `&common.u.alive`, valid while the element is in the table (before its release
    /// operation is written).
    #[inline(always)]
    pub fn alive_ptr(&self) -> *mut ErtsPTabAlive {
        // SAFETY: only the address of the union member is formed; callers dereference it under
        // the lock that protects the field they read.
        unsafe { (&raw mut (*self.u.get()).alive).cast() }
    }

    /// `&common.u` as the release operation storage (`erts_schedule_thr_progress_later_op`).
    #[inline(always)]
    pub fn release_ptr(&self) -> *mut ErtsPTabData {
        self.u.get()
    }
}

impl ErtsPTabElementCommon {
    /// `ptab_el->u.alive.started_interval = ...` of `erts_ptab_new_element`, before the
    /// element's `init_ptab_el` runs.
    ///
    /// # Safety
    /// `this` is the address of an element block (initialized or not) that no other thread
    /// reads before the table publishes it.
    // Port of erts/emulator/beam/erl_ptab.c:530 (erts_ptab_new_element), OTP-29.1.1.
    pub unsafe fn init_started_interval(this: *mut Self, interval: u64) {
        // SAFETY: the caller owns the unpublished element; `u` begins with the atomic word.
        let word = unsafe { &raw mut (*this).u }.cast::<AtomicU64>();
        // SAFETY: the interval is the first field of the unpublished alive member.
        unsafe { word.write(AtomicU64::new(interval)) };
    }

    /// `erts_atomic_init_nob(&ptab_el->refc.atmc, 1)` of `erts_ptab_new_element`: the table's
    /// reference.
    ///
    /// # Safety
    /// As [`Self::init_started_interval`].
    // Port of erts/emulator/beam/erl_ptab.c:544 (erts_ptab_new_element), OTP-29.1.1.
    pub unsafe fn init_refc(this: *mut Self) {
        // SAFETY: the caller owns the unpublished element.
        let refc = unsafe { &raw mut (*this).refc };
        // SAFETY: refc is private until erts_ptab_new_element publishes it.
        unsafe { refc.write(AtomicUsize::new(1)) };
    }

    /// Write the id the table's `init_ptab_el` assigns.
    ///
    /// # Safety
    /// As [`Self::init_started_interval`].
    // Port of erts/emulator/beam/erl_process.c (early_init_process_struct: `proc->common.id`),
    // OTP-29.1.1.
    pub unsafe fn init_id(this: *mut Self, id: u64) {
        // SAFETY: the caller owns the unpublished element.
        let field = unsafe { &raw mut (*this).id };
        // SAFETY: this is the initial identifier store before publication.
        unsafe { field.write(AtomicU64::new(id)) };
    }

    /// The `common` fields `erl_create_process` sets after `alloc_process`: the receive timer,
    /// `u.alive.{reg, links, lt_monitors, monitors}` and the tracee. `id`, `refc` and
    /// `started_interval` stay as `erts_ptab_new_element` wrote them.
    ///
    /// # Safety
    /// `this` is a block whose `id`, `refc` and `started_interval` were written, held with
    /// every process lock by the creator.
    // Port of erts/emulator/beam/erl_process.c:12640-12667 (erl_create_process: ERTS_PTMR_INIT,
    // `p->common.u.alive.reg`, ERTS_P_LINKS, ERTS_P_MONITORS, ERTS_P_LT_MONITORS,
    // `p->common.tracee.first_ref`), OTP-29.1.1.
    pub unsafe fn init_late(this: *mut Self) {
        let ErtsPTabElementCommon {
            id: _,
            refc: _,
            timer,
            u,
            tracee,
        } = Self::new();
        // SAFETY: Self::new initializes the alive member of the union.
        let defaults = unsafe { u.into_inner().alive };
        let ErtsPTabAlive {
            started_interval: _,
            reg,
            links,
            lt_monitors,
            monitors,
        } = std::mem::ManuallyDrop::into_inner(defaults);
        // SAFETY: the creator holds every lock and owns this partially initialized element.
        let timer_field = unsafe { &raw mut (*this).timer };
        // SAFETY: the timer field has never been initialized.
        unsafe { timer_field.write(timer) };
        // SAFETY: the creator owns the tracee field under the process locks.
        let tracee_field = unsafe { &raw mut (*this).tracee };
        // SAFETY: the tracee field has never been initialized.
        unsafe { tracee_field.write(tracee) };
        // SAFETY: the creator is initializing the alive member, which begins at u.
        let alive = unsafe { &raw mut (*this).u }.cast::<ErtsPTabAlive>();
        // SAFETY: the caller owns all the uninitialized fields of the alive member.
        let reg_field = unsafe { &raw mut (*alive).reg };
        // SAFETY: this is the initial registration pointer store.
        unsafe { reg_field.write(reg) };
        // SAFETY: the creator owns this link field under the process locks.
        let links_field = unsafe { &raw mut (*alive).links };
        // SAFETY: the list head is initialized before any link can be inserted.
        unsafe { links_field.write(links) };
        // SAFETY: the creator owns the local-target monitor field under the process locks.
        let lt_monitors_field = unsafe { &raw mut (*alive).lt_monitors };
        // SAFETY: this is the first store of the local-target monitor list head.
        unsafe { lt_monitors_field.write(lt_monitors) };
        // SAFETY: the creator owns the monitor field under the process locks.
        let monitors_field = unsafe { &raw mut (*alive).monitors };
        // SAFETY: this is the first store of the monitor list head.
        unsafe { monitors_field.write(monitors) };
    }
}

impl ErtsPTab {
    /// Reserve a count and an identifier, let `init_ptab_el` write the element's identifier
    /// from the identifier data, set the table's reference and store the element in its slot,
    /// all under `list.data.rwmtx` (read, or write after the legacy slot search missed too
    /// often). `false` when the table is full. Shared by `erts_proc` and `erts_port`.
    ///
    /// # Safety
    /// `ptab_el` is the `ErtsPTabElementCommon` at the start of an element block that no other
    /// thread reads until this returns `true`; it stays allocated while the table holds it.
    // Port of erts/emulator/beam/erl_ptab.c:500 (erts_ptab_new_element), OTP-29.1.1.
    pub unsafe fn erts_ptab_new_element(
        &self,
        ptab_el: *mut ErtsPTabElementCommon,
        init_ptab_el: impl FnOnce(u64),
    ) -> bool {
        const ERTS_PTAB_NEW_MAX_RESERVE_FAIL: u32 = 1000;
        let tile = &self.vola.tile;
        let list = self.list.data.read();
        let mut count = tile.count.fetch_add(1, Ordering::Acquire).wrapping_add(1);
        if count > self.r.o.max {
            loop {
                match tile.count.compare_exchange(
                    count,
                    count - 1,
                    Ordering::Release,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return false,
                    Err(act_count) => count = act_count,
                }
                if count <= self.r.o.max {
                    break;
                }
            }
        }
        let started_interval = self.list.data.interval().load(Ordering::Relaxed);
        // SAFETY: the caller's contract: the element is unpublished and ours.
        unsafe { ErtsPTabElementCommon::init_started_interval(ptab_el, started_interval) };
        let (data, _read, _write) = if !self.r.o.free_id_data.is_null() {
            let (mut read, mut write) = (Some(list), None);
            let data = loop {
                let ix = tile.aid_ix.fetch_add(1, Ordering::Acquire).wrapping_add(1);
                if !self.ring_is_open(ix) {
                    // The block opens under the write lock, which then stays until the element
                    // is in its slot, as for a legacy search that missed too often.
                    drop(read.take());
                    let list = write.get_or_insert_with(|| self.list.data.write());
                    let started_interval = self.list.data.interval().load(Ordering::Relaxed);
                    // SAFETY: the element remains ours while the block is opened.
                    unsafe {
                        ErtsPTabElementCommon::init_started_interval(ptab_el, started_interval);
                    }
                    self.open_ring_block(ix, list);
                }
                let data = self
                    .r
                    .o
                    .free_id_word(ix)
                    .swap(self.r.o.invalid_data, Ordering::Acquire);
                if data != self.r.o.invalid_data {
                    break data;
                }
            };
            (data, read, write)
        } else if let Some(data) = self.reserve_legacy_slot(Some(ERTS_PTAB_NEW_MAX_RESERVE_FAIL)) {
            (data, Some(list), None)
        } else {
            drop(list);
            let list = self.list.data.write();
            let started_interval = self.list.data.interval().load(Ordering::Relaxed);
            // SAFETY: the element remains ours while the legacy slot search restarts.
            unsafe { ErtsPTabElementCommon::init_started_interval(ptab_el, started_interval) };
            let data = self
                .reserve_legacy_slot(None)
                .expect("an unlimited legacy slot search finds a slot");
            (data, None, Some(list))
        };
        init_ptab_el(data);
        // SAFETY: the element remains unpublished until the slot store below.
        unsafe { ErtsPTabElementCommon::init_refc(ptab_el) };
        let slot = self.erts_ptab_pix2intptr(self.r.o.data2pix(data));
        debug_assert_eq!(
            slot.load(Ordering::Relaxed),
            if self.r.o.free_id_data.is_null() {
                self.r.o.invalid_element()
            } else {
                std::ptr::null_mut()
            }
        );
        slot.store(ptab_el.cast(), Ordering::Release);
        true
    }
}

/// A global `ErtsPTab` (`erts_proc`, `erts_port`): storage that `erts_ptab_init_table` fills
/// once during startup, as erts' zero-initialized `ErtsPTab erts_proc;`.
// Port of erts/emulator/beam/erl_process.c (ErtsPTab erts_proc), io.c (ErtsPTab erts_port) and
// erl_ptab.h (erts_ptab_initialized: `ptab->r.o.tab != NULL`), OTP-29.1.1.
pub struct ErtsPTabStatic {
    /// Zero until `erts_ptab_init_table` fills it, as a C global.
    tab: UnsafeCell<MaybeUninit<ErtsPTab>>,
}

// SAFETY: `init` writes `tab` once during single-threaded startup, before any scheduler or
// other thread reads it; afterwards `tab` is never reassigned and `ErtsPTab` synchronizes its
// own mutations.
unsafe impl Sync for ErtsPTabStatic {}

impl ErtsPTabStatic {
    /// A zeroed table.
    pub const fn new() -> Self {
        Self {
            tab: UnsafeCell::new(MaybeUninit::zeroed()),
        }
    }

    /// `erts_ptab_init_table(&erts_*, ...)`.
    pub fn init(&self, tab: ErtsPTab) {
        assert!(!self.initialized(), "table initialized twice");
        // SAFETY: startup is single-threaded and the zeroed table is not initialized, so
        // nothing reads it.
        unsafe { self.tab.get().write(MaybeUninit::new(tab)) };
    }

    /// `erts_ptab_initialized(&erts_*)`: `ptab->r.o.tab != NULL`.
    pub fn initialized(&self) -> bool {
        !self.r_o().tab.is_null()
    }

    /// `erts_*.r.o`: all zero (the identity permutation, no slots) until the table is
    /// initialized, as the fields of a zero-initialized C global. `make_internal_pid` and
    /// `internal_pid_data` read its geometry.
    #[inline(always)]
    pub fn r_o(&self) -> &ErtsPTabReadOnlyData {
        // `ErtsCacheAligned` begins with its value.
        let r_o = std::mem::offset_of!(ErtsPTab, r) + std::mem::offset_of!(ErtsPTabR, o);
        let field = self
            .tab
            .get()
            .wrapping_byte_add(r_o)
            .cast::<ErtsPTabReadOnlyData>();
        // SAFETY: `ErtsPTabReadOnlyData` is integers and raw pointers, valid in the zeroed
        // storage and in a whole `ErtsPTab`; it is written only by `init`, before any other
        // thread exists.
        unsafe { &*field }
    }

    /// `&erts_*`.
    #[inline(always)]
    pub fn get(&self) -> &ErtsPTab {
        debug_assert!(self.initialized());
        // SAFETY: the static is never moved or freed; only `init` writes it, during startup.
        let tab = unsafe { &*self.tab.get() };
        // SAFETY: the erts init functions run `init` before any code that names the table.
        unsafe { tab.assume_init_ref() }
    }
}

impl Default for ErtsPTabStatic {
    fn default() -> Self {
        Self::new()
    }
}

/// `ErtsPTabElementCommon` as the table reads it from a slot.
pub struct ElementCommon<'a>(&'a ErtsPTabElementCommon);

impl ElementCommon<'_> {
    /// `common.id`.
    pub fn id(&self) -> Term {
        Term(self.0.id.load(Ordering::Relaxed))
    }

    /// `common.u.alive.started_interval`.
    pub fn started_interval(&self) -> u64 {
        self.0.started_interval_word().load(Ordering::Acquire)
    }
}

/// Run `f` on the `ErtsPTabElementCommon` of the element in `slot`, `None` for an empty slot or
/// `invalid_element` (`ptab->r.o.invalid_element`, as `el != invalid_element` in
/// `ptab_list_bif_engine`).
// Port of erts/emulator/beam/erl_ptab.h (erts_ptab_pix2intptr_ddrb) and erl_ptab.c
// (ptab_list_bif_engine), OTP-29.1.1.
pub fn with_element_common<R>(
    slot: &AtomicPtr<()>,
    invalid_element: *mut (),
    f: impl FnOnce(Option<ElementCommon<'_>>) -> R,
) -> R {
    let element = slot.load(Ordering::Acquire);
    if element.is_null() || element == invalid_element {
        return f(None);
    }
    // SAFETY: a table element is a `Process` or `Port`, whose first words are an
    // `ErtsPTabElementCommon` (asserted against `NativeAbi` here and the first field of `Port`
    // in the VM). The caller holds the list lock, delays thread progress, or is the deleting
    // thread, so the element outlives `f`.
    let common = unsafe { &*element.cast::<ErtsPTabElementCommon>() };
    f(Some(ElementCommon(common)))
}
