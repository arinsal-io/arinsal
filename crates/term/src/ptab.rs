//! `ErtsPTab`: the process and port table type, its element header, and the two tables
//! `erts_proc` and `erts_port`.
//!
//! erts stores a local pid/port as `pixdata`: the 60-bit identifier data with
//! its low table-index bits permuted so consecutive identifiers land in
//! different cache lines. Printing, ordering, hashing and the external format
//! use the unpermuted `data`; the tagged word (seen by the internal hash) uses
//! `pixdata`. The permutation is the geometry (`r.o`) of `erts_proc` / `erts_port`, which
//! erl_node_container_utils.h reads (`extern ErtsPTab erts_proc`) for every pid and port
//! word, so the tables live here, below the code that builds and decodes those words.
// Port of erts/emulator/beam/erl_ptab.h and erl_ptab.c, OTP-29.1.1.

#[allow(unsafe_code)]
mod raw;
mod unused;

pub use raw::{
    ElementCommon, ErtsPTabStatic, PtabBifInvocation, PtabListData, PtabListRead, PtabListWrite,
    with_element_common,
};
pub use unused::ErtsPTabUnused;

use crate::Term;
use arinsal_thr_progress::{ErtsCacheAligned, erts_cache_aligned};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// `ErtsPTabElementCommon.u.alive`, used up to table deletion.
// Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon), OTP-29.1.1.
#[repr(C)]
pub struct ErtsPTabAlive {
    /// Creation interval. The same word becomes `u.release.later` at exit.
    pub started_interval: AtomicU64,
    /// `RegProc *reg`, written with MAIN (or the port lock) and the registry lock held.
    pub reg: *mut (),
    /// `ERTS_P_LINKS`, under MAIN or the port lock; the exit path detaches it before the
    /// release operation reuses the storage.
    pub links: crate::monitor_link::LinkTree,
    /// `ERTS_P_LT_MONITORS`, detached like `links`.
    pub lt_monitors: crate::monitor_link::TargetMonitorList,
    /// `ERTS_P_MONITORS`, detached like `links`.
    pub monitors: crate::monitor_link::MonitorTree,
}

/// `ErtsPTabElementCommon.u`: the live fields and the thread-progress release node.
// Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon), OTP-29.1.1.
#[repr(C)]
pub union ErtsPTabData {
    /// Field storage while the element is in the table.
    pub alive: std::mem::ManuallyDrop<ErtsPTabAlive>,
    /// The release operation, initialized by `enqueue_later_op` at exit.
    pub release: [std::mem::MaybeUninit<usize>; 4],
}

/// `ErtsPTabElementCommon.tracee` (`ErtsTracee`).
// Port of erts/emulator/beam/erl_ptab.h (ErtsTracee), OTP-29.1.1.
#[repr(C)]
pub struct ErtsTracee {
    /// `all_trace_flags`: the summary of the trace flags over every session, written under the
    /// TRACE lock (the port lock for a port) and read by any thread without a lock.
    pub all_trace_flags: AtomicU32,
    /// Alignment of `first_ref`.
    pub _pad: [u8; 4],
    /// `first_ref`: the head of the tracer references.
    pub first_ref: UnsafeCell<*mut ()>,
}

/// `ErtsPTabElementCommon`: the first member of `Process` and `Port`, which the table reads
/// from any element without knowing its kind.
// Port of erts/emulator/beam/erl_ptab.h (ErtsPTabElementCommon), OTP-29.1.1.
#[repr(C)]
pub struct ErtsPTabElementCommon {
    /// `common.id`: the tagged pid or port word. The one copy of the identifier: the table
    /// writes it before the element is published (`erts_ptab_new_element`).
    pub id: AtomicU64,
    /// `common.refc.atmc`: references to the element, changed by any thread. Set to 1 when the
    /// element is entered into the table.
    pub refc: AtomicUsize,
    /// `common.timer`: the receive timer or port timeout timer.
    pub timer: AtomicU64,
    /// `common.u`: live table data overlaid with the release operation.
    pub u: UnsafeCell<ErtsPTabData>,
    /// `common.tracee`.
    pub tracee: ErtsTracee,
}

impl ErtsPTabElementCommon {
    /// The header of `erts_invalid_process` / `erts_invalid_port`: a static element whose
    /// `common.id` is the invalid identifier, so a lookup that reaches it fails the id compare.
    // Port of erts/emulator/beam/erl_process.c (erts_invalid_process) and io.c
    // (erts_invalid_port), OTP-29.1.1.
    pub const fn invalid(id: crate::Term) -> Self {
        let element = Self::new();
        Self {
            id: AtomicU64::new(id.tagged_word()),
            ..element
        }
    }

    /// A header in the state before `erts_ptab_new_element`: no id, no references, the live
    /// member of `u` empty.
    pub const fn new() -> Self {
        Self {
            id: AtomicU64::new(0),
            refc: AtomicUsize::new(0),
            timer: AtomicU64::new(0),
            u: UnsafeCell::new(ErtsPTabData {
                alive: std::mem::ManuallyDrop::new(ErtsPTabAlive {
                    started_interval: AtomicU64::new(0),
                    reg: std::ptr::null_mut(),
                    links: crate::monitor_link::LinkTree::new(),
                    lt_monitors: crate::monitor_link::TargetMonitorList::new(),
                    monitors: crate::monitor_link::MonitorTree::new(),
                }),
            }),
            tracee: ErtsTracee {
                all_trace_flags: AtomicU32::new(0),
                _pad: [0; 4],
                first_ref: UnsafeCell::new(std::ptr::null_mut()),
            },
        }
    }
}

impl Default for ErtsPTabElementCommon {
    fn default() -> Self {
        Self::new()
    }
}

// erl_ptab.h layout (gdb `ptype /o ErtsPTabElementCommon`, x86-64): the process prefix and the
// port head are this struct.
const _: () = assert!(std::mem::offset_of!(ErtsPTabElementCommon, id) == 0);
const _: () = assert!(std::mem::offset_of!(ErtsPTabElementCommon, refc) == 8);
const _: () = assert!(std::mem::offset_of!(ErtsPTabElementCommon, timer) == 16);
const _: () = assert!(std::mem::offset_of!(ErtsPTabElementCommon, u) == 24);
const _: () = assert!(std::mem::offset_of!(ErtsPTabElementCommon, tracee) == 64);
const _: () = assert!(std::mem::offset_of!(ErtsTracee, first_ref) == 8);
const _: () = assert!(std::mem::offset_of!(ErtsPTabAlive, reg) == 8);
const _: () = assert!(std::mem::offset_of!(ErtsPTabAlive, links) == 16);
const _: () = assert!(std::mem::offset_of!(ErtsPTabAlive, lt_monitors) == 24);
const _: () = assert!(std::mem::offset_of!(ErtsPTabAlive, monitors) == 32);

/// Bits of identifier data in a local pid or port word.
// Port of erts/emulator/beam/erl_ptab.h:171 (ERTS_PTAB_ID_DATA_SIZE), OTP-29.1.1.
pub const PTAB_ID_DATA_SIZE: u32 = 60;
/// Mask of identifier data.
pub const PTAB_ID_DATA_MASK: u64 = (1 << PTAB_ID_DATA_SIZE) - 1;
/// Data of the invalid element; never handed out.
pub const PTAB_INVALID_DATA: u64 = PTAB_ID_DATA_MASK;
/// The tagged invalid process identifier, used by a phony process.
// Port of erts/emulator/beam/erl_node_container_utils.h (ERTS_INVALID_PID), OTP-29.1.1.
pub const INVALID_PID: crate::Term = crate::Term::pid_from_pixdata(PTAB_INVALID_DATA);
/// The tagged invalid port identifier.
// Port of erts/emulator/beam/erl_node_container_utils.h (ERTS_INVALID_PORT), OTP-29.1.1.
pub const INVALID_PORT: crate::Term = crate::Term::port_from_pixdata(PTAB_INVALID_DATA);
/// `erts_init_process_id`, assigned once before system processes and schedulers start.
// Port of erts/emulator/beam/erl_init.c (erts_init_process_id, erl_start), OTP-29.1.1. It lives
// here because `enc_term` (external.c) encodes it for every local fun and the crates that read
// it sit below the VM.
static ERTS_INIT_PROCESS_ID: AtomicU64 = AtomicU64::new(INVALID_PID.tagged_word());

/// Publishes the pid assigned by `erl_first_process_otp`.
pub fn set_erts_init_process_id(pid: crate::Term) {
    debug_assert_ne!(pid.tagged_word(), INVALID_PID.tagged_word());
    ERTS_INIT_PROCESS_ID.store(pid.tagged_word(), Ordering::Relaxed);
}

/// The tagged pid of the first process.
pub fn erts_init_process_id() -> crate::Term {
    crate::Term(ERTS_INIT_PROCESS_ID.load(Ordering::Relaxed))
}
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

/// `erts_fit_in_bits_int32`: bits needed for `value`, at least 1.
fn fit_in_bits(value: u32) -> u32 {
    (32 - value.leading_zeros()).max(1)
}

/// `ErtsPTabVolatileData`: the frequently modified words of a table.
// Port of erts/emulator/beam/erl_ptab.h (ErtsPTabVolatileData), OTP-29.1.1.
#[repr(C)]
pub struct ErtsPTabVolatileData {
    /// `last_data`: the last identifier data the legacy allocator handed out.
    last_data: AtomicU64,
    /// `count`: live elements, plus the parked invalid element of a full-size table.
    count: AtomicU32,
    /// `aid_ix`: the ring position of the last identifier taken.
    aid_ix: AtomicU32,
    /// `fid_ix`: the ring position of the last identifier returned.
    fid_ix: AtomicU32,
}

/// `ErtsPTabReadOnlyData`: the words `erts_ptab_init_table` writes once. All zero in a table
/// not yet initialized, whose geometry then maps identifier data to itself.
// Port of erts/emulator/beam/erl_ptab.h (ErtsPTabReadOnlyData), OTP-29.1.1.
#[repr(C)]
pub struct ErtsPTabReadOnlyData {
    /// `tab`: `max` element pointers (`erts_atomic_t`), null for a slot not in use.
    tab: *const AtomicPtr<()>,
    /// `free_id_data`: the free identifier ring after `tab` in the same block; null for a
    /// legacy table.
    free_id_data: *const AtomicU64,
    /// `max`.
    max: u32,
    /// `pix_mask`.
    pix_mask: u64,
    /// `pix_cl_mask`.
    pix_cl_mask: u64,
    /// `pix_cli_mask`.
    pix_cli_mask: u64,
    /// `pix_cl_shift`.
    pix_cl_shift: u32,
    /// `pix_cli_shift`.
    pix_cli_shift: u32,
    /// The ring position without its place in a block (`unused.rs`).
    dix_block_mask: u64,
    /// `dix_cl_mask`.
    dix_cl_mask: u64,
    /// `dix_cli_mask`.
    dix_cli_mask: u64,
    /// `dix_cl_shift`.
    dix_cl_shift: u32,
    /// `dix_cli_shift`.
    dix_cli_shift: u32,
    /// `invalid_element`: the static `erts_invalid_process` / `erts_invalid_port`.
    invalid_element: *const ErtsPTabElementCommon,
    /// `invalid_data`: `erts_ptab_id2data(ptab, invalid_element->id)`.
    invalid_data: u64,
}

impl ErtsPTabReadOnlyData {
    /// `r.o.max`.
    #[inline]
    pub const fn max(&self) -> u32 {
        self.max
    }

    /// `r.o.pix_mask`.
    #[inline]
    pub const fn pix_mask(&self) -> u64 {
        self.pix_mask
    }

    /// `r.o.invalid_element`, the word a slot holds while it is reserved or parked.
    #[inline]
    pub fn invalid_element(&self) -> *mut () {
        self.invalid_element.cast_mut().cast()
    }

    /// Table index of identifier data. erts returns the `Uint` and every caller narrows it into
    /// its `Uint32`/`int` pix; the value is below `r.o.max` (at most 2^27).
    ///
    /// Port of erts/emulator/beam/erl_ptab.h:301 (erts_ptab_data2pix), OTP-29.1.1.
    #[inline]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "erts erl_ptab.c erts_ptab_new_element/erts_ptab_test_next_id narrow the Uint pix into Uint32"
    )]
    pub const fn data2pix(&self, data: u64) -> u32 {
        (((data & self.pix_cl_mask) << self.pix_cl_shift)
            + ((data >> self.pix_cli_shift) & self.pix_cli_mask)) as u32
    }

    /// Permuted data stored in the tagged word.
    ///
    /// Port of erts/emulator/beam/erl_ptab.h:311 (erts_ptab_data2pixdata), OTP-29.1.1.
    #[inline]
    pub const fn data2pixdata(&self, data: u64) -> u64 {
        (data & !self.pix_mask) | self.data2pix(data) as u64
    }

    /// Identifier data of a tagged word's payload.
    ///
    /// Port of erts/emulator/beam/erl_ptab.h:288 (erts_ptab_pixdata2data), OTP-29.1.1.
    #[inline]
    pub const fn pixdata2data(&self, pixdata: u64) -> u64 {
        (pixdata & !self.pix_mask)
            | ((pixdata >> self.pix_cl_shift) & self.pix_cl_mask)
            | ((pixdata & self.pix_cli_mask) << self.pix_cli_shift)
    }

    /// Table index of a tagged word's payload: `erts_ptab_id2pix` returns it as `int`.
    ///
    /// Port of erts/emulator/beam/erl_ptab.h (erts_ptab_pixdata2pix, erts_ptab_id2pix),
    /// OTP-29.1.1.
    #[inline]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "erts erl_ptab.h erts_ptab_id2pix casts the Uint pix to int"
    )]
    pub const fn pixdata2pix(&self, pixdata: u64) -> u32 {
        (pixdata & self.pix_mask) as u32
    }

    /// Index into the free identifier ring for a ring position: erts' spread of consecutive
    /// positions over cache lines, within a block instead of the whole ring.
    ///
    /// Port of erts/emulator/beam/erl_ptab.c:338 (ix_to_free_id_data_ix), OTP-29.1.1.
    #[inline]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "erts erl_ptab.c ix_to_free_id_data_ix narrows the Uint result into Uint32 dix"
    )]
    const fn ix_to_free_id_data_ix(&self, ix: u32) -> u32 {
        let ix = ix as u64;
        ((ix & self.dix_block_mask)
            + ((ix & self.dix_cl_mask) << self.dix_cl_shift)
            + ((ix >> self.dix_cli_shift) & self.dix_cli_mask)) as u32
    }

    /// `&ptab->r.o.free_id_data[ix_to_free_id_data_ix(ptab, ix)]`, of a block that is open.
    #[inline]
    fn free_id_word(&self, ix: u32) -> &AtomicU64 {
        self.free_id_data(self.ix_to_free_id_data_ix(ix))
    }

    /// Whether the table has no ring (`+P legacy`, `+Q legacy`).
    fn is_legacy(&self) -> bool {
        self.free_id_data.is_null()
    }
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

/// `ERTS_PTAB_LastData2EtermData`.
// Port of erts/emulator/beam/erl_ptab.c (ERTS_PTAB_LastData2EtermData), OTP-29.1.1.
const fn last_data2eterm_data(ld: u64) -> u64 {
    ld & PTAB_ID_DATA_MASK
}

/// A table element deleted while a list BIF invocation is in progress: the fields
/// `save_deleted_element` copies into its `ErtsPTabDeletedElement`.
#[derive(Clone, Copy, Debug)]
pub struct PtabListDeleted {
    /// Table index the element occupied.
    pub index: u32,
    /// Its identifier (`common.id`).
    pub id: Term,
    /// Table interval when this incarnation was inserted (`common.started_interval`).
    pub started_interval: u64,
    /// Table interval when it was deleted.
    pub deleted_interval: u64,
}

/// `ptab->list`: `union { ErtsPTabListData data; char algn[...]; }`, on lines of its own.
pub struct ErtsPTabList {
    /// `list.data`.
    pub data: PtabListData,
}

/// `ptab->vola`: `union { ErtsPTabVolatileData tile; char algn[...]; }`.
pub struct ErtsPTabVola {
    /// `vola.tile`.
    pub tile: ErtsPTabVolatileData,
}

/// `ptab->r`: `union { ErtsPTabReadOnlyData o; char algn[...]; }`.
pub struct ErtsPTabR {
    /// `r.o`.
    pub o: ErtsPTabReadOnlyData,
}

/// `ErtsPTab`: `list.data`, the rwmtx that orders table-wide scans, `test_next_id` and element
/// insert/delete against each other (every insert and delete takes it as a reader); `vola.tile`,
/// the count and free identifier ring cursors; and `r.o`, the element array, the ring and the
/// geometry.
// Port of erts/emulator/beam/erl_ptab.h (ErtsPTab), OTP-29.1.1.
#[repr(C)]
pub struct ErtsPTab {
    /// `ptab->list`.
    pub list: ErtsCacheAligned<ErtsPTabList>,
    /// `ptab->vola`.
    pub vola: ErtsCacheAligned<ErtsPTabVola>,
    /// `ptab->r`.
    pub r: ErtsCacheAligned<ErtsPTabR>,
    /// What is known of the parts not in use.
    pub unused: ErtsPTabUnused,
}

impl ErtsPTab {
    /// `ptab->list.data`.
    pub fn list(&self) -> &PtabListData {
        &self.list.data
    }

    /// `erts_ptab_count(ptab)`.
    // Port of erts/emulator/beam/erl_ptab.h:273 (erts_ptab_count), OTP-29.1.1.
    pub fn erts_ptab_count(&self) -> usize {
        let mut max = self.r.o.max;
        let mut res = self.vola.tile.count.load(Ordering::Relaxed);
        if max == PTAB_MAX_SIZE {
            max -= 1;
            res -= 1;
        }
        res.min(max) as usize
    }

    /// `erts_ptab_max(ptab)`: a full-size table hands out one identifier fewer than its size.
    // Port of erts/emulator/beam/erl_ptab.h:266 (erts_ptab_max), OTP-29.1.1.
    pub fn erts_ptab_max(&self) -> u32 {
        let max = self.r.o.max;
        if max == PTAB_MAX_SIZE { max - 1 } else { max }
    }

    /// `erts_ptab_mem_size(ptab)`: the slot array (`max * sizeof(erts_atomic_t)`) plus, when
    /// non-legacy, one `erts_atomic32_t` per table index (although erts stores the ring in
    /// word-sized `erts_atomic_t` entries).
    // Port of erts/emulator/beam/erl_ptab.c:349 (erts_ptab_mem_size), OTP-29.1.1.
    pub fn erts_ptab_mem_size(&self) -> u64 {
        let max = u64::from(self.r.o.max);
        let mut size = max * size_of::<AtomicPtr<()>>() as u64;
        if !self.r.o.free_id_data.is_null() {
            size += max * size_of::<AtomicU32>() as u64;
        }
        size
    }

    /// `erts_ptab_id2pix(ptab, id)`: the table index of a local pid or port word.
    // Port of erts/emulator/beam/erl_ptab.h (erts_ptab_id2pix), OTP-29.1.1.
    #[inline(always)]
    pub fn erts_ptab_id2pix(&self, id: Term) -> u32 {
        self.r.o.pixdata2pix(id.tagged_word() >> 4)
    }

    /// `erts_ptab_id2data(ptab, id)`: the identifier data of a local pid or port word.
    // Port of erts/emulator/beam/erl_ptab.h (erts_ptab_id2data), OTP-29.1.1.
    #[inline]
    pub fn erts_ptab_id2data(&self, id: Term) -> u64 {
        self.r.o.pixdata2data(id.tagged_word() >> 4)
    }

    /// Move the table interval past `ic`, so an element created later never shares it.
    // Port of erts/emulator/beam/utils.c:3324 (ensure_later_interval_nob), OTP-29.1.1.
    pub fn ensure_later_interval_nob(&self, ic: u64) -> u64 {
        let interval = self.list.data.interval();
        let curr = interval.load(Ordering::Relaxed);
        if curr > ic {
            return curr;
        }
        interval.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// `(common.id, common.started_interval)` of every element in slots `first..limit`, with
    /// `list.data.rwmtx` write-locked by the caller, which excludes element deletion.
    // Port of erts/emulator/beam/erl_ptab.c:888 (ptab_list_bif_engine), OTP-29.1.1.
    pub fn scan_ptab_list_locked(&self, first: u32, limit: u32, mut f: impl FnMut(Term, u64)) {
        let tab = self.r.o.tab();
        let limit = (limit as usize).min(tab.len());
        for slot in tab.get(first as usize..limit).unwrap_or_default() {
            with_element_common(slot, self.r.o.invalid_element(), |common| {
                if let Some(common) = common {
                    f(common.id(), common.started_interval());
                }
            });
        }
    }

    /// Remove the element of `id`, saving it for a running list BIF as erts does.
    // Port of erts/emulator/beam/erl_ptab.c:675 (erts_ptab_delete_element), OTP-29.1.1.
    pub fn erts_ptab_delete_element(&self, id: Term) {
        let pix = self.erts_ptab_id2pix(id);
        let list = self.list.data.read();
        // `maybe_save = ptab->list.data.deleted.end != NULL`.
        if list.has_deleted_end() {
            drop(list);
            let mut list = self.list.data.write();
            // The list may have emptied between the two locks: erts re-tests `deleted.end`.
            let save = list.has_deleted_end();
            self.delete_element_locked(id, pix, save.then_some(&mut list));
        } else {
            self.delete_element_locked(id, pix, None);
        }
    }

    fn delete_element_locked(&self, id: Term, pix: u32, log: Option<&mut PtabListWrite<'_>>) {
        let slot = self.erts_ptab_pix2intptr(pix);
        let started_interval = log.as_ref().and_then(|_| {
            with_element_common(slot, self.r.o.invalid_element(), |common| {
                common.map(|c| c.started_interval())
            })
        });
        // `erts_atomic_set_relb(&ptab->r.o.tab[pix], ERTS_AINT_NULL)`.
        slot.store(std::ptr::null_mut(), Ordering::Release);
        if !self.r.o.free_id_data.is_null() {
            let max = u64::from(self.r.o.max);
            // Next data for this slot...
            let mut data = self.erts_ptab_id2data(id);
            data = (data + max) & PTAB_ID_DATA_MASK;
            if data == self.r.o.invalid_data {
                data = (data + max) & PTAB_ID_DATA_MASK;
            }
            debug_assert_eq!(pix, self.r.o.data2pix(data));
            loop {
                let ix = self
                    .vola
                    .tile
                    .fid_ix
                    .fetch_add(1, Ordering::Release)
                    .wrapping_add(1);
                // A block that is not open holds an identifier at every position.
                if self.ring_is_open(ix)
                    && self
                        .r
                        .o
                        .free_id_word(ix)
                        .compare_exchange(
                            self.r.o.invalid_data,
                            data,
                            // Whoever takes the identifier fills the slot emptied above.
                            Ordering::Release,
                            Ordering::Relaxed,
                        )
                        .is_ok()
                {
                    break;
                }
            }
        }
        debug_assert!(self.vola.tile.count.load(Ordering::Relaxed) > 0);
        self.vola.tile.count.fetch_sub(1, Ordering::Release);
        if let (Some(started_interval), Some(log)) = (started_interval, log) {
            // save_deleted_element: stamped with the current interval; only the list BIF
            // steps it, never a delete.
            log.save_deleted_element(PtabListDeleted {
                index: pix,
                id,
                started_interval,
                deleted_interval: self.list.data.interval().load(Ordering::Acquire),
            });
        }
    }

    /// Inspect, or with `set` restart the identifier allocation after `next`, returning the
    /// data the next element gets, or -1 when a legacy table is full.
    // Port of erts/emulator/beam/erl_ptab.c:1356 (erts_ptab_test_next_id), OTP-29.1.1.
    pub fn erts_ptab_test_next_id(&self, set: bool, next: u64) -> i64 {
        let mut rwlock = self.list.data.write();
        let o = &self.r.o;
        let tile = &self.vola.tile;
        if !o.free_id_data.is_null() {
            if set {
                self.open_ring(&mut rwlock);
                let max_ix = o.max - 1;
                let mut num = next;
                let mut id_ix = tile.aid_ix.load(Ordering::Relaxed);
                for _ in 0..=max_ix {
                    num = num.wrapping_add(1) & PTAB_ID_DATA_MASK;
                    if num == o.invalid_data {
                        num = (num + u64::from(o.max)) & PTAB_ID_DATA_MASK;
                    }
                    let pix = o.data2pix(num);
                    if self
                        .erts_ptab_pix2intptr(pix)
                        .load(Ordering::Relaxed)
                        .is_null()
                    {
                        id_ix = id_ix.wrapping_add(1);
                        o.free_id_word(id_ix).store(num, Ordering::Relaxed);
                    }
                }
                tile.fid_ix.store(id_ix, Ordering::Relaxed);
                // Write invalid_data in rest of free_id_data[]:
                let stop_id_ix = tile.aid_ix.load(Ordering::Relaxed).wrapping_add(1) & max_ix;
                loop {
                    id_ix = id_ix.wrapping_add(1) & max_ix;
                    if id_ix == stop_id_ix {
                        break;
                    }
                    o.free_id_word(id_ix)
                        .store(o.invalid_data, Ordering::Relaxed);
                }
            }
            let id_ix = tile.aid_ix.load(Ordering::Relaxed).wrapping_add(1);
            self.open_ring_block(id_ix, &mut rwlock);
            i64::try_from(o.free_id_word(id_ix).load(Ordering::Relaxed))
                .expect("identifier data fits in 60 bits")
        } else {
            // Deprecated legacy algorithm...
            let mut ld = if set {
                let mut ld = next;
                if o.invalid_data == last_data2eterm_data(ld) {
                    ld = ld.wrapping_add(u64::from(o.max));
                }
                tile.last_data.store(ld, Ordering::Release);
                ld
            } else {
                tile.last_data.load(Ordering::Relaxed)
            };
            // `pix = (int) (ld % ptab->r.o.max)`.
            #[expect(
                clippy::cast_possible_truncation,
                reason = "erts erl_ptab.c erts_ptab_test_next_id casts ld % r.o.max to int"
            )]
            let ld2pix = |ld: u64| (ld % u64::from(o.max)) as u32;
            let mut first_pix = None;
            loop {
                ld = ld.wrapping_add(1);
                let pix = ld2pix(ld);
                match first_pix {
                    None => first_pix = Some(pix),
                    Some(first) if first == pix => break -1,
                    Some(_) => {}
                }
                if self
                    .erts_ptab_pix2intptr(pix)
                    .load(Ordering::Relaxed)
                    .is_null()
                {
                    let mut data = last_data2eterm_data(ld);
                    if o.invalid_data == data {
                        ld = ld.wrapping_add(u64::from(o.max));
                        data = last_data2eterm_data(ld);
                    }
                    break i64::try_from(data).expect("identifier data fits in 60 bits");
                }
            }
        }
    }

    /// The legacy slot reservation of `erts_ptab_new_element`: from `last_data`, the first
    /// free slot taken by a cmpxchg to `invalid_element`; the identifier data of that slot, and
    /// `last_data` moved forward to it. `None` after `rlocked` misses (the caller restarts
    /// under the write lock with no limit).
    // Port of erts/emulator/beam/erl_ptab.c:567-617 (erts_ptab_new_element, legacy branch),
    // OTP-29.1.1.
    fn reserve_legacy_slot(&self, mut rlocked: Option<u32>) -> Option<u64> {
        let o = &self.r.o;
        let tile = &self.vola.tile;
        let mut ld = tile.last_data.load(Ordering::Acquire);
        // Reserve slot
        loop {
            ld = ld.wrapping_add(1);
            let pix = o.data2pix(last_data2eterm_data(ld));
            let slot = self.erts_ptab_pix2intptr(pix);
            if slot.load(Ordering::Relaxed).is_null()
                && slot
                    .compare_exchange(
                        std::ptr::null_mut(),
                        o.invalid_element(),
                        Ordering::Release,
                        Ordering::Relaxed,
                    )
                    .is_ok()
            {
                break;
            }
            if let Some(rlocked) = &mut rlocked {
                *rlocked -= 1;
                if *rlocked == 0 {
                    return None;
                }
            }
        }
        let mut data = last_data2eterm_data(ld);
        if data == o.invalid_data {
            // Do not use invalid data; fix it...
            ld = ld.wrapping_add(u64::from(o.max));
            data = last_data2eterm_data(ld);
        }
        let mut exp_ld = tile.last_data.load(Ordering::Relaxed);
        // Move last data forward
        while !last_data_before(ld, exp_ld) {
            match tile
                .last_data
                .compare_exchange(exp_ld, ld, Ordering::Release, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(act_ld) => exp_ld = act_ld,
            }
        }
        Some(data)
    }
}

erts_cache_aligned! {
    /// `ErtsPTab erts_proc`: the process table, filled by `erts_init_process`.
    // Port of erts/emulator/beam/erl_process.c (ErtsPTab erts_proc) and
    // erl_node_container_utils.h (`extern ErtsPTab erts_proc`), OTP-29.1.1.
    pub static ERTS_PROC: ErtsPTabStatic = ErtsPTabStatic::new();
}

erts_cache_aligned! {
    /// `ErtsPTab erts_port`: the port table, filled by `erts_init_io`.
    // Port of erts/emulator/beam/io.c (ErtsPTab erts_port) and erl_node_container_utils.h
    // (`extern ErtsPTab erts_port`), OTP-29.1.1.
    pub static ERTS_PORT: ErtsPTabStatic = ErtsPTabStatic::new();
}
