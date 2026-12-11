//! Port of erts/emulator/beam/jit/x86/instr_common.cpp, OTP-29.1.1.

use crate::common::args::Type;
use arinsal_x64::enc::{self, Xmm};

use arinsal_term::{Term, atoms};
use arinsal_x64::enc::{CondCode, Mem, qword_ptr};

use super::beam_asm::register::{
    ARG1, ARG1D, ARG2, ARG2D, ARG3, ARG3D, ARG4, ARG5, ARG5D, C_P, E, HTOP, RET, RETB, RETD,
};
use super::beam_asm::{
    BeamAssembler, CpuFeature, Disp, Distance, Imm, TAG_PRIMARY_BOXED, TAG_PRIMARY_LIST,
    TAG_PRIMARY_MASK, emit_boxed_val, get_arg_ref, get_car_ref, get_cdr_ref, get_y_ref, process,
    process_ref, tmp_mem_q,
};
use super::beam_asm::{Update, get_x_ref_at};
use super::beam_asm_global::{BeamGlobalAssembler, GlobalLabels};
use super::beam_asm_module::{BeamModuleAssembler, Patch, PatchCatch, arg_label, arg_word};
use super::rt::addr;
pub use super::rt::{
    add_stacktrace, build_stacktrace, erl_is_function, erts_cmp_atoms, erts_cmp_compound,
    erts_continue_exit_process, erts_do_exit_process, erts_pd_hash_get, erts_pd_hash_get_with_hx,
    erts_sanitize_freason, perf_counter_address, raw_raise,
};
use crate::common::args::{
    ArgAtom, ArgLabel, ArgRegister, ArgSmall, ArgSource, ArgVal, ArgWord, ArgYRegister,
};
use crate::common::args::{Relation, memory_relation};
use crate::common::types::{BeamModuleAssemblerCommon, type_id};
use arinsal_term::TermKind;
use arinsal_term::raw::{Cons, Tuple, bitstring_extent, term_from_bits};

const NIL: i64 = 0x3b;
const TAG_IMMED1_MASK: i64 = 0x0f;
const TAG_IMMED1_SMALL: i64 = 0x0f;
const TAG_IMMED1_PID: i64 = 0x03;
const TAG_IMMED1_PORT: i64 = 0x07;
const TAG_IMMED2_MASK: i64 = 0x3f;
const TAG_IMMED2_ATOM: i64 = 0x0b;
const TAG_HEADER_MASK: i64 = 0x3f;
const TAG_PTR_MASK: i64 = 0x7;
const TAG_HEADER_POS_BIG: i64 = 0x08;
const TAG_HEADER_REF: i64 = 0x10;
const TAG_HEADER_FLOAT: i64 = 0x58;
const TAG_HEADER_FLOAT_MASKED: i64 = TAG_HEADER_FLOAT & TAG_HEADER_MASK;
const TAG_HEADER_EXTERNAL_PID: i64 = 0x30;
const TAG_HEADER_EXTERNAL_PORT: i64 = 0x34;
const TAG_HEADER_EXTERNAL_REF: i64 = 0x38;
const TAG_HEADER_HEAP_BITS: i64 = 0x20;
const TAG_HEADER_MAP: i64 = 0x2c;
const BITSTRING_TAG_MASK: i64 = 0x3b;
const BIG_TAG_MASK: i64 = 0x3b;
const FUN_SUBTAG: i64 = 0x14;
const AM_FALSE: i64 = 0x0b;
const AM_TRUE: i64 = 0x4b;
const HEADER_SUB_BITS: i64 = 0x124;
const HEADER_ARITY_OFFS: i64 = 6;
const FUN_HEADER_ARITY_OFFS: i64 = HEADER_ARITY_OFFS + 2;
const TAG_HEADER_NEG_BIG: i64 = 0x0c;
const TAG_HEADER_FLONUM: i64 = 0x58;
const TAG_IMMED1_SIZE: i64 = 4;
const MAP_HEADER_FLATMAP: i64 = 0x12c;
const SUB_BITS_START_OFFSET: i32 = 16;
const SUB_BITS_END_OFFSET: i32 = 24;
const ERTS_MAX_UINT64_HEAP_SIZE: u64 = 2;
const POS_BIGNUM_HEADER_ONE_DIGIT: i64 = (1 << HEADER_ARITY_OFFS) | TAG_HEADER_POS_BIG;

fn is_int32(value: i64) -> bool {
    value as i32 as i64 == value
}

fn literal_is_list_of_immediates(term: arinsal_term::Term) -> Option<(usize, arinsal_term::Term)> {
    let mut current = term;
    let mut len = 0;
    let mut first = None;
    loop {
        if current == arinsal_term::Term::NIL {
            return Some((len, first.unwrap_or(arinsal_term::Term::NIL)));
        }
        let cell = Cons::try_from(current).ok()?;
        let head = cell.head();
        if !head.is_immed() {
            return None;
        }
        first.get_or_insert(head);
        len += 1;
        current = cell.tail();
    }
}

fn literal_is_shallow_boxed(term: arinsal_term::Term) -> bool {
    if term.classify() == TermKind::Tuple {
        return Tuple::try_from(term)
            .is_ok_and(|tuple| tuple.elements().all(|value| value.is_immed()));
    }
    let Some(header) = term.header() else {
        return false;
    };
    let subtag = (header as i64) & BIG_TAG_MASK;
    matches!(subtag, TAG_HEADER_POS_BIG | TAG_HEADER_NEG_BIG) || header as i64 == TAG_HEADER_FLONUM
}

fn literal_is_empty_bitstring(term: arinsal_term::Term) -> bool {
    bitstring_extent(term).is_some_and(|(_, bits)| bits == 0)
}

fn literal_is_empty_map(term: arinsal_term::Term) -> bool {
    term.classify() == TermKind::Map
        && term.is_flatmap()
        && term
            .flatmap_keys_tuple()
            .and_then(|keys| Tuple::try_from(keys).ok())
            .is_some_and(|tuple| tuple.arity() == 0)
}

fn emit_vmovsd(m: &mut BeamAssembler, dst: arinsal_x64::enc::Xmm, src: arinsal_x64::enc::Mem) {
    if BeamAssembler::has_cpu_feature(CpuFeature::Avx) {
        m.emit(|e| e.vmovsd_xm(dst, src))
    } else {
        m.emit(|e| e.movsd_xm(dst, src))
    }
}

fn emit_vucomisd_xx(m: &mut BeamAssembler, lhs: arinsal_x64::enc::Xmm, rhs: arinsal_x64::enc::Xmm) {
    if BeamAssembler::has_cpu_feature(CpuFeature::Avx) {
        m.emit(|e| e.vucomisd_xx(lhs, rhs))
    } else {
        m.emit(|e| e.ucomisd_xx(lhs, rhs))
    }
}

fn arg_ref(arg: ArgVal, size: u8) -> Mem {
    get_arg_ref(arg, size)
}

fn immediate_word(arg: ArgVal) -> i64 {
    match arg {
        ArgVal {
            ty: Type::Immediate,
            val: word,
        } => word as i64,
        _ => unreachable!("immediate operand"),
    }
}

impl BeamModuleAssembler {
    /// `i_move Src Dst`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:654-661 (emit_i_move), OTP-29.1.1.
    pub fn emit_i_move(&mut self, src: ArgSource, dst: ArgRegister) {
        let spill = self.alloc_temp_reg();
        self.mov_arg(dst.into(), src.into(), spill)
    }

    /// `init_yregs Size Ys`: stores NIL in every listed Y register, using `stosq` for runs
    /// of consecutive ones.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:569-648 (emit_init_yregs),
    // OTP-29.1.1.
    pub fn emit_init_yregs(&mut self, size: ArgWord, args: &[ArgVal]) {
        let count = usize::try_from(size.get()).expect("init_yregs count fits usize");
        debug_assert_eq!(count, args.len());
        if count == 1 {
            return self.mov_arg_word(args[0], Term::NIL.word(), ARG1);
        }
        let mut i = 0;
        let mut y_ptr: i64 = -1;
        self.asm.mov_imm(enc::RAX, Term::NIL.word());
        while i < count {
            let first = args[i].r#as::<ArgYRegister>();
            let first_y = first.get();
            let mut slots = 1;
            while i + slots < count
                && first_y as usize + slots == args[i + slots].r#as::<ArgYRegister>().get() as usize
            {
                slots += 1;
            }
            let a = &mut self.asm;
            if slots == 1 {
                a.emit(|e| e.mov_mr(get_y_ref(first, 8), enc::RAX));
            } else {
                if first_y == 0 {
                    // With NATIVE_ERLANG_STACK, `mov` is two bytes shorter than `lea`.
                    a.emit(|e| e.mov_rr(enc::RDI, super::beam_asm::register::E));
                    y_ptr = 0;
                } else if y_ptr < 0 {
                    y_ptr = i64::from(first_y);
                    a.emit(|e| e.lea(enc::RDI, get_y_ref(first, 8)));
                } else {
                    let offset = (i64::from(first_y) - y_ptr) * 8;
                    a.emit(|e| e.add_ri(enc::RDI, offset));
                    y_ptr = i64::from(first_y);
                }
                if slots <= 4 {
                    for _ in 0..slots {
                        a.emit(|e| e.stosq());
                    }
                } else {
                    a.mov_imm(enc::RCX, slots as u64);
                    a.emit(|e| e.rep_stosq());
                }
                y_ptr += slots as i64;
            }
            i += slots;
        }
    }

    /// `move_two_words Src1 Dst1 Src2 Dst2`: two adjacent words to adjacent destinations.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:663-707 (emit_move_two_words),
    // OTP-29.1.1.
    pub fn emit_move_two_words(
        &mut self,
        src1: ArgSource,
        dst1: ArgRegister,
        src2: ArgSource,
        dst2: ArgRegister,
    ) {
        let (src1, dst1, src2, dst2) = (src1.into(), dst1.into(), src2.into(), dst2.into());
        let reg = |arg| get_arg_ref(arg, 8);
        let src_ptr = reg(src1).with_size(16);
        debug_assert!(
            memory_relation(src1, src2) == Relation::Consecutive,
            "move_two_words sources not consecutive"
        );
        let (d1, d2) = (reg(dst1), reg(dst2));
        match memory_relation(dst1, dst2) {
            Relation::Consecutive => {
                let dst_ptr = d1.with_size(16);
                self.preserve_cache(&[], &[d1, d2], |m| {
                    m.asm.vmovups_xm(Xmm(0), src_ptr);
                    {
                        m.asm.vmovups_mx(dst_ptr, Xmm(0));
                    }
                })
            }
            Relation::ReverseConsecutive => {
                let dst_ptr = d2.with_size(16);
                if BeamAssembler::has_cpu_feature(CpuFeature::Avx) {
                    // "(moving and swapping)": load and swap.
                    self.preserve_cache(&[], &[d1, d2], |m| {
                        m.asm.emit(|e| e.vpermilpd_xmi(Xmm(0), src_ptr, 1));
                        {
                            m.asm.emit(|e| e.vmovups_mx(dst_ptr, Xmm(0)));
                        }
                    })
                } else {
                    self.mov_arg_to_reg(ARG1, src1);
                    self.mov_arg_to_reg(ARG2, src2);
                    self.mov_arg_from_reg(dst1, ARG1);
                    self.mov_arg_from_reg(dst2, ARG2)
                }
            }
            Relation::None => debug_assert!(false, "move_two_words destinations not adjacent"),
        }
    }

    /// `swap R1 R2`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:709-748 (emit_swap), OTP-29.1.1.
    pub fn emit_swap(&mut self, r1: ArgRegister, r2: ArgRegister) {
        let (r1, r2) = (r1.into(), r2.into());
        let reg = |arg| get_arg_ref(arg, 8);
        let (m1, m2) = (reg(r1), reg(r2));
        let relation = if BeamAssembler::has_cpu_feature(CpuFeature::Avx) {
            memory_relation(r1, r2)
        } else {
            Relation::None
        };
        let ptr = match relation {
            Relation::Consecutive => m1.with_size(16),
            Relation::ReverseConsecutive => m2.with_size(16),
            Relation::None => {
                self.mov_arg_to_reg(ARG1, r1);
                self.mov_arg_to_reg(ARG2, r2);
                self.mov_arg_from_reg(r2, ARG1);
                return self.mov_arg_from_reg(r1, ARG2);
            }
        };
        // "(swapping using AVX)": load and swap, then store back.
        self.preserve_cache(&[], &[m1, m2], |m| {
            m.asm.emit(|e| e.vpermilpd_xmi(Xmm(0), ptr, 1));
            {
                m.asm.emit(|e| e.vmovups_mx(ptr, Xmm(0)));
            }
        })
    }

    /// `i_trim Words`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:650-652 (emit_i_trim), OTP-29.1.1.
    pub fn emit_i_trim(&mut self, words: ArgWord) {
        self.trim_preserve_cache(words)
    }

    /// `self Dst`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:914-924 (emit_self), OTP-29.1.1.
    pub fn emit_self(&mut self, dst: ArgRegister) {
        let reg = self.alloc_temp_reg();
        self.preserve_cache(&[reg], &[], |m| {
            m.asm
                .emit(|e| e.mov_rm(reg, process_ref(process::SELF_PID, 8)));
        });
        self.mov_arg_from_reg(dst.into(), reg)
    }

    /// `jump Fail`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1140-1142 (emit_jump), OTP-29.1.1.
    pub fn emit_jump(&mut self, fail: ArgLabel) {
        let label = self.resolve_beam_label(fail);
        self.asm.jmp(label);
    }

    /// `get_list Src Hd Tl`, with the boxed source pointer already in `src`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:303-352 (emit_get_list), OTP-29.1.1.
    fn emit_get_list_from_reg(
        &mut self,
        src: arinsal_x64::enc::Gp,
        hd: ArgRegister,
        tl: ArgRegister,
    ) {
        let (hd, tl) = (hd.into(), tl.into());
        let boxed_ptr = self.asm.emit_ptr_val(src, src);
        let hd_ref = arg_ref(hd, 8);
        let tl_ref = arg_ref(tl, 8);
        match memory_relation(hd, tl) {
            Relation::Consecutive => {
                let dst_ptr = arg_ref(hd, 16);
                let src_ptr = get_car_ref(boxed_ptr, 16);
                self.preserve_cache(&[], &[hd_ref, tl_ref], |m| {
                    m.asm.vmovups_xm(Xmm(0), src_ptr);
                    {
                        m.asm.vmovups_mx(dst_ptr, Xmm(0));
                    }
                });
            }
            Relation::ReverseConsecutive if BeamAssembler::has_cpu_feature(CpuFeature::Avx) => {
                let dst_ptr = arg_ref(tl, 16);
                let src_ptr = get_car_ref(boxed_ptr, 16);
                self.preserve_cache(&[], &[hd_ref, tl_ref], |m| {
                    m.asm.emit(|e| e.vpermilpd_xmi(Xmm(0), src_ptr, 1));
                    {
                        m.asm.vmovups_mx(dst_ptr, Xmm(0));
                    }
                });
            }
            Relation::None | Relation::ReverseConsecutive => {
                self.preserve_cache(&[ARG2, ARG3], &[], |m| {
                    m.asm.emit(|e| e.mov_rm(ARG2, get_car_ref(boxed_ptr, 8)));
                    {
                        m.asm.emit(|e| e.mov_rm(ARG3, get_cdr_ref(boxed_ptr, 8)));
                    }
                });
                self.mov_arg_from_reg(hd, ARG2);
                self.mov_arg_from_reg(tl, ARG3);
            }
        }
    }

    /// `get_list Src Hd Tl`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:354-359 (emit_get_list), OTP-29.1.1.
    pub fn emit_get_list(&mut self, src: ArgRegister, hd: ArgRegister, tl: ArgRegister) {
        self.mov_arg_to_reg(ARG1, src.into());
        self.emit_get_list_from_reg(ARG1, hd, tl)
    }

    /// `get_hd Src Hd`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:361-370 (emit_get_hd), OTP-29.1.1.
    pub fn emit_get_hd(&mut self, src: ArgRegister, hd: ArgRegister) {
        self.mov_arg_to_reg(ARG1, src.into());
        let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
        self.mov_preserve_cache_load(ARG2, get_car_ref(boxed_ptr, 8));
        self.mov_arg_from_reg(hd.into(), ARG2)
    }

    /// `get_tl Src Tl`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:372-381 (emit_get_tl), OTP-29.1.1.
    pub fn emit_get_tl(&mut self, src: ArgRegister, tl: ArgRegister) {
        self.mov_arg_to_reg(ARG1, src.into());
        let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
        self.mov_preserve_cache_load(ARG2, get_cdr_ref(boxed_ptr, 8));
        self.mov_arg_from_reg(tl.into(), ARG2)
    }

    /// Fused `is_nonempty_list` followed by `get_list` on the same source.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:383-391
    // (emit_is_nonempty_list_get_list), OTP-29.1.1.
    pub fn emit_is_nonempty_list_get_list(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        hd: ArgRegister,
        tl: ArgRegister,
    ) {
        self.mov_arg_to_reg(RET, src.into());
        let fail = self.resolve_beam_label(fail);
        self.emit_is_cons(fail, RET, Distance::Long);
        self.emit_get_list_from_reg(RET, hd, tl)
    }

    /// Fused `is_nonempty_list` followed by `get_hd` on the same source.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:393-404
    // (emit_is_nonempty_list_get_hd), OTP-29.1.1.
    pub fn emit_is_nonempty_list_get_hd(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        hd: ArgRegister,
    ) {
        self.mov_arg_to_reg(RET, src.into());
        let fail = self.resolve_beam_label(fail);
        self.emit_is_cons(fail, RET, Distance::Long);
        let ptr = self.asm.emit_ptr_val(RET, RET);
        self.mov_preserve_cache_load(ARG2, get_car_ref(ptr, 8));
        self.mov_arg_from_reg(hd.into(), ARG2)
    }

    /// Fused `is_nonempty_list` followed by `get_tl` on the same source.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:406-417
    // (emit_is_nonempty_list_get_tl), OTP-29.1.1.
    pub fn emit_is_nonempty_list_get_tl(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        tl: ArgRegister,
    ) {
        self.mov_arg_to_reg(RET, src.into());
        let fail = self.resolve_beam_label(fail);
        self.emit_is_cons(fail, RET, Distance::Long);
        let ptr = self.asm.emit_ptr_val(RET, RET);
        self.mov_preserve_cache_load(ARG2, get_cdr_ref(ptr, 8));
        self.mov_arg_from_reg(tl.into(), ARG2)
    }

    /// Loads a tuple source into ARG2 and removes its boxed pointer tag.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:450-454 (emit_load_tuple_ptr),
    // OTP-29.1.1.
    pub fn emit_load_tuple_ptr(&mut self, term: ArgSource) {
        self.mov_arg_to_reg(ARG2, term.into());
        self.asm.emit_ptr_val(ARG2, ARG2);
    }

    /// Fetches one tuple element from the tuple pointer already in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:480-495
    // (emit_i_get_tuple_element), OTP-29.1.1.
    pub fn emit_i_get_tuple_element(
        &mut self,
        _src: ArgSource,
        element: ArgWord,
        dst: ArgRegister,
    ) {
        let element = Disp::try_from(element.get())
            .expect("tuple element displacement")
            .get();
        let tmp_reg = self.alloc_temp_reg();
        self.preserve_cache(&[tmp_reg], &[], |m| {
            m.asm
                .emit(|e| e.mov_rm(tmp_reg, emit_boxed_val(ARG2, element, 8)));
        });
        self.mov_arg_from_reg(dst.into(), tmp_reg)
    }

    /// Fetches one tuple element and swaps it with the other destination.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:497-515
    // (emit_get_tuple_element_swap), OTP-29.1.1.
    pub fn emit_get_tuple_element_swap(
        &mut self,
        _src: ArgSource,
        element: ArgWord,
        dst: ArgRegister,
        other_dst: ArgRegister,
    ) {
        let element = Disp::try_from(element.get())
            .expect("tuple element displacement")
            .get();
        let other_dst = other_dst.into();
        self.preserve_cache(&[ARG1, ARG3], &[], |m| {
            m.mov_arg_to_reg(ARG1, other_dst);
            {
                m.asm
                    .emit(|e| e.mov_rm(ARG3, emit_boxed_val(ARG2, element, 8)));
            }
        });
        self.mov_arg_from_reg(dst.into(), ARG1);
        self.mov_arg_from_reg(other_dst, ARG3)
    }

    /// Fetches two consecutive tuple elements from the tuple pointer already in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:519-567
    // (emit_get_two_tuple_elements), OTP-29.1.1.
    pub fn emit_get_two_tuple_elements(
        &mut self,
        _src: ArgSource,
        element: ArgWord,
        dst1: ArgRegister,
        dst2: ArgRegister,
    ) {
        let element = Disp::try_from(element.get())
            .expect("tuple element displacement")
            .get();
        let (dst1, dst2) = (dst1.into(), dst2.into());
        let element_ptr = emit_boxed_val(ARG2, element, 16);
        match memory_relation(dst1, dst2) {
            Relation::Consecutive => {
                let dst_ptr = arg_ref(dst1, 16);
                let first = arg_ref(dst1, 8);
                let second = arg_ref(dst2, 8);
                self.preserve_cache(&[], &[first, second], |m| {
                    m.asm.vmovups_xm(Xmm(0), element_ptr);
                    {
                        m.asm.vmovups_mx(dst_ptr, Xmm(0));
                    }
                });
            }
            Relation::ReverseConsecutive if BeamAssembler::has_cpu_feature(CpuFeature::Avx) => {
                let dst_ptr = arg_ref(dst2, 16);
                let first = arg_ref(dst1, 8);
                let second = arg_ref(dst2, 8);
                self.preserve_cache(&[], &[first, second], |m| {
                    m.asm.emit(|e| e.vpermilpd_xmi(Xmm(0), element_ptr, 1));
                    {
                        m.asm.vmovups_mx(dst_ptr, Xmm(0));
                    }
                });
            }
            Relation::None | Relation::ReverseConsecutive => {
                self.asm
                    .emit(|e| e.mov_rm(ARG1, emit_boxed_val(ARG2, element, 8)));
                self.asm
                    .emit(|e| e.mov_rm(ARG3, emit_boxed_val(ARG2, element + 8, 8)));
                self.mov_arg_from_reg(dst1, ARG1);
                self.mov_arg_from_reg(dst2, ARG3);
            }
        }
    }

    /// Writes a cons cell at HTOP and leaves its tagged pointer in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:763-801 (emit_put_cons), OTP-29.1.1.
    pub fn emit_put_cons(&mut self, hd: ArgSource, tl: ArgSource) {
        let (hd, tl) = (hd.into(), tl.into());
        match memory_relation(hd, tl) {
            Relation::Consecutive => {
                let src_ptr = arg_ref(hd, 16);
                let dst_ptr = Mem::base_disp(HTOP, 0, 16);
                self.preserve_cache(&[], &[], |m| {
                    m.asm.vmovups_xm(Xmm(0), src_ptr);
                    {
                        m.asm.vmovups_mx(dst_ptr, Xmm(0));
                    }
                });
            }
            Relation::ReverseConsecutive if BeamAssembler::has_cpu_feature(CpuFeature::Avx) => {
                let src_ptr = arg_ref(tl, 16);
                let dst_ptr = Mem::base_disp(HTOP, 0, 16);
                self.preserve_cache(&[], &[], |m| {
                    m.asm.emit(|e| e.vpermilpd_xmi(Xmm(0), src_ptr, 1));
                    {
                        m.asm.vmovups_mx(dst_ptr, Xmm(0));
                    }
                });
            }
            Relation::None | Relation::ReverseConsecutive => {
                self.mov_arg_to_mem(Mem::base_disp(HTOP, 0, 8), hd, ARG1);
                self.mov_arg_to_mem(Mem::base_disp(HTOP, 8, 8), tl, ARG1);
            }
        }
        self.preserve_cache(&[ARG2], &[], |m| {
            m.asm
                .emit(|e| e.lea(ARG2, Mem::base_disp(HTOP, i32::from(TAG_PRIMARY_LIST), 8)));
        })
    }

    /// Writes the arity word and fields of a tuple at HTOP, then stores its tagged pointer.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:825-912 (emit_put_tuple2), OTP-29.1.1.
    pub fn emit_put_tuple2(&mut self, dst: ArgRegister, arity_word: ArgWord, args: &[ArgVal]) {
        debug_assert!(
            arity_word.get() >> 6 == args.len() as u64,
            "tuple arity and fields disagree"
        );
        let arity_dst = Mem::base_disp(HTOP, 0, 8);
        self.mov_arg_to_mem(arity_dst, arity_word.into(), ARG1);

        let mut index = 0;
        let mut repeated_value = ArgVal::word(0);
        while index < args.len() {
            let offset = Disp::try_from((index + 1) * 8).expect("tuple field displacement");
            let dst_ptr = Mem::base_disp(HTOP, offset.get(), 8);
            if index + 1 == args.len() {
                self.mov_arg_to_mem(dst_ptr, args[index], ARG1);
                index += 1;
                continue;
            }
            match memory_relation(args[index], args[index + 1]) {
                Relation::Consecutive => {
                    let src_ptr = arg_ref(args[index], 16);
                    let dst_ptr = dst_ptr.with_size(16);
                    self.preserve_cache(&[], &[], |m| {
                        m.asm.vmovups_xm(Xmm(0), src_ptr);
                        {
                            m.asm.vmovups_mx(dst_ptr, Xmm(0));
                        }
                    });
                    index += 2;
                }
                Relation::ReverseConsecutive if BeamAssembler::has_cpu_feature(CpuFeature::Avx) => {
                    let src_ptr = arg_ref(args[index + 1], 16);
                    let dst_ptr = dst_ptr.with_size(16);
                    self.preserve_cache(&[], &[], |m| {
                        m.asm.emit(|e| e.vpermilpd_xmi(Xmm(0), src_ptr, 1));
                        {
                            m.asm.vmovups_mx(dst_ptr, Xmm(0));
                        }
                    });
                    index += 2;
                }
                Relation::ReverseConsecutive => {
                    self.mov_arg_to_mem(dst_ptr, args[index], ARG1);
                    index += 1;
                }
                Relation::None => {
                    if repeated_value == args[index] {
                        self.mov_preserve_cache_store(dst_ptr, RET);
                        index += 1;
                        continue;
                    }
                    let mut end = index + 1;
                    while end < args.len() && args[index] == args[end] {
                        end += 1;
                    }
                    if end - index < 2 {
                        self.mov_arg_to_mem(dst_ptr, args[index], ARG1);
                    } else {
                        repeated_value = args[index];
                        self.mov_arg_to_reg(RET, repeated_value);
                        while index < end {
                            let offset =
                                Disp::try_from((index + 1) * 8).expect("tuple field displacement");
                            let element_dst = Mem::base_disp(HTOP, offset.get(), 8);
                            self.preserve_cache(&[], &[], |m| {
                                m.asm.emit(|e| e.mov_mr(element_dst, RET));
                            });
                            index += 1;
                        }
                        continue;
                    }
                    index += 1;
                }
            }
        }

        let tuple_size = Imm::from((args.len() as u64 + 1) * 8);
        let tmp_reg = self.alloc_temp_reg();
        self.preserve_cache(&[HTOP, tmp_reg], &[], |m| {
            m.asm.emit(|e| {
                e.lea(
                    tmp_reg,
                    Mem::base_disp(HTOP, i32::from(TAG_PRIMARY_BOXED), 8),
                )
            });
            {
                m.asm.emit(|e| e.add_ri(HTOP, tuple_size.get()));
            }
        });
        self.mov_arg_from_reg(dst.into(), tmp_reg)
    }

    /// `emit_is_boxed(Fail, Src, Arg, dist)` after specializing for compiler type information.
    // Port of erts/emulator/beam/jit/x86/beam_asm.hpp:1324-1342 (emit_is_boxed), OTP-29.1.1.
    pub(crate) fn emit_is_boxed_source(
        &mut self,
        fail: arinsal_x64::buf::Label,
        source: ArgVal,
        reg: arinsal_x64::enc::Gp,
        distance: Distance,
    ) {
        if self.always_one_of(source, type_id::ALWAYS_BOXED) {
        } else {
            self.preserve_cache(&[], &[], |m| m.asm.emit_is_boxed(fail, reg, distance))
        }
    }

    /// Tests whether an X or Y register contains a nonempty list cell.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1130-1138
    // (emit_is_nonempty_list), OTP-29.1.1.
    pub fn emit_is_nonempty_list(&mut self, fail: ArgLabel, src: ArgRegister) {
        let list_ptr = arg_ref(src.into(), 1);
        let fail = self.resolve_beam_label(fail);
        self.preserve_cache(&[], &[], |m| {
            m.asm.emit(|e| {
                e.test_mi(
                    list_ptr,
                    i64::from(
                        super::beam_asm::TAG_PRIMARY_MASK - super::beam_asm::TAG_PRIMARY_LIST,
                    ),
                )
            });
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Tests whether Src is an atom.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1144-1161 (emit_is_atom), OTP-29.1.1.
    pub fn emit_is_atom(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(RET, src);
        if self.always_one_of(src, type_id::ATOM | type_id::ALWAYS_BOXED) {
            self.preserve_cache(&[], &[], |m| {
                m.asm.emit_is_not_boxed(fail, RET, Distance::Long)
            })
        } else {
            self.preserve_cache(&[RET], &[], |m| {
                m.asm.emit(|e| e.and_ri(RETB, TAG_IMMED2_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED2_ATOM));
                {
                    m.asm.jcc(CondCode::NE, fail);
                }
            })
        }
    }

    /// Tests whether Src is the `true` or `false` atom.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1163-1175 (emit_is_boolean),
    // OTP-29.1.1.
    pub fn emit_is_boolean(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        self.mov_arg_to_reg(ARG1, src.into());
        self.asm
            .emit(|e| e.and_ri(ARG1, !(AM_TRUE & !TAG_IMMED2_MASK)));
        self.asm.emit(|e| e.cmp_ri(ARG1, AM_FALSE));
        self.asm.jcc(CondCode::NE, fail);
    }

    /// Tests whether Src is any bitstring.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1177-1198
    // (emit_is_bitstring), OTP-29.1.1.
    pub fn emit_is_bitstring(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(ARG1, src);
        self.emit_is_boxed_source(fail, src, ARG1, Distance::Long);
        if self.masked_types(src, type_id::MAYBE_BOXED) == type_id::BITSTRING {
            return;
        }
        let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
        self.preserve_cache(&[RET], &[], |m| {
            m.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
            m.asm.emit(|e| e.and_ri(RETB, BITSTRING_TAG_MASK));
            m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_HEAP_BITS));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Tests whether Src is a byte-aligned binary.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1200-1261 (emit_is_binary),
    // OTP-29.1.1.
    pub fn emit_is_binary(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        let not_sub_bits = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, src);
        self.emit_is_boxed_source(fail, src, ARG1, Distance::Long);
        let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);

        self.preserve_cache(&[RET, ARG2], &[], |m| {
            m.asm
                .emit(|e| e.mov_rm(RET, emit_boxed_val(boxed_ptr, 8, 8)));
            m.asm
                .emit(|e| e.mov_rm(ARG2D, emit_boxed_val(boxed_ptr, 0, 4)));
            m.asm.emit(|e| e.cmp_ri(ARG2D, HEADER_SUB_BITS));
            m.asm.short_jcc(CondCode::NE, not_sub_bits);
            m.asm
                .emit(|e| e.mov_rm(RET, emit_boxed_val(boxed_ptr, 24, 8)));
            {
                m.asm
                    .emit(|e| e.sub_rm(RET, emit_boxed_val(boxed_ptr, 16, 8)));
            }
        });
        self.asm.bind(not_sub_bits);

        self.preserve_cache(&[RET], &[], |m| {
            m.asm.emit(|e| e.shl_ri(RETD, 32 - 3));
        });
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::BITSTRING {
            self.preserve_cache(&[ARG2], &[], |m| {
                m.asm.emit(|e| e.and_ri(ARG2D, BITSTRING_TAG_MASK));
                m.asm.emit(|e| e.or_rr(ARG2D, RETD));
                {
                    m.asm.emit(|e| e.cmp_ri(ARG2D, TAG_HEADER_HEAP_BITS));
                }
            });
        }
        self.preserve_cache(&[], &[], |m| {
            m.asm.jcc(CondCode::NE, fail);
        })
    }

    /// Tests whether Src is a float.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1263-1278 (emit_is_float), OTP-29.1.1.
    pub fn emit_is_float(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(ARG1, src);
        self.emit_is_boxed_source(fail, src, ARG1, Distance::Long);
        if self.masked_types(src, type_id::MAYBE_BOXED) == type_id::FLOAT {
            return;
        }
        let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
        self.preserve_cache(&[], &[], |m| {
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 8), TAG_HEADER_FLOAT));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Tests whether Src is a function.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1280-1296 (emit_is_function),
    // OTP-29.1.1.
    pub fn emit_is_function(&mut self, fail: ArgLabel, src: ArgRegister) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(RET, src);
        self.emit_is_boxed_source(fail, src, RET, Distance::Long);
        if self.masked_types(src, type_id::MAYBE_BOXED) == type_id::FUN {
            return;
        }
        let boxed_ptr = self.asm.emit_ptr_val(RET, RET);
        self.preserve_cache(&[], &[], |m| {
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 1), FUN_SUBTAG));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Tests whether Src is a small or boxed integer.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1342-1396 (emit_is_integer),
    // OTP-29.1.1.
    pub fn emit_is_integer(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        if self.always_immediate(src) {
            self.mov_arg_to_reg(RET, src);
            return self.preserve_cache(&[RET], &[], |m| {
                m.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                {
                    m.asm.jcc(CondCode::NE, fail);
                }
            });
        }

        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, src);
        if self.always_one_of(src, type_id::INTEGER | type_id::ALWAYS_BOXED) {
            self.emit_is_boxed_source(next, src, ARG1, Distance::Long);
        } else {
            self.preserve_cache(&[RET], &[], |m| {
                m.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                m.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                {
                    m.asm.short_jcc(CondCode::E, next);
                }
            });
            self.emit_is_boxed_source(fail, src, RET, Distance::Long);
        }
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::INTEGER {
            let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
            self.preserve_cache(&[RET], &[], |m| {
                m.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
                m.asm.emit(|e| e.and_ri(RETB, BIG_TAG_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_POS_BIG));
                {
                    m.asm.jcc(CondCode::NE, fail);
                }
            });
        }
        self.asm.bind(next);
    }

    /// Tests whether Src is nil or a cons cell.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1398-1410 (emit_is_list), OTP-29.1.1.
    pub fn emit_is_list(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let next = self.asm.new_label();
        self.mov_arg_to_reg(RET, src.into());
        self.preserve_cache(&[], &[], |m| {
            m.asm.emit(|e| e.cmp_ri(RET, NIL));
            {
                m.asm.short_jcc(CondCode::E, next);
            }
        });
        self.emit_is_cons(fail, RET, Distance::Long);
        self.asm.bind(next);
    }

    /// Tests whether Src is a map.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1412-1433 (emit_is_map), OTP-29.1.1.
    pub fn emit_is_map(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(ARG1, src);
        self.emit_is_boxed_source(fail, src, ARG1, Distance::Long);
        if self.masked_types(src, type_id::MAYBE_BOXED) == type_id::MAP {
            return;
        }
        let boxed_ptr = self.asm.emit_ptr_val(RET, ARG1);
        self.preserve_cache(&[RET], &[], |m| {
            m.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
            m.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
            m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_MAP));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Tests whether an X or Y register contains nil.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1435-1441 (emit_is_nil), OTP-29.1.1.
    pub fn emit_is_nil(&mut self, fail: ArgLabel, src: ArgRegister) {
        let fail = self.resolve_beam_label(fail);
        let src = arg_ref(src.into(), 1);
        self.preserve_cache(&[], &[], |m| {
            m.asm.emit(|e| e.cmp_mi(src, NIL));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Tests whether Src is an integer or float.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1443-1479 (emit_is_number),
    // OTP-29.1.1.
    pub fn emit_is_number(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, src);
        if self.always_one_of(src, type_id::INTEGER | type_id::ALWAYS_BOXED) {
            self.emit_is_boxed_source(next, src, ARG1, Distance::Long);
        } else {
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
            self.asm.short_jcc(CondCode::E, next);
            self.emit_is_boxed_source(fail, src, RET, Distance::Long);
        }
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::NUMBER {
            let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
            self.asm
                .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed_ptr, 0, 8)));
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.and_ri(RETB, BIG_TAG_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_POS_BIG));
            self.asm.short_jcc(CondCode::E, next);
            self.asm.emit(|e| e.cmp_ri(ARG1D, TAG_HEADER_FLOAT));
            self.asm.jcc(CondCode::NE, fail);
        }
        self.asm.bind(next);
    }

    /// Tests whether Src is a local or external pid.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1481-1519 (emit_is_pid), OTP-29.1.1.
    pub fn emit_is_pid(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, src);
        if self.always_one_of(src, type_id::PID | type_id::ALWAYS_BOXED) {
            self.emit_is_boxed_source(next, src, ARG1, Distance::Long);
        } else {
            self.preserve_cache(&[RET], &[], |m| {
                m.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                m.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_PID));
                {
                    m.asm.short_jcc(CondCode::E, next);
                }
            });
            self.emit_is_boxed_source(fail, src, RET, Distance::Long);
        }
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::PID {
            let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
            self.preserve_cache(&[RET], &[], |m| {
                m.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
                m.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_EXTERNAL_PID));
                {
                    m.asm.jcc(CondCode::NE, fail);
                }
            });
        }
        self.asm.bind(next);
    }

    /// Tests whether Src is an external port.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1521-1551 (emit_is_port), OTP-29.1.1.
    pub fn emit_is_port(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, src);
        if self.always_one_of(src, type_id::PORT | type_id::ALWAYS_BOXED) {
            self.emit_is_boxed_source(next, src, ARG1, Distance::Long);
        } else {
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_PORT));
            self.asm.short_jcc(CondCode::E, next);
            self.emit_is_boxed_source(fail, src, RET, Distance::Long);
        }
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::PORT {
            let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
            self.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
            self.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_EXTERNAL_PORT));
            self.asm.jcc(CondCode::NE, fail);
        }
        self.asm.bind(next);
    }

    /// Tests whether Src is a local or external reference.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1553-1578
    // (emit_is_reference), OTP-29.1.1.
    pub fn emit_is_reference(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(ARG1, src);
        self.emit_is_boxed_source(fail, src, ARG1, Distance::Long);
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::REFERENCE {
            let next = self.asm.new_label();
            self.preserve_cache(&[RET], &[], |m| {
                let boxed_ptr = m.asm.emit_ptr_val(ARG1, ARG1);
                m.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
                m.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_REF));
                m.asm.short_jcc(CondCode::E, next);
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_EXTERNAL_REF));
                {
                    m.asm.jcc(CondCode::NE, fail);
                }
            });
            self.asm.bind(next);
        }
    }

    /// Tests a tuple's header arity and first element tag, leaving its pointer in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1580-1598
    // (emit_i_is_tagged_tuple), OTP-29.1.1.
    pub fn emit_i_is_tagged_tuple(
        &mut self,
        fail: ArgLabel,
        src: ArgSource,
        arity_word: ArgWord,
        tag_word: ArgAtom,
    ) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        let arity_word = Imm::from(arity_word.get());
        let tag_word = Imm::from(tag_word.get());
        self.mov_arg_to_reg(ARG2, src);
        self.emit_is_boxed_source(fail, src, ARG2, Distance::Long);
        let boxed_ptr = self.asm.emit_ptr_val(ARG2, ARG2);
        self.preserve_cache(&[], &[], |m| {
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 4), arity_word.get()));
            m.asm.jcc(CondCode::NE, fail);
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 8, 8), tag_word.get()));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Distinguishes non-tuples from tuples with the wrong record tag or arity.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1600-1624
    // (emit_i_is_tagged_tuple_ff), OTP-29.1.1.
    pub fn emit_i_is_tagged_tuple_ff(
        &mut self,
        not_tuple: ArgLabel,
        not_record: ArgLabel,
        src: ArgSource,
        arity_word: ArgWord,
        tag_word: ArgAtom,
    ) {
        let not_tuple = self.resolve_beam_label(not_tuple);
        let not_record = self.resolve_beam_label(not_record);
        let src = src.into();
        let arity_word = Imm::from(arity_word.get());
        let tag_word = Imm::from(tag_word.get());
        self.mov_arg_to_reg(ARG2, src);
        self.emit_is_boxed_source(not_tuple, src, ARG2, Distance::Long);
        let boxed_ptr = self.asm.emit_ptr_val(ARG2, ARG2);
        self.asm
            .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed_ptr, 0, 8)));
        self.asm.emit(|e| e.test_ri(ARG1.r8(), TAG_HEADER_MASK));
        self.asm.jcc(CondCode::NE, not_tuple);
        self.asm.emit(|e| e.cmp_ri(ARG1D, arity_word.get()));
        self.asm.jcc(CondCode::NE, not_record);
        self.asm
            .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 8, 8), tag_word.get()));
        self.asm.jcc(CondCode::NE, not_record);
    }

    /// Tests tuple boxedness and leaves its untagged pointer in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1625-1653 (emit_i_is_tuple),
    // OTP-29.1.1.
    pub fn emit_i_is_tuple(&mut self, fail: ArgLabel, src: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        self.mov_arg_to_reg(ARG2, src);
        if self.masked_types(src, type_id::MAYBE_BOXED) == type_id::TUPLE {
            self.asm.emit_ptr_val(ARG2, ARG2);
            self.preserve_cache(&[], &[], |m| {
                m.asm.emit(|e| {
                    e.test_ri(ARG2.r8(), i64::from(TAG_PRIMARY_MASK - TAG_PRIMARY_BOXED))
                });
            });
        } else {
            self.emit_is_boxed_source(fail, src, ARG2, Distance::Long);
            let boxed_ptr = self.asm.emit_ptr_val(ARG2, ARG2);
            self.preserve_cache(&[], &[], |m| {
                m.asm
                    .emit(|e| e.test_mi(emit_boxed_val(boxed_ptr, 0, 1), TAG_HEADER_MASK));
            });
        }
        self.preserve_cache(&[], &[], |m| {
            m.asm.jcc(CondCode::NE, fail);
        })
    }

    /// Tests tuple boxedness and arity, leaving its untagged pointer in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1655-1670
    // (emit_i_is_tuple_of_arity), OTP-29.1.1.
    pub fn emit_i_is_tuple_of_arity(
        &mut self,
        fail: ArgLabel,
        src: ArgSource,
        arity_word: ArgWord,
    ) {
        let fail = self.resolve_beam_label(fail);
        let src = src.into();
        let arity_word = Imm::from(arity_word.get());
        self.mov_arg_to_reg(ARG2, src);
        self.emit_is_boxed_source(fail, src, ARG2, Distance::Long);
        let boxed_ptr = self.asm.emit_ptr_val(ARG2, ARG2);
        self.preserve_cache(&[], &[], |m| {
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 4), arity_word.get()));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Splits non-tuple and wrong-arity failures while retaining the tuple pointer in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1672-1706
    // (emit_i_is_tuple_of_arity_ff), OTP-29.1.1.
    pub fn emit_i_is_tuple_of_arity_ff(
        &mut self,
        not_tuple: ArgLabel,
        bad_arity: ArgLabel,
        src: ArgSource,
        arity_word: ArgWord,
    ) {
        let not_tuple = self.resolve_beam_label(not_tuple);
        let bad_arity = self.resolve_beam_label(bad_arity);
        let src = src.into();
        let arity_word = Imm::from(arity_word.get());
        self.mov_arg_to_reg(ARG2, src);
        let boxed_ptr = self.asm.emit_ptr_val(ARG2, ARG2);
        if self.masked_types(src, type_id::MAYBE_BOXED) == type_id::TUPLE {
            self.emit_is_boxed(not_tuple, ARG2, Distance::Long);
            self.preserve_cache(&[], &[], |m| {
                m.asm
                    .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 4), arity_word.get()));
                {
                    m.asm.jcc(CondCode::NE, bad_arity);
                }
            })
        } else {
            self.emit_is_boxed_source(not_tuple, src, ARG2, Distance::Long);
            self.preserve_cache(&[RET], &[], |m| {
                m.asm
                    .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed_ptr, 0, 4)));
                m.asm.emit(|e| e.test_ri(RETB, TAG_HEADER_MASK));
                m.asm.jcc(CondCode::NE, not_tuple);
                m.asm.emit(|e| e.cmp_ri(RETD, arity_word.get()));
                {
                    m.asm.jcc(CondCode::NE, bad_arity);
                }
            })
        }
    }

    /// Tests the tuple arity at the tuple pointer left in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1708-1720
    // (emit_i_test_arity), OTP-29.1.1.
    pub fn emit_i_test_arity(&mut self, fail: ArgLabel, src: ArgSource, arity_word: ArgWord) {
        let fail = self.resolve_beam_label(fail);
        let arity_word = Imm::from(arity_word.get());
        self.mov_arg_to_reg(ARG2, src.into());
        let boxed_ptr = self.asm.emit_ptr_val(ARG2, ARG2);
        self.preserve_cache(&[], &[], |m| {
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 4), arity_word.get()));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }
}

impl BeamGlobalAssembler {
    /// Compares the literal cons chain element by element.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1728-1767
    // (emit_is_eq_exact_list_shared), OTP-29.1.1.
    pub(crate) fn emit_is_eq_exact_list_shared(&mut self) {
        let loop_label = self.asm.new_label();
        let mid = self.asm.new_label();
        let done = self.asm.new_label();
        self.asm.short_jmp(mid);
        self.asm.bind(loop_label);
        self.asm.emit_ptr_val(ARG1, ARG1);
        self.asm.emit_ptr_val(ARG2, ARG2);
        self.asm.emit(|e| e.mov_rm(RET, get_car_ref(ARG1, 8)));
        self.asm.emit(|e| e.mov_rm(ARG1, get_cdr_ref(ARG1, 8)));
        self.asm.emit(|e| e.cmp_mr(get_car_ref(ARG2, 8), RET));
        self.asm.short_jcc(CondCode::NE, done);
        self.asm.emit(|e| e.mov_rm(ARG2, get_cdr_ref(ARG2, 8)));
        self.asm.bind(mid);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.short_jcc(CondCode::E, done);
        self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
        self.asm.emit(|e| e.or_rr(RETD, ARG2D));
        self.asm.emit_is_not_cons(loop_label, RET, Distance::Long);
        self.asm.emit(|e| e.cmp_ri(RETB, 0));
        self.asm.bind(done);
        self.asm.emit(|e| e.ret());
    }

    /// Compares a literal tuple, bignum or float's heap words.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1770-1818
    // (emit_is_eq_exact_shallow_boxed_shared), OTP-29.1.1.
    pub(crate) fn emit_is_eq_exact_shallow_boxed_shared(&mut self) {
        let loop_label = self.asm.new_label();
        let done = self.asm.new_label();
        let not_equal = self.asm.new_label();
        self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
        self.asm.emit(|e| e.or_rr(RETD, ARG2D));
        self.asm.emit_is_boxed(not_equal, RET, Distance::Long);
        self.asm.emit(|e| e.and_ri(ARG1, !TAG_PTR_MASK));
        self.asm.emit(|e| e.and_ri(ARG2, !TAG_PTR_MASK));
        self.asm.emit(|e| e.mov_rm(ARG3, qword_ptr(ARG1, 0)));
        self.asm.emit(|e| e.shr_ri(ARG3, HEADER_ARITY_OFFS));
        self.asm.emit(|e| e.dec_r(ARG3));
        self.asm.mov_imm(ARG4, 0);
        self.asm.bind(loop_label);
        if BeamAssembler::has_cpu_feature(CpuFeature::Avx) {
            self.asm
                .emit(|e| e.vmovdqu_xm(Xmm(0), Mem::base_index(ARG1, ARG4, 0, 0, 16)));
            self.asm
                .emit(|e| e.vpxor_xxm(Xmm(0), Xmm(0), Mem::base_index(ARG2, ARG4, 0, 0, 16)));
            self.asm.emit(|e| e.vptest_xx(Xmm(0), Xmm(0)));
        } else {
            let lhs0 = Mem::base_index(ARG1, ARG4, 0, 0, 8);
            let rhs0 = Mem::base_index(ARG2, ARG4, 0, 0, 8);
            let lhs1 = Mem::base_index(ARG1, ARG4, 0, 8, 8);
            let rhs1 = Mem::base_index(ARG2, ARG4, 0, 8, 8);
            self.asm.emit(|e| e.mov_rm(RET, lhs0));
            self.asm.emit(|e| e.cmp_rm(RET, rhs0));
            self.asm.short_jcc(CondCode::NE, done);
            self.asm.emit(|e| e.mov_rm(RET, lhs1));
            self.asm.emit(|e| e.cmp_rm(RET, rhs1));
        }
        self.asm.short_jcc(CondCode::NE, done);
        self.asm.emit(|e| e.add_ri(ARG4, 16));
        self.asm.emit(|e| e.sub_ri(ARG3, 2));
        self.asm.jcc(CondCode::GE, loop_label);
        self.asm.emit(|e| e.cmp_ri(ARG3.r8(), -2));
        self.asm.short_jcc(CondCode::E, done);
        let lhs = Mem::base_index(ARG1, ARG4, 0, 0, 8);
        let rhs = Mem::base_index(ARG2, ARG4, 0, 0, 8);
        self.asm.emit(|e| e.mov_rm(RET, lhs));
        self.asm.emit(|e| e.cmp_rm(RET, rhs));
        self.asm.bind(done);
        self.asm.emit(|e| e.ret());
        self.asm.bind(not_equal);
        self.asm.emit(|e| e.cmp_ri(RETB, 0));
        self.asm.emit(|e| e.ret());
    }
}

impl BeamGlobalAssembler {
    /// Compares numeric terms for arithmetic equality, returning flags for the caller.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2138-2179
    // (emit_arith_eq_shared), OTP-29.1.1.
    pub(crate) fn emit_arith_eq_shared(&mut self) {
        let generic = self.asm.new_label();
        self.asm.emit(|e| e.mov_rr(ARG3D, ARG1D));
        self.asm.emit(|e| e.or_rr(ARG3D, ARG2D));
        self.asm.emit(|e| e.and_ri(ARG3D, 1));
        self.asm.short_jcc(CondCode::NE, generic);
        let boxed = self.asm.emit_ptr_val(ARG3, ARG1);
        self.asm
            .emit(|e| e.mov_rm(ARG3, emit_boxed_val(boxed, 0, 8)));
        let boxed = self.asm.emit_ptr_val(ARG5, ARG2);
        self.asm
            .emit(|e| e.mov_rm(ARG5, emit_boxed_val(boxed, 0, 8)));
        self.asm.emit(|e| e.and_ri(ARG3D, TAG_HEADER_MASK));
        self.asm.emit(|e| e.and_ri(ARG5D, TAG_HEADER_MASK));
        self.asm.emit(|e| e.sub_ri(ARG3D, TAG_HEADER_FLOAT_MASKED));
        self.asm.emit(|e| e.sub_ri(ARG5D, TAG_HEADER_FLOAT_MASKED));
        self.asm.emit(|e| e.or_rr(ARG3D, ARG5D));
        self.asm.short_jcc(CondCode::NE, generic);

        let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
        emit_vmovsd(&mut self.asm, Xmm(0), emit_boxed_val(boxed, 8, 8));
        let boxed = self.asm.emit_ptr_val(ARG2, ARG2);
        emit_vmovsd(&mut self.asm, Xmm(1), emit_boxed_val(boxed, 8, 8));
        emit_vucomisd_xx(&mut self.asm, Xmm(0), Xmm(1));
        self.asm.emit(|e| e.ret());

        self.asm.bind(generic);
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.mov_imm(ARG3, 0);
        self.asm.mov_imm(ARG4, 1);
        self.asm.runtime_call(addr(erts_cmp_compound as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.emit(|e| e.ret());
    }

    /// Compares terms in Erlang term order, returning flags for the caller.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2222-2319
    // (emit_arith_compare_shared), OTP-29.1.1.
    pub(crate) fn emit_arith_compare_shared(&mut self) {
        let atom_compare = self.asm.new_label();
        let generic_compare = self.asm.new_label();
        self.asm.emit_enter_frame();

        self.asm.emit(|e| e.mov_rr(ARG3D, ARG1D));
        self.asm.emit(|e| e.or_rr(ARG3D, ARG2D));
        self.asm.emit(|e| e.and_ri(ARG3D, 1));
        self.asm.short_jcc(CondCode::NE, atom_compare);
        let boxed = self.asm.emit_ptr_val(ARG3, ARG1);
        self.asm
            .emit(|e| e.mov_rm(ARG3, emit_boxed_val(boxed, 0, 8)));
        let boxed = self.asm.emit_ptr_val(ARG5, ARG2);
        self.asm
            .emit(|e| e.mov_rm(ARG5, emit_boxed_val(boxed, 0, 8)));
        self.asm.emit(|e| e.and_ri(ARG3D, TAG_HEADER_MASK));
        self.asm.emit(|e| e.and_ri(ARG5D, TAG_HEADER_MASK));
        self.asm.emit(|e| e.sub_ri(ARG3D, TAG_HEADER_FLOAT_MASKED));
        self.asm.emit(|e| e.sub_ri(ARG5D, TAG_HEADER_FLOAT_MASKED));
        self.asm.emit(|e| e.or_rr(ARG3D, ARG5D));
        self.asm.jcc(CondCode::NE, generic_compare);
        let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
        emit_vmovsd(&mut self.asm, Xmm(0), emit_boxed_val(boxed, 8, 8));
        let boxed = self.asm.emit_ptr_val(ARG2, ARG2);
        emit_vmovsd(&mut self.asm, Xmm(1), emit_boxed_val(boxed, 8, 8));
        emit_vucomisd_xx(&mut self.asm, Xmm(0), Xmm(1));
        self.asm.emit(|e| e.setcc_r(CondCode::A, enc::AL));
        self.asm.emit(|e| e.setcc_r(CondCode::B, enc::AH));
        self.asm.emit(|e| e.sub_rr(enc::AL, enc::AH));
        self.asm.emit_leave_frame();
        self.asm.emit(|e| e.ret());

        self.asm.bind(atom_compare);
        self.asm.emit(|e| e.mov_rr(ARG3D, ARG1D));
        self.asm.emit(|e| e.mov_rr(ARG5D, ARG2D));
        self.asm.emit(|e| e.and_ri(ARG3D, TAG_IMMED2_MASK));
        self.asm.emit(|e| e.and_ri(ARG5D, TAG_IMMED2_MASK));
        self.asm.emit(|e| e.sub_ri(ARG3D, TAG_IMMED2_ATOM));
        self.asm.emit(|e| e.sub_ri(ARG5D, TAG_IMMED2_ATOM));
        self.asm.emit(|e| e.or_rr(ARG3D, ARG5D));
        self.asm.jcc(CondCode::NE, generic_compare);
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.runtime_call(addr(erts_cmp_atoms as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.test_rr(RETD, RETD));
        self.asm.emit_leave_frame();
        self.asm.emit(|e| e.ret());

        self.asm.bind(generic_compare);
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.mov_imm(ARG3, 0);
        self.asm.mov_imm(ARG4, 0);
        self.asm.runtime_call(addr(erts_cmp_compound as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.emit_leave_frame();
        self.asm.emit(|e| e.ret());
    }

    /// Compares a source against an inclusive integer range using float and generic fallbacks.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2577-2652
    // (emit_is_in_range_shared), OTP-29.1.1.
    pub(crate) fn emit_is_in_range_shared(&mut self) {
        let immediate = self.asm.new_label();
        let generic_compare = self.asm.new_label();
        let done = self.asm.new_label();
        self.asm.emit_is_boxed(immediate, ARG1, Distance::Long);
        let boxed = self.asm.emit_ptr_val(ARG4, ARG1);
        self.asm
            .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 8), TAG_HEADER_FLONUM));
        self.asm.short_jcc(CondCode::NE, generic_compare);
        emit_vmovsd(&mut self.asm, Xmm(0), emit_boxed_val(boxed, 8, 8));
        self.asm.emit(|e| e.sar_ri(ARG2, TAG_IMMED1_SIZE));
        self.asm.emit(|e| e.sar_ri(ARG3, TAG_IMMED1_SIZE));
        if BeamAssembler::has_cpu_feature(CpuFeature::Avx) {
            self.asm.emit(|e| e.vcvtsi2sd_xxr(Xmm(1), Xmm(1), ARG2));
            self.asm.emit(|e| e.vcvtsi2sd_xxr(Xmm(2), Xmm(2), ARG3));
        } else {
            self.asm.emit(|e| e.cvtsi2sd_xr(Xmm(1), ARG2));
            self.asm.emit(|e| e.cvtsi2sd_xr(Xmm(2), ARG3));
        }
        self.asm.mov_imm(RET, u64::MAX);
        self.asm.mov_imm(enc::RCX, 0);
        emit_vucomisd_xx(&mut self.asm, Xmm(0), Xmm(2));
        self.asm.emit(|e| e.setcc_r(CondCode::A, enc::CL));
        emit_vucomisd_xx(&mut self.asm, Xmm(1), Xmm(0));
        self.asm.emit(|e| e.cmovcc_rr(CondCode::BE, RET, enc::RCX));
        self.asm.emit(|e| e.cmp_ri(RET, 0));
        self.asm.emit(|e| e.ret());

        self.asm.bind(immediate);
        self.asm.mov_imm(RET, 1);
        self.asm.emit(|e| e.cmp_ri(RET, 0));
        self.asm.emit(|e| e.ret());

        self.asm.bind(generic_compare);
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.emit(|e| e.mov_mr(tmp_mem_q(0), ARG1));
        self.asm.emit(|e| e.mov_mr(tmp_mem_q(1), ARG3));
        self.asm.mov_imm(ARG3, 0);
        self.asm.mov_imm(ARG4, 0);
        self.asm.runtime_call(addr(erts_cmp_compound as *const ()));
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.jcc(CondCode::S, done);
        self.asm.emit(|e| e.mov_rm(ARG1, tmp_mem_q(0)));
        self.asm.emit(|e| e.mov_rm(ARG2, tmp_mem_q(1)));
        self.asm.mov_imm(ARG3, 0);
        self.asm.mov_imm(ARG4, 0);
        self.asm.runtime_call(addr(erts_cmp_compound as *const ()));
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.bind(done);
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.ret());
    }

    /// Checks `Src >= A && Src < B` after generic term comparisons.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2776-2822
    // (emit_is_ge_lt_shared), OTP-29.1.1.
    pub(crate) fn emit_is_ge_lt_shared(&mut self) {
        let done = self.asm.new_label();
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.emit(|e| e.mov_mr(tmp_mem_q(0), ARG1));
        self.asm.emit(|e| e.mov_mr(tmp_mem_q(1), ARG3));
        self.asm.mov_imm(ARG3, 0);
        self.asm.mov_imm(ARG4, 0);
        self.asm.runtime_call(addr(erts_cmp_compound as *const ()));
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.short_jcc(CondCode::S, done);
        self.asm.emit(|e| e.mov_rm(ARG1, tmp_mem_q(1)));
        self.asm.emit(|e| e.mov_rm(ARG2, tmp_mem_q(0)));
        self.asm.mov_imm(ARG3, 0);
        self.asm.mov_imm(ARG4, 0);
        self.asm.runtime_call(addr(erts_cmp_compound as *const ()));
        self.asm.mov_imm(ARG1, u64::MAX);
        self.asm.mov_imm(ARG4, 1);
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.emit(|e| e.cmovcc_rr(CondCode::S, RET, ARG1));
        self.asm.emit(|e| e.cmovcc_rr(CondCode::G, RET, ARG4));
        self.asm.emit(|e| e.add_ri(RET, 1));
        self.asm.bind(done);
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.ret());
    }
}

impl BeamGlobalAssembler {
    /// Attaches a stacktrace to an error reason: `ARG3` is the reason, `ARG2` the trace.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3138-3152 (emit_raise_shared),
    // OTP-29.1.1.
    pub(crate) fn emit_raise_shared(&mut self) {
        let a = &mut self.asm;
        a.emit(|e| e.mov_mr(process_ref(process::FVALUE, 8), ARG3));
        a.emit(|e| e.mov_mr(process_ref(process::FTRACE, 8), ARG2));
        a.emit_enter_runtime(Update::NONE);
        a.emit(|e| e.mov_rr(ARG1, C_P));
        a.runtime_call(addr(erts_sanitize_freason as *const ()));
        a.emit_leave_runtime(Update::NONE);
        a.mov_imm(ARG4, 0);
        let label = self.label(GlobalLabels::RaiseException);
        self.asm.jmp(label);
    }

    /// The value of a `catch`: a thrown value as is, an error reason with its stacktrace,
    /// anything else as `{'EXIT', Reason}`; class in x3, value in x1, trace in x2, result in
    /// x0.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3021-3083 (emit_catch_end_shared),
    // OTP-29.1.1.
    pub(crate) fn emit_catch_end_shared(&mut self) {
        let throw = Imm::from(Term::atom(atoms::THROW));
        let error = Imm::from(Term::atom(atoms::ERROR));
        let exit = Imm::from(Term::atom(atoms::EXIT_2));
        let garbage_collect = self.label(GlobalLabels::GarbageCollect);
        let a = &mut self.asm;
        let (not_throw, not_error, after_gc) = (a.new_label(), a.new_label(), a.new_label());
        a.emit_enter_frame();
        // Load thrown value / reason into ARG2 for add_stacktrace.
        a.emit(|e| e.mov_rm(ARG2, get_x_ref_at(1, 8)));
        a.emit(|e| e.cmp_mi(get_x_ref_at(3, 8), throw.get()));
        a.short_jcc(CondCode::NE, not_throw);
        // Thrown value, return it in x0.
        a.emit(|e| e.mov_mr(get_x_ref_at(0, 8), ARG2));
        a.emit_leave_frame();
        a.emit(|e| e.ret());

        a.bind(not_throw);
        a.emit(|e| e.cmp_mi(get_x_ref_at(3, 8), error.get()));
        a.jcc(CondCode::NE, not_error);
        // This is an error, attach a stacktrace to the reason.
        a.emit_enter_runtime(Update::HEAP_ALLOC);
        a.emit(|e| e.mov_rr(ARG1, C_P));
        a.emit(|e| e.mov_rm(ARG3, get_x_ref_at(2, 8)));
        a.runtime_call(addr(add_stacktrace as *const ()));
        a.emit_leave_runtime(Update::HEAP_ALLOC);
        // not_error assumes stacktrace/reason is in ARG2.
        a.emit(|e| e.mov_rr(ARG2, RET));

        a.bind(not_error);
        let bytes_needed = Disp::try_from((3 + arinsal_term::s_reserved()) * 8)
            .expect("catch tuple heap displacement");
        a.emit(|e| e.lea(ARG3, qword_ptr(HTOP, bytes_needed.get())));
        a.emit(|e| e.cmp_rr(ARG3, E));
        a.short_jcc(CondCode::BE, after_gc);
        // Preserve stacktrace / reason.
        a.emit(|e| e.mov_mr(get_x_ref_at(0, 8), ARG2));
        a.mov_imm(ARG4, 1);
        a.aligned_call_label(garbage_collect);
        a.emit(|e| e.mov_rm(ARG2, get_x_ref_at(0, 8)));
        a.bind(after_gc);
        // make_arityval(2).
        a.emit(|e| e.mov_mi(qword_ptr(HTOP, 0), 2 << 6));
        a.emit(|e| e.mov_mi(qword_ptr(HTOP, 8), exit.get()));
        a.emit(|e| e.mov_mr(qword_ptr(HTOP, 16), ARG2));
        a.emit(|e| e.lea(RET, qword_ptr(HTOP, 2)));
        a.emit(|e| e.add_ri(HTOP, 24));
        a.emit(|e| e.mov_mr(get_x_ref_at(0, 8), RET));
        a.emit_leave_frame();
        a.emit(|e| e.ret());
    }
}

impl BeamModuleAssembler {
    /// `emit_gc_test_preserve(Need, Live, Preserve, preserve_reg)`: a heap test whose garbage
    /// collection keeps `preserve` (held in `preserve_reg`) alive.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:109-152 (emit_gc_test_preserve),
    // OTP-29.1.1.
    pub fn emit_gc_test_preserve(
        &mut self,
        need: u64,
        live: u64,
        preserve: ArgVal,
        preserve_reg: enc::Gp,
    ) {
        let bytes_needed = ((need + arinsal_term::s_reserved() as u64) * 8) as i32;
        let after_gc_check = self.asm.new_label();
        assert_ne!(preserve_reg, ARG3);
        self.asm
            .emit(|e| e.lea(ARG3, qword_ptr(HTOP, bytes_needed)));
        self.asm.emit(|e| e.cmp_rr(ARG3, E));
        self.asm.short_jcc(CondCode::BE, after_gc_check);
        let garbage_collect = self.ga_get(GlobalLabels::GarbageCollect);
        // The preserved term need not be stashed when it is currently live.
        if !(preserve.is_x_register() && preserve.reg().is_some_and(|x| u64::from(x) >= live)) {
            self.asm.mov_imm(ARG4, live);
            self.asm.fragment_call_abs(garbage_collect);
            self.mov_arg_to_reg(preserve_reg, preserve);
        } else {
            let slot = get_x_ref_at(live as u32, 8);
            self.asm.emit(|e| e.mov_mr(slot, preserve_reg));
            self.asm.mov_imm(ARG4, live + 1);
            self.asm.fragment_call_abs(garbage_collect);
            self.asm.emit(|e| e.mov_rm(preserve_reg, slot));
        }
        self.asm.bind(after_gc_check);
    }

    /// `emit_gc_test(Ns, Nh, Live)`: collects garbage unless `ns` stack and `nh` heap words
    /// are free.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:154-175 (emit_gc_test), OTP-29.1.1.
    pub fn emit_gc_test(&mut self, ns: u64, nh: u64, live: u64) {
        let bytes_needed = ((ns + nh + arinsal_term::s_reserved() as u64) * 8) as i32;
        let after_gc_check = self.asm.new_label();
        self.asm
            .emit(|e| e.lea(ARG3, qword_ptr(HTOP, bytes_needed)));
        self.asm.emit(|e| e.cmp_rr(ARG3, E));
        self.asm.short_jcc(CondCode::BE, after_gc_check);
        self.asm.mov_imm(ARG4, live);
        let garbage_collect = self.ga_get(GlobalLabels::GarbageCollect);
        self.asm.fragment_call_abs(garbage_collect);
        self.asm.bind(after_gc_check);
    }
}

impl BeamModuleAssembler {
    /// `emit_i_test_yield()`: the reduction test of a function prologue, right after the
    /// breakpoint trampoline. `ARG3` is the return address `i_test_yield_shared` resumes at
    /// (`current_label + TEST_YIELD_RETURN_OFFSET`, the end of this instruction).
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3217-3252 (emit_i_test_yield),
    // OTP-29.1.1.
    pub fn emit_i_test_yield(&mut self) {
        use super::beam_asm::register::FCALLS;
        use super::beam_asm_global::test_yield_return_offset;
        use crate::common::beam_asm_h::BEAM_ASM_FUNC_PROLOGUE_SIZE;
        let current = self
            .current_label()
            .expect("i_test_yield outside a function");
        debug_assert_eq!(
            self.current_label_offset(),
            Some(self.asm.a.offset() - BEAM_ASM_FUNC_PROLOGUE_SIZE)
        );
        let return_offset = test_yield_return_offset();
        self.asm.emit_enter_frame();
        self.asm
            .a
            .emit_rip_label(current, |e| e.lea(ARG3, Mem::rip(return_offset as i32, 8)));
        if arinsal_alloc::erts_alcu_enable_code_atags() {
            self.asm
                .emit(|e| e.mov_mr(process_ref(process::I, 8), ARG3));
        }
        self.asm.emit(|e| e.dec_r(FCALLS));
        let fragment = self.ga_get(GlobalLabels::ITestYieldShared);
        let target = self.resolve_fragment(fragment);
        self.asm.a.jcc_near(CondCode::LE as u8, target);
        self.asm.align_code(4);
        debug_assert_eq!(
            self.current_label_offset(),
            Some(self.asm.a.offset() - return_offset as usize)
        );
    }

    /// `emit_coverage(coverage, index, size)`: marks (byte flags) or counts (word counters)
    /// the execution of coverage point `index`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3332-3351 (emit_coverage),
    // OTP-29.1.1.
    pub fn emit_coverage(&mut self, coverage: usize, index: u64, size: u64) {
        let address = coverage as u64 + index * size;
        self.asm.mov_imm(RET, address);
        match size {
            8 => {
                self.asm.emit(|e| e.lock_inc_m(qword_ptr(RET, 0)));
            }
            1 if address & 0xff != 0 => {
                // The size of this instruction is two bytes.
                {
                    self.asm.emit(|e| e.mov_mr(enc::byte_ptr(RET, 0), RETB));
                }
            }
            // The size of this instruction is three bytes.
            1 => {
                self.asm.emit(|e| e.mov_mi(enc::byte_ptr(RET, 0), 1));
            }
            _ => unreachable!("coverage counter size"),
        }
    }
}

// Port of erts/emulator/beam/jit/x86/instr_common.cpp:219-266, 926-1089, OTP-29.1.1.
impl BeamModuleAssembler {
    /// `allocate_heap(NeedStack, NeedHeap, Live)` on erts' native Erlang stack.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:219-238 (emit_allocate_heap),
    // OTP-29.1.1.
    pub fn emit_allocate_heap(&mut self, need_stack: ArgVal, need_heap: ArgVal, live: ArgVal) {
        let stack_words = arg_word(need_stack);
        debug_assert!(stack_words <= 1024);
        self.emit_gc_test(stack_words, arg_word(need_heap), arg_word(live));
        if stack_words > 0 {
            self.asm.emit(|e| e.sub_ri(E, (stack_words * 8) as i64));
        }
    }

    /// `allocate(NeedStack, Live)`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:240-243 (emit_allocate), OTP-29.1.1.
    pub fn emit_allocate(&mut self, need_stack: ArgVal, live: ArgVal) {
        self.emit_allocate_heap(need_stack, ArgVal::word(0), live)
    }

    /// Deallocates a frame on erts' native Erlang stack (`RA` adjusts `E`; `FP_RA` leaves it
    /// to `emit_leave_frame`).
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:245-261 (emit_deallocate), OTP-29.1.1.
    pub fn emit_deallocate(&mut self, deallocate: ArgVal) {
        let words = arg_word(deallocate);
        debug_assert!(words <= 1023);
        if super::beam_asm::erts_frame_layout() == super::beam_asm::FrameLayout::Ra && words > 0 {
            self.asm.emit(|e| e.add_ri(E, (words * 8) as i64));
        }
    }

    /// `test_heap(Nh, Live)`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:263-266 (emit_test_heap), OTP-29.1.1.
    pub fn emit_test_heap(&mut self, need_heap: ArgVal, live: ArgVal) {
        self.emit_gc_test(0, arg_word(need_heap), arg_word(live))
    }

    /// Copies unchanged tuple spans while constructing an updated record.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:926-990 (emit_update_record),
    // OTP-29.1.1.
    pub fn emit_update_record(
        &mut self,
        hint: ArgVal,
        tuple_size: ArgVal,
        src: ArgVal,
        dst: ArgVal,
        update_count: ArgVal,
        updates: &[ArgVal],
    ) {
        let tuple_size = arg_word(tuple_size) as usize;
        let update_count = arg_word(update_count) as usize;
        debug_assert_eq!(update_count, updates.len());
        debug_assert!(update_count.is_multiple_of(2));
        let size_on_heap = tuple_size + 1;
        debug_assert!(size_on_heap > 2);

        let mut copy_index = 0usize;
        let next = self.asm.new_label();
        self.mov_arg_to_reg(RET, src);
        if matches!(hint, ArgVal { ty: Type::Immediate, val: value } if value == Term::atom(atoms::REUSE).word())
            && updates.len() == 2
        {
            let field = arg_word(updates[0]) as usize;
            let offset = (field * 8) as i32;
            self.asm.emit(|e| e.mov_rr(ARG1, RET));
            let ptr = self.asm.emit_ptr_val(ARG1, ARG1);
            self.cmp_arg_mem(emit_boxed_val(ptr, offset, 8), updates[1], ARG2);
            self.asm.jcc(CondCode::E, next);
        }

        let ptr = self.asm.emit_ptr_val(RET, RET);
        for pair in updates.as_chunks::<2>().0 {
            let field = arg_word(pair[0]) as usize;
            debug_assert!(field > 0 && field >= copy_index);
            let count = (field - copy_index) as i32;
            let offset = (copy_index * 8) as i32;
            self.asm.emit_copy_words(
                emit_boxed_val(ptr, offset, 0),
                qword_ptr(HTOP, offset),
                count,
                ARG1,
            );
            let field_offset = (field * 8) as i32;
            self.mov_arg_to_mem(qword_ptr(HTOP, field_offset), pair[1], ARG1);
            copy_index = field + 1;
        }

        let count = (size_on_heap - copy_index) as i32;
        let offset = (copy_index * 8) as i32;
        self.asm.emit_copy_words(
            emit_boxed_val(ptr, offset, 0),
            qword_ptr(HTOP, offset),
            count,
            ARG1,
        );
        self.asm
            .emit(|e| e.lea(RET, qword_ptr(HTOP, i32::from(TAG_PRIMARY_BOXED))));
        self.asm.emit(|e| e.add_ri(HTOP, (size_on_heap * 8) as i64));
        self.asm.bind(next);
        self.mov_arg_from_reg(dst, RET)
    }

    /// Mutates a tuple when its heap range and update values make that safe.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:991-1089
    // (emit_update_record_in_place), OTP-29.1.1.
    pub fn emit_update_record_in_place(
        &mut self,
        tuple_size: ArgVal,
        src: ArgVal,
        dst: ArgVal,
        update_count: ArgVal,
        updates: &[ArgVal],
    ) {
        let tuple_size = arg_word(tuple_size) as usize;
        let update_count = arg_word(update_count) as usize;
        debug_assert_eq!(update_count, updates.len());
        debug_assert!(update_count.is_multiple_of(2));
        let size_on_heap = tuple_size + 1;
        debug_assert!(size_on_heap > 2);

        let mut all_safe = true;
        let mut maybe_immediate = None;
        for pair in updates.as_chunks::<2>().0 {
            let value = pair[1];
            if !(self.always_immediate(value) || value.is_literal()) {
                all_safe = false;
                if maybe_immediate.is_none() && self.always_one_of(value, type_id::MAYBE_IMMEDIATE)
                {
                    maybe_immediate = Some(value);
                } else {
                    maybe_immediate = None;
                    break;
                }
            }
        }

        self.mov_arg_to_reg(RET, src);
        if !all_safe {
            let update = self.asm.new_label();
            if let Some(value) = maybe_immediate {
                self.mov_arg_to_reg(ARG4, value);
                self.emit_is_boxed(update, ARG4, Distance::Short);
            }

            self.preserve_cache(&[ARG1], &[], |m| {
                let copy = m.asm.new_label();
                let high_water = core::mem::offset_of!(crate::ProcessHeader, high_water) as i32;
                m.asm.emit(|e| e.mov_rm(ARG1, process_ref(high_water, 8)));
                m.asm.emit(|e| e.cmp_rr(RET, HTOP));
                m.asm.short_jcc(CondCode::AE, copy);
                m.asm.emit(|e| e.cmp_rr(RET, ARG1));
                m.asm.short_jcc(CondCode::AE, update);
                m.asm.bind(copy);
                m.asm.emit_copy_words(
                    emit_boxed_val(RET, 0, 0),
                    qword_ptr(HTOP, 0),
                    size_on_heap as i32,
                    ARG1,
                );
                m.asm
                    .emit(|e| e.lea(RET, qword_ptr(HTOP, i32::from(TAG_PRIMARY_BOXED))));
                m.asm.emit(|e| e.add_ri(HTOP, (size_on_heap * 8) as i64));
            });
            self.asm.bind(update);
        }

        for pair in updates.as_chunks::<2>().0 {
            let field = arg_word(pair[0]) as usize;
            debug_assert!(field > 0);
            let offset = (field * 8) as i32;
            self.mov_arg_to_mem(emit_boxed_val(RET, offset, 8), pair[1], ARG1);
        }

        self.mov_arg_from_reg(dst, RET)
    }
}

// Port of erts/emulator/beam/jit/x86/instr_common.cpp:82-106, 2966-3197, OTP-29.1.1.
impl BeamModuleAssembler {
    /// Emits the common raise path after setting `freason`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:82-86 (emit_error), OTP-29.1.1.
    fn emit_error(&mut self, reason: u64) {
        self.asm
            .emit(|e| e.mov_mi(process_ref(process::FREASON, 8), reason as i64));
        self.emit_raise_exception()
    }

    /// `badmatch(Src)`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2966-2969 (emit_badmatch), OTP-29.1.1.
    pub fn emit_badmatch(&mut self, src: ArgVal) {
        self.mov_arg_to_mem(process_ref(process::FVALUE, 8), src, ARG1);
        self.emit_error(crate::exc::EXC_BADMATCH)
    }

    /// `case_end(Src)`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2971-2974 (emit_case_end), OTP-29.1.1.
    pub fn emit_case_end(&mut self, src: ArgVal) {
        self.mov_arg_to_mem(process_ref(process::FVALUE, 8), src, ARG1);
        self.emit_error(crate::exc::EXC_CASE_CLAUSE)
    }

    /// Raises `system_limit`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2976-2978
    // (emit_system_limit_body), OTP-29.1.1.
    pub fn emit_system_limit_body(&mut self) {
        self.emit_error(crate::exc::EXC_SYSTEM_LIMIT)
    }

    /// Raises `if_clause`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2980-2982 (emit_if_end), OTP-29.1.1.
    pub fn emit_if_end(&mut self) {
        self.emit_error(crate::exc::EXC_IF_CLAUSE)
    }

    /// `badrecord(Src)`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2984-2987 (emit_badrecord), OTP-29.1.1.
    pub fn emit_badrecord(&mut self, src: ArgVal) {
        self.mov_arg_to_mem(process_ref(process::FVALUE, 8), src, ARG1);
        self.emit_error(crate::exc::EXC_BADRECORD)
    }

    /// Registers a catch handler and leaves its tag for `patch_catches`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2989-3011 (emit_catch), OTP-29.1.1.
    pub fn emit_catch(&mut self, catch_tag: ArgVal, handler: ArgVal) {
        debug_assert!(catch_tag.is_y_register(), "catch tag must be a Y register");
        let handler = self.resolve_beam_label(arg_label(handler));
        self.asm.emit(|e| e.inc_m(process_ref(process::CATCHES, 8)));
        let patch_at = self.asm.new_label();
        self.asm.bind(patch_at);
        self.asm.emit(|e| e.mov_ri(RETD, i32::MAX as i64));
        self.mov_arg_from_reg(catch_tag, RET);
        self.catches.push(PatchCatch {
            patch: Patch {
                at: patch_at,
                ptr_offs: 1,
                val_offs: 0,
            },
            handler,
        });
    }

    /// Stores `Src` and raises with the `try_clause` reason.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3133-3135 (emit_try_case_end),
    // OTP-29.1.1.
    pub fn emit_try_case_end(&mut self, src: ArgVal) {
        self.mov_arg_to_mem(process_ref(process::FVALUE, 8), src, ARG1);
        self.emit_error(crate::exc::EXC_TRY_CLAUSE)
    }

    /// Handles an exception marker in X0 after clearing the active catch.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3089-3097 (emit_catch_end),
    // OTP-29.1.1.
    pub fn emit_catch_end(&mut self, catch_tag: ArgVal) {
        let next = self.asm.new_label();
        self.emit_try_end(catch_tag);
        self.asm
            .emit(|e| e.cmp_mi(get_x_ref_at(0, 8), arinsal_term::THE_NON_VALUE as i64));
        self.asm.short_jcc(CondCode::NE, next);
        let fragment = self.ga_get(GlobalLabels::CatchEndShared);
        self.asm.fragment_call_abs(fragment);
        self.asm.bind(next);
    }

    /// Decrements the catch count and clears its Y slot.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3100-3103 (emit_try_end), OTP-29.1.1.
    pub fn emit_try_end(&mut self, catch_tag: ArgVal) {
        self.asm.emit(|e| e.dec_m(process_ref(process::CATCHES, 8)));
        self.mov_arg_word(catch_tag, Term::NIL.word(), ARG1)
    }

    /// Decrements the catch count and deallocates its frame.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3105-3108
    // (emit_try_end_deallocate), OTP-29.1.1.
    pub fn emit_try_end_deallocate(&mut self, deallocate: ArgVal) {
        self.asm.emit(|e| e.dec_m(process_ref(process::CATCHES, 8)));
        self.emit_deallocate(deallocate)
    }

    /// Transfers the caught exception class from X3 to X0.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3110-3130 (emit_try_case), OTP-29.1.1.
    pub fn emit_try_case(&mut self, _catch_tag: ArgVal) {
        self.asm.emit(|e| e.dec_m(process_ref(process::CATCHES, 8)));
        self.asm.emit(|e| e.mov_rm(RET, get_x_ref_at(3, 8)));
        self.asm.emit(|e| e.mov_mr(get_x_ref_at(0, 8), RET));
    }

    /// Raises with the provided stacktrace and value through the shared fragment.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3154-3164 (emit_raise), OTP-29.1.1.
    pub fn emit_raise(&mut self, trace: ArgVal, value: ArgVal) {
        let fragment = self.ga_get(GlobalLabels::RaiseShared);
        self.mov_arg_to_reg(ARG3, value);
        self.mov_arg_to_reg(ARG2, trace);
        // `fragment_call(resolve_fragment(ga->get_raise_shared()))`: a call to the module's
        // thunk of the fragment.
        let thunk = self.resolve_fragment(fragment);
        self.asm.fragment_call(thunk);
        self.last_error_offset = self.asm.a.offset();
    }

    /// Builds the stacktrace for X0 through the runtime helper.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3166-3178
    // (emit_build_stacktrace), OTP-29.1.1.
    pub fn emit_build_stacktrace(&mut self) {
        self.mov_arg_to_reg(ARG2, ArgVal::xreg(0));
        self.asm.emit_enter_runtime(Update::HEAP_ALLOC);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm.runtime_call(addr(build_stacktrace as *const ()));
        self.asm.emit_leave_runtime(Update::HEAP_ALLOC);
        self.asm.emit(|e| e.mov_mr(get_x_ref_at(0, 8), RET));
    }

    /// Re-raises X2's saved trace, X0's class, and X1's value.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3179-3197 (emit_raw_raise),
    // OTP-29.1.1.
    pub fn emit_raw_raise(&mut self) {
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG1, ArgVal::xreg(2));
        self.mov_arg_to_reg(ARG2, ArgVal::xreg(0));
        self.mov_arg_to_reg(ARG3, ArgVal::xreg(1));
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.emit(|e| e.mov_rr(ARG4, C_P));
        self.asm.runtime_call(addr(raw_raise as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.test_rr(RET, RET));
        self.asm.short_jcc(CondCode::NE, next);
        self.emit_raise_exception();
        self.asm.bind(next);
        self.mov_arg_to_mem(
            get_x_ref_at(0, 8),
            ArgVal::immed(Term::atom(atoms::BADARG).word()),
            ARG1,
        )
    }

    /// Returns `true` in X0 and calls the shared dispatch return fragment.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3254-3263 (emit_i_yield), OTP-29.1.1.
    pub fn emit_i_yield(&mut self) {
        let fragment = self.ga_get(GlobalLabels::DispatchReturn);
        self.mov_arg_to_mem(
            get_x_ref_at(0, 8),
            ArgVal::immed(Term::atom(atoms::TRUE).word()),
            ARG1,
        );
        // `fragment_call(resolve_fragment(ga->get_dispatch_return()))` (NATIVE_ERLANG_STACK).
        let thunk = self.resolve_fragment(fragment);
        self.asm.fragment_call(thunk)
    }
}

// Port of erts/emulator/beam/jit/x86/instr_common.cpp:268-300, OTP-29.1.1.
impl BeamModuleAssembler {
    /// Exits normally, then jumps to the global scheduler loop.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:268-285 (emit_normal_exit), OTP-29.1.1.
    pub fn emit_normal_exit(&mut self) {
        let do_schedule = self.ga_get(GlobalLabels::DoSchedule);
        let spec = Update::HEAP_ALLOC.union(Update::REDUCTIONS);
        self.asm.emit_enter_runtime(spec);
        // `EXC_NORMAL` is `EXC_EXIT` with the normal-exit index from `error.h`.
        self.asm.emit(|e| {
            e.mov_mi(
                process_ref(process::FREASON, 8),
                (crate::exc::EXC_EXIT | (1 << crate::exc::EXC_OFFSET)) as i64,
            )
        });
        self.asm
            .emit(|e| e.mov_mi(process_ref(process::ARITY, 1), 0));
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm.mov_imm(ARG2, Term::atom(atoms::NORMAL).word());
        self.asm
            .runtime_call(addr(erts_do_exit_process as *const ()));
        self.asm.emit_leave_runtime(spec);
        let schedule = self.resolve_fragment(do_schedule);
        self.asm.jmp(schedule);
    }

    /// Continues an exit already in progress, then jumps to the scheduler loop.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:287-300 (emit_continue_exit),
    // OTP-29.1.1.
    pub fn emit_continue_exit(&mut self) {
        let do_schedule = self.ga_get(GlobalLabels::DoSchedule);
        let spec = Update::HEAP_ALLOC.union(Update::REDUCTIONS);
        self.asm.emit_enter_runtime(spec);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm
            .runtime_call(addr(erts_continue_exit_process as *const ()));
        self.asm.emit_leave_runtime(spec);
        let schedule = self.resolve_fragment(do_schedule);
        self.asm.jmp(schedule);
    }
}

impl BeamModuleAssembler {
    /// `i_validate Arity` has no instructions in a non-DEBUG erts build.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:215-216 (emit_i_validate), OTP-29.1.1.
    pub fn emit_i_validate(&mut self, arity: ArgVal) {
        let _ = arg_word(arity);
    }

    /// Looks up a process dictionary key through the hash table.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:419-431 (emit_i_get), OTP-29.1.1.
    pub fn emit_i_get(&mut self, src: ArgVal, dst: ArgVal) {
        self.mov_arg_to_reg(ARG2, src);
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm.runtime_call(addr(erts_pd_hash_get as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.mov_arg_from_reg(dst, RET)
    }

    /// Looks up a process dictionary key using the compiler supplied hash.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:433-448 (emit_i_get_hash), OTP-29.1.1.
    pub fn emit_i_get_hash(&mut self, src: ArgVal, hash: ArgVal, dst: ArgVal) {
        self.mov_arg_to_reg(ARG2, hash);
        self.mov_arg_to_reg(ARG3, src);
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.emit(|e| e.mov_rr(ARG1, C_P));
        self.asm
            .runtime_call(addr(erts_pd_hash_get_with_hx as *const ()));
        self.asm.emit_leave_runtime(Update::NONE);
        self.mov_arg_from_reg(dst, RET)
    }

    /// Loads `erts_this_node->sysname`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:750-762 (emit_node), OTP-29.1.1.
    pub fn emit_node(&mut self, dst: ArgVal) {
        let reg = self.alloc_temp_reg();
        let sysname = arinsal_term::ERL_NODE_SYSNAME_OFFSET as i32;
        self.preserve_cache(&[reg], &[], |m| {
            m.asm
                .mov_imm(reg, arinsal_term::erts_this_node_addr() as u64);
            m.asm.emit(|e| e.mov_rm(reg, qword_ptr(reg, 0)));
            {
                m.asm.emit(|e| e.mov_rm(reg, qword_ptr(reg, sysname)));
            }
        });
        self.mov_arg_from_reg(dst, reg)
    }

    /// Appends one cons cell at the requested heap index and returns its tagged pointer in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:803-813 (emit_append_cons), OTP-29.1.1.
    pub fn emit_append_cons(&mut self, index: ArgWord, head: ArgSource) {
        let offset = Disp::try_from(index.get() * 16).expect("cons heap offset");
        self.mov_arg_to_mem(qword_ptr(HTOP, offset.get()), head.into(), ARG1);
        self.preserve_cache(&[ARG2], &[], |m| {
            m.asm
                .emit(|e| e.mov_mr(qword_ptr(HTOP, offset.get() + 8), ARG2));
            {
                m.asm.emit(|e| {
                    e.lea(
                        ARG2,
                        qword_ptr(HTOP, offset.get() + i32::from(TAG_PRIMARY_LIST)),
                    )
                });
            }
        })
    }

    /// Advances HTOP across a cons cell and stores the cell pointer.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:815-826 (emit_store_cons), OTP-29.1.1.
    pub fn emit_store_cons(&mut self, len: ArgWord, dst: ArgRegister) {
        let bytes = Imm::from(len.get() * 16);
        self.preserve_cache(&[HTOP], &[], |m| {
            m.asm.emit(|e| e.add_ri(HTOP, bytes.get()));
        });
        self.mov_arg_from_reg(dst.into(), ARG2)
    }

    /// Writes one element into a tuple.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1116-1127 (emit_set_tuple_element), OTP-29.1.1.
    pub fn emit_set_tuple_element(
        &mut self,
        element: ArgSource,
        tuple: ArgRegister,
        offset: ArgWord,
    ) {
        self.mov_arg_to_reg(ARG1, tuple.into());
        let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
        let offset = Disp::try_from(offset.get()).expect("tuple element displacement");
        self.mov_arg_to_mem(
            emit_boxed_val(boxed_ptr, offset.get(), 8),
            element.into(),
            ARG2,
        )
    }

    /// Checks a fun value against a literal arity or calls `erl_is_function/3` for a dynamic one.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1298-1330 (emit_is_function2), OTP-29.1.1.
    pub fn emit_is_function2(&mut self, fail: ArgLabel, src: ArgSource, arity: ArgSource) {
        let fail = self.resolve_beam_label(fail);
        let (src, arity): (ArgVal, ArgVal) = (src.into(), arity.into());
        if !arity.is_small() {
            self.mov_arg_to_reg(ARG2, src);
            self.mov_arg_to_reg(ARG3, arity);
            self.asm.emit_enter_runtime(Update::NONE);
            self.asm.emit(|e| e.mov_rr(ARG1, C_P));
            self.asm.runtime_call(addr(erl_is_function as *const ()));
            self.asm.emit_leave_runtime(Update::NONE);
            self.asm.emit(|e| e.cmp_ri(RET, AM_TRUE));
            self.asm.jcc(CondCode::NE, fail);
            return;
        }
        // OTP assigns the untagged value to C++ `unsigned` before testing MAX_ARG.
        let arity = arity.r#as::<ArgSmall>().get_unsigned() as u32;
        if arity > 255 {
            self.asm.jmp(fail);
            return;
        }

        self.mov_arg_to_reg(ARG1, src);
        self.emit_is_boxed_source(fail, src, ARG1, Distance::Long);
        let boxed_ptr = self.asm.emit_ptr_val(ARG1, ARG1);
        let expected = FUN_SUBTAG | (i64::from(arity) << FUN_HEADER_ARITY_OFFS);
        self.preserve_cache(&[], &[], |m| {
            m.asm
                .emit(|e| e.cmp_mi(emit_boxed_val(boxed_ptr, 0, 2), expected));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        })
    }

    /// Emits the tag-only inequality test shared by exact comparisons.
    // Port of erts/emulator/beam/jit/x86/beam_asm.hpp:1814-1857
    // (emit_is_unequal_based_on_tags), OTP-29.1.1.
    fn emit_is_unequal_based_on_tags(
        &mut self,
        unequal: arinsal_x64::buf::Label,
        src1: ArgVal,
        reg1: arinsal_x64::enc::Gp,
        src2: ArgVal,
        reg2: arinsal_x64::enc::Gp,
        distance: Distance,
    ) {
        if self.always_one_of(src1, type_id::ALWAYS_BOXED) {
            return self.emit_is_boxed(unequal, reg2, distance);
        }
        if self.always_one_of(src2, type_id::ALWAYS_BOXED) {
            return self.emit_is_boxed(unequal, reg1, distance);
        }
        if self.exact_type(src1, type_id::CONS) {
            return self.emit_is_cons(unequal, reg2, distance);
        }
        if self.exact_type(src2, type_id::CONS) {
            return self.emit_is_cons(unequal, reg1, distance);
        }

        self.asm.emit(|e| e.mov_rr(RETD, reg1.r32()));
        self.asm.emit(|e| e.or_rr(RETD, reg2.r32()));
        if self.never_one_of(src1, type_id::CONS) || self.never_one_of(src2, type_id::CONS) {
            return self.emit_is_boxed(unequal, RET, distance);
        }
        if self.never_one_of(src1, type_id::ALWAYS_BOXED)
            || self.never_one_of(src2, type_id::ALWAYS_BOXED)
        {
            return self.emit_is_cons(unequal, RET, distance);
        }
        self.asm.emit(|e| e.and_ri(RETB, TAG_PRIMARY_MASK as i64));
        self.asm.emit(|e| e.cmp_ri(RETB, TAG_PRIMARY_MASK as i64));
        self.asm.jcc_dist(CondCode::E, unequal, distance);
    }

    /// Leaves ZF set when both comparison operands must be immediate terms.
    // Port of erts/emulator/beam/jit/x86/beam_asm.hpp:1859-1882
    // (emit_are_both_immediate), OTP-29.1.1.
    fn emit_are_both_immediate(
        &mut self,
        src1: ArgVal,
        reg1: arinsal_x64::enc::Gp,
        src2: ArgVal,
        reg2: arinsal_x64::enc::Gp,
    ) {
        if self.always_immediate(src1) {
            self.asm.emit(|e| e.mov_rr(RETD, reg2.r32()));
        } else if self.always_immediate(src2) {
            self.asm.emit(|e| e.mov_rr(RETD, reg1.r32()));
        } else {
            self.asm.emit(|e| e.mov_rr(RETD, reg1.r32()));
            self.asm.emit(|e| e.and_rr(RETD, reg2.r32()));
        }
        self.asm.emit(|e| e.and_ri(RETB, TAG_PRIMARY_MASK as i64));
        self.asm.emit(|e| e.cmp_ri(RETB, TAG_PRIMARY_MASK as i64))
    }

    /// Exact equality with literal-specialized list, shallow-boxed, bitstring and map cases.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1820-1972
    // (emit_is_eq_exact), OTP-29.1.1.
    pub fn emit_is_eq_exact(&mut self, fail: ArgVal, x: ArgVal, y: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        if let ArgVal {
            ty: Type::Literal,
            val: index,
        } = y
        {
            let literal = term_from_bits(self.beamfile_get_literal(index as i64));
            if let Some((len, head)) = literal_is_list_of_immediates(literal) {
                if len == 1 {
                    let head = head.word() as i64;
                    self.mov_arg_to_reg(RET, x);
                    if !self.exact_type(x, type_id::CONS) {
                        self.emit_is_cons(fail, RET, Distance::Long);
                    }
                    let ptr = self.asm.emit_ptr_val(RET, RET);
                    if is_int32(head) {
                        self.asm.emit(|e| e.cmp_mi(get_car_ref(ptr, 8), head));
                    } else {
                        self.asm.mov_imm(ARG1, head as u64);
                        self.asm.emit(|e| e.cmp_mr(get_car_ref(ptr, 8), ARG1));
                    }
                    self.asm.jcc(CondCode::NE, fail);
                    self.asm.emit(|e| e.cmp_mi(get_cdr_ref(ptr, 8), NIL));
                    self.asm.jcc(CondCode::NE, fail);
                    return;
                }
                self.mov_arg_to_reg(ARG2, y);
                self.mov_arg_to_reg(ARG1, x);
                let fragment = self.ga_get(GlobalLabels::IsEqExactListShared);
                self.safe_fragment_call(fragment);
                return {
                    self.asm.jcc(CondCode::NE, fail);
                };
            }
            if literal_is_shallow_boxed(literal) {
                self.mov_arg_to_reg(ARG2, y);
                self.mov_arg_to_reg(ARG1, x);
                let fragment = self.ga_get(GlobalLabels::IsEqExactShallowBoxedShared);
                self.safe_fragment_call(fragment);
                return {
                    self.asm.jcc(CondCode::NE, fail);
                };
            }
            if literal_is_empty_bitstring(literal) {
                self.mov_arg_to_reg(ARG2, x);
                self.emit_is_boxed_source(fail, x, ARG2, Distance::Long);
                let boxed = self.asm.emit_ptr_val(ARG2, ARG2);
                self.asm
                    .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed, 8, 8)));
                let not_sub_bits = self.asm.new_label();
                if self.masked_types(x, type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    self.asm
                        .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 8), HEADER_SUB_BITS));
                } else {
                    self.asm
                        .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
                    self.asm.emit(|e| e.cmp_ri(RETD, HEADER_SUB_BITS));
                }
                self.asm.short_jcc(CondCode::NE, not_sub_bits);
                self.asm
                    .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed, SUB_BITS_END_OFFSET, 8)));
                self.asm
                    .emit(|e| e.sub_rm(ARG1, emit_boxed_val(boxed, SUB_BITS_START_OFFSET, 8)));
                self.asm.bind(not_sub_bits);
                if self.masked_types(x, type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    self.asm.emit(|e| e.test_rr(ARG1, ARG1));
                } else {
                    self.asm.emit(|e| e.and_ri(RETD, BITSTRING_TAG_MASK));
                    self.asm.emit(|e| e.sub_ri(RETD, TAG_HEADER_HEAP_BITS));
                    self.asm.emit(|e| e.or_rr(RETD, ARG1D));
                }
                return {
                    self.asm.jcc(CondCode::NE, fail);
                };
            }
            if literal_is_empty_map(literal) {
                self.mov_arg_to_reg(ARG1, x);
                self.emit_is_boxed_source(fail, x, ARG1, Distance::Long);
                let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                self.asm
                    .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 4), MAP_HEADER_FLATMAP));
                self.asm.jcc(CondCode::NE, fail);
                self.asm.emit(|e| e.cmp_mi(emit_boxed_val(boxed, 8, 4), 0));
                return {
                    self.asm.jcc(CondCode::NE, fail);
                };
            }
        }

        if x.is_register() && self.always_immediate(y) {
            self.cmp_arg_mem(arg_ref(x, 8), y, ARG1);
            self.preserve_cache(&[], &[], |m| {
                m.asm.jcc(CondCode::NE, fail);
            });
            return;
        }

        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG2, y);
        self.mov_arg_to_reg(ARG1, x);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.short_jcc(CondCode::E, next);
        if self.exact_type(x, type_id::INTEGER) && self.exact_type(y, type_id::INTEGER) {
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.or_rr(RETD, ARG2D));
            self.asm.emit_test_boxed(RET);
            self.asm.jcc(CondCode::NE, fail);
        } else if !self.always_same_types(x, y) {
            // Port of instr_common.cpp:1948-1953: fail immediately when pointer tags differ.
            self.emit_is_unequal_based_on_tags(fail, x, ARG1, y, ARG2, Distance::Long);
        }
        if self.always_one_of(x, type_id::INTEGER | type_id::FLOAT)
            || self.always_one_of(y, type_id::INTEGER | type_id::FLOAT)
        {
            let fragment = self.ga_get(GlobalLabels::IsEqExactShallowBoxedShared);
            self.safe_fragment_call(fragment);
            self.asm.jcc(CondCode::NE, fail);
        } else {
            self.asm.emit_enter_runtime(Update::NONE);
            self.asm.runtime_call(addr(super::rt::eq as *const ()));
            self.asm.emit_leave_runtime(Update::NONE);
            self.asm.emit(|e| e.test_rr(RETD, RETD));
            self.asm.jcc(CondCode::E, fail);
        }
        self.asm.bind(next);
    }

    /// Exact non-equality with literal-specialized checks matching the equality emitter.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1974-2178
    // (emit_is_ne_exact), OTP-29.1.1.
    pub fn emit_is_ne_exact(&mut self, fail: ArgVal, x: ArgVal, y: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        if let ArgVal {
            ty: Type::Literal,
            val: index,
        } = y
        {
            let literal = term_from_bits(self.beamfile_get_literal(index as i64));
            if let Some((len, head)) = literal_is_list_of_immediates(literal) {
                if len == 1 {
                    let next = self.asm.new_label();
                    let head = head.word() as i64;
                    self.mov_arg_to_reg(RET, x);
                    if !self.exact_type(x, type_id::CONS) {
                        self.emit_is_cons(next, RET, Distance::Short);
                    }
                    let ptr = self.asm.emit_ptr_val(RET, RET);
                    if is_int32(head) {
                        self.asm.emit(|e| e.cmp_mi(get_car_ref(ptr, 8), head));
                    } else {
                        self.asm.mov_imm(ARG1, head as u64);
                        self.asm.emit(|e| e.cmp_mr(get_car_ref(ptr, 8), ARG1));
                    }
                    self.asm.short_jcc(CondCode::NE, next);
                    self.asm.emit(|e| e.cmp_mi(get_cdr_ref(ptr, 8), NIL));
                    self.asm.jcc(CondCode::E, fail);
                    return {
                        self.asm.bind(next);
                    };
                }
                self.mov_arg_to_reg(ARG2, y);
                self.mov_arg_to_reg(ARG1, x);
                let fragment = self.ga_get(GlobalLabels::IsEqExactListShared);
                self.safe_fragment_call(fragment);
                return {
                    self.asm.jcc(CondCode::E, fail);
                };
            }
            if literal_is_shallow_boxed(literal) {
                self.mov_arg_to_reg(ARG2, y);
                self.mov_arg_to_reg(ARG1, x);
                let fragment = self.ga_get(GlobalLabels::IsEqExactShallowBoxedShared);
                self.safe_fragment_call(fragment);
                return {
                    self.asm.jcc(CondCode::E, fail);
                };
            }
            if literal_is_empty_bitstring(literal) {
                let next = self.asm.new_label();
                self.mov_arg_to_reg(ARG2, x);
                self.emit_is_boxed_source(next, x, ARG2, Distance::Short);
                let boxed = self.asm.emit_ptr_val(ARG2, ARG2);
                self.asm
                    .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed, 8, 8)));
                let not_sub_bits = self.asm.new_label();
                if self.masked_types(x, type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    self.asm
                        .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 8), HEADER_SUB_BITS));
                } else {
                    self.asm
                        .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
                    self.asm.emit(|e| e.cmp_ri(RETD, HEADER_SUB_BITS));
                }
                self.asm.short_jcc(CondCode::NE, not_sub_bits);
                self.asm
                    .emit(|e| e.mov_rm(ARG1, emit_boxed_val(boxed, SUB_BITS_END_OFFSET, 8)));
                self.asm
                    .emit(|e| e.sub_rm(ARG1, emit_boxed_val(boxed, SUB_BITS_START_OFFSET, 8)));
                self.asm.bind(not_sub_bits);
                if self.masked_types(x, type_id::MAYBE_BOXED) == type_id::BITSTRING {
                    self.asm.emit(|e| e.test_rr(ARG1, ARG1));
                } else {
                    self.asm.emit(|e| e.and_ri(RETD, BITSTRING_TAG_MASK));
                    self.asm.emit(|e| e.sub_ri(RETD, TAG_HEADER_HEAP_BITS));
                    self.asm.emit(|e| e.or_rr(RETD, ARG1D));
                }
                self.asm.jcc(CondCode::E, fail);
                return {
                    self.asm.bind(next);
                };
            }
            if literal_is_empty_map(literal) {
                let next = self.asm.new_label();
                self.mov_arg_to_reg(ARG1, x);
                self.emit_is_boxed_source(next, x, ARG1, Distance::Short);
                let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
                self.asm
                    .emit(|e| e.cmp_mi(emit_boxed_val(boxed, 0, 4), MAP_HEADER_FLATMAP));
                self.asm.short_jcc(CondCode::NE, next);
                self.asm.emit(|e| e.cmp_mi(emit_boxed_val(boxed, 8, 4), 0));
                self.asm.jcc(CondCode::E, fail);
                return {
                    self.asm.bind(next);
                };
            }
        }

        if x.is_register() && self.always_immediate(y) {
            self.cmp_arg_mem(arg_ref(x, 8), y, ARG1);
            return self.preserve_cache(&[], &[], |m| {
                m.asm.jcc(CondCode::E, fail);
            });
        }

        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG2, y);
        self.mov_arg_to_reg(ARG1, x);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.jcc(CondCode::E, fail);
        if self.exact_type(x, type_id::INTEGER) && self.exact_type(y, type_id::INTEGER) {
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.or_rr(RETD, ARG2D));
            self.asm.emit_test_boxed(RET);
            self.asm.short_jcc(CondCode::NE, next);
        } else if !self.always_same_types(x, y) {
            self.emit_is_unequal_based_on_tags(next, x, ARG1, y, ARG2, Distance::Short);
        }
        if self.always_one_of(x, type_id::INTEGER | type_id::FLOAT)
            || self.always_one_of(y, type_id::INTEGER | type_id::FLOAT)
        {
            let fragment = self.ga_get(GlobalLabels::IsEqExactShallowBoxedShared);
            self.safe_fragment_call(fragment);
            self.asm.jcc(CondCode::E, fail);
        } else {
            self.asm.emit_enter_runtime(Update::NONE);
            self.asm.runtime_call(addr(super::rt::eq as *const ()));
            self.asm.emit_leave_runtime(Update::NONE);
            self.asm.emit(|e| e.test_rr(RETD, RETD));
            self.asm.jcc(CondCode::NE, fail);
        }
        self.asm.bind(next);
    }

    /// Arithmetic equality, including the fast immediate and float paths.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2181-2204 (emit_is_eq), OTP-29.1.1.
    pub fn emit_is_eq(&mut self, fail: ArgVal, lhs: ArgVal, rhs: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG2, rhs);
        self.mov_arg_to_reg(ARG1, lhs);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.short_jcc(CondCode::E, next);
        if self.always_one_of(lhs, type_id::CONS | type_id::ALWAYS_BOXED)
            || self.always_one_of(rhs, type_id::CONS | type_id::ALWAYS_BOXED)
        {
            // erts omits the immediate test when either operand cannot be immediate.
        } else {
            self.emit_are_both_immediate(lhs, ARG1, rhs, ARG2);
            self.asm.jcc(CondCode::E, fail);
        }
        let fragment = self.ga_get(GlobalLabels::ArithEqShared);
        self.safe_fragment_call(fragment);
        self.asm.jcc(CondCode::NE, fail);
        self.asm.bind(next);
    }

    /// Arithmetic non-equality, including the fast immediate and float paths.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2206-2219 (emit_is_ne), OTP-29.1.1.
    pub fn emit_is_ne(&mut self, fail: ArgVal, lhs: ArgVal, rhs: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG2, rhs);
        self.mov_arg_to_reg(ARG1, lhs);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.jcc(CondCode::E, fail);
        if !(self.always_one_of(lhs, type_id::CONS | type_id::ALWAYS_BOXED)
            || self.always_one_of(rhs, type_id::CONS | type_id::ALWAYS_BOXED))
        {
            self.emit_are_both_immediate(lhs, ARG1, rhs, ARG2);
            self.asm.short_jcc(CondCode::E, next);
        }
        let fragment = self.ga_get(GlobalLabels::ArithEqShared);
        self.safe_fragment_call(fragment);
        self.asm.jcc(CondCode::E, fail);
        self.asm.bind(next);
    }

    /// Emits Erlang term ordering for the `is_lt` guard instruction.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2321-2416 (emit_is_lt), OTP-29.1.1.
    pub fn emit_is_lt(&mut self, fail: ArgVal, lhs: ArgVal, rhs: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        let generic = self.asm.new_label();
        let do_jge = self.asm.new_label();
        let next = self.asm.new_label();
        let both_small = self.always_small(lhs) && self.always_small(rhs);
        let mut need_generic = !both_small;
        let never_small = lhs.is_literal() || rhs.is_literal();
        self.mov_arg_to_reg(ARG2, rhs);
        self.mov_arg_to_reg(ARG1, lhs);

        if both_small {
        } else if self.always_small(lhs)
            && self.exact_type(rhs, type_id::INTEGER)
            && self.get_type_entry(rhs).min.is_some()
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(next, ARG2, Distance::Short);
        } else if self.always_small(lhs)
            && self.exact_type(rhs, type_id::INTEGER)
            && self.get_type_entry(rhs).max.is_some()
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(fail, ARG2, Distance::Long);
        } else if self.exact_type(lhs, type_id::INTEGER)
            && self.get_type_entry(lhs).min.is_some()
            && self.always_small(rhs)
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(fail, ARG1, Distance::Long);
        } else if self.exact_type(lhs, type_id::INTEGER)
            && self.get_type_entry(lhs).max.is_some()
            && self.always_small(rhs)
        {
            self.asm.emit_is_not_boxed(next, ARG1, Distance::Short);
        } else if never_small {
            self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
            self.asm.short_jcc(CondCode::E, do_jge);
        } else if self.always_one_of(lhs, type_id::INTEGER | type_id::ALWAYS_BOXED)
            && self.always_one_of(rhs, type_id::INTEGER | type_id::ALWAYS_BOXED)
        {
            if self.always_small(lhs) {
                self.asm.emit_is_not_boxed(generic, ARG2, Distance::Short);
            } else if self.always_small(rhs) {
                self.asm.emit_is_not_boxed(generic, ARG1, Distance::Short);
            } else {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_rr(RETD, ARG2D));
                self.asm.emit_is_not_boxed(generic, RET, Distance::Short);
            }
        } else {
            if self.always_small(rhs) {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            } else if self.always_small(lhs) {
                self.asm.emit(|e| e.mov_rr(RETD, ARG2D));
            } else {
                self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
                self.asm.short_jcc(CondCode::E, do_jge);
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_rr(RETD, ARG2D));
            }
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
            self.asm.short_jcc(CondCode::NE, generic);
        }

        if !never_small {
            self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
            if need_generic {
                self.asm.short_jmp(do_jge);
            }
        }
        self.asm.bind(generic);
        if need_generic {
            let fragment = self.ga_get(GlobalLabels::ArithCompareShared);
            self.safe_fragment_call(fragment);
        }
        self.asm.bind(do_jge);
        self.asm.jcc(CondCode::GE, fail);
        self.asm.bind(next);
    }

    /// Emits Erlang term ordering for the `is_ge` guard instruction.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2418-2575 (emit_is_ge), OTP-29.1.1.
    pub fn emit_is_ge(&mut self, fail: ArgVal, lhs: ArgVal, rhs: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        let both_small = self.always_small(lhs) && self.always_small(rhs);
        if both_small
            && lhs.is_register()
            && matches!(
                rhs,
                ArgVal {
                    ty: Type::Immediate,
                    ..
                }
            )
            && is_int32(immediate_word(rhs))
        {
            let imm = immediate_word(rhs);
            let mem = arg_ref(lhs, 8);
            return self.preserve_cache(&[], &[], |m| {
                m.asm.emit(|e| e.cmp_mi(mem, imm));
                {
                    m.asm.jcc(CondCode::L, fail);
                }
            });
        } else if both_small
            && rhs.is_register()
            && matches!(
                lhs,
                ArgVal {
                    ty: Type::Immediate,
                    ..
                }
            )
            && is_int32(immediate_word(lhs))
        {
            let imm = immediate_word(lhs);
            let mem = arg_ref(rhs, 8);
            return self.preserve_cache(&[], &[], |m| {
                m.asm.emit(|e| e.cmp_mi(mem, imm));
                {
                    m.asm.jcc(CondCode::G, fail);
                }
            });
        }

        let generic = self.asm.new_label();
        let small = self.asm.new_label();
        let do_jl = self.asm.new_label();
        let next = self.asm.new_label();
        let mut need_generic = !both_small;
        let never_small = lhs.is_literal() || rhs.is_literal();
        self.mov_arg_to_reg(ARG2, rhs);
        self.mov_arg_to_reg(ARG1, lhs);

        if both_small {
        } else if self.always_small(lhs)
            && self.exact_type(rhs, type_id::INTEGER)
            && self.get_type_entry(rhs).min.is_some()
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(fail, ARG2, Distance::Long);
        } else if self.always_small(lhs)
            && self.exact_type(rhs, type_id::INTEGER)
            && self.get_type_entry(rhs).max.is_some()
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(next, ARG2, Distance::Short);
        } else if self.exact_type(lhs, type_id::INTEGER)
            && self.get_type_entry(lhs).max.is_some()
            && self.always_small(rhs)
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(fail, ARG1, Distance::Long);
        } else if self.exact_type(lhs, type_id::INTEGER)
            && self.get_type_entry(lhs).min.is_some()
            && self.always_small(rhs)
        {
            need_generic = false;
            self.asm.emit_is_not_boxed(next, ARG1, Distance::Short);
        } else if self.exact_type(lhs, type_id::INTEGER) && self.always_small(rhs) {
            let sign_bit = TAG_HEADER_NEG_BIG - TAG_HEADER_POS_BIG;
            need_generic = false;
            self.emit_is_boxed(small, ARG1, Distance::Short);
            let boxed = self.asm.emit_ptr_val(ARG1, ARG1);
            self.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
            self.asm.emit(|e| e.test_ri(RETB, sign_bit));
            self.asm.jcc(CondCode::NE, fail);
            self.asm.short_jmp(next);
        } else if self.always_small(lhs) && self.exact_type(rhs, type_id::INTEGER) {
            need_generic = false;
            self.emit_is_boxed(small, ARG2, Distance::Short);
            let boxed = self.asm.emit_ptr_val(ARG2, ARG2);
            self.asm
                .emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
            self.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_NEG_BIG));
            self.asm.short_jmp(do_jl);
        } else if never_small {
            self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
            self.asm.short_jcc(CondCode::E, next);
        } else if self.always_one_of(lhs, type_id::INTEGER | type_id::ALWAYS_BOXED)
            && self.always_one_of(rhs, type_id::INTEGER | type_id::ALWAYS_BOXED)
        {
            if self.always_small(lhs) {
                self.asm.emit_is_not_boxed(generic, ARG2, Distance::Short);
            } else if self.always_small(rhs) {
                self.asm.emit_is_not_boxed(generic, ARG1, Distance::Short);
            } else {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_rr(RETD, ARG2D));
                self.asm.emit_is_not_boxed(generic, RET, Distance::Short);
            }
        } else {
            if self.always_small(rhs) {
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            } else if self.always_small(lhs) {
                self.asm.emit(|e| e.mov_rr(RETD, ARG2D));
            } else {
                self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
                self.asm.short_jcc(CondCode::E, next);
                self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
                self.asm.emit(|e| e.and_rr(RETD, ARG2D));
            }
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
            self.asm.short_jcc(CondCode::NE, generic);
        }

        self.asm.bind(small);
        if !never_small {
            self.cmp_preserve_cache_rr(ARG1, ARG2);
            if need_generic {
                self.asm.short_jmp(do_jl);
            }
        }
        self.asm.bind(generic);
        if need_generic {
            let fragment = self.ga_get(GlobalLabels::ArithCompareShared);
            self.safe_fragment_call(fragment);
        }
        self.asm.bind(do_jl);
        self.preserve_cache(&[], &[], |m| {
            m.asm.jcc(CondCode::L, fail);
        });
        self.asm.bind(next);
    }

    /// Checks the fused `Src >= A && Src < B` instruction.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2824-2855
    // (emit_is_ge_lt), OTP-29.1.1.
    pub fn emit_is_ge_lt(
        &mut self,
        fail1: ArgVal,
        fail2: ArgVal,
        src: ArgVal,
        a: ArgVal,
        b: ArgVal,
    ) {
        let fail1 = self.resolve_beam_label(arg_label(fail1));
        let fail2 = self.resolve_beam_label(arg_label(fail2));
        let generic = self.asm.new_label();
        let next = self.asm.new_label();
        self.mov_arg_to_reg(ARG2, a);
        self.mov_arg_to_reg(ARG3, b);
        self.mov_arg_to_reg(ARG1, src);
        self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
        self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
        self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
        self.asm.short_jcc(CondCode::NE, generic);
        self.asm.emit(|e| e.cmp_rr(ARG1, ARG2));
        self.asm.jcc(CondCode::L, fail1);
        self.asm.emit(|e| e.cmp_rr(ARG3, ARG1));
        self.asm.jcc(CondCode::GE, fail2);
        self.asm.short_jmp(next);
        self.asm.bind(generic);
        let fragment = self.ga_get(GlobalLabels::IsGeLtShared);
        self.safe_fragment_call(fragment);
        self.asm.jcc(CondCode::L, fail1);
        self.asm.jcc(CondCode::G, fail2);
        self.asm.bind(next);
    }

    /// Checks two inclusive lower bounds while loading the source once when its type is small.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2858-2886
    // (emit_is_ge_ge), OTP-29.1.1.
    pub fn emit_is_ge_ge(
        &mut self,
        fail1: ArgVal,
        fail2: ArgVal,
        src: ArgVal,
        a: ArgVal,
        b: ArgVal,
    ) {
        if !self.always_small(src) {
            self.emit_is_ge(fail1, src, a);
            return self.emit_is_ge(fail2, src, b);
        }
        let fail1 = self.resolve_beam_label(arg_label(fail1));
        let fail2 = self.resolve_beam_label(arg_label(fail2));
        self.mov_arg_to_reg(RET, src);
        self.sub(RET, immediate_word(a), ARG1);
        self.preserve_cache(&[], &[], |m| {
            m.asm.jcc(CondCode::L, fail1);
        });
        self.cmp(RET, immediate_word(b).wrapping_sub(immediate_word(a)), ARG1);
        self.preserve_cache(&[], &[], |m| {
            m.asm.jcc(CondCode::B, fail2);
        })
    }

    /// Checks that a small integer lies in an inclusive range.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2889-2915
    // (emit_is_int_in_range), OTP-29.1.1.
    pub fn emit_is_int_in_range(&mut self, fail: ArgVal, src: ArgVal, min: ArgVal, max: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        self.mov_arg_to_reg(RET, src);
        self.sub(RET, immediate_word(min), ARG1);
        self.preserve_cache(&[RET], &[], |m| {
            m.asm.emit(|e| e.test_ri(RETB, TAG_IMMED1_MASK));
            {
                m.asm.jcc(CondCode::NE, fail);
            }
        });
        self.cmp(
            RET,
            immediate_word(max).wrapping_sub(immediate_word(min)),
            ARG1,
        );
        self.preserve_cache(&[], &[], |m| {
            m.asm.jcc(CondCode::A, fail);
        })
    }

    /// Checks that an integer is greater than or equal to a small lower bound.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2917-2960
    // (emit_is_int_ge), OTP-29.1.1.
    pub fn emit_is_int_ge(&mut self, fail: ArgVal, src: ArgVal, min: ArgVal) {
        let fail = self.resolve_beam_label(arg_label(fail));
        let small = self.asm.new_label();
        let bignum_fail = self.asm.new_label();
        let bignum_next = self.asm.new_label();
        let src_reg = enc::RCX;
        self.mov_arg_to_reg(src_reg, src);
        if self.always_one_of(src, type_id::INTEGER | type_id::ALWAYS_BOXED) {
            self.emit_is_boxed_source(small, src, src_reg, Distance::Long);
        } else {
            self.preserve_cache(&[RET], &[], |m| {
                m.asm.emit(|e| e.mov_rr(RETD, src_reg.r32()));
                m.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
                m.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
                {
                    m.asm.short_jcc(CondCode::E, small);
                }
            });
            self.emit_is_boxed_source(fail, src, src_reg, Distance::Long);
        }
        let boxed = self.asm.emit_ptr_val(src_reg, src_reg);
        self.preserve_cache(&[RET], &[], |m| {
            m.asm.emit(|e| e.mov_rm(RETD, emit_boxed_val(boxed, 0, 4)));
            m.asm.emit(|e| e.and_ri(RETB, TAG_HEADER_MASK));
            m.asm.emit(|e| e.cmp_ri(RETB, TAG_HEADER_POS_BIG));
            m.asm.short_jcc(CondCode::E, bignum_next);
            m.asm.bind(bignum_fail);
            m.asm.jmp(fail);
            m.asm.bind(small);
            m.cmp(src_reg, immediate_word(min), RET);
            {
                m.asm.short_jcc(CondCode::L, bignum_fail);
            }
        });
        self.asm.bind(bignum_next);
    }

    /// Tests whether Src is inside the inclusive range [Min, Max].
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:2654-2773
    // (emit_is_in_range), OTP-29.1.1.
    pub fn emit_is_in_range(
        &mut self,
        small_fail: ArgVal,
        large_fail: ArgVal,
        src: ArgVal,
        min: ArgVal,
        max: ArgVal,
    ) {
        let small_fail = self.resolve_beam_label(arg_label(small_fail));
        let large_fail = self.resolve_beam_label(arg_label(large_fail));
        let same_fail = small_fail == large_fail;
        let next = self.asm.new_label();
        let generic = self.asm.new_label();
        let mut need_generic = true;
        // erts `goto test_done` after the combined small+range check
        // (instr_common.cpp:2690-2711): skip the second range test, keep the generic fragment.
        let mut skip_small_range = false;
        self.mov_arg_to_reg(ARG1, src);

        if self.always_small(src) {
            need_generic = false;
        } else if self.always_one_of(src, type_id::INTEGER | type_id::ALWAYS_BOXED) {
            if same_fail && self.never_one_of(src, type_id::FLOAT) {
                need_generic = false;
                self.preserve_cache(&[], &[], |m| {
                    m.asm.emit(|e| e.test_ri(ARG1.r8(), 1));
                    {
                        m.asm.jcc(CondCode::E, small_fail);
                    }
                });
            } else {
                self.asm.emit(|e| e.test_ri(ARG1.r8(), 1));
                self.asm.short_jcc(CondCode::E, generic);
            }
        } else if same_fail {
            let min_imm = immediate_word(min);
            let max_imm = immediate_word(max);
            self.asm.emit(|e| e.mov_rr(RET, ARG1));
            self.sub(RET, min_imm, ARG4);
            self.asm.emit(|e| e.test_ri(RETB, TAG_IMMED1_MASK));
            self.asm.jcc(CondCode::NE, generic);
            self.cmp(RET, max_imm.wrapping_sub(min_imm), ARG4);
            self.asm.jcc(CondCode::A, small_fail);
            skip_small_range = true;
        } else {
            self.asm.emit(|e| e.mov_rr(RETD, ARG1D));
            self.asm.emit(|e| e.and_ri(RETB, TAG_IMMED1_MASK));
            self.asm.emit(|e| e.cmp_ri(RETB, TAG_IMMED1_SMALL));
            self.asm.short_jcc(CondCode::NE, generic);
        }

        if !skip_small_range {
            if same_fail {
                self.preserve_cache(&[ARG1, RET], &[], |m| {
                    m.sub(ARG1, immediate_word(min), RET);
                    m.cmp(
                        ARG1,
                        immediate_word(max).wrapping_sub(immediate_word(min)),
                        RET,
                    );
                    {
                        m.asm.jcc(CondCode::A, small_fail);
                    }
                });
            } else {
                self.preserve_cache(&[RET], &[], |m| {
                    m.cmp_arg_reg(ARG1, min, RET);
                    m.asm.jcc(CondCode::L, small_fail);
                    m.cmp_arg_reg(ARG1, max, RET);
                    {
                        m.asm.jcc(CondCode::G, large_fail);
                    }
                });
            }
        }
        if need_generic {
            self.asm.short_jmp(next);
        }
        self.asm.bind(generic);
        if need_generic {
            self.mov_arg_to_reg(ARG2, min);
            self.mov_arg_to_reg(ARG3, max);
            let fragment = self.ga_get(GlobalLabels::IsInRangeShared);
            self.safe_fragment_call(fragment);
            if same_fail {
                self.asm.jcc(CondCode::NE, small_fail);
            } else {
                self.asm.jcc(CondCode::L, small_fail);
                self.asm.jcc(CondCode::G, large_fail);
            }
        }
        self.asm.bind(next);
    }

    /// Emits the `os:perf_counter/0` instruction, producing a small or heap bignum.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3281-3329
    // (emit_i_perf_counter), OTP-29.1.1.
    pub fn emit_i_perf_counter(&mut self) {
        let next = self.asm.new_label();
        let small = self.asm.new_label();
        self.asm.emit_enter_runtime(Update::NONE);
        self.asm.mov_imm(RET, perf_counter_address() as u64);
        self.asm.dynamic_runtime_call(RET);
        self.asm.emit_leave_runtime(Update::NONE);
        self.asm.emit(|e| e.mov_rr(ARG1, RET));
        self.asm.emit(|e| e.sar_ri(ARG1, 59));
        self.asm.emit(|e| e.add_ri(ARG1, 1));
        self.asm.emit(|e| e.cmp_ri(ARG1, 1));
        self.asm.jcc(CondCode::BE, small);
        self.asm.emit(|e| e.mov_mr(tmp_mem_q(0), RET));
        self.emit_gc_test(0, ERTS_MAX_UINT64_HEAP_SIZE, 0);
        self.asm.emit(|e| e.mov_rm(ARG1, tmp_mem_q(0)));
        self.asm
            .emit(|e| e.mov_mi(qword_ptr(HTOP, 0), POS_BIGNUM_HEADER_ONE_DIGIT));
        self.asm.emit(|e| e.mov_mr(qword_ptr(HTOP, 8), ARG1));
        self.asm
            .emit(|e| e.lea(RET, qword_ptr(HTOP, i32::from(TAG_PRIMARY_BOXED))));
        self.asm.emit(|e| e.add_ri(HTOP, 16));
        self.asm.short_jmp(next);
        self.asm.bind(small);
        self.asm.emit(|e| e.shl_ri(RET, TAG_IMMED1_SIZE));
        self.asm.emit(|e| e.or_ri(RET, TAG_IMMED1_SMALL));
        self.asm.bind(next);
        self.mov_arg_from_reg(ArgVal::xreg(0), RET)
    }

    /// Stores the live count for the line-breakpoint trampoline and aligns its entry.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:3352-3373
    // (emit_i_debug_line), OTP-29.1.1.
    pub fn emit_i_debug_line(&mut self, _loc: ArgVal, _index: ArgVal, live: ArgVal) {
        let live = arg_word(live);
        debug_assert!(live <= 255, "debug line live count");
        self.asm.mov_imm(super::beam_asm::register::TMP1, live);
        self.asm.align_code(8);
    }
}

#[cfg(test)]
mod tests;
