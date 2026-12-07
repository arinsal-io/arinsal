//! `BeamOpArg`, `BeamOp` and the `BeamOpAllocator` of erts/emulator/beam/beam_file.h, and the code
//! reader of beam_file.c (`beamcodereader_read_next`, `beamcodereader_next`,
//! `synthesize_func_end`), OTP-29.1.1.
//!
//! The reader works on the bytes of the Code chunk, as erts does (`beamreader_read_tagged`).

use crate::beam_file::{BeamReader, Tagged};
use crate::erts_tables::{
    GEN_OPC, GENOP_INT_FUNC_END_2, GENOP_INT_FUNC_START_5, MAX_GENERIC_OPCODE,
};
use crate::erts_tables::{GENOP_FUNC_INFO_3, GENOP_INT_CODE_END_0, GENOP_LABEL_1, GENOP_LINE_1};
use arinsal_beam::{BeamFile, beamfile_add_literal};

#[allow(unsafe_code)]
mod raw;
pub(crate) use raw::{BeamOpAllocator, OpId};

/// `ERTS_BEAM_MAX_OPARGS`: the arguments `def_args` holds without a separate allocation.
pub(crate) const ERTS_BEAM_MAX_OPARGS: usize = 8;

// The `TAG_*` of beam_opcodes.h: the compiler's operand types, then the loader's.
/// Unsigned immediate (`TAG_u`).
pub const TAG_U: u8 = 0;
/// Small signed immediate (`TAG_i`).
pub const TAG_I: u8 = 1;
/// Atom (`TAG_a`).
pub const TAG_A: u8 = 2;
/// X register (`TAG_x`).
pub const TAG_X: u8 = 3;
/// Y register (`TAG_y`).
pub const TAG_Y: u8 = 4;
/// Non-zero label (`TAG_f`).
pub const TAG_F: u8 = 5;
/// Character / header tag (`TAG_h`).
pub const TAG_H: u8 = 6;
/// Extended tag (`TAG_z`).
pub const TAG_Z: u8 = 7;
/// Nil (`TAG_n`).
pub const TAG_N: u8 = 8;
/// Zero label (`TAG_p`).
pub const TAG_P: u8 = 9;
/// Register x(0) shorthand (`TAG_r`).
pub const TAG_R: u8 = 10;
/// Tuple arity header (`TAG_v`).
pub const TAG_V: u8 = 11;
/// Float register (`TAG_l`).
pub const TAG_L: u8 = 12;
/// Literal table index (`TAG_q`).
pub const TAG_Q: u8 = 13;
/// Overflow tag (`TAG_o`).
pub const TAG_O: u8 = 14;

/// `tag_to_letter[]` of beam_opcodes.c.
pub const TAG_TO_LETTER: [char; 15] = [
    'u', 'i', 'a', 'x', 'y', 'f', 'h', 'z', 'n', 'p', 'r', 'v', 'l', 'q', 'o',
];

/// `NIL` as an operand value (`TAG_n` carries it).
const NIL: u64 = 0;

/// `MAX_REG`: the number of X and Y registers.
pub const MAX_REG: u64 = 1024;
/// `REG_MASK` is below `1 << 10`: the type table index of a typed register is stored above it.
pub const REG_TYPE_SHIFT: u32 = 10;

/// `BeamOpArg`: an operand with its tag. An atom operand holds its global atom index, as erts
/// holds the atom term.
// Port of erts/emulator/beam/beam_file.h:254-258 (BeamOpArg), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BeamOpArg {
    /// `TAG_xyz`.
    pub ty: u8,
    /// Operand value (for `TAG_X`/`TAG_Y`, `reg_index | (type_index << REG_TYPE_SHIFT)`).
    pub val: u64,
}

impl BeamOpArg {
    /// Constructs a tagged operand.
    #[inline(always)]
    pub const fn new(ty: u8, val: u64) -> Self {
        Self { ty, val }
    }

    /// Register index of a `TAG_X`/`TAG_Y` operand (`val & REG_MASK`).
    #[inline(always)]
    pub const fn reg_index(self) -> u32 {
        (self.val & (MAX_REG - 1)) as u32
    }

    /// Type-table index packed into a `TAG_X`/`TAG_Y` operand (`val >> REG_TYPE_SHIFT`).
    #[inline(always)]
    pub const fn reg_type(self) -> u32 {
        (self.val >> REG_TYPE_SHIFT) as u32
    }
}

/// `BeamOp`.
// Port of erts/emulator/beam/beam_file.h:260-274 (BeamOp), OTP-29.1.1.
#[derive(Clone, Debug)]
pub(crate) struct BeamOp {
    /// Opcode: the number of a generic instruction (`genop_*`).
    pub op: i32,
    /// Next operation in the chain (or freelist).
    pub next: Option<OpId>,
    /// Number of arguments.
    pub arity: usize,
    /// The separately allocated arguments when more than `ERTS_BEAM_MAX_OPARGS` (`a` pointing
    /// away from `def_args`).
    spilled: Option<Box<[BeamOpArg]>>,
    /// Default buffer for arguments.
    def_args: [BeamOpArg; ERTS_BEAM_MAX_OPARGS],
}

impl BeamOp {
    /// `a[0..arity]`.
    #[inline(always)]
    pub(crate) fn args(&self) -> &[BeamOpArg] {
        match &self.spilled {
            None => &self.def_args[..self.arity],
            Some(args) => &args[..self.arity],
        }
    }

    /// `a[index]`.
    #[inline(always)]
    pub(crate) fn a(&self, index: usize) -> BeamOpArg {
        match &self.spilled {
            None => self.def_args[index],
            Some(args) => args[index],
        }
    }

    /// `a[index] = value`.
    #[inline(always)]
    pub(crate) fn set_a(&mut self, index: usize, value: BeamOpArg) {
        match &mut self.spilled {
            None => self.def_args[index] = value,
            Some(args) => args[index] = value,
        }
    }

    /// `op->a == op->def_args`.
    #[inline(always)]
    pub(crate) fn uses_def_args(&self) -> bool {
        self.spilled.is_none()
    }

    /// Gives the operation room for `arity` arguments in a separate allocation, keeping the
    /// first `keep` ones (`erts_alloc` + `sys_memcpy` of beamcodereader_read_next and the
    /// `store_rest_args` step of the transform engine).
    #[cold]
    #[inline(never)]
    pub(crate) fn spill(&mut self, arity: usize, keep: usize) {
        let mut args = vec![BeamOpArg::default(); arity].into_boxed_slice();
        match &self.spilled {
            None => args[..keep].copy_from_slice(&self.def_args[..keep]),
            Some(prev) => args[..keep].copy_from_slice(&prev[..keep]),
        }
        self.spilled = Some(args);
        self.arity = arity;
    }
}

/// Why an instruction could not be read: the `LoadAssert` and `LoadError` of beam_file.c.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReadError(pub &'static str);

/// `BeamCodeReader`.
pub(crate) struct BeamCodeReader<'a> {
    reader: BeamReader<'a>,
    /// `file->code.label_count`.
    label_count: u64,
    pending: Option<OpId>,
    current_func_label: BeamOpArg,
    current_entry_label: BeamOpArg,
    first: bool,
}

impl<'a> BeamCodeReader<'a> {
    /// A reader of the operations in `data`, which belong to `file`: its code (see
    /// [`beamfile_get_code`]), or a debug or record chunk.
    pub(crate) fn new(data: &'a [u8], file: &BeamFile) -> Self {
        Self {
            reader: BeamReader::new(data),
            label_count: file.code.label_count as u64,
            pending: None,
            current_func_label: BeamOpArg::default(),
            current_entry_label: BeamOpArg::default(),
            first: true,
        }
    }

    #[inline(always)]
    fn read_u8(&mut self) -> Result<u8, ReadError> {
        self.reader.read_u8()
    }

    #[inline(always)]
    fn read_tagged(&mut self) -> Result<Tagged<'a>, ReadError> {
        self.reader.read_tagged()
    }

    /// `marshal_integer` for the sized form: a bignum literal, or `TAG_o` when it cannot be one.
    fn marshal_big(data: &[u8], file: &mut BeamFile) -> Result<BeamOpArg, ReadError> {
        // `bytes_to_big` gives up above BIG_ARITY_MAX words.
        const BIG_ARITY_MAX: usize = (1 << 26) - 1;
        if data.len() > BIG_ARITY_MAX * 8 {
            return Ok(BeamOpArg::new(TAG_O, 0));
        }
        // Port of erts/emulator/beam/beam_file.c (marshal_integer), OTP-29.1.1.
        let negative = data[0] & 0x80 != 0;
        let mut bytes = smallvec::SmallVec::<[u8; 128]>::from_slice(data);
        if negative {
            let mut carry = true;
            for byte in bytes.iter_mut().rev() {
                (*byte, carry) = (!*byte).overflowing_add(u8::from(carry));
            }
        }
        let magnitude = if bytes[0] == 0 {
            if bytes[1] == 0 {
                return Err(ReadError("unnormalized bignum"));
            }
            &bytes[1..]
        } else {
            bytes.as_slice()
        };
        let mut temporary = arinsal_term::VecHeap::new();
        Ok(arinsal_term::TermBuilder::new(&mut temporary)
            .int_from_bytes_be(magnitude, negative)
            .map_or(BeamOpArg::new(TAG_O, 0), |term| {
                BeamOpArg::new(TAG_Q, beamfile_add_literal(file, term, true) as u64)
            }))
    }

    /// `marshal_allocation_list`: the size of the allocation list in words.
    #[cold]
    #[inline(never)]
    fn marshal_allocation_list(&mut self) -> Result<u64, ReadError> {
        let count = self.read_tagged()?;
        if count.tag != TAG_U || count.big.is_some() || count.value > 3 {
            return Err(ReadError("bad allocation list"));
        }
        let mut sum: u64 = 0;
        for _ in 0..count.value {
            let kind = self.read_tagged()?;
            if kind.tag != TAG_U || kind.big.is_some() || kind.value > i32::MAX as u64 {
                return Err(ReadError("bad allocation list"));
            }
            let number = self.read_tagged()?;
            if number.tag != TAG_U || number.big.is_some() || number.value > (i32::MAX as u64) / 3 {
                return Err(ReadError("bad allocation list"));
            }
            sum += match kind.value {
                0 => number.value,
                1 | 2 => 2 * number.value,
                _ => return Err(ReadError("Invalid allocation tag")),
            };
            if sum > i32::MAX as u64 {
                return Err(ReadError("allocation list too large"));
            }
        }
        Ok(sum)
    }

    /// `beamcodereader_read_next`: the instruction at the reader's position as a `BeamOp`.
    fn read_next(
        &mut self,
        file: &mut BeamFile,
        alloc: &mut BeamOpAllocator,
    ) -> Result<OpId, ReadError> {
        // LoadAssert(opcode > 0 && opcode <= MAX_GENERIC_OPCODE);
        let opcode = usize::from(self.read_u8()?);
        if opcode == 0 || opcode > MAX_GENERIC_OPCODE {
            return Err(ReadError("invalid opcode"));
        }
        let mut arity = GEN_OPC[opcode].arity;
        debug_assert!(arity <= ERTS_BEAM_MAX_OPARGS);
        let id = alloc.new_op();
        let op = alloc.op_mut(id);
        op.op = opcode as i32;
        op.arity = arity;
        let mut i = 0;
        while i < arity {
            let mut raw = self.read_tagged()?;
            let mut arg = BeamOpArg::new(raw.tag, raw.value);
            match raw.tag {
                TAG_U | TAG_Q | TAG_O => {}
                TAG_A => {
                    if raw.value == 0 {
                        arg = BeamOpArg::new(TAG_N, NIL);
                    } else {
                        let atom = file
                            .atom(raw.value as usize)
                            .ok_or(ReadError("atom index out of range"))?;
                        arg = BeamOpArg::new(TAG_A, u64::from(atom.0));
                    }
                }
                TAG_F => {
                    if raw.value == 0 {
                        arg = BeamOpArg::new(TAG_P, 0);
                    } else if raw.value >= self.label_count {
                        return Err(ReadError("label index out of range"));
                    }
                }
                TAG_I => {
                    if let Some(data) = raw.big {
                        arg = Self::marshal_big(data, file)?;
                    }
                }
                TAG_X | TAG_Y => {
                    if raw.value >= MAX_REG {
                        return Err(ReadError("register out of range"));
                    }
                }
                // Extended tags.
                TAG_Z => match raw.value {
                    // Floating point number superseded in OTP R16B.
                    0 => return Err(ReadError("Floating point number superseded in OTP R16B")),
                    // Argument list.
                    1 => {
                        // Lists may only be the last argument.
                        if i + 1 != arity {
                            return Err(ReadError("a list that is not the last operand"));
                        }
                        let extra = self.read_tagged()?;
                        if extra.tag != TAG_U || extra.big.is_some() {
                            return Err(ReadError("bad list count"));
                        }
                        // Every element takes at least a byte.
                        if extra.value as usize > self.reader.rest().len() {
                            return Err(ReadError("list count exceeds code"));
                        }
                        arity += extra.value as usize;
                        op.arity = arity;
                        // Expand the argument array if necessary.
                        if arity > ERTS_BEAM_MAX_OPARGS && op.uses_def_args() {
                            op.spill(arity, i);
                        }
                        arg = BeamOpArg::new(TAG_U, extra.value);
                    }
                    // Float register.
                    2 => {
                        let index = self.read_tagged()?;
                        if index.tag != TAG_U || index.big.is_some() || index.value >= MAX_REG {
                            return Err(ReadError("register out of range"));
                        }
                        arg = BeamOpArg::new(TAG_L, index.value);
                    }
                    // Allocation list.
                    3 => arg = BeamOpArg::new(TAG_U, self.marshal_allocation_list()?),
                    // Literal.
                    4 => {
                        let index = self.read_tagged()?;
                        // The referenced literal must be defined in the file, it must not have
                        // been created at runtime.
                        if index.tag != TAG_U
                            || index.big.is_some()
                            || index.value >= file.static_literals.count() as u64
                        {
                            return Err(ReadError("literal index out of range"));
                        }
                        arg = BeamOpArg::new(TAG_Q, index.value);
                    }
                    // Register with type hint.
                    5 => {
                        raw = self.read_tagged()?;
                        if (raw.tag != TAG_X && raw.tag != TAG_Y) || raw.big.is_some() {
                            return Err(ReadError("a type hint on a non-register"));
                        }
                        if raw.value >= MAX_REG {
                            return Err(ReadError("register out of range"));
                        }
                        let index = self.read_tagged()?;
                        if index.tag != TAG_U || index.big.is_some() {
                            return Err(ReadError("bad type index"));
                        }
                        arg = BeamOpArg::new(raw.tag, raw.value);
                        // A module whose type table was stripped treats these as ordinary
                        // registers.
                        if file.types.fallback == 0 {
                            if index.value >= file.types.count() as u64 {
                                return Err(ReadError("type index out of range"));
                            }
                            arg.val |= index.value << REG_TYPE_SHIFT;
                        }
                    }
                    _ => return Err(ReadError("Unrecognized extended tag")),
                },
                _ => return Err(ReadError("Unrecognized tag")),
            }
            // All arguments must be words except for TAG_o, which is valueless.
            if raw.big.is_some() && arg.ty != TAG_O && arg.ty != TAG_Q {
                return Err(ReadError("operand wider than a word"));
            }
            op.set_a(i, arg);
            i += 1;
        }
        Ok(id)
    }

    /// `synthesize_func_end`.
    fn synthesize_func_end(&mut self, alloc: &mut BeamOpAllocator) {
        let func_end = alloc.new_op();
        let pending = self.pending;
        let (func_label, entry_label) = (self.current_func_label, self.current_entry_label);
        let op = alloc.op_mut(func_end);
        op.op = GENOP_INT_FUNC_END_2;
        op.arity = 2;
        debug_assert_eq!(func_label.ty, TAG_U);
        op.set_a(0, BeamOpArg::new(TAG_F, func_label.val));
        debug_assert_eq!(entry_label.ty, TAG_U);
        op.set_a(1, BeamOpArg::new(TAG_F, entry_label.val));
        op.next = pending;
        self.pending = Some(func_end);
    }

    /// `beamcodereader_next`: the next instruction of the module, with `int_func_start/5` and
    /// `int_func_end/2` synthesized at function boundaries.
    pub(crate) fn next(
        &mut self,
        file: &mut BeamFile,
        alloc: &mut BeamOpAllocator,
    ) -> Result<OpId, ReadError> {
        loop {
            if let Some(id) = self.pending {
                self.pending = alloc.op(id).next;
                return Ok(id);
            }
            let mut op = self.read_next(file, alloc)?;
            match alloc.op(op).op {
                GENOP_LABEL_1 => {
                    // To simplify the rest of the loading process, attempt to synthesize
                    // int_func_start/5 and int_func_end/2 instructions.
                    //
                    // We look for the following instruction sequence to find function
                    // boundaries: label Lbl | line Loc | func_info M F A. (Where the line
                    // instruction is optional.)
                    //
                    // So far we have seen a label/0 instruction. Put this instruction into the
                    // pending queue and decode the next instruction.
                    self.pending = Some(op);
                    let next = self.read_next(file, alloc)?;
                    alloc.op_mut(op).next = Some(next);
                    op = next;

                    // If the current instruction is a line instruction, append it to the
                    // pending queue and decode the following instruction.
                    if alloc.op(op).op == GENOP_LINE_1 {
                        let next = self.read_next(file, alloc)?;
                        alloc.op_mut(op).next = Some(next);
                        op = next;
                    }

                    // The code must not end abruptly after a label.
                    if alloc.op(op).op == GENOP_INT_CODE_END_0 {
                        return Err(ReadError("code ends after a label"));
                    }

                    // If the current instruction is a func_info instruction, we have found a
                    // function boundary.
                    if alloc.op(op).op != GENOP_FUNC_INFO_3 {
                        alloc.op_mut(op).next = None;
                    } else {
                        // The func_info/3 instruction must be followed by its entry label.
                        let entry_op = self.read_next(file, alloc)?;
                        if alloc.op(entry_op).op != GENOP_LABEL_1 {
                            return Err(ReadError("func_info without an entry label"));
                        }
                        let entry_label = alloc.op(entry_op).a(0);
                        if entry_label.ty != TAG_U {
                            return Err(ReadError("bad entry label"));
                        }
                        alloc.op_mut(entry_op).next = None;

                        // Prepare to walk through the queue of pending instructions.
                        let mut op = self.pending.expect("pending label");

                        // Pick up the label from the first label/1 instruction.
                        let func_label = alloc.op(op).a(0);
                        if func_label.ty != TAG_U {
                            return Err(ReadError("bad function label"));
                        }

                        let next = alloc.op(op).next;
                        alloc.free_op(op);
                        op = next.expect("line or func_info after the label");

                        // Allocate the int_func_start/5 function.
                        let func_start = alloc.new_op();
                        {
                            let start = alloc.op_mut(func_start);
                            start.op = GENOP_INT_FUNC_START_5;
                            start.arity = 5;
                            start.set_a(0, func_label);
                            // If the current instruction is a line/1 instruction, pick up the
                            // location from that instruction. Otherwise use NIL.
                            start.set_a(1, BeamOpArg::new(TAG_N, NIL));
                        }
                        if alloc.op(op).op == GENOP_LINE_1 {
                            let location = alloc.op(op).a(0);
                            alloc.op_mut(func_start).set_a(1, location);
                            let next = alloc.op(op).next;
                            alloc.free_op(op);
                            op = next.expect("func_info after the line");
                        }

                        // Pick up the MFA from the func_info/3 instruction.
                        debug_assert_eq!(alloc.op(op).op, GENOP_FUNC_INFO_3);
                        let (m, f, a) = {
                            let info = alloc.op(op);
                            (info.a(0), info.a(1), info.a(2))
                        };
                        {
                            let start = alloc.op_mut(func_start);
                            start.set_a(2, m);
                            start.set_a(3, f);
                            start.set_a(4, a);
                        }
                        alloc.free_op(op);

                        // Put the int_func_start/5 instruction into the pending queue, and link
                        // the entry label after it.
                        self.pending = Some(func_start);
                        alloc.op_mut(func_start).next = Some(entry_op);

                        // Unless this is the first function in the module, synthesize an
                        // int_func_end/2 instruction and prepend it to the pending queue.
                        if !self.first {
                            self.synthesize_func_end(alloc);
                        }

                        self.current_func_label = func_label;
                        self.current_entry_label = entry_label;
                        self.first = false;
                    }

                    // At this point, there is at least one instruction in the pending queue,
                    // and the op variable points to the last instruction in the queue.
                    continue;
                }
                GENOP_INT_CODE_END_0 => {
                    self.pending = Some(op);
                    if !self.first {
                        self.synthesize_func_end(alloc);
                    }
                    alloc.op_mut(op).next = None;
                    continue;
                }
                _ => return Ok(op),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn freed_operations_are_reused_in_free_list_order() {
        crate::init_test_runtime();
        let mut alloc = BeamOpAllocator::default();
        let first = alloc.new_op();
        let second = alloc.new_op();
        assert_ne!(first, second);
        alloc.free_op(first);
        assert_eq!(alloc.new_op(), first);
    }

    #[test]
    fn a_block_holds_32_operations() {
        crate::init_test_runtime();
        let mut alloc = BeamOpAllocator::default();
        let ids: Vec<OpId> = (0..33).map(|_| alloc.new_op()).collect();
        assert_eq!(ids.len(), 33);
        assert_eq!(alloc.block_count(), 2);
    }

    #[test]
    fn arguments_beyond_the_default_buffer_are_kept_apart() {
        crate::init_test_runtime();
        let mut alloc = BeamOpAllocator::default();
        let id = alloc.new_op();
        let op = alloc.op_mut(id);
        for index in 0..3 {
            op.set_a(index, BeamOpArg::new(TAG_U, index as u64 + 1));
        }
        assert!(op.uses_def_args());
        op.spill(10, 3);
        assert!(!op.uses_def_args());
        assert_eq!(op.arity, 10);
        assert_eq!(op.a(2), BeamOpArg::new(TAG_U, 3));
        op.set_a(9, BeamOpArg::new(TAG_X, 7));
        assert_eq!(op.args().len(), 10);
        alloc.free_op(id);
        let reused = alloc.new_op();
        assert_eq!(reused, id);
        assert!(alloc.op(reused).uses_def_args());
    }

    use arinsal_beam::{AllocKind, Instr, Operand};

    /// What the operand of a decoded instruction must become: the `beamcodereader_read_next`
    /// switch applied to `arinsal_beam`'s decoding, which is an independent decoder of the same
    /// bytes.
    fn expected(
        file: &BeamFile,
        base: u64,
        operand: &Operand,
        bignums: &mut Vec<String>,
    ) -> BeamOpArg {
        let big = |bignums: &mut Vec<String>, text: String| {
            let index = bignums
                .iter()
                .position(|old| *old == text)
                .unwrap_or_else(|| {
                    let index = bignums.len();
                    bignums.push(text);
                    index
                });
            BeamOpArg::new(TAG_Q, !(base + index as u64))
        };
        match operand {
            Operand::U(value) => BeamOpArg::new(TAG_U, *value),
            Operand::Int(value) if (-(1_i64 << 59)..(1_i64 << 59)).contains(value) => {
                BeamOpArg::new(TAG_I, *value as u64)
            }
            Operand::Int(value) => big(bignums, value.to_string()),
            Operand::BigInt(value) => big(bignums, value.to_string()),
            Operand::Atom(0) | Operand::Nil => BeamOpArg::new(TAG_N, NIL),
            Operand::Atom(index) => {
                BeamOpArg::new(TAG_A, u64::from(file.atom(*index as usize).unwrap().0))
            }
            Operand::Label(0) => BeamOpArg::new(TAG_P, 0),
            Operand::Label(label) => BeamOpArg::new(TAG_F, u64::from(*label)),
            Operand::X(register) => BeamOpArg::new(TAG_X, u64::from(*register)),
            Operand::Y(register) => BeamOpArg::new(TAG_Y, u64::from(*register)),
            Operand::FR(register) => BeamOpArg::new(TAG_L, u64::from(*register)),
            Operand::Alloc(items) => BeamOpArg::new(
                TAG_U,
                items
                    .iter()
                    .map(|item| match item.kind {
                        AllocKind::Words => item.count,
                        AllocKind::Floats | AllocKind::Funs => 2 * item.count,
                    })
                    .sum(),
            ),
            Operand::Literal(index) => BeamOpArg::new(TAG_Q, u64::from(*index)),
            Operand::TypedReg { reg, type_index } => {
                let mut arg = expected(file, base, reg, bignums);
                if file.types.fallback == 0 {
                    arg.val |= u64::from(*type_index) << REG_TYPE_SHIFT;
                }
                arg
            }
            Operand::Char(_) | Operand::List(_) => unreachable!(),
        }
    }

    fn check_module(path: &std::path::Path) {
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let mut file = BeamFile::default();
        if crate::beamfile_read(&bytes, &mut file).is_err() {
            return;
        }
        let Ok(instructions) = arinsal_beam::disasm::decode(&file, &bytes) else {
            return;
        };
        let base = file.dynamic_literals.count() as u64;
        let mut alloc = BeamOpAllocator::default();
        let mut reader = BeamCodeReader::new(file.code.slice(&bytes), &file);
        let mut bignums = Vec::new();
        for instr in &instructions {
            let Instr { op, args, .. } = instr;
            let id = reader.read_next(&mut file, &mut alloc).unwrap();
            let got = alloc.op(id);
            assert_eq!(got.op, *op as i32, "{}", path.display());
            let mut want: Vec<BeamOpArg> = Vec::new();
            for operand in args {
                if let Operand::List(items) = operand {
                    want.push(BeamOpArg::new(TAG_U, items.len() as u64));
                    for item in items.iter() {
                        want.push(expected(&file, base, item, &mut bignums));
                    }
                } else {
                    want.push(expected(&file, base, operand, &mut bignums));
                }
            }
            assert_eq!(got.args(), want.as_slice(), "{} {:?}", path.display(), op);
        }
        for (index, want) in bignums.iter().enumerate() {
            let term = arinsal_beam::beamfile_get_literal(&file, !(base as i64 + index as i64));
            let got = arinsal_term::to_owned(term).unwrap().to_string();
            assert_eq!(got, *want, "{}", path.display());
        }
    }

    #[test]
    fn the_byte_reader_equals_the_decoded_instruction_stream() {
        crate::init_test_runtime();
        let Ok(output) = std::process::Command::new("erl")
            .args([
                "-noshell",
                "-eval",
                "io:format(\"~s\", [string:join([P || P <- code:get_path(), P =/= \".\"], \"\\n\")]), halt().",
            ])
            .output()
        else {
            eprintln!("erl unavailable; skipping");
            return;
        };
        let dirs = String::from_utf8(output.stdout).unwrap();
        let mut checked = 0;
        for dir in dirs.lines().take(12) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                if entry.path().extension().is_some_and(|e| e == "beam") {
                    check_module(&entry.path());
                    checked += 1;
                }
            }
        }
        assert!(checked > 100, "{checked}");
    }
}
