//! Raw thread-specific slot of `erts_sched_data_key`.
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_data), OTP-29.1.1.

use crate::ErtsSchedulerData;
use std::cell::Cell;
use std::sync::atomic::Ordering;

// erts_tsd_get(erts_sched_data_key): the `ErtsSchedulerData *` of the calling scheduler
// thread, NULL elsewhere.
type Slot = *const ErtsSchedulerData;

thread_local! {
    static SCHED_DATA: Cell<Slot> = const { Cell::new(std::ptr::null()) };
}

/// The scheduler data that was bound before the current binding.
pub struct Previous(Slot);

/// Bind this thread's scheduler data.
///
/// # Safety
/// The data must stay live on this thread until the previous binding is restored.
/// `data` is the first field of the full scheduler data of the binding runtime.
pub unsafe fn set(data: *const ErtsSchedulerData) -> Previous {
    Previous(SCHED_DATA.with(|key| key.replace(data)))
}

/// Restore the previous binding on this thread.
///
/// # Safety
/// Restore the binding on the thread that set it, in reverse binding order.
pub unsafe fn restore(previous: &Previous) {
    SCHED_DATA.with(|key| key.set(previous.0));
}

/// `erts_tsd_get(erts_sched_data_key)`: the bound scheduler data address, or null.
#[inline]
pub fn data() -> *const ErtsSchedulerData {
    SCHED_DATA.with(Cell::get)
}

/// Read the calling thread's scheduler data, if it is a scheduler.
#[inline]
pub fn with_head<R>(f: impl for<'a> FnOnce(&'a ErtsSchedulerData) -> R) -> Option<R> {
    let data = SCHED_DATA.with(Cell::get);
    // SAFETY: Each TLS binding names live scheduler data on its own thread. The callback
    // runs synchronously and cannot retain the reference.
    unsafe { data.as_ref() }.map(f)
}

/// Read the calling scheduler's allocation origin `(id_atom_index, term)` for `set_alloc_tag`.
///
/// Attribution priority matches `erl_alloc_util.c:817-848` (`set_alloc_tag`):
/// 1. Default `(default_id, 0)` (`am_system`, `THE_NON_VALUE`).
/// 2. If `esdp->current_nif` is set and its module is loaded, `id = mod->module`.
/// 3. If `esdp->current_port` is set (takes precedence over `current_process` during immediate
///    driver calls), `id = p->drv_ptr->name_atom` and `term = p->common.id`.
/// 4. Else if `esdp->current_process` is set, `term = make_cp(p->i)` when `code_atags` else
///    `p->common.id`.
// Port of erts/emulator/beam/erl_alloc_util.c:817-848 (`set_alloc_tag`), OTP-29.1.1.
#[inline(always)]
pub fn current_alloc_origin(code_atags: bool, default_id: u32) -> (u32, u64) {
    let mut id = default_id;
    let mut term = 0u64;
    let esdp_ptr = SCHED_DATA.with(Cell::get);
    if !esdp_ptr.is_null() {
        // SAFETY: `SCHED_DATA` names this thread's live `ErtsSchedulerData`. Each non-null
        // `current_nif` / `current_port` / `current_process` pointer is set on this scheduler
        // thread only while the pointed-to `ErlNifEnv`/`ErtsModuleNif`, `Port`/`erts_driver_t`,
        // or `Process` (whose `NativeAbi` prefix begins at offset 0, verified in `arinsal_term`)
        // is live, and cleared before it can be freed or moved.
        unsafe {
            let esdp = &*esdp_ptr;
            let current_nif = esdp.current_nif.get();
            if !current_nif.is_null() {
                let mod_nif = (*current_nif).mod_nif;
                if !mod_nif.is_null() {
                    let mod_atom = (*mod_nif).module_atom.load(Ordering::Relaxed);
                    if mod_atom != crate::ERTS_NIF_MOD_UNLOADED {
                        id = mod_atom;
                    }
                }
            }
            let current_port = esdp.current_port.get();
            if !current_port.is_null() {
                let port = &*current_port;
                id = (*port.drv_ptr).name_atom;
                term = port.id.load(Ordering::Relaxed);
            } else {
                let current_process = esdp.current_process.get();
                if !current_process.is_null() {
                    term = if code_atags {
                        current_process
                            .cast::<u8>()
                            .add(crate::ERTS_PROCESS_I_OFFSET)
                            .cast::<usize>()
                            .read() as u64
                    } else {
                        current_process
                            .cast::<u8>()
                            .add(crate::ERTS_PROCESS_ID_OFFSET)
                            .cast::<u64>()
                            .read()
                    };
                }
            }
        }
    }
    (id, term)
}
