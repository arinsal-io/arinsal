//! Port of erts/emulator/beam/erl_hl_timer.c, OTP-29.1.1.

use super::{BTM_REQ_FLG_ASYNC, BTM_REQ_FLG_CANCEL, BTM_REQ_FLG_INFO};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free};
use arinsal_term::{Term, atoms};
use std::ffi::c_void;
use std::ptr::NonNull;

// Port of erts/emulator/beam/erl_hl_timer.c (setup_bif_timer: TUPLE3(tmp_hp, ...)), OTP-29.1.1.
pub(crate) fn with_timeout_tuple<R>(
    reference: Term,
    message: Term,
    f: impl FnOnce(Term) -> R,
) -> R {
    let tmp_hp = [
        3 << 6, // make_arityval(3)
        Term::atom(atoms::TIMEOUT).word(),
        reference.word(),
        message.word(),
    ];
    f(arinsal_term::raw::term_at(&tmp_hp, 0, 2))
}

/// The symbol `arinsal_term` links for `erts_start_timer_callback` (`erts_schedule_delete_node`).
/// A node released before the schedulers exist has no wheel to wait on.
#[unsafe(no_mangle)]
pub extern "Rust" fn erts_start_timer_callback(
    timeout_ms: u64,
    callback: fn(*mut std::ffi::c_void),
    arg: *mut std::ffi::c_void,
) {
    if crate::erl_process::erts_scheduler_if_started().is_some() {
        crate::erl_process::timer::erts_start_timer_callback(timeout_ms, callback, arg);
    }
}
const _: arinsal_term::raw::ErtsStartTimerCallbackFn = erts_start_timer_callback;

/// `ErtsBifTimerRequest` stored in an ERTS_ALC_T_TIMER_REQUEST block.
// Port of erts/emulator/beam/erl_hl_timer.c (ErtsBifTimerRequest), OTP-29.1.1.
#[repr(C)]
pub(super) struct ErtsBifTimerRequest {
    pub(super) pid: crate::Pid,
    pub(super) trefn: [u32; 3],
    pub(super) rrefn: [u32; 3],
    pub(super) flags: u32,
}

/// The unpublished `ErtsBifTimerRequest *` owned by access_bif_timer.
pub(super) struct BifTimerRequest(NonNull<ErtsBifTimerRequest>);

impl BifTimerRequest {
    // Port of erts/emulator/beam/erl_hl_timer.c:2277 (access_bif_timer), OTP-29.1.1.
    pub(super) fn new(data: ErtsBifTimerRequest) -> Self {
        let req = erts_alloc(ErtsAlcType::TIMER_REQUEST, size_of::<ErtsBifTimerRequest>())
            .cast::<ErtsBifTimerRequest>();
        // SAFETY: the fresh allocation is word-aligned, sized for the request and unshared.
        unsafe { req.as_ptr().write(data) };
        Self(req)
    }

    pub(super) fn set_reply_ref(&mut self, rrefn: [u32; 3]) {
        // SAFETY: access_bif_timer still owns the initialized, unpublished request.
        unsafe { self.0.as_mut() }.rrefn = rrefn;
    }

    // Port of erts/emulator/beam/erl_hl_timer.c:2326 (access_bif_timer), OTP-29.1.1.
    pub(super) fn schedule(self, sid: usize) {
        let req = self.0;
        std::mem::forget(self);
        // SAFETY: bif_timer_access_request takes sole ownership of req and frees it.
        unsafe {
            crate::erts_schedule_misc_aux_work(sid, bif_timer_access_request, req.as_ptr().cast())
        };
    }
}

impl Drop for BifTimerRequest {
    fn drop(&mut self) {
        erts_free(ErtsAlcType::TIMER_REQUEST, self.0.cast());
    }
}

/// `bif_timer_access_request`: the owning scheduler accesses its timer and answers the
/// caller, if it still exists.
// Port of erts/emulator/beam/erl_hl_timer.c (bif_timer_access_request), OTP-29.1.1.
unsafe fn bif_timer_access_request(arg: *mut c_void) {
    // SAFETY: access_bif_timer initialized this TIMER_REQUEST and transferred it to this call.
    let request = unsafe { &*arg.cast::<ErtsBifTimerRequest>() };
    crate::erts_get_scheduler_data(|esdp| {
        super::access_sched_local_btm(
            esdp,
            None,
            request.pid,
            None,
            request.trefn,
            request.rrefn,
            request.flags & BTM_REQ_FLG_ASYNC != 0,
            request.flags & BTM_REQ_FLG_CANCEL != 0,
            request.flags & BTM_REQ_FLG_INFO != 0,
        );
    })
    .expect("a timer access request runs on a scheduler thread");
    // SAFETY: the live request belongs to this invocation and has no more readers.
    erts_free(ErtsAlcType::TIMER_REQUEST, unsafe {
        NonNull::new_unchecked(arg.cast())
    });
}
