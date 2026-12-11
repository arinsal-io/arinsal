//! Port of erts/emulator/beam/erl_process.c (proclist_create, erts_resume_processes).

use super::{ErtsProcListEntry, Pid, PortProcListEntry, ProcListP, ProcPtr, ProcRef, Process};
use std::ptr::NonNull;

impl ProcListP for ProcPtr {
    fn into_proc_ref(self) -> ProcRef {
        // SAFETY: consuming u.p takes back the process reference transferred to this element.
        unsafe { ProcRef::from_raw(self.into_raw().as_ptr()) }
    }

    fn is(&self, p: &Process) -> bool {
        std::ptr::eq(self.as_ptr().cast_const().cast(), p)
    }

    fn pid(&self) -> Pid {
        // SAFETY: the element holds a table-independent process reference for this borrow.
        unsafe { ProcRef::with_borrowed(self.as_ptr(), |p| p.pid()) }
    }
}

/// Hand an element to `prt->suspended`, transferring the reference held in `u.p`.
// Port of erts/emulator/beam/io.c (erts_save_suspend_process_on_port), OTP-29.1.1.
pub fn erts_proclist_to_port(plp: ErtsProcListEntry) -> PortProcListEntry {
    plp.map_p(|p| {
        let process = NonNull::new(p.into_raw()).expect("process address");
        // SAFETY: into_raw transfers this counted process reference to the port list.
        unsafe { ProcPtr::new(process) }
    })
}
