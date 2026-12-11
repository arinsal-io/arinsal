//! Native record checks and operations.
//!
//! Port of erts/emulator/beam/jit/arm/instr_records.cpp, OTP-29.1.1.

use crate::arm::beam_asm::{NUM_REGISTER_BACKED_XREGS, TMP1, load_x_reg_array};
use crate::common::args::{
    ArgAtom, ArgConstant, ArgLabel, ArgLiteral, ArgRegister, ArgSource, ArgWord,
};
use arinsal_a64::enc::{Cond, Gpr, Shift};

use crate::rt::addr;
use crate::{
    Update, emit_enter_runtime, emit_leave_runtime,
    module::{ArgVal, BeamModuleAssembler},
};

const C_P: Gpr = Gpr::x(21);
// erts' ARG1..ARG6 (arm/beam_asm.hpp).
const ARG1: Gpr = Gpr::x(0);
const ARG2: Gpr = Gpr::x(1);
const ARG3: Gpr = Gpr::x(2);
const ARG4: Gpr = Gpr::x(3);
const ARG5: Gpr = Gpr::x(4);
const ARG6: Gpr = Gpr::x(5);
const TMP2: Gpr = Gpr::x(9);
const TMP3: Gpr = Gpr::x(10);
const TAG_BOXED: i16 = 2;
const HEADER_MASK: u16 = 0x3f;
const HEADER_RECORD: u16 = 0x1c;

const NUM_XREGS: usize = NUM_REGISTER_BACKED_XREGS as usize;
const RECORD_DEF_MODULE: i16 = 24;
const RECORD_DEF_IS_EXPORTED: i16 = 40;
const RECORD_INSTANCE_DEFINITION: i16 = 8;
const RECORD_UPDATE: Update = Update::HEAP_ALLOC
    .union(Update::X_REGS)
    .union(Update::REDUCTIONS);

impl BeamModuleAssembler {
    /// Tests whether a boxed term has OTP's native record header.
    // Port of erts/emulator/beam/jit/arm/instr_records.cpp:29-45 (emit_is_any_native_record),
    // OTP-29.1.1.
    pub fn emit_is_any_native_record(&mut self, fail: ArgLabel, src: ArgRegister) {
        let src: ArgVal = src.into();
        let source = self.source_reg_into(src, ARG3);
        let fail = self.resolve_beam_label(fail);
        self.emit_is_boxed_arg(fail, src, source);
        self.preserve_cache(&[TMP3], |this| {
            this.code.emit(|e| {
                e.ldur(TMP3, source, -TAG_BOXED)?;
                e.and_imm(TMP3, TMP3, u64::from(HEADER_MASK))?;
                e.cmp_imm(TMP3, HEADER_RECORD, false)
            });
            this.code.b_cond(Cond::Ne, fail);
        });
    }

    /// Tests a native record's module and name atoms.
    // Port of erts/emulator/beam/jit/arm/instr_records.cpp:47-71 (emit_is_native_record),
    // OTP-29.1.1.
    pub fn emit_is_native_record(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        module: ArgAtom,
        name: ArgAtom,
    ) {
        let source = self.source_reg_into(src.into(), ARG3);
        let fail = self.resolve_beam_label(fail);
        self.preserve_cache(&[TMP1, TMP2, TMP3], |this| {
            this.code.emit(|e| {
                e.ldur(TMP1, source, RECORD_INSTANCE_DEFINITION - TAG_BOXED)?;
                e.add_imm(TMP1, TMP1, (RECORD_DEF_MODULE - TAG_BOXED) as u16, false)?;
                e.ldp(TMP2, TMP3, TMP1, 0)?;
                e.mov_const(TMP1, module.get())?;
                e.cmp_reg(TMP2, TMP1, Shift::Lsl, 0)?;
                e.mov_const(TMP1, name.get())?;
                e.ccmp_reg(TMP3, TMP1, 0, Cond::Eq)
            });
            this.code.b_cond(Cond::Ne, fail);
        });
    }

    /// Tests whether a record is accessible from an external or local operation.
    // Port of erts/emulator/beam/jit/arm/instr_records.cpp:73-115 (emit_is_record_accessible),
    // OTP-29.1.1.
    pub fn emit_is_record_accessible(&mut self, fail: ArgLabel, src: ArgRegister, scope: ArgAtom) {
        use arinsal_term::{Term, atoms};
        let source = self.source_reg_into(src.into(), ARG3);
        let fail = self.resolve_beam_label(fail);
        let module = Term::atom(self.module_atom()).word();
        self.preserve_cache(&[TMP1, TMP2], |this| {
            this.code.emit(|e| {
                e.ldur(TMP1, source, RECORD_INSTANCE_DEFINITION - TAG_BOXED)?;
                e.ldur(TMP2, TMP1, RECORD_DEF_IS_EXPORTED - TAG_BOXED)
            });
            if scope.get() == Term::atom(atoms::EXTERNAL).word() {
                this.code.tbz(TMP2, 6, fail);
            } else {
                this.code.emit(|e| {
                    e.cmp_imm(TMP2, Term::atom(atoms::TRUE).word() as u16, false)?;
                    e.ldur(TMP2, TMP1, RECORD_DEF_MODULE - TAG_BOXED)?;
                    e.mov_const(TMP1, module)?;
                    e.ccmp_reg(TMP2, TMP1, 4, Cond::Ne)
                });
                this.code.b_cond(Cond::Ne, fail);
            }
        });
    }

    /// `get_record_field`: `erl_get_local_record_field` for an immediate ID, otherwise
    /// `erl_get_record_field`; THE_NON_VALUE branches to `fail` or raises.
    // Port of erts/emulator/beam/jit/arm/instr_records.cpp:241-274 (emit_get_record_field),
    // OTP-29.1.1.
    pub fn emit_get_record_field(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        id: ArgConstant,
        name: ArgAtom,
        dst: ArgRegister,
    ) {
        let id: ArgVal = id.into();
        self.code.emit(|e| e.mov_reg(ARG1, C_P));
        self.mov_arg_to_reg(ARG2, src.into());
        self.mov_arg_to_reg(ARG3, id);
        self.mov_arg_to_reg(ARG4, name.into());
        let target = if id.is_immed() {
            addr(crate::rt::erl_get_local_record_field as *const ())
        } else {
            addr(crate::rt::erl_get_record_field as *const ())
        };
        self.emit_record_call(target, NUM_XREGS, Update::HEAP_ALLOC, Update::HEAP_ALLOC);
        if fail.get() != 0 {
            let fail = self.resolve_beam_label(fail);
            self.code.cbz(ARG1, fail);
        } else {
            self.emit_raise_if_not_value();
        }
        self.store_operand(dst.into(), ARG1);
    }

    /// `i_create_local_native_record`.
    // Port of erts/emulator/beam/jit/arm/instr_records.cpp:145-180
    // (emit_i_create_local_native_record), OTP-29.1.1.
    pub fn emit_i_create_local_native_record(
        &mut self,
        def: ArgLiteral,
        dst: ArgRegister,
        live: ArgWord,
        _size: ArgWord,
        args: &[ArgVal],
    ) {
        self.emit_create(
            addr(crate::rt::erl_create_local_native_record as *const ()),
            def.into(),
            dst,
            live,
            args,
        )
    }

    /// `i_create_native_record`.
    // Port of erts/emulator/beam/jit/arm/instr_records.cpp:182-207 (emit_i_create_native_record),
    // OTP-29.1.1.
    pub fn emit_i_create_native_record(
        &mut self,
        id: ArgConstant,
        dst: ArgRegister,
        live: ArgWord,
        _size: ArgWord,
        args: &[ArgVal],
    ) {
        self.emit_create(
            addr(crate::rt::erl_create_native_record as *const ()),
            id.into(),
            dst,
            live,
            args,
        )
    }

    /// `i_get_record_elements`: `args` are the loader-sorted `{Key, Dst}` pairs, flattened.
    // Port of erts/emulator/beam/jit/arm/instr_records.cpp:117-143 (emit_i_get_record_elements),
    // OTP-29.1.1.
    pub fn emit_i_get_record_elements(
        &mut self,
        fail: ArgLabel,
        src: ArgRegister,
        _size: ArgWord,
        args: &[ArgVal],
    ) {
        self.mov_arg_to_reg(ARG3, src.into());
        self.code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            load_x_reg_array(e, ARG2)?;
            e.mov_const(ARG4, args.len() as u64)
        });
        self.embed_vararg_rodata(args, ARG5);
        self.emit_record_call(
            addr(crate::rt::erl_get_record_elements as *const ()),
            NUM_XREGS,
            Update::STACK.union(Update::X_REGS),
            Update::X_REGS,
        );
        let fail = self.resolve_beam_label(fail);
        self.code.tbz(Gpr::w(0), 0, fail);
    }

    /// `i_update_native_record`.
    // Port of erts/emulator/beam/jit/arm/instr_records.cpp:209-239 (emit_i_update_native_record),
    // OTP-29.1.1.
    pub fn emit_i_update_native_record(
        &mut self,
        src: ArgSource,
        dst: ArgRegister,
        live: ArgWord,
        _size: ArgWord,
        args: &[ArgVal],
    ) {
        self.mov_arg_to_reg(ARG3, src.into());
        self.code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            load_x_reg_array(e, ARG2)
        });
        self.emit_vector_args(live, args);
        self.emit_record_call(
            addr(crate::rt::erl_update_native_record as *const ()),
            NUM_XREGS,
            RECORD_UPDATE,
            RECORD_UPDATE,
        );
        self.emit_raise_if_not_value();
        self.store_operand(dst.into(), ARG1);
    }

    // Port of erts/emulator/beam/jit/arm/instr_records.cpp:145-207
    // (emit_i_create_local_native_record, emit_i_create_native_record), OTP-29.1.1.
    fn emit_create(
        &mut self,
        target: usize,
        id: ArgVal,
        dst: ArgRegister,
        live: ArgWord,
        args: &[ArgVal],
    ) {
        self.code.emit(|e| {
            e.mov_reg(ARG1, C_P)?;
            load_x_reg_array(e, ARG2)
        });
        self.mov_arg_to_reg(ARG3, id);
        self.emit_vector_args(live, args);
        let live = usize::try_from(live.get()).expect("live register count fits usize");
        self.emit_record_call(target, live, RECORD_UPDATE, RECORD_UPDATE);
        self.emit_raise_if_not_value();
        self.store_operand(dst.into(), ARG1);
    }

    // Port of erts/emulator/beam/jit/arm/instr_records.cpp:155-157,219-221, OTP-29.1.1.
    fn emit_vector_args(&mut self, live: ArgWord, args: &[ArgVal]) {
        self.mov_arg_to_reg(ARG4, live.into());
        self.code.emit(|e| e.mov_const(ARG5, args.len() as u64));
        self.embed_vararg_rodata(args, ARG6);
    }

    /// `emit_enter_runtime<enter>(live); runtime_call<target>(); emit_leave_runtime<leave>(live)`
    // Port of erts/emulator/beam/jit/arm/instr_records.cpp:136-140,159-169, OTP-29.1.1.
    fn emit_record_call(&mut self, target: usize, live: usize, enter: Update, leave: Update) {
        emit_enter_runtime(&mut self.code, live, enter);
        self.fragment_call(target);
        emit_leave_runtime(&mut self.code, live, leave);
    }

    // Port of erts/emulator/beam/jit/arm/instr_records.cpp:171-174, OTP-29.1.1.
    fn emit_raise_if_not_value(&mut self) {
        let next = self.code.new_label();
        self.code.cbnz(ARG1, next);
        self.branch_error();
        self.code.bind(next);
    }
}
