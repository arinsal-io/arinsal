//! The good fit strategy: size buckets and their bit mask.
//! Port of erts/emulator/beam/erl_goodfit_alloc.c, OTP-29.1.1.

use super::AllctrState;
use super::layout::{LIST_NEXT_WORD, align_const};

impl AllctrState {
    /// `search_bucket`: the best block of bucket `ix` for `size` among the first
    /// `max_blk_search`, the ones in the last auxiliary carrier taken last; 0 if none fits.
    // Port of erts/emulator/beam/erl_goodfit_alloc.c (search_bucket), OTP-29.1.1.
    fn gf_search_bucket(&self, ix: usize, size: usize) -> usize {
        let mut blk = self.goodfit_heads[ix];
        if blk == 0 {
            return 0;
        }
        let min_sz = bkt_min_sz(self.goodfit_interval_d, ix).max(size);
        let max_blk_search = self.options.max_bucket_search.max(1);
        let (mut cand, mut cand_sz, mut cand_on_lambc) = (0, 0, false);
        let mut i = 0;
        while blk != 0 && i < max_blk_search {
            let blk_sz = self.fblk_size(blk);
            let blk_on_lambc = blk < self.last_aux_mbc_end && self.last_aux_mbc_start <= blk;
            if blk_sz == min_sz && !blk_on_lambc {
                return blk;
            }
            if blk_sz >= min_sz
                && (cand == 0
                    || (!blk_on_lambc && (cand_on_lambc || blk_sz < cand_sz))
                    || (blk_on_lambc && cand_on_lambc && blk_sz < cand_sz))
            {
                cand_sz = blk_sz;
                cand = blk;
                cand_on_lambc = blk_on_lambc;
            }
            blk = self.list_word(blk, LIST_NEXT_WORD);
            i += 1;
        }
        cand
    }

    /// The bucket search of goodfit's `get_free_block`: 0 if no block fits.
    // Port of erts/emulator/beam/erl_goodfit_alloc.c (get_free_block), OTP-29.1.1.
    pub(super) fn gf_find_free_block(&self, size: usize) -> usize {
        let unsafe_bi = goodfit_bucket(size, self.goodfit_interval_d);
        let Some(mut min_bi) = self.bucket_mask.find_bucket(unsafe_bi) else {
            return 0;
        };
        if min_bi == unsafe_bi {
            let blk = self.gf_search_bucket(min_bi, size);
            if blk != 0 {
                return blk;
            }
            if min_bi >= NO_OF_BKTS - 1 {
                return 0;
            }
            let Some(next) = self.bucket_mask.find_bucket(min_bi + 1) else {
                return 0;
            };
            min_bi = next;
        }
        // Every block of a bucket above `unsafe_bi` fits.
        self.gf_search_bucket(min_bi, size)
    }
}

/// Returns OTP goodfit's four linear bucket regions' bucket index.
/// Port of BKT_IX_, erl_goodfit_alloc.c:101-115, OTP-29.1.1.
const GF_MIN_BLOCK: usize = 40;
const GF_QUARTER: usize = 64;
const GF_A: usize = 8;
const GF_B: usize = 128;
const GF_C: usize = 768;
const GF_MAX_A: usize = GF_MIN_BLOCK + GF_QUARTER * GF_A - 1;
const GF_MIN_B: usize = GF_MAX_A + 1;
const GF_MAX_B: usize = GF_MIN_B + GF_QUARTER * GF_B - 1;
const GF_MIN_C: usize = GF_MAX_B + 1;
const GF_MAX_C: usize = GF_MIN_C + GF_QUARTER * GF_C - 1;
const GF_MIN_D: usize = GF_MAX_C + 1;

/// Region D bucket interval for `sbct`, computed once per allocator like `bkt_intrvl_d`.
/// Port of erts_gfalc_start, erl_goodfit_alloc.c:236-247, OTP-29.1.1.
pub(super) fn goodfit_interval_d(sbct: usize) -> usize {
    const QUARTER: usize = GF_QUARTER;
    const C: usize = GF_C;
    let min_d = GF_MIN_D;
    if sbct > min_d - 1 {
        let raw = 3usize
            .saturating_mul(sbct.saturating_sub(min_d + 1))
            .checked_div(QUARTER - 1)
            .unwrap_or(usize::MAX)
            .div_ceil(2);
        align_const(raw.max(C))
    } else {
        C
    }
}

/// `NO_OF_BKTS` (erl_goodfit_alloc.c): `1 << NO_OF_BKT_IX_BITS`.
pub(super) const NO_OF_BKTS: usize = 256;
/// `SUB_MASK_IX_SHIFT` (erl_goodfit_alloc.c, 64-bit `UWord`).
const SUB_MASK_IX_SHIFT: usize = 6;
/// `MAX_SUB_MASK_IX` (erl_goodfit_alloc.c).
const MAX_SUB_MASK_IX: usize = (NO_OF_BKTS >> SUB_MASK_IX_SHIFT) - 1;

/// `BucketMask_t`: `main` has bit `i` set when `sub[i]` has any bucket bit set.
// Port of erts/emulator/beam/erl_goodfit_alloc.h (BucketMask_t), OTP-29.1.1.
#[derive(Clone, Copy, Default)]
pub(crate) struct BucketMask {
    main: usize,
    sub: [usize; MAX_SUB_MASK_IX + 1],
}

impl BucketMask {
    /// `SET_BKT_MASK_IX`.
    #[inline(always)]
    pub(super) fn set(&mut self, ix: usize) {
        let smix = ix >> SUB_MASK_IX_SHIFT;
        self.main |= 1 << smix;
        self.sub[smix] |= 1 << (ix & ((1 << SUB_MASK_IX_SHIFT) - 1));
    }

    /// `UNSET_BKT_MASK_IX`.
    #[inline(always)]
    pub(super) fn unset(&mut self, ix: usize) {
        let smix = ix >> SUB_MASK_IX_SHIFT;
        self.sub[smix] &= !(1 << (ix & ((1 << SUB_MASK_IX_SHIFT) - 1)));
        if self.sub[smix] == 0 {
            self.main &= !(1 << smix);
        }
    }

    /// `find_bucket`: the first non-empty bucket at or above `min_index`. `GET_MIN_BIT`'s
    /// binary search for the lowest set bit is the bit's trailing-zero count.
    // Port of erts/emulator/beam/erl_goodfit_alloc.c (find_bucket), OTP-29.1.1.
    pub(super) fn find_bucket(&self, min_index: usize) -> Option<usize> {
        let mut sub_mask_ix = min_index >> SUB_MASK_IX_SHIFT;
        if sub_mask_ix > MAX_SUB_MASK_IX || self.main & (!0usize << sub_mask_ix) == 0 {
            return None;
        }
        let mut sub_bkt_ix = min_index & ((1 << SUB_MASK_IX_SHIFT) - 1);
        if self.main & (1 << sub_mask_ix) == 0
            || self.sub[sub_mask_ix] & (!0usize << sub_bkt_ix) == 0
        {
            sub_mask_ix += 1;
            sub_bkt_ix = 0;
            if sub_mask_ix > MAX_SUB_MASK_IX || self.main & (!0usize << sub_mask_ix) == 0 {
                return None;
            }
            sub_mask_ix = (self.main & (!0usize << sub_mask_ix)).trailing_zeros() as usize;
        }
        let bits = self.sub[sub_mask_ix] & (!0usize << sub_bkt_ix);
        Some((sub_mask_ix << SUB_MASK_IX_SHIFT) | bits.trailing_zeros() as usize)
    }
}

/// `BKT_MIN_SZ_`: the smallest block size of bucket `ix`.
// Port of erts/emulator/beam/erl_goodfit_alloc.c (BKT_MIN_SZ_), OTP-29.1.1.
pub(super) fn bkt_min_sz(interval_d: usize, ix: usize) -> usize {
    if ix < GF_QUARTER {
        ix * GF_A + GF_MIN_BLOCK
    } else if ix < 2 * GF_QUARTER {
        (ix - GF_QUARTER) * GF_B + GF_MIN_B
    } else if ix < 3 * GF_QUARTER {
        (ix - 2 * GF_QUARTER) * GF_C + GF_MIN_C
    } else {
        (ix - 3 * GF_QUARTER) * interval_d + GF_MIN_D
    }
}

/// `update_last_aux_mbc`, goodfit's `creating_mbc` and `destroying_mbc`.
// Port of erts/emulator/beam/erl_goodfit_alloc.c (update_last_aux_mbc), OTP-29.1.1.
pub(super) extern "C" fn update_last_aux_mbc(allctr: usize, _mbc: usize) {
    crate::raw::with_allctr_state(allctr, |state| {
        let last = state.mbc_list.last;
        if state.last_aux_mbc_start != last {
            if last != 0 && state.main_carrier != last {
                state.last_aux_mbc_start = last;
                state.last_aux_mbc_end = last + AllctrState::crr_unlinked(last).size();
            } else {
                state.last_aux_mbc_start = 0;
                state.last_aux_mbc_end = 0;
            }
        }
    });
}

#[inline(always)]
pub(super) fn goodfit_bucket(size: usize, interval_d: usize) -> usize {
    let max_d = GF_MIN_D.saturating_add(GF_QUARTER.saturating_mul(interval_d) - 1);
    if size <= GF_MAX_A {
        (size.saturating_sub(GF_MIN_BLOCK)) / GF_A
    } else if size <= GF_MAX_B {
        GF_QUARTER + (size - GF_MIN_B) / GF_B
    } else if size <= GF_MAX_C {
        2 * GF_QUARTER + (size - GF_MIN_C) / GF_C
    } else if size <= max_d {
        3 * GF_QUARTER + (size - GF_MIN_D) / interval_d
    } else {
        255
    }
}
