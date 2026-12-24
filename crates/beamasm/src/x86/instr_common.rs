//! Port of erts/emulator/beam/jit/x86/instr_common.cpp, OTP-29.1.1.

mod compare;
mod compare_shared;
mod exceptions;
mod heap;
mod lists_tuples;
mod moves;
mod type_tests;
mod update_record;
mod yield_exit;

use super::beam_asm;
use super::beam_asm_global;
use super::rt;
use crate::common::args::{ArgLabel, ArgVal};
use crate::x86::beam_asm::register::{ARG1, ARG2, ARG3, C_P, HTOP, RET, RETB};
use crate::x86::beam_asm::{TAG_PRIMARY_BOXED, Update, get_arg_ref, tmp_mem_q};
use crate::x86::beam_asm_module::{BeamModuleAssembler, arg_word};
use crate::x86::rt::{addr, erts_pd_hash_get, erts_pd_hash_get_with_hx, perf_counter_address};
use arinsal_x64::enc;
use arinsal_x64::enc::{CondCode, Mem, qword_ptr};

const NIL: i64 = 0x3b;
const TAG_IMMED1_MASK: i64 = 0x0f;
const TAG_IMMED1_SMALL: i64 = 0x0f;
const TAG_IMMED2_MASK: i64 = 0x3f;
const TAG_IMMED2_ATOM: i64 = 0x0b;
const TAG_HEADER_MASK: i64 = 0x3f;
const TAG_HEADER_POS_BIG: i64 = 0x08;
const TAG_HEADER_FLOAT: i64 = 0x58;
const TAG_HEADER_HEAP_BITS: i64 = 0x20;
const BITSTRING_TAG_MASK: i64 = 0x3b;
const BIG_TAG_MASK: i64 = 0x3b;
const FUN_SUBTAG: i64 = 0x14;
const HEADER_SUB_BITS: i64 = 0x124;
const HEADER_ARITY_OFFS: i64 = 6;
const FUN_HEADER_ARITY_OFFS: i64 = HEADER_ARITY_OFFS + 2;
const TAG_HEADER_FLONUM: i64 = 0x58;
const TAG_IMMED1_SIZE: i64 = 4;
const ERTS_MAX_UINT64_HEAP_SIZE: u64 = 2;
const POS_BIGNUM_HEADER_ONE_DIGIT: i64 = (1 << HEADER_ARITY_OFFS) | TAG_HEADER_POS_BIG;

fn arg_ref(arg: ArgVal, size: u8) -> Mem {
    get_arg_ref(arg, size)
}

impl BeamModuleAssembler {
    /// `jump Fail`.
    // Port of erts/emulator/beam/jit/x86/instr_common.cpp:1140-1142 (emit_jump), OTP-29.1.1.
    pub fn emit_jump(&mut self, fail: ArgLabel) {
        let label = self.resolve_beam_label(fail);
        self.asm.jmp(label);
    }
}

impl BeamModuleAssembler {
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
