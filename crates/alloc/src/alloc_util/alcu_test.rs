//! The test operations of the alloc_util allocators, called by allocator tests with raw block,
//! carrier and `Allctr_t *` addresses as alloc_SUITE's `allocator_test.h` calls them.
//! Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_test),
//! erts/emulator/beam/erl_goodfit_alloc.c (erts_gfalc_test),
//! erts/emulator/beam/erl_bestfit_alloc.c (erts_bfalc_test) and
//! erts/emulator/beam/erl_ao_firstfit_alloc.c (erts_aoffalc_test), OTP-29.1.1.

use super::cpool::CarrierPool;
use super::{
    ALIGN, AOFF_FLAGS_WORD, AOFF_LEFT_WORD, AOFF_PARENT_WORD, AOFF_RIGHT_WORD, AOFF_ROOT_BYTE,
    AllctrState, BF_NEXT_WORD, BLOCK_HEADER, CRR_NEXT_BYTE, CRR_PREV_BYTE, FREE, LAST,
    MBC_ABLK_OFFSET_MASK, MBC_ABLK_SZ_MASK, MBC_FBLK_SZ_MASK, MBC_HEADER, MSEG_CARRIER, NO_OF_BKTS,
    PREV_FREE, RED, SACRR_UNIT_MASK, SBC, SBC_BLK_HDR_FLG, SBC_HEADER, Strategy, TREE_FLAGS_WORD,
    TREE_LEFT_WORD, TREE_NODE, TREE_PARENT_WORD, TREE_RIGHT_WORD, WORD, ablk_to_mbc,
    aoff_blk_order, bkt_min_sz, blk_to_sbc, goodfit_bucket, min_block_size, set_carrier_hdr,
};
use crate::raw::{WordView, allctr_state, with_allctr_carrier};

/// Word `index` at address `addr` (`((UWord *) addr)[index]`).
#[inline(always)]
fn word(addr: usize, index: usize) -> usize {
    WordView::new(addr as *mut u64, index + 1)
        .read_word(index)
        .expect("word inside the view") as usize
}

/// `BLK_SZ`: free and SBC blocks use the free mask (the SBC header has the free flag set).
fn blk_sz(blk: usize) -> usize {
    let bhdr = word(blk, 0);
    bhdr & if bhdr & FREE != 0 {
        MBC_FBLK_SZ_MASK
    } else {
        MBC_ABLK_SZ_MASK
    }
}

/// `BLK_TO_MBC`: a free block names its carrier in `u.carrier`, an allocated one encodes the
/// offset in its header (`ABLK_TO_MBC`).
fn blk_to_mbc(blk: usize) -> usize {
    let bhdr = word(blk, 0);
    if bhdr & FREE != 0 {
        word(blk, 1)
    } else {
        ablk_to_mbc(blk, bhdr)
    }
}

/// `allctr->mbc_header_size`.
fn mbc_header_size(allctr: usize) -> usize {
    allctr_state(allctr).mbc_header_size()
}

/// `erts_alcu_test(op, a1, a2)`: `a1`/`a2` are `Block_t *`, `Carrier_t *`, user pointers or the
/// `Allctr_t *` the op names. The carrier pool ops (`0x020`-`0x024`) touch only the pool and
/// the carriers' shared words, so any thread may call them, as alloc_SUITE's cpool case does.
// Port of erts/emulator/beam/erl_alloc_util.c (erts_alcu_test), OTP-29.1.1.
pub fn erts_alcu_test(op: usize, a1: usize, a2: usize) -> usize {
    match op {
        0x000 => blk_sz(a1),
        0x001 => blk_sz(a1) - BLOCK_HEADER,
        0x002 => word(a1, 0) & PREV_FREE,
        0x003 => word(a1, 0) & FREE,
        0x004 => word(a1, 0) & LAST,
        0x005 => a1 - BLOCK_HEADER,
        0x006 => a1 + BLOCK_HEADER,
        0x007 => word(a1, 0) & SBC,
        0x008 => usize::from(word(a1, 0) & SBC_BLK_HDR_FLG == SBC_BLK_HDR_FLG),
        0x009 => usize::from(word(a1, 0) & SBC == 0),
        0x00a => word(a1, 0) & MSEG_CARRIER,
        0x00b => word(a1, 0) & !(ALIGN - 1),
        0x00c => a2 + SBC_HEADER,
        0x00d => blk_to_sbc(a2),
        0x00e => a2 + mbc_header_size(a1),
        0x00f => a2 - mbc_header_size(a1),
        0x010 => allctr_state(a1).mbc_list.first,
        0x011 => allctr_state(a1).mbc_list.last,
        0x012 => allctr_state(a1).sbc_list.first,
        0x013 => allctr_state(a1).sbc_list.last,
        0x014 => word(a1 + CRR_NEXT_BYTE, 0),
        0x015 => word(a1 + CRR_PREV_BYTE, 0),
        0x016 => BLOCK_HEADER,
        0x017 => min_block_size(allctr_state(a1).strategy),
        0x018 => {
            debug_assert!(word(a1, 0) & SBC_BLK_HDR_FLG != SBC_BLK_HDR_FLG);
            a1 + blk_sz(a1)
        }
        // `PREV_BLK_SZ`: the free previous block's footer is the word before the block.
        0x019 => a1 - word(a1 - WORD, 0),
        0x01a => {
            let header = mbc_header_size(a1);
            let bhdr = word(a2, 0);
            usize::from(if bhdr & FREE != 0 {
                a2 == word(a2, 1) + header
            } else {
                (a2 & !SACRR_UNIT_MASK) == header && bhdr & MBC_ABLK_OFFSET_MASK == 0
            })
        }
        // `sizeof(Unit_t)`.
        0x01b => ALIGN,
        0x01c => blk_to_mbc(a1),
        // `break`, then `return (UWord) NULL`.
        0x01d => {
            with_allctr_carrier(a1, a2, |allctr, crr| allctr.add_mbc_fn(crr));
            0
        }
        0x01e => {
            with_allctr_carrier(a1, a2, |allctr, crr| allctr.remove_mbc_fn(crr));
            0
        }
        0x01f => std::mem::size_of::<CarrierPool>(),
        0x020 => {
            // `SET_CARRIER_HDR(a2, 0, SCH_SYS_ALLOC|SCH_MBC, a1)`: both flags are zero bits.
            let crr = set_carrier_hdr(a2, 0, 0, a1);
            allctr_state(a1).cpool_init_carrier_data(crr);
            a2
        }
        0x021 => {
            allctr_state(a1).test_cpool_insert(AllctrState::crr_unlinked(a2));
            a2
        }
        0x022 => {
            allctr_state(a1).test_cpool_delete(AllctrState::crr_unlinked(a2));
            a2
        }
        0x023 => usize::from(allctr_state(a1).cpool_is_empty()),
        0x024 => usize::from(allctr_state(a1).cpool_dbg_is_in_pool(AllctrState::crr_unlinked(a2))),
        // `UMEM2BLK_TEST` of a non-DEBUG build.
        0x025 => a1 - BLOCK_HEADER,
        _ => panic!("erts_alcu_test: op {op:#x} is not supported"),
    }
}

/// `erts_aoffalc_test(op, a1, a2)`: `a1` is an aoff `Allctr_t *` or an `AOFF_RBTree_t *`.
// Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (erts_aoffalc_test), OTP-29.1.1.
pub fn erts_aoffalc_test(op: usize, a1: usize, a2: usize) -> usize {
    // `flags` and `max_sz` share the node's sixth word, flags in the low half.
    let flags = |node: usize| word(node, AOFF_FLAGS_WORD) & 0xffff_ffff;
    match op {
        // FF_AOBF.
        0x500 => usize::from(aoff_blk_order(allctr_state(a1).strategy) == 2),
        0x501 => {
            let state = allctr_state(a1);
            match state.aoff_search(state.aoff_carrier_root.get(), a2) {
                // `RBT_NODE_TO_MBC(node)->root`: the node is the carrier's `rbt_node`.
                Some(node) => word(node - MBC_HEADER + AOFF_ROOT_BYTE, 0),
                None => 0,
            }
        }
        0x502 => word(a1, AOFF_PARENT_WORD),
        0x503 => word(a1, AOFF_LEFT_WORD),
        0x504 => word(a1, AOFF_RIGHT_WORD),
        0x505 => word(a1, BF_NEXT_WORD),
        0x506 => usize::from(flags(a1) & RED == 0),
        0x507 => flags(a1) & TREE_NODE,
        // IS_BF_ALGO.
        0x508 => 0,
        0x509 => word(a1, AOFF_FLAGS_WORD) >> 32,
        // FF_BF.
        0x50a => usize::from(aoff_blk_order(allctr_state(a1).strategy) == 3),
        // `AOFF_LIST_PREV`: list elements keep the previous element in `parent`.
        0x50b => word(a1, AOFF_PARENT_WORD),
        _ => panic!("erts_aoffalc_test: op {op:#x} is not supported"),
    }
}

/// `erts_gfalc_test(op, a1, a2)`: `a1` is a goodfit `Allctr_t *`. `find_bucket`'s `-1` is
/// `(UWord) -1`.
// Port of erts/emulator/beam/erl_goodfit_alloc.c (erts_gfalc_test), OTP-29.1.1.
pub fn erts_gfalc_test(op: usize, a1: usize, a2: usize) -> usize {
    match op {
        0x100 => goodfit_bucket(a2, allctr_state(a1).goodfit_interval_d),
        0x101 => bkt_min_sz(allctr_state(a1).goodfit_interval_d, a2),
        0x102 => NO_OF_BKTS,
        0x103 => allctr_state(a1)
            .bucket_mask
            .find_bucket(a2)
            .unwrap_or(usize::MAX),
        _ => panic!("erts_gfalc_test: op {op:#x} is not supported"),
    }
}

/// `erts_bfalc_test(op, a1, a2)`: `a1` is a bestfit `Allctr_t *` or an `RBTree_t *`; a list
/// element (`RBTreeList_t`) keeps its previous element in `parent`.
// Port of erts/emulator/beam/erl_bestfit_alloc.c (erts_bfalc_test), OTP-29.1.1.
pub fn erts_bfalc_test(op: usize, a1: usize, a2: usize) -> usize {
    let _ = a2;
    let address_order = |a: usize| allctr_state(a).strategy == Strategy::AddressOrderBestFit;
    match op {
        0x200 => usize::from(address_order(a1)),
        0x201 => allctr_state(a1).free_root.get(),
        0x202 => word(a1, TREE_PARENT_WORD),
        0x203 => word(a1, TREE_LEFT_WORD),
        0x204 => word(a1, TREE_RIGHT_WORD),
        0x205 => word(a1, BF_NEXT_WORD),
        0x206 => usize::from(word(a1, TREE_FLAGS_WORD) & RED == 0),
        0x207 => word(a1, TREE_FLAGS_WORD) & TREE_NODE,
        // IS_BF_ALGO.
        0x208 => 1,
        0x20a => usize::from(!address_order(a1)),
        0x20b => word(a1, TREE_PARENT_WORD),
        _ => panic!("erts_bfalc_test: op {op:#x} is not supported"),
    }
}
