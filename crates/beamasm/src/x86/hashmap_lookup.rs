//! The search for an immediate key in a map of more than 32 keys: its hash and the walk down the
//! tree, for map patterns and `map_get/2`.
//!
//! Beyond erts: takes the place of `emit_internal_hash_helper` and `emit_hashmap_get_element` of
//! erts/emulator/beam/jit/x86/instr_map.cpp:41-212, OTP-29.1.1. The hash and the tree are those of
//! erts; `docs/runtime/map-lookup.md` describes the walk.

use arinsal_x64::enc::{CondCode, Gp, Mem, qword_ptr, word_ptr};

use super::beam_asm::register::{ARG1, ARG2, ARG3, ARG4, ARG5, ARG6, RET, RETB, RETD, TMP1};
use super::beam_asm::{
    TAG_PRIMARY_BOXED, TAG_PRIMARY_LIST, emit_boxed_val, get_car_ref, get_cdr_ref,
};
use super::beam_asm_global::BeamGlobalAssembler;

/// `HAMT_HEADER_SHIFT`: the bitmap of a node is the upper half of its 32-bit header.
const BITMAP_SHIFT: i64 = 16;
/// `_TAG_HEADER_MASK`; it is zero in the header of a collision node, a tuple.
const TAG_HEADER_MASK: i64 = 0x3f;
const FULL_BITMAP: i64 = 0xffff;
/// Expected keys below a node from which all of its 16 slots are in use: with 128 keys one is
/// empty in 0.5 % of the nodes.
const FULL_NODE_KEYS: i64 = 128;
/// Expected keys below a node from which a child is a node rather than a leaf: 95 % with 48 keys.
const INNER_CHILD_KEYS: i64 = 48;
/// Levels that can be read as full nodes. The fifth would need 8 million keys.
const FULL_LEVELS: i64 = 4;

/// Node and slot offsets from a boxed pointer whose first child is `index` 1.
fn child(node: Gp, index: Gp) -> Mem {
    Mem::base_index(node, index, 3, -i32::from(TAG_PRIMARY_BOXED), 8)
}

impl BeamGlobalAssembler {
    /// The hash of the immediate key in ARG2 to ARG3 (`erts_internal_hash`); clobbers ARG4 and
    /// ARG6.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:41-103 (emit_internal_hash_helper),
    // OTP-29.1.1, with the multiplication that has one result.
    pub(crate) fn emit_internal_hash_helper(&mut self) {
        let (key, hash, high, factor) = (ARG2, ARG3, ARG4, ARG6);
        self.asm.emit(|e| e.mov_rr(hash, key));
        for multiplier in [0xFF51_AFD7_ED55_8CCD, 0xC4CE_B9FE_1A85_EC53] {
            self.asm.emit(|e| e.mov_rr(high, hash));
            self.asm.emit(|e| e.shr_ri(high, 33));
            self.asm.emit(|e| e.xor_rr(hash, high));
            self.asm.mov_imm(factor, multiplier);
            self.asm.emit(|e| e.imul_rr(hash, factor));
        }
        self.asm.emit(|e| e.mov_rr(high, hash));
        self.asm.emit(|e| e.shr_ri(high, 33));
        self.asm.emit(|e| e.xor_rr(hash, high));
    }

    /// The slot of the child for the hash digit at bit `digit` of the complemented hash, into
    /// `index`: how many bits of the bitmap in RETD are set up to and including that of the digit.
    /// If the digit's own bit is clear, the key is not in the map, and any other child will do:
    /// its leaves have other keys. If there is no child up to the digit either, `one` leads to the
    /// first: every node has a child, but the word before it is no term, at the root the number
    /// of keys.
    fn emit_child_index(&mut self, index: Gp, digit: i64, one: Gp) {
        let hash = ARG3.r32();
        if digit == 0 {
            self.asm.emit(|e| e.mov_rr(index, hash));
        } else {
            self.asm.emit(|e| e.rorx_rri(index, hash, digit));
        }
        // 31 - digit, modulo the 32 bits of the shift.
        self.asm.emit(|e| e.or_ri(index, 16));
        self.asm.emit(|e| e.shlx_rrr(RETD, RETD, index));
        // Sets ZF if there is nothing to count.
        self.asm.emit(|e| e.popcnt_rr(index, RETD));
        self.asm.emit(|e| e.cmovcc_rr(CondCode::E, index, one));
    }

    /// The bitmap of the node in `node` to RETD.
    fn emit_node_bitmap(&mut self, node: Gp) {
        let upper_half = 2 - i32::from(TAG_PRIMARY_BOXED);
        self.asm
            .emit(|e| e.movzx_rm(RETD, word_ptr(node, upper_half)));
    }

    /// Searches the tree in ARG1 for the immediate key in ARG2 with the hash in ARG3 and the root's
    /// header in RETD. Returns the value in RET and ZF set if the key is there.
    // Replaces erts/emulator/beam/jit/x86/instr_map.cpp:106-212 (emit_hashmap_get_element),
    // OTP-29.1.1.
    pub(crate) fn emit_hashmap_get_element(&mut self) {
        let (node, key, hash, size) = (ARG1, ARG2, ARG3, TMP1.r32());
        let (index, slot, second) = (ARG4, ARG5, ARG6);
        // Takes the place of the size when the last comparison with it is done.
        let one = size;
        let boxed = i64::from(TAG_PRIMARY_BOXED);
        let list = i64::from(TAG_PRIMARY_LIST);
        let sparse = self.asm.new_label();
        let pair = self.asm.new_label();
        let leaf = self.asm.new_label();
        let not_leaf = self.asm.new_label();
        let node_loop = self.asm.new_label();
        let collision_node = self.asm.new_label();

        self.asm
            .emit(|e| e.mov_rm(size, emit_boxed_val(node, 8, 4)));
        self.asm.emit(|e| e.shr_ri(RETD, BITMAP_SHIFT));

        // The nodes that are full for a map of this size: the digit is the slot, and the next
        // node is known before the header of this one has been read.
        let ends: [_; FULL_LEVELS as usize] = std::array::from_fn(|_| self.asm.new_label());
        for (level, end) in (0..FULL_LEVELS).zip(ends) {
            self.asm
                .emit(|e| e.cmp_ri(size, FULL_NODE_KEYS << (4 * level)));
            self.asm.jcc(CondCode::B, end);
            self.asm.emit(|e| e.cmp_ri(RETD, FULL_BITMAP));
            self.asm.jcc(CondCode::NE, end);
            if level == 0 {
                self.asm.emit(|e| e.mov_rr(index, hash));
            } else {
                self.asm.emit(|e| e.rorx_rri(index, hash, 4 * level));
            }
            self.asm.emit(|e| e.and_ri(index.r32(), 0xf));
            // The root has a size word between its header and its children.
            let first = if level == 0 { 16 } else { 8 };
            let slot = Mem::base_index(node, index, 3, first - i32::from(TAG_PRIMARY_BOXED), 8);
            self.asm.emit(|e| e.mov_rm(node, slot));
            self.asm.emit(|e| e.test_ri(node.r8(), boxed));
            self.asm.jcc(CondCode::E, leaf);
            self.emit_node_bitmap(node);
        }
        self.asm.emit(|e| e.shr_ri(hash, 4 * FULL_LEVELS));
        self.asm
            .emit(|e| e.cmp_ri(size, INNER_CHILD_KEYS << (4 * FULL_LEVELS)));
        self.asm.short_jmp(sparse);
        for (level, end) in (0..FULL_LEVELS).zip(ends).skip(1) {
            self.asm.bind(end);
            self.asm.emit(|e| e.shr_ri(hash, 4 * level));
            self.asm
                .emit(|e| e.cmp_ri(size, INNER_CHILD_KEYS << (4 * level)));
            self.asm.short_jmp(sparse);
        }
        self.asm.bind(ends[0]);
        self.asm.emit(|e| e.add_ri(node, 8));
        self.asm.emit(|e| e.cmp_ri(size, INNER_CHILD_KEYS));

        // One level whose child is very likely a node.
        self.asm.bind(sparse);
        // Both leave the flags of the comparison alone.
        self.asm.emit(|e| e.not_r(hash));
        self.asm.emit(|e| e.mov_ri(one, 1));
        self.asm.short_jcc(CondCode::B, pair);
        self.emit_child_index(index.r32(), 0, one);
        self.asm.emit(|e| e.mov_rm(node, child(node, index)));
        self.asm.emit(|e| e.shr_ri(hash, 4));
        self.asm.emit(|e| e.test_ri(node.r8(), boxed));
        self.asm.short_jcc(CondCode::E, leaf);
        self.emit_node_bitmap(node);

        // Two levels without a branch on the kind of the first child, which nothing can predict:
        // the second step leaves a leaf where it is.
        self.asm.bind(pair);
        self.emit_child_index(index.r32(), 0, one);
        self.asm.emit(|e| e.lea(slot, child(node, index)));
        self.asm.emit(|e| e.mov_rm(node, child(node, index)));
        // Of a leaf these are bits of the key, and the index is not used.
        self.emit_node_bitmap(node);
        self.emit_child_index(second.r32(), 4, one);
        self.asm.emit(|e| e.lea(second, child(node, second)));
        self.asm.emit(|e| e.test_ri(node.r8(), boxed));
        self.asm.emit(|e| e.cmovcc_rr(CondCode::E, second, slot));
        self.asm.emit(|e| e.mov_rm(node, qword_ptr(second, 0)));
        self.asm.emit(|e| e.test_ri(node.r8(), list));
        self.asm.short_jcc(CondCode::E, not_leaf);

        self.asm.bind(leaf);
        self.asm.emit(|e| e.cmp_mr(get_car_ref(node, 8), key));
        self.asm.emit(|e| e.mov_rm(RET, get_cdr_ref(node, 8)));
        self.asm.emit(|e| e.ret());

        // The levels below, one at a time.
        self.asm.bind(not_leaf);
        self.asm.emit(|e| e.shr_ri(hash, 8));
        self.asm.bind(node_loop);
        self.asm
            .emit(|e| e.mov_rm(RETD, emit_boxed_val(node, 0, 4)));
        self.asm.emit(|e| e.test_ri(RETB, TAG_HEADER_MASK));
        self.asm.short_jcc(CondCode::E, collision_node);
        self.asm.emit(|e| e.shr_ri(RETD, BITMAP_SHIFT));
        self.emit_child_index(index.r32(), 0, one);
        self.asm.emit(|e| e.mov_rm(node, child(node, index)));
        self.asm.emit(|e| e.shr_ri(hash, 4));
        self.asm.emit(|e| e.test_ri(node.r8(), list));
        self.asm.short_jcc(CondCode::NE, leaf);
        self.asm.short_jmp(node_loop);

        // A tuple of leaves.
        self.asm.bind(collision_node);
        self.asm.emit(|e| e.shr_ri(RETD, 6));
        let linear_loop = self.asm.new_label();
        let found = self.asm.new_label();
        self.asm.bind(linear_loop);
        self.asm.emit(|e| e.mov_rm(slot, child(node, RET)));
        self.asm.emit(|e| e.cmp_mr(get_car_ref(slot, 8), key));
        self.asm.short_jcc(CondCode::E, found);
        self.asm.emit(|e| e.dec_r(RETD));
        self.asm.short_jcc(CondCode::NE, linear_loop);
        self.asm.emit(|e| e.or_ri(RETD, 1));
        self.asm.emit(|e| e.ret());
        self.asm.bind(found);
        self.asm.emit(|e| e.mov_rm(RET, get_cdr_ref(slot, 8)));
        self.asm.emit(|e| e.ret());
    }
}
