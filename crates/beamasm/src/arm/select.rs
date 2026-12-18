//! Inline BeamAsm select instructions and indexed branch tables.
// Port of erts/emulator/beam/jit/arm/instr_select.cpp, OTP-29.1.1.

use crate::common::args::{ArgImmed, ArgLabel, ArgRegister, ArgSource, ArgWord, Type};
use arinsal_a64::{
    buf::Label,
    enc::{Cond, Gpr, Shift},
};

use crate::module::{ArgVal, BeamModuleAssembler};
use crate::types::{BeamModuleAssemblerCommon, type_id};

const TMP0: Gpr = Gpr::x(8);
const TMP1: Gpr = Gpr::x(9);
const TMP2: Gpr = Gpr::x(10);
const TMP6: Gpr = Gpr::x(13);
const ARG1: Gpr = Gpr::x(0);
const SMALL_TAG: u64 = 0x0f;
const SMALL_MASK: u64 = 0x0f;
const SMALL_SHIFT: u8 = 4;

impl BeamModuleAssembler {
    fn constant_value(&self, value: ArgVal) -> Option<u64> {
        match value {
            ArgVal {
                ty: Type::Immediate,
                ..
            } => Some(value.r#as::<ArgImmed>().get()),
            ArgVal { ty: Type::Word, .. } => Some(value.r#as::<ArgWord>().get()),
            ArgVal {
                ty: Type::Literal,
                val: index,
            } => Some(self.beamfile_get_literal(index as i64)),
            _ => None,
        }
    }

    fn is_nil(&self, value: ArgVal) -> bool {
        self.constant_value(value)
            .is_some_and(|word| matches!(word, 0 | 0x3b))
    }

    fn select_values(&self, values: &[ArgVal]) -> Vec<u64> {
        values
            .iter()
            .map(|&value| self.constant_value(value).unwrap_or(0))
            .collect()
    }

    fn branch_cond(&mut self, cond: Cond, label: ArgLabel) {
        let target = self.resolve_beam_label(label);
        self.code.b_cond(cond, target);
    }

    fn branch_fail(&mut self, fail: ArgVal, fallthrough: Label) {
        match fail {
            ArgVal {
                ty: Type::Label,
                val: id,
            } => {
                let target = self.resolve_beam_label(ArgLabel::new(id as u32));
                self.code.b(target);
            }
            _ => {
                if self.is_nil(fail) {
                    self.code.b(fallthrough);
                } else {
                    unreachable!("select fail must be label or nil")
                }
            }
        }
    }

    fn validate_pairs(size: usize, args: &[ArgVal]) -> usize {
        debug_assert!(
            size.is_multiple_of(2) && size == args.len(),
            "select size does not match pair table"
        );
        size / 2
    }

    /// Emits BeamAsm's linear search, including its contiguous run and two-way shortcuts.
    // Port of erts/emulator/beam/jit/arm/instr_select.cpp:283-336 (emit_i_select_val_lins),
    // OTP-29.1.1.
    pub fn emit_i_select_val_lins(
        &mut self,
        src: ArgSource,
        fail: ArgVal,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        let src: ArgVal = src.into();
        let size = usize::try_from(size.get()).expect("select size fits usize");
        let count = Self::validate_pairs(size, args);
        debug_assert!(count < 128, "linear select has 128 or more values");
        // With a nil fail the search falls through; `next` follows the search so the tag
        // test of the untagged form can skip it.
        let (fail_label, next) = match fail {
            ArgVal {
                ty: Type::Label,
                val: id,
            } => {
                let label = self.resolve_beam_label(ArgLabel::new(id as u32));
                (Some(label), label)
            }
            _ => {
                let label = self.code.new_label();
                self.branch_fail_check(fail);
                (None, label)
            }
        };
        let reg = self.source_reg_into(src, ARG1);
        let (base, shift) = plan_untag(&self.select_values(&args[..count]));
        if base == 0 && shift == 0 {
            self.emit_linear_search(reg, fail_label, args);
        } else {
            let untagged =
                self.emit_select_untag(reg, src, &args[..count], args, next, base, shift);
            self.emit_linear_search(ARG1, fail_label, &untagged);
        }
        if fail_label.is_none() {
            self.code.bind(next);
        }
    }

    fn branch_fail_check(&self, fail: ArgVal) {
        debug_assert!(self.is_nil(fail), "select fail must be label or nil");
    }

    /// Emits the type test and rebasing of `emit_select_untag` and returns the rewritten
    /// value and label vector (values sorted again when a base is applied).
    // Port of erts/emulator/beam/jit/arm/instr_select.cpp (emit_select_untag), OTP-29.1.1
    #[allow(clippy::too_many_arguments)]
    fn emit_select_untag(
        &mut self,
        comparand: Gpr,
        src: ArgVal,
        values: &[ArgVal],
        args: &[ArgVal],
        fail: Label,
        base: u64,
        shift: u32,
    ) -> Vec<ArgVal> {
        let count = values.len();
        let first = self.select_values(values)[0];
        let (mask, tag) = if first & 0xf == 0xf {
            (0xfu64, 0xfu16)
        } else {
            (0x3f, 0xb)
        };
        // The compiler's type for the source can prove the tag already.
        let known = if tag == 0xf {
            self.always_small(src)
        } else {
            self.exact_type(src, type_id::ATOM)
        };
        if !known {
            self.code.emit(|e| e.and_imm(TMP1, comparand, mask));
            self.code.emit(|e| e.cmp_imm(TMP1, tag, false));
            self.code.b_cond(Cond::Ne, fail);
        }
        let mut comparand = comparand;
        let mut base = base;
        if shift != 0 {
            self.code.emit(|e| e.lsr_imm(ARG1, comparand, shift as u8));
            base >>= shift;
            comparand = ARG1;
        }
        let raw = self.select_values(values);
        let mut entries: Vec<(u64, ArgVal)> = (0..count)
            .map(|i| ((raw[i] >> shift).wrapping_sub(base), args[i + count]))
            .collect();
        if base != 0 {
            self.sub_signed(ARG1, comparand, base as i64);
            // The order changes after rebasing: values below the base wrap to large words.
            entries.sort_by_key(|(value, _)| *value);
        }
        let mut result = Vec::with_capacity(count * 2);
        result.extend(entries.iter().map(|(value, _)| ArgVal::word(*value)));
        result.extend(entries.iter().map(|(_, label)| *label));
        result
    }

    /// Linear search over `args` (values then labels). `fail` is the branch after the
    /// last test; `None` falls through.
    // Port of erts/emulator/beam/jit/arm/instr_select.cpp (emit_linear_search), OTP-29.1.1
    fn emit_linear_search(&mut self, reg: Gpr, fail: Option<Label>, args: &[ArgVal]) {
        // Port of erts/emulator/beam/jit/arm/instr_select.cpp:199-205 (emit_linear_search),
        // OTP-29.1.1: keep the branch stubs in range before emitting the search.
        self.check_pending_stubs();
        let count = args.len() / 2;
        let mut i = 0;
        while i < count {
            let value = args[i];
            let target = args[i + count];
            let target_label = target.r#as::<ArgLabel>();
            let mut end = i + 1;
            while end < count && args[end + count] == target {
                end += 1;
            }
            let mut run = 1_u16;
            for &next in args.iter().take(end - i).skip(i + 1) {
                if !value.is_word()
                    || value.r#as::<ArgWord>().get().wrapping_add(u64::from(run))
                        != next.r#as::<ArgWord>().get()
                {
                    break;
                }
                run += 1;
            }
            if run > 2 {
                let first = value.r#as::<ArgWord>().get();
                if first == 0 {
                    self.code.emit(|e| e.cmp_imm(reg, run, false));
                } else {
                    self.sub_signed(TMP6, reg, first as i64);
                    self.code.emit(|e| e.cmp_imm(TMP6, run, false));
                }
                self.branch_cond(Cond::Cc, target_label);
                i += usize::from(run);
            } else if end - i >= 2 {
                self.emit_two_way(reg, value, args[i + 1], target_label);
                i += 2;
            } else {
                self.cmp_arg(reg, value);
                self.branch_cond(Cond::Eq, target_label);
                i += 1;
            }
        }
        if let Some(fail) = fail {
            self.code.b(fail);
            // Port of erts/emulator/beam/jit/arm/instr_select.cpp:254
            // (mark_unreachable_check_pending_stubs), OTP-29.1.1.
            self.code.mark_unreachable();
            self.check_pending_stubs();
        }
    }

    fn emit_two_way(&mut self, reg: Gpr, first: ArgVal, second: ArgVal, target: ArgLabel) {
        // Port of erts/emulator/beam/jit/arm/instr_select.cpp:533-582, OTP-29.1.1
        let x = self
            .constant_value(first)
            .expect("two-value select needs constants");
        let y = self
            .constant_value(second)
            .expect("two-value select needs constants");
        let diff = x ^ y;
        if x.wrapping_add(1) == y {
            if x == 0 {
                self.code.emit(|e| e.cmp_imm(reg, 2, false));
            } else {
                self.sub_signed(TMP6, reg, x as i64);
                self.code.emit(|e| e.cmp_imm(TMP6, 2, false));
            }
            self.branch_cond(Cond::Cc, target)
        } else if diff.is_power_of_two() {
            self.code.emit(|e| e.orr_imm(TMP6, reg, diff));
            self.cmp_arg(TMP6, ArgWord::new(x | y).into());
            self.branch_cond(Cond::Eq, target)
        } else {
            if x < 32 {
                self.cmp_signed(reg, y as i64);
                self.code.emit(|e| e.ccmp_imm(reg, x as u8, 4, Cond::Ne));
            } else if y.wrapping_neg() < 32 {
                self.cmp_signed(reg, x as i64);
                self.code
                    .emit(|e| e.ccmn_imm(reg, y.wrapping_neg() as u8, 4, Cond::Ne));
            } else {
                self.cmp_signed(reg, x as i64);
                self.code.emit(|e| e.mov_const(TMP6, y));
                self.code.emit(|e| e.ccmp_reg(reg, TMP6, 4, Cond::Ne));
            }
            self.branch_cond(Cond::Eq, target)
        }
    }

    /// Emits the binary search tree, switching to linear search at ten entries.
    // Port of erts/emulator/beam/jit/arm/instr_select.cpp (emit_i_select_val_bins,
    // emit_binsearch_nodes), OTP-29.1.1
    pub fn emit_i_select_val_bins(
        &mut self,
        src: ArgSource,
        fail: ArgVal,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        let src: ArgVal = src.into();
        let size = usize::try_from(size.get()).expect("select size fits usize");
        let count = Self::validate_pairs(size, args);
        if count == 0 {
            let done = self.code.new_label();
            self.branch_fail(fail, done);
            self.code.bind(done);
            return;
        }
        let reg = self.source_reg_into(src, ARG1);
        let fail_label = self.fail_label(fail);
        let (base, shift) = plan_untag(&self.select_values(&args[..count]));
        if base == 0 && shift == 0 {
            self.binsearch(reg, 0, count, args, fail_label);
        } else {
            let untagged =
                self.emit_select_untag(reg, src, &args[..count], args, fail_label, base, shift);
            self.binsearch(ARG1, 0, count, &untagged, fail_label);
        }
        if self.is_nil(fail) {
            self.code.bind(fail_label);
        }
    }

    fn fail_label(&mut self, fail: ArgVal) -> Label {
        match fail {
            ArgVal {
                ty: Type::Label,
                val: id,
            } => self.resolve_beam_label(ArgLabel::new(id as u32)),
            _ if self.is_nil(fail) => self.code.new_label(),
            _ => unreachable!("select fail must be label or nil"),
        }
    }

    fn binsearch(&mut self, reg: Gpr, left: usize, right: usize, args: &[ArgVal], fail: Label) {
        // Port of erts/emulator/beam/jit/arm/instr_select.cpp (emit_binsearch_nodes), OTP-29.1.1
        let count = args.len() / 2;
        let remaining = right - left;
        if remaining <= 10 {
            // The leaf is a linear search with the run and two-way shortcuts.
            let mut shrunk = Vec::with_capacity(remaining * 2);
            shrunk.extend_from_slice(&args[left..right]);
            shrunk.extend_from_slice(&args[left + count..right + count]);
            return self.emit_linear_search(reg, Some(fail), &shrunk);
        }
        // Port of erts/emulator/beam/jit/arm/instr_select.cpp:386-425 (emit_binsearch_nodes),
        // OTP-29.1.1: flush veneers before emitting another subtree's branches.
        self.check_pending_stubs();
        let mid = (left + right - 1) / 2;
        self.cmp_arg(reg, args[mid]);
        self.branch_cond(Cond::Eq, args[mid + count].r#as());
        let right_tree = self.code.new_label();
        self.code.b_cond(Cond::Cs, right_tree);
        self.binsearch(reg, left, mid, args, fail);
        self.code.bind(right_tree);
        self.binsearch(reg, mid + 1, right, args, fail)
    }

    /// Emits tuple validation followed by the sorted arity search.
    // Port of erts/emulator/beam/jit/arm/instr_select.cpp:258-281
    // (emit_i_select_tuple_arity), OTP-29.1.1.
    pub fn emit_i_select_tuple_arity(
        &mut self,
        src: ArgRegister,
        fail: ArgLabel,
        size: ArgWord,
        args: &[ArgVal],
    ) {
        let src: ArgVal = src.into();
        let size = usize::try_from(size.get()).expect("select size fits usize");
        let count = Self::validate_pairs(size, args);
        let reg = self.load_source_any(src, TMP0, &[]);
        let fail = self.resolve_beam_label(fail);
        self.emit_is_boxed_arg(fail, src, reg);
        self.code.emit(|e| e.ldur(TMP0, reg, -2));
        if self.masked_types(src, type_id::MAYBE_BOXED) != type_id::TUPLE {
            self.code.emit(|e| e.tst_imm(TMP0, 0x3f));
            self.code.b_cond(Cond::Ne, fail);
        }
        self.binsearch(TMP0, 0, count, args, fail);
    }

    /// Emits a table indexed by an untagged small integer with a nonzero base.
    // Port of erts/emulator/beam/jit/arm/instr_select.cpp:448-518, OTP-29.1.1
    pub fn emit_i_jump_on_val(
        &mut self,
        src: ArgSource,
        fail: ArgVal,
        base: ArgWord,
        size: ArgWord,
        targets: &[ArgVal],
    ) {
        let src: ArgVal = src.into();
        let base = base.get();
        debug_assert_eq!(size.get(), targets.len() as u64);
        let size = targets.len();
        let reg = self.source_reg_into(src, TMP0);
        let fallthrough = self.is_nil(fail);
        let fail = self.fail_label(fail);
        if !self.always_small(src) {
            self.code.emit(|e| {
                e.and_imm(TMP2, reg, SMALL_MASK)?;
                e.cmp_imm(TMP2, SMALL_TAG as u16, false)
            });
            self.code.b_cond(Cond::Ne, fail);
        }
        self.code.emit(|e| e.asr_imm(TMP0, reg, SMALL_SHIFT));
        if (1..=4095).contains(&base) {
            self.code
                .emit(|e| e.sub_imm(TMP0, TMP0, base as u16, false));
        } else if base != 0 {
            self.code.emit(|e| {
                e.mov_const(TMP2, base)?;
                e.sub_reg(TMP0, TMP0, TMP2, Shift::Lsl, 0)
            });
        }
        self.cmp_signed(TMP0, size as i64);
        self.code.b_cond(Cond::Cs, fail);
        let data = (size <= 6).then(|| self.code.new_label());
        if let Some(data) = data {
            self.code.adr(TMP1, data);
        } else {
            self.embed_vararg_rodata(targets, TMP1);
        }
        self.code.emit(|e| {
            e.ldr_regoff(TMP2, TMP1, TMP0, 3)?;
            e.br(TMP2)
        });
        self.mark_unreachable_check_pending_stubs();
        if let Some(data) = data {
            self.code.bind(data);
            self.emit_jump_table_data(targets);
        }
        if fallthrough {
            self.code.bind(fail);
        }
    }

    // Port of erts/emulator/beam/jit/arm/instr_select.cpp:507-515, OTP-29.1.1.
    fn emit_jump_table_data(&mut self, targets: &[ArgVal]) {
        for target in targets {
            let label = self.resolve_beam_label(target.r#as());
            let site = self.code.offset();
            self.code.data_u64(0);
            self.code_label_patches.push((site, label));
        }
    }
}

/// `isInt13`: fits the 12-bit immediate of `cmp` or, negated, of `cmn`.
fn is_int13(value: u64) -> bool {
    value < 4096 || (value as i64).wrapping_neg() as u64 <= 4095
}

/// Finds the base and shift that let the most comparisons use immediate operands, or
/// `(0, 0)` when untagging does not pay off.
// Port of erts/emulator/beam/jit/arm/instr_select.cpp (plan_untag), OTP-29.1.1
fn plan_untag(values: &[u64]) -> (u64, u32) {
    let count = values.len();
    if count == 0 {
        return (0, 0);
    }
    let shift = if values[0] & 0xf == 0xf {
        4
    } else if values[0] & 0x3f == 0xb {
        6
    } else {
        return (0, 0);
    };
    let tag_ok = |v: u64| {
        if shift == 4 {
            v & 0xf == 0xf
        } else {
            v & 0x3f == 0xb
        }
    };
    if !values.iter().all(|v| tag_ok(*v)) {
        return (0, 0);
    }
    let (mut left, mut right) = (0usize, 0usize);
    let (mut best_left, mut best_right) = (0usize, 0usize);
    while right < count {
        let distance = right - left;
        let left_value = values[left] >> shift;
        let mid_value = values[left + distance / 2] >> shift;
        let right_value = values[right] >> shift;
        if is_int13(left_value.wrapping_sub(mid_value))
            && is_int13(right_value.wrapping_sub(mid_value))
        {
            if distance > best_right - best_left {
                best_right = right;
                best_left = left;
            }
            right += 1;
        } else {
            left += 1;
        }
    }
    let distance = best_right - best_left;
    // A short run does not pay for the untagging.
    if distance <= 6 {
        return (0, 0);
    }
    if is_int13(values[best_left]) && is_int13(values[best_right]) {
        return (0, 0);
    }
    if is_int13(values[best_left] >> shift) && is_int13(values[best_right] >> shift) {
        return (0, shift);
    }
    (values[best_left + distance / 2], shift)
}
