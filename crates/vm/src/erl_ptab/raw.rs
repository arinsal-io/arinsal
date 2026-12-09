//! Raw element access of `ErtsPTab`.
// Port of erts/emulator/beam/erl_ptab.h (erts_ptab_pix2intptr_ddrb, ErtsPTabElementCommon),
// OTP-29.1.1.

use arinsal_term::Term;
use arinsal_term::ptab::{ErtsPTabElementCommon, PTAB_INVALID_SLOT};
use std::sync::atomic::{AtomicPtr, Ordering};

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
        self.0.started_interval.load(Ordering::Acquire)
    }
}

/// Run `f` on the `ErtsPTabElementCommon` of the element in `slot`, `None` for an empty slot or
/// the invalid element.
// Port of erts/emulator/beam/erl_ptab.h (erts_ptab_pix2intptr_ddrb), OTP-29.1.1.
pub(crate) fn with_element_common<R>(
    slot: &AtomicPtr<()>,
    f: impl FnOnce(Option<ElementCommon<'_>>) -> R,
) -> R {
    let element = slot.load(Ordering::Acquire);
    if element.is_null() || element == PTAB_INVALID_SLOT {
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
