//! Port of erts/lib_src/pthread/ethread.c and common/ethr_aux.c, OTP-29.1.1.

use crate::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf};
use arinsal_thr_progress::ethread::{
    ethr_late_init_ts_events, ethr_lookup_ts_event__, ethr_ts_event_key_create,
};
use std::pin::Pin;
use std::ptr::NonNull;

#[path = "cond/raw.rs"]
mod cond;
#[path = "thread/raw.rs"]
mod thread;

pub use arinsal_thr_progress::ethread::rwmutex::*;
pub use arinsal_thr_progress::ethread::{
    CACHE_LINE, ETHR_TS_EV_BUSY as BUSY, ETHR_TS_EV_ETHREAD as ETHREAD,
    ETHR_TS_EV_INITED as INITED, ETHR_TS_EV_MAIN_THR as MAIN_THR, ETHR_TS_EV_TMP as TMP,
    EthrMemoryAllocator, EthrMemoryAllocators, EthrMutex, EthrMutexGuard, EthrTsEvent as TsEvent,
    erts_mtx_lock, erts_mtx_unlock, ethr_mutex_destroy, ethr_no_used_tse, ethr_tsd_get,
    ethr_tsd_key_create, ethr_tsd_set,
};
pub use cond::{EthrCond, ethr_cond_destroy, ethr_cond_wait};
pub use thread::{
    ETHR_THR_NAME_MAX, EthrInitData, EthrThrOpts, ThrFunc, ethr_install_exit_handler,
    ethr_run_exit_handlers__, ethr_sigmask, ethr_thr_create, ethr_thr_exit, ethr_thr_join,
};

pub(super) fn erts_cnd(condition: Pin<&super::ErtsCnd>) -> Pin<&EthrCond> {
    // SAFETY: the wrapper has one field and never moves it after pinning.
    unsafe { condition.map_unchecked(|condition| &condition.0) }
}

/// Install the thread-create functions and initialize ethread's early global data.
// Port of erts/lib_src/pthread/ethread.c (ethr_init) and common/ethr_aux.c
// (ethr_init_common__), OTP-29.1.1.
pub fn ethr_init(id: Option<&EthrInitData>) {
    if let Some(id) = id {
        thread::ETHR_THR_CREATE_FUNCS.init(*id);
    }
    #[cfg(target_arch = "x86_64")]
    arinsal_erts_process::raw::sys_time::ethr_x86_init();
    let cpu_conf = crate::cpuinfo::ErtsCpuInfo::erts_cpu_info_create().erts_get_cpu_configured();
    crate::ethr::init_stack_bounds();
    ethr_mutex_lib_init(cpu_conf);
    crate::ethr::init_stacklimit_key();
    ethr_ts_event_key_create();
    thread::init_child_wait_spin_count(cpu_conf);
}

/// `ethr_late_init_data`: ethread's memory allocators and thread topology.
#[derive(Clone, Copy)]
pub struct EthrLateInitData {
    /// `mem`.
    pub mem: Option<EthrMemoryAllocators>,
    /// `reader_groups`.
    pub reader_groups: u16,
    /// `main_threads`.
    pub main_threads: u16,
}

/// Install the memory allocators, event pool and lock topology before starting threads.
// Port of erts/lib_src/pthread/ethread.c (ethr_late_init) and common/ethr_aux.c
// (ethr_late_init_common__), OTP-29.1.1.
pub fn ethr_late_init(id: &EthrLateInitData) {
    ethr_late_init_ts_events(id.mem);
    ethr_register_thread();
    ethr_mutex_lib_late_init(id.reader_groups, id.main_threads);
    thread::ethr_xhndl_rwmtx_init();
}

/// Mark the calling thread as an ethread thread after late initialization.
pub fn ethr_register_thread() {
    ethr_lookup_ts_event__(false).iflgs_or(ETHREAD);
}

// Port of erts/emulator/beam/erl_init.c (ethr_std_alloc, ethr_sl_alloc, ethr_ll_alloc),
// OTP-29.1.1.
fn ethr_alloc(kind: ErtsAlcType, size: usize) -> NonNull<u8> {
    erts_alloc_fnf(kind, size).unwrap_or_else(|_| erts_alloc_enomem(kind, size))
}
