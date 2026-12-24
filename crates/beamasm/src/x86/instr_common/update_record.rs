//! `update_record` and its in-place variant.
//!
//! Port of erts/emulator/beam/jit/x86/instr_common.cpp, OTP-29.1.1.

use crate::common::args::{ArgVal, Type};
use crate::common::types::{BeamModuleAssemblerCommon, type_id};
use crate::x86::beam_asm::register::{ARG1, ARG2, ARG4, HTOP, RET};
use crate::x86::beam_asm::{Distance, TAG_PRIMARY_BOXED, emit_boxed_val, process_ref};
use crate::x86::beam_asm_module::{BeamModuleAssembler, arg_word};
use arinsal_term::{Term, atoms};
use arinsal_x64::enc::{CondCode, qword_ptr};

impl BeamModuleAssembler {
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
