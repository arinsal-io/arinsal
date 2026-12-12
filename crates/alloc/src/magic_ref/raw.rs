#![allow(unsafe_code)]

//! Port of erts/emulator/beam/erl_bif_unique.c (`init_magic_ref_tables`, `magic_ref_table`),
//! OTP-29.1.1: the raw memory of the magic reference tables.

use arinsal_thr_progress::InitOnceStatic;
use std::cell::UnsafeCell;
use std::pin::Pin;
use std::ptr::NonNull;

use super::MreftFunctions;
use crate::ethread::{ErtsRwMtx, EthrRwMutexReadGuard, EthrRwMutexWriteGuard};
use crate::hash::{Hash, HashBucket};
use crate::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf};

/// `ErtsNSchedMagicRefTableEntry`: an entry of the table of one scheduler.
#[repr(C)]
pub(super) struct ErtsNSchedMagicRefTableEntry {
    pub(super) hash: HashBucket,
    pub(super) mb: usize,
    pub(super) value: u64,
}

/// `sizeof(ErtsNSchedMagicRefTableEntry)`, the `MREF_NSCHED_ENT` fix type size.
pub(crate) const NSCHED_MAGIC_REF_ENTRY_SIZE: usize = size_of::<ErtsNSchedMagicRefTableEntry>();

/// `sizeof(ErtsNSchedPidRefTableEntry)`: `HashBucket hash; Eterm pid; Uint64 value;`
/// (erl_bif_unique.h), the `PREF_NSCHED_ENT` fix type size. OTP-29.1.1 declares the type for
/// `erts_alloc_init` only; no pid reference table allocates it.
pub(crate) const NSCHED_PID_REF_ENTRY_SIZE: usize =
    size_of::<HashBucket>() + size_of::<u64>() + size_of::<u64>();

/// `ErtsMagicRefTableEntry`: an entry of table 0, which tells equal values of different
/// `thr_id`s apart. It starts with the fields of `ErtsNSchedMagicRefTableEntry`.
#[repr(C)]
pub(super) struct ErtsMagicRefTableEntry {
    pub(super) hash: HashBucket,
    pub(super) mb: usize,
    pub(super) value: u64,
    pub(super) thr_id: u32,
}

/// `ErtsAlignedMagicRefTable`: an `ErtsMagicRefTable` (`rwmtx` around `hash`, and the
/// `name` buffer `hash` names) padded to a cache line.
#[repr(C, align(64))]
pub(super) struct ErtsMagicRefTable {
    rwmtx: ErtsRwMtx,
    hash: UnsafeCell<Hash<MreftFunctions>>,
    /// `char name[32]`: "magic_ref_table_%d", NUL terminated.
    name: [u8; 32],
}

// SAFETY: `hash` is read only under `rwmtx` read and written only under `rwmtx` write.
unsafe impl Sync for ErtsMagicRefTable {}

/// `erts_rwmtx_rlock(&tblp->rwmtx)` with the `hash` it protects.
pub(super) struct MagicRefTableRead<'a> {
    pub(super) hash: &'a Hash<MreftFunctions>,
    _lock: EthrRwMutexReadGuard<'a>,
}

/// `erts_rwmtx_rwlock(&tblp->rwmtx)` with the `hash` it protects.
pub(super) struct MagicRefTableWrite<'a> {
    pub(super) hash: &'a mut Hash<MreftFunctions>,
    _lock: EthrRwMutexWriteGuard<'a>,
}

impl ErtsMagicRefTable {
    /// `erts_rwmtx_rlock(&tblp->rwmtx)`.
    pub(super) fn read(&'static self) -> MagicRefTableRead<'static> {
        let lock = Pin::static_ref(&self.rwmtx).read();
        // SAFETY: the read lock excludes every writer of `hash`.
        let hash = unsafe { &*self.hash.get() };
        MagicRefTableRead { hash, _lock: lock }
    }

    /// `erts_rwmtx_rwlock(&tblp->rwmtx)`.
    pub(super) fn write(&'static self) -> MagicRefTableWrite<'static> {
        let lock = Pin::static_ref(&self.rwmtx).write();
        // SAFETY: the write lock excludes every other access to `hash`.
        let hash = unsafe { &mut *self.hash.get() };
        MagicRefTableWrite { hash, _lock: lock }
    }
}

/// `magic_ref_table`: table 0 for numbers made outside a normal scheduler, then one per
/// scheduler, so its length is `erts_no_schedulers + 1`.
static MAGIC_REF_TABLE: InitOnceStatic<&'static [ErtsMagicRefTable]> =
    InitOnceStatic::with_value(&[]);

/// The tables `init_magic_ref_tables` made; empty before it ran.
pub(super) fn tables() -> &'static [ErtsMagicRefTable] {
    MAGIC_REF_TABLE.get()
}

/// `init_magic_ref_tables`: `magic_ref_table = erts_alloc_permanent_cache_aligned(
/// ERTS_ALC_T_MREF_TAB, sizeof(ErtsAlignedMagicRefTable) * (erts_no_schedulers + 1))`, then
/// `hash_init` and `erts_rwmtx_init` of every table.
pub(super) fn init_tables(erts_no_schedulers: usize) {
    let count = erts_no_schedulers + 1;
    let align = align_of::<ErtsMagicRefTable>();
    let size = size_of::<ErtsMagicRefTable>() * count + align - 1;
    let block = erts_alloc_fnf(ErtsAlcType::MREF_TAB, size)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::MREF_TAB, size));
    let base = block.as_ptr();
    let tables = base
        .wrapping_add(base.align_offset(align))
        .cast::<ErtsMagicRefTable>();
    for ix in 0..count {
        // Rounding the base up leaves room for `count` aligned tables.
        let tblp = tables.wrapping_add(ix);
        // `erts_snprintf(&tblp->name[0], sizeof(tblp->name), "magic_ref_table_%d", i)`.
        let mut name = [0_u8; 32];
        let len = {
            use std::io::Write;
            let mut buf = &mut name[..31];
            drop(write!(buf, "magic_ref_table_{ix}"));
            31 - buf.len()
        };
        // SAFETY: the table's fields are written once, in place, before the array is
        // published; the block is permanent, so the name `hash` keeps lives as long as it.
        unsafe {
            (&raw mut (*tblp).name).write(name);
            let name: &'static str = std::str::from_utf8_unchecked(&(&(*tblp).name)[..len]);
            (&raw mut (*tblp).rwmtx).write(ErtsRwMtx::new());
            (&raw mut (*tblp).hash).write(UnsafeCell::new(Hash::init(
                ErtsAlcType::MREF_TAB_BKTS,
                name,
                1,
                if ix == 0 {
                    MreftFunctions::NON_NSCHED
                } else {
                    MreftFunctions::NSCHED
                },
            )));
        }
    }
    // SAFETY: all `count` tables are initialized and never move or free.
    let tables = unsafe { std::slice::from_raw_parts(tables, count) };
    MAGIC_REF_TABLE.init(tables);
}

/// `mreft_alloc`'s block: `erts_alloc(type, sizeof(E))` holding `entry`, which nobody else sees
/// yet.
pub(super) fn alloc_entry<E>(ty: ErtsAlcType, entry: E) -> NonNull<u8> {
    let size = size_of::<E>();
    let tep = erts_alloc_fnf(ty, size).unwrap_or_else(|_| erts_alloc_enomem(ty, size));
    // SAFETY: `tep` is a fresh block of the size of the entry.
    unsafe { tep.cast::<E>().write(entry) };
    tep
}

/// `(ErtsMagicRefTableEntry *) ve` of `non_nsched_mreft_cmp`: an entry of table 0.
// Port of erts/emulator/beam/erl_bif_unique.c (non_nsched_mreft_cmp), OTP-29.1.1.
pub(super) fn magic_ref_table_entry(obj: &ErtsNSchedMagicRefTableEntry) -> &ErtsMagicRefTableEntry {
    const {
        assert!(
            std::mem::offset_of!(ErtsMagicRefTableEntry, mb)
                == std::mem::offset_of!(ErtsNSchedMagicRefTableEntry, mb)
        );
        assert!(
            std::mem::offset_of!(ErtsMagicRefTableEntry, value)
                == std::mem::offset_of!(ErtsNSchedMagicRefTableEntry, value)
        );
    };
    // SAFETY: table 0 holds only `MREF_ENT` blocks of `ErtsMagicRefTableEntry`, whose leading
    // fields are an `ErtsNSchedMagicRefTableEntry`; `hash_get` reached `obj` through the
    // entry's own address.
    unsafe { &*std::ptr::from_ref(obj).cast::<ErtsMagicRefTableEntry>() }
}
