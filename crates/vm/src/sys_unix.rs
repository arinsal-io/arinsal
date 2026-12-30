//! Port of erts/emulator/sys/unix/sys.c (erts_sys_misc_mem_sz), OTP-29.1.1.

use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::{AtomicUsize, Ordering};

mod raw;
pub(crate) use raw::set_errno;

erts_cache_aligned! {
    /// Bytes charged to `sys_misc_mem_sz` by the Unix system drivers.
    pub(crate) static SYS_MISC_MEM_SZ: AtomicUsize = AtomicUsize::new(0);
}

/// The byte count reported for `sys_misc` in allocated areas.
pub(crate) fn erts_sys_misc_mem_sz() -> u64 {
    let check_io = crate::drv::check_io::erts_check_io_size();
    check_io + SYS_MISC_MEM_SZ.load(Ordering::SeqCst) as u64
}
