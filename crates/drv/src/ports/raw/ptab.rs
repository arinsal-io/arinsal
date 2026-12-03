//! Port of erts/emulator/beam/erl_ptab.c and erl_port.h (erts_port_lookup_raw), OTP-29.1.1.

use arinsal_term::{Term, ptab::PtabLayout};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering};

use crate::{DriverPort, PortRef};

/// One pointer in the process-wide `erts_port` table.
#[derive(Default)]
pub struct PortSlot(AtomicPtr<DriverPort>);

impl PortSlot {
    /// Does this slot currently contain a port?
    pub fn occupied(&self) -> bool {
        !self.0.load(Ordering::Acquire).is_null()
    }

    /// Publish the table's initial reference to a new port.
    ///
    /// # Safety
    ///
    /// The caller holds the ptab write lock; the reference must remain live
    /// through unpublication and the subsequent thread-progress later op.
    pub unsafe fn publish(&self, port: &DriverPort) {
        debug_assert!(!self.occupied());
        self.0
            .store(std::ptr::from_ref(port).cast_mut(), Ordering::Release);
    }

    /// Read the slot while its table reference is protected.
    ///
    /// # Safety
    ///
    /// The caller holds the table list lock or delays thread progress.
    pub unsafe fn with_port<R>(&self, f: impl FnOnce(Option<&DriverPort>) -> R) -> R {
        let ptr = self.0.load(Ordering::Acquire);
        // SAFETY: The caller guarantees that the retained table reference outlives f.
        f(unsafe { ptr.as_ref() })
    }

    /// Unpublish a port. Task cleanup will release the table reference.
    ///
    /// # Safety
    ///
    /// The caller holds the ptab write lock and owns this port's removal.
    pub unsafe fn unpublish(&self, port: &DriverPort) {
        debug_assert_eq!(
            self.0.load(Ordering::Relaxed).cast_const(),
            std::ptr::from_ref(port)
        );
        self.0.store(std::ptr::null_mut(), Ordering::Release);
    }
}

/// Indexed element pointers of `erts_port`.
pub struct PortSlots {
    /// `ptab->r.o.pix_mask`.
    mask: usize,
    /// `ptab->r.o.tab`, allocated once by `erts_ptab_init_table`.
    slots: Box<[PortSlot]>,
}

impl PortSlots {
    /// `erts_ptab_id2pix` for an internal port term.
    pub fn index(&self, id: Term) -> usize {
        (id.tagged_word() >> 4) as usize & self.mask
    }

    /// The physical ptab slots in index order.
    pub fn slots(&self) -> &[PortSlot] {
        &self.slots
    }
}

static ERTS_PORT: OnceLock<PortSlots> = OnceLock::new();

/// Allocate the process-wide port table slots at `erts_init_io`.
pub fn init_port_table(layout: PtabLayout) -> &'static PortSlots {
    ERTS_PORT.get_or_init(|| PortSlots {
        mask: layout.max() as usize - 1,
        slots: (0..layout.max()).map(|_| PortSlot::default()).collect(),
    })
}

// Port of erts/emulator/beam/io.c (deliver_term_check_port), OTP-29.1.1.
pub(crate) fn port_by_id(id: Term) -> Option<PortRef> {
    let table = ERTS_PORT.get()?;
    let _delay = arinsal_thr_progress::erts_thr_progress_unmanaged_delay();
    // SAFETY: Thread progress retains the table reference during the lookup.
    unsafe {
        table.slots[table.index(id)].with_port(|port| {
            let port = port.filter(|port| port.id() == id && port.is_valid())?;
            Some(port.arc())
        })
    }
}
