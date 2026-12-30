//! Map construction, lookup, update, and boolean emitters.
//! Port of erts/emulator/beam/jit/arm/instr_map.cpp and instr_guard_bifs.cpp, OTP-29.1.1.

use super::beam_asm::{SUPER_TMP, is_register_backed};
use super::raise_frag::{enter_runtime_frame, leave_runtime_frame};
use crate::beam_asm_global::{BeamGlobalAssembler, GlobalLabels, runtime_call};
use crate::bif::{AND_MFA, NOT_MFA, OR_MFA};
use crate::common::args::{
    ArgConstant, ArgLabel, ArgLambda, ArgLiteral, ArgRegister, ArgSource, ArgWord, ArgXRegister,
};
use crate::common::types::{BeamModuleAssemblerCommon, type_id};
use arinsal_a64::{
    buf::{CodeBuffer, Label},
    enc::{Cond, Gpr, Shift, Shifted, VecReg},
};

use crate::rt::addr;
use crate::{
    Update, emit_enter_runtime, emit_leave_runtime,
    module::{ArgVal, BeamModuleAssembler},
};

const E: Gpr = Gpr::x(20);
const HTOP: Gpr = Gpr::x(23);
const ATOM_TAG: u16 = 0x0b;
const UNIQ_MAP: u32 = std::mem::offset_of!(crate::ProcessHeader, uniq_map) as u32;

/// The `hashmap_make_hash` the loader passes to `i_get_map_element_hash` for an
/// immediate key; other literal keys are hashed by the runtime lookup.
// Port of erts/emulator/beam/generators.tab (gen.get_map_element) and erl_map.h:216
// (hashmap_make_hash), OTP-29.1.1.
pub fn literal_key_hash(word: u64) -> u64 {
    if word & 3 == 3 {
        arinsal_term::immediate_internal_hash(word)
    } else {
        0
    }
}

impl BeamGlobalAssembler {
    /// Emits the shared map lookup, construction and update fragments. Each calls the erts
    /// runtime function itself (`erts_gc_new_map`, `erts_maps_put`,
    /// `erts_maps_update`, `erts_gc_update_map_assoc`,
    /// `erts_gc_update_map_exact`); a failed update in a body (no
    /// failure label) raises through `labels[raise_exception]`.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:228-243, 316-361, 493-509, 540-583,
    // 604-683, OTP-29.1.1.
    pub(super) fn emit_map_fragments(&mut self) {
        let raise_exception = self.label(GlobalLabels::RaiseException);
        let vector_update = Update::HEAP_ALLOC
            .union(Update::X_REGS)
            .union(Update::REDUCTIONS);
        self.bind(GlobalLabels::NewMapShared);
        emit_map_shared(
            &mut self.code,
            addr(crate::rt::erts_gc_new_map as *const ()),
            vector_update,
            ARG2,
            None,
        );
        let walk = self.code.new_label();
        self.bind(GlobalLabels::IGetMapElementShared);
        emit_i_get_map_element_shared(&mut self.code, walk);
        self.bind(GlobalLabels::IGetMapElementHashShared);
        emit_i_get_map_element_hash_shared(&mut self.code, walk);
        self.emit_linear_test(
            GlobalLabels::LinearUpdateMapSingleExactBody,
            GlobalLabels::UpdateMapSingleExactBodyLinearShared,
        );
        self.bind(GlobalLabels::UpdateMapSingleExactBodyShared);
        emit_update_map_single_exact_body_shared(
            &mut self.code,
            addr(crate::rt::erts_maps_update as *const ()),
            raise_exception,
        );
        self.emit_linear_test(
            GlobalLabels::LinearUpdateMapSingleAssoc,
            GlobalLabels::UpdateMapSingleAssocLinearShared,
        );
        self.bind(GlobalLabels::UpdateMapSingleAssocShared);
        emit_update_map_single_assoc_shared(
            &mut self.code,
            addr(crate::rt::erts_maps_put as *const ()),
        );
        self.emit_linear_test(
            GlobalLabels::LinearUpdateMapAssoc,
            GlobalLabels::UpdateMapAssocLinearShared,
        );
        self.bind(GlobalLabels::UpdateMapAssocShared);
        emit_map_shared(
            &mut self.code,
            addr(crate::rt::erts_gc_update_map_assoc as *const ()),
            vector_update,
            ARG2,
            None,
        );
        self.emit_linear_test(
            GlobalLabels::LinearUpdateMapExactGuard,
            GlobalLabels::UpdateMapExactGuardLinearShared,
        );
        self.bind(GlobalLabels::UpdateMapExactGuardShared);
        emit_map_shared(
            &mut self.code,
            addr(crate::rt::erts_gc_update_map_exact as *const ()),
            vector_update,
            ARG2,
            None,
        );
        self.emit_linear_test(
            GlobalLabels::LinearUpdateMapExactBody,
            GlobalLabels::UpdateMapExactBodyLinearShared,
        );
        self.bind(GlobalLabels::UpdateMapExactBodyShared);
        emit_map_shared(
            &mut self.code,
            addr(crate::rt::erts_gc_update_map_exact as *const ()),
            vector_update,
            ARG2,
            Some(raise_exception),
        );
        // Beyond erts: the same fragments for updates proven to own their source
        // (`map_ownership`), calling the runtime functions that may write a flatmap source in
        // place.
        self.bind(GlobalLabels::UpdateMapSingleExactBodyOwnedShared);
        emit_update_map_single_exact_body_shared(
            &mut self.code,
            addr(crate::rt::erts_maps_update_owned as *const ()),
            raise_exception,
        );
        self.bind(GlobalLabels::UpdateMapSingleAssocOwnedShared);
        emit_update_map_single_assoc_shared(
            &mut self.code,
            addr(crate::rt::erts_maps_put_owned as *const ()),
        );
        self.bind(GlobalLabels::UpdateMapAssocOwnedShared);
        emit_map_shared(
            &mut self.code,
            addr(crate::rt::erts_gc_update_map_assoc_owned as *const ()),
            vector_update,
            ARG2,
            None,
        );
        self.bind(GlobalLabels::UpdateMapExactGuardOwnedShared);
        emit_map_shared(
            &mut self.code,
            addr(crate::rt::erts_gc_update_map_exact_owned as *const ()),
            vector_update,
            ARG2,
            None,
        );
        self.bind(GlobalLabels::UpdateMapExactBodyOwnedShared);
        emit_map_shared(
            &mut self.code,
            addr(crate::rt::erts_gc_update_map_exact_owned as *const ()),
            vector_update,
            ARG2,
            Some(raise_exception),
        );
        // Beyond erts: the fragments of a linear fun's update that its token test did not
        // refuse, the stock fragments calling the runtime's linear entries, which decide in
        // place or copy and check the copy against the caller operands: addressed by ARG5
        // (one pair, `:=` in ARG6) or stored after the update vector.
        self.bind(GlobalLabels::UpdateMapSingleExactBodyLinearShared);
        emit_update_map_single_exact_body_shared(
            &mut self.code,
            addr(crate::rt::erts_maps_update_linear as *const ()),
            raise_exception,
        );
        self.bind(GlobalLabels::UpdateMapSingleAssocLinearShared);
        emit_update_map_single_assoc_shared(
            &mut self.code,
            addr(crate::rt::erts_maps_put_linear as *const ()),
        );
        self.bind(GlobalLabels::UpdateMapAssocLinearShared);
        emit_map_shared(
            &mut self.code,
            addr(crate::rt::erts_gc_update_map_assoc_linear as *const ()),
            vector_update,
            ARG2,
            None,
        );
        self.bind(GlobalLabels::UpdateMapExactGuardLinearShared);
        emit_map_shared(
            &mut self.code,
            addr(crate::rt::erts_gc_update_map_exact_linear as *const ()),
            vector_update,
            ARG2,
            None,
        );
        self.bind(GlobalLabels::UpdateMapExactBodyLinearShared);
        emit_map_shared(
            &mut self.code,
            addr(crate::rt::erts_gc_update_map_exact_linear as *const ()),
            vector_update,
            ARG2,
            Some(raise_exception),
        );
        self.bind(GlobalLabels::CallMapsPutLinearShared);
        self.emit_call_maps_linear_shared(addr(crate::rt::maps_put_3_linear as *const ()));
        self.bind(GlobalLabels::CallMapsUpdateLinearShared);
        self.emit_call_maps_linear_shared(addr(crate::rt::maps_update_3_linear as *const ()));
        self.bind(GlobalLabels::HandleAndError);
        super::dispatch::emit_raise_badarg(&mut self.code, raise_exception, &AND_MFA);
        self.bind(GlobalLabels::HandleNotError);
        super::dispatch::emit_raise_badarg(&mut self.code, raise_exception, &NOT_MFA);
        self.bind(GlobalLabels::HandleOrError);
        super::dispatch::emit_raise_badarg(&mut self.code, raise_exception, &OR_MFA);
    }

    /// Beyond erts: `test`, the token test a linear fun's update calls with the return
    /// address of the fun's activation in ARG1, falling into the stock fragment bound next:
    /// an activation the token word refuses (its own return address there) runs the stock
    /// fragment with no taken branch more than the stock update; any other goes on in
    /// `linear`, the update's linear fragment.
    pub(super) fn emit_linear_test(&mut self, test: GlobalLabels, linear: GlobalLabels) {
        let linear = self.label(linear);
        self.bind(test);
        self.code.emit(|e| {
            e.ldr_uoff(TMP1, Gpr::x(21), UNIQ_MAP)?;
            e.cmp_reg(ARG1, TMP1, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Ne, linear);
    }

    /// Beyond erts: `call_maps_put_linear_shared` and `call_maps_update_linear_shared`,
    /// A refused activation calls `call_light_bif_shared` with the stock BIF in x7.
    /// Otherwise the dispatch uses `bif`, the linear entry.
    fn emit_call_maps_linear_shared(&mut self, bif: usize) {
        let shared = self.label(GlobalLabels::CallLightBifShared);
        // Keep the token dispatch with the map BIFs so the stock fragment keeps its
        // position in the global assembler's emission order.
        self.code.emit(|e| {
            e.ldr_uoff(TMP1, Gpr::x(21), UNIQ_MAP)?;
            e.cmp_reg(ARG1, TMP1, Shift::Lsl, 0)
        });
        self.code.b_cond(Cond::Eq, shared);
        self.code.ldr_literal(Gpr::x(7), bif as u64);
        self.code.b(shared);
    }

    /// Entry of `new_map_shared`: live X count in X2, number of key/value terms in X3, the
    /// operand vector in X4. Returns the new map in X0.
    pub fn new_map_shared(&self) -> usize {
        self.get(GlobalLabels::NewMapShared)
    }

    /// Entry of `i_get_map_element_shared`: map in X0, key in X1; ZF set and the value in X0
    /// on success.
    pub fn get_element_shared(&self) -> usize {
        self.get(GlobalLabels::IGetMapElementShared)
    }

    /// Entry of `i_get_map_element_hash_shared`: map in X0, immediate key in X1, its internal
    /// hash in X2; ZF set and the value in X0 on success.
    pub fn get_element_hash_shared(&self) -> usize {
        self.get(GlobalLabels::IGetMapElementHashShared)
    }

    /// Entry of `update_map_single_exact_body_shared`: key in X1, value in X2, map in X3.
    /// Returns the updated map in X0. A missing key raises `{badkey, Key}`.
    pub fn update_single_exact_shared(&self) -> usize {
        self.get(GlobalLabels::UpdateMapSingleExactBodyShared)
    }

    /// Entry of `update_map_single_assoc_shared`: key in X1, value in X2, map in X3.
    /// Returns the updated map in X0.
    pub fn update_single_assoc_shared(&self) -> usize {
        self.get(GlobalLabels::UpdateMapSingleAssocShared)
    }

    /// Entry of `update_map_assoc_shared`: the map in X[live], live X count in X2, number of
    /// update terms in X3, the operand vector in X4. Returns the updated map in X0.
    pub fn update_assoc_shared(&self) -> usize {
        self.get(GlobalLabels::UpdateMapAssocShared)
    }

    /// Entry of `update_map_exact_guard_shared`: as [`Self::update_assoc_shared`]. Returns the
    /// updated map in X0, or `THE_NON_VALUE` when the update fails.
    pub fn update_exact_guard_shared(&self) -> usize {
        self.get(GlobalLabels::UpdateMapExactGuardShared)
    }

    /// Entry of `update_map_exact_body_shared`: as [`Self::update_exact_guard_shared`]; a
    /// failed update raises.
    pub fn update_exact_shared(&self) -> usize {
        self.get(GlobalLabels::UpdateMapExactBodyShared)
    }
}

// Registers of the lookup fragments, named after erts' ARG*/TMP* (arm/beam_asm.hpp).
const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const ARG4: Gpr = Gpr::x(3);
const ARG5: Gpr = Gpr::x(4);
const ARG6: Gpr = Gpr::x(5);
const TMP1: Gpr = Gpr::x(8);
const TMP2: Gpr = Gpr::x(9);
const TMP3: Gpr = Gpr::x(10);
const TMP4: Gpr = Gpr::x(11);
/// `_HEADER_MAP_SUBTAG_MASK` and `HAMT_SUBTAG_HEAD_FLATMAP`.
const HEADER_MAP_SUBTAG_MASK: u64 = 0xfc;
const HAMT_SUBTAG_HEAD_FLATMAP: u16 = 0x2c;
/// `MAP_HEADER_FLATMAP` (erl_map.h:185): subtag 0x2c, arity field 1.
const MAP_HEADER_FLATMAP: u64 = 0x12c;
/// `MAP_HEADER_FLATMAP_SZ` (erl_map.h): the header, size and keys words of `flatmap_t`.
const MAP_HEADER_FLATMAP_SZ: u64 = 3;

// Port of erts/emulator/beam/jit/arm/instr_map.cpp:316-361 (emit_i_get_map_element_shared),
// OTP-29.1.1. ARG1 = map, ARG2 = key; the result is in ARG1 and ZF is set on success. Beyond
// erts, `walk` is bound to the search of the tree, which both lookup fragments share.
fn emit_i_get_map_element_shared(code: &mut CodeBuffer, walk: Label) {
    let generic = code.new_label();
    let hashmap = code.new_label();
    code.emit(|e| {
        e.and_imm(TMP1, ARG2, 3)?;
        e.cmp_imm(TMP1, 3, false)
    });
    code.b_cond(Cond::Ne, generic);
    code.emit(|e| {
        e.and_imm(ARG1, ARG1, !7)?;
        e.ldp(ARG4, ARG5, ARG1, 0)?;
        e.and_imm(TMP1, ARG4, HEADER_MAP_SUBTAG_MASK)?;
        e.cmp_imm(TMP1, HAMT_SUBTAG_HEAD_FLATMAP, false)
    });
    code.b_cond(Cond::Ne, hashmap);
    emit_flatmap_get_element(code);

    code.bind(generic);
    // `runtime_call<get_map_element>`: ARG1 = map, ARG2 = key; it cannot fail and returns the
    // value or THE_NON_VALUE.
    enter_runtime_frame(code);
    emit_enter_runtime(code, 6, Update::NONE);
    code.emit(|e| runtime_call(e, addr(crate::rt::get_map_element as *const ())));
    emit_leave_runtime(code, 6, Update::NONE);
    code.emit(|e| {
        e.cmp_imm(ARG1, 0, false)?;
        // Invert ZF: it must be set when the result is a value.
        e.cset(TMP1, Cond::Eq)?;
        e.tst_reg(TMP1, TMP1, Shift::Lsl, 0)
    });
    leave_runtime_frame(code);
    code.emit(|e| e.ret(Gpr::x(30)));

    code.bind(hashmap);
    emit_internal_hash_helper(code);
    code.bind(walk);
    emit_hashmap_get_element(code)
}

// Port of erts/emulator/beam/jit/arm/instr_map.cpp:493-509
// (emit_i_get_map_element_hash_shared), OTP-29.1.1. ARG1 = map, ARG2 = key, ARG3 = hash.
fn emit_i_get_map_element_hash_shared(code: &mut CodeBuffer, walk: Label) {
    code.emit(|e| {
        e.and_imm(ARG1, ARG1, !7)?;
        e.ldp(ARG4, ARG5, ARG1, 0)?;
        e.and_imm(TMP1, ARG4, HEADER_MAP_SUBTAG_MASK)?;
        e.cmp_imm(TMP1, HAMT_SUBTAG_HEAD_FLATMAP, false)
    });
    code.b_cond(Cond::Ne, walk);
    emit_flatmap_get_element(code)
}

// Port of erts/emulator/beam/jit/arm/instr_map.cpp:25-60 (emit_internal_hash_helper),
// OTP-29.1.1. ARG2 = term; the result is in ARG3. Clobbers TMP1.
fn emit_internal_hash_helper(code: &mut CodeBuffer) {
    let (key, key_hash) = (ARG2, ARG3);
    let lsr33 = |reg| Shifted {
        reg,
        shift: Shift::Lsr,
        amount: 33,
    };
    code.emit(|e| {
        e.eor_reg(key_hash, key, lsr33(key))?;
        e.mov_const(TMP1, 0xff51_afd7_ed55_8ccd)?;
        e.mul(key_hash, key_hash, TMP1)?;
        e.eor_reg(key_hash, key_hash, lsr33(key_hash))?;
        e.mov_const(TMP1, 0xc4ce_b9fe_1a85_ec53)?;
        e.mul(key_hash, key_hash, TMP1)?;
        e.eor_reg(key_hash, key_hash, lsr33(key_hash))
    });
}

/// Expected keys below a node from which all of its 16 slots are in use: with 128 keys one is
/// empty in 0.5 % of the nodes.
const FULL_NODE_KEYS: u16 = 128;
/// Expected keys below a node from which a child is a node rather than a leaf: 95 % with 48 keys.
const INNER_CHILD_KEYS: u16 = 48;

/// The slot of the child for the lowest digit of the complemented hash in `hash`, into `index`:
/// how many bits of `bitmap` are set up to and including that of the digit. If the digit's own
/// bit is clear, the key is not in the map, and any other child will do: its leaves have other
/// keys. If there is no child up to the digit either, slot 1 is the first: every node has a
/// child, but the word before it is no term, at the root the number of keys. `bitmap` is lost.
fn emit_child_index(code: &mut CodeBuffer, index: Gpr, bitmap: Gpr, hash: Gpr) {
    code.emit(|e| {
        // 63 - digit, modulo the 64 bits of the shift.
        e.orr_imm(index, hash, 0x30)?;
        e.lsl_reg(bitmap, bitmap, index)?;
        e.fmov_d_from_x(VecReg(0), bitmap)?;
        e.cnt_8b(VecReg(0), VecReg(0))?;
        e.addv_8b(VecReg(0), VecReg(0))?;
        e.fmov_x_from_d(index, VecReg(0))?;
        e.cmp_imm(index, 0, false)?;
        e.cinc(index, index, Cond::Eq)
    });
}

// Replaces erts/emulator/beam/jit/arm/instr_map.cpp:80-187 (emit_hashmap_get_element),
// OTP-29.1.1, with the walk of docs/runtime/map-lookup.md. ARG1 = untagged root, ARG2 = key,
// ARG3 = key hash, ARG4 = the root's header, ARG5 = map size. The result is in ARG1 and ZF is
// set on success; every path returns.
fn emit_hashmap_get_element(code: &mut CodeBuffer) {
    let (node, key, hash, bitmap, size) = (ARG1, ARG2, ARG3, ARG4, ARG5);
    let (child, slot, below) = (TMP1, TMP2, TMP3);
    let full = code.new_label();
    let sparse = code.new_label();
    let pair = code.new_label();
    let leaf = code.new_label();
    let not_leaf = code.new_label();
    let node_loop = code.new_label();
    let collision_node = code.new_label();
    code.emit(|e| {
        e.ubfx(bitmap, bitmap, 16, 16)?;
        // The root has a size word between its header and its children.
        e.add_imm(node, node, 8, false)
    });

    // The nodes that are full for a map of this size: the digit is the slot, and the next node
    // is known before the header of this one has been read.
    code.bind(full);
    code.emit(|e| e.cmp_imm(size, FULL_NODE_KEYS, false));
    code.b_cond(Cond::Cc, sparse);
    code.emit(|e| e.eor_imm(TMP4, bitmap, 0xffff));
    code.cbnz(TMP4, sparse);
    code.emit(|e| {
        e.and_imm(TMP4, hash, 0xf)?;
        e.add_imm(node, node, 8, false)?;
        e.ldr_regoff(child, node, TMP4, 3)?;
        e.lsr_imm(hash, hash, 4)?;
        e.lsr_imm(size, size, 4)?;
        e.and_imm(node, child, !7)
    });
    code.tbz(child, 1, leaf);
    code.emit(|e| e.ldrh_uoff(bitmap, node, 2));
    code.b(full);

    // One level whose child is very likely a node.
    code.bind(sparse);
    code.emit(|e| {
        e.mov_const(TMP4, u64::MAX)?;
        e.eor_reg(
            hash,
            hash,
            Shifted {
                reg: TMP4,
                shift: Shift::Lsl,
                amount: 0,
            },
        )?;
        e.cmp_imm(size, INNER_CHILD_KEYS, false)
    });
    code.b_cond(Cond::Cc, pair);
    emit_child_index(code, TMP4, bitmap, hash);
    code.emit(|e| {
        e.ldr_regoff(child, node, TMP4, 3)?;
        e.lsr_imm(hash, hash, 4)?;
        e.and_imm(node, child, !7)
    });
    code.tbz(child, 1, leaf);
    code.emit(|e| e.ldrh_uoff(bitmap, node, 2));

    // Two levels without a branch on the kind of the first child, which nothing can predict: the
    // second step leaves a leaf where it is.
    code.bind(pair);
    emit_child_index(code, slot, bitmap, hash);
    code.emit(|e| {
        e.ldr_regoff(child, node, slot, 3)?;
        e.add_reg(slot, node, slot, Shift::Lsl, 3)?;
        e.and_imm(node, child, !7)?;
        // Of a leaf these are bits of the key, and the index is not used.
        e.ldrh_uoff(bitmap, node, 2)?;
        e.lsr_imm(TMP4, hash, 4)
    });
    emit_child_index(code, below, bitmap, TMP4);
    code.emit(|e| {
        e.add_reg(below, node, below, Shift::Lsl, 3)?;
        e.tst_imm(child, 2)?;
        e.csel(below, below, slot, Cond::Ne)?;
        e.ldr_uoff(child, below, 0)?;
        e.and_imm(node, child, !7)
    });
    code.tbz(child, 0, not_leaf);

    code.bind(leaf);
    code.emit(|e| {
        e.ldp(TMP1, ARG1, node, 0)?;
        e.cmp_reg(TMP1, key, Shift::Lsl, 0)?;
        e.ret(Gpr::x(30))
    });

    // The levels below, one at a time.
    code.bind(not_leaf);
    code.emit(|e| e.lsr_imm(hash, hash, 8));
    code.bind(node_loop);
    code.emit(|e| {
        e.ldr_uoff(bitmap, node, 0)?;
        e.tst_imm(bitmap, 0x3f)
    });
    code.b_cond(Cond::Eq, collision_node);
    code.emit(|e| e.ubfx(bitmap, bitmap, 16, 16));
    emit_child_index(code, TMP4, bitmap, hash);
    code.emit(|e| {
        e.ldr_regoff(child, node, TMP4, 3)?;
        e.lsr_imm(hash, hash, 4)?;
        e.and_imm(node, child, !7)
    });
    code.tbnz(child, 0, leaf);
    code.b(node_loop);

    // A collision node is a tuple of leaves searched linearly.
    code.bind(collision_node);
    let linear_loop = code.new_label();
    let done = code.new_label();
    code.emit(|e| e.lsr_imm(TMP1, bitmap, 6 - 3));
    code.bind(linear_loop);
    code.emit(|e| {
        e.ldr_regoff(TMP2, node, TMP1, 0)?;
        e.and_imm(TMP2, TMP2, !7)?;
        e.ldp(TMP3, TMP4, TMP2, 0)?;
        e.cmp_reg(key, TMP3, Shift::Lsl, 0)?;
        e.sub_imm(TMP1, TMP1, 8, false)
    });
    code.b_cond(Cond::Eq, done);
    code.cbnz(TMP1, linear_loop);
    code.bind(done);
    code.emit(|e| {
        e.mov_reg(ARG1, TMP4)?;
        e.ret(Gpr::x(30))
    });
}

// Replaces erts/emulator/beam/jit/arm/instr_map.cpp:196-221 (emit_flatmap_get_element),
// OTP-29.1.1, with two keys a turn (docs/runtime/arm-loops.md). ARG1 = untagged flat map,
// ARG2 = key, ARG5 = size. The result is in ARG1 and ZF is set on success.
fn emit_flatmap_get_element(code: &mut CodeBuffer) {
    let (values, key, left, at) = (ARG1, ARG2, ARG5, TMP1);
    let (lower, upper) = (TMP4, TMP3);
    let turn = code.new_label();
    let last = code.new_label();
    let fail = code.new_label();
    let found_lower = code.new_label();
    let found_upper = code.new_label();
    // `left` counts the keys below the pair of a turn, whose first is at `at`. The word before
    // the keys is the header of their tuple, that before the values the pointer to the tuple.
    code.emit(|e| {
        e.ldr_pre(at, values, 16)?;
        e.and_imm(at, at, !7)?;
        e.add_reg(at, at, left, Shift::Lsl, 3)?;
        e.sub_imm(at, at, 8, false)?;
        e.subs_imm(left, left, 2, false)
    });
    code.b_cond(Cond::Cc, last);
    code.bind(turn);
    code.emit(|e| {
        e.ldp_post(lower, upper, at, -16)?;
        e.cmp_reg(upper, key, Shift::Lsl, 0)
    });
    code.b_cond(Cond::Eq, found_upper);
    code.emit(|e| e.cmp_reg(lower, key, Shift::Lsl, 0));
    code.b_cond(Cond::Eq, found_lower);
    code.emit(|e| e.subs_imm(left, left, 2, false));
    code.b_cond(Cond::Cs, turn);

    // -1 if the number of keys is odd, and -2, which leaves ZF clear, if it is even.
    code.bind(last);
    code.tbz(left, 0, fail);
    code.emit(|e| {
        e.ldr_uoff(lower, at, 8)?;
        e.ldr_uoff(values, values, 8)?;
        e.cmp_reg(lower, key, Shift::Lsl, 0)
    });
    code.bind(fail);
    code.emit(|e| e.ret(Gpr::x(30)));

    for (found, offset) in [(found_upper, 16), (found_lower, 8)] {
        code.bind(found);
        code.emit(|e| {
            e.add_reg(values, values, left, Shift::Lsl, 3)?;
            e.ldr_uoff(values, values, offset)?;
            e.ret(Gpr::x(30))
        });
    }
}

impl BeamModuleAssembler {
    /// Emits one flatmap or HAMT lookup and branches to `fail` when absent.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:362, OTP-29.1.1.
    pub fn emit_i_get_map_element(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        key: ArgRegister,
        dst: ArgRegister,
    ) {
        let key = ArgVal::from(key);
        let (map, key_reg) = self.load_two_sources(src.into(), ARG1, key, ARG2);
        self.code.emit(|e| {
            if map != ARG1 {
                e.mov_reg(ARG1, map)?;
            }
            if key_reg != ARG2 {
                e.mov_reg(ARG2, key_reg)?;
            }
            Ok(())
        });
        let fail = self.resolve_beam_label(fail);
        if self.maybe_one_of(key, type_id::MAYBE_IMMEDIATE) {
            self.fragment_call(self.ga(GlobalLabels::IGetMapElementShared));
            self.code.b_cond(Cond::Ne, fail);
        } else {
            self.emit_get_map_element_call(addr(crate::rt::get_map_element as *const ()));
            self.code.cbz(ARG1, fail);
        }
        if !is_scratch_x(dst.into()) {
            self.mov_reg_to_arg(dst.into(), ARG1);
        }
    }

    /// Emits lookup using a precomputed key hash, as generated map code does.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:511, OTP-29.1.1.
    pub fn emit_i_get_map_element_hash(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        key: ArgConstant,
        hash: ArgWord,
        dst: ArgRegister,
    ) {
        let key = ArgVal::from(key);
        self.mov_arg_to_reg(ARG1, src.into());
        self.mov_arg_to_reg(ARG2, key);
        self.mov_arg_to_reg(ARG3, hash.into());
        let fail = self.resolve_beam_label(fail);
        if key.is_immed() {
            self.fragment_call(self.ga(GlobalLabels::IGetMapElementHashShared));
            self.code.b_cond(Cond::Ne, fail);
        } else {
            self.emit_get_map_element_call(addr(crate::rt::get_map_element_hash as *const ()));
            self.code.cbz(ARG1, fail);
        }
        if !is_scratch_x(dst.into()) {
            self.mov_reg_to_arg(dst.into(), ARG1);
        }
    }

    /// `emit_enter_runtime(); runtime_call<get_map_element[_hash]>(); emit_leave_runtime()`
    /// with the map in ARG1, the key in ARG2 (and the hash in ARG3): the value, or
    /// THE_NON_VALUE when the key is absent. The lookup reads no process state.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:362-390,511-542 and
    // instr_guard_bifs.cpp:813-822,906-913, OTP-29.1.1.
    pub(crate) fn emit_get_map_element_call(&mut self, target: usize) {
        emit_enter_runtime(&mut self.code, 6, Update::NONE);
        self.fragment_call(target);
        emit_leave_runtime(&mut self.code, 6, Update::NONE);
    }

    /// Emits multi-key lookup; the operands are flattened `{key, dst, hash}` triplets.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:391, OTP-29.1.1.
    pub fn emit_i_get_map_elements(
        &mut self,
        fail: ArgLabel,
        src: ArgSource,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        debug_assert_eq!(size.get() as usize, args.len());
        debug_assert!(args.len().is_multiple_of(3));
        let can_inline = args.len() < 24 && args.iter().step_by(3).all(|arg| arg.is_immed());
        let generic = self.code.new_label();
        let done = self.code.new_label();
        let fail = self.resolve_beam_label(fail);
        self.mov_arg_to_reg(ARG1, src.into());
        if can_inline {
            self.code.emit(|e| {
                e.and_imm(TMP1, ARG1, !7)?;
                e.ldp(TMP2, TMP3, TMP1, 0)?;
                e.and_imm(TMP2, TMP2, HEADER_MAP_SUBTAG_MASK)?;
                e.cmp_imm(TMP2, HAMT_SUBTAG_HEAD_FLATMAP, false)
            });
            self.code.b_cond(Cond::Ne, generic);
            self.check_pending_stubs();
            // The pre-index load leaves x8 at the `keys` field, which the value loads then
            // index with the bumped size.
            self.code.emit(|e| {
                e.add_imm(TMP3, TMP3, 1, false)?;
                e.ldr_pre(TMP2, TMP1, 16)?;
                e.and_imm(TMP2, TMP2, !7)
            });
            for triple in args.as_chunks::<3>().0.iter().rev() {
                let loop_label = self.code.new_label();
                self.code.bind(loop_label);
                self.code.emit(|e| e.subs_imm(TMP3, TMP3, 1, false));
                self.code.b_cond(Cond::Eq, fail);
                self.code.emit(|e| e.ldr_regoff(TMP4, TMP2, TMP3, 3));
                self.cmp_arg(TMP4, triple[0]);
                self.code.b_cond(Cond::Ne, loop_label);
                if !is_scratch_x(triple[1]) {
                    let dst = self.pair_destination(triple[1], SUPER_TMP);
                    self.code.emit(|e| e.ldr_regoff(dst.reg, TMP1, TMP3, 3));
                    self.flush_var(dst);
                }
            }
            self.code.b(done);
        }
        self.code.bind(generic);
        self.embed_vararg_rodata(args, ARG5);
        self.code.emit(|e| e.mov_reg(ARG3, E));
        emit_enter_runtime(&mut self.code, 6, Update::X_REGS);
        let count = (args.len() / 3) as u64;
        self.code.emit(|e| {
            e.mov_const(ARG4, count)?;
            crate::arm::beam_asm::load_x_reg_array(e, ARG2)
        });
        self.fragment_call(addr(crate::rt::beam_jit_get_map_elements as *const ()));
        emit_leave_runtime(&mut self.code, 6, Update::X_REGS);
        self.code.cbz(ARG1, fail);
        self.code.bind(done);
    }

    /// Emits a small literal flatmap in OTP's header, size, keys, values layout.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:258, OTP-29.1.1.
    pub fn emit_i_new_small_map_lit(
        &mut self,
        dst: ArgRegister,
        live: ArgWord,
        keys: ArgLiteral,
        size: ArgWord,
        values: &[ArgVal],
    ) {
        debug_assert_eq!(size.get() as usize, values.len());
        let dst = ArgVal::from(dst);
        if values.is_empty() {
            return self.move_(ArgVal::word(arinsal_term::global_empty_map().word()), dst);
        }
        self.emit_gc_test(
            ArgWord::new(0),
            ArgWord::new(values.len() as u64 + MAP_HEADER_FLATMAP_SZ + 1),
            live,
        );
        let mut data = Vec::with_capacity(values.len() + MAP_HEADER_FLATMAP_SZ as usize + 1);
        data.extend([ArgVal::word(MAP_HEADER_FLATMAP), size.into(), keys.into()]);
        data.extend_from_slice(values);

        let dst_is_src = values.contains(&dst);
        if dst_is_src {
            self.code.emit(|e| e.add_imm(TMP1, HTOP, 2, false));
        } else {
            let ptr = self.pair_destination(dst, TMP1);
            self.code.emit(|e| e.add_imm(ptr.reg, HTOP, 2, false));
            self.flush_var(ptr);
        }

        let (pairs, remainder) = data.as_chunks::<2>();
        for (pair_index, &[first, second]) in pairs.iter().enumerate() {
            if pair_index % 64 == 0 {
                self.check_pending_stubs();
            }
            let (first, second) = self.load_two_sources(first, TMP2, second, TMP3);
            self.code.emit(|e| e.stp_post(first, second, HTOP, 16));
        }
        if let [value] = remainder {
            let value = self.source_reg_into(*value, SUPER_TMP);
            self.code.emit(|e| e.str_post(value, HTOP, 8));
        }
        if dst_is_src {
            self.mov_reg_to_arg(dst, TMP1);
        }
    }

    /// Emits construction through the runtime map allocation helper.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:245, OTP-29.1.1.
    pub fn emit_new_map(
        &mut self,
        dst: ArgRegister,
        live: ArgWord,
        _size: ArgWord,
        args: &[ArgVal],
    ) {
        self.embed_vararg_rodata(args, ARG5);
        self.mov_arg_to_reg(ARG3, live.into());
        self.code.emit(|e| e.mov_const(ARG4, args.len() as u64));
        self.fragment_call(self.ga(GlobalLabels::NewMapShared));
        self.mov_reg_to_arg(dst.into(), ARG1)
    }

    /// Emits associative map update through the runtime helper.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:576, OTP-29.1.1.
    pub fn emit_update_map_assoc(
        &mut self,
        src: ArgSource,
        dst: ArgRegister,
        live: ArgWord,
        size: ArgWord,
        updates: &[ArgVal],
    ) {
        self.update_map_assoc(
            src,
            dst,
            live,
            size,
            updates,
            MapUpdateFragments::STOCK,
            None,
        );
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
        updates: &[ArgVal],
    ) {
        self.update_map_assoc(
            src,
            dst,
            live,
            size,
            updates,
            MapUpdateFragments::OWNED,
            None,
        );
    }

    /// Beyond erts: `put_map_assoc_linear`, [`Self::emit_put_map_assoc_owned`] in a linear fun
    /// that returns the map, with the number of Y slots of its frame and its lambda: the
    /// update calls the token test of its stock fragment ([`Self::linear_update`]).
    #[allow(clippy::too_many_arguments)]
    pub fn emit_put_map_assoc_linear(
        &mut self,
        src: ArgSource,
        dst: ArgRegister,
        live: ArgWord,
        frame: ArgWord,
        lambda: ArgLambda,
        size: ArgWord,
        updates: &[ArgVal],
    ) {
        let linear = Some((linear_frame(frame), lambda));
        let fragments = MapUpdateFragments::OWNED;
        self.update_map_assoc(src, dst, live, size, updates, fragments, linear);
    }

    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:576-597 (emit_update_map_assoc),
    // OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    fn update_map_assoc(
        &mut self,
        src: ArgSource,
        dst: ArgRegister,
        live: ArgWord,
        size: ArgWord,
        updates: &[ArgVal],
        fragments: MapUpdateFragments,
        linear: Option<(u32, ArgLambda)>,
    ) {
        debug_assert_eq!(size.get() as usize, updates.len());
        if let [key, value] = updates {
            self.emit_load_args(key.r#as(), ARG2, value.r#as(), ARG3, src, ARG4);
            let fragments = self.linear_update(linear, fragments, Some(ARG5));
            self.fragment_call(self.ga(fragments.single_assoc));
        } else {
            let source = self.source_reg_into(src.into(), TMP1);
            self.embed_update_vector(updates, linear);
            self.mov_reg_to_arg(ArgXRegister::new(live.get() as u32).into(), source);
            self.mov_arg_to_reg(ARG3, live.into());
            self.code.emit(|e| e.mov_const(ARG4, updates.len() as u64));
            let fragments = self.linear_update(linear, fragments, None);
            self.fragment_call(self.ga(fragments.assoc));
        }
        self.mov_reg_to_arg(dst.into(), ARG1)
    }

    /// The fragments a map update calls: `fragments`, or for an update of a linear fun
    /// (`linear`: its frame size and lambda, beyond erts) the token tests that fall into the
    /// stock fragments, with their operand loaded ([`Self::linear_update_entry`]). The frame
    /// offset and lambda are embedded operands: via `operand_reg`, or after the update vector
    /// (`None`, [`Self::embed_update_vector`]).
    fn linear_update(
        &mut self,
        linear: Option<(u32, ArgLambda)>,
        fragments: MapUpdateFragments,
        operand_reg: Option<Gpr>,
    ) -> MapUpdateFragments {
        let Some((frame, lambda)) = linear else {
            return fragments;
        };
        if let Some(reg) = operand_reg {
            self.embed_vararg_rodata_linear(&[], frame, lambda, reg);
        }
        self.linear_update_entry(frame);
        MapUpdateFragments::LINEAR
    }

    /// The update vector of a map update into ARG5, followed for a linear fun's update (beyond
    /// erts) by its frame offset and lambda.
    fn embed_update_vector(&mut self, updates: &[ArgVal], linear: Option<(u32, ArgLambda)>) {
        match linear {
            Some((frame, lambda)) => self.embed_vararg_rodata_linear(updates, frame, lambda, ARG5),
            None => self.embed_vararg_rodata(updates, ARG5),
        }
    }

    /// Emits exact map update and routes missing keys to `fail` when supplied.
    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:687, OTP-29.1.1.
    pub fn emit_update_map_exact(
        &mut self,
        src: ArgSource,
        fail: ArgLabel,
        dst: ArgRegister,
        live: ArgWord,
        size: ArgWord,
        updates: &[ArgVal],
    ) {
        let fragments = MapUpdateFragments::STOCK;
        self.update_map_exact(src, fail, dst, live, size, updates, fragments, None);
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
        updates: &[ArgVal],
    ) {
        let fragments = MapUpdateFragments::OWNED;
        self.update_map_exact(src, fail, dst, live, size, updates, fragments, None);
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
        updates: &[ArgVal],
    ) {
        let linear = Some((linear_frame(frame), lambda));
        let fragments = MapUpdateFragments::OWNED;
        self.update_map_exact(src, fail, dst, live, size, updates, fragments, linear);
    }

    // Port of erts/emulator/beam/jit/arm/instr_map.cpp:687, OTP-29.1.1.
    #[allow(clippy::too_many_arguments)]
    fn update_map_exact(
        &mut self,
        src: ArgSource,
        fail: ArgLabel,
        dst: ArgRegister,
        live: ArgWord,
        size: ArgWord,
        updates: &[ArgVal],
        fragments: MapUpdateFragments,
        linear: Option<(u32, ArgLambda)>,
    ) {
        debug_assert_eq!(size.get() as usize, updates.len());
        if let [key, value] = updates
            && fail.get() == 0
        {
            self.emit_load_args(key.r#as(), ARG2, value.r#as(), ARG3, src, ARG4);
            let fragments = self.linear_update(linear, fragments, Some(ARG6));
            self.fragment_call(self.ga(fragments.single_exact_body));
        } else {
            let source = self.source_reg_into(src.into(), ARG4);
            self.embed_update_vector(updates, linear);
            self.mov_reg_to_arg(ArgXRegister::new(live.get() as u32).into(), source);
            self.mov_arg_to_reg(ARG3, live.into());
            self.code.emit(|e| e.mov_const(ARG4, updates.len() as u64));
            let fragments = self.linear_update(linear, fragments, None);
            if fail.get() != 0 {
                self.fragment_call(self.ga(fragments.exact_guard));
                let fail_label = self.resolve_beam_label(fail);
                self.code.cbz(ARG1, fail_label);
            } else {
                self.fragment_call(self.ga(fragments.exact_body));
            }
        }
        self.mov_reg_to_arg(dst.into(), ARG1)
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1618, OTP-29.1.1 (emit_load_args).
    fn emit_load_args(
        &mut self,
        src1: ArgSource,
        dst1: Gpr,
        src2: ArgSource,
        dst2: Gpr,
        src3: ArgSource,
        dst3: Gpr,
    ) {
        let (src1, src2, src3) = (ArgVal::from(src1), ArgVal::from(src2), ArgVal::from(src3));
        let (first, second, third) = if is_register_backed(src1) || !src1.is_register() {
            let first = self.source_reg_into(src1, dst1);
            let (second, third) = self.load_two_sources(src2, dst2, src3, dst3);
            (first, second, third)
        } else if is_register_backed(src2) || !src2.is_register() {
            let (first, third) = self.load_two_sources(src1, dst1, src3, dst3);
            let second = self.source_reg_into(src2, dst2);
            (first, second, third)
        } else {
            let (first, second) = self.load_two_sources(src1, dst1, src2, dst2);
            let third = self.source_reg_into(src3, dst3);
            (first, second, third)
        };
        for (src, dst) in [(first, dst1), (second, dst2), (third, dst3)] {
            if src != dst {
                self.code.emit(|e| e.mov_reg(dst, src));
            }
        }
    }

    /// Emits Erlang's strict boolean `and/2` BIF.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:294, OTP-29.1.1.
    pub fn emit_bif_and(
        &mut self,
        fail: ArgLabel,
        src1: ArgSource,
        src2: ArgSource,
        dst: ArgRegister,
    ) {
        self.emit_boolean_binary(fail, src1, src2, dst, false)
    }

    /// Emits Erlang's strict boolean `or/2` BIF.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:1215, OTP-29.1.1.
    pub fn emit_bif_or(
        &mut self,
        fail: ArgLabel,
        src1: ArgSource,
        src2: ArgSource,
        dst: ArgRegister,
    ) {
        self.emit_boolean_binary(fail, src1, src2, dst, true)
    }

    /// Emits Erlang's strict boolean `not/1` BIF.
    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:1177, OTP-29.1.1.
    pub fn emit_bif_not(&mut self, fail: ArgLabel, src: ArgRegister, dst: ArgRegister) {
        let next = self.code.new_label();
        let src = self.source_reg_into(src.into(), TMP1);
        let dst = self.pair_destination(dst.into(), TMP2);
        self.code.emit(|e| {
            e.and_imm(TMP3, src, !0x40)?;
            e.cmp_imm(TMP3, ATOM_TAG, false)
        });
        if fail.get() == 0 {
            self.code.b_cond(Cond::Eq, next);
            self.mov_reg_to_arg(ArgXRegister::new(0).into(), src);
            self.fragment_call(self.ga(GlobalLabels::HandleNotError));
        } else {
            let fail = self.resolve_beam_label(fail);
            self.code.b_cond(Cond::Ne, fail);
        }
        self.code.bind(next);
        self.code.emit(|e| e.eor_imm(dst.reg, src, 0x40));
        self.flush_var(dst)
    }

    // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:294-340,1215-1250, OTP-29.1.1.
    fn emit_boolean_binary(
        &mut self,
        fail: ArgLabel,
        lhs: ArgSource,
        rhs: ArgSource,
        dst: ArgRegister,
        is_or: bool,
    ) {
        let next = self.code.new_label();
        let (lhs, rhs) = (ArgVal::from(lhs), ArgVal::from(rhs));
        let (left, right) = self.load_two_sources(lhs, TMP1, rhs, TMP2);
        let dst = self.pair_destination(dst.into(), TMP3);
        let right = Shifted {
            reg: right,
            shift: Shift::Lsl,
            amount: 0,
        };

        if self.exact_type(lhs, type_id::ATOM) && self.exact_type(rhs, type_id::ATOM) {
            self.code.emit(|e| {
                e.orr_reg(TMP3, left, right)?;
                e.tst_imm(TMP3, !0x7f)
            });
        } else {
            self.code.emit(|e| {
                e.and_imm(TMP3, left, !0x40)?;
                e.and_imm(TMP4, right.reg, !0x40)?;
                e.cmp_imm(TMP3, ATOM_TAG, false)?;
                e.ccmp_reg(TMP3, TMP4, 0, Cond::Eq)
            });
        }

        if fail.get() != 0 {
            let fail = self.resolve_beam_label(fail);
            self.code.b_cond(Cond::Ne, fail);
        } else {
            self.code.b_cond(Cond::Eq, next);
            self.mov_reg_to_arg(ArgXRegister::new(0).into(), left);
            self.mov_reg_to_arg(ArgXRegister::new(1).into(), right.reg);
            let error = if is_or {
                GlobalLabels::HandleOrError
            } else {
                GlobalLabels::HandleAndError
            };
            self.fragment_call(self.ga(error));
        }

        self.code.bind(next);
        self.code.emit(|e| {
            if is_or {
                e.orr_reg(dst.reg, left, right)
            } else {
                e.and_reg(dst.reg, left, right)
            }
        });
        self.flush_var(dst)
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
    /// The token tests of a linear fun's update (beyond erts), which fall into the stock
    /// fragments.
    const LINEAR: Self = Self {
        single_assoc: GlobalLabels::LinearUpdateMapSingleAssoc,
        assoc: GlobalLabels::LinearUpdateMapAssoc,
        single_exact_body: GlobalLabels::LinearUpdateMapSingleExactBody,
        exact_guard: GlobalLabels::LinearUpdateMapExactGuard,
        exact_body: GlobalLabels::LinearUpdateMapExactBody,
    };
}

/// OTP's `SCRATCH_X_REG` (X1023): a destination whose value is not wanted.
fn is_scratch_x(dst: ArgVal) -> bool {
    dst.is_x_register() && dst.r#as::<ArgXRegister>().get() == 1023
}

// Port of erts/emulator/beam/jit/arm/instr_map.cpp:228-243 (emit_new_map_shared), 540-559
// (emit_update_map_assoc_shared) and 604-648 (emit_update_map_exact_guard_shared,
// emit_update_map_exact_body_shared), OTP-29.1.1. For the vector fragments `reg_array` is ARG2,
// with ARG3 = live, ARG4 = vector size, ARG5 = vector; `runtime` is `erts_gc_new_map`,
// `erts_gc_update_map_assoc` or `erts_gc_update_map_exact`. Only the exact bodies test
// the result: `emit_branch_if_not_value(ARG1, error)`, then `mov ARG4, 0; b raise_exception`.
fn emit_map_shared(
    code: &mut CodeBuffer,
    runtime: usize,
    update: Update,
    reg_array: Gpr,
    raise_exception: Option<Label>,
) {
    enter_runtime_frame(code);
    emit_enter_runtime(code, 6, update);
    code.emit(|e| {
        e.mov_reg(ARG1, Gpr::x(21))?;
        crate::arm::beam_asm::load_x_reg_array(e, reg_array)?;
        runtime_call(e, runtime)
    });
    emit_leave_runtime(code, 6, update);
    leave_runtime_frame(code);
    let Some(raise_exception) = raise_exception else {
        code.emit(|e| e.ret(Gpr::x(30)));
        return;
    };
    let error = code.new_label();
    code.cbz(ARG1, error);
    code.emit(|e| e.ret(Gpr::x(30)));
    code.bind(error);
    emit_raise_without_bif(code, raise_exception)
}

// Port of erts/emulator/beam/jit/arm/instr_map.cpp:563, OTP-29.1.1.
fn emit_update_map_single_assoc_shared(code: &mut CodeBuffer, runtime: usize) {
    enter_runtime_frame(code);
    emit_enter_runtime(code, 6, Update::HEAP_ALLOC);
    code.emit(|e| {
        e.mov_reg(ARG1, Gpr::x(21))?;
        runtime_call(e, runtime)
    });
    emit_leave_runtime(code, 6, Update::HEAP_ALLOC);
    leave_runtime_frame(code);
    code.emit(|e| e.ret(Gpr::x(30)));
}

// Port of erts/emulator/beam/jit/arm/instr_map.cpp:655, OTP-29.1.1.
fn emit_update_map_single_exact_body_shared(
    code: &mut CodeBuffer,
    runtime: usize,
    raise_exception: Label,
) {
    let error = code.new_label();
    let tmp_mem1 = super::beam_asm::tmp_mem_ref(0);
    let tmp_mem2 = super::beam_asm::tmp_mem_ref(1);
    let freason = std::mem::offset_of!(crate::ProcessHeader, exc.freason) as u32;

    code.emit(|e| e.str_uoff(ARG2, Gpr::x(19), tmp_mem2));
    enter_runtime_frame(code);
    emit_enter_runtime(code, 6, Update::HEAP_ALLOC);
    code.emit(|e| {
        e.mov_reg(ARG1, Gpr::x(21))?;
        e.add_imm(ARG5, Gpr::x(19), tmp_mem1 as u16, false)?;
        runtime_call(e, runtime)
    });
    emit_leave_runtime(code, 6, Update::HEAP_ALLOC);
    leave_runtime_frame(code);
    code.cbz(Gpr::w(0), error);
    code.emit(|e| e.ldr_uoff(ARG1, Gpr::x(19), tmp_mem1));
    code.emit(|e| e.ret(Gpr::x(30)));

    code.bind(error);
    code.emit(|e| {
        e.ldr_uoff(TMP2, Gpr::x(19), tmp_mem2)?;
        e.mov_const(TMP1, crate::guard::EXC_BADKEY)?;
        e.stp(TMP1, TMP2, Gpr::x(21), freason as i16)
    });
    emit_raise_without_bif(code, raise_exception);
}

/// `mov_imm(ARG4, 0); a.b(labels[raise_exception])`.
fn emit_raise_without_bif(code: &mut CodeBuffer, raise_exception: Label) {
    code.emit(|e| e.mov_const(ARG4, 0));
    code.b(raise_exception);
}
