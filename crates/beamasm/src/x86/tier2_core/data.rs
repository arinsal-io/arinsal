//! Beyond erts: x86-64 tier-2 emitters for list and tuple access and construction.
//!
//! The instruction forms are BeamAsm's. Construction differs in one point: a region never
//! moves `HTOP` between two re-execution points. Terms are written at `HTOP + pending`, where
//! `pending` counts the bytes the region has built since the dominating re-execution point, and
//! `HTOP` is advanced at the next re-execution point (or before the region leaves by a return or
//! a tail call). Every exit re-executes from the dominating point, so leaving `HTOP` unmoved
//! is exactly the baseline heap state there: the baseline builds the same terms again at the
//! same addresses. A heap test that fails exits the same way, so the baseline `test_heap` runs
//! the erts collection (`emit_garbage_collect`) with a baseline `c_p->i`; region code never calls
//! a collection.
// Anchors: erts/emulator/beam/jit/x86/instr_common.cpp (emit_get_list, emit_get_hd, emit_get_tl,
// emit_i_get_tuple_element, emit_put_cons, emit_append_cons, emit_store_cons, emit_put_tuple2,
// emit_test_heap, emit_gc_test), erts/emulator/beam/jit/x86/beam_asm_global.cpp
// (emit_garbage_collect), OTP-29.1.1.

use super::{Tier2Home, Tier2Loc, Tier2Operand, fits_i32};
use crate::common::args::{Relation, memory_relation};
use crate::x86::beam_asm::register::{ARG3, ARG4, E, HTOP, TMP1};
use crate::x86::beam_asm::{
    BeamAssembler, CpuFeature, TAG_PRIMARY_BOXED, TAG_PRIMARY_LIST, emit_boxed_val, get_car_ref,
    get_cdr_ref,
};
use crate::x86::beam_asm_global::GlobalLabels;
use crate::x86::beam_asm_module::BeamModuleAssembler;
use arinsal_x64::buf::Label;
use arinsal_x64::enc::{CondCode, Gp, Mem, Xmm, qword_ptr};

/// `make_arityval(0)` shift: the arity of a tuple header.
const HEADER_ARITY_OFFS: u32 = 6;

impl BeamModuleAssembler {
    /// Calls a shared fragment from region code.
    ///
    /// `IBifGuardShared` runs a BIF with `I = NULL`: a guard BIF returns a non-value, never raises,
    /// traps or publishes a PC. No fragment that raises is called from a region: a region raises
    /// with the PC of its baseline instruction (`emit_tier2_raise_int_badarith`), as module code
    /// raises with its own. The collection of a `test_heap` is called by
    /// [`Self::emit_tier2_garbage_collect`] alone.
    pub(in crate::x86) fn tier2_fragment_call(&mut self, label: GlobalLabels) {
        debug_assert!(
            matches!(
                label,
                GlobalLabels::IsEqExactShallowBoxedShared
                    | GlobalLabels::IBifGuardShared
                    | GlobalLabels::ArithEqShared
                    | GlobalLabels::ArithCompareShared
            ),
            "region code calls {label:?}, which may publish an unhandled region PC"
        );
        let fragment = self.ga_get(label);
        self.safe_fragment_call(fragment);
    }

    /// Stores `src` into the word at `dst`, using `TMP1` as scratch.
    pub(crate) fn tier2_store_mem(&mut self, dst: Mem, src: Tier2Operand) {
        self.tier2_store_mem_via(dst, src, TMP1);
    }

    /// Stores `src` into the word at `dst`, using `scratch` for a slot or a constant that
    /// does not fit an immediate.
    pub(crate) fn tier2_store_mem_via(&mut self, dst: Mem, src: Tier2Operand, scratch: Gp) {
        match src {
            Tier2Operand::Immed(w) | Tier2Operand::Word(w) if fits_i32(w as i64) => {
                self.asm.emit(|e| e.mov_mi(dst, w as i64));
            }
            Tier2Operand::Reg(r) => self.asm.emit(|e| e.mov_mr(dst, r)),
            _ => {
                self.tier2_load_reg(scratch, src);
                self.asm.emit(|e| e.mov_mr(dst, scratch));
            }
        }
    }

    /// Loads the word at `src` into the value location `dst`. A slot destination is copied through
    /// `xmm0`, so the address register may be `TMP1` and no value register is written but `dst`'s
    /// own.
    fn tier2_load_field(&mut self, dst: Tier2Loc, src: Mem) {
        match dst {
            Tier2Loc::Reg(r) => self.asm.emit(|e| e.mov_rm(r, src)),
            Tier2Loc::Home(h) => {
                if BeamAssembler::has_cpu_feature(CpuFeature::Avx) {
                    self.asm.emit(|e| e.vmovq_xm(Xmm(0), src));
                    self.asm.emit(|e| e.vmovq_mx(h.mem(8), Xmm(0)));
                } else {
                    self.asm.emit(|e| e.movq_xm(Xmm(0), src));
                    self.asm.emit(|e| e.movq_mx(h.mem(8), Xmm(0)));
                }
            }
        }
    }

    /// `get_hd` / `get_tl` of a value proved to be a cons cell: `dst := CAR(src)` or
    /// `CDR(src)`. Writes no value register but `dst` ([`super::Tier2Clobber::NONE`]).
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_get_hd, emit_get_tl), OTP-29.1.1.
    pub fn emit_tier2_get_list_field(&mut self, dst: Tier2Loc, src: Tier2Operand, tail: bool) {
        let cons = self.tier2_read_reg(src, TMP1);
        let offset = if tail { 8 } else { 0 } - i32::from(TAG_PRIMARY_LIST);
        self.tier2_load_field(dst, qword_ptr(cons, offset));
    }

    /// `get_list` of a value proved to be a cons cell: `hd := CAR(src)`, `tl := CDR(src)`, both
    /// read before either is written. Adjacent destination slots take one 16-byte load and
    /// store. Writes no value register but `hd`'s and `tl`'s ([`super::Tier2Clobber::NONE`]).
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_get_list), OTP-29.1.1.
    pub fn emit_tier2_get_list(&mut self, hd: Tier2Loc, tl: Tier2Loc, src: Tier2Operand) {
        let cons = self.tier2_read_reg(src, TMP1);
        let cons = self.asm.emit_ptr_val(cons, cons);
        if let (Tier2Loc::Home(h), Tier2Loc::Home(t)) = (hd, tl) {
            match memory_relation(h.to_arg_val(), t.to_arg_val()) {
                Relation::Consecutive => {
                    self.asm.vmovups_xm(Xmm(0), get_car_ref(cons, 16));
                    self.asm.vmovups_mx(h.mem(16), Xmm(0));
                    return;
                }
                Relation::ReverseConsecutive if BeamAssembler::has_cpu_feature(CpuFeature::Avx) => {
                    self.asm
                        .emit(|e| e.vpermilpd_xmi(Xmm(0), get_car_ref(cons, 16), 1));
                    self.asm.vmovups_mx(t.mem(16), Xmm(0));
                    return;
                }
                Relation::None | Relation::ReverseConsecutive => {}
            }
        }
        // A destination register may be the cell's own register (the list dies here): that
        // half is loaded last.
        if hd == Tier2Loc::Reg(cons) {
            self.tier2_load_field(tl, get_cdr_ref(cons, 8));
            self.tier2_load_field(hd, get_car_ref(cons, 8));
        } else {
            self.tier2_load_field(hd, get_car_ref(cons, 8));
            self.tier2_load_field(tl, get_cdr_ref(cons, 8));
        }
    }

    /// `i_get_tuple_element` of a value proved to be a tuple with more than `index` elements:
    /// `dst := element(index + 1, src)`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_load_tuple_ptr,
    // emit_i_get_tuple_element), OTP-29.1.1.
    pub fn emit_tier2_get_tuple_element(&mut self, dst: Tier2Loc, src: Tier2Operand, index: u32) {
        let element = i32::try_from((u64::from(index) + 1) * 8).expect("tuple element offset");
        let tuple = self.tier2_read_reg(src, TMP1);
        let boxed = self.asm.emit_ptr_val(tuple, tuple);
        self.tier2_load_field(dst, emit_boxed_val(boxed, element, 8));
    }

    /// Writes the tagged pointer `HTOP + offset` into the value location `dst`.
    fn tier2_store_heap_ptr(&mut self, dst: Tier2Loc, offset: i32) {
        match dst {
            Tier2Loc::Reg(r) => self.asm.emit(|e| e.lea(r, qword_ptr(HTOP, offset))),
            Tier2Loc::Home(h) => {
                self.asm.emit(|e| e.lea(TMP1, qword_ptr(HTOP, offset)));
                self.asm.emit(|e| e.mov_mr(h.mem(8), TMP1));
            }
        }
    }

    /// `put_cons` / `append_cons`: writes the cell `[head | tail]` at `HTOP + offset` and stores
    /// its tagged pointer in `dst`. Head and tail in adjacent slots move as one 16-byte pair, as
    /// BeamAsm does. `HTOP` itself is advanced by [`Self::emit_tier2_commit_htop`].
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_put_cons, emit_append_cons,
    // emit_store_cons), OTP-29.1.1.
    pub fn emit_tier2_put_cons(
        &mut self,
        dst: Tier2Loc,
        head: Tier2Operand,
        tail: Tier2Operand,
        offset: i32,
    ) {
        let cell = Mem::base_disp(HTOP, offset, 16);
        match (head, tail) {
            (Tier2Operand::Home(h), Tier2Operand::Home(t)) => {
                match memory_relation(h.to_arg_val(), t.to_arg_val()) {
                    Relation::Consecutive => {
                        self.asm.vmovups_xm(Xmm(0), h.mem(16));
                        self.asm.vmovups_mx(cell, Xmm(0));
                    }
                    Relation::ReverseConsecutive
                        if BeamAssembler::has_cpu_feature(CpuFeature::Avx) =>
                    {
                        self.asm.emit(|e| e.vpermilpd_xmi(Xmm(0), t.mem(16), 1));
                        self.asm.vmovups_mx(cell, Xmm(0));
                    }
                    Relation::None | Relation::ReverseConsecutive => {
                        self.tier2_store_mem(qword_ptr(HTOP, offset), head);
                        self.tier2_store_mem(qword_ptr(HTOP, offset + 8), tail);
                    }
                }
            }
            _ => {
                self.tier2_store_mem(qword_ptr(HTOP, offset), head);
                self.tier2_store_mem(qword_ptr(HTOP, offset + 8), tail);
            }
        }
        self.tier2_store_heap_ptr(dst, offset + i32::from(TAG_PRIMARY_LIST));
    }

    /// The next cell of a list a region builds front to back: the heap test of the frame the
    /// elided body self call would `allocate` (one slot; the return address its `call` pushes is
    /// the second word, which `allocate`'s test does not count), then `[head | the next cell]` at
    /// `HTOP + offset`. The cell takes the frame's two words from the space between the heap top
    /// and the stack, so the test decides as the baseline's on the same element. The tail is final
    /// when the next cell is built; the loop's end writes the last one.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_allocate_heap: `emit_gc_test`
    // with `NeedStack` words) and (emit_put_list), OTP-29.1.1.
    pub fn emit_tier2_cons_cell(&mut self, head: Tier2Operand, offset: i32, fail: Label) {
        self.emit_tier2_heap_check(offset, 1, fail);
        self.tier2_store_mem(qword_ptr(HTOP, offset), head);
        let next = offset + 16 + i32::from(TAG_PRIMARY_LIST);
        self.asm.emit(|e| e.lea(TMP1, qword_ptr(HTOP, next)));
        self.asm
            .emit(|e| e.mov_mr(qword_ptr(HTOP, offset + 8), TMP1));
    }

    /// `put_tuple2`: writes the arity word and `elems` at `HTOP + offset` and stores the tagged
    /// pointer in `dst`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_put_tuple2), OTP-29.1.1.
    pub fn emit_tier2_put_tuple(&mut self, dst: Tier2Loc, elems: &[Tier2Operand], offset: i32) {
        let arity_word = (elems.len() as u64) << HEADER_ARITY_OFFS;
        self.tier2_store_mem(qword_ptr(HTOP, offset), Tier2Operand::Word(arity_word));
        for (i, &elem) in elems.iter().enumerate() {
            let field = offset + i32::try_from((i + 1) * 8).expect("tuple field offset");
            self.tier2_store_mem(qword_ptr(HTOP, field), elem);
        }
        self.tier2_store_heap_ptr(dst, offset + i32::from(TAG_PRIMARY_BOXED));
    }

    /// The heap test of `test_heap` inside a region: jumps to `fail` unless `need` words plus
    /// `S_RESERVED` fit between the baseline heap top (`HTOP + pending`, the region's pending
    /// terms included) and the stack (`E`). The failure re-executes the baseline, whose heap
    /// test then collects exactly as erts does.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_gc_test: the comparison
    // `HTOP + (need + S_RESERVED) * 8 > E`), OTP-29.1.1.
    pub fn emit_tier2_heap_check(&mut self, pending: i32, need: u32, fail: Label) {
        let bytes_needed = pending
            + i32::try_from((u64::from(need) + arinsal_term::s_reserved() as u64) * 8)
                .expect("heap need");
        // erts compares through ARG3; `TMP1` keeps every value register for values.
        self.asm
            .emit(|e| e.lea(TMP1, qword_ptr(HTOP, bytes_needed)));
        self.asm.emit(|e| e.cmp_rr(TMP1, E));
        self.asm.jcc(CondCode::A, fail);
    }

    /// The frame of `allocate` whose heap test an earlier combined test covers.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_allocate_heap: `sub E`),
    // OTP-29.1.1.
    pub fn emit_tier2_allocate_frame(&mut self, stack: u16) {
        if stack > 0 {
            self.asm.emit(|e| e.sub_ri(E, i64::from(stack) * 8));
        }
    }

    /// The baseline's own heap test at a point where the region asked for more: jumps to `fits`
    /// when `need` words fit, so the baseline collects nowhere here.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_gc_test: the comparison),
    // OTP-29.1.1.
    pub fn emit_tier2_heap_fits(&mut self, need: u32, fits: Label) {
        let bytes_needed = i32::try_from((u64::from(need) + arinsal_term::s_reserved() as u64) * 8)
            .expect("heap need");
        self.asm
            .emit(|e| e.lea(TMP1, qword_ptr(HTOP, bytes_needed)));
        self.asm.emit(|e| e.cmp_rr(TMP1, E));
        self.asm.jcc(CondCode::BE, fits);
    }

    /// The collection of a failed `test_heap`: the baseline's need and `Live` in the arguments
    /// `emit_gc_test` passes, then the `garbage_collect` fragment. The roots are in `X0..live-1`;
    /// every value register is clobbered.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_gc_test: `mov ARG4, Live;
    // fragment_call(garbage_collect)` with `ARG3 = HTOP + (need + S_RESERVED) * 8`),
    // OTP-29.1.1.
    pub fn emit_tier2_garbage_collect(&mut self, need: u32, live: u16) {
        let bytes_needed = i32::try_from((u64::from(need) + arinsal_term::s_reserved() as u64) * 8)
            .expect("heap need");
        self.asm
            .emit(|e| e.lea(ARG3, qword_ptr(HTOP, bytes_needed)));
        self.asm.mov_imm(ARG4, u64::from(live));
        // `fragment_call` is an `aligned_call`: the return address on the Erlang stack is a CP
        // the collection scans past (`is_CP`).
        self.asm.emit_assert_redzone_unused();
        let fragment = self.ga_get(GlobalLabels::GarbageCollect);
        self.aligned_call_fragment(fragment);
    }

    /// `init_yregs`: stores `[]` in every listed Y register.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:569-648 (emit_init_yregs), OTP-29.1.1.
    pub fn emit_tier2_init_yregs(&mut self, ys: &[Tier2Home]) {
        self.asm.mov_imm(TMP1, arinsal_term::Term::NIL.word());
        for &y in ys {
            self.asm.emit(|e| e.mov_mr(y.mem(8), TMP1));
        }
    }

    /// Advances `HTOP` over the `bytes` the region built since the last re-execution point
    /// (BeamAsm's `store_cons` / the `add HTOP` of `put_tuple2`).
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp (emit_store_cons), OTP-29.1.1.
    pub fn emit_tier2_commit_htop(&mut self, bytes: i32) {
        if bytes != 0 {
            self.asm.emit(|e| e.add_ri(HTOP, i64::from(bytes)));
        }
    }
}
