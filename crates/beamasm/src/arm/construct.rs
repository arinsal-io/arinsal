//! Inline list, tuple, and heap allocation emitters.
//! Port of erts/emulator/beam/jit/arm/instr_common.cpp, OTP-29.1.1.

use crate::common::args::{ArgAtom, ArgRegister, ArgSource, ArgWord, ArgXRegister, ArgYRegister};
use crate::common::types::{BeamModuleAssemblerCommon, type_id};
use arinsal_a64::enc::{Cond, Gpr, VecReg};

use super::beam_asm::SUPER_TMP;
use super::raise_frag::{enter_runtime_frame, leave_runtime_frame};
use crate::beam_asm_global::runtime_call;
use crate::{
    ProcessHeader,
    module::{ArgVal, BeamModuleAssembler},
};

const E: Gpr = Gpr::x(20);
const C_P: Gpr = Gpr::x(21);
const HTOP: Gpr = Gpr::x(23);
const XREGS: [Gpr; 6] = [
    Gpr::x(25),
    Gpr::x(26),
    Gpr::x(27),
    Gpr::x(28),
    Gpr::x(15),
    Gpr::x(16),
];
const SCRATCH: [Gpr; 6] = [
    Gpr::x(8),
    Gpr::x(9),
    Gpr::x(10),
    Gpr::x(11),
    Gpr::x(12),
    Gpr::x(13),
];
const TAG_BOXED: u64 = 2;
const RESERVED_WORDS: u32 = arinsal_term::S_RESERVED as u32;
// Port of erts/emulator/beam/jit/arm/instr_common.cpp:137-149 and erl_vm.h:120, OTP-29.1.1.
const MAX_LIVE_X_REGS: u32 = 1027;

impl BeamModuleAssembler {
    /// Builds a cons cell in the young heap and writes its tagged list pointer.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:707-722, OTP-29.1.1
    pub fn emit_put_list(&mut self, head: ArgSource, tail: ArgSource, dst: ArgRegister) {
        let (head_reg, tail_reg) =
            self.load_two_sources(head.into(), SCRATCH[0], tail.into(), SCRATCH[1]);
        let dst = self.pair_destination(dst.into(), SCRATCH[2]);
        self.preserve_cache(&[], |this| {
            this.code.emit(|e| {
                e.stp_post(head_reg, tail_reg, HTOP, 16)?;
                e.sub_imm(dst.reg, HTOP, 15, false)
            });
        });
        self.flush_var(dst)
    }

    /// `put_list` fused with a deallocation: the Y0 operand is read with a post-index `ldr` that
    /// also pops the frame.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:723-773 (emit_put_list_deallocate),
    // OTP-29.1.1.
    pub fn emit_put_list_deallocate(
        &mut self,
        head: ArgSource,
        tail: ArgSource,
        dst: ArgRegister,
        deallocate: ArgWord,
    ) {
        let (head, tail) = (ArgVal::from(head), ArgVal::from(tail));
        let words = deallocate.get() as u32;
        let mut dealloc = i64::from(words) * 8;
        let dst = self.pair_destination(dst.into(), SCRATCH[2]);
        let fits = dealloc > 0 && dealloc < 256;
        let mut regs = None;
        if fits
            && head.is_y_register()
            && !tail.is_y_register()
            && head.r#as::<ArgYRegister>().get() == 0
        {
            self.code
                .emit(|e| e.ldr_post(SCRATCH[0], E, dealloc as i16));
            let tail_reg = self.source_reg_into(tail, SCRATCH[1]);
            regs = Some((SCRATCH[0], tail_reg));
            dealloc = 0;
        } else if fits
            && !head.is_y_register()
            && tail.is_y_register()
            && tail.r#as::<ArgYRegister>().get() == 0
        {
            self.code
                .emit(|e| e.ldr_post(SCRATCH[1], E, dealloc as i16));
            let head_reg = self.source_reg_into(head, SCRATCH[0]);
            regs = Some((head_reg, SCRATCH[1]));
            dealloc = 0;
        }
        let (head_reg, tail_reg) = match regs {
            Some(regs) => regs,
            None => self.load_two_sources(head, SCRATCH[0], tail, SCRATCH[1]),
        };
        self.code.emit(|e| {
            e.stp_post(head_reg, tail_reg, HTOP, 16)?;
            e.sub_imm(dst.reg, HTOP, 15, false)
        });
        self.flush_var(dst);
        if dealloc > 0 {
            self.add(E, E, deallocate.get() * 8);
        }
    }

    /// Builds two cons cells at once, the second one with the first as its tail.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:775-792 (emit_put_list2), OTP-29.1.1.
    pub fn emit_put_list2(
        &mut self,
        head1: ArgSource,
        head2: ArgSource,
        tail: ArgSource,
        dst: ArgRegister,
    ) {
        let (hd1, hd2) = self.load_two_sources(head1.into(), SCRATCH[0], head2.into(), SCRATCH[1]);
        let tl = self.source_reg_into(tail.into(), SCRATCH[2]);
        let dst = self.pair_destination(dst.into(), SCRATCH[3]);
        self.code.emit(|e| {
            e.stp_post(hd1, tl, HTOP, 16)?;
            e.sub_imm(dst.reg, HTOP, 15, false)?;
            e.stp_post(hd2, dst.reg, HTOP, 16)?;
            e.sub_imm(dst.reg, HTOP, 15, false)
        });
        self.flush_var(dst)
    }

    /// Builds a tuple whose elements are supplied in source order.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:794-872 (emit_put_tuple2),
    // OTP-29.1.1. `Arity` is `make_arityval(elements.len())`.
    pub fn emit_put_tuple2(&mut self, dst: ArgRegister, arity: ArgWord, elements: &[ArgVal]) {
        debug_assert_eq!(arity.get() >> 6, elements.len() as u64);
        let mut data = Vec::with_capacity(elements.len() + 1);
        data.push(arity.into());
        data.extend_from_slice(elements);
        let mut value = ArgVal::word(0);
        let (pairs, remainder) = data.as_chunks::<2>();
        for (pair_index, &[first, second]) in pairs.iter().enumerate() {
            if pair_index % 64 == 0 {
                self.check_pending_stubs();
            }
            let (left, right) = if !first.is_register() && first == second {
                if value != first {
                    value = first;
                    self.mov_arg_to_reg(SCRATCH[0], first);
                }
                (SCRATCH[0], SCRATCH[0])
            } else if value == first {
                let second = self.source_reg_into(second, SCRATCH[2]);
                (SCRATCH[0], second)
            } else if value == second {
                let first = self.source_reg_into(first, SCRATCH[1]);
                (first, SCRATCH[0])
            } else {
                self.load_two_sources(first, SCRATCH[1], second, SCRATCH[2])
            };
            self.code.emit(|e| e.stp_post(left, right, HTOP, 16));
        }
        if let [last] = remainder {
            if value == *last {
                self.code.emit(|e| e.str_post(SCRATCH[0], HTOP, 8));
            } else {
                let last = self.source_reg_into(*last, SUPER_TMP);
                self.code.emit(|e| e.str_post(last, HTOP, 8));
            }
        }
        let tag_offset = data.len() as u64 * 8 - TAG_BOXED;
        let ptr = self.pair_destination(dst.into(), SCRATCH[0]);
        self.sub(ptr.reg, HTOP, tag_offset);
        self.flush_var(ptr)
    }

    /// Loads a list head and tail, matching OTP's identical-destination rule.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:274-297, OTP-29.1.1
    pub fn emit_get_list(&mut self, src: ArgRegister, head: ArgRegister, tail: ArgRegister) {
        let list = self.load_source_any(src.into(), SCRATCH[0], &[]);
        self.preserve_cache(&[SCRATCH[0]], |this| {
            this.code.emit(|e| e.and_imm(SCRATCH[0], list, !7));
        });
        let hd = self.pair_destination(head.into(), SCRATCH[1]);
        let tl = self.pair_destination(tail.into(), SCRATCH[2]);
        if hd.reg == tl.reg {
            self.code.emit(|e| e.ldr_uoff(tl.reg, SCRATCH[0], 8));
            self.flush_var(tl)
        } else {
            self.preserve_cache(&[], |this| {
                this.code.emit(|e| e.ldp(hd.reg, tl.reg, SCRATCH[0], 0));
            });
            self.flush_vars(hd, tl)
        }
    }

    /// Loads the head word from a cons cell.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:299-307, OTP-29.1.1
    pub fn emit_get_hd(&mut self, src: ArgRegister, dst: ArgRegister) {
        self.emit_list_field(src, dst, -1)
    }

    /// Loads the tail word from a cons cell.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:309-317, OTP-29.1.1
    pub fn emit_get_tl(&mut self, src: ArgRegister, dst: ArgRegister) {
        self.emit_list_field(src, dst, 7)
    }

    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:299-317, OTP-29.1.1.
    fn emit_list_field(&mut self, src: ArgRegister, dst: ArgRegister, offset: i16) {
        let list = self.load_source_any(src.into(), SCRATCH[0], &[]);
        let out = self.pair_destination(dst.into(), SCRATCH[1]);
        self.code.emit(|e| e.ldur(out.reg, list, offset));
        self.flush_var(out)
    }

    /// Loads an untagged tuple data pointer into ARG1 without clobbering `src`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:351-355 (emit_load_tuple_ptr),
    // OTP-29.1.1.
    pub fn emit_load_tuple_ptr(&mut self, src: ArgSource) {
        let tuple = self.load_source_any(src.into(), SCRATCH[0], &[]);
        // OTP stores the untagged pointer in ARG1 (x0) and keeps the tagged term
        // in the source register. Overwriting X with an untagged pointer corrupts
        // later term uses (e.g. returning State after `inet_exit_port/3`).
        self.preserve_cache(&[Gpr::x(0)], |this| {
            this.code.emit(|e| e.and_imm(Gpr::x(0), tuple, !7));
        })
    }

    /// Loads a tuple word at its byte offset from the tuple header.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:378-389, OTP-29.1.1
    pub fn emit_get_tuple_element(&mut self, _src: ArgSource, element: ArgWord, dst: ArgRegister) {
        let dst = self.pair_destination(dst.into(), SCRATCH[0]);
        self.safe_ldr(dst.reg, Gpr::x(0), element.get());
        self.flush_var(dst)
    }

    /// Loads a tuple word into `other_dst` after moving `other_dst` into `dst`: the fused form of
    /// an element load followed by a swap.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:390-405 (emit_get_tuple_element_swap),
    // OTP-29.1.1.
    pub fn emit_get_tuple_element_swap(
        &mut self,
        _src: ArgSource,
        element: ArgWord,
        dst: ArgRegister,
        other_dst: ArgRegister,
    ) {
        self.move_(other_dst.into(), dst.into());
        let dst = self.pair_destination(other_dst.into(), SCRATCH[0]);
        self.safe_ldr(dst.reg, Gpr::x(0), element.get());
        self.flush_var(dst)
    }

    /// Loads two consecutive tuple words from the untagged tuple pointer in ARG1 with one `ldp`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:408-421 (emit_get_two_tuple_elements),
    // OTP-29.1.1.
    pub fn emit_get_two_tuple_elements(
        &mut self,
        _src: ArgSource,
        element: ArgWord,
        dst1: ArgRegister,
        dst2: ArgRegister,
    ) {
        let first = self.pair_destination(dst1.into(), SCRATCH[0]);
        let second = self.pair_destination(dst2.into(), SCRATCH[1]);
        self.safe_ldp(first.reg, second.reg, Gpr::x(0), element.get() as u32);
        self.flush_vars(first, second)
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1828, OTP-29.1.1 (safe_ldr).
    fn safe_ldr(&mut self, dst: Gpr, base: Gpr, offset: u64) {
        if offset <= 8 * 0xfff {
            self.preserve_cache(&[dst], |this| {
                this.code.emit(|e| e.ldr_uoff(dst, base, offset as u32));
            });
        } else {
            self.add(SUPER_TMP, base, offset);
            self.code.emit(|e| e.ldr_uoff(dst, SUPER_TMP, 0));
        }
    }

    /// Replaces a tuple word at its byte offset for legacy OTP bytecode.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1105-1119 (emit_set_tuple_element),
    // OTP-29.1.1.
    pub fn emit_set_tuple_element(
        &mut self,
        element: ArgSource,
        tuple: ArgRegister,
        offset: ArgWord,
    ) {
        let tuple = self.source_reg_into(tuple.into(), SCRATCH[0]);
        let value = self.source_reg_into(element.into(), SCRATCH[1]);
        let byte_offset = offset.get() as i64 - TAG_BOXED as i64;
        if (-256..256).contains(&byte_offset) {
            self.code.emit(|e| e.stur(value, tuple, byte_offset as i16));
        } else {
            self.add(SUPER_TMP, tuple, byte_offset as u64);
            self.code.emit(|e| e.stur(value, SUPER_TMP, 0));
        }
    }

    /// Copies `count` words from `from` to `to`, advancing both: 32 bytes per `ldp`/`stp` of
    /// `q30`/`q31`, a counted loop above 16 words, then a 16 byte move and a single word.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_copy_words_increment),
    // OTP-29.1.1.
    fn emit_copy_words_increment(&mut self, from: Gpr, to: Gpr, mut count: usize) {
        self.check_pending_stubs();
        let q30 = VecReg(30);
        let q31 = VecReg(31);
        if count <= 16 {
            while count >= 4 {
                self.code.emit(|e| {
                    e.ldp_q_post(q30, q31, from, 32)?;
                    e.stp_q_post(q30, q31, to, 32)
                });
                count -= 4;
            }
        } else {
            let iterations = u64::try_from(count / 4)
                .ok()
                .filter(|iterations| *iterations <= 0xffff)
                .expect("tuple copy too large");
            let copy_next = self.code.new_label();
            self.code.emit(|e| e.mov_const(SUPER_TMP, iterations));
            self.code.bind(copy_next);
            self.code.emit(|e| {
                e.ldp_q_post(q30, q31, from, 32)?;
                e.stp_q_post(q30, q31, to, 32)?;
                e.subs_imm(SUPER_TMP, SUPER_TMP, 1, false)
            });
            self.code.b_cond(Cond::Ne, copy_next);
            count %= 4;
        }
        if count >= 2 {
            self.code.emit(|e| {
                e.ldr_q_post(q30, from, 16)?;
                e.str_q_post(q30, to, 16)
            });
            count -= 2;
        }
        if count == 1 {
            self.code.emit(|e| {
                e.ldr_post(SUPER_TMP, from, 8)?;
                e.str_post(SUPER_TMP, to, 8)
            });
        }
    }

    /// Copies a tuple and applies one-based field updates inline. With the `reuse` hint and a
    /// single update that stores the value already in the field, the source tuple is the result
    /// and nothing is allocated.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:893-998 (emit_update_record),
    // OTP-29.1.1.
    pub fn emit_update_record(
        &mut self,
        hint: ArgAtom,
        tuple_size: ArgWord,
        src: ArgSource,
        dst: ArgRegister,
        update_count: ArgWord,
        updates: &[ArgVal],
    ) {
        let reuse = hint.get() == arinsal_term::Term::atom(arinsal_term::atoms::REUSE).word();
        let size_on_heap = tuple_size.get() as usize + 1;
        debug_assert_eq!(update_count.get() as usize, updates.len());
        debug_assert!(updates.len().is_multiple_of(2));
        debug_assert!(size_on_heap > 2);
        let updates = updates.as_chunks::<2>().0;
        let [tmp1, tmp2, tmp3, ..] = SCRATCH;
        let next = self.code.new_label();

        let destination = self.pair_destination(dst.into(), Gpr::x(0));
        let source = self.source_reg_into(src.into(), Gpr::x(1));
        let untagged_src = Gpr::x(2);
        self.code.emit(|e| e.and_imm(untagged_src, source, !7));

        if reuse && updates.len() == 1 {
            let [index, value] = updates[0];
            self.safe_ldr(tmp1, untagged_src, index.r#as::<ArgWord>().get() * 8);
            self.cmp_arg(tmp1, value);
            if destination.reg != source {
                self.code
                    .emit(|e| e.csel(destination.reg, destination.reg, source, Cond::Ne));
            }
            self.code.b_cond(Cond::Eq, next);
        }

        let mut copy_index = 0usize;
        let mut i = 0;
        while i < updates.len() {
            let [index, next_value] = updates[i];
            let next_index = index.r#as::<ArgWord>().get() as usize;
            debug_assert!(next_index > 0 && next_index >= copy_index);
            let odd_copy = (next_index - copy_index) & 1 == 1;
            self.emit_copy_words_increment(untagged_src, HTOP, (next_index - copy_index) & !1);

            if let Some(&[adjacent_index, adjacent_value]) = updates.get(i + 1)
                && adjacent_index.r#as::<ArgWord>().get() as usize == next_index + 1
            {
                let (first, second) = self.load_two_sources(next_value, tmp1, adjacent_value, tmp2);
                if odd_copy {
                    self.code.emit(|e| {
                        e.ldr_post(tmp3, untagged_src, 24)?;
                        e.stp_post(tmp3, first, HTOP, 16)?;
                        e.str_post(second, HTOP, 8)
                    });
                } else {
                    self.code.emit(|e| {
                        e.add_imm(untagged_src, untagged_src, 16, false)?;
                        e.stp_post(first, second, HTOP, 16)
                    });
                }
                copy_index = next_index + 2;
                i += 2;
                continue;
            }

            let value = self.source_reg_into(next_value, tmp1);
            if odd_copy {
                self.code.emit(|e| {
                    e.ldr_post(tmp2, untagged_src, 16)?;
                    e.stp_post(tmp2, value, HTOP, 16)
                });
            } else {
                self.code.emit(|e| {
                    e.add_imm(untagged_src, untagged_src, 8, false)?;
                    e.str_post(value, HTOP, 8)
                });
            }
            copy_index = next_index + 1;
            i += 1;
        }

        self.emit_copy_words_increment(untagged_src, HTOP, size_on_heap - copy_index);
        let bytes = size_on_heap as u64 * 8;
        self.sub(destination.reg, HTOP, bytes - TAG_BOXED);
        self.code.bind(next);
        self.flush_var(destination)
    }

    /// Updates tuple fields in place when the heap boundary makes mutation safe.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1000-1096
    // (emit_update_record_in_place), OTP-29.1.1.
    pub fn emit_update_record_in_place(
        &mut self,
        tuple_size: ArgWord,
        src: ArgSource,
        dst: ArgRegister,
        update_count: ArgWord,
        updates: &[ArgVal],
    ) {
        let size_on_heap = tuple_size.get() as usize + 1;
        debug_assert_eq!(update_count.get() as usize, updates.len());
        debug_assert!(updates.len().is_multiple_of(2));
        debug_assert!(size_on_heap > 2);
        let updates = updates.as_chunks::<2>().0;
        let destination = self.pair_destination(dst.into(), Gpr::x(0));
        let src = self.source_reg_into(src.into(), Gpr::x(1));
        let untagged_src = Gpr::x(2);
        self.code.emit(|e| e.and_imm(untagged_src, src, !7));

        let mut all_safe = true;
        let mut maybe_immediate = None;
        for &[_, value] in updates {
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
        if !all_safe {
            let update = self.code.new_label();
            if let Some(value) = maybe_immediate {
                let value = self.source_reg_into(value, Gpr::x(4));
                self.code.tbnz(value, 0, update);
            }
            self.code.emit(|e| {
                e.ldr_uoff(
                    Gpr::x(3),
                    C_P,
                    std::mem::offset_of!(ProcessHeader, high_water) as u32,
                )?;
                e.cmp_reg(untagged_src, HTOP, arinsal_a64::enc::Shift::Lsl, 0)?;
                e.ccmp_reg(untagged_src, Gpr::x(3), 0, Cond::Cc)
            });
            self.code.b_cond(Cond::Cs, update);
            self.emit_copy_words_increment(untagged_src, HTOP, size_on_heap);
            self.sub(untagged_src, HTOP, size_on_heap as u64 * 8);
            self.code.bind(update);
        }

        let [tmp1, tmp2, ..] = SCRATCH;
        let mut i = 0;
        while i < updates.len() {
            let [index, value] = updates[i];
            let index = index.r#as::<ArgWord>().get();
            let offset = index * 8;
            if let Some(&[adjacent_index, adjacent_value]) = updates.get(i + 1)
                && adjacent_index.r#as::<ArgWord>().get() == index + 1
            {
                let (first, second) = self.load_two_sources(value, tmp1, adjacent_value, tmp2);
                self.safe_stp(first, second, untagged_src, offset as u32);
                i += 2;
                continue;
            }
            let value = self.source_reg_into(value, tmp1);
            self.safe_str(value, untagged_src, offset);
            i += 1;
        }
        self.code
            .emit(|e| e.add_imm(destination.reg, untagged_src, TAG_BOXED as u16, false));
        self.flush_var(destination)
    }

    /// `os:perf_counter/0` as an instruction: calls the performance counter `clock` directly
    /// and tags its value, boxing it as a one-digit bignum when it is not a small.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3126-3164 (emit_i_perf_counter),
    // OTP-29.1.1.
    pub fn emit_i_perf_counter(&mut self) {
        let clock = arinsal_erts_process::sys_time::perf_counter_callback();
        let next = self.code.new_label();
        let small = self.code.new_label();
        enter_runtime_frame(&mut self.code);
        self.code
            .emit(|e| runtime_call(e, crate::rt::addr(clock as *const ())));
        leave_runtime_frame(&mut self.code);
        self.code.emit(|e| {
            // A small has SMALL_BITS (60) bits: the top five bits must all be equal.
            e.asr_imm(SCRATCH[0], Gpr::x(0), 59)?;
            e.add_imm(SCRATCH[0], SCRATCH[0], 1, false)?;
            e.cmp_imm(SCRATCH[0], 1, false)
        });
        self.code.b_cond(Cond::Ls, small);
        // XREG0 is callee-saved, so the raw counter survives the collection that keeps no
        // X register live.
        self.code.emit(|e| e.mov_reg(XREGS[0], Gpr::x(0)));
        // ERTS_MAX_UINT64_HEAP_SIZE: a header and one digit.
        self.emit_gc_test(ArgWord::new(0), ArgWord::new(2), ArgWord::new(0));
        self.code.emit(|e| {
            // make_pos_bignum_header(1)
            e.mov_const(SCRATCH[0], (1 << 6) | 0x08)?;
            e.stp_post(SCRATCH[0], XREGS[0], HTOP, 16)?;
            e.sub_imm(XREGS[0], HTOP, 16 - TAG_BOXED as u16, false)
        });
        self.code.b(next);
        self.code.bind(small);
        self.code.emit(|e| {
            e.lsl_imm(Gpr::x(0), Gpr::x(0), 4)?;
            e.orr_imm(XREGS[0], Gpr::x(0), 0xf)
        });
        self.code.bind(next);
    }

    /// Checks available heap space and calls `garbage_collect` on the slow path.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:231-234 (emit_test_heap),
    // OTP-29.1.1.
    pub fn emit_test_heap(&mut self, nh: ArgWord, live: ArgWord) {
        self.emit_gc_test(ArgWord::new(0), nh, live)
    }

    /// Checks heap space, allocates heap words inline, and reserves stack words.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:206-218 (emit_allocate_heap),
    // OTP-29.1.1.
    pub fn emit_allocate_heap(&mut self, need_stack: ArgWord, need_heap: ArgWord, live: ArgWord) {
        let stack_words = need_stack.get();
        debug_assert!(stack_words <= 1024);
        self.emit_gc_test(need_stack, need_heap, live);
        if stack_words != 0 {
            self.sub(E, E, stack_words * 8);
        }
    }

    /// `emit_gc_test(Stack, Heap, Live)`: calls `garbage_collect` unless `Stack + Heap` words
    /// (and `S_RESERVED`) fit between `HTOP` and `E`.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:137, OTP-29.1.1.
    pub(crate) fn emit_gc_test(
        &mut self,
        stack_words: ArgWord,
        heap_words: ArgWord,
        live: ArgWord,
    ) {
        let bytes = (stack_words.get() + heap_words.get() + u64::from(RESERVED_WORDS)) * 8;
        let done = self.code.new_label();
        // ARG3 = HTOP + bytes needed; ARG4 = live (instr_common.cpp:150-157, emit_gc_test).
        self.add(Gpr::x(2), HTOP, bytes);
        self.code
            .emit(|e| e.cmp_reg(Gpr::x(2), E, arinsal_a64::enc::Shift::Lsl, 0));
        self.code.b_cond(Cond::Ls, done);
        self.code.emit(|e| e.mov_const(Gpr::x(3), live.get()));
        self.gc_fragment_call();
        self.code.bind(done);
    }

    /// Checks heap space and updates the preserved register if the collector moves its term.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:90-135, OTP-29.1.1.
    pub(super) fn emit_gc_test_preserve(
        &mut self,
        need: ArgWord,
        live: ArgWord,
        preserve: ArgSource,
        preserve_reg: Gpr,
    ) {
        const ARG3: Gpr = Gpr::x(2);
        const ARG4: Gpr = Gpr::x(3);
        let after_gc_check = self.code.new_label();
        let bytes = (need.get() + u64::from(RESERVED_WORDS)) * 8;
        self.add(ARG3, HTOP, bytes);
        self.code
            .emit(|e| e.cmp_reg(ARG3, E, arinsal_a64::enc::Shift::Lsl, 0));
        self.code.b_cond(Cond::Ls, after_gc_check);

        let live = live.get();
        let preserve = ArgVal::from(preserve);
        debug_assert!(live < u64::from(MAX_LIVE_X_REGS));
        // A preserved term that is not live is parked in `X[live]` so the collector moves it.
        if preserve.is_x_register() && u64::from(preserve.r#as::<ArgXRegister>().get()) >= live {
            let parked = ArgXRegister::new(live as u32).into();
            self.mov_reg_to_arg(parked, preserve_reg);
            self.mov_value(ARG4, live + 1);
            self.gc_fragment_call();
            self.mov_arg_to_reg(preserve_reg, parked);
        } else {
            self.mov_value(ARG4, live);
            self.gc_fragment_call();
            self.mov_arg_to_reg(preserve_reg, preserve);
        }
        self.code.bind(after_gc_check);
    }

    pub(super) fn emit_stack_check(&mut self, stack_words: u32, live: u32) {
        self.emit_gc_test(
            ArgWord::new(u64::from(stack_words)),
            ArgWord::new(0),
            ArgWord::new(u64::from(live)),
        )
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:1784, OTP-29.1.1 (safe_str).
    fn safe_str(&mut self, src: Gpr, base: Gpr, offset: u64) {
        if offset <= 8 * 0xfff {
            self.code.emit(|e| e.str_uoff(src, base, offset as u32));
        } else {
            self.add(SUPER_TMP, base, offset);
            self.code.emit(|e| e.str_uoff(src, SUPER_TMP, 0));
        }
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:738, OTP-29.1.1 (sub).
    fn sub(&mut self, dst: Gpr, mut base: Gpr, bytes: u64) {
        if bytes == 0 {
            if dst != base {
                self.code.emit(|e| e.mov_reg(dst, base));
            }
        } else if bytes < (1 << 24) {
            let low = (bytes & 0xfff) as u16;
            let high = (bytes >> 12) as u16;
            if low != 0 {
                self.code.emit(|e| e.sub_imm(dst, base, low, false));
                base = dst;
            }
            if high != 0 {
                self.code.emit(|e| e.sub_imm(dst, base, high, true));
            }
        } else {
            self.code.emit(|e| {
                e.mov_const(SUPER_TMP, bytes)?;
                e.sub_reg(dst, base, SUPER_TMP, arinsal_a64::enc::Shift::Lsl, 0)
            });
        }
    }
}
