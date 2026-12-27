//! The consistency checks of an instance.
//! Port of erts/emulator/beam/erl_alloc_util.c (check_blk_carrier, erts_alcu_check_*), OTP-29.1.1.

use super::free_block::FreeListId;
use super::layout::{
    BF_NEXT_WORD, CARRIER_ALLCTR_WORD, CRR_ALCTR_FLG_HOMECOMING, SACRR_UNIT_MASK, SBC_BLK_HDR_FLG,
    TREE_FLAGS_WORD, TREE_LEFT_WORD, TREE_NODE, TREE_PARENT_WORD, TREE_RIGHT_WORD, ablk_to_mbc,
    crr_allctr_word,
};
use super::strategy::{Strategy, is_aoff};
use super::{ALLOCATOR_COUNT, AllctrState, HashSet, WORD, percent_limit};
use crate::raw::{CarrierRef, WordView};
use crate::typed::allocator_abort;

impl AllctrState {
    /// Checks block chains, footer/header agreement, allocation ownership, and free index.
    // Port of `check_blk_carrier`, erl_alloc_util.c, OTP-29.1.1.
    pub fn validate(&self) {
        let mut free = HashSet::default();
        let mut cached = self.cached_blocks();
        let mut count = [0usize; 2];
        let mut bytes = [0usize; 2];
        for (list, sbc) in [(self.mbc_list, false), (self.sbc_list, true)] {
            let mut prev = 0;
            for c in self.carriers_of(list) {
                if c.prev() != prev || c.is_sbc() != sbc {
                    allocator_abort("Invalid carrier list link or type");
                }
                prev = c.start();
            }
            if list.last != prev {
                allocator_abort("Invalid carrier list tail");
            }
        }
        if self.look_at != 0
            && !self
                .carriers_of(self.mbc_list)
                .iter()
                .any(|c| c.start() == self.look_at && c.size() != 0)
        {
            allocator_abort("Invalid carrier of the look at free pages");
        }
        for c in self.all_carriers() {
            let sbc = c.is_sbc();
            let base = c.start();
            let end = base + c.size();
            let mut pos = c.first_blk(self.mbc_header_size());
            // A carrier fetched back from the pool keeps HOMECOMING until its marker is dequeued.
            let owner = WordView::new(base as *mut u64, CARRIER_ALLCTR_WORD + 1)
                .read_word(CARRIER_ALLCTR_WORD)
                .map(|word| word & !(CRR_ALCTR_FLG_HOMECOMING as u64));
            if (!sbc && (base & !SACRR_UNIT_MASK) != 0)
                || owner != Some(crr_allctr_word(self.owner_address(), 0))
            {
                allocator_abort("Invalid carrier alignment or owner");
            }
            let mut previous_free = false;
            let mut carrier_bytes = 0;
            let mut carrier_blocks = 0;
            let mut carrier_cached = false;
            while pos < end {
                let b = self.blk_in(c, pos);
                if b.size < self.min_block_size || pos + b.size > end {
                    allocator_abort("Invalid block size in carrier");
                }
                let h = c.load(pos);
                if (sbc && h & SBC_BLK_HDR_FLG != SBC_BLK_HDR_FLG)
                    || (!sbc && b.prev_free != previous_free)
                    || (!sbc && previous_free && !b.allocated)
                {
                    allocator_abort("Invalid block flags in carrier");
                }
                previous_free = !b.allocated;
                if !b.allocated && !sbc {
                    free.insert(pos);
                    if c.load(pos + WORD) != base {
                        allocator_abort("Invalid free block carrier pointer");
                    }
                    if !b.last && c.load(pos + b.size - WORD) != b.size {
                        allocator_abort("Invalid free block size footer");
                    }
                } else {
                    if !sbc && ablk_to_mbc(pos, h) != base {
                        allocator_abort("Invalid allocated block carrier offset");
                    }
                    if cached.remove(&pos) {
                        carrier_cached = true;
                        pos += b.size;
                        if b.last {
                            break;
                        }
                        continue;
                    }
                    count[usize::from(sbc)] += 1;
                    bytes[usize::from(sbc)] += b.size;
                    carrier_bytes += b.size;
                    carrier_blocks += 1;
                }
                pos += b.size;
                if b.last {
                    if !sbc && pos != end {
                        allocator_abort("Last block does not end at carrier boundary");
                    }
                    break;
                }
            }
            if !sbc && pos != end {
                allocator_abort("Block chain does not reach carrier boundary");
            }
            if !sbc
                && (carrier_bytes != c.blocks_size()
                    || (0..ALLOCATOR_COUNT)
                        .map(|ix| c.blocks_stat_ix(ix))
                        .fold((0, 0), |(n, b), (cn, cb)| (n + cn, b + cb))
                        != (carrier_blocks, carrier_bytes))
            {
                allocator_abort("Invalid carrier block statistics");
            }
            if carrier_cached && carrier_blocks == 0 && base != self.main_carrier {
                allocator_abort("Carrier held by cached blocks");
            }
        }
        if !cached.is_empty() {
            allocator_abort("Cached block outside the carriers of the instance");
        }
        if self.abandon_limit != percent_limit(self.cstats(false).curr().size, self.options.acul) {
            allocator_abort("Invalid carrier abandonment limit");
        }
        if free != self.tree_free_blocks()
            || (0..2).any(|class| {
                let cs = self.cstats(class == 1);
                let curr = (0..ALLOCATOR_COUNT).map(|ix| cs.blocks_curr(ix));
                count[class] != curr.clone().map(|b| b.no).sum::<usize>()
                    || bytes[class] != curr.map(|b| b.size).sum::<usize>()
            })
        {
            allocator_abort("Invalid free index or allocator block statistics");
        }
        if is_aoff(self.strategy) {
            // A multiblock carrier is in the carrier tree exactly while it is in `mbc_list`.
            let mut in_tree = HashSet::default();
            self.carrier_tree_nodes(self.aoff_carrier_root.get(), &mut in_tree);
            let mbcs: Vec<CarrierRef> = self
                .carriers_of(self.mbc_list)
                .into_iter()
                .filter(|c| c.size() > 0)
                .collect();
            if in_tree.len() != mbcs.len() {
                allocator_abort("Carrier tree does not match the MBC list");
            }
            for crr in mbcs {
                let root = crr.aoff_root().get();
                self.validate_aoff_tree(root, 0, None, None, false);
                let largest = if root == 0 {
                    0
                } else {
                    self.node_word(root, TREE_FLAGS_WORD) >> 32
                };
                if !in_tree.contains(&crr.aoff_tree_node())
                    || self.tn::<true>(crr.aoff_tree_node()).size() != largest
                {
                    allocator_abort("Invalid carrier tree node or maximum free block size");
                }
            }
            self.validate_aoff_tree(self.aoff_carrier_root.get(), 0, None, None, true);
        }
    }

    /// The nodes of the aoff carrier tree under `node`, for the validator.
    fn carrier_tree_nodes(&self, node: usize, out: &mut HashSet<usize>) {
        if node == 0 {
            return;
        }
        if !out.insert(node) {
            allocator_abort("Repeated node in carrier tree");
        }
        self.carrier_tree_nodes(self.node_word(node, TREE_LEFT_WORD), out);
        self.carrier_tree_nodes(self.node_word(node, TREE_RIGHT_WORD), out);
    }

    // Port of `check_tree`, erl_ao_firstfit_alloc.c, OTP-29.1.1.
    fn validate_aoff_tree(
        &self,
        node: usize,
        parent: usize,
        lower: Option<(usize, usize)>,
        upper: Option<(usize, usize)>,
        carrier_tree: bool,
    ) -> (usize, usize) {
        if node == 0 {
            return (1, 0);
        }
        let node_carrier = self.is_aoff_carrier_node(node);
        let has_tree_flag = self.node_word(node, TREE_FLAGS_WORD) as u32 & TREE_NODE as u32 != 0;
        let blk_flavor = self.strategy.blk_flavor();
        let expected_tree_flag = blk_flavor == Strategy::AoffCbf && !carrier_tree;
        if node_carrier != carrier_tree
            || self.node_word(node, TREE_PARENT_WORD) != parent
            || has_tree_flag != expected_tree_flag
        {
            allocator_abort("Invalid address-order tree node or parent");
        }
        let size = self.tn::<true>(node).size();
        // cmp_blocks: an FF_AGEFF carrier tree is ordered by birth time, then address.
        let key = if carrier_tree && self.strategy.is_ageff() {
            (self.node_word(node, BF_NEXT_WORD), node)
        } else if carrier_tree || blk_flavor == Strategy::Aoff {
            (0, node)
        } else if blk_flavor == Strategy::AoffCbf {
            (size, 0)
        } else {
            (size, node)
        };
        if lower.is_some_and(|bound| key <= bound) || upper.is_some_and(|bound| key >= bound) {
            allocator_abort("Invalid address-order tree ordering");
        }
        let left = self.node_word(node, TREE_LEFT_WORD);
        let right = self.node_word(node, TREE_RIGHT_WORD);
        let red = self.is_red(node);
        if red && (self.is_red(left) || self.is_red(right)) {
            allocator_abort("Consecutive red nodes in address-order tree");
        }
        let (left_height, left_max) =
            self.validate_aoff_tree(left, node, lower, Some(key), carrier_tree);
        let (right_height, right_max) =
            self.validate_aoff_tree(right, node, Some(key), upper, carrier_tree);
        let max_size = size.max(left_max).max(right_max);
        if left_height != right_height || self.node_word(node, TREE_FLAGS_WORD) >> 32 != max_size {
            allocator_abort("Invalid address-order tree height or maximum free block size");
        }
        (left_height + usize::from(!red), max_size)
    }

    // Checks the free indexes as `check_tree` / `check_block` do in erl_bestfit_alloc.c,
    // erl_ao_firstfit_alloc.c and erl_goodfit_alloc.c, OTP-29.1.1.
    fn tree_free_blocks(&self) -> HashSet<usize> {
        fn walk(
            allocator: &AllctrState,
            node: usize,
            parent: usize,
            lower: Option<(usize, usize)>,
            upper: Option<(usize, usize)>,
            seen: &mut HashSet<usize>,
        ) -> usize {
            if node == 0 {
                return 1;
            }
            if !seen.insert(node) {
                allocator_abort("Repeated node in free block tree");
            }
            let block = allocator.blk(node);
            if block.allocated
                || allocator.node_word(node, TREE_PARENT_WORD) != parent
                || (allocator.node_word(node, TREE_FLAGS_WORD) & TREE_NODE != 0)
                    != matches!(
                        allocator.strategy.blk_flavor(),
                        Strategy::BestFit | Strategy::AoffCbf
                    )
            {
                allocator_abort("Invalid free block tree node or parent");
            }
            let key = match allocator.strategy.blk_flavor() {
                Strategy::Aoff => (0, node),
                Strategy::AoffCbf => (block.size, 0),
                _ => (block.size, node),
            };
            if lower.is_some_and(|bound| key <= bound) || upper.is_some_and(|bound| key >= bound) {
                allocator_abort("Invalid free block tree ordering");
            }
            let left = allocator.node_word(node, TREE_LEFT_WORD);
            let right = allocator.node_word(node, TREE_RIGHT_WORD);
            let red = allocator.is_red(node);
            if red && (allocator.is_red(left) || allocator.is_red(right)) {
                allocator_abort("Consecutive red nodes in free block tree");
            }
            if matches!(
                allocator.strategy.blk_flavor(),
                Strategy::BestFit | Strategy::AoffCbf
            ) {
                let mut list = allocator.node_word(node, BF_NEXT_WORD);
                let mut previous = node;
                while list != 0 {
                    if !seen.insert(list) {
                        allocator_abort("Repeated node in same-size free block list");
                    }
                    let entry = allocator.blk(list);
                    if entry.allocated
                        || entry.size != block.size
                        || allocator.node_word(list, TREE_FLAGS_WORD) & TREE_NODE != 0
                        || allocator.node_word(list, TREE_PARENT_WORD) != previous
                    {
                        allocator_abort("Invalid same-size free block list node");
                    }
                    previous = list;
                    list = allocator.node_word(list, BF_NEXT_WORD);
                }
            }
            let left_height = walk(allocator, left, node, lower, Some(key), seen);
            let right_height = walk(allocator, right, node, Some(key), upper, seen);
            if left_height != right_height {
                allocator_abort("Invalid free block tree height");
            }
            left_height + usize::from(!red)
        }
        let mut seen = HashSet::default();
        match self.strategy {
            Strategy::GoodFit => {
                let mut nodes = HashSet::default();
                for bucket in 0..self.goodfit_heads.len() {
                    for node in self.list_nodes(FreeListId::Bucket(bucket)) {
                        if !nodes.insert(node) {
                            allocator_abort("Repeated node in goodfit free block lists");
                        }
                    }
                }
                return nodes;
            }
            Strategy::Afit => {
                let nodes = self.list_nodes(FreeListId::Afit);
                let set = nodes.iter().copied().collect::<HashSet<_>>();
                if set.len() != nodes.len() {
                    allocator_abort("Repeated node in afit free block list");
                }
                return set;
            }
            _ => {}
        }
        let roots: Vec<usize> = if is_aoff(self.strategy) {
            self.carriers_of(self.mbc_list)
                .into_iter()
                .filter(|c| c.size() > 0)
                .map(|carrier| carrier.aoff_root().get())
                .collect()
        } else {
            vec![self.free_root.get()]
        };
        for root in roots {
            if root != 0 && self.is_red(root) {
                allocator_abort("Red root in free block tree");
            }
            walk(self, root, 0, None, None, &mut seen);
        }
        seen
    }
}
