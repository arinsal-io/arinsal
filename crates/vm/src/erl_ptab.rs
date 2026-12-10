//! `ErtsPTab`: the one table type of `erts_proc` and `erts_port`.
// Port of erts/emulator/beam/erl_ptab.h (ErtsPTab) and erl_ptab.c (erts_ptab_init_table,
// erts_ptab_delete_element, erts_ptab_list element walk, erts_ptab_test_next_id,
// erts_ptab_mem_size, erts_ptab_count), OTP-29.1.1.

use crate::erl_process::raw::{PtabListData, PtabListDeleted};
use arinsal_term::Term;
use arinsal_term::ptab::{ErtsPTabElementCommon, PtabIdRing};
use std::sync::atomic::{AtomicPtr, Ordering};

pub(crate) mod raw;

/// An element slot and identifier reserved by [`ErtsPTab::erts_ptab_new_element`].
pub(crate) struct ErtsPTabReservation<'a> {
    /// `ptab->list.data.rwmtx`, read-locked by `erts_ptab_new_element`.
    _read: Option<crate::erl_process::raw::PtabListRead<'a>>,
    /// `ptab->list.data.rwmtx`, write-locked after the legacy slot search missed too often.
    _write: Option<crate::erl_process::raw::PtabListWrite<'a>>,
    /// The identifier data `init_ptab_el` receives.
    pub(crate) data: u64,
    /// `erts_ptab_data2pix(ptab, data)`.
    pub(crate) pix: u32,
    /// `ptab_el->u.alive.started_interval`, read when the count was reserved.
    pub(crate) started_interval: u64,
}

impl ErtsPTabReservation<'_> {
    /// The part of `erts_ptab_new_element` after `init_ptab_el` wrote the identifier:
    /// `ptab_el->u.alive.started_interval` and `refc = 1`, the table's reference.
    // Port of erts/emulator/beam/erl_ptab.c:500 (erts_ptab_new_element), OTP-29.1.1.
    pub(crate) fn init_common(&self, common: &ErtsPTabElementCommon) {
        common
            .started_interval_word()
            .store(self.started_interval, Ordering::Relaxed);
        common.refc.store(1, Ordering::Relaxed);
    }

    /// The tail of `erts_ptab_new_element`: move the element into the reserved slot
    /// (`erts_atomic_set_relb(&ptab->r.o.tab[pix], ptab_el)`); the list lock drops with the
    /// reservation.
    // Port of erts/emulator/beam/erl_ptab.c:500 (erts_ptab_new_element), OTP-29.1.1.
    pub(crate) fn publish(self, ptab: &ErtsPTab, element: *mut ()) {
        let slot = ptab.slot(self.pix).expect("reserved table index");
        debug_assert_eq!(
            slot.load(Ordering::Relaxed),
            if ptab.ids.is_legacy() {
                arinsal_term::ptab::PTAB_INVALID_SLOT
            } else {
                std::ptr::null_mut()
            }
        );
        slot.store(element, Ordering::Release);
    }
}

/// `ErtsPTab`: the element array with its free identifier ring and `list.data`, the rwmtx that
/// orders table-wide scans, `test_next_id` and element insert/delete against each other (every
/// insert and delete takes it as a reader).
#[repr(align(64))]
pub(crate) struct ErtsPTab {
    /// `ptab->list.data`.
    pub(crate) list: PtabListData,
    /// `ptab->r.o.tab` and `ptab->r.o.free_id_data` share one aligned allocation.
    pub(crate) ids: PtabIdRing,
    /// `ptab->r.o.tab`: the base of the element pointer array, owned by `ids`.
    pub(crate) tab: usize,
    /// `ptab->r.o.pix_mask`.
    pub(crate) pix_mask: usize,
}

impl ErtsPTab {
    // Port of erts/emulator/beam/erl_ptab.c:359 (erts_ptab_init_table), OTP-29.1.1.
    pub(crate) fn erts_ptab_init_table(ids: PtabIdRing) -> Self {
        let tab = ids
            .process_slot(0)
            .expect("table has at least one slot")
            .as_ptr() as usize;
        Self {
            list: PtabListData::new(),
            pix_mask: ids.layout().max() as usize - 1,
            tab,
            ids,
        }
    }

    /// `ptab->list.data`.
    pub(crate) fn list(&self) -> &PtabListData {
        &self.list
    }

    /// `erts_ptab_count(ptab)`.
    pub(crate) fn erts_ptab_count(&self) -> usize {
        self.ids.count()
    }

    /// `erts_ptab_max(ptab)`.
    pub(crate) fn erts_ptab_max(&self) -> u32 {
        self.ids.layout().max()
    }

    /// `erts_ptab_mem_size(ptab)`.
    // Port of erts/emulator/beam/erl_ptab.c:349 (erts_ptab_mem_size), OTP-29.1.1.
    pub(crate) fn erts_ptab_mem_size(&self) -> u64 {
        self.ids.mem_size() as u64
    }

    /// `erts_ptab_pixdata2pix(ptab, pixdata)`.
    // Port of erts/emulator/beam/erl_ptab.h (erts_ptab_pixdata2pix), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn erts_ptab_pixdata2pix(&self, pixdata: u64) -> u32 {
        (pixdata as usize & self.pix_mask) as u32
    }

    /// `erts_ptab_id2pix(ptab, id)`: the table index of a local pid or port word.
    // Port of erts/emulator/beam/erl_ptab.h (erts_ptab_id2pix), OTP-29.1.1.
    #[inline(always)]
    pub(crate) fn erts_ptab_id2pix(&self, id: Term) -> u32 {
        self.erts_ptab_pixdata2pix(id.tagged_word() >> 4)
    }

    /// `&ptab->r.o.tab[pix]`.
    pub(crate) fn slot(&self, pix: u32) -> Option<&AtomicPtr<()>> {
        self.ids.process_slot(pix)
    }

    /// Whether `ptab->r.o.tab[pix]` holds an element.
    pub(crate) fn slot_occupied(&self, pix: u32) -> bool {
        self.slot(pix)
            .is_some_and(|slot| !slot.load(Ordering::Acquire).is_null())
    }

    /// `(common.id, common.started_interval)` of every element in slots `first..limit`, with
    /// `list.data.rwmtx` write-locked by the caller, which excludes element deletion.
    // Port of erts/emulator/beam/erl_ptab.c:888 (ptab_list_bif_engine), OTP-29.1.1.
    pub(crate) fn scan_ptab_list_locked(
        &self,
        first: u32,
        limit: u32,
        mut f: impl FnMut(Term, u64),
    ) {
        for pix in first..limit.min(self.erts_ptab_max()) {
            let Some(slot) = self.slot(pix) else { break };
            raw::with_element_common(slot, |common| {
                if let Some(common) = common {
                    f(common.id(), common.started_interval());
                }
            });
        }
    }

    /// The first half of `erts_ptab_new_element`, shared by `erts_proc` and `erts_port`:
    /// reserve a count and an identifier under `list.data.rwmtx`, which stays held (read, or
    /// write after the legacy slot search missed too often) until
    /// [`ErtsPTabReservation::publish`] stores the element in its slot. `None` when the table
    /// is full.
    // Port of erts/emulator/beam/erl_ptab.c:500 (erts_ptab_new_element), OTP-29.1.1.
    pub(crate) fn erts_ptab_new_element(&self) -> Option<ErtsPTabReservation<'_>> {
        const ERTS_PTAB_NEW_MAX_RESERVE_FAIL: u32 = 1000;
        let list = self.list.read();
        if !self.ids.reserve_count() {
            return None;
        }
        let started_interval = self.list.interval().load(Ordering::Relaxed);
        let data = if !self.ids.is_legacy() {
            self.ids.next_free_id()
        } else if let Some(data) = self
            .ids
            .reserve_legacy_slot(Some(ERTS_PTAB_NEW_MAX_RESERVE_FAIL))
        {
            data
        } else {
            drop(list);
            let list = self.list.write();
            let started_interval = self.list.interval().load(Ordering::Relaxed);
            let data = self
                .ids
                .reserve_legacy_slot(None)
                .expect("an unlimited legacy slot search finds a slot");
            return Some(ErtsPTabReservation {
                _read: None,
                _write: Some(list),
                data,
                pix: self.ids.layout().data2pix(data),
                started_interval,
            });
        };
        Some(ErtsPTabReservation {
            _read: Some(list),
            _write: None,
            data,
            pix: self.ids.layout().data2pix(data),
            started_interval,
        })
    }

    /// Remove the element of `id`, saving it for a running list BIF as erts does.
    // Port of erts/emulator/beam/erl_ptab.c:675 (erts_ptab_delete_element), OTP-29.1.1.
    pub(crate) fn erts_ptab_delete_element(&self, id: Term) {
        let pix = self.erts_ptab_id2pix(id);
        let list = self.list.read();
        // `maybe_save = ptab->list.data.deleted.end != NULL`.
        if list.has_deleted_end() {
            drop(list);
            let mut list = self.list.write();
            // The list may have emptied between the two locks: erts re-tests `deleted.end`.
            let save = list.has_deleted_end();
            self.delete_element_locked(id, pix, save.then_some(&mut list));
        } else {
            self.delete_element_locked(id, pix, None);
        }
    }

    fn delete_element_locked(
        &self,
        id: Term,
        pix: u32,
        log: Option<&mut crate::erl_process::raw::PtabListWrite<'_>>,
    ) {
        let slot = self.slot(pix).expect("table index");
        let started_interval = log.as_ref().and_then(|_| {
            raw::with_element_common(slot, |common| common.map(|c| c.started_interval()))
        });
        // `erts_atomic_set_relb(&ptab->r.o.tab[pix], ERTS_AINT_NULL)`: a plain release store.
        slot.store(std::ptr::null_mut(), Ordering::Release);
        if let (Some(started_interval), Some(log)) = (started_interval, log) {
            // save_deleted_element: stamped with the current interval; only the list BIF
            // steps it, never a delete.
            log.save_deleted_element(PtabListDeleted {
                index: pix,
                id,
                started_interval,
                deleted_interval: self.list.interval().load(Ordering::Acquire),
            });
        }
        self.ids
            .release(self.ids.layout().pixdata2data(id.tagged_word() >> 4));
    }

    /// Inspect or set the next free identifier data.
    // Port of erts/emulator/beam/erl_ptab.c:1356 (erts_ptab_test_next_id), OTP-29.1.1.
    pub(crate) fn erts_ptab_test_next_id(&self, set: bool, next: u64) -> u64 {
        let _exclusive = self.list.write();
        if self.ids.is_legacy() {
            self.ids.test_next_legacy_id(set, next) as u64
        } else {
            self.ids
                .test_next_id(set, next, |pix| self.slot_occupied(pix))
        }
    }
}
