//! The address order first fit strategies.
//! Port of erts/emulator/beam/erl_ao_firstfit_alloc.c, OTP-29.1.1.

use super::layout::{
    AOFF_BLK_ORDER_WORD, FREE, MBC_ABLK_SZ_MASK, MBC_FBLK_SZ_MASK, MBC_HEADER, ablk_to_mbc,
};
use super::strategy::{aoff_blk_order, aoff_crr_order, is_aoff};
use super::{AllctrState, WORD, get_birth_time};
use crate::raw::CarrierRef;

impl AllctrState {
    /// Port of aoff_largest_fblk_in_mbc, erl_ao_firstfit_alloc.c, OTP-29.1.1: the carrier tree
    /// node holds the largest free block size of its carrier.
    #[inline(always)]
    pub(super) fn aoff_largest_fblk_in_mbc(&self, crr: CarrierRef) -> usize {
        self.tn::<true>(crr.aoff_tree_node()).size()
    }

    #[inline(always)]
    /// Port of rbt_search, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    pub(super) fn aoff_search(&self, root: usize, need: usize) -> Option<usize> {
        if root == 0 {
            return None;
        }
        let mut node = self.tn::<true>(root);
        loop {
            let left = node.left();
            if left != 0 {
                let left_node = self.tn::<true>(left);
                if left_node.max() >= need {
                    node = left_node;
                    continue;
                }
            }
            if node.size() >= need {
                return Some(node.raw.key());
            }
            let right = node.right();
            if right == 0 {
                return None;
            }
            node = self.tn::<true>(right);
        }
    }

    #[inline]
    fn aoff_raise_carrier_max(&mut self, carrier: CarrierRef, size: usize) {
        let mut crr = self.tn::<true>(carrier.aoff_tree_node());
        if size > crr.size() {
            crr.raw.set_word(0, size);
            while size > crr.max() {
                crr.set_max(size);
                let parent = crr.parent();
                if parent == 0 {
                    break;
                }
                crr = self.tn::<true>(parent);
            }
        }
    }

    #[inline(always)]
    fn aoff_lower_carrier_max(&mut self, carrier: CarrierRef) {
        let crr = self.tn::<true>(carrier.aoff_tree_node());
        let root = carrier.aoff_root().get();
        if root != 0 {
            let root_max = self.tn::<true>(root).max();
            if crr.size() == root_max {
                return;
            }
            crr.raw.set_word(0, root_max);
        } else {
            crr.raw.set_word(0, 0);
        }
        self.lower_max_size(crr, 0)
    }

    /// Port of aoff_creating_mbc, erl_ao_firstfit_alloc.c, OTP-29.1.1: the carrier node starts
    /// with no free block, and the block order is stored in the header.
    fn aoff_creating_mbc(&mut self, crr: CarrierRef) {
        let node = crr.aoff_tree_node();
        self.tn::<true>(node).raw.set_word(0, 0);
        let blk_order = aoff_blk_order(self.strategy);
        crr.store(crr.start() + AOFF_BLK_ORDER_WORD * WORD, blk_order);
        crr.aoff_root().set(0);
        // The birth time is set whatever the carrier order: the carrier may migrate to an
        // instance that orders by it.
        let bt = get_birth_time();
        self.tn::<true>(node).set_next(bt);
        self.tn::<true>(crr.pooled_node()).set_next(bt);
        self.insert_tree_node::<true>(
            &self.aoff_carrier_root,
            node,
            0,
            aoff_crr_order(self.strategy),
        );
    }

    /// `allctr->add_mbc(allctr, crr)`: set only by the aoff strategies (the others leave it
    /// NULL).
    // Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (erts_aoffalc_start: add_mbc),
    // OTP-29.1.1.
    pub(super) fn add_mbc_fn(&mut self, crr: CarrierRef) {
        assert!(is_aoff(self.strategy), "allctr->add_mbc is NULL");
        self.aoff_add_mbc(crr);
    }

    /// `allctr->remove_mbc(allctr, crr)`, set only by the aoff strategies.
    // Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (erts_aoffalc_start: remove_mbc),
    // OTP-29.1.1.
    pub(super) fn remove_mbc_fn(&mut self, crr: CarrierRef) {
        assert!(is_aoff(self.strategy), "allctr->remove_mbc is NULL");
        self.aoff_remove_mbc(crr);
    }

    /// Port of aoff_add_mbc, erl_ao_firstfit_alloc.c, OTP-29.1.1: a fetched carrier's node goes
    /// back into the carrier tree with the largest free block size it already holds.
    pub(super) fn aoff_add_mbc(&mut self, crr: CarrierRef) {
        let node = crr.aoff_tree_node();
        let size = self.tn::<true>(node).size();
        debug_assert_eq!(
            size,
            match crr.aoff_root().get() {
                0 => 0,
                root => self.tn::<true>(root).max(),
            }
        );
        self.insert_tree_node::<true>(
            &self.aoff_carrier_root,
            node,
            size,
            aoff_crr_order(self.strategy),
        );
    }

    /// Port of aoff_remove_mbc, erl_ao_firstfit_alloc.c, OTP-29.1.1: only the carrier node
    /// leaves the carrier tree; the carrier's free blocks stay in its own tree.
    pub(super) fn aoff_remove_mbc(&mut self, crr: CarrierRef) {
        let node = self.tn::<true>(crr.aoff_tree_node());
        // IS_CRR_IN_TREE
        if node.parent() == 0 && self.aoff_carrier_root.get() != node.key() {
            return;
        }
        self.delete_tree_node(&self.aoff_carrier_root, node);
        node.set_parent(0);
        node.set_left(0);
        node.set_right(0);
        node.set_max(node.size());
    }

    /// Port of aoff_link_free_block, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    pub(super) fn aoff_link_free_block(&mut self, crr: CarrierRef, node: usize, size: usize) {
        let order = crr.load(crr.start() + AOFF_BLK_ORDER_WORD * WORD);
        self.insert_tree_node::<true>(crr.aoff_root(), node, size, order);
        self.aoff_raise_carrier_max(crr, size);
    }

    /// `aoff_get_free_block`, erl_ao_firstfit_alloc.c:895, OTP-29.1.1: the carrier tree picks the
    /// carrier, whose header embeds the tree node (`AOFF_Carrier_t.rbt_node`), and the carrier's
    /// own block tree (`AOFF_Carrier_t.root`) the block.
    #[inline(always)]
    pub(super) fn aoff_get_free_block(
        &mut self,
        need: usize,
        candidate: usize,
        candidate_size: usize,
    ) -> usize {
        let Some(carrier_node) = self.aoff_search(self.aoff_carrier_root.get(), need) else {
            return 0;
        };
        let crr = self.crr(carrier_node - MBC_HEADER);
        let Some(blk) = self.aoff_search(crr.aoff_root().get(), need) else {
            return 0;
        };
        if candidate != 0 {
            debug_assert!(candidate_size >= need);
            let order = crr.load(crr.start() + AOFF_BLK_ORDER_WORD * WORD);
            // Port of cmp_cand_blk, erl_ao_firstfit_alloc.c, OTP-29.1.1.
            let mut candidate_wins = candidate < blk;
            if order != 1 {
                let candidate_header = self.list_word(candidate, 0);
                let (base, candidate_block_size) = if candidate_header & FREE == 0 {
                    (
                        ablk_to_mbc(candidate, candidate_header),
                        candidate_header & MBC_ABLK_SZ_MASK,
                    )
                } else {
                    (
                        self.fblk_to_mbc(candidate).start(),
                        candidate_header & MBC_FBLK_SZ_MASK,
                    )
                };
                if base == self.fblk_to_mbc(blk).start() {
                    let size = self.fblk_size(blk);
                    if candidate_block_size != size || order == 3 {
                        candidate_wins = candidate_block_size < size;
                    }
                }
            }
            if candidate_wins {
                return 0;
            }
        }
        self.aoff_unlink_free_block(blk);
        blk
    }

    /// Port of aoff_unlink_free_block, erl_ao_firstfit_alloc.c:533, OTP-29.1.1.
    #[inline(never)]
    pub(super) fn aoff_unlink_free_block(&mut self, node: usize) {
        let crr = self.fblk_to_mbc(node);
        let order = crr.load(crr.start() + AOFF_BLK_ORDER_WORD * WORD);
        let deleted = self.unlink_tree_node::<true>(crr.aoff_root(), node, order == 3);
        if deleted {
            self.aoff_lower_carrier_max(crr);
        }
    }
}

/// `aoff_creating_mbc`, the aoff strategies' `creating_mbc`.
// Port of erts/emulator/beam/erl_ao_firstfit_alloc.c (aoff_creating_mbc), OTP-29.1.1.
pub(super) extern "C" fn aoff_creating_mbc(allctr: usize, crr: usize) {
    crate::raw::with_allctr_carrier(allctr, crr, |state, crr| state.aoff_creating_mbc(crr));
}
