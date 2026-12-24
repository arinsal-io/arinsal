//! List based free blocks and the choice of a free block per strategy.
//! Port of erts/emulator/beam/erl_afit_alloc.c, erl_goodfit_alloc.c and erl_bestfit_alloc.c, OTP-29.1.1.

use super::goodfit::goodfit_bucket;
use super::layout::{LIST_NEXT_WORD, LIST_NODE_SIZE, LIST_PREV_WORD, MBC_FBLK_SZ_MASK};
use super::strategy::Strategy;
use super::{AllctrState, FF_AOBF, FF_BF, WORD};
use crate::raw::{CarrierRef, WordView};

/// Intrusive GoodFit bucket or AFit free list whose links live in the free blocks.
#[derive(Clone, Copy)]
pub(super) enum FreeListId {
    Bucket(usize),
    Afit,
}

impl AllctrState {
    #[inline(always)]
    fn list_head(&self, list: FreeListId) -> usize {
        match list {
            FreeListId::Bucket(index) => self.goodfit_heads[index],
            FreeListId::Afit => self.afit_head,
        }
    }

    #[inline(always)]
    fn set_list_head(&mut self, list: FreeListId, node: usize) {
        match list {
            FreeListId::Bucket(index) => self.goodfit_heads[index] = node,
            FreeListId::Afit => self.afit_head = node,
        }
    }

    /// Port of link_free_block, erl_goodfit_alloc.c:440 and erl_afit_alloc.c:150, OTP-29.1.1.
    #[inline(always)]
    fn list_push_front(&mut self, list: FreeListId, node: usize) {
        let head = self.list_head(list);
        self.set_list_word(node, LIST_PREV_WORD, 0);
        self.set_list_word(node, LIST_NEXT_WORD, head);
        if head != 0 {
            self.set_list_word(head, LIST_PREV_WORD, node);
        }
        self.set_list_head(list, node);
    }

    /// Port of unlink_free_block, erl_goodfit_alloc.c:461 and erl_afit_alloc.c:166, OTP-29.1.1.
    #[inline(always)]
    fn list_remove(&mut self, list: FreeListId, node: usize) {
        let prev = self.list_word(node, LIST_PREV_WORD);
        let next = self.list_word(node, LIST_NEXT_WORD);
        if prev == 0 {
            assert_eq!(self.list_head(list), node);
            self.set_list_head(list, next);
        } else {
            self.set_list_word(prev, LIST_NEXT_WORD, next);
        }
        if next != 0 {
            self.set_list_word(next, LIST_PREV_WORD, prev);
        }
    }

    pub(super) fn list_nodes(&self, list: FreeListId) -> Vec<usize> {
        let mut nodes = Vec::new();
        let mut node = self.list_head(list);
        while node != 0 {
            nodes.push(node);
            node = self.word_at(node, LIST_NEXT_WORD);
        }
        nodes
    }

    #[inline(always)]
    pub(super) fn link_free_in(&mut self, crr: CarrierRef, node: usize, size: usize) {
        (self.link_free_block)(self, crr, node, size)
    }

    // Port of erts/emulator/beam/erl_afit_alloc.c (get_free_block), OTP-29.1.1.
    pub(super) fn afit_get_free_block(
        &mut self,
        size: usize,
        candidate: usize,
        candidate_size: usize,
    ) -> usize {
        debug_assert!(candidate == 0 || candidate_size >= size);
        let head = self.afit_head;
        if head == 0 || self.fblk_size(head) < size {
            return 0;
        }
        let next = self.list_word(head, LIST_NEXT_WORD);
        self.afit_head = next;
        if next != 0 {
            self.set_list_word(next, LIST_PREV_WORD, 0);
        }
        head
    }

    // Port of erts/emulator/beam/erl_afit_alloc.c (link_free_block), OTP-29.1.1.
    pub(super) fn afit_link_free_block(&mut self, _crr: CarrierRef, node: usize, size: usize) {
        let head = self.afit_head;
        let next = if head != 0 && self.fblk_size(head) > size {
            let next = self.list_word(head, LIST_NEXT_WORD);
            self.set_list_word(node, LIST_NEXT_WORD, next);
            self.set_list_word(node, LIST_PREV_WORD, head);
            self.set_list_word(head, LIST_NEXT_WORD, node);
            next
        } else {
            self.set_list_word(node, LIST_NEXT_WORD, head);
            self.set_list_word(node, LIST_PREV_WORD, 0);
            self.afit_head = node;
            head
        };
        if next != 0 {
            self.set_list_word(next, LIST_PREV_WORD, node);
        }
    }

    // Port of erts/emulator/beam/erl_afit_alloc.c (unlink_free_block), OTP-29.1.1.
    pub(super) fn afit_unlink_free_block(&mut self, node: usize) {
        self.list_remove(FreeListId::Afit, node);
    }

    pub(super) fn link_non_aoff_free_block(&mut self, _crr: CarrierRef, node: usize, size: usize) {
        if self.strategy == Strategy::GoodFit {
            let bucket = goodfit_bucket(size, self.goodfit_interval_d);
            self.bucket_mask.set(bucket);
            self.list_push_front(FreeListId::Bucket(bucket), node);
            return;
        }
        self.insert_tree_node::<false>(
            &self.free_root,
            node,
            size,
            if self.strategy == Strategy::BestFit {
                FF_BF
            } else {
                FF_AOBF
            },
        );
    }

    /// The free block a request of `need` bytes takes in a non-AOFF strategy.
    /// Port of goodfit_get_free_block,
    /// erl_goodfit_alloc.c:393; afit_get_free_block, erl_afit_alloc.c:123; and
    /// bf_get_free_block / aobf_get_free_block, erl_bestfit_alloc.c:657-865, OTP-29.1.1.
    /// Reached as `allctr->get_free_block`, a field of `Allctr_t` in erl_alloc_util.h.
    #[inline]
    pub fn choose_free(&self, need: usize) -> Option<usize> {
        if self.strategy == Strategy::Afit {
            let head = self.afit_head;
            if head == 0 || self.fblk_size(head) < need {
                return None;
            }
            return Some(head);
        }
        if self.strategy == Strategy::GoodFit {
            let blk = self.gf_find_free_block(need);
            return (blk != 0).then_some(blk);
        }
        let mut current = self.free_root.get();
        let mut best = 0;
        while current != 0 {
            let node = self.tn::<false>(current);
            if node.size() < need {
                current = node.right();
            } else {
                best = current;
                current = node.left();
            }
        }
        if best == 0 {
            return None;
        }
        if self.strategy == Strategy::BestFit {
            let next = self.tn::<false>(best).next();
            if next != 0 {
                best = next;
            }
        }
        Some(best)
    }

    /// Mirrors each allocator's `get_free_block(size, cand_blk, cand_size)` callback when
    /// `mbc_realloc` compares an external free block with its contiguous candidate.
    // Port of erl_alloc_util.c (`mbc_realloc`) and the strategy callbacks in erl_afit_alloc.c,
    // erl_goodfit_alloc.c, erl_bestfit_alloc.c, and erl_ao_firstfit_alloc.c, OTP-29.1.1.
    pub(super) fn get_non_aoff_free_block(
        &mut self,
        need: usize,
        candidate: usize,
        candidate_size: usize,
    ) -> usize {
        let Some(free) = self.choose_free(need) else {
            return 0;
        };
        let free_size = self.fblk_size(free);
        if candidate != 0 {
            let candidate_wins = match self.strategy {
                Strategy::GoodFit | Strategy::BestFit => candidate_size <= free_size,
                Strategy::AddressOrderBestFit => (candidate_size, candidate) < (free_size, free),
                _ => unreachable!(),
            };
            if candidate_wins {
                return 0;
            }
        }
        self.unlink_non_aoff_free_block(free);
        free
    }

    /// `MBC_FBLK_SZ` of the free block `blk`.
    #[inline(always)]
    pub(super) fn fblk_size(&self, blk: usize) -> usize {
        self.list_word(blk, 0) & MBC_FBLK_SZ_MASK
    }

    /// Word `word` of the free list block `node` (`GFFreeBlock_t` / `AFFreeBlock_t`).
    #[inline(always)]
    pub(super) fn list_word(&self, node: usize, word: usize) -> usize {
        WordView::new(node as *mut u64, LIST_NODE_SIZE / WORD)
            .read_word(word)
            .expect("free list block word") as usize
    }

    #[inline(always)]
    fn set_list_word(&mut self, node: usize, word: usize, value: usize) {
        let written =
            WordView::new(node as *mut u64, LIST_NODE_SIZE / WORD).write_word(word, value as u64);
        debug_assert!(written);
    }

    /// Port of `bf_unlink_free_block` and `tree_delete`, `erl_bestfit_alloc.c:399-433,780-806`, OTP-29.1.1.
    pub(super) fn unlink_non_aoff_free_block(&mut self, node: usize) {
        if self.strategy == Strategy::GoodFit {
            let size = self.fblk_size(node);
            let index = goodfit_bucket(size, self.goodfit_interval_d);
            self.list_remove(FreeListId::Bucket(index), node);
            if self.goodfit_heads[index] == 0 {
                self.bucket_mask.unset(index);
            }
            return;
        }
        self.unlink_tree_node::<false>(&self.free_root, node, self.strategy == Strategy::BestFit);
    }
}
