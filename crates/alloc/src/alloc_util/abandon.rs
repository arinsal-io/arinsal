//! Carrier abandonment decisions.
//! Port of erts/emulator/beam/erl_alloc_util.c (check_abandon_carrier, ERTS_ALC_CPOOL_*_OP), OTP-29.1.1.

use super::{AllctrState, CPOOL_MAX_DISABLE_ABANDON, percent_limit};
use crate::raw::CarrierRef;

impl AllctrState {
    /// Port of check_abandon_carrier, erl_alloc_util.c, OTP-29.1.1: decided from counters only.
    #[inline(always)]
    pub(super) fn check_abandon_carrier(&mut self, crr: CarrierRef) {
        if self.disable_abandon != 0 {
            return;
        }
        let abandon = self.abandon_decision(crr);
        if abandon {
            self.flush_block_cache();
            self.abandon_carrier(crr);
        }
    }

    /// Port of `alloc_block`, erl_alloc_util.c, OTP-29.1.1: carrier allocation starts with
    /// abandonment disabled until later block operations drain the counter.
    #[inline(always)]
    pub(super) fn cpool_alloc_block(&mut self) {
        self.disable_abandon = CPOOL_MAX_DISABLE_ABANDON;
    }

    /// Port of ERTS_ALC_CPOOL_ALLOC_OP, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn cpool_alloc_op(&mut self) {
        if self.disable_abandon < CPOOL_MAX_DISABLE_ABANDON {
            self.disable_abandon = (self.disable_abandon + 8).min(CPOOL_MAX_DISABLE_ABANDON);
        }
    }

    /// Port of ERTS_ALC_CPOOL_FREE_OP, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn cpool_free_op(&mut self) {
        if self.disable_abandon != 0 {
            self.disable_abandon = (self.disable_abandon - 10).max(0);
        }
    }

    /// Port of ERTS_ALC_CPOOL_REALLOC_OP, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn cpool_realloc_op(&mut self) {
        if self.disable_abandon != 0 {
            self.disable_abandon = (self.disable_abandon - 2).max(0);
        }
    }

    /// Port of set_new_allctr_abandon_limit, erl_alloc_util.c, OTP-29.1.1.
    #[inline(always)]
    pub(super) fn set_new_allctr_abandon_limit(&mut self) {
        self.abandon_limit = percent_limit(self.cstats(false).curr().size, self.options.acul);
    }
}
