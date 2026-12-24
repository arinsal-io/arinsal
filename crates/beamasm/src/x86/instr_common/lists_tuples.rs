//! Taking apart and building lists and tuples: `get_list`, `get_hd`, `get_tl`,
//! `is_nonempty_list_get_*`, `get_tuple_element` and its variants, `put_cons`, `put_tuple2`,
//! `append_cons`, `store_cons` and `set_tuple_element`.
//!
//! Port of erts/emulator/beam/jit/x86/instr_common.cpp, OTP-29.1.1.

use crate::common::args::{
    ArgLabel, ArgRegister, ArgSource, ArgVal, ArgWord, Relation, memory_relation,
};
use crate::x86::beam_asm::register::{ARG1, ARG2, ARG3, HTOP, RET};
use crate::x86::beam_asm::{
    Disp, Distance, Imm, TAG_PRIMARY_BOXED, TAG_PRIMARY_LIST, emit_boxed_val, get_car_ref,
    get_cdr_ref,
};
use crate::x86::beam_asm_module::BeamModuleAssembler;
use arinsal_x64::enc::{Mem, qword_ptr};

impl BeamModuleAssembler {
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
        // erts loads a cell with adjacent destinations as 16 bytes. Two words here: the cell is
        // often fresh, written by two 8-byte stores, and the halves stay in the register cache.
        self.preserve_cache(&[ARG2, ARG3], &[], |m| {
            m.asm.emit(|e| e.mov_rm(ARG2, get_car_ref(boxed_ptr, 8)));
            m.asm.emit(|e| e.mov_rm(ARG3, get_cdr_ref(boxed_ptr, 8)));
        });
        self.mov_arg_from_reg(hd, ARG2);
        self.mov_arg_from_reg(tl, ARG3)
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
        let load = |m: &mut Self| {
            m.asm
                .emit(|e| e.mov_rm(ARG1, emit_boxed_val(ARG2, element, 8)));
            m.asm
                .emit(|e| e.mov_rm(ARG3, emit_boxed_val(ARG2, element + 8, 8)));
        };
        // erts loads elements with adjacent destinations as 16 bytes and keeps the register
        // cache; see `emit_get_list_from_reg`.
        match memory_relation(dst1, dst2) {
            Relation::Consecutive | Relation::ReverseConsecutive => {
                self.preserve_cache(&[ARG1, ARG3], &[], load);
            }
            Relation::None => load(self),
        }
        self.mov_arg_from_reg(dst1, ARG1);
        self.mov_arg_from_reg(dst2, ARG3)
    }

    /// Writes a cons cell at HTOP and leaves its tagged pointer in ARG2.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:763-801 (emit_put_cons), OTP-29.1.1.
    pub fn emit_put_cons(&mut self, hd: ArgSource, tl: ArgSource) {
        let (hd, tl) = (hd.into(), tl.into());
        let cell = Mem::base_disp(HTOP, 0, 8);
        match memory_relation(hd, tl) {
            Relation::Consecutive | Relation::ReverseConsecutive => {
                self.mov_slot_pair_to_mem(cell, hd, tl);
            }
            Relation::None => {
                self.mov_arg_to_mem(cell, hd, ARG1);
                self.mov_arg_to_mem(cell.adjusted(8), tl, ARG1);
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
            if memory_relation(args[index], args[index + 1]) != Relation::None {
                self.mov_slot_pair_to_mem(dst_ptr, args[index], args[index + 1]);
                index += 2;
                continue;
            }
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
                index += 1;
                continue;
            }
            repeated_value = args[index];
            self.mov_arg_to_reg(RET, repeated_value);
            while index < end {
                let offset = Disp::try_from((index + 1) * 8).expect("tuple field displacement");
                let element_dst = Mem::base_disp(HTOP, offset.get(), 8);
                self.preserve_cache(&[], &[], |m| {
                    m.asm.emit(|e| e.mov_mr(element_dst, RET));
                });
                index += 1;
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
}
