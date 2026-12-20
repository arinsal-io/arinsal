//! Label-aware AArch64 code buffer with branch veneers and a literal pool.
//! Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp label and stub handling, OTP-29.1.1.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::fmt;
use std::hash::{BuildHasherDefault, Hasher};

use crate::enc::{Cond, Emitter, EncodeError, Gpr, VecReg};
pub use arinsal_asmjit::Logger;

/// Maximum byte interval between checks for code stubs.
pub const STUB_CHECK_INTERVAL: usize = 4 << 10;
const STUB_CHECK_INTERVAL_UNREACHABLE: usize = STUB_CHECK_INTERVAL - 128;
const TB_RANGE: i64 = 1 << 15;
const COND_RANGE: i64 = 1 << 20;
/// Reach of an 8-byte literal load: ERTS embeds constants with `disp32K`.
const LITERAL_RANGE: i64 = TB_RANGE;
const BRANCH_RANGE: i64 = 1 << 27;
// Port of erts/emulator/asmjit/core/codeholder.cpp (CodeHolder::grow_buffer), OTP-29.1.1.
// Its first allocation is 16 KiB minus three 32-byte allocator overheads.
const CODE_BUFFER_INITIAL_BYTES: usize = (16 << 10) - 3 * 32;

/// Hasher for label ids: a label is a dense `u32`, and SipHash costs more than the lookups it
/// guards (every branch and every bind looks one up).
#[derive(Default, Clone, Copy)]
pub struct LabelHasher(u64);

impl Hasher for LabelHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    fn write_u64(&mut self, value: u64) {
        // Literal values are addresses and constants with low zero bits: fold the high half down.
        let hash = value.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = hash ^ (hash >> 32);
    }
    fn write_u32(&mut self, value: u32) {
        self.0 = u64::from(value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

/// A map keyed by a dense `u32` id (a BEAM label or lambda index).
pub type IdMap<V> = HashMap<u32, V, BuildHasherDefault<LabelHasher>>;

/// A map keyed by label.
pub type LabelMap<V> = HashMap<Label, V, BuildHasherDefault<LabelHasher>>;

/// The bound offset of each label of a [`CodeBuffer`]. Label ids are dense, so a vector indexed
/// by the id does what asmjit's label-entry array does, without hashing.
#[derive(Clone, Debug, Default)]
pub struct LabelTable {
    offsets: Vec<usize>,
    relocations: Vec<(usize, Label)>,
}

const UNBOUND: usize = usize::MAX;

impl LabelTable {
    /// Relocates the text section's embedded addresses against the executable base.
    // Port of erts/emulator/asmjit/core/codeholder.cpp (relocate_to_base), OTP-29.1.1.
    pub fn relocate(&self, text: &mut [u32], base: usize) {
        for &(site, label) in &self.relocations {
            let address = base + self[&label];
            Self::write_address(text, site, address);
        }
    }

    /// Writes an absolute address at an embedded word's byte offset in the text section.
    // Port of erts/emulator/asmjit/core/codeholder.cpp (relocate_to_base), OTP-29.1.1.
    pub fn write_address(text: &mut [u32], site: usize, address: usize) {
        let word = site / 4;
        text[word] = address as u32;
        text[word + 1] = ((address as u64) >> 32) as u32;
    }

    /// The offset `label` is bound at.
    pub fn get(&self, label: &Label) -> Option<&usize> {
        self.offsets
            .get(label.0 as usize)
            .filter(|offset| **offset != UNBOUND)
    }

    /// Whether `label` is bound.
    pub fn contains_key(&self, label: &Label) -> bool {
        self.get(label).is_some()
    }

    /// The bound labels and their offsets, in label order.
    pub fn iter(&self) -> impl Iterator<Item = (Label, usize)> + '_ {
        self.offsets
            .iter()
            .enumerate()
            .filter(|(_, offset)| **offset != UNBOUND)
            .map(|(id, offset)| (Label(id as u32), *offset))
    }

    /// Number of bound labels.
    pub fn len(&self) -> usize {
        self.iter().count()
    }

    /// Whether no label is bound.
    pub fn is_empty(&self) -> bool {
        self.iter().next().is_none()
    }
}

impl std::ops::Index<&Label> for LabelTable {
    type Output = usize;
    fn index(&self, label: &Label) -> &usize {
        self.get(label).expect("label is bound")
    }
}

/// Opaque label allocated by [`CodeBuffer`].
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Label(u32);

/// `Label()`: the invalid label (`Globals::kInvalidId`); using it goes to the error handler.
// Port of erts/emulator/asmjit/core/operand.h (Label::Label), OTP-29.1.1.
impl Default for Label {
    fn default() -> Self {
        Self(u32::MAX)
    }
}

/// Maximum displacement class used when resolving a BEAM label to a nearby veneer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BranchReach {
    /// Conservative reach for a label that will be used later or with an unknown branch type.
    DispUnknown,
    /// `tbz`, `tbnz`, or an 8-byte literal load.
    Disp32K,
    /// `b.cond`, `cbz`, `cbnz`, or `adr`.
    Disp1MB,
    /// `b` or `bl`.
    Disp128MB,
}

impl BranchReach {
    fn bytes(self) -> i64 {
        match self {
            Self::DispUnknown => TB_RANGE - 4 - STUB_CHECK_INTERVAL as i64,
            Self::Disp32K => TB_RANGE - 4,
            Self::Disp1MB => COND_RANGE - 4,
            Self::Disp128MB => BRANCH_RANGE - 4,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct PendingVeneer {
    latest_offset: usize,
    anchor: Label,
    target: Label,
}

impl Ord for PendingVeneer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.latest_offset, self.anchor, self.target).cmp(&(
            other.latest_offset,
            other.anchor,
            other.target,
        ))
    }
}

impl PartialOrd for PendingVeneer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Failure while building or finalizing a code buffer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BufferError {
    /// An instruction could not be encoded.
    Encode(EncodeError),
    /// The label was already bound.
    AlreadyBound(Label),
    /// A label does not belong to the unresolved label set.
    InvalidLabel(Label),
    /// A finalized branch could not reach its target or veneer.
    BranchOutOfRange { from: usize, to: usize },
    /// An ADR target is beyond its signed 21-bit byte displacement.
    AdrOutOfRange { from: usize, to: usize },
    /// An unresolved label remained at finish.
    UnboundLabel(Label),
    /// The code contains absolute label relocations and needs a load address.
    NeedsRelocation,
}

impl fmt::Display for BufferError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for BufferError {}
impl From<EncodeError> for BufferError {
    fn from(value: EncodeError) -> Self {
        Self::Encode(value)
    }
}

#[derive(Clone, Copy, Debug)]
enum BranchKind {
    B,
    Bl,
    Cond(Cond),
    Cbz(Gpr),
    Cbnz(Gpr),
    Tbz(Gpr, u8),
    Tbnz(Gpr, u8),
    Adr(Gpr),
    Literal(Gpr),
    FloatLiteral(VecReg),
}

impl BranchKind {
    fn reach(self) -> i64 {
        match self {
            Self::Tbz(..) | Self::Tbnz(..) => TB_RANGE,
            Self::Cond(..)
            | Self::Cbz(..)
            | Self::Cbnz(..)
            | Self::Literal(_)
            | Self::FloatLiteral(_) => COND_RANGE,
            Self::B | Self::Bl => BRANCH_RANGE,
            Self::Adr(..) => 1 << 20,
        }
    }
    fn is_control(self) -> bool {
        !matches!(
            self,
            Self::Adr(_) | Self::Literal(_) | Self::FloatLiteral(_)
        )
    }
}

#[derive(Clone, Debug)]
struct Fixup {
    site: usize,
    label: Label,
    kind: BranchKind,
    veneer: Option<usize>,
    resolved: bool,
    /// The next unresolved branch to the same label (`NO_FIXUP` ends the list), the way the
    /// fixups of an asmjit label entry form a linked list.
    next: u32,
}

const NO_FIXUP: u32 = u32::MAX;

/// `label_flags`: a BEAM label whose branches go through veneer resolution.
const LABEL_BEAM: u8 = 1;
/// `label_flags`: the anchor of a pending veneer, bound by the flush that emits it.
const LABEL_ANCHOR: u8 = 2;

/// Whether the earliest load of a pending constant reaches the stub flush cutoff.
fn literal_is_due(literal: &Literal, effective_offset: usize) -> bool {
    literal.first.0 + (LITERAL_RANGE - 4) as usize <= effective_offset
}

/// The identity of a pool constant, as erts keys `_constants` by `ArgVal` (its type and value):
/// a plain word, or a word the loader patches after code allocation (a literal, an import's
/// export, a lambda, a string), named by the caller's kind tag and table index.
// Port of erts/emulator/beam/jit/arm/beam_asm.hpp (BeamModuleAssembler::_constants, Constant),
// OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Constant {
    /// `ArgImmed` / `ArgWord`: the value is the payload.
    Word(u64),
    /// `ArgLabel`: the address of a label in the module text.
    Label(Label),
    /// `ArgLiteral` / `ArgExport` / `ArgLambda` / `ArgBytePtr`: patched once placed.
    Patched {
        /// The caller's `ArgVal::Type` tag.
        kind: u8,
        /// The index into the caller's table of that kind.
        index: u64,
    },
}

impl std::hash::Hash for Constant {
    // One `write_u64`, as `LabelHasher` keeps only the last word it is given.
    fn hash<H: Hasher>(&self, state: &mut H) {
        state.write_u64(match *self {
            Self::Word(value) => value,
            Self::Label(label) => u64::from(label.0),
            Self::Patched { kind, index } => !(index << 3 | u64::from(kind)),
        });
    }
}

/// A pending literal: the loads waiting for its pool entry. Most have one, which needs no
/// allocation.
#[derive(Clone, Debug)]
struct Literal {
    first: (usize, Gpr),
    more: Vec<(usize, Gpr)>,
    key: Constant,
    value: u64,
    relocation: Option<usize>,
}

impl Literal {
    fn sites(&self) -> impl Iterator<Item = (usize, Gpr)> + '_ {
        std::iter::once(self.first).chain(self.more.iter().copied())
    }
}

/// AArch64 code builder. Offsets returned by [`label_offset`](Self::label_offset) are bytes.
#[derive(Debug)]
pub struct CodeBuffer {
    emitter: Emitter,
    next_label: u32,
    labels: LabelTable,
    /// `LABEL_BEAM` / `LABEL_ANCHOR` per label id: label ids are dense, so a byte per label does
    /// what asmjit's label entry does, without hashing on every branch.
    label_flags: Vec<u8>,
    veneers: LabelMap<Vec<PendingVeneer>>,
    pending_veneers: BinaryHeap<Reverse<PendingVeneer>>,
    /// Branches in emission order; a resolved one stays as a tombstone so the indices of
    /// `waiting` and `pending_branches` hold, until no branch is unresolved.
    fixups: Vec<Fixup>,
    /// The number of unresolved entries of `fixups`.
    unresolved: usize,
    /// `(site + reach, fixup index)` of the pending control branches to a plain label, ordered by
    /// deadline like erts' `_pending_veneers` (`latestOffset`): a flush looks at the top.
    pending_branches: BinaryHeap<Reverse<(usize, u32)>>,
    /// The newest unresolved branch to each label; the older ones follow through `Fixup::next`.
    waiting: Vec<u32>,
    /// The pending constants in the order of their first load, which is the order of their
    /// deadlines (loads are emitted at growing offsets): a flush pops from the front, as it
    /// pops erts' `_pending_constants`.
    literals: VecDeque<Literal>,
    /// The number of constants popped from the front of `literals`: `pending_literals` holds
    /// absolute indices.
    literals_base: usize,
    /// Pending payloads patched after code allocation, kept separate from constants just like
    /// BeamModuleAssembler keeps embedded labels separate from constants.
    literal_relocations_pending: Vec<Literal>,
    literal_relocations: Vec<Option<usize>>,
    /// Absolute index (`literals_base` + position) of the pending literal of a constant.
    pending_literals: HashMap<Constant, usize, BuildHasherDefault<LabelHasher>>,
    /// The offset of the last pool entry emitted for a constant: the entries only move forward,
    /// so when it is out of reach of a load, so are the older ones.
    literal_sites: HashMap<Constant, usize, BuildHasherDefault<LabelHasher>>,
    last_unreachable_offset: usize,
    last_check: usize,
    /// The fixups a flush turns into veneers, kept between flushes.
    due_fixups: Vec<usize>,
    /// The logger attached to the CodeHolder.
    logger: Option<Logger>,
    /// The names of named labels, filled only by [`Self::new_named_label`] (asmjit's label
    /// entry name).
    label_names: Vec<Option<String>>,
    /// The first failure [`Self::handle_error`] reported, retained for every `finish` call.
    error: Option<BufferError>,
}

impl CodeBuffer {
    /// Creates an empty code buffer.
    pub fn new() -> Self {
        Self::default()
    }
    /// Returns the current byte offset.
    pub fn offset(&self) -> usize {
        self.emitter.len() * 4
    }
    /// Allocates a new unbound label.
    pub fn new_label(&mut self) -> Label {
        let label = Label(self.next_label);
        self.next_label = self.next_label.checked_add(1).expect("label id exhausted");
        self.labels.offsets.push(UNBOUND);
        self.label_flags.push(0);
        self.waiting.push(NO_FIXUP);
        label
    }
    /// Allocates a new unbound label named `name`; the listing shows the name where it is bound.
    // Port of erts/emulator/asmjit/core/codeholder.cpp (CodeHolder::new_named_label_id),
    // OTP-29.1.1.
    pub fn new_named_label(&mut self, name: impl Into<String>) -> Label {
        let label = self.new_label();
        let index = label.0 as usize;
        if self.label_names.len() <= index {
            self.label_names.resize(index + 1, None);
        }
        self.label_names[index] = Some(name.into());
        label
    }

    /// Returns a label's bound byte offset, if bound.
    pub fn label_offset(&self, label: Label) -> Option<usize> {
        self.labels.get(&label).copied()
    }

    /// Routes branches to a BEAM or fragment dispatch label through veneer resolution.
    pub fn mark_beam_label(&mut self, label: Label) {
        self.label_flags[label.0 as usize] |= LABEL_BEAM;
    }

    /// Returns a BEAM label directly when it is near, or a queued anchor within `reach`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:650-722
    // (resolve_beam_label / resolve_label), OTP-29.1.1.
    pub fn resolve_beam_label(&mut self, target: Label, reach: BranchReach) -> Label {
        let offset = self.offset() as i64;
        let displacement = reach.bytes();
        let min_offset = offset - displacement;
        let max_offset = offset + displacement;
        if let Some(target_offset) = self.label_offset(target)
            && target_offset as i64 >= min_offset
        {
            return target;
        }
        if let Some(veneers) = self.veneers.get(&target) {
            for veneer in veneers {
                if let Some(veneer_offset) = self.label_offset(veneer.anchor) {
                    if (min_offset..=max_offset).contains(&(veneer_offset as i64)) {
                        return veneer.anchor;
                    }
                } else if (veneer.latest_offset as i64) <= max_offset {
                    return veneer.anchor;
                }
            }
        }
        let veneer = PendingVeneer {
            latest_offset: max_offset as usize,
            anchor: self.new_label(),
            target,
        };
        self.label_flags[veneer.anchor.0 as usize] |= LABEL_ANCHOR;
        self.veneers.entry(target).or_default().push(veneer);
        self.pending_veneers.push(Reverse(veneer));
        veneer.anchor
    }
    /// Returns all currently bound labels and their byte offsets.
    pub fn label_offsets(&self) -> &LabelTable {
        &self.labels
    }

    /// Binds a label at the current offset and resolves waiting fixups.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:565-610, OTP-29.1.1
    fn try_bind(&mut self, label: Label) -> Result<(), BufferError> {
        if label.0 >= self.next_label {
            return Err(BufferError::InvalidLabel(label));
        }
        if self.labels.contains_key(&label) {
            return Err(BufferError::AlreadyBound(label));
        }
        // OTP binds each waiting veneer anchor at the target's address when the BEAM label is
        // reached. This keeps forward branches direct when the label turned out to be nearby.
        let mut index = 0;
        while let Some(veneer) = self
            .veneers
            .get(&label)
            .and_then(|veneers| veneers.get(index))
            .copied()
        {
            index += 1;
            if self.label_offset(veneer.anchor).is_none() {
                assert!(self.offset() <= veneer.latest_offset);
                self.try_bind(veneer.anchor)?;
            }
        }
        let offset = self.offset();
        self.labels.offsets[label.0 as usize] = offset;
        // Only the branches waiting for this label: scanning every pending branch per bind is
        // quadratic in the size of a module.
        let mut next = std::mem::replace(&mut self.waiting[label.0 as usize], NO_FIXUP);
        while next != NO_FIXUP {
            let fixup = &mut self.fixups[next as usize];
            fixup.resolved = true;
            self.unresolved -= 1;
            let (site, kind, veneer) = (fixup.site, fixup.kind, fixup.veneer);
            next = fixup.next;
            self.patch(site, kind, veneer.unwrap_or(offset))?;
        }
        if self.unresolved == 0 {
            // Every `waiting` list is empty: the tombstones and their deadlines are dead.
            self.fixups.clear();
            self.pending_branches.clear();
        }
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:650-722
    // (resolve_beam_label / resolve_label), OTP-29.1.1.
    fn emit_branch(&mut self, label: Label, kind: BranchKind) -> Result<(), BufferError> {
        let label = if kind.is_control() && self.label_flags[label.0 as usize] & LABEL_BEAM != 0 {
            let reach = match kind {
                BranchKind::Tbz(..) | BranchKind::Tbnz(..) => BranchReach::Disp32K,
                BranchKind::Cond(..) | BranchKind::Cbz(..) | BranchKind::Cbnz(..) => {
                    BranchReach::Disp1MB
                }
                BranchKind::B | BranchKind::Bl => BranchReach::Disp128MB,
                BranchKind::Adr(_) | BranchKind::Literal(_) | BranchKind::FloatLiteral(_) => {
                    unreachable!()
                }
            };
            self.resolve_beam_label(label, reach)
        } else {
            label
        };
        self.emit_branch_raw(label, kind)
    }

    fn emit_branch_raw(&mut self, label: Label, kind: BranchKind) -> Result<(), BufferError> {
        if label.0 >= self.next_label {
            return Err(BufferError::InvalidLabel(label));
        }
        let site = self.offset();
        // The branch is encoded straight into the buffer: a scratch emitter would cost a heap
        // allocation per branch.
        let e = &mut self.emitter;
        match kind {
            BranchKind::B => e.b(0)?,
            BranchKind::Bl => e.bl(0)?,
            BranchKind::Cond(c) => e.b_cond(c, 0)?,
            BranchKind::Cbz(r) => e.cbz(r, 0)?,
            BranchKind::Cbnz(r) => e.cbnz(r, 0)?,
            BranchKind::Tbz(r, b) => e.tbz(r, b, 0)?,
            BranchKind::Tbnz(r, b) => e.tbnz(r, b, 0)?,
            BranchKind::Adr(r) => e.adr(r, 0)?,
            BranchKind::Literal(r) => e.ldr_literal(r, 0)?,
            BranchKind::FloatLiteral(r) => e.ldr_d_literal(r, 0)?,
        }
        if let Some(&target) = self.labels.get(&label) {
            if kind.is_control() && !branch_fits(kind, site, target) {
                let after = self.new_label();
                self.emit_branch(after, BranchKind::B)?;
                let veneer = self.offset();
                self.patch(site, kind, veneer)?;
                self.emit_veneer(label)?;
                self.try_bind(after)?;
            } else {
                self.patch(site, kind, target)?;
            }
        } else {
            let previous = std::mem::replace(
                &mut self.waiting[label.0 as usize],
                self.fixups.len() as u32,
            );
            if kind.is_control() && self.label_flags[label.0 as usize] & LABEL_ANCHOR == 0 {
                let deadline = site.saturating_add(kind.reach() as usize);
                self.pending_branches
                    .push(Reverse((deadline, self.fixups.len() as u32)));
            }
            self.unresolved += 1;
            self.fixups.push(Fixup {
                site,
                label,
                kind,
                veneer: None,
                resolved: false,
                next: previous,
            });
        }
        Ok(())
    }

    /// Emits `b label`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:664-723, OTP-29.1.1
    fn try_b(&mut self, label: Label) -> Result<(), BufferError> {
        self.emit_branch(label, BranchKind::B)
    }
    /// Emits `bl label`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:664-723, OTP-29.1.1
    fn try_bl(&mut self, label: Label) -> Result<(), BufferError> {
        self.emit_branch(label, BranchKind::Bl)
    }
    /// Emits `b.cond label`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:664-723, OTP-29.1.1
    fn try_b_cond(&mut self, cond: Cond, label: Label) -> Result<(), BufferError> {
        self.emit_branch(label, BranchKind::Cond(cond))
    }
    /// Emits `cbz reg, label`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:664-723, OTP-29.1.1
    fn try_cbz(&mut self, reg: Gpr, label: Label) -> Result<(), BufferError> {
        self.emit_branch(label, BranchKind::Cbz(reg))
    }
    /// Emits `cbnz reg, label`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:664-723, OTP-29.1.1
    fn try_cbnz(&mut self, reg: Gpr, label: Label) -> Result<(), BufferError> {
        self.emit_branch(label, BranchKind::Cbnz(reg))
    }
    /// Emits `tbz reg, bit, label`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:664-723, OTP-29.1.1
    fn try_tbz(&mut self, reg: Gpr, bit: u8, label: Label) -> Result<(), BufferError> {
        self.emit_branch(label, BranchKind::Tbz(reg, bit))
    }
    /// Emits `tbnz reg, bit, label`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:664-723, OTP-29.1.1
    fn try_tbnz(&mut self, reg: Gpr, bit: u8, label: Label) -> Result<(), BufferError> {
        self.emit_branch(label, BranchKind::Tbnz(reg, bit))
    }
    /// Emits `adr reg, label`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:771-780, OTP-29.1.1
    fn try_adr(&mut self, reg: Gpr, label: Label) -> Result<(), BufferError> {
        self.emit_branch(label, BranchKind::Adr(reg))
    }

    /// Emits a literal load, deduplicating an identical register/value pair.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:736-769, OTP-29.1.1
    fn try_ldr_literal(&mut self, reg: Gpr, value: u64) -> Result<(), BufferError> {
        self.ldr_constant(reg, Constant::Word(value), value)
            .map(|_| ())
    }

    /// Emits the load of a constant the caller patches once the code is placed
    /// (`a.ldr(reg, embed_constant(arg, disp32K))` of an `ArgLiteral`, `ArgExport`, `ArgLambda`
    /// or `ArgBytePtr`). A new pool entry returns its relocation id, whose offset
    /// [`finish_with_labels_and_relocations`](Self::finish_with_labels_and_relocations) reports
    /// and whose payload the caller patches; a load reusing a reachable entry returns `None`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:735-768 (embed_constant) and
    // 939-981 (emit_constant: the patch is recorded per emitted constant), OTP-29.1.1.
    fn try_ldr_patched_constant(
        &mut self,
        reg: Gpr,
        kind: u8,
        index: u64,
    ) -> Result<Option<usize>, BufferError> {
        self.ldr_constant(reg, Constant::Patched { kind, index }, 0)
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:735-768 (embed_constant),
    // OTP-29.1.1.
    fn ldr_constant(
        &mut self,
        reg: Gpr,
        key: Constant,
        value: u64,
    ) -> Result<Option<usize>, BufferError> {
        let site = self.offset();
        self.emitter.ldr_literal(reg, 0)?;
        if let Some(&offset) = self
            .literal_sites
            .get(&key)
            .filter(|&&p| (p as i64 - site as i64).abs() <= LITERAL_RANGE - 4)
        {
            self.patch(site, BranchKind::Literal(reg), offset)?;
            return Ok(None);
        }
        if let Some(&index) = self.pending_literals.get(&key) {
            self.literals[index - self.literals_base]
                .more
                .push((site, reg));
            return Ok(None);
        }
        let relocation = matches!(key, Constant::Patched { .. }).then(|| {
            self.literal_relocations.push(None);
            self.literal_relocations.len() - 1
        });
        self.pending_literals
            .insert(key, self.literals_base + self.literals.len());
        self.literals.push_back(Literal {
            first: (site, reg),
            more: Vec::new(),
            key,
            value,
            relocation,
        });
        Ok(relocation)
    }

    /// Emits a literal load whose payload is filled after code allocation.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:736-769 (embed_label), OTP-29.1.1.
    pub fn ldr_literal_reloc(&mut self, reg: Gpr) -> usize {
        let site = self.offset();
        if let Err(error) = self.emitter.ldr_literal(reg, 0) {
            self.handle_error(error.into());
        }
        let id = self.literal_relocations.len();
        self.literal_relocations.push(None);
        self.literal_relocations_pending.push(Literal {
            first: (site, reg),
            more: Vec::new(),
            key: Constant::Word(0),
            value: 0,
            relocation: Some(id),
        });
        id
    }

    /// Emits an instruction through the underlying encoder.
    fn try_emit<F>(&mut self, encode: F) -> Result<(), BufferError>
    where
        F: FnOnce(&mut Emitter) -> Result<(), EncodeError>,
    {
        encode(&mut self.emitter)?;
        Ok(())
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn bind(&mut self, label: Label) {
        match self.try_bind(label) {
            Ok(()) if self.logger.is_some() => self.log_bound_label(label),
            Ok(()) => {}
            Err(error) => self.handle_error(error),
        }
    }

    /// The logger's `name:` line for a bound label (`L<id>:` for an unnamed one).
    // Port of erts/emulator/asmjit/core/formatter.cpp (Formatter::format_label), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    fn log_bound_label(&mut self, label: Label) {
        let name = self
            .label_names
            .get(label.0 as usize)
            .and_then(Option::as_deref);
        let line = match name {
            Some(name) => format!("{name}:\n"),
            None => format!("L{}:\n", label.0),
        };
        if let Some(logger) = &mut self.logger {
            logger.log(&line);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn b(&mut self, label: Label) {
        if let Err(error) = self.try_b(label) {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn bl(&mut self, label: Label) {
        if let Err(error) = self.try_bl(label) {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn b_cond(&mut self, cond: Cond, label: Label) {
        if let Err(error) = self.try_b_cond(cond, label) {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn cbz(&mut self, reg: Gpr, label: Label) {
        if let Err(error) = self.try_cbz(reg, label) {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn cbnz(&mut self, reg: Gpr, label: Label) {
        if let Err(error) = self.try_cbnz(reg, label) {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn tbz(&mut self, reg: Gpr, bit: u8, label: Label) {
        if let Err(error) = self.try_tbz(reg, bit, label) {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn tbnz(&mut self, reg: Gpr, bit: u8, label: Label) {
        if let Err(error) = self.try_tbnz(reg, bit, label) {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn adr(&mut self, reg: Gpr, label: Label) {
        if let Err(error) = self.try_adr(reg, label) {
            self.handle_error(error);
        }
    }

    /// Loads a D register from an inline constant bound to `label`.
    // Port of erts/emulator/beam/jit/arm/instr_float.cpp:37 (emit_check_float_error), OTP-29.1.1.
    pub fn ldr_d_label(&mut self, reg: VecReg, label: Label) {
        if let Err(error) = self.emit_branch_raw(label, BranchKind::FloatLiteral(reg)) {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn emit<F>(&mut self, encode: F)
    where
        F: FnOnce(&mut Emitter) -> Result<(), EncodeError>,
    {
        if let Err(error) = self.try_emit(encode) {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn check_pending_stubs(&mut self) {
        if let Err(error) = self.try_check_pending_stubs() {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn flush_stubs_before_function(&mut self) {
        if let Err(error) = self.try_flush_stubs_before_function() {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn flush_pending_stubs(&mut self, range: usize) {
        if let Err(error) = self.try_flush_pending_stubs(range) {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn ldr_literal(&mut self, reg: Gpr, value: u64) {
        if let Err(error) = self.try_ldr_literal(reg, value) {
            self.handle_error(error);
        }
    }

    /// Loads a module label through `embed_constant(ArgLabel, disp32K)`.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:735-768,948-949, OTP-29.1.1.
    pub fn ldr_label_constant(&mut self, reg: Gpr, label: Label) {
        if let Err(error) = self.ldr_constant(reg, Constant::Label(label), 0) {
            self.handle_error(error);
        }
    }

    /// Reports a failure to [`Self::handle_error`] instead of returning it (asmjit
    /// `report_error` with erts' error handler installed).
    pub fn ldr_patched_constant(&mut self, reg: Gpr, kind: u8, index: u64) -> Option<usize> {
        self.try_ldr_patched_constant(reg, kind, index)
            .unwrap_or_else(|error| {
                self.handle_error(error);
                None
            })
    }

    /// The error handler erts installs on its code holder (`code.set_error_handler(this)`):
    /// asmjit's `report_error` hands every assembler or label error to it, and emission goes
    /// on. A debug build stops on it (`ASSERT`), and the first one is kept for the `finish`
    /// calls, which fail with it as `codegen` fails when `flatten` does (`ERTS_ASSERT(!err)`
    /// for module code; a tier-2 region is rejected): no word an encoding failure left stale
    /// is installed.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:151-160 (BeamAssemblerCommon::
    // handleError) and erts/emulator/asmjit/core/emitter.cpp:124-136 (BaseEmitter::
    // _report_error), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    fn handle_error(&mut self, error: BufferError) {
        self.comment(&error.to_string());
        debug_assert!(false, "Failed to encode instruction: {error}");
        self.error.get_or_insert(error);
    }

    /// Attach the logger to the CodeHolder.
    // Port of erts/emulator/asmjit/core/codeholder.cpp (CodeHolder::set_logger), OTP-29.1.1.
    pub fn set_logger(&mut self, logger: Option<Logger>) {
        self.logger = logger;
    }

    /// `logger.file()`: whether a logger is attached.
    #[inline]
    pub fn has_logger(&self) -> bool {
        self.logger.is_some()
    }

    /// `comment(text)`: a `# text` line in the listing when a logger is attached.
    // Port of erts/emulator/beam/jit/beam_jit_common.hpp:94-99 (BeamAssemblerCommon::comment),
    // OTP-29.1.1.
    pub fn comment(&mut self, text: &str) {
        if let Some(logger) = &mut self.logger {
            logger.log(&format!("# {text}\n"));
        }
    }

    /// Access the logger attached to the CodeHolder.
    pub fn logger_mut(&mut self) -> Option<&mut Logger> {
        self.logger.as_mut()
    }

    /// Emits a raw word.
    pub fn word(&mut self, word: u32) {
        self.emitter.word(word);
    }

    /// Embeds a 64-bit data word without changing control-flow state.
    pub fn data_u64(&mut self, value: u64) {
        self.emitter.embed_uint64(value);
    }

    /// Aligns following embedded data to eight bytes.
    pub fn align_data_u64(&mut self) {
        self.align8();
    }

    /// Marks the current instruction as a control transfer before embedded data.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:869-875 (mark_unreachable), OTP-29.1.1.
    pub fn mark_unreachable(&mut self) {
        self.last_unreachable_offset = self.offset();
    }

    /// Returns whether no instruction has been emitted since the last unreachable mark.
    // Port of erts/emulator/beam/jit/arm/beam_asm.hpp:882-883 (is_unreachable), OTP-29.1.1.
    fn is_unreachable(&self) -> bool {
        self.offset() == self.last_unreachable_offset
    }

    /// Emits all stubs approaching their architecture reach limits.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:796-814, OTP-29.1.1
    fn try_check_pending_stubs(&mut self) -> Result<(), BufferError> {
        let offset = self.offset();
        let elapsed = offset - self.last_check;
        if elapsed > STUB_CHECK_INTERVAL
            || (self.is_unreachable() && elapsed > STUB_CHECK_INTERVAL_UNREACHABLE)
        {
            self.last_check = offset;
            self.try_flush_pending_stubs(STUB_CHECK_INTERVAL * 2)?;
        }
        if self.is_unreachable() {
            self.flush_label_relocations_unreachable()?;
        }
        Ok(())
    }

    /// Flushes every stub due within the next two check intervals and restarts the check
    /// interval here, so that no stub lands inside the function prologue that follows.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:788-794 (emit_i_flush_stubs),
    // OTP-29.1.1.
    fn try_flush_stubs_before_function(&mut self) -> Result<(), BufferError> {
        self.try_flush_pending_stubs(STUB_CHECK_INTERVAL * 2)?;
        self.last_check = self.offset();
        Ok(())
    }

    /// Emits pending relocated literals while control flow is unreachable.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:888-900 (flush_pending_labels),
    // OTP-29.1.1.
    fn flush_label_relocations_unreachable(&mut self) -> Result<(), BufferError> {
        let labels = std::mem::take(&mut self.literal_relocations_pending);
        for literal in labels {
            self.align8();
            let offset = self.offset();
            for (site, reg) in literal.sites() {
                self.patch(site, BranchKind::Literal(reg), offset)?;
            }
            self.emitter.embed_uint64(literal.value);
            self.literal_relocations[literal.relocation.expect("relocated literal")] = Some(offset);
        }
        Ok(())
    }

    /// Flushes veneers and constants whose remaining reach is within `range` bytes.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:816-900, OTP-29.1.1
    fn try_flush_pending_stubs(&mut self, range: usize) -> Result<(), BufferError> {
        let now = self.offset();
        // Nothing is due while even the earliest deadline is out of reach (erts keeps the stubs
        // ordered by deadline and looks at the first one).
        let stub_due = self
            .pending_branches
            .peek()
            .is_some_and(|Reverse((deadline, _))| deadline.saturating_sub(range) <= now);
        let mut effective_offset = now.saturating_add(range);
        let veneer_due = self
            .pending_veneers
            .peek()
            .is_some_and(|veneer| veneer.0.latest_offset <= effective_offset);
        let literal_due = self
            .literals
            .front()
            .is_some_and(|l| literal_is_due(l, effective_offset));
        let labels_pending = !self.literal_relocations_pending.is_empty();
        if !stub_due && !veneer_due && !literal_due && !labels_pending {
            return Ok(());
        }
        let mut due_fixups = std::mem::take(&mut self.due_fixups);
        due_fixups.clear();
        while let Some(&Reverse((deadline, index))) = self.pending_branches.peek() {
            if deadline.saturating_sub(range) > now {
                break;
            }
            self.pending_branches.pop();
            let fixup = &self.fixups[index as usize];
            if !fixup.resolved && fixup.veneer.is_none() {
                due_fixups.push(index as usize);
            }
        }
        // The veneers follow the order of the branches.
        due_fixups.sort_unstable();
        if due_fixups.is_empty() && !veneer_due && !literal_due && !labels_pending {
            self.due_fixups = due_fixups;
            return Ok(());
        }

        let mut after = None;
        if labels_pending {
            self.begin_stub_section(&mut after)?;
            self.flush_label_relocations_unreachable()?;
        }
        while self
            .pending_veneers
            .peek()
            .is_some_and(|veneer| veneer.0.latest_offset <= effective_offset)
        {
            let veneer = self.pending_veneers.pop().expect("peeked veneer").0;
            if self.label_offset(veneer.anchor).is_none() {
                self.begin_stub_section(&mut after)?;
                self.try_bind(veneer.anchor)?;
                self.emit_veneer(veneer.target)?;
                effective_offset = self.offset().saturating_add(range);
            }
        }
        for &idx in &due_fixups {
            self.begin_stub_section(&mut after)?;
            let site = self.fixups[idx].site;
            let label = self.fixups[idx].label;
            let kind = self.fixups[idx].kind;
            let veneer = self.offset();
            self.fixups[idx].veneer = Some(veneer);
            self.patch(site, kind, veneer)?;
            self.emit_veneer(label)?;
            effective_offset = self.offset().saturating_add(range);
        }
        self.due_fixups = due_fixups;
        while self
            .literals
            .front()
            .is_some_and(|literal| literal_is_due(literal, effective_offset))
        {
            self.begin_stub_section(&mut after)?;
            let literal = self.literals.pop_front().expect("peeked literal");
            self.literals_base += 1;
            self.pending_literals.remove(&literal.key);
            self.align8();
            let offset = self.offset();
            for (site, reg) in literal.sites() {
                self.patch(site, BranchKind::Literal(reg), offset)?;
            }
            if let Constant::Label(label) = literal.key {
                self.labels.relocations.push((offset, label));
            }
            self.emitter.embed_uint64(literal.value);
            if let Some(relocation) = literal.relocation {
                self.literal_relocations[relocation] = Some(offset);
            }
            self.literal_sites.insert(literal.key, offset);
            effective_offset = self.offset().saturating_add(range);
        }
        if let Some(after) = after {
            self.try_bind(after)?;
        }
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:818-868, OTP-29.1.1.
    fn begin_stub_section(&mut self, after: &mut Option<Label>) -> Result<(), BufferError> {
        if after.is_none() {
            let label = self.new_label();
            if !self.is_unreachable() {
                self.emit_branch(label, BranchKind::B)?;
            }
            *after = Some(label);
        }
        Ok(())
    }

    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:903, OTP-29.1.1.
    fn emit_veneer(&mut self, target: Label) -> Result<(), BufferError> {
        let site = self.offset();
        if let Some(&to) = self.labels.get(&target)
            && branch_fits(BranchKind::B, site, to)
        {
            return self.emit_branch_raw(target, BranchKind::B);
        }

        let pointer = self.new_label();
        let scratch = Gpr::x(14);
        self.emit_branch_raw(pointer, BranchKind::Literal(scratch))?;
        self.emitter.br(scratch)?;
        if !self.offset().is_multiple_of(8) {
            self.emitter.nop();
        }
        self.try_bind(pointer)?;
        let site = self.offset();
        self.labels.relocations.push((site, target));
        self.emitter.embed_uint64(0);
        Ok(())
    }

    fn align8(&mut self) {
        if !self.offset().is_multiple_of(8) {
            self.emitter.word(0);
        }
    }

    fn patch(&mut self, site: usize, kind: BranchKind, target: usize) -> Result<(), BufferError> {
        let delta = target as i64 - site as i64;
        let word_index = site / 4;
        let word = self.emitter.words[word_index];
        if delta % 4 != 0 && !matches!(kind, BranchKind::Adr(_)) {
            return Err(BufferError::BranchOutOfRange {
                from: site,
                to: target,
            });
        }
        let encoded = match kind {
            BranchKind::B | BranchKind::Bl => signed_fit(delta / 4, 26)
                .then_some((word & !0x03ff_ffff) | ((delta / 4) as u32 & 0x03ff_ffff)),
            BranchKind::Cond(_)
            | BranchKind::Cbz(_)
            | BranchKind::Cbnz(_)
            | BranchKind::Literal(_)
            | BranchKind::FloatLiteral(_) => signed_fit(delta / 4, 19)
                .then_some((word & !(0x7ffff << 5)) | (((delta / 4) as u32 & 0x7ffff) << 5)),
            BranchKind::Tbz(..) | BranchKind::Tbnz(..) => signed_fit(delta / 4, 14)
                .then_some((word & !(0x3fff << 5)) | (((delta / 4) as u32 & 0x3fff) << 5)),
            BranchKind::Adr(_) => {
                let imm = delta as u32 & 0x1f_ffff;
                (-(1 << 20)..(1 << 20)).contains(&delta).then_some({
                    (word & !((3 << 29) | (0x7ffff << 5)))
                        | ((imm & 3) << 29)
                        | (((imm >> 2) & 0x7ffff) << 5)
                })
            }
        };
        if let Some(encoded) = encoded {
            self.emitter.words[word_index] = encoded;
            Ok(())
        } else if matches!(kind, BranchKind::Adr(_)) {
            Err(BufferError::AdrOutOfRange {
                from: site,
                to: target,
            })
        } else {
            Err(BufferError::BranchOutOfRange {
                from: site,
                to: target,
            })
        }
    }

    /// Finalizes position-independent code in the buffer and returns its words.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:829-900, OTP-29.1.1
    pub fn finish(&mut self) -> Result<Vec<u32>, BufferError> {
        let (words, labels) = self.finish_with_labels()?;
        if !labels.relocations.is_empty() {
            return Err(BufferError::NeedsRelocation);
        }
        Ok(words)
    }

    /// Finalizes the buffer and returns both words and the label offset map.
    pub fn finish_with_labels(&mut self) -> Result<(Vec<u32>, LabelTable), BufferError> {
        let (words, labels, _) = self.finish_with_labels_and_relocations()?;
        Ok((words, labels))
    }

    /// Finalizes code and returns relocated literal payload offsets.
    pub fn finish_with_labels_and_relocations(
        &mut self,
    ) -> Result<(Vec<u32>, LabelTable, Vec<usize>), BufferError> {
        if let Some(error) = self.error.clone() {
            return Err(error);
        }
        self.try_flush_pending_stubs(usize::MAX / 2)?;
        if let Some(fixup) = self.fixups.iter().find(|fixup| !fixup.resolved) {
            return Err(BufferError::UnboundLabel(fixup.label));
        }
        if let Some(&(_, label)) = self
            .labels
            .relocations
            .iter()
            .find(|(_, label)| !self.labels.contains_key(label))
        {
            return Err(BufferError::UnboundLabel(label));
        }
        Ok((
            std::mem::take(&mut self.emitter.words),
            std::mem::take(&mut self.labels),
            std::mem::take(&mut self.literal_relocations)
                .into_iter()
                .map(|offset| offset.expect("relocated literal emitted"))
                .collect(),
        ))
    }
}

impl Default for CodeBuffer {
    fn default() -> Self {
        Self {
            emitter: Emitter::with_capacity(CODE_BUFFER_INITIAL_BYTES / 4),
            next_label: 0,
            labels: LabelTable::default(),
            label_flags: Vec::new(),
            veneers: HashMap::default(),
            pending_veneers: BinaryHeap::new(),
            fixups: Vec::new(),
            unresolved: 0,
            pending_branches: BinaryHeap::new(),
            waiting: Vec::new(),
            literals: VecDeque::new(),
            literals_base: 0,
            literal_relocations_pending: Vec::new(),
            literal_relocations: Vec::new(),
            pending_literals: HashMap::default(),
            literal_sites: HashMap::default(),
            last_unreachable_offset: 0,
            last_check: 0,
            due_fixups: Vec::new(),
            logger: None,
            label_names: Vec::new(),
            error: None,
        }
    }
}

fn signed_fit(value: i64, bits: u8) -> bool {
    value >= -(1_i64 << (bits - 1)) && value < (1_i64 << (bits - 1))
}

fn branch_fits(kind: BranchKind, site: usize, target: usize) -> bool {
    let delta = target as i64 - site as i64;
    if matches!(kind, BranchKind::Adr(_)) {
        return (-(1 << 20)..(1 << 20)).contains(&delta);
    }
    delta % 4 == 0
        && signed_fit(
            delta / 4,
            match kind {
                BranchKind::B | BranchKind::Bl => 26,
                BranchKind::Cond(_) | BranchKind::Cbz(_) | BranchKind::Cbnz(_) => 19,
                BranchKind::Tbz(..) | BranchKind::Tbnz(..) => 14,
                BranchKind::Adr(_) | BranchKind::Literal(_) | BranchKind::FloatLiteral(_) => 19,
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(debug_assertions))]
    #[test]
    fn encoding_failure_rejects_every_finish() {
        let mut buffer = CodeBuffer::new();
        buffer.emit(|emitter| emitter.movz(Gpr::x(0), 0, 1));

        let error = BufferError::Encode(EncodeError::InvalidShift(1));
        similar_asserts::assert_eq!(buffer.finish(), Err(error.clone()));
        similar_asserts::assert_eq!(buffer.finish(), Err(error));
    }

    #[test]
    fn resolves_a_float_literal_label() {
        let mut buffer = CodeBuffer::new();
        let value = buffer.new_label();
        buffer.ldr_d_label(VecReg(31), value);
        buffer.emit(|e| e.mov_d(VecReg(8), VecReg(0)));
        buffer.bind(value);
        buffer.data_u64(f64::MAX.to_bits());
        similar_asserts::assert_eq!(
            buffer.finish().unwrap(),
            [0x5c00_005f, 0x0ea0_1c08, 0xffff_ffff, 0x7fef_ffff]
        );
    }

    #[test]
    fn the_listing_names_a_bound_named_label() {
        let mut buffer = CodeBuffer::new();
        buffer.set_logger(Some(Logger::String(String::new())));
        let named = buffer.new_named_label("foo/2");
        let unnamed = buffer.new_label();
        buffer.bind(named);
        buffer.bind(unnamed);
        similar_asserts::assert_eq!(
            buffer.logger_mut().and_then(|logger| logger.text()),
            Some(format!("foo/2:\nL{}:\n", unnamed.0).as_str())
        );
    }

    #[test]
    fn unreachable_relocated_literal_flush_keeps_pending_constant_indices_valid() {
        let mut buffer = CodeBuffer::new();
        buffer.ldr_literal(Gpr::x(0), 0x1111);
        buffer.ldr_literal_reloc(Gpr::x(1));
        buffer.ldr_literal(Gpr::x(2), 0x2222);

        buffer.flush_label_relocations_unreachable().unwrap();
        buffer.ldr_literal(Gpr::x(3), 0x2222);

        similar_asserts::assert_eq!(
            buffer.pending_literals.get(&Constant::Word(0x2222)),
            Some(&1)
        );
        similar_asserts::assert_eq!(buffer.literals.len(), 2);
        similar_asserts::assert_eq!(buffer.literal_relocations_pending.len(), 0);
        similar_asserts::assert_eq!(buffer.literals[1].more.len(), 1);
    }

    #[test]
    fn patched_constants_share_an_entry_and_wait_for_their_deadline() {
        // `embed_constant`: a second load of the same `ArgVal` reuses the pending constant,
        // and a stub check before its deadline emits nothing (no stub section between two
        // instructions, such as `i_debug_line` and its line-breakpoint trampoline).
        let mut buffer = CodeBuffer::new();
        let first = buffer.ldr_patched_constant(Gpr::x(0), 3, 7);
        let same = buffer.ldr_patched_constant(Gpr::x(1), 3, 7);
        let other_kind = buffer.ldr_patched_constant(Gpr::x(2), 1, 7);
        assert!(first.is_some());
        assert_eq!(same, None);
        assert!(other_kind.is_some() && other_kind != first);
        while buffer.offset() <= STUB_CHECK_INTERVAL + 4 {
            buffer.emitter.nop();
        }
        let before = buffer.offset();
        buffer.check_pending_stubs();
        assert_eq!(buffer.offset(), before);

        let (words, _, relocations) = buffer.finish_with_labels_and_relocations().unwrap();
        let pool = relocations[first.unwrap()];
        assert_eq!(relocations.len(), 2);
        for site in [0, 4] {
            let imm19 = (words[site / 4] >> 5) & 0x7_ffff;
            assert_eq!(site + imm19 as usize * 4, pool);
        }
    }

    #[test]
    fn emitted_relocated_load_ends_the_unreachable_region() {
        let mut buffer = CodeBuffer::new();
        let target = buffer.new_label();
        buffer.b(target);
        buffer.mark_unreachable();
        buffer.bind(target);

        let relocation = buffer.ldr_literal_reloc(Gpr::x(26));
        buffer.flush_pending_stubs(0);
        let (words, _, literal_relocations) = buffer.finish_with_labels_and_relocations().unwrap();

        similar_asserts::assert_eq!(literal_relocations[relocation], 16);
        similar_asserts::assert_eq!(words[2], 0x1400_0004);
    }

    #[test]
    fn label_constant_reuses_one_pool_word_and_relocates_it() {
        let mut buffer = CodeBuffer::new();
        let label = buffer.new_label();
        buffer.bind(label);
        buffer.ldr_label_constant(Gpr::x(0), label);
        buffer.ldr_label_constant(Gpr::x(1), label);
        buffer.mark_unreachable();
        let (mut words, labels) = buffer.finish_with_labels().unwrap();

        labels.relocate(&mut words, 0x1_0000_0000);
        similar_asserts::assert_eq!(words, [0x5800_0040, 0x5800_0021, 0, 1]);
    }

    #[test]
    fn long_veneer_preserves_beam_x4_and_x5_registers() {
        let mut buffer = CodeBuffer::new();
        let target = buffer.new_label();
        buffer.emit_veneer(target).unwrap();
        buffer.bind(target);
        let (words, labels) = buffer.finish_with_labels().unwrap();

        similar_asserts::assert_eq!(words, [0x5800_004e, 0xd61f_01c0, 0, 0]);
        similar_asserts::assert_eq!(labels.relocations, [(8, target)]);
        similar_asserts::assert_eq!(words[1] >> 5 & 0x1f, 14);
        let written = [words[0] & 0x1f];
        assert!(!written.contains(&15));
        assert!(!written.contains(&16));
    }
}
