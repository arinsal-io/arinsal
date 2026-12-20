//! Beyond erts: value-level SSA IR with re-execution points for the optimizing JIT tier.
//!
//! Pure instructions and guards carry no baseline state of their own; each refers to the nearest
//! dominating [`ReexecPoint`] (established at region entry, at loop headers, immediately after
//! impure instructions, and at merges whose incoming paths saw different side effects). Every
//! [`ReexecPoint`] records the baseline code offset (`ImageOp::code.start`), the signed `FCALLS`
//! correction, the active frame depth, and the live BEAM register-to-value map. A point inside a
//! loop that builds a list front to back also stands for the frames of the elided body self
//! calls ([`FunctionIr::cons_loop`]).
// Anchors: Graal `C/nodes/StateSplit.java` (state at side effects) and `C/nodes/FrameState.java`;
// V8 `maglev-graph-builder.cc`; OTP `lib/compiler/src/beam_ssa.erl` re-execution semantics.

use crate::facts::TypeFact;
use crate::reg::{Reg, Y0};
use smallvec::SmallVec;
use std::collections::BTreeMap;
use std::fmt;

/// Basic block identifier inside a [`FunctionIr`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockId(pub u32);

/// SSA value identifier inside a [`FunctionIr`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ValueId(pub u32);

/// Re-execution point identifier inside a [`FunctionIr`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReexecId(pub u32);

impl BlockId {
    /// Index into [`FunctionIr::blocks`].
    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

impl ValueId {
    /// Index into [`FunctionIr::values`].
    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

impl ReexecId {
    /// Index into [`FunctionIr::reexecs`].
    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Representation kind of an SSA value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueKind {
    /// A tagged BEAM term in a general-purpose register or BEAM home.
    Tagged,
    /// A binary match context (`ErlSubBits`: binary base, size, bit offset).
    MatchCtx,
}

/// Bit-syntax flags (`erts/emulator/beam/erl_bits.h`, OTP-29.1.1).
pub const BSF_ALIGNED: u8 = 1;
pub const BSF_LITTLE: u8 = 2;
pub const BSF_SIGNED: u8 = 4;
pub const BSF_EXACT: u8 = 8;
pub const BSF_NATIVE: u8 = 16;

/// Size operand for binary-matching instructions (`BsGetInteger`, `BsGetBinary`, `BsGetFloat`,
/// `BsSkip`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BsSize {
    /// Constant total bit count (`size * unit` already multiplied).
    ConstBits(u64),
    /// Dynamic unit count (`size * unit` bits, where `size` is an SSA integer value).
    Dynamic { size: ValueId, unit: u16 },
}

/// One segment of an opaque `i_bs_create_bin` construction instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BsCreateSegment {
    /// Segment kind atom word (`integer`, `binary`, `float`, `utf8`, `utf16`, `utf32`,
    /// `string`, `append`, `private_append`).
    pub kind_atom: u64,
    pub unit: u16,
    pub flags: u8,
    /// Source value operand (`None` for `string` segments referencing the module string table).
    pub src: Option<ValueId>,
    /// Size value operand (`None` for constant word/string-length segments).
    pub size: Option<ValueId>,
}

/// Metadata for one SSA value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValueInfo {
    /// Representation kind (`Tagged` or `MatchCtx`).
    pub kind: ValueKind,
    /// Optional type-table index carried on the defining BEAM operand (`0` = untyped).
    pub type_index: u32,
    /// Proved type fact for this value at its definition site (defaults to [`TypeFact::ANY`]).
    pub ty: TypeFact,
}

/// A constant operand materialized from a massaged `ArgVal`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Const {
    /// Tagged immediate term (`NIL`, atom, small integer, arity value).
    Immed(u64),
    /// Index into the module's literal table (signed, as `beamfile_add_literal`).
    Literal(i64),
    /// Untagged machine word (arity, hash, offset, count).
    Word(u64),
    /// Index into the module's import table (`ArgExport`).
    Export(u32),
    /// Index into the module's lambda table (`ArgLambda`).
    FunEntry(u32),
}

/// Why a [`ReexecPoint`] was created.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReexecKind {
    /// Entry of the compiled region.
    RegionEntry,
    /// Header of a loop (self tail-call loop head or intra-function CFG loop header).
    LoopHead,
    /// Immediately after an impure instruction (call, send, trapping length, live frame trim).
    AfterImpure,
    /// Merge block whose predecessors have different dominating re-execution points.
    MergeAfterEffect,
    /// Immediately before an opaque instruction the region runs through its baseline emitter
    /// (binary construction): the baseline state the instruction collects, traps or raises
    /// from, written to the baseline registers before it runs.
    BeforeOpaque,
}

/// The erts frames a list built front to back stands for (tail recursion modulo cons). The cells
/// built since the loop's entry are consecutive on the heap, one per elided body self call, and
/// each stands for one erts frame `{return address, y0 = the cell's head}`; a re-execution point
/// inside the loop (every point but the region entry) holds those frames below its own state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsLoopFrames {
    /// The elided call's continuation (its return address), as an offset from the module's
    /// `BeamCodeHeader`.
    pub return_pc: u32,
}

/// A re-execution point: a baseline state snapshot at a region entry, loop head, post-effect
/// boundary, or post-effect merge. Guards and fallible pure ops refer to the nearest dominating
/// `ReexecPoint` rather than carrying state of their own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReexecPoint {
    pub id: ReexecId,
    pub kind: ReexecKind,
    /// Basic block establishing this re-execution point.
    pub block: BlockId,
    /// Baseline instruction offset from the module's `BeamCodeHeader` (`ImageOp::code.start`).
    pub baseline_pc: u32,
    /// Signed correction added to `FCALLS` in an exit stub before jumping to `baseline_pc`
    /// (`FCALLS += fcalls_delta`), restoring the exact reduction count baseline expects.
    pub fcalls_delta: i32,
    /// Active Erlang stack frame depth (number of Y slots) at `baseline_pc`.
    pub frame_size: u16,
    /// Live BEAM X and Y registers at `baseline_pc`, sorted by `Reg`.
    pub regs: SmallVec<[(Reg, ValueId); 8]>,
    /// BEAM registers the baseline instruction at `baseline_pc` reads from a machine register
    /// its predecessor left them in (the baseline's register cache), as `(register, machine
    /// register id)`: an exit loads them after writing the registers back.
    pub cached: SmallVec<[(Reg, u8); 2]>,
}

/// A single SSA phi node at block entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Phi {
    pub dst: ValueId,
    /// BEAM register this phi merges (`None` for a match cursor's phi).
    pub reg: Option<Reg>,
    /// Incoming `(predecessor block, value)` pairs.
    pub inputs: SmallVec<[(BlockId, ValueId); 2]>,
}

/// Predicate tested by a [`IrOp::Guard`] or [`Terminator::Branch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TestOp {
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
    /// No operands: the export `export` (an import index) of this function's own `{M, F, A}` has
    /// this function's entry as its address in the active code index, so a tail call through it is
    /// the self loop's back edge.
    IsSelfExport {
        export: u32,
    },
}

/// Binary integer/number arithmetic operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArithOp {
    Add,
    Sub,
    Mul,
    Div,
    IntDiv,
    Rem,
    Bsl,
    Bsr,
    Band,
    Bor,
    Bxor,
}

/// Unary integer/number arithmetic operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryArithOp {
    Neg,
    Bnot,
}

/// Pure guard/value BIF modelled directly in the IR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PureBifOp {
    Min,
    Max,
    Hd,
    Tl,
    Element,
    TupleSize,
    ByteSize,
    BitSize,
    Node0,
    Node1,
    SelfPid,
    IsEqExact,
    IsNeExact,
    IsGe,
    IsLt,
}

/// Multi-way switch kind (`i_select_val_*`, `i_select_tuple_arity`, `i_jump_on_val`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchKind {
    Val,
    TupleArity,
    JumpOnVal { base: u64 },
}

/// Default target of a [`Terminator::Switch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchDefault {
    /// Branch to a block in this function.
    Block(BlockId),
    /// Failure jumps to `func_info` (`function_clause`): exit to dominating re-execution point.
    Exit(ReexecId),
}

/// Reason a block unconditionally exits to baseline via [`Terminator::ExitToBaseline`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitReason {
    FunctionClause,
    Badmatch,
    CaseEnd,
    IfEnd,
    Badrecord,
    Raise,
    SystemLimit,
    LambdaError,
}

/// One SSA instruction inside a [`Block`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IrInst {
    /// Value defined by this instruction, if any.
    pub dst: Option<ValueId>,
    /// Operation semantics.
    pub op: IrOp,
    /// Baseline instruction offset from the module's `BeamCodeHeader` (`ImageOp::code.start`).
    pub baseline_pc: u32,
}

/// Operation kind of an [`IrInst`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IrOp {
    /// Marker establishing a re-execution point.
    Reexec(ReexecId),
    /// Entry/loop reduction check: `FCALLS -= cost`; exits to `reexec` if `FCALLS <= 0`.
    CheckYield {
        cost: u32,
        reexec: ReexecId,
    },
    /// Pure guard: exits to `reexec` if `test(args)` fails.
    Guard {
        test: TestOp,
        args: SmallVec<[ValueId; 2]>,
        reexec: ReexecId,
    },
    /// Heap space check (`test_heap`). Pure until GC; the heap pass hoists to re-execution points.
    /// `regs` is the baseline's `X0..live-1` at the test and `frame_size` its frame: the state a
    /// collection run here sees, so these values are uses.
    TestHeap {
        words: u32,
        live: u16,
        regs: SmallVec<[(Reg, ValueId); 8]>,
        frame_size: u16,
    },
    /// Erlang stack frame allocation (`allocate` / `allocate_heap`).
    Allocate {
        slots: u16,
        heap_words: u32,
        live: u16,
    },
    /// Erlang stack frame deallocation (`deallocate`).
    Deallocate {
        slots: u16,
    },
    /// Stack frame trim (`i_trim` / `trim`): drops the lowest `slots` Y registers.
    Trim {
        slots: u16,
    },
    /// Initializes Y slots to `[]` (`init_yregs`).
    InitYRegs(SmallVec<[Reg; 4]>),

    // Lists
    GetHd(ValueId),
    GetTl(ValueId),
    MakeCons {
        head: ValueId,
        tail: ValueId,
    },
    /// The next cell of a list built front to back (tail recursion modulo cons): `[head | the next
    /// cell]` at the heap top, in place of the frame of an elided body self call. Its heap test is
    /// that frame's `allocate` test; the base clause writes the last tail
    /// ([`FunctionIr::cons_loop`]).
    ConsCell {
        head: ValueId,
    },

    // Tuples
    GetTupleElement {
        tuple: ValueId,
        index: u32,
    },
    MakeTuple(SmallVec<[ValueId; 4]>),

    // Integer / number arithmetic
    Arith {
        op: ArithOp,
        lhs: ValueId,
        rhs: ValueId,
        reexec: Option<ReexecId>,
        /// Whether the BEAM instruction has no fail label (body context): erts raises
        /// `badarith` on operands it cannot compute (`instr_arith.cpp`, `Fail.get() == 0`).
        /// `false` when its failure jumps to a label: a local one (`reexec` is `None`, the
        /// block ends in a `GuardFailBranch`) or the function's `func_info` label
        /// (`function_clause`, re-executed in the baseline through `reexec`).
        raises: bool,
    },
    MulAdd {
        lhs: ValueId,
        rhs: ValueId,
        addend: ValueId,
        reexec: Option<ReexecId>,
    },
    UnaryArith {
        op: UnaryArithOp,
        src: ValueId,
        reexec: Option<ReexecId>,
        /// Whether the BEAM instruction has no fail label (body context): erts raises
        /// `badarith` on operands it cannot compute (`instr_arith.cpp`, `Fail.get() == 0`).
        /// `false` when its failure jumps to a label: a local one (`reexec` is `None`, the
        /// block ends in a `GuardFailBranch`) or the function's `func_info` label
        /// (`function_clause`, re-executed in the baseline through `reexec`).
        raises: bool,
    },

    // Pure / guard BIFs
    PureBif {
        op: PureBifOp,
        args: SmallVec<[ValueId; 3]>,
        reexec: Option<ReexecId>,
    },
    GuardBif {
        bif_fn: u64,
        args: SmallVec<[ValueId; 3]>,
        reexec: Option<ReexecId>,
    },

    // Impure operations (a `ReexecPoint` immediately follows each)
    CallLocal {
        target_label: u32,
        is_self: bool,
        args: SmallVec<[ValueId; 4]>,
    },
    CallExt {
        export: u32,
        /// Whether `export` is the function's own export (body recursion through `?MODULE`).
        is_self: bool,
        args: SmallVec<[ValueId; 4]>,
    },
    CallLightBif {
        bif_fn: u64,
        export: u32,
        args: SmallVec<[ValueId; 4]>,
    },
    CallFun {
        fun_val: ValueId,
        args: SmallVec<[ValueId; 4]>,
        tag: Option<Const>,
    },
    Apply {
        args: SmallVec<[ValueId; 4]>,
        module: Option<ValueId>,
        function: ValueId,
    },
    Send {
        dest: ValueId,
        msg: ValueId,
    },
    /// `i_yield` (`erlang:yield/0`): schedules the process out.
    Yield,
    /// Clear the process's in-place map update token before the map escapes.
    ClearUniqMap,

    // Binary matching
    /// `i_bs_start_match3`: creates or reuses a match context (`ValueKind::MatchCtx`) from `src`.
    /// Allocates `heap_need` words (`ERL_SUB_BITS_SIZE` = 4) when `src` is a bitstring.
    BsStartMatch {
        src: ValueId,
        live: u16,
        heap_need: u32,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_match` `ensure_at_least(bits, unit)`: verifies `remaining >= bits` and
    /// `(remaining - bits) % unit == 0`.
    BsEnsureAtLeast {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        bits: u64,
        unit: u16,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_match` `ensure_exactly(bits)` / `bs_test_tail2`: verifies `remaining == bits`.
    BsEnsureExactly {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        bits: u64,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_match` `integer` / `bs_get_integer2`: reads an integer and advances `ctx`.
    /// `checked == false` when a dominating `BsEnsureAtLeast`/`BsEnsureExactly` proves bounds.
    BsGetInteger {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        size: BsSize,
        flags: u8,
        live: u16,
        heap_need: u32,
        checked: bool,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_match` `binary` / `i_bs_get_binary2`: reads a sub-binary/heap-binary and advances `ctx`.
    BsGetBinary {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        size: BsSize,
        unit: u16,
        live: u16,
        heap_need: u32,
        checked: bool,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_get_binary_all2`: reads the remaining bits of `ctx` (multiple of `unit`).
    BsGetBinaryAll {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        unit: u16,
        live: u16,
        heap_need: u32,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_match` `get_tail` / `bs_get_tail`: extracts remaining bits as a sub-binary without
    /// failing.
    BsGetTail {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        live: u16,
        heap_need: u32,
    },
    /// `i_bs_get_float2`: reads an IEEE-754 float (16/32/64 bits) and advances `ctx`.
    BsGetFloat {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        size: BsSize,
        flags: u8,
        live: u16,
        heap_need: u32,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_match` `skip` / `i_bs_skip_bits2`: advances `ctx` by `size` bits.
    BsSkip {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        size: BsSize,
        checked: bool,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_match` `=:=`: compares the next `bits` of `ctx` against `value` and advances `ctx`.
    BsMatchEq {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        bits: u64,
        value: u64,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_match_string`: compares the next `bits` of `ctx` against module string table at
    /// `str_offset` and advances `ctx`.
    BsMatchString {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        bits: u64,
        str_offset: u64,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_get_position`: reads `ctx`'s current bit offset as an unsigned small integer.
    BsGetPosition {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
    },
    /// `bs_set_position`: restores `ctx`'s bit offset to `pos`.
    BsSetPosition {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        pos: ValueId,
    },
    /// `i_bs_get_utf8`: decodes one UTF-8 scalar value (`0..=0x10FFFF`) and advances `ctx`.
    BsGetUtf8 {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_skip_utf8`: validates and skips one UTF-8 codepoint in `ctx`.
    BsSkipUtf8 {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_get_utf16`: decodes one UTF-16 scalar value (`0..=0x10FFFF`) and advances `ctx`.
    BsGetUtf16 {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        flags: u8,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_skip_utf16`: validates and skips one UTF-16 codepoint in `ctx`.
    BsSkipUtf16 {
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        flags: u8,
        reexec: Option<ReexecId>,
    },
    /// `i_bs_validate_unicode_retract`: checks `val` is a valid Unicode scalar value; on failure,
    /// retracts `ctx` by 32 bits and branches/exits.
    BsValidateUnicodeRetract {
        val: ValueId,
        ctx: ValueId,
        /// The region's match position of `ctx` (cursor pass), `None` as built.
        cursor: Option<ValueId>,
        reexec: Option<ReexecId>,
    },

    // Binary construction (opaque allocating impure ops; no codegen lowering)
    /// `i_bs_create_bin`: opaque allocating binary construction (may mutate writable binary for
    /// `private_append`).
    /// Tier-2 position pass: the match position of `ctx` (`ErlSubBits.start`) as a tagged
    /// small, the region's copy that the context's `cursor` operands advance in place.
    BsCursorLoad {
        ctx: ValueId,
    },
    /// Tier-2 position pass: stores `cursor` back to `ErlSubBits.start` of `ctx`, before a
    /// re-execution point or a flush where the baseline reads the context.
    BsCursorCommit {
        ctx: ValueId,
        cursor: ValueId,
    },

    BsCreateBin {
        alloc: u32,
        live: u16,
        segments: Box<[BsCreateSegment]>,
        reexec: Option<ReexecId>,
    },
    /// `bs_init_writable`: opaque allocating writable-binary constructor (`x0 -> x0`).
    BsInitWritable {
        size: ValueId,
    },
}

impl IrOp {
    /// The match context whose position a binary-matching op reads, if it is one.
    pub fn match_ctx(&self) -> Option<ValueId> {
        match self {
            IrOp::BsEnsureAtLeast { ctx, .. }
            | IrOp::BsEnsureExactly { ctx, .. }
            | IrOp::BsGetInteger { ctx, .. }
            | IrOp::BsGetBinary { ctx, .. }
            | IrOp::BsGetBinaryAll { ctx, .. }
            | IrOp::BsGetTail { ctx, .. }
            | IrOp::BsGetFloat { ctx, .. }
            | IrOp::BsSkip { ctx, .. }
            | IrOp::BsMatchEq { ctx, .. }
            | IrOp::BsMatchString { ctx, .. }
            | IrOp::BsGetPosition { ctx, .. }
            | IrOp::BsSetPosition { ctx, .. }
            | IrOp::BsGetUtf8 { ctx, .. }
            | IrOp::BsSkipUtf8 { ctx, .. }
            | IrOp::BsGetUtf16 { ctx, .. }
            | IrOp::BsSkipUtf16 { ctx, .. }
            | IrOp::BsValidateUnicodeRetract { ctx, .. } => Some(*ctx),
            _ => None,
        }
    }

    /// Whether this instruction has an observable side effect (or mutates a live frame) that
    /// prevents a later guard from rolling back across it.
    pub fn is_impure(&self) -> bool {
        matches!(
            self,
            Self::CallLocal { .. }
                | Self::CallExt { .. }
                | Self::CallLightBif { .. }
                | Self::CallFun { .. }
                | Self::Apply { .. }
                | Self::Send { .. }
                | Self::Yield
                | Self::ClearUniqMap
                | Self::BsCreateBin { .. }
                | Self::BsInitWritable { .. }
                // A BIF builds its result in a heap fragment (`HeapFragOnlyAlloc`): running it
                // again changes what the next collection sees.
                | Self::GuardBif { .. }
        )
    }

    /// Re-execution point referenced by this guard or fallible op, if any.
    pub fn reexec_ref(&self) -> Option<ReexecId> {
        match *self {
            Self::CheckYield { reexec, .. } | Self::Guard { reexec, .. } => Some(reexec),
            Self::Arith { reexec, .. }
            | Self::MulAdd { reexec, .. }
            | Self::UnaryArith { reexec, .. }
            | Self::PureBif { reexec, .. }
            | Self::GuardBif { reexec, .. }
            | Self::BsStartMatch { reexec, .. }
            | Self::BsEnsureAtLeast { reexec, .. }
            | Self::BsEnsureExactly { reexec, .. }
            | Self::BsGetInteger { reexec, .. }
            | Self::BsGetBinary { reexec, .. }
            | Self::BsGetBinaryAll { reexec, .. }
            | Self::BsGetFloat { reexec, .. }
            | Self::BsSkip { reexec, .. }
            | Self::BsMatchEq { reexec, .. }
            | Self::BsMatchString { reexec, .. }
            | Self::BsGetUtf8 { reexec, .. }
            | Self::BsSkipUtf8 { reexec, .. }
            | Self::BsGetUtf16 { reexec, .. }
            | Self::BsSkipUtf16 { reexec, .. }
            | Self::BsValidateUnicodeRetract { reexec, .. }
            | Self::BsCreateBin { reexec, .. } => reexec,
            _ => None,
        }
    }

    /// [`Self::reexec_ref`], mutably.
    pub fn reexec_mut(&mut self) -> Option<&mut ReexecId> {
        match self {
            Self::CheckYield { reexec, .. } | Self::Guard { reexec, .. } => Some(reexec),
            Self::Arith { reexec, .. }
            | Self::MulAdd { reexec, .. }
            | Self::UnaryArith { reexec, .. }
            | Self::PureBif { reexec, .. }
            | Self::GuardBif { reexec, .. }
            | Self::BsStartMatch { reexec, .. }
            | Self::BsEnsureAtLeast { reexec, .. }
            | Self::BsEnsureExactly { reexec, .. }
            | Self::BsGetInteger { reexec, .. }
            | Self::BsGetBinary { reexec, .. }
            | Self::BsGetBinaryAll { reexec, .. }
            | Self::BsGetFloat { reexec, .. }
            | Self::BsSkip { reexec, .. }
            | Self::BsMatchEq { reexec, .. }
            | Self::BsMatchString { reexec, .. }
            | Self::BsGetUtf8 { reexec, .. }
            | Self::BsSkipUtf8 { reexec, .. }
            | Self::BsGetUtf16 { reexec, .. }
            | Self::BsSkipUtf16 { reexec, .. }
            | Self::BsValidateUnicodeRetract { reexec, .. }
            | Self::BsCreateBin { reexec, .. } => reexec.as_mut(),
            _ => None,
        }
    }

    /// The `cursor` operand of a binary-matching op on a match context, if the tier-2
    /// position pass set one.
    pub fn bs_cursor(&self) -> Option<ValueId> {
        match self {
            Self::BsEnsureAtLeast { cursor, .. }
            | Self::BsEnsureExactly { cursor, .. }
            | Self::BsGetInteger { cursor, .. }
            | Self::BsGetBinary { cursor, .. }
            | Self::BsGetBinaryAll { cursor, .. }
            | Self::BsGetTail { cursor, .. }
            | Self::BsGetFloat { cursor, .. }
            | Self::BsSkip { cursor, .. }
            | Self::BsMatchEq { cursor, .. }
            | Self::BsMatchString { cursor, .. }
            | Self::BsGetPosition { cursor, .. }
            | Self::BsSetPosition { cursor, .. }
            | Self::BsGetUtf8 { cursor, .. }
            | Self::BsSkipUtf8 { cursor, .. }
            | Self::BsGetUtf16 { cursor, .. }
            | Self::BsSkipUtf16 { cursor, .. }
            | Self::BsValidateUnicodeRetract { cursor, .. } => *cursor,
            _ => None,
        }
    }

    /// Sets the `cursor` operand of a binary-matching op on a match context; returns `false`
    /// for any other op.
    pub fn set_bs_cursor(&mut self, cursor: ValueId) -> bool {
        match self.bs_cursor_slot() {
            Some(slot) => {
                *slot = Some(cursor);
                true
            }
            None => false,
        }
    }

    fn bs_cursor_slot(&mut self) -> Option<&mut Option<ValueId>> {
        match self {
            Self::BsEnsureAtLeast { cursor, .. }
            | Self::BsEnsureExactly { cursor, .. }
            | Self::BsGetInteger { cursor, .. }
            | Self::BsGetBinary { cursor, .. }
            | Self::BsGetBinaryAll { cursor, .. }
            | Self::BsGetTail { cursor, .. }
            | Self::BsGetFloat { cursor, .. }
            | Self::BsSkip { cursor, .. }
            | Self::BsMatchEq { cursor, .. }
            | Self::BsMatchString { cursor, .. }
            | Self::BsGetPosition { cursor, .. }
            | Self::BsSetPosition { cursor, .. }
            | Self::BsGetUtf8 { cursor, .. }
            | Self::BsSkipUtf8 { cursor, .. }
            | Self::BsGetUtf16 { cursor, .. }
            | Self::BsSkipUtf16 { cursor, .. }
            | Self::BsValidateUnicodeRetract { cursor, .. } => Some(cursor),
            _ => None,
        }
    }

    fn bs_cursor_mut(&mut self) -> Option<&mut ValueId> {
        self.bs_cursor_slot().and_then(Option::as_mut)
    }

    /// Visits every [`ValueId`] read by this operation.
    pub fn for_each_use(&self, mut f: impl FnMut(ValueId)) {
        if let Some(c) = self.bs_cursor() {
            f(c);
        }
        match self {
            Self::BsCursorLoad { ctx } => f(*ctx),
            Self::BsCursorCommit { ctx, cursor } => {
                f(*ctx);
                f(*cursor);
            }
            Self::Reexec(_)
            | Self::CheckYield { .. }
            | Self::Allocate { .. }
            | Self::Deallocate { .. }
            | Self::Trim { .. }
            | Self::InitYRegs(_)
            | Self::Yield
            | Self::ClearUniqMap => {}
            Self::TestHeap { regs, .. } => regs.iter().for_each(|&(_, v)| f(v)),
            Self::Guard { args, .. } => args.iter().copied().for_each(f),
            Self::GetHd(v)
            | Self::GetTl(v)
            | Self::ConsCell { head: v }
            | Self::GetTupleElement { tuple: v, .. }
            | Self::UnaryArith { src: v, .. } => f(*v),
            Self::MakeCons { head, tail } => {
                f(*head);
                f(*tail);
            }
            Self::MakeTuple(elems) => elems.iter().copied().for_each(f),
            Self::Arith { lhs, rhs, .. } => {
                f(*lhs);
                f(*rhs);
            }
            Self::MulAdd {
                lhs, rhs, addend, ..
            } => {
                f(*lhs);
                f(*rhs);
                f(*addend);
            }
            Self::PureBif { args, .. } | Self::GuardBif { args, .. } => {
                args.iter().copied().for_each(f)
            }
            Self::CallLocal { args, .. }
            | Self::CallExt { args, .. }
            | Self::CallLightBif { args, .. } => args.iter().copied().for_each(f),
            Self::CallFun { fun_val, args, .. } => {
                f(*fun_val);
                args.iter().copied().for_each(f);
            }
            Self::Apply {
                args,
                module,
                function,
            } => {
                args.iter().copied().for_each(&mut f);
                if let Some(m) = module {
                    f(*m);
                }
                f(*function);
            }
            Self::Send { dest, msg } => {
                f(*dest);
                f(*msg);
            }
            Self::BsStartMatch { src: v, .. }
            | Self::BsEnsureAtLeast { ctx: v, .. }
            | Self::BsEnsureExactly { ctx: v, .. }
            | Self::BsGetBinaryAll { ctx: v, .. }
            | Self::BsGetTail { ctx: v, .. }
            | Self::BsMatchEq { ctx: v, .. }
            | Self::BsMatchString { ctx: v, .. }
            | Self::BsGetPosition { ctx: v, .. }
            | Self::BsGetUtf8 { ctx: v, .. }
            | Self::BsSkipUtf8 { ctx: v, .. }
            | Self::BsGetUtf16 { ctx: v, .. }
            | Self::BsSkipUtf16 { ctx: v, .. }
            | Self::BsInitWritable { size: v } => f(*v),
            Self::BsGetInteger { ctx, size, .. }
            | Self::BsGetBinary { ctx, size, .. }
            | Self::BsGetFloat { ctx, size, .. }
            | Self::BsSkip { ctx, size, .. } => {
                f(*ctx);
                if let BsSize::Dynamic { size: sz, .. } = size {
                    f(*sz);
                }
            }
            Self::BsSetPosition { ctx, pos, .. } => {
                f(*ctx);
                f(*pos);
            }
            Self::BsValidateUnicodeRetract { val, ctx, .. } => {
                f(*val);
                f(*ctx);
            }
            Self::BsCreateBin { segments, .. } => {
                for seg in segments {
                    if let Some(s) = seg.src {
                        f(s);
                    }
                    if let Some(sz) = seg.size {
                        f(sz);
                    }
                }
            }
        }
    }

    /// Mutably visits every [`ValueId`] read by this operation (for constant-fold substitution).
    pub fn for_each_use_mut(&mut self, mut f: impl FnMut(&mut ValueId)) {
        if let Some(c) = self.bs_cursor_mut() {
            f(c);
        }
        match self {
            Self::BsCursorLoad { ctx } => f(ctx),
            Self::BsCursorCommit { ctx, cursor } => {
                f(ctx);
                f(cursor);
            }
            Self::Reexec(_)
            | Self::CheckYield { .. }
            | Self::Allocate { .. }
            | Self::Deallocate { .. }
            | Self::Trim { .. }
            | Self::InitYRegs(_)
            | Self::Yield
            | Self::ClearUniqMap => {}
            Self::TestHeap { regs, .. } => regs.iter_mut().for_each(|(_, v)| f(v)),
            Self::Guard { args, .. } => args.iter_mut().for_each(f),
            Self::GetHd(v)
            | Self::GetTl(v)
            | Self::ConsCell { head: v }
            | Self::GetTupleElement { tuple: v, .. }
            | Self::UnaryArith { src: v, .. } => f(v),
            Self::MakeCons { head, tail } => {
                f(head);
                f(tail);
            }
            Self::MakeTuple(elems) => elems.iter_mut().for_each(f),
            Self::Arith { lhs, rhs, .. } => {
                f(lhs);
                f(rhs);
            }
            Self::MulAdd {
                lhs, rhs, addend, ..
            } => {
                f(lhs);
                f(rhs);
                f(addend);
            }
            Self::PureBif { args, .. } | Self::GuardBif { args, .. } => args.iter_mut().for_each(f),
            Self::CallLocal { args, .. }
            | Self::CallExt { args, .. }
            | Self::CallLightBif { args, .. } => args.iter_mut().for_each(f),
            Self::CallFun { fun_val, args, .. } => {
                f(fun_val);
                args.iter_mut().for_each(f);
            }
            Self::Apply {
                args,
                module,
                function,
            } => {
                args.iter_mut().for_each(&mut f);
                if let Some(m) = module {
                    f(m);
                }
                f(function);
            }
            Self::Send { dest, msg } => {
                f(dest);
                f(msg);
            }
            Self::BsStartMatch { src: v, .. }
            | Self::BsEnsureAtLeast { ctx: v, .. }
            | Self::BsEnsureExactly { ctx: v, .. }
            | Self::BsGetBinaryAll { ctx: v, .. }
            | Self::BsGetTail { ctx: v, .. }
            | Self::BsMatchEq { ctx: v, .. }
            | Self::BsMatchString { ctx: v, .. }
            | Self::BsGetPosition { ctx: v, .. }
            | Self::BsGetUtf8 { ctx: v, .. }
            | Self::BsSkipUtf8 { ctx: v, .. }
            | Self::BsGetUtf16 { ctx: v, .. }
            | Self::BsSkipUtf16 { ctx: v, .. }
            | Self::BsInitWritable { size: v } => f(v),
            Self::BsGetInteger { ctx, size, .. }
            | Self::BsGetBinary { ctx, size, .. }
            | Self::BsGetFloat { ctx, size, .. }
            | Self::BsSkip { ctx, size, .. } => {
                f(ctx);
                if let BsSize::Dynamic { size: sz, .. } = size {
                    f(sz);
                }
            }
            Self::BsSetPosition { ctx, pos, .. } => {
                f(ctx);
                f(pos);
            }
            Self::BsValidateUnicodeRetract { val, ctx, .. } => {
                f(val);
                f(ctx);
            }
            Self::BsCreateBin { segments, .. } => {
                for seg in segments {
                    if let Some(s) = &mut seg.src {
                        f(s);
                    }
                    if let Some(sz) = &mut seg.size {
                        f(sz);
                    }
                }
            }
        }
    }
}

/// Control-flow terminator of a [`Block`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Terminator {
    /// Unconditional branch (including self-tail-call loop back-edges).
    Jump(BlockId),
    /// Conditional branch: `test(args)` true -> `then_bb`, false -> `else_bb`.
    Branch {
        test: TestOp,
        args: SmallVec<[ValueId; 2]>,
        then_bb: BlockId,
        else_bb: BlockId,
    },
    /// Branches on the outcome of the fallible guard op at the end of this block.
    GuardFailBranch { ok_bb: BlockId, fail_bb: BlockId },
    /// Multi-way switch (`i_select_val_*`, `i_select_tuple_arity`, `i_jump_on_val`).
    Switch {
        src: ValueId,
        kind: SwitchKind,
        cases: SmallVec<[(Const, BlockId); 8]>,
        default: SwitchDefault,
    },
    /// Function return (`return`, value in X0).
    Return(ValueId),
    /// Tail call to another local function (self tail calls become [`Terminator::Jump`]).
    TailCallLocal {
        target_label: u32,
        /// Whether the target reaches this function back over the module's local calls: a
        /// back edge of a recursion through several functions.
        recursive: bool,
        args: SmallVec<[ValueId; 4]>,
    },
    /// Tail call to an external export.
    TailCallExt {
        export: u32,
        args: SmallVec<[ValueId; 4]>,
    },
    /// BIF MFA stub (`call_bif_mfa M F A`).
    TailCallBifMfa {
        module: u64,
        function: u64,
        arity: u16,
        args: SmallVec<[ValueId; 4]>,
    },
    /// Tail call to a fun value (`i_call_fun_last`, `i_call_fun2_last`).
    TailCallFun {
        fun_val: ValueId,
        args: SmallVec<[ValueId; 4]>,
        tag: Option<Const>,
    },
    /// Tail apply (`apply_last`, `i_apply_fun_last`, `i_apply_fun_only`).
    TailApply {
        args: SmallVec<[ValueId; 4]>,
        module: Option<ValueId>,
        function: ValueId,
    },
    /// Unconditional exit to baseline at the dominating re-execution point.
    ExitToBaseline {
        reexec: ReexecId,
        reason: ExitReason,
    },
}

impl Terminator {
    /// Visits every successor [`BlockId`] of this terminator.
    pub fn for_each_succ(&self, mut f: impl FnMut(BlockId)) {
        match self {
            Self::Jump(b) => f(*b),
            Self::Branch {
                then_bb, else_bb, ..
            } => {
                f(*then_bb);
                f(*else_bb);
            }
            Self::GuardFailBranch { ok_bb, fail_bb } => {
                f(*ok_bb);
                f(*fail_bb);
            }
            Self::Switch { cases, default, .. } => {
                for &(_, b) in cases {
                    f(b);
                }
                if let SwitchDefault::Block(b) = default {
                    f(*b);
                }
            }
            Self::Return(_)
            | Self::TailCallLocal { .. }
            | Self::TailCallExt { .. }
            | Self::TailCallBifMfa { .. }
            | Self::TailCallFun { .. }
            | Self::TailApply { .. }
            | Self::ExitToBaseline { .. } => {}
        }
    }

    /// Re-execution point referenced directly by this terminator, if any.
    pub fn reexec_ref(&self) -> Option<ReexecId> {
        match *self {
            Self::ExitToBaseline { reexec, .. }
            | Self::Switch {
                default: SwitchDefault::Exit(reexec),
                ..
            } => Some(reexec),
            _ => None,
        }
    }

    /// [`Self::reexec_ref`], mutably.
    pub fn reexec_mut(&mut self) -> Option<&mut ReexecId> {
        match self {
            Self::ExitToBaseline { reexec, .. }
            | Self::Switch {
                default: SwitchDefault::Exit(reexec),
                ..
            } => Some(reexec),
            _ => None,
        }
    }

    /// Calls `f` on every successor [`BlockId`] of this terminator, mutably.
    pub fn for_each_succ_mut(&mut self, mut f: impl FnMut(&mut BlockId)) {
        match self {
            Self::Jump(b) => f(b),
            Self::Branch {
                then_bb, else_bb, ..
            } => {
                f(then_bb);
                f(else_bb);
            }
            Self::GuardFailBranch { ok_bb, fail_bb } => {
                f(ok_bb);
                f(fail_bb);
            }
            Self::Switch { cases, default, .. } => {
                for (_, b) in cases.iter_mut() {
                    f(b);
                }
                if let SwitchDefault::Block(b) = default {
                    f(b);
                }
            }
            Self::Return(_)
            | Self::TailCallLocal { .. }
            | Self::TailCallExt { .. }
            | Self::TailCallBifMfa { .. }
            | Self::TailCallFun { .. }
            | Self::TailApply { .. }
            | Self::ExitToBaseline { .. } => {}
        }
    }

    /// Visits every [`ValueId`] read by this terminator.
    pub fn for_each_use(&self, mut f: impl FnMut(ValueId)) {
        match self {
            Self::Jump(_) | Self::GuardFailBranch { .. } | Self::ExitToBaseline { .. } => {}
            Self::Branch { args, .. } => args.iter().copied().for_each(f),
            Self::Switch { src, .. } | Self::Return(src) => f(*src),
            Self::TailCallLocal { args, .. }
            | Self::TailCallExt { args, .. }
            | Self::TailCallBifMfa { args, .. } => args.iter().copied().for_each(f),
            Self::TailCallFun { fun_val, args, .. } => {
                f(*fun_val);
                args.iter().copied().for_each(f);
            }
            Self::TailApply {
                args,
                module,
                function,
            } => {
                args.iter().copied().for_each(&mut f);
                if let Some(m) = module {
                    f(*m);
                }
                f(*function);
            }
        }
    }

    /// Mutably visits every [`ValueId`] read by this terminator.
    pub fn for_each_use_mut(&mut self, mut f: impl FnMut(&mut ValueId)) {
        match self {
            Self::Jump(_) | Self::GuardFailBranch { .. } | Self::ExitToBaseline { .. } => {}
            Self::Branch { args, .. } => args.iter_mut().for_each(f),
            Self::Switch { src, .. } | Self::Return(src) => f(src),
            Self::TailCallLocal { args, .. }
            | Self::TailCallExt { args, .. }
            | Self::TailCallBifMfa { args, .. } => args.iter_mut().for_each(f),
            Self::TailCallFun { fun_val, args, .. } => {
                f(fun_val);
                args.iter_mut().for_each(f);
            }
            Self::TailApply {
                args,
                module,
                function,
            } => {
                args.iter_mut().for_each(&mut f);
                if let Some(m) = module {
                    f(m);
                }
                f(function);
            }
        }
    }
}

/// One basic block of a [`FunctionIr`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub id: BlockId,
    /// Original BEAM label that starts this block, if any.
    pub beam_label: Option<u32>,
    /// Whether this block is a loop header.
    pub is_loop_header: bool,
    /// Block-entry type facts strictly narrower than [`ValueInfo::ty`] (branch narrowing /
    /// dominating guards). Sorted by `ValueId`.
    pub facts: SmallVec<[(ValueId, TypeFact); 4]>,
    /// SSA phis merging values from CFG predecessors.
    pub phis: Vec<Phi>,
    /// Sequential instructions inside this block.
    pub insts: Vec<IrInst>,
    /// Control-flow terminator.
    pub term: Terminator,
    /// Baseline checks the builder removed in this block: guards it proved, branches and switches
    /// it folded, operations it folded to constants (the per-path count of the install rule).
    pub removed_checks: u32,
}

/// Complete value-level SSA IR for one BEAM function, built from its specific instructions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FunctionIr {
    /// Module atom term word (from `i_func_info`).
    pub module: u64,
    /// Function atom term word (from `i_func_info`).
    pub function: u64,
    /// Function arity (from `i_func_info`).
    pub arity: u16,
    /// `func_info` BEAM label (`function_clause` target).
    pub func_label: u32,
    /// Function entry BEAM label.
    pub entry_label: u32,
    /// Entry block (`BlockId(0)`).
    pub entry: BlockId,
    /// Self tail-call loop header block, if the function self-tail-recurses.
    pub self_loop_head: Option<BlockId>,
    /// The frames a list built front to back stands for, when the self loop is a body self call
    /// turned into a back edge.
    pub cons_loop: Option<ConsLoopFrames>,
    /// Entry parameter values: `(X reg, ValueId)` for `0..arity`.
    pub params: Vec<(Reg, ValueId)>,
    /// Deduplicated constant values (dominating every block in the function).
    pub consts: Vec<(ValueId, Const)>,
    /// Metadata for every `ValueId`.
    pub values: Vec<ValueInfo>,
    /// All re-execution points of the function, indexed by [`ReexecId`].
    pub reexecs: Vec<ReexecPoint>,
    /// Basic blocks in reverse post-order (`blocks[0]` is `entry`).
    pub blocks: Vec<Block>,
}

/// Verification failure found by [`FunctionIr::verify`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifyError {
    EmptyBlocks,
    BlockIdMismatch {
        index: usize,
        id: BlockId,
    },
    InvalidBlock {
        from: BlockId,
        target: BlockId,
    },
    InvalidValue {
        at: BlockId,
        value: ValueId,
    },
    InvalidReexec {
        at: BlockId,
        reexec: ReexecId,
    },
    PhiPredecessorMismatch {
        block: BlockId,
        phi: ValueId,
    },
    ValueDoesNotDominate {
        value: ValueId,
        def_block: BlockId,
        use_block: BlockId,
    },
    ReexecDoesNotDominate {
        reexec: ReexecId,
        reexec_block: BlockId,
        use_block: BlockId,
    },
    ImpureBetweenReexecAndGuard {
        reexec: ReexecId,
        guard_block: BlockId,
        guard_inst: usize,
    },
}

impl FunctionIr {
    /// Looks up a [`ReexecPoint`] by its [`ReexecId`].
    #[inline]
    pub fn reexec(&self, id: ReexecId) -> &ReexecPoint {
        &self.reexecs[id.index()]
    }

    /// Looks up a [`Block`] by its [`BlockId`].
    #[inline]
    pub fn block(&self, id: BlockId) -> &Block {
        &self.blocks[id.index()]
    }

    /// Computes immediate dominators for all blocks (Cooper-Harvey-Kennedy iterative algorithm;
    /// blocks are already in RPO). `idom[0] == 0`.
    pub fn dominators(&self) -> Vec<usize> {
        let n = self.blocks.len();
        if n == 0 {
            return Vec::new();
        }
        let mut preds: Vec<Vec<usize>> = vec![Vec::new(); n];
        for b in &self.blocks {
            let from = b.id.index();
            b.term.for_each_succ(|succ| {
                let to = succ.index();
                if to < n {
                    preds[to].push(from);
                }
            });
        }
        const UNDEF: usize = usize::MAX;
        let mut idom = vec![UNDEF; n];
        idom[0] = 0;
        let intersect = |idom: &[usize], mut a: usize, mut b: usize| {
            while a != b {
                while a > b {
                    a = idom[a];
                }
                while b > a {
                    b = idom[b];
                }
            }
            a
        };
        let mut changed = true;
        while changed {
            changed = false;
            for b in 1..n {
                let mut new_idom = UNDEF;
                for &p in &preds[b] {
                    if idom[p] == UNDEF {
                        continue;
                    }
                    new_idom = if new_idom == UNDEF {
                        p
                    } else {
                        intersect(&idom, p, new_idom)
                    };
                }
                if new_idom != UNDEF && idom[b] != new_idom {
                    idom[b] = new_idom;
                    changed = true;
                }
            }
        }
        idom
    }

    /// Renumbers the blocks in reverse postorder from the entry, the order
    /// [`Self::dominators`] requires, after a pass added blocks out of that order. Blocks the
    /// entry does not reach follow in their previous order. Returns each old block's new id.
    pub fn renumber_rpo(&mut self) -> Vec<BlockId> {
        let n = self.blocks.len();
        let entry = self.entry.index();
        let mut post: Vec<usize> = Vec::with_capacity(n);
        let mut seen = vec![false; n];
        // Iterative DFS: (block, successors not yet visited).
        let succs = |b: usize| {
            let mut v: SmallVec<[usize; 4]> = SmallVec::new();
            self.blocks[b].term.for_each_succ(|s| v.push(s.index()));
            v.reverse();
            v
        };
        let mut stack = vec![(entry, succs(entry))];
        seen[entry] = true;
        while let Some((b, rest)) = stack.last_mut() {
            if let Some(s) = rest.pop() {
                if !seen[s] {
                    seen[s] = true;
                    let next = succs(s);
                    stack.push((s, next));
                }
            } else {
                post.push(*b);
                stack.pop();
            }
        }
        let mut order: Vec<usize> = post.into_iter().rev().collect();
        order.extend((0..n).filter(|&b| !seen[b]));
        let mut new_of = vec![0u32; n];
        for (new, &old) in order.iter().enumerate() {
            new_of[old] = u32::try_from(new).expect("block count");
        }
        let map = |b: &mut BlockId| *b = BlockId(new_of[b.index()]);
        let mut old_blocks: Vec<Option<Block>> = std::mem::take(&mut self.blocks)
            .into_iter()
            .map(Some)
            .collect();
        self.blocks = order
            .iter()
            .map(|&old| {
                let mut blk = old_blocks[old].take().expect("each block once");
                map(&mut blk.id);
                blk.term.for_each_succ_mut(map);
                for phi in &mut blk.phis {
                    for (p, _) in &mut phi.inputs {
                        map(p);
                    }
                }
                blk
            })
            .collect();
        map(&mut self.entry);
        if let Some(h) = &mut self.self_loop_head {
            map(h);
        }
        for r in &mut self.reexecs {
            map(&mut r.block);
        }
        new_of.into_iter().map(BlockId).collect()
    }

    /// Whether block `a` dominates block `b` given `idom` from [`Self::dominators`].
    pub fn dominates(idom: &[usize], a: usize, mut b: usize) -> bool {
        if a == b {
            return true;
        }
        while b != 0 && b != usize::MAX {
            b = idom[b];
            if b == a {
                return true;
            }
        }
        a == 0
    }

    /// Verifies structural integrity, SSA dominance, re-execution point dominance, and that no
    /// impure instruction intervenes between a re-execution point and any guard referring to it.
    pub fn verify(&self) -> Result<(), VerifyError> {
        let n = self.blocks.len();
        if n == 0 {
            return Err(VerifyError::EmptyBlocks);
        }
        for (i, b) in self.blocks.iter().enumerate() {
            if b.id.index() != i {
                return Err(VerifyError::BlockIdMismatch { index: i, id: b.id });
            }
        }
        // Predecessors and successor validity.
        let mut preds: Vec<Vec<BlockId>> = vec![Vec::new(); n];
        for b in &self.blocks {
            let mut bad = None;
            b.term.for_each_succ(|s| {
                if s.index() >= n {
                    bad = Some(s);
                } else {
                    preds[s.index()].push(b.id);
                }
            });
            if let Some(target) = bad {
                return Err(VerifyError::InvalidBlock { from: b.id, target });
            }
        }

        // Value definition sites: `(block_idx, inst_order)` where entry params/consts have
        // `(0, 0)`, phis have `(b, 0)`, inst `k` has `(b, k + 1)`.
        let mut val_def: Vec<Option<(usize, usize)>> = vec![None; self.values.len()];
        for &(_, v) in &self.params {
            if v.index() < val_def.len() {
                val_def[v.index()] = Some((0, 0));
            }
        }
        for &(v, _) in &self.consts {
            if v.index() < val_def.len() {
                val_def[v.index()] = Some((0, 0));
            }
        }
        // Reexec establishment sites: `(block_idx, inst_idx)`.
        let mut reexec_pos: Vec<Option<(usize, usize)>> = vec![None; self.reexecs.len()];
        for b in &self.blocks {
            let bi = b.id.index();
            for phi in &b.phis {
                if phi.dst.index() >= val_def.len() {
                    return Err(VerifyError::InvalidValue {
                        at: b.id,
                        value: phi.dst,
                    });
                }
                val_def[phi.dst.index()] = Some((bi, 0));
            }
            for (k, inst) in b.insts.iter().enumerate() {
                if let Some(dst) = inst.dst {
                    if dst.index() >= val_def.len() {
                        return Err(VerifyError::InvalidValue {
                            at: b.id,
                            value: dst,
                        });
                    }
                    val_def[dst.index()] = Some((bi, k + 1));
                }
                if let IrOp::Reexec(rid) = inst.op {
                    if rid.index() >= reexec_pos.len() {
                        return Err(VerifyError::InvalidReexec {
                            at: b.id,
                            reexec: rid,
                        });
                    }
                    reexec_pos[rid.index()] = Some((bi, k));
                }
            }
        }

        let idom = self.dominators();
        let check_val_dom = |v: ValueId, use_b: usize, use_ord: usize| -> Result<(), VerifyError> {
            let Some(&(def_b, def_ord)) = val_def.get(v.index()).and_then(Option::as_ref) else {
                return Err(VerifyError::InvalidValue {
                    at: BlockId(use_b as u32),
                    value: v,
                });
            };
            let ok = if def_b == use_b {
                def_ord <= use_ord
            } else {
                Self::dominates(&idom, def_b, use_b)
            };
            if !ok {
                return Err(VerifyError::ValueDoesNotDominate {
                    value: v,
                    def_block: BlockId(def_b as u32),
                    use_block: BlockId(use_b as u32),
                });
            }
            Ok(())
        };

        let check_reexec_dom =
            |rid: ReexecId, use_b: usize, use_k: usize| -> Result<(), VerifyError> {
                let Some(&(rb, rk)) = reexec_pos.get(rid.index()).and_then(Option::as_ref) else {
                    return Err(VerifyError::InvalidReexec {
                        at: BlockId(use_b as u32),
                        reexec: rid,
                    });
                };
                let ok = if rb == use_b {
                    rk <= use_k
                } else {
                    Self::dominates(&idom, rb, use_b)
                };
                if !ok {
                    return Err(VerifyError::ReexecDoesNotDominate {
                        reexec: rid,
                        reexec_block: BlockId(rb as u32),
                        use_block: BlockId(use_b as u32),
                    });
                }
                Ok(())
            };

        // Verify phis, inst uses, terminator uses, and reexec dominance.
        for b in &self.blocks {
            let bi = b.id.index();
            let mut expected_preds = preds[bi].clone();
            expected_preds.sort_unstable();
            expected_preds.dedup();
            for phi in &b.phis {
                let mut got_preds: Vec<BlockId> = phi.inputs.iter().map(|&(p, _)| p).collect();
                got_preds.sort_unstable();
                got_preds.dedup();
                if got_preds != expected_preds {
                    return Err(VerifyError::PhiPredecessorMismatch {
                        block: b.id,
                        phi: phi.dst,
                    });
                }
                for &(p, v) in &phi.inputs {
                    let p_end = self.blocks[p.index()].insts.len() + 1;
                    check_val_dom(v, p.index(), p_end)?;
                }
            }
            for (k, inst) in b.insts.iter().enumerate() {
                let mut err = None;
                inst.op.for_each_use(|v| {
                    if err.is_none() {
                        err = check_val_dom(v, bi, k).err();
                    }
                });
                if let Some(e) = err {
                    return Err(e);
                }
                if let Some(rid) = inst.op.reexec_ref() {
                    check_reexec_dom(rid, bi, k)?;
                }
                if let IrOp::Reexec(rid) = inst.op {
                    let rp = &self.reexecs[rid.index()];
                    for &(_, v) in &rp.regs {
                        check_val_dom(v, bi, k)?;
                    }
                }
            }
            let end_ord = b.insts.len() + 1;
            let mut err = None;
            b.term.for_each_use(|v| {
                if err.is_none() {
                    err = check_val_dom(v, bi, end_ord).err();
                }
            });
            if let Some(e) = err {
                return Err(e);
            }
            if let Some(rid) = b.term.reexec_ref() {
                check_reexec_dom(rid, bi, b.insts.len())?;
            }
        }

        // Verify the StateSplit invariant: tracking the active ReexecId along every CFG path,
        // no impure instruction intervenes between a ReexecPoint and a guard referring to it.
        // At every block entry, all predecessors must agree unless the block starts with a new
        // Reexec marker.
        let mut out_reexec: Vec<Option<ReexecId>> = vec![None; n];
        // The fail edge of a block ending in a guard BIF: a failing BIF has built nothing, so
        // that edge leaves with the state from before it.
        let mut fail_out: Vec<Option<ReexecId>> = vec![None; n];
        let mut in_reexec: Vec<Option<ReexecId>> = vec![None; n];
        for b in &self.blocks {
            let bi = b.id.index();
            let mut cur = if bi == 0 {
                None
            } else {
                let mut agreed: Option<ReexecId> = None;
                let mut conflict = false;
                for &p in &preds[bi] {
                    let out = match self.blocks[p.index()].term {
                        Terminator::GuardFailBranch { ok_bb, fail_bb }
                            if fail_bb == b.id && ok_bb != b.id =>
                        {
                            fail_out[p.index()]
                        }
                        _ => out_reexec[p.index()],
                    };
                    if let Some(r) = out {
                        match agreed {
                            None => agreed = Some(r),
                            Some(prev) if prev != r => conflict = true,
                            _ => {}
                        }
                    }
                }
                if conflict { None } else { agreed }
            };
            in_reexec[bi] = cur;
            let mut dirty = false;
            let last = b.insts.len().wrapping_sub(1);
            for (k, inst) in b.insts.iter().enumerate() {
                if k == last && matches!(b.term, Terminator::GuardFailBranch { .. }) {
                    fail_out[bi] = if dirty { None } else { cur };
                }
                match &inst.op {
                    IrOp::Reexec(rid) => {
                        cur = Some(*rid);
                        dirty = false;
                    }
                    op if op.is_impure() => {
                        // A guard on the impure op itself (e.g. GuardBif) executes before the
                        // impure op completes, so check before setting dirty.
                        if let Some(rid) = op.reexec_ref()
                            && (dirty || cur != Some(rid))
                        {
                            return Err(VerifyError::ImpureBetweenReexecAndGuard {
                                reexec: rid,
                                guard_block: b.id,
                                guard_inst: k,
                            });
                        }
                        dirty = true;
                    }
                    op => {
                        if let Some(rid) = op.reexec_ref()
                            && (dirty || cur != Some(rid))
                        {
                            return Err(VerifyError::ImpureBetweenReexecAndGuard {
                                reexec: rid,
                                guard_block: b.id,
                                guard_inst: k,
                            });
                        }
                    }
                }
            }
            if let Some(rid) = b.term.reexec_ref()
                && (dirty || cur != Some(rid))
            {
                return Err(VerifyError::ImpureBetweenReexecAndGuard {
                    reexec: rid,
                    guard_block: b.id,
                    guard_inst: b.insts.len(),
                });
            }
            out_reexec[bi] = if dirty { None } else { cur };
        }

        Ok(())
    }

    /// Formats the IR with human-readable atom names via `atom_name(atom_word)`.
    pub fn dump(&self, atom_name: impl Fn(u64) -> Option<String>) -> String {
        let mut out = String::new();
        let mod_name = atom_name(self.module).unwrap_or_else(|| format!("{:#x}", self.module));
        let fun_name = atom_name(self.function).unwrap_or_else(|| format!("{:#x}", self.function));
        fmt::Write::write_fmt(
            &mut out,
            format_args!(
                "function {mod_name}:{fun_name}/{} (entry L{}, func_info L{}, reexecs {})\n",
                self.arity,
                self.entry_label,
                self.func_label,
                self.reexecs.len()
            ),
        )
        .expect("fmt");
        if !self.params.is_empty() {
            out.push_str("  params:");
            for &(r, v) in &self.params {
                let ty = self.values[v.index()].ty;
                if ty.is_any() {
                    fmt::Write::write_fmt(&mut out, format_args!(" v{}={}", v.0, fmt_reg(r)))
                        .expect("fmt");
                } else {
                    fmt::Write::write_fmt(
                        &mut out,
                        format_args!(" v{}:{}={}", v.0, ty.fmt_with(&atom_name), fmt_reg(r)),
                    )
                    .expect("fmt");
                }
            }
            out.push('\n');
        }
        if !self.consts.is_empty() {
            out.push_str("  consts:");
            for &(v, c) in &self.consts {
                fmt::Write::write_fmt(
                    &mut out,
                    format_args!(" v{}={}", v.0, fmt_const(c, &atom_name)),
                )
                .expect("fmt");
            }
            out.push('\n');
        }
        let reexec_map: BTreeMap<ReexecId, &ReexecPoint> =
            self.reexecs.iter().map(|r| (r.id, r)).collect();
        for b in &self.blocks {
            fmt::Write::write_fmt(&mut out, format_args!("  B{}", b.id.0)).expect("fmt");
            if let Some(l) = b.beam_label {
                fmt::Write::write_fmt(&mut out, format_args!(" (L{l})")).expect("fmt");
            }
            if b.is_loop_header {
                out.push_str(" [loop]");
            }
            if !b.facts.is_empty() {
                out.push_str(" [");
                for (i, &(v, tf)) in b.facts.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    fmt::Write::write_fmt(
                        &mut out,
                        format_args!("v{}:{}", v.0, tf.fmt_with(&atom_name)),
                    )
                    .expect("fmt");
                }
                out.push(']');
            }
            out.push_str(":\n");
            for phi in &b.phis {
                let ty = self.values[phi.dst.index()].ty;
                if ty.is_any() {
                    fmt::Write::write_fmt(&mut out, format_args!("    v{} = phi [", phi.dst.0))
                        .expect("fmt");
                } else {
                    fmt::Write::write_fmt(
                        &mut out,
                        format_args!("    v{}:{} = phi [", phi.dst.0, ty.fmt_with(&atom_name)),
                    )
                    .expect("fmt");
                }
                for (i, &(pb, pv)) in phi.inputs.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    fmt::Write::write_fmt(&mut out, format_args!("B{}: v{}", pb.0, pv.0))
                        .expect("fmt");
                }
                out.push(']');
                if let Some(r) = phi.reg {
                    fmt::Write::write_fmt(&mut out, format_args!(" ({})", fmt_reg(r)))
                        .expect("fmt");
                }
                out.push('\n');
            }
            for inst in &b.insts {
                out.push_str("    ");
                if let Some(dst) = inst.dst {
                    let info = self.values[dst.index()];
                    let kind = match info.kind {
                        ValueKind::Tagged => "",
                        ValueKind::MatchCtx => ":bs_ctx",
                    };
                    if info.ty.is_any() {
                        fmt::Write::write_fmt(&mut out, format_args!("v{}{kind} = ", dst.0))
                            .expect("fmt");
                    } else {
                        fmt::Write::write_fmt(
                            &mut out,
                            format_args!("v{}{kind}:{} = ", dst.0, info.ty.fmt_with(&atom_name)),
                        )
                        .expect("fmt");
                    }
                }
                fmt_op(&mut out, &inst.op, &reexec_map, &atom_name);
                out.push('\n');
            }
            out.push_str("    ");
            fmt_term(&mut out, &b.term, &atom_name);
            out.push('\n');
        }
        out
    }
}

impl fmt::Display for FunctionIr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.dump(|_| None))
    }
}

/// Formats a BEAM register (`x0`, `y1`).
pub fn fmt_reg(r: Reg) -> String {
    if r < Y0 {
        format!("x{r}")
    } else {
        format!("y{}", r - Y0)
    }
}

fn fmt_const(c: Const, atom_name: &impl Fn(u64) -> Option<String>) -> String {
    match c {
        Const::Immed(w) => {
            if w == 0x3b {
                "[]".to_owned()
            } else if w & 0xf == 0xf {
                format!("{}", (w as i64) >> 4)
            } else if w & 0x3f == 0x0b {
                atom_name(w).unwrap_or_else(|| format!("atom({w:#x})"))
            } else {
                format!("imm({w:#x})")
            }
        }
        Const::Literal(idx) => format!("lit({idx})"),
        Const::Word(w) => format!("u({w})"),
        Const::Export(e) => format!("exp({e})"),
        Const::FunEntry(f) => format!("fun({f})"),
    }
}

fn fmt_vals(vals: &[ValueId]) -> String {
    vals.iter()
        .map(|v| format!("v{}", v.0))
        .collect::<Vec<_>>()
        .join(", ")
}

fn fmt_test(test: TestOp, args: &[ValueId], atom_name: &impl Fn(u64) -> Option<String>) -> String {
    match test {
        TestOp::IsTupleOfArity(n) => format!("is_tuple_of_arity({}, {n})", fmt_vals(args)),
        TestOp::TestArity(n) => format!("test_arity({}, {n})", fmt_vals(args)),
        TestOp::IsTaggedTuple { arity, tag } => {
            let tag_s = atom_name(tag).unwrap_or_else(|| format!("{tag:#x}"));
            format!("is_tagged_tuple({}, {arity}, {tag_s})", fmt_vals(args))
        }
        TestOp::IsIntInRange { min, max } => format!(
            "is_int_in_range({}, {}..={})",
            fmt_vals(args),
            (min as i64) >> 4,
            (max as i64) >> 4
        ),
        TestOp::IsIntGe { min } => {
            format!("is_int_ge({}, {})", fmt_vals(args), (min as i64) >> 4)
        }
        other => format!("{other:?}({})", fmt_vals(args)),
    }
}

fn fmt_op(
    out: &mut String,
    op: &IrOp,
    reexecs: &BTreeMap<ReexecId, &ReexecPoint>,
    atom_name: &impl Fn(u64) -> Option<String>,
) {
    use fmt::Write;
    if let Some(c) = op.bs_cursor() {
        write!(out, "@v{} ", c.0).expect("fmt");
    }
    match op {
        IrOp::Reexec(id) => {
            let rp = reexecs[id];
            write!(
                out,
                "reexec R{} [{:?}] @+{} fcalls={:+} frame={} {{",
                rp.id.0, rp.kind, rp.baseline_pc, rp.fcalls_delta, rp.frame_size
            )
            .expect("fmt");
            for (i, &(r, v)) in rp.regs.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write!(out, "{}: v{}", fmt_reg(r), v.0).expect("fmt");
            }
            out.push('}');
            for &(r, id) in &rp.cached {
                write!(out, " {}@r{id}", fmt_reg(r)).expect("fmt");
            }
        }
        IrOp::CheckYield { cost, reexec } => {
            write!(out, "check_yield {cost} -> R{}", reexec.0).expect("fmt");
        }
        IrOp::Guard { test, args, reexec } => {
            write!(
                out,
                "guard {} -> R{}",
                fmt_test(*test, args, atom_name),
                reexec.0
            )
            .expect("fmt");
        }
        IrOp::TestHeap {
            words,
            live,
            regs,
            frame_size,
        } => {
            write!(out, "test_heap {words}, live={live} frame={frame_size} {{").expect("fmt");
            for (k, (r, v)) in regs.iter().enumerate() {
                let sep = if k == 0 { "" } else { ", " };
                write!(out, "{sep}{}: v{}", fmt_reg(*r), v.0).expect("fmt");
            }
            out.push('}');
        }
        IrOp::Allocate {
            slots,
            heap_words,
            live,
        } => {
            if *heap_words == 0 {
                write!(out, "allocate {slots}, live={live}").expect("fmt");
            } else {
                write!(out, "allocate_heap {slots}, {heap_words}, live={live}").expect("fmt");
            }
        }
        IrOp::Deallocate { slots } => {
            write!(out, "deallocate {slots}").expect("fmt");
        }
        IrOp::Trim { slots } => {
            write!(out, "trim {slots}").expect("fmt");
        }
        IrOp::InitYRegs(regs) => {
            let list = regs
                .iter()
                .map(|&r| fmt_reg(r))
                .collect::<Vec<_>>()
                .join(", ");
            write!(out, "init_yregs [{list}]").expect("fmt");
        }
        IrOp::GetHd(v) => {
            write!(out, "get_hd(v{})", v.0).expect("fmt");
        }
        IrOp::GetTl(v) => {
            write!(out, "get_tl(v{})", v.0).expect("fmt");
        }
        IrOp::ConsCell { head } => {
            write!(out, "cons_cell(v{})", head.0).expect("fmt");
        }
        IrOp::MakeCons { head, tail } => {
            write!(out, "make_cons(v{}, v{})", head.0, tail.0).expect("fmt");
        }
        IrOp::GetTupleElement { tuple, index } => {
            write!(out, "get_tuple_element(v{}, {index})", tuple.0).expect("fmt");
        }
        IrOp::MakeTuple(elems) => {
            write!(out, "make_tuple({})", fmt_vals(elems)).expect("fmt");
        }
        IrOp::Arith {
            op,
            lhs,
            rhs,
            reexec,
            ..
        } => {
            write!(out, "{op:?}(v{}, v{})", lhs.0, rhs.0).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::MulAdd {
            lhs,
            rhs,
            addend,
            reexec,
        } => {
            write!(out, "mul_add(v{}, v{}, v{})", lhs.0, rhs.0, addend.0).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::UnaryArith {
            op, src, reexec, ..
        } => {
            write!(out, "{op:?}(v{})", src.0).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::PureBif { op, args, reexec } => {
            write!(out, "bif_{op:?}({})", fmt_vals(args)).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::GuardBif {
            bif_fn,
            args,
            reexec,
        } => {
            write!(out, "guard_bif({bif_fn:#x}; {})", fmt_vals(args)).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::CallLocal {
            target_label,
            is_self,
            args,
        } => {
            let tag = if *is_self { " [self]" } else { "" };
            write!(out, "call_local L{target_label}{tag}({})", fmt_vals(args)).expect("fmt");
        }
        IrOp::CallExt {
            export,
            is_self,
            args,
        } => {
            let tag = if *is_self { " [self]" } else { "" };
            write!(out, "call_ext exp({export}){tag}({})", fmt_vals(args)).expect("fmt");
        }
        IrOp::CallLightBif { export, args, .. } => {
            write!(out, "call_light_bif exp({export})({})", fmt_vals(args)).expect("fmt");
        }
        IrOp::CallFun { fun_val, args, tag } => {
            if let Some(t) = tag {
                write!(
                    out,
                    "call_fun2[{}](v{}; {})",
                    fmt_const(*t, atom_name),
                    fun_val.0,
                    fmt_vals(args)
                )
                .expect("fmt");
            } else {
                write!(out, "call_fun(v{}; {})", fun_val.0, fmt_vals(args)).expect("fmt");
            }
        }
        IrOp::Apply {
            args,
            module,
            function,
        } => {
            if let Some(m) = module {
                write!(out, "apply(v{}, v{}; {})", m.0, function.0, fmt_vals(args)).expect("fmt");
            } else {
                write!(out, "apply_fun(v{}; {})", function.0, fmt_vals(args)).expect("fmt");
            }
        }
        IrOp::Send { dest, msg } => {
            write!(out, "send(v{}, v{})", dest.0, msg.0).expect("fmt");
        }
        IrOp::Yield => out.push_str("yield"),
        IrOp::ClearUniqMap => out.push_str("clear_uniq_map"),
        IrOp::BsStartMatch {
            src,
            live,
            heap_need,
            reexec,
        } => {
            write!(
                out,
                "bs_start_match(v{}, live={live}, heap={heap_need}w)",
                src.0
            )
            .expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsEnsureAtLeast {
            ctx,
            bits,
            unit,
            reexec,
            ..
        } => {
            write!(
                out,
                "bs_ensure_at_least(v{}, bits={bits}, unit={unit})",
                ctx.0
            )
            .expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsEnsureExactly {
            ctx, bits, reexec, ..
        } => {
            write!(out, "bs_ensure_exactly(v{}, bits={bits})", ctx.0).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsGetInteger {
            ctx,
            size,
            flags,
            live,
            heap_need,
            checked,
            reexec,
            ..
        } => {
            let chk = if *checked { "checked" } else { "unchecked" };
            write!(
                out,
                "bs_get_integer[{chk}, flags={flags:#x}, live={live}, heap={heap_need}w](v{}, {})",
                ctx.0,
                fmt_bs_size(*size)
            )
            .expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsGetBinary {
            ctx,
            size,
            unit,
            live,
            heap_need,
            checked,
            reexec,
            ..
        } => {
            let chk = if *checked { "checked" } else { "unchecked" };
            write!(
                out,
                "bs_get_binary[{chk}, unit={unit}, live={live}, heap={heap_need}w](v{}, {})",
                ctx.0,
                fmt_bs_size(*size)
            )
            .expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsGetBinaryAll {
            ctx,
            unit,
            live,
            heap_need,
            reexec,
            ..
        } => {
            write!(
                out,
                "bs_get_binary_all[unit={unit}, live={live}, heap={heap_need}w](v{})",
                ctx.0
            )
            .expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsGetTail {
            ctx,
            live,
            heap_need,
            ..
        } => {
            write!(
                out,
                "bs_get_tail[live={live}, heap={heap_need}w](v{})",
                ctx.0
            )
            .expect("fmt");
        }
        IrOp::BsGetFloat {
            ctx,
            size,
            flags,
            live,
            heap_need,
            reexec,
            ..
        } => {
            write!(
                out,
                "bs_get_float[flags={flags:#x}, live={live}, heap={heap_need}w](v{}, {})",
                ctx.0,
                fmt_bs_size(*size)
            )
            .expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsSkip {
            ctx,
            size,
            checked,
            reexec,
            ..
        } => {
            let chk = if *checked { "checked" } else { "unchecked" };
            write!(out, "bs_skip[{chk}](v{}, {})", ctx.0, fmt_bs_size(*size)).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsMatchEq {
            ctx,
            bits,
            value,
            reexec,
            ..
        } => {
            write!(out, "bs_match_eq(v{}, bits={bits}, val={value:#x})", ctx.0).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsMatchString {
            ctx,
            bits,
            str_offset,
            reexec,
            ..
        } => {
            write!(
                out,
                "bs_match_string(v{}, bits={bits}, str={str_offset})",
                ctx.0
            )
            .expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsCursorLoad { ctx } => {
            write!(out, "bs_cursor_load(v{})", ctx.0).expect("fmt");
        }
        IrOp::BsCursorCommit { ctx, cursor } => {
            write!(out, "bs_cursor_commit(v{}, v{})", ctx.0, cursor.0).expect("fmt");
        }
        IrOp::BsGetPosition { ctx, .. } => {
            write!(out, "bs_get_position(v{})", ctx.0).expect("fmt");
        }
        IrOp::BsSetPosition { ctx, pos, .. } => {
            write!(out, "bs_set_position(v{}, v{})", ctx.0, pos.0).expect("fmt");
        }
        IrOp::BsGetUtf8 { ctx, reexec, .. } => {
            write!(out, "bs_get_utf8(v{})", ctx.0).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsSkipUtf8 { ctx, reexec, .. } => {
            write!(out, "bs_skip_utf8(v{})", ctx.0).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsGetUtf16 {
            ctx, flags, reexec, ..
        } => {
            write!(out, "bs_get_utf16[flags={flags:#x}](v{})", ctx.0).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsSkipUtf16 {
            ctx, flags, reexec, ..
        } => {
            write!(out, "bs_skip_utf16[flags={flags:#x}](v{})", ctx.0).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsValidateUnicodeRetract {
            val, ctx, reexec, ..
        } => {
            write!(out, "bs_validate_unicode_retract(v{}, v{})", val.0, ctx.0).expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsCreateBin {
            alloc,
            live,
            segments,
            reexec,
        } => {
            write!(
                out,
                "bs_create_bin[alloc={alloc}, live={live}, segs={}]",
                segments.len()
            )
            .expect("fmt");
            if let Some(r) = reexec {
                write!(out, " -> R{}", r.0).expect("fmt");
            }
        }
        IrOp::BsInitWritable { size } => {
            write!(out, "bs_init_writable(v{})", size.0).expect("fmt");
        }
    }
}

fn fmt_bs_size(size: BsSize) -> String {
    match size {
        BsSize::ConstBits(bits) => format!("{bits}b"),
        BsSize::Dynamic { size, unit } => format!("v{}*{unit}b", size.0),
    }
}

fn fmt_term(out: &mut String, term: &Terminator, atom_name: &impl Fn(u64) -> Option<String>) {
    use fmt::Write;
    match term {
        Terminator::Jump(b) => {
            write!(out, "jump B{}", b.0).expect("fmt");
        }
        Terminator::Branch {
            test,
            args,
            then_bb,
            else_bb,
        } => {
            write!(
                out,
                "branch {} ? B{} : B{}",
                fmt_test(*test, args, atom_name),
                then_bb.0,
                else_bb.0
            )
            .expect("fmt");
        }
        Terminator::GuardFailBranch { ok_bb, fail_bb } => {
            write!(out, "guard_fail_branch ok=B{} fail=B{}", ok_bb.0, fail_bb.0).expect("fmt");
        }
        Terminator::Switch {
            src,
            kind,
            cases,
            default,
        } => {
            write!(out, "switch[{kind:?}](v{}) [", src.0).expect("fmt");
            for (i, &(c, b)) in cases.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write!(out, "{}=>B{}", fmt_const(c, atom_name), b.0).expect("fmt");
            }
            match default {
                SwitchDefault::Block(b) => {
                    write!(out, "] default B{}", b.0).expect("fmt");
                }
                SwitchDefault::Exit(r) => {
                    write!(out, "] default -> R{}", r.0).expect("fmt");
                }
            }
        }
        Terminator::Return(v) => {
            write!(out, "return v{}", v.0).expect("fmt");
        }
        Terminator::TailCallLocal {
            target_label,
            recursive,
            args,
        } => {
            let tag = if *recursive { " [recursive]" } else { "" };
            write!(
                out,
                "tail_call_local L{target_label}{tag}({})",
                fmt_vals(args)
            )
            .expect("fmt");
        }
        Terminator::TailCallExt { export, args } => {
            write!(out, "tail_call_ext exp({export})({})", fmt_vals(args)).expect("fmt");
        }
        Terminator::TailCallBifMfa {
            module,
            function,
            arity,
            args,
        } => {
            let m = atom_name(*module).unwrap_or_else(|| format!("{module:#x}"));
            let f = atom_name(*function).unwrap_or_else(|| format!("{function:#x}"));
            write!(out, "tail_call_bif_mfa {m}:{f}/{arity}({})", fmt_vals(args)).expect("fmt");
        }
        Terminator::TailCallFun { fun_val, args, tag } => {
            if let Some(t) = tag {
                write!(
                    out,
                    "tail_call_fun2[{}](v{}; {})",
                    fmt_const(*t, atom_name),
                    fun_val.0,
                    fmt_vals(args)
                )
                .expect("fmt");
            } else {
                write!(out, "tail_call_fun(v{}; {})", fun_val.0, fmt_vals(args)).expect("fmt");
            }
        }
        Terminator::TailApply {
            args,
            module,
            function,
        } => {
            if let Some(m) = module {
                write!(
                    out,
                    "tail_apply(v{}, v{}; {})",
                    m.0,
                    function.0,
                    fmt_vals(args)
                )
                .expect("fmt");
            } else {
                write!(out, "tail_apply_fun(v{}; {})", function.0, fmt_vals(args)).expect("fmt");
            }
        }
        Terminator::ExitToBaseline { reexec, reason } => {
            write!(out, "exit_to_baseline {reason:?} -> R{}", reexec.0).expect("fmt");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smallvec::smallvec;

    #[test]
    fn verify_rejects_guard_across_impure_op() {
        let v0 = ValueId(0);
        let v1 = ValueId(1);
        let r0 = ReexecId(0);
        let ir = FunctionIr {
            module: 0,
            function: 0,
            arity: 1,
            func_label: 1,
            entry_label: 2,
            entry: BlockId(0),
            self_loop_head: None,
            cons_loop: None,
            params: vec![(0, v0)],
            consts: Vec::new(),
            values: vec![
                ValueInfo {
                    kind: ValueKind::Tagged,
                    type_index: 0,
                    ty: TypeFact::ANY,
                },
                ValueInfo {
                    kind: ValueKind::Tagged,
                    type_index: 0,
                    ty: TypeFact::ANY,
                },
            ],
            reexecs: vec![ReexecPoint {
                id: r0,
                kind: ReexecKind::RegionEntry,
                block: BlockId(0),
                baseline_pc: 16,
                fcalls_delta: 1,
                frame_size: 0,
                regs: smallvec![(0, v0)],
                cached: SmallVec::new(),
            }],
            blocks: vec![Block {
                id: BlockId(0),
                beam_label: Some(2),
                is_loop_header: false,
                facts: SmallVec::new(),
                phis: Vec::new(),
                insts: vec![
                    IrInst {
                        dst: None,
                        op: IrOp::Reexec(r0),
                        baseline_pc: 16,
                    },
                    IrInst {
                        dst: Some(v1),
                        op: IrOp::CallExt {
                            export: 0,
                            is_self: false,
                            args: smallvec![v0],
                        },
                        baseline_pc: 32,
                    },
                    // Missing ReexecPoint after CallExt! Guard must NOT refer back to R0.
                    IrInst {
                        dst: None,
                        op: IrOp::Guard {
                            test: TestOp::IsInteger,
                            args: smallvec![v1],
                            reexec: r0,
                        },
                        baseline_pc: 48,
                    },
                ],
                term: Terminator::Return(v1),
                removed_checks: 0,
            }],
        };
        assert_eq!(
            ir.verify(),
            Err(VerifyError::ImpureBetweenReexecAndGuard {
                reexec: r0,
                guard_block: BlockId(0),
                guard_inst: 2,
            })
        );
    }
}
