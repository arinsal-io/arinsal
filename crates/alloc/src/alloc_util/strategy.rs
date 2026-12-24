//! The allocation strategies and the per-strategy block and carrier ordering.
//! Port of erts/emulator/beam/erl_alloc_util.c and the erl_*_alloc.c strategy files, OTP-29.1.1.

use super::layout::{BF_NODE_SIZE, FOOTER, LIST_NODE_SIZE, RB_NODE_SIZE, align_const};
use super::{FF_AGEFF, FF_AOBF, FF_AOFF, FF_BF};

/// Placement policy used by the bestfit allocator family.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Strategy {
    /// Best fit, with address as a deterministic tie breaker.
    BestFit,
    /// Address-order best fit, choosing the lowest address among equal fits.
    AddressOrderBestFit,
    /// Address ordered first fit.
    Aoff,
    /// Address ordered first fit within best fit carrier ordering.
    AoffCbf,
    /// Address ordered first fit within address ordered best fit carrier ordering.
    AoffCaobf,
    /// `ageffcaoff`: carriers ordered by age (`FF_AGEFF`), blocks address ordered first fit.
    AgeffCaoff,
    /// `ageffcbf`: carriers ordered by age, blocks best fit.
    AgeffCbf,
    /// `ageffcaobf`: carriers ordered by age, blocks address ordered best fit.
    AgeffCaobf,
    /// `chaosff` (`test_alloc` only): `erts_aoffalc_start` picks the carrier and block orders
    /// of each instance from its index (`FF_CHAOS`); no started instance runs it.
    ChaosFf,
    /// Segregated bucket search with bounded search depth.
    GoodFit,
    /// Largest-fit-first free-list policy used for short-lived allocations.
    Afit,
}

impl Strategy {
    /// `astrat == ERTS_ALC_S_FIRSTFIT`: an aoff or ageff flavor, which can migrate carriers
    /// (`strategy_support_carrier_migration`, erl_alloc.c).
    pub fn is_firstfit(self) -> bool {
        matches!(
            self,
            Strategy::Aoff
                | Strategy::AoffCbf
                | Strategy::AoffCaobf
                | Strategy::AgeffCaoff
                | Strategy::AgeffCbf
                | Strategy::AgeffCaobf
                | Strategy::ChaosFf
        )
    }

    /// `AOFFAllctr_t.crr_order == FF_AGEFF`: the carrier trees are ordered by birth time.
    pub(super) fn is_ageff(self) -> bool {
        matches!(
            self,
            Strategy::AgeffCaoff | Strategy::AgeffCbf | Strategy::AgeffCaobf
        )
    }

    /// The aoff flavor with the same block order (`AOFFAllctr_t.blk_order`).
    pub(super) fn blk_flavor(self) -> Strategy {
        match self {
            Strategy::AgeffCaoff => Strategy::Aoff,
            Strategy::AgeffCbf => Strategy::AoffCbf,
            Strategy::AgeffCaobf => Strategy::AoffCaobf,
            other => other,
        }
    }

    /// The flavor instance `ix` runs: `FF_CHAOS` picks the block order from
    /// `{FF_AOFF, FF_AOBF, FF_BF}` and the carrier order from `{FF_AGEFF, FF_AOFF}` by `ix`.
    // Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (erts_aoffalc_start), OTP-29.1.1.
    pub(super) fn aoffalc_start(self, ix: usize) -> Strategy {
        if self != Strategy::ChaosFf {
            return self;
        }
        match (ix.is_multiple_of(2), ix % 3) {
            (true, 0) => Strategy::AgeffCaoff,
            (true, 1) => Strategy::AgeffCaobf,
            (true, _) => Strategy::AgeffCbf,
            (false, 0) => Strategy::Aoff,
            (false, 1) => Strategy::AoffCaobf,
            (false, _) => Strategy::AoffCbf,
        }
    }

    /// The `as` atom the strategy's `info_options` reports.
    // Port of erl_bestfit_alloc.c, erl_goodfit_alloc.c, erl_afit_alloc.c and
    // erl_ao_firstfit_alloc.c (info_options), OTP-29.1.1.
    pub fn as_name(self) -> &'static str {
        match self {
            Strategy::BestFit => "bf",
            Strategy::AddressOrderBestFit => "aobf",
            Strategy::Aoff => "aoff",
            Strategy::AoffCbf => "aoffcbf",
            Strategy::AoffCaobf => "aoffcaobf",
            Strategy::AgeffCaoff => "ageffcaoff",
            Strategy::AgeffCbf => "ageffcbf",
            Strategy::AgeffCaobf => "ageffcaobf",
            Strategy::ChaosFf => "chaosff",
            Strategy::GoodFit => "gf",
            Strategy::Afit => "af",
        }
    }
}

/// Port of the `min_block_size` setup in erts_alcu_start (erl_alloc_util.c:6790),
/// erl_goodfit_alloc.c:90 (`sizeof(GFFreeBlock_t)`), erl_afit_alloc.c:69 (`sizeof(AFFreeBlock_t)`),
/// erl_bestfit_alloc.c:115 (`sizeof(RBTreeList_t)` / `sizeof(RBTree_t)`), and
/// erl_ao_firstfit_alloc.c:190 (`sizeof(AOFF_RBTree_t)`), OTP-29.1.1.
pub(super) fn min_block_size(strategy: Strategy) -> usize {
    let node_size = match strategy {
        Strategy::AddressOrderBestFit => RB_NODE_SIZE,
        Strategy::GoodFit | Strategy::Afit => LIST_NODE_SIZE,
        _ => BF_NODE_SIZE,
    };
    align_const(node_size + FOOTER)
}

pub(super) fn aoff_blk_order(strategy: Strategy) -> usize {
    match strategy.blk_flavor() {
        Strategy::AoffCaobf => FF_AOBF,
        Strategy::AoffCbf => FF_BF,
        _ => FF_AOFF,
    }
}

// Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (aoff_add_mbc), OTP-29.1.1.
pub(super) fn aoff_crr_order(strategy: Strategy) -> usize {
    if strategy.is_ageff() {
        FF_AGEFF
    } else {
        FF_AOFF
    }
}

pub(super) fn is_aoff(strategy: Strategy) -> bool {
    strategy.is_firstfit()
}
