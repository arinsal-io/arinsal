//! Port of erts/emulator/beam/jit/x86/instr_map.cpp: map instructions and their shared fragments,
//! OTP-29.1.1.

use crate::common::args::Type;
use arinsal_x64::enc::{self as enc, CondCode, Gp, Mem, byte_ptr, qword_ptr};

use crate::common::args::{
    ArgConstant, ArgLabel, ArgLambda, ArgLiteral, ArgRegister, ArgSource, ArgVal, ArgWord,
    ArgXRegister, Relation, memory_relation,
};
use crate::common::types::{BeamModuleAssemblerCommon, type_id};

use super::beam_asm::register::{
    ARG1, ARG2, ARG2D, ARG3, ARG4, ARG4D, ARG5, ARG5D, ARG6, ARG6D, C_P, E, HTOP, RET, RETB, RETD,
};
use super::beam_asm::{
    BeamAssembler, CpuFeature, TAG_PRIMARY_LIST, TAG_PRIMARY_MASK, Update, emit_boxed_val,
    get_arg_ref, get_car_ref, get_cdr_ref, get_x_ref_at, process, process_ref, tmp_mem_q,
};
use super::beam_asm_global::{BeamGlobalAssembler, GlobalLabels};
use super::beam_asm_module::BeamModuleAssembler;
use super::rt::{
    addr, beam_jit_get_map_elements, erts_gc_new_map, erts_gc_update_map_assoc,
    erts_gc_update_map_assoc_linear, erts_gc_update_map_assoc_owned, erts_gc_update_map_exact,
    erts_gc_update_map_exact_linear, erts_gc_update_map_exact_owned, erts_maps_put,
    erts_maps_put_linear, erts_maps_put_owned, erts_maps_update, erts_maps_update_linear,
    erts_maps_update_owned, get_map_element, get_map_element_hash,
};

// erl_term.h / erl_map.h: the map header's type and subtype fields.
const TAG_PRIMARY_BOXED: i64 = 0x2;
const HEADER_ARITY_OFFS: i64 = 6;
const HEADER_MAP_SUBTAG_MASK: i64 = (3 << HEADER_ARITY_OFFS) | 0x3c;
const HAMT_SUBTAG_HEAD_FLATMAP: i64 = 0x2c;
const MAP_HEADER_FLATMAP: u64 = 0x12c;
const MAP_HEADER_FLATMAP_SZ: u64 = 3;
const FLATMAP_SIZE_OFFSET: i32 = 8;
const FLATMAP_KEYS_OFFSET: i32 = 16;
const FLATMAP_VALUES_OFFSET: i32 = 24;
const SCRATCH_X_REG: u32 = 1023;
const HAMT_HEADER_SHIFT: i64 = 16;
const HAMT_MAX_LEVEL: i64 = 16;

impl BeamGlobalAssembler {
    /// Hashes a key with the same two multiply/xor rounds used by `erts_internal_hash`.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:41-103 (emit_internal_hash_helper),
    // OTP-29.1.1.
    pub(crate) fn emit_internal_hash_helper(&mut self) {
        let key = ARG2;
        let key_hash = ARG3;
        if key == enc::RDX {
            self.asm.emit(|e| e.mov_mr(tmp_mem_q(0), enc::RDX));
        } else {
            assert_eq!(key_hash, enc::RDX);
        }

        self.asm.emit(|e| e.mov_rr(ARG4, ARG2));
        self.asm.emit(|e| e.shr_ri(ARG4, 33));
        self.asm.emit(|e| e.mov_rr(enc::RDX, ARG2));
        self.asm.emit(|e| e.xor_rr(enc::RDX, ARG4));
        self.asm.mov_imm(ARG6, 0xFF51AFD7ED558CCD);
        self.asm.emit(|e| e.mulx_rrr(ARG4, enc::RDX, ARG6));

        self.asm.emit(|e| e.mov_rr(ARG4, enc::RDX));
        self.asm.emit(|e| e.shr_ri(ARG4, 33));
        self.asm.emit(|e| e.xor_rr(enc::RDX, ARG4));
        self.asm.mov_imm(ARG6, 0xC4CEB9FE1A85EC53);
        self.asm.emit(|e| e.mulx_rrr(ARG4, enc::RDX, ARG6));

        self.asm.emit(|e| e.mov_rr(ARG4, enc::RDX));
        self.asm.emit(|e| e.shr_ri(ARG4, 33));
        self.asm.emit(|e| e.xor_rr(enc::RDX, ARG4));

        if key == enc::RDX {
            self.asm.emit(|e| e.mov_rr(key_hash, enc::RDX));
            self.asm.emit(|e| e.mov_rm(key, tmp_mem_q(0)));
        }
    }

    /// Searches a hash-trie node and its collision tuple, returning the value in RET and the
    /// match status in ZF.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:106-212 (emit_hashmap_get_element),
    // OTP-29.1.1.
    pub(crate) fn emit_hashmap_get_element(&mut self) {
        let node_loop = self.asm.new_label();
        let node = ARG1;
        let key = ARG2;
        let key_hash = ARG3;
        let header_val = RETD;
        let index = ARG4D;
        let depth = ARG5D;

        self.asm.emit(|e| e.add_ri(node, 8));
        self.asm.mov_imm(depth, 0);
        self.asm.bind(node_loop);

        let done = self.asm.new_label();
        let leaf_node = self.asm.new_label();
        let skip_index_adjustment = self.asm.new_label();
        let collision_node = self.asm.new_label();

        self.asm.emit(|e| e.mov_rr(index, key_hash.r32()));
        self.asm.emit(|e| e.and_ri(index, 0xF));
        self.asm.emit(|e| e.shr_ri(key_hash, 4));
        self.asm.emit(|e| e.inc_r(depth));
        self.asm.emit(|e| e.sar_ri(header_val, HAMT_HEADER_SHIFT));
        self.asm.emit(|e| e.cmp_ri(header_val, -1));
        self.asm.short_jcc(CondCode::E, skip_index_adjustment);
        self.asm.emit(|e| e.bt_rr(header_val, index));
        self.asm.short_jcc(CondCode::AE, done);
        self.asm.emit(|e| e.bzhi_rrr(header_val, header_val, index));
        self.asm.emit(|e| e.popcnt_rr(index, header_val));
        self.asm.bind(skip_index_adjustment);

        let child = Mem::base_index(node, ARG4, 3, 8 - TAG_PRIMARY_BOXED as i32, 8);
        self.asm.emit(|e| e.mov_rm(node, child));
        self.asm.emit_ptr_val(node, node);
        self.asm
            .emit(|e| e.test_ri(node.r8(), i64::from(TAG_PRIMARY_MASK - TAG_PRIMARY_LIST)));
        self.asm.short_jcc(CondCode::E, leaf_node);
        self.asm
            .emit(|e| e.mov_rm(header_val, emit_boxed_val(node, 0, 4)));
        self.asm.emit(|e| e.test_ri(depth, HAMT_MAX_LEVEL - 1));
        self.asm.short_jcc(CondCode::NE, node_loop);
        self.asm.short_jmp(collision_node);

        self.asm.bind(leaf_node);
        self.asm.emit(|e| e.cmp_mr(get_car_ref(node, 8), key));
        self.asm.emit(|e| e.mov_rm(RET, get_cdr_ref(node, 8)));
        self.asm.bind(done);
        self.asm.emit(|e| e.ret());

        self.asm.bind(collision_node);
        self.asm.emit(|e| e.shr_ri(header_val, 6));
        self.asm.emit(|e| {
            // Asmjit infers address-size 32 from RETd for this qword memory operand.
            e.bytes.push(0x67);
            e.lea(ARG6D, qword_ptr(header_val.r64(), -1))
        });
        let linear_loop = self.asm.new_label();
        self.asm.bind(linear_loop);
        let leaf = Mem::base_index(node, ARG6, 3, 8 - TAG_PRIMARY_BOXED as i32, 8);
        self.asm.emit(|e| e.mov_rm(ARG3, leaf));
        self.asm.emit_ptr_val(ARG3, ARG3);
        self.asm.emit(|e| e.cmp_rm(key, get_car_ref(ARG3, 8)));
        self.asm.emit(|e| e.mov_rm(RET, get_cdr_ref(ARG3, 8)));
        self.asm.short_jcc(CondCode::E, done);
        self.asm.emit(|e| e.dec_r(ARG6D));
        self.asm.short_jcc(CondCode::NS, linear_loop);
        self.asm.emit(|e| e.ret());
    }

    /// Looks up a key in a flatmap, returning the value in RET and match status in ZF.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:215-238 (emit_flatmap_get_element),
    // OTP-29.1.1.
    pub(crate) fn emit_flatmap_get_element(&mut self) {
        let fail = self.asm.new_label();
        let loop_label = self.asm.new_label();
        self.asm
            .emit(|e| e.mov_rm(RETD, emit_boxed_val(ARG1, FLATMAP_SIZE_OFFSET, 4)));
        self.asm
            .emit(|e| e.mov_rm(ARG4, emit_boxed_val(ARG1, FLATMAP_KEYS_OFFSET, 8)));
        self.asm.emit_ptr_val(ARG4, ARG4);
        self.asm.bind(loop_label);
        self.asm.emit(|e| e.dec_r(RETD));
        self.asm.short_jcc(CondCode::L, fail);
        let candidate = Mem::base_index(ARG4, RET, 3, 8 - TAG_PRIMARY_BOXED as i32, 8);
        self.asm.emit(|e| e.cmp_rm(ARG2, candidate));
        self.asm.short_jcc(CondCode::NE, loop_label);
        self.asm.emit(|e| {
            e.mov_rm(
                RET,
                Mem::base_index(
                    ARG1,
                    RET,
                    3,
                    FLATMAP_VALUES_OFFSET - TAG_PRIMARY_BOXED as i32,
                    8,
                ),
            )
        });
        self.asm.bind(fail);
        self.asm.emit(|e| e.ret())
    }

    /// Gets a key from an immediate-key flatmap or from a HAMT, falling back to the runtime
    /// helper for non-immediate keys.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:349-393
    // (emit_i_get_map_element_shared), OTP-29.1.1.
    pub(crate) fn emit_i_get_map_element_shared(&mut self) {
        let generic = self.asm.new_label();
        let hashmap = self.asm.new_label();

        self.asm.emit(|e| e.mov_rr(RETD, ARG2D));
        self.asm.emit(|e| e.and_ri(RETB, 0x3));
        self.asm.emit(|e| e.cmp_ri(RETB, 0x3));
        self.asm.short_jcc(CondCode::NE, generic);

        self.asm.emit_ptr_val(ARG1, ARG1);
        self.asm
            .emit(|e| e.mov_rm(RETD, emit_boxed_val(ARG1, 0, 4)));
        self.asm.emit(|e| e.mov_rr(ARG4D, RETD));
        self.asm.emit(|e| e.and_ri(ARG4D, HEADER_MAP_SUBTAG_MASK));
        self.asm.emit(|e| e.cmp_ri(ARG4D, HAMT_SUBTAG_HEAD_FLATMAP));
        self.asm.short_jcc(CondCode::NE, hashmap);
        self.emit_flatmap_get_element();

        self.asm.bind(generic);
        self.asm.emit_enter_frame();
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.runtime_call(addr(get_map_element as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit_leave_frame();
        self.asm.emit_test_the_non_value(RET);
        self.asm.emit(|e| e.setcc_r(CondCode::NE, ARG1.r8()));
        self.asm.emit(|e| e.dec_r(ARG1.r8()));
        self.asm.emit(|e| e.ret());

        self.asm.bind(hashmap);
        self.emit_internal_hash_helper();
        self.emit_hashmap_get_element()
    }

    /// Gets a key using a compiler supplied hash, searching flatmaps or the HAMT directly.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:520-535
    // (emit_i_get_map_element_hash_shared), OTP-29.1.1.
    pub(crate) fn emit_i_get_map_element_hash_shared(&mut self) {
        let hashmap = self.asm.new_label();

        self.asm.emit_ptr_val(ARG1, ARG1);
        self.asm
            .emit(|e| e.mov_rm(RETD, emit_boxed_val(ARG1, 0, 4)));
        self.asm.emit(|e| e.mov_rr(ARG4D, RETD));
        self.asm.emit(|e| e.and_ri(ARG4D, HEADER_MAP_SUBTAG_MASK));
        self.asm.emit(|e| e.cmp_ri(ARG4D, HAMT_SUBTAG_HEAD_FLATMAP));
        self.asm.short_jcc(CondCode::NE, hashmap);
        self.emit_flatmap_get_element();

        self.asm.bind(hashmap);
        self.emit_hashmap_get_element()
    }

    /// `new_map_shared`: calls the GC-aware map constructor with the live X register array.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:240-253 (emit_new_map_shared),
    // OTP-29.1.1.
    pub(crate) fn emit_new_map_shared(&mut self) {
        self.asm.emit_enter_frame();
        let update = Update::REDUCTIONS.union(Update::HEAP_ALLOC);
        self.asm.emit_enter_runtime(update);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm.load_x_reg_array(ARG2);
        self.asm.runtime_call(addr(erts_gc_new_map as *const ()));
        self.asm.emit_leave_runtime(update);
        self.asm.emit_leave_frame();
        self.asm.emit(|e| e.ret());
    }

    /// `update_map_assoc_shared`: allocates an associative map update from embedded rodata.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:568-583
    // (emit_update_map_assoc_shared), OTP-29.1.1.
    pub(crate) fn emit_update_map_assoc_shared(&mut self) {
        self.update_map_call_shared(addr(erts_gc_update_map_assoc as *const ()));
    }

    /// Beyond erts: `update_map_assoc_owned_shared`, `update_map_assoc_shared` for an update
    /// proven to own its source (`map_ownership`).
    pub(crate) fn emit_update_map_assoc_owned_shared(&mut self) {
        self.update_map_call_shared(addr(erts_gc_update_map_assoc_owned as *const ()));
    }

    /// Beyond erts: `update_map_assoc_linear_shared`, the update of a linear fun that its token
    /// test did not refuse (`linear_update_map_assoc`); the caller operands follow the update
    /// vector.
    pub(crate) fn emit_update_map_assoc_linear_shared(&mut self) {
        self.update_map_call_shared(addr(erts_gc_update_map_assoc_linear as *const ()));
    }

    /// The body of the assoc update fragments: `function(c_p, ..)` with the X register array in
    /// ARG2, reductions and the heap saved around it.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:568-583
    // (emit_update_map_assoc_shared), OTP-29.1.1.
    fn update_map_call_shared(&mut self, function: usize) {
        self.asm.emit_enter_frame();
        let update = Update::REDUCTIONS.union(Update::HEAP_ALLOC);
        self.asm.emit_enter_runtime(update);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm.load_x_reg_array(ARG2);
        self.asm.runtime_call(function);
        self.asm.emit_leave_runtime(update);
        self.asm.emit_leave_frame();
        self.asm.emit(|e| e.ret());
    }

    /// `update_map_single_assoc_shared`: ARG2 = key, ARG3 = value, ARG4 = map.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:585-598
    // (emit_update_map_single_assoc_shared), OTP-29.1.1.
    pub(crate) fn emit_update_map_single_assoc_shared(&mut self) {
        self.update_map_single_assoc_shared(addr(erts_maps_put as *const ()));
    }

    /// Beyond erts: `update_map_single_assoc_owned_shared`, for an update proven to own its
    /// source (`map_ownership`).
    pub(crate) fn emit_update_map_single_assoc_owned_shared(&mut self) {
        self.update_map_single_assoc_shared(addr(erts_maps_put_owned as *const ()));
    }

    /// Beyond erts: `update_map_single_assoc_linear_shared`; see
    /// [`Self::emit_update_map_assoc_linear_shared`] (caller operands addressed by ARG5).
    pub(crate) fn emit_update_map_single_assoc_linear_shared(&mut self) {
        self.update_map_single_assoc_shared(addr(erts_maps_put_linear as *const ()));
    }

    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:587, OTP-29.1.1.
    fn update_map_single_assoc_shared(&mut self, function: usize) {
        self.asm.emit_enter_frame();
        self.asm.emit_enter_runtime(Update::HEAP_ALLOC);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm.runtime_call(function);
        self.asm.emit_leave_runtime(Update::HEAP_ALLOC);
        self.asm.emit_leave_frame();
        self.asm.emit(|e| e.ret());
    }

    /// `update_map_exact_guard_shared`: returns with ZF set for `THE_NON_VALUE`.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:628-646
    // (emit_update_map_exact_guard_shared), OTP-29.1.1.
    pub(crate) fn emit_update_map_exact_guard_shared(&mut self) {
        self.update_map_exact_guard_shared(addr(erts_gc_update_map_exact as *const ()));
    }

    /// Beyond erts: `update_map_exact_guard_owned_shared`, for an update proven to own its
    /// source (`map_ownership`).
    pub(crate) fn emit_update_map_exact_guard_owned_shared(&mut self) {
        self.update_map_exact_guard_shared(addr(erts_gc_update_map_exact_owned as *const ()));
    }

    /// Beyond erts: `update_map_exact_guard_linear_shared`; see
    /// [`Self::emit_update_map_assoc_linear_shared`].
    pub(crate) fn emit_update_map_exact_guard_linear_shared(&mut self) {
        self.update_map_exact_guard_shared(addr(erts_gc_update_map_exact_linear as *const ()));
    }

    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:628-646
    // (emit_update_map_exact_guard_shared), OTP-29.1.1.
    fn update_map_exact_guard_shared(&mut self, function: usize) {
        self.asm.emit_enter_frame();
        let update = Update::REDUCTIONS.union(Update::HEAP_ALLOC);
        self.asm.emit_enter_runtime(update);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm.load_x_reg_array(ARG2);
        self.asm.runtime_call(function);
        self.asm.emit_leave_runtime(update);
        self.asm.emit_leave_frame();
        self.asm.emit_test_the_non_value(RET);
        self.asm.emit(|e| e.ret());
    }

    /// `update_map_exact_body_shared`: raises on `THE_NON_VALUE` and returns the updated map.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:647-672
    // (emit_update_map_exact_body_shared), OTP-29.1.1.
    pub(crate) fn emit_update_map_exact_body_shared(&mut self) {
        self.update_map_exact_body_shared(addr(erts_gc_update_map_exact as *const ()));
    }

    /// Beyond erts: `update_map_exact_body_owned_shared`, for an update proven to own its
    /// source (`map_ownership`).
    pub(crate) fn emit_update_map_exact_body_owned_shared(&mut self) {
        self.update_map_exact_body_shared(addr(erts_gc_update_map_exact_owned as *const ()));
    }

    /// Beyond erts: `update_map_exact_body_linear_shared`; see
    /// [`Self::emit_update_map_assoc_linear_shared`].
    pub(crate) fn emit_update_map_exact_body_linear_shared(&mut self) {
        self.update_map_exact_body_shared(addr(erts_gc_update_map_exact_linear as *const ()));
    }

    /// The body of the exact update fragments: `function(c_p, ..)` with the X register array in
    /// ARG2; `THE_NON_VALUE` raises with ARG4 = 0.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:647-672
    // (emit_update_map_exact_body_shared), OTP-29.1.1.
    fn update_map_exact_body_shared(&mut self, function: usize) {
        let error = self.asm.new_label();
        self.asm.emit_enter_frame();
        let update = Update::REDUCTIONS.union(Update::HEAP_ALLOC);
        self.asm.emit_enter_runtime(update);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm.load_x_reg_array(ARG2);
        self.asm.runtime_call(function);
        self.asm.emit_leave_runtime(update);
        self.asm.emit_leave_frame();
        self.asm.emit_test_the_non_value(RET);
        self.asm.short_jcc(CondCode::E, error);
        self.asm.emit(|e| e.ret());
        self.asm.bind(error);
        self.asm.mov_imm(ARG4, 0);
        let raise = self.label(GlobalLabels::RaiseException);
        self.asm.jmp(raise);
    }

    /// `update_map_single_exact_body_shared`: ARG2 = key, ARG3 = value, ARG4 = map.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:674-708
    // (emit_update_map_single_exact_body_shared), OTP-29.1.1.
    pub(crate) fn emit_update_map_single_exact_body_shared(&mut self) {
        self.update_map_single_exact_body_shared(addr(erts_maps_update as *const ()));
    }

    /// Beyond erts: `update_map_single_exact_body_owned_shared`, for an update proven to own
    /// its source (`map_ownership`).
    pub(crate) fn emit_update_map_single_exact_body_owned_shared(&mut self) {
        self.update_map_single_exact_body_shared(addr(erts_maps_update_owned as *const ()));
    }

    /// Beyond erts: `update_map_single_exact_body_linear_shared`; see
    /// [`Self::emit_update_map_assoc_linear_shared`] (caller operands addressed by ARG6).
    pub(crate) fn emit_update_map_single_exact_body_linear_shared(&mut self) {
        self.update_map_single_exact_body_shared(addr(erts_maps_update_linear as *const ()));
    }

    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:678, OTP-29.1.1.
    fn update_map_single_exact_body_shared(&mut self, function: usize) {
        let error = self.asm.new_label();
        self.asm.emit(|e| e.mov_mr(tmp_mem_q(1), ARG2));
        self.asm.emit_enter_frame();
        self.asm.emit_enter_runtime(Update::HEAP_ALLOC);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm.emit(|e| e.lea(ARG5, tmp_mem_q(0)));
        self.asm.runtime_call(function);
        self.asm.emit_leave_runtime(Update::HEAP_ALLOC);
        self.asm.emit_leave_frame();
        self.asm.emit(|e| e.test_rr(RETD, RETD));
        self.asm.short_jcc(CondCode::E, error);
        self.asm.emit(|e| e.mov_rm(RET, tmp_mem_q(0)));
        self.asm.emit(|e| e.ret());

        self.asm.bind(error);
        self.asm.emit(|e| e.mov_rm(RET, tmp_mem_q(1)));
        self.asm.emit(|e| {
            e.mov_mi(
                process_ref(process::FREASON, 8),
                crate::exc::EXC_BADKEY as i64,
            )
        });
        self.asm
            .emit(|e| e.mov_mr(process_ref(process::FVALUE, 8), RET));
        self.asm.mov_imm(ARG4, 0);
        let raise = self.label(GlobalLabels::RaiseException);
        self.asm.jmp(raise);
    }
}

impl BeamGlobalAssembler {
    /// Beyond erts: the token tests that fall into fragment `label`, each the label a linear
    /// fun's update calls with the return address of the fun's activation in ARG1:
    /// `cmp ARG1, [c_p + uniq_map]` and `jne` to the update's linear fragment. An activation
    /// the token word refuses (its own return address there) runs the stock fragment the last
    /// test falls into, with no taken branch more than the stock update. The tests end where
    /// `label` starts, 8-aligned as every fragment; the bytes before them are never run.
    pub(crate) fn emit_linear_tests(&mut self, label: GlobalLabels) {
        use GlobalLabels as G;
        let tests: &[(G, G)] = match label {
            G::UpdateMapAssocShared => &[(G::LinearUpdateMapAssoc, G::UpdateMapAssocLinearShared)],
            G::UpdateMapExactGuardShared => &[(
                G::LinearUpdateMapExactGuard,
                G::UpdateMapExactGuardLinearShared,
            )],
            G::UpdateMapExactBodyShared => &[(
                G::LinearUpdateMapExactBody,
                G::UpdateMapExactBodyLinearShared,
            )],
            G::UpdateMapSingleAssocShared => &[(
                G::LinearUpdateMapSingleAssoc,
                G::UpdateMapSingleAssocLinearShared,
            )],
            G::UpdateMapSingleExactBodyShared => &[(
                G::LinearUpdateMapSingleExactBody,
                G::UpdateMapSingleExactBodyLinearShared,
            )],
            G::CallLightBifShared => &[
                (G::LinearCallMapsUpdate, G::CallMapsUpdateLinearShared),
                (G::LinearCallMapsPut, G::CallMapsPutLinearShared),
            ],
            _ => return,
        };
        let uniq_map = core::mem::offset_of!(crate::ProcessHeader, uniq_map) as i32;
        let compare = |e: &mut enc::Emitter| e.cmp_rm(ARG1, process_ref(uniq_map, 8));
        // The size of one test: the compare, measured, and a `jne rel32`.
        let start = self.asm.a.offset();
        self.asm.emit(compare);
        let size = self.asm.a.offset() - start + 6;
        self.asm.a.set_offset(start);
        let end = start + size * tests.len();
        for _ in 0..end.wrapping_neg() % 8 {
            self.asm.emit(|e| e.nop());
        }
        for &(test, linear) in tests {
            self.asm.bind(self.label(test));
            self.asm.emit(compare);
            self.asm.a.jcc_near(CondCode::NE as u8, self.label(linear));
        }
        debug_assert!(self.asm.a.offset().is_multiple_of(8));
    }
}

impl BeamModuleAssembler {
    /// `new_map`: embeds the key/value vector and calls the GC-aware constructor fragment.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:255-267 (emit_new_map), OTP-29.1.1.
    pub fn emit_new_map(
        &mut self,
        dst: ArgRegister,
        live: ArgWord,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        debug_assert_eq!(size.get(), args.len() as u64);
        self.asm.mov_imm(ARG3, live.get());
        self.asm.mov_imm(ARG4, args.len() as u64);
        self.embed_vararg_rodata(args, ARG5, super::beam_asm::erts_cp_size() as u32);
        let fragment = self.ga_get(GlobalLabels::NewMapShared);
        self.asm.fragment_call_abs(fragment);
        self.mov_arg_from_reg(dst.into(), RET)
    }

    /// Builds a literal-key flatmap directly on the heap, using the AVX pair copy when erts does.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:269-347
    // (emit_i_new_small_map_lit), OTP-29.1.1.
    pub fn emit_i_new_small_map_lit(
        &mut self,
        dst: ArgRegister,
        live: ArgWord,
        keys: ArgLiteral,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        debug_assert_eq!(size.get(), args.len() as u64);
        if args.is_empty() {
            return self.mov_arg_word(dst.into(), arinsal_term::global_empty_map().word(), ARG1);
        }
        let live = live.get();
        self.emit_gc_test(0, args.len() as u64 + MAP_HEADER_FLATMAP_SZ + 1, live);

        let mut data = Vec::with_capacity(args.len() + MAP_HEADER_FLATMAP_SZ as usize + 1);
        data.push(ArgVal::word(MAP_HEADER_FLATMAP));
        data.push(size.into());
        data.push(keys.into());
        data.extend_from_slice(args);
        let size = data.len();
        self.asm
            .emit(|e| e.mov_mi(qword_ptr(HTOP, 0), MAP_HEADER_FLATMAP as i64));

        let mut i = 1;
        while i < size - 1 {
            let dst0 = qword_ptr(HTOP, (i * 8) as i32);
            let dst1 = qword_ptr(HTOP, ((i + 1) * 8) as i32);
            let first = data[i];
            let second = data[i + 1];
            match memory_relation(first, second) {
                Relation::Consecutive => {
                    let src = get_arg_ref(first, 16);
                    self.asm.vmovups_xm(enc::Xmm(0), src);
                    self.asm.vmovups_mx(dst0.with_size(16), enc::Xmm(0));
                }
                Relation::ReverseConsecutive if BeamAssembler::has_cpu_feature(CpuFeature::Avx) => {
                    let src = get_arg_ref(second, 16);
                    self.asm.emit(|e| e.vpermilpd_xmi(enc::Xmm(0), src, 1));
                    self.asm.vmovups_mx(dst0.with_size(16), enc::Xmm(0));
                }
                Relation::ReverseConsecutive | Relation::None => {
                    for (dst, value) in [(dst0, first), (dst1, second)] {
                        if let ArgVal {
                            ty: Type::Word,
                            val: value,
                        } = value
                            && i32::try_from(value).is_ok()
                        {
                            self.asm.emit(|e| e.mov_mi(dst, value as i64));
                        } else {
                            self.mov_arg_to_mem(dst, value, ARG1);
                        }
                    }
                }
            }
            i += 2;
        }

        if i < size {
            let dst = qword_ptr(HTOP, (i * 8) as i32);
            if let ArgVal {
                ty: Type::Word,
                val: value,
            } = data[i]
                && i32::try_from(value).is_ok()
            {
                self.asm.emit(|e| e.mov_mi(dst, value as i64));
            } else {
                self.mov_arg_to_mem(dst, data[i], ARG1);
            }
        }
        self.asm
            .emit(|e| e.lea(ARG1, byte_ptr(HTOP, TAG_PRIMARY_BOXED as i32)));
        self.asm.emit(|e| e.add_ri(HTOP, (size * 8) as i64));
        self.mov_arg_from_reg(dst.into(), ARG1)
    }

    /// Looks up one map element through the shared flatmap/HAMT fragment when the key may be
    /// immediate and BMI2 is available; otherwise calls the generic runtime lookup.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:395-419 (emit_i_get_map_element),
    // OTP-29.1.1.
    pub fn emit_i_get_map_element(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        key: ArgRegister,
        dst: ArgRegister,
    ) {
        let fail = self.resolve_beam_label(fail);
        let key = ArgVal::from(key);
        let dst = ArgVal::from(dst);
        self.mov_arg_to_reg(ARG1, src.into());
        self.mov_arg_to_reg(ARG2, key);

        if self.maybe_one_of(key, type_id::MAYBE_IMMEDIATE)
            && BeamAssembler::has_cpu_feature(CpuFeature::Bmi2)
        {
            let fragment = self.ga_get(GlobalLabels::IGetMapElementShared);
            self.safe_fragment_call(fragment);
            self.asm.jcc(CondCode::NE, fail);
        } else {
            self.asm.emit_enter_runtime(Update::NONE);
            self.asm.runtime_call(addr(get_map_element as *const ()));
            self.asm.emit_leave_runtime(Update::NONE);
            self.asm.emit_test_the_non_value(RET);
            self.asm.jcc(CondCode::E, fail);
        }

        if !(dst.is_x_register() && dst.reg() == Some(SCRATCH_X_REG)) {
            self.mov_arg_from_reg(dst, RET);
        }
    }

    /// Extracts requested keys from a flatmap inline when possible and otherwise calls the
    /// generic multi-get runtime helper with erts' triplet table.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:422-518
    // (emit_i_get_map_elements), OTP-29.1.1.
    pub fn emit_i_get_map_elements(
        &mut self,
        fail: ArgLabel,
        src: ArgSource,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        let fail = self.resolve_beam_label(fail);
        let src = ArgVal::from(src);
        debug_assert_eq!(size.get(), args.len() as u64);
        assert_eq!(args.len() % 3, 0);

        let generic = self.asm.new_label();
        let next = self.asm.new_label();
        let mut can_inline = args.len() < 8 * 3;
        for key in args.iter().step_by(3) {
            can_inline &= matches!(
                key,
                ArgVal {
                    ty: Type::Immediate,
                    ..
                }
            );
        }

        self.mov_arg_to_reg(ARG1, src);
        if can_inline {
            self.asm.emit_ptr_val(ARG1, ARG1);
            self.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(ARG1, 0, 4)));
            self.asm.emit(|e| e.and_ri(RETB, HEADER_MAP_SUBTAG_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, HAMT_SUBTAG_HEAD_FLATMAP));
            self.asm.jcc(CondCode::NE, generic);

            self.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(ARG1, FLATMAP_SIZE_OFFSET, 4)));
            self.asm
                .emit(|e| e.mov_rm(ARG2, emit_boxed_val(ARG1, FLATMAP_KEYS_OFFSET, 8)));
            self.asm.emit_ptr_val(ARG2, ARG2);

            let mut i = args.len() as isize - 3;
            while i >= 0 {
                let loop_label = self.asm.new_label();
                let candidate = Mem::base_index(ARG2, RET, 3, 8 - TAG_PRIMARY_BOXED as i32, 8);
                self.asm.bind(loop_label);
                self.asm.emit(|e| e.dec_r(RETD));
                self.asm.jcc(CondCode::L, fail);
                self.cmp_arg_mem(candidate, args[i as usize], ARG3);
                self.asm.short_jcc(CondCode::NE, loop_label);

                let dst = args[i as usize + 1];
                if !(dst.is_x_register() && dst.reg() == Some(SCRATCH_X_REG)) {
                    self.mov_arg_from_mem(
                        dst,
                        Mem::base_index(
                            ARG1,
                            RET,
                            3,
                            FLATMAP_VALUES_OFFSET - TAG_PRIMARY_BOXED as i32,
                            8,
                        ),
                        ARG3,
                    );
                }
                i -= 3;
            }
            self.asm.short_jmp(next);
        }

        self.asm.bind(generic);
        self.asm.mov_imm(ARG4, (args.len() / 3) as u64);
        self.embed_vararg_rodata(args, ARG5, 0);
        self.asm.emit(|e| e.mov_rr(ARG3, E));
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.load_x_reg_array(ARG2);
        self.asm
            .runtime_call(addr(beam_jit_get_map_elements as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.jcc(CondCode::E, fail);
        self.asm.bind(next);
    }

    /// Looks up one map element using the loader's precomputed key hash when the key is
    /// immediate and BMI2 is available; otherwise calls the hashed runtime lookup.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:538-565
    // (emit_i_get_map_element_hash), OTP-29.1.1.
    pub fn emit_i_get_map_element_hash(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        key: ArgConstant,
        hash: ArgWord,
        dst: ArgRegister,
    ) {
        let fail = self.resolve_beam_label(fail);
        let key = ArgVal::from(key);
        let dst = ArgVal::from(dst);
        self.mov_arg_to_reg(ARG1, src.into());
        self.mov_arg_to_reg(ARG2, key);
        self.mov_arg_to_reg(ARG3, hash.into());

        if key.is_immed() && BeamAssembler::has_cpu_feature(CpuFeature::Bmi2) {
            let fragment = self.ga_get(GlobalLabels::IGetMapElementHashShared);
            self.safe_fragment_call(fragment);
            self.asm.jcc(CondCode::NE, fail);
        } else {
            self.asm.emit_enter_runtime(Update::NONE);
            self.asm
                .runtime_call(addr(get_map_element_hash as *const ()));
            self.asm.emit_leave_runtime(Update::NONE);
            self.asm.emit_test_the_non_value(RET);
            self.asm.jcc(CondCode::E, fail);
        }

        if !(dst.is_x_register() && dst.r#as::<ArgXRegister>().get() == SCRATCH_X_REG) {
            self.mov_arg_from_reg(dst, RET);
        }
    }

    /// Applies one or more associative map updates.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:600-626 (emit_update_map_assoc),
    // OTP-29.1.1.
    pub fn emit_update_map_assoc(
        &mut self,
        src: ArgSource,
        dst: ArgRegister,
        live: ArgWord,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        self.update_map_assoc(src, dst, live, size, args, MapUpdateFragments::STOCK, None);
    }

    /// Beyond erts: `put_map_assoc_owned`, the associative update of a source the loader
    /// proved owned (`map_update_owned()`): the update calls the owned fragments, whose
    /// runtime functions may write a young flatmap source in place.
    pub fn emit_put_map_assoc_owned(
        &mut self,
        src: ArgSource,
        dst: ArgRegister,
        live: ArgWord,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        self.update_map_assoc(src, dst, live, size, args, MapUpdateFragments::OWNED, None);
    }

    /// Beyond erts: `put_map_assoc_linear`, [`Self::emit_put_map_assoc_owned`] in a linear fun
    /// that returns the map, with the number of Y slots of its frame and its lambda: the
    /// update decides at its entry ([`Self::linear_update`]).
    #[allow(clippy::too_many_arguments)]
    pub fn emit_put_map_assoc_linear(
        &mut self,
        src: ArgSource,
        dst: ArgRegister,
        live: ArgWord,
        frame: ArgWord,
        lambda: ArgLambda,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        let linear = Some((linear_frame(frame), lambda));
        let fragments = MapUpdateFragments::OWNED;
        self.update_map_assoc(src, dst, live, size, args, fragments, linear);
    }

    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:600-626 (emit_update_map_assoc),
    // OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    fn update_map_assoc(
        &mut self,
        src: ArgSource,
        dst: ArgRegister,
        live: ArgWord,
        size: ArgWord,
        args: &[ArgVal],
        fragments: MapUpdateFragments,
        linear: Option<(u32, ArgLambda)>,
    ) {
        debug_assert_eq!(size.get(), args.len() as u64);
        let live = live.get();
        let src = ArgVal::from(src);
        if args.len() == 2 {
            self.mov_arg_to_reg(ARG2, args[0]);
            self.mov_arg_to_reg(ARG3, args[1]);
            self.mov_arg_to_reg(ARG4, src);
            let fragments = self.linear_update(linear, fragments, Some(ARG5));
            let fragment = self.ga_get(fragments.single_assoc);
            self.safe_fragment_call(fragment);
        } else {
            self.mov_arg_to_mem(get_x_ref_at(live as u32, 8), src, ARG1);
            self.asm.mov_imm(ARG3, live);
            self.asm.mov_imm(ARG4, args.len() as u64);
            self.embed_vararg_rodata(args, ARG5, super::beam_asm::erts_cp_size() as u32);
            let fragments = self.linear_update(linear, fragments, None);
            let fragment = self.ga_get(fragments.assoc);
            self.asm.fragment_call_abs(fragment);
        }
        self.mov_arg_from_reg(dst.into(), RET)
    }

    /// The fragments of a map update. A token-checked update of a linear fun (`linear`: its
    /// frame and lambda, beyond erts) loads the fun's return address
    /// ([`Self::linear_update_entry`]) and calls the token test of its fragment
    /// (`linear_update_map_*`): an activation the token word refuses falls into the stock
    /// fragment; any other goes on in the linear fragment, which decides between the in-place
    /// store and the stock update in the runtime, and checks a copy against the lambda. The
    /// frame offset and lambda are embedded operands: via `operand_reg`, or after the update
    /// vector (`None`). `fragments` are those of an update that is not
    /// a linear fun's.
    fn linear_update(
        &mut self,
        linear: Option<(u32, ArgLambda)>,
        fragments: MapUpdateFragments,
        operand_reg: Option<Gp>,
    ) -> MapUpdateFragments {
        let Some((frame, lambda)) = linear else {
            return fragments;
        };
        match operand_reg {
            Some(reg) => self.load_linear_map_operands(frame, lambda, reg),
            None => {
                self.asm.a.select(arinsal_x64::buf::Section::Data);
                self.asm.a.align(8);
                self.asm.a.embed_u64(Self::linear_frame_offset(frame));
                self.embed_linear_lambda(lambda);
                self.linear_update_entry(frame);
            }
        }
        MapUpdateFragments::LINEAR
    }

    /// Loads the caller operands for a single-pair update or a map BIF.
    pub(crate) fn load_linear_map_operands(&mut self, frame: u32, lambda: ArgLambda, reg: Gp) {
        self.embed_vararg_rodata(&[ArgVal::word(Self::linear_frame_offset(frame))], reg, 0);
        self.asm.a.select(arinsal_x64::buf::Section::Data);
        self.embed_linear_lambda(lambda);
        self.linear_update_entry(frame);
    }

    fn linear_frame_offset(frame: u32) -> u64 {
        let cp = super::beam_asm::erts_cp_size() as u32;
        // The fragment pushes its own frame. With FP_RA the fun's RA also follows a saved FP.
        u64::from(frame + 2 * cp - 1)
    }

    /// Beyond erts: the lambda of a linear fun's update, following its frame offset.
    fn embed_linear_lambda(&mut self, lambda: ArgLambda) {
        let patches = &mut (self.lambdas.get_mut(&(lambda.get() as u32)))
            .expect("lambda index")
            .patches;
        Self::make_word_patch(&mut self.asm, patches);
        self.asm.a.select(arinsal_x64::buf::Section::Code);
    }

    /// Applies exact map updates, branching to the fail label or raising BADKEY as erts specifies.
    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:710-716 (emit_update_map_exact),
    // OTP-29.1.1.
    pub fn emit_update_map_exact(
        &mut self,
        src: ArgSource,
        fail: ArgLabel,
        dst: ArgRegister,
        live: ArgWord,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        let fragments = MapUpdateFragments::STOCK;
        self.update_map_exact(src, fail, dst, live, size, args, fragments, None);
    }

    /// Beyond erts: `put_map_exact_owned`, the exact update of a source the loader proved owned
    /// (`map_update_owned()`); see [`Self::emit_put_map_assoc_owned`].
    pub fn emit_put_map_exact_owned(
        &mut self,
        src: ArgSource,
        fail: ArgLabel,
        dst: ArgRegister,
        live: ArgWord,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        let fragments = MapUpdateFragments::OWNED;
        self.update_map_exact(src, fail, dst, live, size, args, fragments, None);
    }

    /// Beyond erts: `put_map_exact_linear`, [`Self::emit_put_map_exact_owned`] in a linear fun
    /// that returns the map; see [`Self::emit_put_map_assoc_linear`].
    #[allow(clippy::too_many_arguments)]
    pub fn emit_put_map_exact_linear(
        &mut self,
        src: ArgSource,
        fail: ArgLabel,
        dst: ArgRegister,
        live: ArgWord,
        frame: ArgWord,
        lambda: ArgLambda,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        let linear = Some((linear_frame(frame), lambda));
        let fragments = MapUpdateFragments::OWNED;
        self.update_map_exact(src, fail, dst, live, size, args, fragments, linear);
    }

    // Port of erts/emulator/beam/jit/x86/instr_map.cpp:710-716 (emit_update_map_exact),
    // OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    fn update_map_exact(
        &mut self,
        src: ArgSource,
        fail: ArgLabel,
        dst: ArgRegister,
        live: ArgWord,
        size: ArgWord,
        args: &[ArgVal],
        fragments: MapUpdateFragments,
        linear: Option<(u32, ArgLambda)>,
    ) {
        debug_assert_eq!(size.get(), args.len() as u64);
        let live = live.get();
        let src = ArgVal::from(src);
        if args.len() == 2 && fail.get() == 0 {
            self.mov_arg_to_reg(ARG2, args[0]);
            self.mov_arg_to_reg(ARG3, args[1]);
            self.mov_arg_to_reg(ARG4, src);
            let fragments = self.linear_update(linear, fragments, Some(ARG6));
            let fragment = self.ga_get(fragments.single_exact_body);
            self.asm.fragment_call_abs(fragment);
        } else {
            self.mov_arg_to_mem(get_x_ref_at(live as u32, 8), src, ARG1);
            self.asm.mov_imm(ARG3, live);
            self.asm.mov_imm(ARG4, args.len() as u64);
            self.embed_vararg_rodata(args, ARG5, super::beam_asm::erts_cp_size() as u32);
            let fragments = self.linear_update(linear, fragments, None);
            if fail.get() != 0 {
                let fail = self.resolve_beam_label(fail);
                let fragment = self.ga_get(fragments.exact_guard);
                self.asm.fragment_call_abs(fragment);
                self.asm.jcc(CondCode::E, fail);
            } else {
                let fragment = self.ga_get(fragments.exact_body);
                self.asm.fragment_call_abs(fragment);
            }
        }
        self.mov_arg_from_reg(dst.into(), RET)
    }
}

/// The frame operand of a linear update: the number of Y slots below the fun's return address.
pub(crate) fn linear_frame(frame: ArgWord) -> u32 {
    u32::try_from(frame.get()).expect("a frame size")
}

/// The fragments a map update instruction calls: erts' for `update_map_*`, and the owned ones
/// (beyond erts) for `put_map_*_owned`, which differ only in their runtime function.
#[derive(Clone, Copy)]
struct MapUpdateFragments {
    single_assoc: GlobalLabels,
    assoc: GlobalLabels,
    single_exact_body: GlobalLabels,
    exact_guard: GlobalLabels,
    exact_body: GlobalLabels,
}

impl MapUpdateFragments {
    const STOCK: Self = Self {
        single_assoc: GlobalLabels::UpdateMapSingleAssocShared,
        assoc: GlobalLabels::UpdateMapAssocShared,
        single_exact_body: GlobalLabels::UpdateMapSingleExactBodyShared,
        exact_guard: GlobalLabels::UpdateMapExactGuardShared,
        exact_body: GlobalLabels::UpdateMapExactBodyShared,
    };
    const OWNED: Self = Self {
        single_assoc: GlobalLabels::UpdateMapSingleAssocOwnedShared,
        assoc: GlobalLabels::UpdateMapAssocOwnedShared,
        single_exact_body: GlobalLabels::UpdateMapSingleExactBodyOwnedShared,
        exact_guard: GlobalLabels::UpdateMapExactGuardOwnedShared,
        exact_body: GlobalLabels::UpdateMapExactBodyOwnedShared,
    };
    /// A linear fun's update: the token tests that fall into the stock fragments.
    const LINEAR: Self = Self {
        single_assoc: GlobalLabels::LinearUpdateMapSingleAssoc,
        assoc: GlobalLabels::LinearUpdateMapAssoc,
        single_exact_body: GlobalLabels::LinearUpdateMapSingleExactBody,
        exact_guard: GlobalLabels::LinearUpdateMapExactGuard,
        exact_body: GlobalLabels::LinearUpdateMapExactBody,
    };
}

// `Section` is used by the byte-differential tests below. The test fixture definitions for
// external runtime symbols live in rt.rs, alongside the other x86 runtime byte-test fixtures.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::x86::beam_asm_global::{BeamGlobalAssembler, GLOBAL_LABELS};
    use crate::x86::jdump::{
        erts_boot_atom_word, erts_dump, erts_to_arinsal, gnu_as, matches_with_global_jumps,
    };
    use arinsal_term::immediate_internal_hash;
    use arinsal_x64::buf::Section;
    use similar_asserts::assert_eq;

    #[test]
    fn map_global_fragment_table_contains_erts_map_fragments() {
        for label in [
            GlobalLabels::NewMapShared,
            GlobalLabels::IGetMapElementShared,
            GlobalLabels::IGetMapElementHashShared,
            GlobalLabels::UpdateMapAssocShared,
            GlobalLabels::UpdateMapSingleAssocShared,
            GlobalLabels::UpdateMapExactGuardShared,
            GlobalLabels::UpdateMapExactBodyShared,
            GlobalLabels::UpdateMapSingleExactBodyShared,
        ] {
            assert!(BeamGlobalAssembler::emit_ptr(label).is_some(), "{label:?}");
        }
        assert_eq!(
            GLOBAL_LABELS[GlobalLabels::NewMapShared as usize].name(),
            "new_map_shared"
        );
    }

    #[test]
    fn gc_test_map_literal_uses_the_global_fragment_address() {
        let mut addresses = vec![None; GLOBAL_LABELS.len()];
        addresses[GlobalLabels::GarbageCollect as usize] = Some(0x7000_0000);
        let mut module = BeamModuleAssembler::with_fragment_addresses(2, addresses);
        module.emit_i_new_small_map_lit(
            ArgVal::xreg(0).r#as(),
            ArgVal::word(1).r#as(),
            ArgVal::literal(0x1234).r#as(),
            ArgVal::word(1).r#as(),
            &[ArgVal::xreg(1)],
        );
        assert!(!module.asm.a.bytes(Section::Code).is_empty());
    }

    fn full_op_blocks(dump: &str, op: &str) -> Vec<Vec<String>> {
        let is_header = |line: &str| {
            line.strip_prefix("# ").is_some_and(|name| {
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            })
        };
        let mut blocks = Vec::new();
        let mut current: Option<Vec<String>> = None;
        for line in dump.lines() {
            if is_header(line) {
                if let Some(block) = current.take() {
                    blocks.push(block);
                }
                if line == format!("# {op}") {
                    current = Some(Vec::new());
                }
            } else if let Some(block) = current.as_mut()
                && !line.starts_with('#')
            {
                block.push(line.trim().to_owned());
            }
        }
        blocks.extend(current);
        blocks
    }

    fn module_code_lines(block: &[String]) -> Vec<String> {
        let mut in_code = true;
        block
            .iter()
            .filter_map(|line| {
                if line.starts_with(".section .rodata") {
                    in_code = false;
                    return None;
                }
                if line.starts_with(".section .text") {
                    in_code = true;
                    return None;
                }
                if !in_code {
                    return None;
                }
                let line = if let Some((_, label)) = line.split_once("ptr [L") {
                    let _label = label.trim_end_matches(']');
                    return Some("lea r8, qword ptr [rip + 0]".to_owned());
                } else {
                    line.clone()
                };
                Some(erts_to_arinsal(&line))
            })
            .collect()
    }

    fn module_data_lines(block: &[String]) -> Vec<String> {
        let mut in_data = false;
        block
            .iter()
            .filter_map(|line| {
                if line.starts_with(".section .rodata") {
                    in_data = true;
                    return None;
                }
                if line.starts_with(".section .text") {
                    in_data = false;
                    return None;
                }
                if !in_data {
                    return None;
                }
                let line = line
                    .strip_prefix(".dq ")
                    .map(|value| format!(".quad {value}"))
                    .unwrap_or_else(|| {
                        line.strip_prefix("align ")
                            .map(|size| format!(".balign {size}"))
                            .unwrap_or_else(|| line.clone())
                    });
                Some(line)
            })
            .collect()
    }

    fn zero_r8_rip_lea(bytes: &mut [u8]) -> bool {
        let Some(at) = bytes
            .windows(3)
            .position(|window| window == [0x4c, 0x8d, 0x05])
        else {
            return false;
        };
        let Some(disp) = bytes.get_mut(at + 3..at + 7) else {
            return false;
        };
        disp.fill(0);
        true
    }

    fn compare_code(
        block: &[String],
        bytes: &[u8],
        call_rewrites: &[(&str, &str)],
        fragment_call_start: Option<usize>,
    ) {
        let mut lines = module_code_lines(block);
        for line in &mut lines {
            for (from, to) in call_rewrites {
                if line == from {
                    *line = (*to).to_owned();
                }
            }
        }
        if let Some(start_offset) = fragment_call_start {
            const NOPS: [&str; 3] = ["0x90", "0x66, 0x90", "0x0f, 0x1f, 0x00"];
            let is_call_alignment_nop = |line: &str| {
                matches!(
                    line.to_ascii_lowercase().replace(' ', "").as_str(),
                    ".byte0x90" | ".byte0x66,0x90" | ".byte0x0f,0x1f,0x00"
                )
            };
            let mut normalized: Vec<String> = Vec::with_capacity(lines.len());
            for line in lines {
                if let Some(("call", target)) = line.split_once(' ')
                    && target.parse::<u64>().is_ok()
                {
                    while normalized
                        .last()
                        .is_some_and(|line| is_call_alignment_nop(line))
                    {
                        normalized.pop();
                    }
                    let prefix_len = gnu_as(&normalized).expect("GNU as for call prefix").len();
                    let padding = (4 - (start_offset + prefix_len + 6) % 4) % 4;
                    if padding > 0 {
                        normalized.push(format!(".byte {}", NOPS[padding - 1]));
                    }
                    normalized.push(".byte 0x40, 0xe8, 0, 0, 0, 0".to_owned());
                } else {
                    normalized.push(line);
                }
            }
            lines = normalized;
        }
        let expected_bytes = gnu_as(&lines).expect("GNU as for map code block");
        let mut actual_bytes = bytes.to_vec();
        let mut search_from = 0;
        for line in &lines {
            if line == ".byte 0x40, 0xe8, 0, 0, 0, 0" {
                let call_offset = search_from
                    + expected_bytes[search_from..]
                        .windows(6)
                        .position(|window| window == [0x40, 0xe8, 0, 0, 0, 0])
                        .expect("expected absolute fragment call");
                if let Some(displacement) = actual_bytes.get_mut(call_offset + 2..call_offset + 6) {
                    displacement.fill(0);
                }
                search_from = call_offset + 6;
            }
        }
        let unbound = [];
        assert_eq!(
            matches_with_global_jumps(&lines, &actual_bytes, &unbound),
            Some(true),
            "{lines:?}; expected={expected_bytes:02x?}; actual={bytes:02x?}; masked={actual_bytes:02x?}"
        );
    }

    #[test]
    fn internal_hash_and_flatmap_helpers_match_erts_dump() {
        let Some(dump) = erts_dump("beam_asm_global") else {
            eprintln!("skipping: `erl +JDdump true` unavailable");
            return;
        };
        let lines: Vec<String> = dump.lines().map(str::trim).map(str::to_owned).collect();
        let start = lines
            .iter()
            .position(|line| *line == "global::i_get_map_element_shared:")
            .unwrap();
        let hash_start = lines[start..]
            .iter()
            .position(|line| *line == "mov rcx, rsi")
            .unwrap()
            + start;
        let hash_end = lines[hash_start..]
            .iter()
            .position(|line| *line == "add rdi, 8")
            .unwrap()
            + hash_start;
        let hash_lines: Vec<String> = lines[hash_start..hash_end]
            .iter()
            .filter(|line| !line.is_empty())
            .map(|line| erts_to_arinsal(line))
            .collect();

        let mut ga = BeamGlobalAssembler::declare_labels(
            crate::common::process_offsets::ProcessOffsets::ERTS_X86_64,
            false,
        );
        ga.emit_internal_hash_helper();
        let hash_expected = gnu_as(&hash_lines).expect("GNU binutils required for JIT dump tests");
        assert_eq!(ga.asm.a.bytes(Section::Code), hash_expected);

        let flatmap_start = lines[start..]
            .iter()
            .position(|line| *line == "mov eax, dword ptr [rdi+6]")
            .unwrap()
            + start;
        let flatmap_end = lines[flatmap_start..]
            .iter()
            .position(|line| *line == "L159:")
            .unwrap()
            + flatmap_start;
        let flatmap_lines: Vec<String> = lines[flatmap_start..flatmap_end]
            .iter()
            .filter(|line| !line.is_empty())
            .map(|line| erts_to_arinsal(line))
            .collect();
        let mut ga = BeamGlobalAssembler::declare_labels(
            crate::common::process_offsets::ProcessOffsets::ERTS_X86_64,
            false,
        );
        ga.emit_flatmap_get_element();
        let flatmap_expected =
            gnu_as(&flatmap_lines).expect("GNU binutils required for JIT dump tests");
        assert_eq!(ga.asm.a.bytes(Section::Code), flatmap_expected);
    }

    #[test]
    fn map_builders_and_updates_match_erts_dump() {
        let Some(new_map_dump) = erts_dump("global") else {
            eprintln!("skipping: `erl +JDdump true` unavailable");
            return;
        };
        let ok = erts_boot_atom_word("ok");
        let ok_data = format!(".dq 0x{ok:016X}");
        let new_map_block = full_op_blocks(&new_map_dump, "new_map_dtI")
            .into_iter()
            .find(|block| block.contains(&ok_data))
            .expect("new_map_dtI example in global module dump");
        let mut addresses = vec![None; GLOBAL_LABELS.len()];
        addresses[GlobalLabels::NewMapShared as usize] = Some(0x7000_1000);
        let mut new_map = BeamModuleAssembler::with_fragment_addresses(2, addresses);
        new_map.asm.emit(|e| e.nop());
        new_map.emit_new_map(
            ArgVal::xreg(0).r#as(),
            ArgVal::word(0).r#as(),
            ArgVal::word(2).r#as(),
            &[ArgVal::immed(0x17), ArgVal::immed(ok)],
        );
        let mut code = new_map.asm.a.bytes(Section::Code)[1..].to_vec();
        assert!(zero_r8_rip_lea(&mut code), "new_map rodata lea not found");
        compare_code(&new_map_block, &code, &[], Some(1));
        let data_expected = gnu_as(&module_data_lines(&new_map_block))
            .expect("GNU binutils required for JIT dump tests");
        assert_eq!(new_map.asm.a.bytes(Section::Data), data_expected);

        let Some(small_map_dump) = erts_dump("os") else {
            eprintln!("skipping: `erl +JDdump true` unavailable");
            return;
        };
        let erl_kernel_errors = erts_boot_atom_word("erl_kernel_errors");
        let store_errors = format!("mov qword ptr [r15+32], {erl_kernel_errors}");
        let small_map_block = full_op_blocks(&small_map_dump, "i_new_small_map_lit_dtqI")
            .into_iter()
            .find(|block| block.contains(&store_errors))
            .expect("small literal map example in os module dump");
        let mut addresses = vec![None; GLOBAL_LABELS.len()];
        addresses[GlobalLabels::GarbageCollect as usize] = Some(0x7000_2000);
        let mut small_map = BeamModuleAssembler::with_fragment_addresses(2, addresses);
        for _ in 0..2 {
            small_map.asm.emit(|e| e.nop());
        }
        small_map.emit_i_new_small_map_lit(
            ArgVal::xreg(1).r#as(),
            ArgVal::word(2).r#as(),
            ArgVal::literal(i64::MAX).r#as(),
            ArgVal::word(2).r#as(),
            &[ArgVal::xreg(1), ArgVal::immed(erl_kernel_errors)],
        );
        let op_end = small_map.asm.a.offset();
        small_map.emit_dispatch_table();
        let code = small_map.asm.a.bytes(Section::Code)[2..op_end].to_vec();
        compare_code(&small_map_block, &code, &[], Some(2));

        let Some(maps_dump) = erts_dump("maps") else {
            eprintln!("skipping: `erl +JDdump true` unavailable");
            return;
        };
        let assoc_block = full_op_blocks(&maps_dump, "update_map_assoc_sdtI")
            .into_iter()
            .find(|block| block.iter().any(|line| line == "call L335"))
            .expect("single-pair update_map_assoc example in maps module dump");
        let mut addresses = vec![None; GLOBAL_LABELS.len()];
        addresses[GlobalLabels::UpdateMapSingleAssocShared as usize] = Some(0x7000_3000);
        let mut assoc = BeamModuleAssembler::with_fragment_addresses(2, addresses);
        assoc.emit_update_map_assoc(
            ArgVal::yreg(3).r#as(),
            ArgVal::xreg(1).r#as(),
            ArgVal::word(2).r#as(),
            ArgVal::word(2).r#as(),
            &[ArgVal::yreg(0), ArgVal::yreg(1)],
        );
        let assoc_code = assoc.asm.a.bytes(Section::Code).to_vec();
        // The module's dispatch-table thunk is still unbound in this instruction dump.
        compare_code(
            &assoc_block,
            &assoc_code,
            &[("call L335", ".byte 0xe8, 0, 0, 0, 0")],
            None,
        );

        let exact_block = full_op_blocks(&maps_dump, "update_map_exact_sjdtI")
            .into_iter()
            .find(|block| {
                block.iter().any(|line| line.starts_with("call "))
                    && block.iter().any(|line| line == "mov rsi, qword ptr [rsp]")
                    && block.iter().any(|line| line == "mov rdx, qword ptr [rbx]")
            })
            .expect("single-pair update_map_exact example in maps module dump");
        let mut addresses = vec![None; GLOBAL_LABELS.len()];
        addresses[GlobalLabels::UpdateMapSingleExactBodyShared as usize] = Some(0x7000_4000);
        let mut exact = BeamModuleAssembler::with_fragment_addresses(2, addresses);
        exact.emit_update_map_exact(
            ArgVal::yreg(3).r#as(),
            ArgLabel::new(0),
            ArgVal::yreg(3).r#as(),
            ArgVal::word(2).r#as(),
            ArgVal::word(2).r#as(),
            &[ArgVal::yreg(0), ArgVal::xreg(0)],
        );
        let exact_code = exact.asm.a.bytes(Section::Code).to_vec();
        compare_code(&exact_block, &exact_code, &[], Some(0));
    }

    #[test]
    fn map_get_elements_matches_erts_dump() {
        let dump = erts_dump("logger_olp").expect("headless OTP boot must dump logger_olp");
        let id = erts_boot_atom_word("id");
        let last_load_ts = erts_boot_atom_word("last_load_ts");
        let cmp_id = format!("cmp qword ptr [rsi+rax*8+6], {id}");
        let cmp_last_load = format!("cmp qword ptr [rsi+rax*8+6], {last_load_ts}");
        let block = full_op_blocks(&dump, "i_get_map_elements_fsI")
            .into_iter()
            .find(|block| {
                block
                    .first()
                    .is_some_and(|line| line == "mov rdi, qword ptr [rbx+8]")
                    && block.contains(&cmp_id)
                    && block.contains(&cmp_last_load)
            })
            .expect("two-key presence check in logger_olp module dump");
        let fail_name = block
            .iter()
            .find_map(|line| line.strip_prefix("short jl "))
            .expect("backward failure label in logger_olp:flush/2");
        let mut module = BeamModuleAssembler::new(2);
        let fail = module.resolve_beam_label(ArgLabel::new(1));
        module.asm.bind(fail);
        let context_start = module.asm.a.offset();
        // The failure target is the start of flush/2's 40-byte function info. The 24-byte
        // entry trampoline and yield check follow it. Reproduce the distance so the dump's
        // two short loop failures and its near runtime failure can all be compared exactly.
        const FAIL_DISTANCE: usize = 64;
        for _ in 0..FAIL_DISTANCE {
            module.asm.emit(|e| e.nop());
        }
        module.emit_i_get_map_elements(
            ArgLabel::new(1),
            ArgVal::xreg(1).r#as(),
            ArgVal::word(6).r#as(),
            &[
                ArgVal::immed(id),
                ArgVal::xreg(SCRATCH_X_REG),
                ArgVal::word(immediate_internal_hash(id)),
                ArgVal::immed(last_load_ts),
                ArgVal::xreg(SCRATCH_X_REG),
                ArgVal::word(immediate_internal_hash(last_load_ts)),
            ],
        );
        let mut code = module.asm.a.bytes(Section::Code)[context_start..].to_vec();
        assert!(
            zero_r8_rip_lea(&mut code),
            "map-get-elements rodata lea not found"
        );
        let mut expected = vec![format!("{fail_name}:")];
        expected.extend(std::iter::repeat_n("nop".to_owned(), FAIL_DISTANCE));
        expected.extend(module_code_lines(&block));
        assert_eq!(
            matches_with_global_jumps(&expected, &code, &[]),
            Some(true),
            "{expected:?}; actual={code:02x?}"
        );
        let data_expected =
            gnu_as(&module_data_lines(&block)).expect("GNU binutils required for JIT dump tests");
        assert_eq!(module.asm.a.bytes(Section::Data), data_expected);
    }

    #[test]
    fn map_single_gets_match_erts_dump() {
        use crate::common::types::{ArgType, type_id};
        use crate::x86::beam_asm::register::TMP1;

        let Some(dump) = erts_dump("global") else {
            eprintln!("skipping: `erl +JDdump true` unavailable");
            return;
        };
        let get_block = full_op_blocks(&dump, "i_get_map_element_fSSS")
            .into_iter()
            .find(|block| block.iter().any(|line| line == "mov rsi, r10"))
            .expect("runtime single-get map example in global module dump");
        let mut module = BeamModuleAssembler::new(2);
        let key = module.typed_arg(
            ArgVal::xreg(1),
            ArgType {
                union_bits: type_id::MAP,
                min: None,
                max: None,
                unit: 1,
            },
        );
        module.mov_arg_to_reg(ARG1, ArgVal::xreg(0));
        module.mov_arg_to_reg(TMP1, key);
        let start = module.asm.a.offset();
        module.emit_i_get_map_element(
            ArgLabel::new(1),
            ArgVal::xreg(0).r#as(),
            key.r#as(),
            ArgVal::xreg(1).r#as(),
        );
        let fail = module.resolve_beam_label(ArgLabel::new(1));
        module.asm.bind(fail);
        let code = module.asm.a.bytes(Section::Code)[start..].to_vec();
        let mut expected = module_code_lines(&get_block);
        for line in &mut expected {
            if line.starts_with("jz label_") {
                *line = "{disp32} jz label_1".to_owned();
            }
        }
        expected.push("label_1:".to_owned());
        assert_eq!(
            matches_with_global_jumps(&expected, &code, &[]),
            Some(true),
            "{expected:?}; actual={code:02x?}"
        );

        let connection_id = erts_boot_atom_word("connection_id");
        let hash_block = full_op_blocks(&dump, "i_get_map_element_hash_fScWS")
            .into_iter()
            .find(|block| block.iter().any(|line| line == "call L1351"))
            .expect("hashed single-get map example in global module dump");
        let mut addresses = vec![None; GLOBAL_LABELS.len()];
        addresses[GlobalLabels::IGetMapElementHashShared as usize] = Some(0x7000_5000);
        let mut module = BeamModuleAssembler::with_fragment_addresses(2, addresses);
        module.mov_arg_to_reg(ARG1, ArgVal::xreg(0));
        let start = module.asm.a.offset();
        module.emit_i_get_map_element_hash(
            ArgLabel::new(1),
            ArgVal::xreg(0).r#as(),
            ArgVal::immed(connection_id).r#as(),
            ArgVal::word(immediate_internal_hash(connection_id)).r#as(),
            ArgVal::xreg(2).r#as(),
        );
        let fail = module.resolve_beam_label(ArgLabel::new(1));
        module.asm.bind(fail);
        let code = module.asm.a.bytes(Section::Code)[start..].to_vec();
        let mut expected = module_code_lines(&hash_block);
        for line in &mut expected {
            if line == "call L1351" {
                // The module's thunk of the fragment (`safe_fragment_call`), unbound here.
                *line = ".byte 0xe8, 0, 0, 0, 0".to_owned();
            } else if line.starts_with("jnz label_") {
                *line = "{disp32} jnz label_1".to_owned();
            }
        }
        expected.push("label_1:".to_owned());
        assert_eq!(
            matches_with_global_jumps(&expected, &code, &[]),
            Some(true),
            "{expected:?}; actual={code:02x?}"
        );
    }
}
