//! Port of erts/emulator/beam/jit/beam_jit_args.hpp (`ArgVal` and its operand kinds),
//! OTP-29.1.1.

use arinsal_beamops::{BeamOpArg, TAG_F, TAG_L, TAG_Q, TAG_U, TAG_X, TAG_Y};

/// `ArgVal::Type`: the operand kinds `beam_load_emit_op` leaves in `BeamOpArg::type`. The
/// loader's primitive tags keep their `TAG_*` codes; the kinds it adds use the letters erts
/// gives them.
// Port of erts/emulator/beam/jit/beam_jit_args.hpp:27-40 (ArgVal::Type), OTP-29.1.1.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Type {
    /// `TAG_u`: an untagged machine word (`ArgWord`): the `t`/`I`/`W`/`A`/`P`/`b` operands
    /// and the untagged elements of variable argument lists.
    Word = TAG_U,
    /// `TAG_x`: an X register, `val = reg | type_index << 10` (`ArgXRegister`). Whether it
    /// lives in a machine register is the target assembler's choice.
    XReg = TAG_X,
    /// `TAG_y`: an Erlang stack Y slot, packed with its type index as `XReg`.
    YReg = TAG_Y,
    /// `TAG_l`: a float register, the register number times `sizeof(FloatDef)`.
    FReg = TAG_L,
    /// `TAG_f`: a module label number.
    Label = TAG_F,
    /// `TAG_q`: an index into the module's literal table.
    Literal = TAG_Q,
    /// `'M'`: a byte offset into the module's string table.
    BytePtr = b'M',
    /// `'H'`: an exception handler label.
    Catch = b'H',
    /// `'E'`: an import table index.
    Export = b'E',
    /// `'F'`: a lambda table index.
    FunEntry = b'F',
    /// `'I'`: a tagged immediate term (NIL, an atom, a small integer or an arity value).
    Immediate = b'I',
}

/// `ArgVal`: a `BeamOpArg` whose `type` is one of [`Type`]. It has `BeamOpArg`'s layout, so
/// `beam_load_emit_op` massages the generic instruction's operands in place and the
/// emitters read them as `&[ArgVal]`, as erts reads `op->a` as `Span<const ArgVal>`.
// Port of erts/emulator/beam/jit/beam_jit_args.hpp:26-157 (struct ArgVal : BeamOpArg),
// OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ArgVal {
    /// `type`.
    pub ty: Type,
    /// `val`.
    pub val: u64,
}

const _: () = {
    assert!(size_of::<ArgVal>() == size_of::<BeamOpArg>());
    assert!(align_of::<ArgVal>() == align_of::<BeamOpArg>());
    assert!(std::mem::offset_of!(ArgVal, ty) == std::mem::offset_of!(BeamOpArg, ty));
    assert!(std::mem::offset_of!(ArgVal, val) == std::mem::offset_of!(BeamOpArg, val));
};

/// `MAX_REG`: the number of X registers.
// Port of erts/emulator/beam/erl_vm.h:55 (MAX_REG), OTP-29.1.1.
pub const MAX_REG: u32 = 1024;

/// `REG_MASK`: the register number bits of a register operand's `val`; the type index the
/// loader packs above them (beam_file.c, `raw_arg.word_value |= index << 10`) needs
/// `REG_MASK < (1 << 10)`.
// Port of erts/emulator/beam/erl_vm.h:56 (REG_MASK), OTP-29.1.1.
pub const REG_MASK: u32 = MAX_REG - 1;

/// The bit position of the type index in a register operand's `val`.
// Port of erts/emulator/beam/beam_file.c:2435-2436 (read_code, register with type hint),
// OTP-29.1.1.
pub const TYPE_INDEX_SHIFT: u32 = 10;

const TAG_IMMED1_MASK: u64 = 0xf;
const TAG_IMMED1_SMALL: u64 = 0xf;
const TAG_IMMED1_SIZE: u32 = 4;
const TAG_IMMED2_MASK: u64 = 0x3f;
const TAG_IMMED2_ATOM: u64 = 0x0b;
const NIL: u64 = 0x3b;

// Port of erts/emulator/beam/jit/beam_jit_args.hpp:26-420 (ArgVal and the typed views
// ArgRegister, ArgXRegister, ArgYRegister, ArgSmall, ArgWord, ArgLabel, ...), OTP-29.1.1.
// The typed views' constructors are the `ArgVal` constructors of their kind; their `get()`
// is the `as_*` accessor of that kind.
impl ArgVal {
    /// `ArgVal(t, value)`.
    #[inline(always)]
    pub const fn new(ty: Type, val: u64) -> ArgVal {
        ArgVal { ty, val }
    }

    /// `ArgXRegister(reg)`: `val` is the register number, with any type index above it.
    #[inline(always)]
    pub const fn xreg(val: u32) -> ArgVal {
        ArgVal::new(Type::XReg, val as u64)
    }

    /// `ArgYRegister(reg)`.
    #[inline(always)]
    pub const fn yreg(val: u32) -> ArgVal {
        ArgVal::new(Type::YReg, val as u64)
    }

    /// `ArgFRegister`: `val` is the register number times `sizeof(FloatDef)`.
    #[inline(always)]
    pub const fn freg(val: u32) -> ArgVal {
        ArgVal::new(Type::FReg, val as u64)
    }

    /// `ArgImmed(term)`.
    #[inline(always)]
    pub const fn immed(term: u64) -> ArgVal {
        ArgVal::new(Type::Immediate, term)
    }

    /// `ArgWord(word)`.
    #[inline(always)]
    pub const fn word(word: u64) -> ArgVal {
        ArgVal::new(Type::Word, word)
    }

    /// `ArgLiteral(index)`: `index` is the `Sint` of `beamfile_add_literal`, negative for a
    /// literal the load adds, kept in `val` as a `UWord`.
    #[inline(always)]
    pub const fn literal(index: i64) -> ArgVal {
        ArgVal::new(Type::Literal, index as u64)
    }

    /// `ArgLabel(label)`.
    #[inline(always)]
    pub const fn label(label: u32) -> ArgVal {
        ArgVal::new(Type::Label, label as u64)
    }

    /// `ArgExport(index)`.
    #[inline(always)]
    pub const fn export(index: u32) -> ArgVal {
        ArgVal::new(Type::Export, index as u64)
    }

    /// `ArgBytePtr(offset)`.
    #[inline(always)]
    pub const fn byte_ptr(offset: u64) -> ArgVal {
        ArgVal::new(Type::BytePtr, offset)
    }

    /// `ArgCatch(label)`.
    #[inline(always)]
    pub const fn catch(label: u32) -> ArgVal {
        ArgVal::new(Type::Catch, label as u64)
    }

    /// `ArgLambda(index)`.
    #[inline(always)]
    pub const fn fun_entry(index: u32) -> ArgVal {
        ArgVal::new(Type::FunEntry, index as u64)
    }

    /// An X register operand carrying the type index `type_index` (the loader's
    /// `TAG_x` with `val = reg | type_index << 10`).
    pub const fn typed_x(reg: u32, type_index: u32) -> ArgVal {
        ArgVal::xreg(reg | (type_index << TYPE_INDEX_SHIFT))
    }

    /// A Y register operand carrying the type index `type_index`.
    pub const fn typed_y(reg: u32, type_index: u32) -> ArgVal {
        ArgVal::yreg(reg | (type_index << TYPE_INDEX_SHIFT))
    }

    /// `getType`.
    #[inline(always)]
    pub const fn get_type(self) -> Type {
        self.ty
    }

    /// `isAtom`.
    pub const fn is_atom(self) -> bool {
        self.is_immed() && self.val & TAG_IMMED2_MASK == TAG_IMMED2_ATOM
    }

    /// `isBytePtr`.
    pub const fn is_byte_ptr(self) -> bool {
        matches!(self.ty, Type::BytePtr)
    }

    /// `isCatch`.
    pub const fn is_catch(self) -> bool {
        matches!(self.ty, Type::Catch)
    }

    /// `isConstant`.
    pub const fn is_constant(self) -> bool {
        self.is_immed() || self.is_literal()
    }

    /// `isExport`.
    pub const fn is_export(self) -> bool {
        matches!(self.ty, Type::Export)
    }

    /// `isImmed`.
    pub const fn is_immed(self) -> bool {
        matches!(self.ty, Type::Immediate)
    }

    /// `isLabel`.
    pub const fn is_label(self) -> bool {
        matches!(self.ty, Type::Label)
    }

    /// `isLambda`.
    pub const fn is_lambda(self) -> bool {
        matches!(self.ty, Type::FunEntry)
    }

    /// `isLiteral`.
    pub const fn is_literal(self) -> bool {
        matches!(self.ty, Type::Literal)
    }

    /// `isNil`.
    pub const fn is_nil(self) -> bool {
        self.is_immed() && self.val == NIL
    }

    /// `isSmall`.
    pub const fn is_small(self) -> bool {
        self.is_immed() && self.val & TAG_IMMED1_MASK == TAG_IMMED1_SMALL
    }

    /// `isSource`.
    pub const fn is_source(self) -> bool {
        self.is_constant() || self.is_register()
    }

    /// `isRegister`.
    pub const fn is_register(self) -> bool {
        self.is_x_register() || self.is_y_register() || self.is_f_register()
    }

    /// `isXRegister`.
    pub const fn is_x_register(self) -> bool {
        matches!(self.ty, Type::XReg)
    }

    /// `isYRegister`.
    pub const fn is_y_register(self) -> bool {
        matches!(self.ty, Type::YReg)
    }

    /// `isFRegister`.
    pub const fn is_f_register(self) -> bool {
        matches!(self.ty, Type::FReg)
    }

    /// `isWord`.
    pub const fn is_word(self) -> bool {
        matches!(self.ty, Type::Word)
    }

    /// `ArgRegister::typeIndex`: the index into the module's type table (0 for an untyped
    /// register and for anything else, which `getTypeEntry` also reads as entry 0).
    pub const fn type_index(self) -> u32 {
        match self.ty {
            Type::XReg | Type::YReg => (self.val >> TYPE_INDEX_SHIFT) as u32,
            _ => 0,
        }
    }

    /// The operand as the register views read it (`ArgRegister::get()` is `val & REG_MASK`):
    /// a register without its type index; any other operand as it is. The massaged
    /// operands of `beam_load_emit_op` keep `reg | type_index << 10` in `val`.
    #[inline(always)]
    pub const fn untyped(self) -> ArgVal {
        match self.ty {
            Type::XReg | Type::YReg | Type::FReg => {
                ArgVal::new(self.ty, self.val & REG_MASK as u64)
            }
            _ => self,
        }
    }

    /// `ArgXRegister::get` / `ArgYRegister::get`: the register number without the type
    /// index; `None` for any other operand.
    pub const fn reg(self) -> Option<u32> {
        match self.ty {
            Type::XReg | Type::YReg => Some((self.val & REG_MASK as u64) as u32),
            _ => None,
        }
    }

    /// `ArgSmall::getSigned`: the untagged value of a small immediate.
    pub const fn small_signed(self) -> Option<i64> {
        if self.is_small() {
            Some((self.val as i64) >> TAG_IMMED1_SIZE)
        } else {
            None
        }
    }

    /// `ArgSmall::getSigned` of an operand known to be a small.
    // Port of erts/emulator/beam/jit/beam_jit_args.hpp:380-390 (ArgSmall::getSigned),
    // OTP-29.1.1.
    pub const fn get_signed(self) -> i64 {
        debug_assert!(self.is_small());
        (self.val as i64) >> TAG_IMMED1_SIZE
    }

    /// `ArgLabel::get`.
    pub const fn as_label(self) -> Option<u32> {
        match self.ty {
            Type::Label => Some(self.val as u32),
            _ => None,
        }
    }

    /// `ArgWord::get`.
    pub const fn as_word(self) -> Option<u64> {
        match self.ty {
            Type::Word => Some(self.val),
            _ => None,
        }
    }

    /// `ArgImmed::get`.
    pub const fn as_immed(self) -> Option<u64> {
        match self.ty {
            Type::Immediate => Some(self.val),
            _ => None,
        }
    }

    /// `ArgRegister::trimmed(n)`: the register a destination becomes once `words` have been
    /// trimmed from the frame (a Y register loses its type index, as in erts); `None` for a
    /// Y register trimmed away or a non-register.
    // Port of erts/emulator/beam/jit/beam_jit_args.hpp:257-263 (ArgRegister::trimmed),
    // OTP-29.1.1.
    pub fn trimmed(self, words: u32) -> Option<ArgVal> {
        match self.ty {
            Type::YReg => ((self.val & REG_MASK as u64) as u32)
                .checked_sub(words)
                .map(ArgVal::yreg),
            Type::XReg => Some(self),
            _ => None,
        }
    }

    /// `ArgRegister::copy<T>(n)`: register `n` of the same kind with this operand's type
    /// index.
    // Port of erts/emulator/beam/jit/beam_jit_args.hpp:265-268 (ArgRegister::copy),
    // OTP-29.1.1.
    pub fn copy(self, n: u32) -> Option<ArgVal> {
        match self.ty {
            Type::XReg | Type::YReg => Some(ArgVal::new(
                self.ty,
                u64::from(n) | (self.val & !(REG_MASK as u64)),
            )),
            _ => None,
        }
    }
}

/// How two register operands lie in memory (`ArgVal::Relation`).
// Port of erts/emulator/beam/jit/beam_jit_args.hpp:142 (ArgVal::Relation), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Relation {
    /// Not adjacent.
    None,
    /// `rhs` is the register after `lhs`.
    Consecutive,
    /// `rhs` is the register before `lhs`.
    ReverseConsecutive,
}

/// `ArgVal::memory_relation(lhs, rhs)`.
// Port of erts/emulator/beam/jit/beam_jit_args.hpp:144-154 (memory_relation), OTP-29.1.1.
pub fn memory_relation(lhs: ArgVal, rhs: ArgVal) -> Relation {
    if !(lhs.is_register() && lhs.ty == rhs.ty) {
        return Relation::None;
    }
    let (l, r) = (lhs.val & REG_MASK as u64, rhs.val & REG_MASK as u64);
    if l + 1 == r {
        Relation::Consecutive
    } else if l == r + 1 {
        Relation::ReverseConsecutive
    } else {
        Relation::None
    }
}
