//! Beyond erts: optimizing-tier state, initialized beside BeamAsm in `erl_init`.
// Anchors: erts/emulator/beam/erl_init.c (erl_init), erl_bif_trace.c (finish_bp),
// and erl_bif_info.c (erts_debug_wait_completed), OTP-29.1.1.

use super::{ReplayPin, ReplayPinRequest, Tier2Publication, Tier2Storm};
use crate::code_ix::ErtsCodeBarrier;
use arinsal_thr_progress::InitOnceStatic;
use arinsal_tier2_rt::{
    CompileQueue, RegionArea, Rendezvous, SKIP_REASONS, SkipReason, Tier2Regions, UNLINK_CAUSES,
};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// The optimizing tier's state, initialized once at boot.
#[derive(Default)]
pub(crate) struct ErtsTier2 {
    pub(super) sampled: AtomicU64,
    pub(super) hot: AtomicU64,
    pub(super) images: AtomicU64,
    pub(crate) image_bytes: AtomicU64,
    pub(super) compiled: AtomicU64,
    pub(super) excluded: AtomicU64,
    pub(super) installed: AtomicU64,
    pub(super) unlinks: [AtomicU64; UNLINK_CAUSES.len()],
    skips: [AtomicU64; SKIP_REASONS.len()],
    pub(super) compile_queue: CompileQueue,
    pub(super) replay_pin: Rendezvous<ReplayPinRequest, Option<ReplayPin>>,
    pub(crate) regions: RegionArea,
    pub(super) region_table: Tier2Regions,
    pub(super) idle_waiters: Mutex<Vec<crate::ProcRef>>,
    pub(super) publication: CodeChange<Option<Tier2Publication>>,
    pub(super) storm: CodeChange<Vec<Tier2Storm>>,
}

/// Pending state kept from seizing the code modification permission through its barrier.
pub(super) struct CodeChange<T> {
    pub(super) pending: Mutex<T>,
    pub(super) barrier: ErtsCodeBarrier,
}

impl<T: Default> Default for CodeChange<T> {
    fn default() -> Self {
        Self {
            pending: Mutex::default(),
            barrier: ErtsCodeBarrier::new(),
        }
    }
}

static ERTS_TIER2: InitOnceStatic<ErtsTier2> = InitOnceStatic::new();

/// Initializes tier-2 before any scheduler runs.
pub(crate) fn erts_tier2_init() {
    ERTS_TIER2.init(ErtsTier2::default());
}

/// The tier's state, after `erts_tier2_init`.
#[inline(always)]
pub(crate) fn erts_tier2() -> &'static ErtsTier2 {
    ERTS_TIER2.get()
}

/// Counters reported by `erts_debug:get_internal_state(tier2)`.
pub(crate) struct Tier2Counters {
    pub sampled: u64,
    pub hot: u64,
    pub images: u64,
    pub image_bytes: u64,
    pub compiled: u64,
    pub excluded: u64,
    pub compile_pending: u64,
    pub installed: u64,
    pub unlinks: [u64; UNLINK_CAUSES.len()],
}

impl ErtsTier2 {
    pub(super) fn record_skip(&self, reason: SkipReason) {
        self.skips[reason as usize].fetch_add(1, Ordering::Relaxed);
    }

    pub(super) fn skip_counts(&self) -> [u64; SKIP_REASONS.len()] {
        std::array::from_fn(|i| self.skips[i].load(Ordering::Relaxed))
    }

    /// Read each counter independently, as erts reads its statistics counters.
    pub(crate) fn counters(&self) -> Tier2Counters {
        let read = |c: &AtomicU64| c.load(Ordering::Relaxed);
        Tier2Counters {
            sampled: read(&self.sampled),
            hot: read(&self.hot),
            images: read(&self.images),
            image_bytes: read(&self.image_bytes),
            compiled: read(&self.compiled),
            excluded: read(&self.excluded),
            compile_pending: self.compile_queue.pending() as u64,
            installed: read(&self.installed),
            unlinks: std::array::from_fn(|i| read(&self.unlinks[i])),
        }
    }
}
