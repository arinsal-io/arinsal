//! Port of erts/emulator/beam/erl_bif_trace.c, OTP-29.1.1.

use super::{FinishBp, TraceInfoState};
use crate::code_ix::ErtsCodeBarrier;
use arinsal_thr_progress::erts_cache_aligned;
use std::cell::UnsafeCell;

// Port of erts/emulator/beam/erl_bif_trace.c (finish_bp, smp_bp_finisher), OTP-29.1.1.
erts_cache_aligned! {
    pub(super) static FINISH_BP: FinishBpState = FinishBpState {
        pending: UnsafeCell::new(None),
        barrier: ErtsCodeBarrier::new(),
    };
}

pub(super) struct FinishBpState {
    pending: UnsafeCell<Option<FinishBp>>,
    pub(super) barrier: ErtsCodeBarrier,
}

// SAFETY: code modification permission excludes other operations from staging through the
// last finisher. Each barrier publishes the state to exactly one callback.
unsafe impl Sync for FinishBpState {}

impl FinishBpState {
    pub(super) fn with_pending<R>(&self, f: impl FnOnce(&mut Option<FinishBp>) -> R) -> R {
        // SAFETY: staging and barrier callbacks access the state in succession while holding
        // code modification permission. No caller releases permission inside the borrow.
        f(unsafe { &mut *self.pending.get() })
    }
}

// Port of erts/emulator/beam/erl_bif_trace.c (trace_info_state, trace_info_finisher), OTP-29.1.1.
erts_cache_aligned! {
    pub(super) static TRACE_INFO_STATE: TraceInfoBarrier = TraceInfoBarrier {
        pending: UnsafeCell::new(None),
        barrier: ErtsCodeBarrier::new(),
    };
}

pub(super) struct TraceInfoBarrier {
    pending: UnsafeCell<Option<TraceInfoState>>,
    pub(super) barrier: ErtsCodeBarrier,
}

// SAFETY: code modification permission excludes other operations through the epilogue or
// trap destructor. Barriers and the retained trap binary serialize access within the operation.
unsafe impl Sync for TraceInfoBarrier {}

impl TraceInfoBarrier {
    pub(super) fn with_pending<R>(&self, f: impl FnOnce(&mut Option<TraceInfoState>) -> R) -> R {
        // SAFETY: each barrier publishes the state to its successor. The final callback ends
        // this borrow before dropping its binary reference or resuming the suspended caller.
        f(unsafe { &mut *self.pending.get() })
    }
}
