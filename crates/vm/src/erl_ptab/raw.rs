//! Raw element access of `ErtsPTab`.
// Port of erts/emulator/beam/erl_ptab.h (erts_ptab_pix2intptr_ddrb, ErtsPTabElementCommon),
// OTP-29.1.1.

use arinsal_term::Term;
use arinsal_term::ptab::ErtsPTabElementCommon;
use std::cell::UnsafeCell;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicPtr, Ordering};

use super::ErtsPTab;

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
    pub(crate) unsafe fn erts_ptab_new_element(
        &self,
        ptab_el: *mut ErtsPTabElementCommon,
        init_ptab_el: impl FnOnce(u64),
    ) -> bool {
        const ERTS_PTAB_NEW_MAX_RESERVE_FAIL: u32 = 1000;
        let list = self.list.read();
        if !self.ids.reserve_count() {
            return false;
        }
        let started_interval = self.list.interval().load(Ordering::Relaxed);
        // SAFETY: the caller's contract: the element is unpublished and ours.
        unsafe { ErtsPTabElementCommon::init_started_interval(ptab_el, started_interval) };
        let (data, _read, _write) = if !self.ids.is_legacy() {
            (self.ids.next_free_id(), Some(list), None)
        } else if let Some(data) = self
            .ids
            .reserve_legacy_slot(Some(ERTS_PTAB_NEW_MAX_RESERVE_FAIL))
        {
            (data, Some(list), None)
        } else {
            drop(list);
            let list = self.list.write();
            let started_interval = self.list.interval().load(Ordering::Relaxed);
            // SAFETY: the element remains ours while the legacy slot search restarts.
            unsafe { ErtsPTabElementCommon::init_started_interval(ptab_el, started_interval) };
            let data = self
                .ids
                .reserve_legacy_slot(None)
                .expect("an unlimited legacy slot search finds a slot");
            (data, None, Some(list))
        };
        init_ptab_el(data);
        // SAFETY: the element remains unpublished until the slot store below.
        unsafe { ErtsPTabElementCommon::init_refc(ptab_el) };
        let slot = self
            .slot(self.ids.layout().data2pix(data))
            .expect("reserved table index");
        debug_assert_eq!(
            slot.load(Ordering::Relaxed),
            if self.ids.is_legacy() {
                self.ids.invalid_element()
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
pub(crate) struct ErtsPTabStatic {
    /// Zero until `erts_ptab_init_table` fills it, as a C global.
    tab: UnsafeCell<MaybeUninit<ErtsPTab>>,
}

// SAFETY: `init` writes `tab` once during single-threaded startup, before any scheduler or
// other thread reads it; afterwards `tab` is never reassigned and `ErtsPTab` synchronizes its
// own mutations.
unsafe impl Sync for ErtsPTabStatic {}

impl ErtsPTabStatic {
    pub(crate) const fn new() -> Self {
        Self {
            tab: UnsafeCell::new(MaybeUninit::zeroed()),
        }
    }

    /// `erts_ptab_init_table(&erts_*, ...)`.
    pub(crate) fn init(&self, tab: ErtsPTab) {
        assert!(!self.initialized(), "table initialized twice");
        // SAFETY: startup is single-threaded and the zeroed table is not initialized, so
        // nothing reads it.
        unsafe { self.tab.get().write(MaybeUninit::new(tab)) };
    }

    /// `erts_ptab_initialized(&erts_*)`: `ptab->r.o.tab != NULL`.
    pub(crate) fn initialized(&self) -> bool {
        // SAFETY: the storage is all zeros or a whole `ErtsPTab`, so reading the `usize` field
        // is valid in both states; `init` runs before any other thread exists.
        unsafe { (&raw const (*self.tab.get().cast::<ErtsPTab>()).tab).read() != 0 }
    }

    /// `&erts_*`.
    #[inline(always)]
    pub(crate) fn get(&self) -> &ErtsPTab {
        debug_assert!(self.initialized());
        // SAFETY: the erts init functions run `init` before any code that names the table.
        unsafe { (*self.tab.get()).assume_init_ref() }
    }
}

/// `ErtsPTabElementCommon` as the table reads it from a slot.
pub(crate) struct ElementCommon<'a>(&'a ErtsPTabElementCommon);

impl ElementCommon<'_> {
    /// `common.id`.
    pub(crate) fn id(&self) -> Term {
        // SAFETY: the table stores only tagged pid and port words in `common.id`.
        unsafe { Term::from_raw_bits(self.0.id.load(Ordering::Relaxed)) }
    }

    /// `common.u.alive.started_interval`.
    pub(crate) fn started_interval(&self) -> u64 {
        self.0.started_interval_word().load(Ordering::Acquire)
    }
}

/// Run `f` on the `ErtsPTabElementCommon` of the element in `slot`, `None` for an empty slot or
/// `invalid_element` (`ptab->r.o.invalid_element`, as `el != invalid_element` in
/// `ptab_list_bif_engine`).
// Port of erts/emulator/beam/erl_ptab.h (erts_ptab_pix2intptr_ddrb) and erl_ptab.c
// (ptab_list_bif_engine), OTP-29.1.1.
pub(crate) fn with_element_common<R>(
    slot: &AtomicPtr<()>,
    invalid_element: *mut (),
    f: impl FnOnce(Option<ElementCommon<'_>>) -> R,
) -> R {
    let element = slot.load(Ordering::Acquire);
    if element.is_null() || element == invalid_element {
        return f(None);
    }
    // SAFETY: a table element is a `Process` or `Port`, whose first words are an
    // `ErtsPTabElementCommon` (asserted against `NativeAbi` in arinsal_term and the first field
    // of `Port`). The caller holds the list lock, delays thread progress, or is the deleting
    // thread, so the element outlives `f`.
    f(Some(ElementCommon(unsafe {
        &*element.cast::<ErtsPTabElementCommon>()
    })))
}

// A table slot holds the address of a `Process`, whose `ErtsPTabElementCommon` is at offset 0.
const _: () = assert!(crate::Process::COMMON_ID_OFFSET == 0);
