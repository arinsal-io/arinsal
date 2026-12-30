//! Beyond erts: the tier-2 region emitter interface both targets implement, as `common`
//! holds what jit/beam_jit_common.hpp shares between jit/x86 and jit/arm: the BEAM homes,
//! operands and value locations the shared lowering passes, the type facts that omit
//! sub-checks, the tests, the arithmetic operations and the exit and entry states. The
//! register a [`Tier2Operand::Reg`] names is the target's [`Tier2Reg`]; the emitters, the
//! value registers and the clobber sets are per target (`x86/tier2_*`, `arm/tier2_*`).
// Anchors: erts/emulator/beam/jit/beam_jit_common.hpp (shared emitter types),
// V8 src/maglev/maglev-code-generator.cc (eager deopt exits per re-execution point),
// OTP-29.1.1.

use crate::common::args::ArgVal;
use crate::common::types::type_id;
use crate::tier2_core::{Label, Tier2Reg};
use arinsal_term::{MAX_SMALL, MIN_SMALL};

/// BEAM register home slot for an SSA value prior to register allocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tier2Home {
    X(u32),
    Y(u32),
}

impl Tier2Home {
    /// The BEAM register operand of the slot.
    #[inline]
    pub fn to_arg_val(self) -> ArgVal {
        match self {
            Self::X(idx) => ArgVal::xreg(idx),
            Self::Y(idx) => ArgVal::yreg(idx),
        }
    }
}

/// Operand consumed by a tier-2 core x86 emitter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier2Operand {
    Home(Tier2Home),
    /// A value the register allocator keeps in one of [`TIER2_VALUE_REGS`].
    Reg(Tier2Reg),
    Immed(u64),
    Literal(i64),
    Word(u64),
}

/// A value register holding a value across an operation that calls out only on its slow path, with
/// the BEAM slot that is the value's spill home: the slow path stores it there when `dirty` (the
/// home is not current) and reloads it after the call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tier2Held {
    pub reg: Tier2Reg,
    pub home: Tier2Home,
    pub dirty: bool,
}

/// Where a tier-2 emitter writes a value: a BEAM register slot or one of [`TIER2_VALUE_REGS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier2Loc {
    Home(Tier2Home),
    Reg(Tier2Reg),
}

impl Tier2Loc {
    /// The same location read as an operand.
    #[inline]
    pub const fn operand(self) -> Tier2Operand {
        match self {
            Self::Home(h) => Tier2Operand::Home(h),
            Self::Reg(r) => Tier2Operand::Reg(r),
        }
    }

    /// The location an operand reads, if it is not a constant.
    #[inline]
    pub const fn of_operand(op: Tier2Operand) -> Option<Self> {
        match op {
            Tier2Operand::Home(h) => Some(Self::Home(h)),
            Tier2Operand::Reg(r) => Some(Self::Reg(r)),
            _ => None,
        }
    }
}

/// The bounds of [`Tier2Test::IsIntInRange`] for the small integers from zero.
pub const TIER2_FROM_ZERO: (u64, u64) = (0xF, i64::MAX as u64);

/// The small integer that `fact` leaves as the only value, if it does.
#[inline]
pub fn tier2_known_small(fact: Tier2Fact) -> Option<i64> {
    fact.min
        .filter(|_| fact.always_small() && fact.min == fact.max)
}

/// The largest count in `0..=63` by which `bsl` shifts the small `k` without losing value bits.
///
/// The leading zeros of a negative operand are those of its complement, as in `emit_i_bsl`.
// Port of erts/emulator/beam/jit/x86/instr_arith.cpp (emit_i_bsl: `shiftLimit` of an immediate
// left operand), OTP-29.1.1.
pub fn tier2_shift_limit(k: i64) -> i64 {
    let word = k << 4;
    match if word < 0 { !word } else { word } {
        0 => 63,
        magnitude => i64::from(magnitude.leading_zeros()) - 1,
    }
}

/// Summary of type facts passed to `tier2_core` emitters to omit redundant sub-checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tier2Fact {
    /// Possible term types (`type_id::*`).
    pub union_bits: u16,
    /// Inclusive integer lower bound when known.
    pub min: Option<i64>,
    /// Inclusive integer upper bound when known.
    pub max: Option<i64>,
    /// Exact tuple arity when `union_bits == type_id::TUPLE` and exact arity is known.
    pub exact_tuple_arity: Option<u32>,
}

impl Tier2Fact {
    /// Unknown / top type.
    pub const ANY: Self = Self {
        union_bits: type_id::ANY,
        min: None,
        max: None,
        exact_tuple_arity: None,
    };

    /// Exact small-integer fact for a known small immediate.
    #[inline]
    pub const fn small(val: i64) -> Self {
        Self {
            union_bits: type_id::INTEGER,
            min: Some(val),
            max: Some(val),
            exact_tuple_arity: None,
        }
    }

    #[inline]
    pub const fn exact_type(self, ty: u16) -> bool {
        self.union_bits == ty
    }

    #[inline]
    pub const fn always_one_of(self, mask: u16) -> bool {
        self.union_bits != 0 && (self.union_bits & !mask) == 0
    }

    #[inline]
    pub const fn never_one_of(self, mask: u16) -> bool {
        (self.union_bits & mask) == 0
    }

    #[inline]
    pub const fn masked_types(self, mask: u16) -> u16 {
        self.union_bits & mask
    }

    #[inline]
    pub const fn always_boxed(self) -> bool {
        self.always_one_of(type_id::ALWAYS_BOXED)
    }

    #[inline]
    pub const fn always_small(self) -> bool {
        if self.union_bits != type_id::INTEGER {
            return false;
        }
        match (self.min, self.max) {
            (Some(lo), Some(hi)) => lo >= MIN_SMALL && hi <= MAX_SMALL,
            _ => false,
        }
    }

    #[inline]
    pub const fn always_immediate(self) -> bool {
        self.always_one_of(type_id::ALWAYS_IMMEDIATE) || self.always_small()
    }

    #[inline]
    pub const fn always_same_types(self, other: Self) -> bool {
        let a = self.union_bits;
        a != 0 && (a & a.wrapping_sub(1)) == 0 && a == other.union_bits
    }
}

/// Predicate emitted by [`BeamModuleAssembler::emit_tier2_test`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier2Test {
    IsSmall,
    IsInteger,
    IsFloat,
    IsNumber,
    IsAtom,
    IsPid,
    IsReference,
    IsPort,
    IsNil,
    IsBinary,
    IsBitstr,
    IsList,
    IsNonemptyList,
    IsTuple,
    IsBoolean,
    IsFunction,
    IsFunction2,
    IsMap,
    IsTupleOfArity(u32),
    TestArity(u32),
    IsTaggedTuple {
        arity: u32,
        tag: u64,
    },
    IsLt,
    IsGe,
    IsEq,
    IsNe,
    IsEqExact,
    IsNeExact,
    IsIntInRange {
        min: u64,
        max: u64,
    },
    IsIntGe {
        min: u64,
    },
    /// The self export test of a back edge through `call_ext_only`: emitted by
    /// [`BeamModuleAssembler::emit_tier2_self_export_test`], never by `emit_tier2_test`.
    IsSelfExport {
        export: u32,
    },
}

impl Tier2Test {
    /// Whether [`BeamModuleAssembler::emit_tier2_test_pass`] emits this test (the rotated head of a
    /// list loop jumps back into the loop when the test holds).
    pub const fn has_pass_form(self) -> bool {
        matches!(self, Self::IsNonemptyList)
    }
}

/// Counters of sub-checks omitted by `tier2_core` emitters due to facts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tier2EmitStats {
    /// Individual tag, boxed, header, small-int, or generic-compare checks omitted by `Tier2Fact`.
    pub subchecks_omitted: usize,
}

/// Cold raise targets for body-context small-integer arithmetic. When present, guaranteed
/// `badarith` cases (`div 0`, `rem 0`, and non-boxed non-small operands) raise from the region at
/// the baseline instruction's address (`raise_exception_shared`) instead of exiting to baseline
/// first.
#[derive(Clone, Copy, Debug)]
pub struct Tier2ArithBadarith {
    /// Target when a small-integer tag test fails (cold stub distinguishes non-boxed
    /// non-numbers, which raise `badarith`, from boxed terms, which exit to baseline).
    pub non_small: Label,
    /// Target when `div`/`rem` sees a zero small-integer divisor (raises `badarith` directly).
    pub div_zero: Label,
}

/// Binary small-integer operation lowered by [`BeamModuleAssembler::emit_tier2_int_arith`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier2IntOp {
    Add,
    Sub,
    Mul,
    IntDiv,
    Rem,
    Band,
    Bor,
    Bxor,
    Bsl,
    Bsr,
}

/// Unary small-integer operation lowered by [`BeamModuleAssembler::emit_tier2_int_unary`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tier2IntUnaryOp {
    Neg,
    Bnot,
}

/// The baseline state an exit stub rebuilds before it jumps into the installed module: every live
/// BEAM X/Y register of the re-execution point paired with where its value is at the exiting
/// instruction (a BEAM slot, a value register, or a constant).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tier2ExitState {
    /// `(baseline register, value location)` for every live register of the point.
    pub slots: Vec<(Tier2Home, Tier2Operand)>,
    /// The match contexts whose position at the point the stub writes back.
    pub cursors: Vec<Tier2CursorCommit>,
    /// The trap counter a trap exit bumps; `None` for a planned exit.
    pub trap_count: Option<usize>,
    /// Whether the stub leaves the Erlang frame the region entry entered (the target is the
    /// baseline `i_test_yield`).
    pub leave_frame: bool,
    /// The registers the baseline instruction at the point reads from machine registers (its
    /// predecessor's register cache), as `(slot, machine register id)`.
    pub cached: Vec<(Tier2Home, u8)>,
    /// Installed baseline address of the re-execution point.
    pub baseline_pc: usize,
    /// `FCALLS` correction of the point.
    pub fcalls_delta: i32,
    /// The erts frames the point holds below its own state when it lies inside a loop that builds a
    /// list front to back.
    pub elided: Option<Tier2ElidedFrames>,
}

/// The erts frames of a list a region builds front to back (tail recursion modulo cons). The cells
/// built since the loop's entry lie consecutively from the heap top at that entry, one per elided
/// body self call, each standing for one erts frame `{return address, y0 = the cell's head}`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tier2ElidedFrames {
    /// The X slot above the function's registers where the loop's entry keeps the heap top
    /// (the region's own spill slot: no baseline state reads it).
    pub base_slot: u32,
    /// The elided call's return address, the continuation of every frame.
    pub return_address: usize,
    /// The region's counts of elided frames its loop end completed and its exits rebuilt: the
    /// frames were elided on the speculation that the loop ends inside the region.
    pub counts: Tier2FrameCounts,
}

/// Addresses of a region's two elided-frame counters (`TrapCounters`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tier2FrameCounts {
    /// Frames the loop end completed inside the region.
    pub kept: usize,
    /// Frames the exits rebuilt.
    pub rebuilt: usize,
}

/// A match context's position an exit stub writes back: the region keeps it in a cursor and
/// advanced it by `delta` bits since the re-execution point, so the point's position is `ctx.start
/// := cursor - delta`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tier2CursorCommit {
    /// Where the context is.
    pub ctx: Tier2Operand,
    /// Where its cursor is.
    pub cursor: Tier2Operand,
    /// Bits the cursor moved since the point.
    pub delta: i64,
}

/// Installed baseline addresses needed by a tier-2 region entry sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tier2EntryTargets {
    /// Executable address of the installed function's `ErtsCodeInfo` (breakpoint flag at `+7`).
    pub code_info: usize,
    /// Executable address of the installed function's entry label (`L_entry`, i.e., its
    /// `i_breakpoint_trampoline`).
    pub baseline_entry: usize,
    /// Executable address of the installed function's `i_test_yield` (`baseline_entry + 8`),
    /// or `None` for BIF-backed functions (`is_mfa_bif` -> `call_bif_mfa`) which have no
    /// `i_test_yield` in baseline.
    pub baseline_test_yield: Option<usize>,
    /// Executable address immediately after the installed function's `i_test_yield` (the first
    /// body instruction, used only when `erts_alcu_enable_code_atags()` is active).
    pub baseline_body: usize,
}

/// Local branch targets for the light BIF body, emitted once per code object.
#[derive(Clone, Copy)]
pub struct LightBifLabels {
    pub(crate) trace: Label,
    pub(crate) yield_bif: Label,
    pub(crate) check_return: Label,
    pub(crate) non_value: Label,
    pub(crate) gc_after_bif: Label,
}

/// What the installed module instance resolves a region's patch sites to: the region is
/// emitted by the module's own assembler state, so its literal, import, lambda and string
/// uses are the module's.
// Port of erts/emulator/beam/jit/asm_load.c:947-1132 (beam_load_finish_emit: the
// beamasm_patch_* calls after codegen), OTP-29.1.1.
pub struct Tier2Installed<'a> {
    /// Installed moved literal `Eterm` for every literal index referenced by the module.
    pub literals: &'a std::collections::HashMap<i64, u64>,
    /// Installed `ExportEntry` address of each import index.
    pub imports: &'a [usize],
    /// Installed `FunEntry` address of each lambda index.
    pub lambdas: &'a [usize],
    /// Installed `rodata("str")` address.
    pub string_table: usize,
}

/// The addresses a region of the module code at `module` may occupy: its prologue words branch
/// into the region and its resume points back into the module, both by a direct branch of
/// `TIER2_BRANCH_REACH`.
pub fn tier2_region_window(module: core::ops::Range<usize>) -> core::ops::Range<usize> {
    use crate::tier2_exit::TIER2_BRANCH_REACH;
    module.end.saturating_sub(TIER2_BRANCH_REACH)..module.start.saturating_add(TIER2_BRANCH_REACH)
}

/// Why a region's code could not be placed in region memory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tier2CodegenError {
    /// The assembler could not flatten or relocate the code.
    Assembler(String),
    /// No region memory.
    Alloc(String),
    /// No region memory within branch reach of the module ([`tier2_region_window`]).
    OutOfReach,
    /// The region uses a literal the installed module does not have.
    MissingLiteral { index: i64 },
    /// The region uses an import the installed module does not have.
    MissingImport { index: u32 },
    /// The region uses a lambda the installed module does not have.
    MissingLambda { index: u32 },
}

/// A BEAM register slot the baseline register cache holds (`reg_cache` entries over the X
/// register array and `E`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachedSlot {
    X(u32),
    Y(u32),
}

/// Where a loaded module's patch sites lie, read from its assembler before codegen, so a
/// region emitted alone later binds the installed instance's lambda trampolines and reads its
/// string table.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tier2ModuleLayout {
    /// Offset of each lambda trampoline from the code header (`None` if unbound).
    pub lambda_trampolines: Vec<Option<u32>>,
    /// `(site, val_offs)` of the first string-table load, the site's offset from the code
    /// header, when the module uses its string table: read by `tier2_string_table`.
    pub string_site: Option<(usize, usize)>,
}

#[cfg(test)]
mod tests {
    use super::{TIER2_FROM_ZERO, Tier2Fact, tier2_known_small, tier2_shift_limit};
    use crate::common::types::type_id;

    #[test]
    fn shift_limit_is_the_last_count_that_shifts_back() {
        let ends = [1i64, 2, 3, 7, 8, 255, 1 << 40, (1 << 59) - 1];
        for k in ends.into_iter().flat_map(|k| [k, -k, -k - 1]).chain([0]) {
            let holds = |c: i64| ((k << 4) << c) >> c == k << 4;
            let limit = tier2_shift_limit(k);
            assert!((0..=limit).all(holds), "{k} bsl 0..={limit}");
            assert!(limit == 63 || !holds(limit + 1), "{k} bsl {}", limit + 1);
        }
    }

    #[test]
    fn the_smalls_from_zero_end_at_the_largest_one() {
        let word = |v| arinsal_term::Term::make_small(v).tagged_word();
        assert_eq!(TIER2_FROM_ZERO, (word(0), word(arinsal_term::MAX_SMALL)));
    }

    #[test]
    fn a_value_is_known_only_where_it_is_always_small() {
        assert_eq!(tier2_known_small(Tier2Fact::small(-7)), Some(-7));
        let mut number = Tier2Fact::small(1);
        number.union_bits |= type_id::FLOAT;
        assert_eq!(tier2_known_small(number), None);
        assert_eq!(tier2_known_small(Tier2Fact::small(1 << 60)), None);
    }
}
