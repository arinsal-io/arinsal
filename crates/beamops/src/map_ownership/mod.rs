//! Beyond erts: the load-time proof that a map update may write its flatmap source in place.
//!
//! erts updates tuples in place when the compiler proves the old tuple dead
//! (`beam_ssa_destructive_update.erl` gives `update_record` the `inplace` hint, and ops.tab
//! lowers `update_record a==am_inplace` to `update_record_in_place`); it has no such hint for
//! maps, and `.beam` files are never modified. So the proof runs at load time, in a pre-pass
//! over the code chunk before `load_code` (as `beamfile_read` reads the debug and record
//! chunks with a code reader, `read_debug_info` and `read_record_info`), and its result reaches
//! the transformation engine as the predicate `map_update_owned()` on the generic map update,
//! which ops.tab lowers to the `put_map_*_owned` and `call_maps_*_owned` instructions.
//!
//! The pre-pass reads the module in three steps, each only when the one before passes: the
//! parsed tables (no NIF, no debugger, an empty-map literal or a map-building BIF import), a
//! streaming filter that keeps no copy of the code (a loop the proof would analyse: a
//! self-recursive function updates a map held in a register, local calls reach it from a
//! function that builds a fresh map, and its callers may hold one), and the decoded module the
//! proof runs on.
//!
//! The proof uses the register model of `beam_validator.erl` (X registers die at calls, Y
//! registers live in the frame, `trim` renumbers them) and the alias rules of
//! `beam_ssa_alias.erl` (a value stored in a term, passed to an unknown callee or used by an
//! unmodelled instruction is shared). A receive loop is modelled as `beam_validator.erl` does:
//! a message is a term no register held before, `send` is a call of `erlang:send/2`, and a
//! suspension (`wait`, `wait_timeout`, `loop_rec_end`) ends the X registers, so a state map
//! kept in a Y register across the receive keeps its proof.
//!
//! The fact a register carries is "if this value is a flatmap, its header and value block are
//! referenced only by the registers that carry the same identity" (keys and values may be
//! shared). Identities come from fresh constructions (`put_map_*` on the empty map literal,
//! `maps:from_list/1`, `maps:from_keys/2`) and from the parameters of local functions every
//! caller of which passes such a value that the caller no longer uses. A stock update keeps the
//! fact of an owned source it consumes: its result is a fresh block, the source itself (value
//! unchanged), or a hashmap. The owned instructions still write only a flatmap that holds
//! every updated key, and, unless every new value is an immediate or a literal, whose block
//! lies in `[high_water, HTOP)` (the rule of `emit_update_record_in_place`).
// Port (of the analysis rules) of lib/compiler/src/beam_ssa_alias.erl (aa_is, aa_merge_ss,
// aa_alias_surviving_args, aa_alias_repeated_args, aa_fixpoint),
// lib/compiler/src/beam_ssa_destructive_update.erl (find_applicable_instructions) and the
// register model of lib/compiler/src/beam_validator.erl (vi, kill_heap_allocation,
// trim, prune_x_regs), OTP-29.1.1.

mod analysis;
mod effect;
mod module;

use crate::beam_file::BeamReader;
use crate::beam_op::*;
use crate::erts_tables::*;
use crate::loader_state::{ImportEntry, LoaderState, am};
use module::MapProofModule;

/// The owned map updates of the module being loaded: what the pre-pass proved, as `load_code`
/// reads the updates. A local of `load_code`, beside its code reader.
#[derive(Default)]
pub struct MapOwnedUpdates {
    /// The ordinals of the owned updates among the map updates of the code chunk
    /// ([`is_map_update`]), last first.
    marks: Vec<u32>,
    /// The map updates the loader has read.
    read: u32,
}

impl MapOwnedUpdates {
    /// The loader read a generic instruction with opcode `op`: whether it is the next owned
    /// update.
    #[inline(always)]
    pub(crate) fn read(&mut self, op: i32) -> bool {
        if self.marks.is_empty() || !is_map_update(op) {
            return false;
        }
        let owned = self.marks.last() == Some(&self.read);
        if owned {
            self.marks.pop();
        }
        self.read += 1;
        owned
    }
}

/// The generic instructions the proof may mark, counted in the order the code chunk holds them:
/// both reads of the chunk (the pre-pass and `load_code`) see the same ones.
#[inline(always)]
fn is_map_update(op: i32) -> bool {
    matches!(
        op,
        GENOP_PUT_MAP_ASSOC_5 | GENOP_PUT_MAP_EXACT_5 | GENOP_CALL_EXT_2
    )
}

/// The pre-pass: proves which map updates of the module own their source, for `load_code` to
/// read before its loop. A malformed chunk proves nothing (`load_code` reports it).
pub(crate) fn read_map_ownership(st: &mut LoaderState, input: &[u8]) -> MapOwnedUpdates {
    let Some(imports) = MapProofImports::select(st) else {
        return MapOwnedUpdates::default();
    };
    let code = st.beam.code.slice(input);
    if !map_proof_filter(st, code, imports) {
        return MapOwnedUpdates::default();
    }
    let Some(stream) = MapProofStream::read(st, code) else {
        return MapOwnedUpdates::default();
    };
    let marks = MapProofModule::new(st, &stream, imports).map_or_else(Vec::new, |m| m.solve(st));
    MapOwnedUpdates {
        marks: stream.ordinals(&marks),
        read: 0,
    }
}

/// What the module's tables allow: whether it imports a map BIF the proof models.
#[derive(Clone, Copy)]
struct MapProofImports {
    map_bifs: bool,
}

impl MapProofImports {
    /// `None` when no update of the module can be proven: a NIF can replace any function, the
    /// debugger can inspect dead registers, and without an empty-map literal or a map-building
    /// BIF no fresh map is built.
    fn select(st: &LoaderState) -> Option<Self> {
        if st.may_load_nif != 0 || st.line_breakpoints_enabled() {
            return None;
        }
        let mut fresh = false;
        let mut map_bifs = false;
        for i in 0..st.beam.imports.count() {
            match map_proof_call(st.import(i)) {
                Some(MapProofCall::Fresh) => (fresh, map_bifs) = (true, true),
                Some(MapProofCall::Update) => map_bifs = true,
                _ => {}
            }
        }
        if !fresh
            && !st.beam.static_literals.entries().iter().any(|entry| {
                arinsal_term::raw::MapRef::try_from(entry.value).is_ok_and(|map| map.is_empty())
            })
        {
            return None;
        }
        Some(Self { map_bifs })
    }
}

/// What the proof knows of a called function.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MapProofCall {
    /// Returns a fresh map: `maps:from_list/1`, `maps:from_keys/2`.
    Fresh,
    /// Returns its map argument updated (`Key`, `Value`, `Map` in x0, x1, x2): `maps:put/3`,
    /// `maps:update/3`.
    Update,
    /// A guard or arithmetic BIF that neither keeps an argument nor returns one of them.
    Borrow,
}

const AM_ERLANG: u64 = am("erlang");
const AM_MAPS: u64 = am("maps");

/// The functions of `maps` the proof models, `(function, arity)`.
const MAP_PROOF_MAPS: &[(u64, u32, MapProofCall)] = &[
    (am("from_list"), 1, MapProofCall::Fresh),
    (am("from_keys"), 2, MapProofCall::Fresh),
    (am("put"), 3, MapProofCall::Update),
    (am("update"), 3, MapProofCall::Update),
];

/// The BIFs of `erlang` that borrow their arguments, of any arity.
const MAP_PROOF_BORROWING: &[u64] = &[
    am("+"),
    am("-"),
    am("*"),
    am("/"),
    am("div"),
    am("rem"),
    am("band"),
    am("bor"),
    am("bxor"),
    am("bsl"),
    am("bsr"),
    am("bnot"),
    am("abs"),
    am("float"),
    am("round"),
    am("trunc"),
    am("ceil"),
    am("floor"),
    am("length"),
    am("size"),
    am("tuple_size"),
    am("byte_size"),
    am("bit_size"),
    am("map_size"),
    am("map_get"),
    am("is_map_key"),
    am("element"),
    am("hd"),
    am("tl"),
    am("node"),
    am("self"),
    am("=="),
    am("/="),
    am("=:="),
    am("=/="),
    am("<"),
    am(">"),
    am("=<"),
    am(">="),
    am("and"),
    am("or"),
    am("xor"),
    am("not"),
    am("is_atom"),
    am("is_binary"),
    am("is_bitstring"),
    am("is_boolean"),
    am("is_float"),
    am("is_function"),
    am("is_integer"),
    am("is_list"),
    am("is_map"),
    am("is_number"),
    am("is_pid"),
    am("is_port"),
    am("is_record"),
    am("is_reference"),
    am("is_tuple"),
];

/// The one classification of called functions, by the atom indexes of the import entry.
fn map_proof_call(entry: ImportEntry) -> Option<MapProofCall> {
    match entry.module {
        AM_MAPS => MAP_PROOF_MAPS
            .iter()
            .find(|&&(function, arity, _)| function == entry.function && arity == entry.arity)
            .map(|&(.., call)| call),
        AM_ERLANG => MAP_PROOF_BORROWING
            .contains(&entry.function)
            .then_some(MapProofCall::Borrow),
        _ => None,
    }
}

/// [`map_proof_call`] of the import operand `import`.
fn imported_call(st: &LoaderState, import: BeamOpArg) -> Option<MapProofCall> {
    if import.ty != TAG_U || import.val as usize >= st.beam.imports.count() {
        return None;
    }
    map_proof_call(st.import(import.val as usize))
}

/// [`imported_call`] of the `maps` BIFs alone: the calls that build or update a map.
fn imported_map_call(st: &LoaderState, import: BeamOpArg) -> Option<MapProofCall> {
    if import.ty != TAG_U || import.val as usize >= st.beam.imports.count() {
        return None;
    }
    let entry = st.import(import.val as usize);
    if entry.module != AM_MAPS {
        return None;
    }
    map_proof_call(entry)
}

/// Whether `arg` is the empty map literal.
fn empty_map_literal(st: &LoaderState, arg: BeamOpArg) -> bool {
    arg.ty == TAG_Q
        && st
            .get_literal(arg.val as i64)
            .and_then(|term| arinsal_term::raw::MapRef::try_from(term).ok())
            .is_some_and(|map| map.is_empty())
}

/// What a generic instruction does to maps.
#[derive(Clone, Copy, PartialEq, Eq)]
enum MapRole {
    /// Builds a fresh map: a put on the empty map literal, a [`MapProofCall::Fresh`] call.
    Origin,
    /// Updates a map held in a register.
    Candidate,
}

/// The map role of instruction `op` with operands `a` (the first two suffice).
fn map_role(
    st: &LoaderState,
    op: i32,
    a: &[BeamOpArg],
    imports: MapProofImports,
) -> Option<MapRole> {
    match op {
        GENOP_PUT_MAP_ASSOC_5 | GENOP_PUT_MAP_EXACT_5 if a[1].ty == TAG_Q => {
            empty_map_literal(st, a[1]).then_some(MapRole::Origin)
        }
        GENOP_PUT_MAP_ASSOC_5 | GENOP_PUT_MAP_EXACT_5 => Some(MapRole::Candidate),
        GENOP_CALL_EXT_2 if imports.map_bifs => match imported_map_call(st, a[1]) {
            Some(MapProofCall::Fresh) => Some(MapRole::Origin),
            Some(MapProofCall::Update) => Some(MapRole::Candidate),
            _ => None,
        },
        _ => None,
    }
}

fn label(arg: BeamOpArg) -> Option<u64> {
    (arg.ty == TAG_F).then_some(arg.val)
}

/// The streaming filter: whether the module has a loop the proof analyses
/// ([`MapProofModule`]'s `reached`, `viable` and `looping`, with viability checked one call level
/// deep): a self-recursive function without `try` or `catch` that updates a map held in a
/// register, local calls reach from a function that builds a fresh map, and that builds one
/// itself or is entered only by local calls from functions that may hold one. It reads the
/// chunk with the loader's operand decoder, keeping only the first two operands of the
/// instruction at hand, the local calls by entry label and four sets of labels; a function
/// starts at its `func_info`, whose next label is its entry. An `on_load` function, NIF stubs or
/// debugger line instructions rule the module out.
fn map_proof_filter(st: &LoaderState, code: &[u8], imports: MapProofImports) -> bool {
    let labels = st.beam.code.label_count as usize;
    // Entered from outside the module: exported functions and funs.
    let mut open = LabelSet::new(labels);
    for entry in st.beam.exports.entries() {
        open.insert(entry.label as u64);
    }
    for entry in st.beam.lambdas.entries() {
        open.insert(entry.label as u64);
    }
    // Called by a function that cannot hold an owned value.
    let mut unheld = LabelSet::new(labels);
    // The entries of the closed loops, which depend on their callers.
    let mut loops = LabelSet::new(labels);
    // The entries of the functions that build a fresh map, then of those local calls reach.
    let mut reached = LabelSet::new(labels);
    // The local calls, `(caller entry, callee)`.
    let mut calls: Vec<(u64, u64)> = Vec::new();
    let mut reader = BeamReader::new(code);
    let mut func = FilterFunction::default();
    let mut entry_next = false;
    loop {
        let Ok(opcode) = reader.read_u8().map(usize::from) else {
            return false;
        };
        if opcode == 0 || opcode > MAX_GENERIC_OPCODE {
            return false;
        }
        let op = opcode as i32;
        let mut arity = GEN_OPC[opcode].arity;
        if !filtered(op) {
            if skip_operands(&mut reader, arity).is_err() {
                return false;
            }
            continue;
        }
        let mut a = [BeamOpArg::default(); 2];
        let mut i = 0;
        while i < arity {
            let Ok((arg, extra)) = filter_operand(&mut reader) else {
                return false;
            };
            arity += extra;
            if let Some(slot) = a.get_mut(i) {
                *slot = arg;
            }
            i += 1;
        }
        match op {
            GENOP_ON_LOAD_0 | GENOP_NIF_START_0 | GENOP_DEBUG_LINE_4 => return false,
            GENOP_FUNC_INFO_3 | GENOP_INT_CODE_END_0 => {
                if let Some(entry) = func.entry {
                    if !func.has_try && (func.origin || !open.contains(entry)) {
                        if func.recursive && func.candidate {
                            if func.origin {
                                return true;
                            }
                            loops.insert(entry);
                        }
                    } else {
                        for &(_, callee) in &calls[func.first_call..] {
                            unheld.insert(callee);
                        }
                    }
                    if func.origin {
                        reached.insert(entry);
                    }
                }
                func = FilterFunction {
                    first_call: calls.len(),
                    ..FilterFunction::default()
                };
                entry_next = true;
                if op == GENOP_INT_CODE_END_0 {
                    return loops.any_outside(&unheld) && {
                        reached.close(&calls);
                        loops.any_in_outside(&reached, &unheld)
                    };
                }
            }
            GENOP_LABEL_1 if entry_next => {
                func.entry = Some(a[0].val);
                entry_next = false;
            }
            GENOP_CALL_2 | GENOP_CALL_LAST_3 | GENOP_CALL_ONLY_2 => {
                if let (Some(entry), Some(callee)) = (func.entry, label(a[1])) {
                    func.recursive |= callee == entry;
                    calls.push((entry, callee));
                }
            }
            GENOP_TRY_2 | GENOP_CATCH_2 => func.has_try = true,
            _ => match map_role(st, op, &a, imports) {
                Some(MapRole::Origin) => func.origin = true,
                Some(MapRole::Candidate) => func.candidate = true,
                None => {}
            },
        }
    }
}

/// What the filter knows of the function being read.
#[derive(Default)]
struct FilterFunction {
    entry: Option<u64>,
    /// Its first local call in the calls of the module.
    first_call: usize,
    recursive: bool,
    candidate: bool,
    origin: bool,
    has_try: bool,
}

/// A set of the labels of a module, one bit each.
struct LabelSet(Vec<u64>);

impl LabelSet {
    fn new(labels: usize) -> Self {
        Self(vec![0; labels.div_ceil(64)])
    }

    /// Whether `label` was not in the set. A label out of range (a malformed chunk, which
    /// `load_code` reports) is not kept.
    fn insert(&mut self, label: u64) -> bool {
        let Some(word) = self.0.get_mut((label / 64) as usize) else {
            return false;
        };
        let bit = 1 << (label % 64);
        let added = *word & bit == 0;
        *word |= bit;
        added
    }

    fn contains(&self, label: u64) -> bool {
        self.0
            .get((label / 64) as usize)
            .is_some_and(|word| word & (1 << (label % 64)) != 0)
    }

    /// Adds the callees of `calls` (`(caller, callee)`) whose callers are in the set, until no
    /// call adds one.
    fn close(&mut self, calls: &[(u64, u64)]) {
        let mut grown = true;
        while grown {
            grown = false;
            for &(caller, callee) in calls {
                if self.contains(caller) {
                    grown |= self.insert(callee);
                }
            }
        }
    }

    /// Whether a label of the set is in `inside` and not in `outside`.
    fn any_in_outside(&self, inside: &Self, outside: &Self) -> bool {
        self.0
            .iter()
            .zip(&inside.0)
            .zip(&outside.0)
            .any(|((word, inside), outside)| word & inside & !outside != 0)
    }

    /// Whether a label of the set is not in `other`.
    fn any_outside(&self, other: &Self) -> bool {
        self.0
            .iter()
            .zip(&other.0)
            .any(|(word, other)| word & !other != 0)
    }
}

/// The instructions the filter looks at; it skips the operands of every other one.
#[inline(always)]
fn filtered(op: i32) -> bool {
    matches!(
        op,
        GENOP_ON_LOAD_0
            | GENOP_NIF_START_0
            | GENOP_DEBUG_LINE_4
            | GENOP_FUNC_INFO_3
            | GENOP_INT_CODE_END_0
            | GENOP_LABEL_1
            | GENOP_CALL_2
            | GENOP_CALL_LAST_3
            | GENOP_CALL_ONLY_2
            | GENOP_TRY_2
            | GENOP_CATCH_2
            | GENOP_PUT_MAP_ASSOC_5
            | GENOP_PUT_MAP_EXACT_5
            | GENOP_CALL_EXT_2
    )
}

/// Skips `arity` operands of the code chunk, and the elements of an argument list among them:
/// only the length of each compact term is read.
// The compact term forms of erts/emulator/beam/beam_file.c (beamreader_read_tagged,
// beamcodereader_read_next), OTP-29.1.1.
fn skip_operands(reader: &mut BeamReader<'_>, mut arity: usize) -> Result<(), ReadError> {
    while arity > 0 {
        arity -= 1;
        let len_code = reader.read_u8()?;
        if len_code & 0x07 == TAG_Z {
            // The extended tags are small values, always in the one-byte form.
            if len_code & 0x08 != 0 {
                return Err(ReadError);
            }
            match len_code >> 4 {
                // Argument list: its elements follow as operands.
                1 => arity += reader.read_tagged()?.value as usize,
                // Float register, literal.
                2 | 4 => skip_tagged(reader)?,
                // Allocation list: pairs of kind and number.
                3 => {
                    for _ in 0..2 * reader.read_tagged()?.value {
                        skip_tagged(reader)?;
                    }
                }
                // Register with type hint.
                5 => {
                    skip_tagged(reader)?;
                    skip_tagged(reader)?;
                }
                _ => return Err(ReadError),
            }
        } else {
            skip_value(reader, len_code)?;
        }
    }
    Ok(())
}

/// Skips one compact term that is not an extended one.
#[inline(always)]
fn skip_tagged(reader: &mut BeamReader<'_>) -> Result<(), ReadError> {
    let len_code = reader.read_u8()?;
    skip_value(reader, len_code)
}

/// Skips the bytes after the first of a compact term (`len_code`).
#[inline(always)]
fn skip_value(reader: &mut BeamReader<'_>, len_code: u8) -> Result<(), ReadError> {
    if len_code & 0x08 == 0 {
        return Ok(());
    }
    if len_code & 0x10 == 0 {
        return reader.read_u8().map(drop);
    }
    let count = match len_code >> 5 {
        7 => reader.read_tagged()?.value as usize + 9,
        short => usize::from(short) + 2,
    };
    reader.read_bytes(count).map(drop)
}

/// One operand of the code chunk as the filter reads it: the tag and value the loader's reader
/// gives the operands the filter looks at (labels, registers, literal and import indexes),
/// nothing resolved; for an argument list, the number of elements that follow it.
// The compact term forms of erts/emulator/beam/beam_file.c (beamcodereader_read_next),
// OTP-29.1.1.
#[inline(always)]
fn filter_operand(reader: &mut BeamReader<'_>) -> Result<(BeamOpArg, usize), ReadError> {
    let raw = reader.read_tagged()?;
    let arg = match raw.tag {
        TAG_Z => match raw.value {
            // Argument list.
            1 => {
                let count = reader.read_tagged()?.value;
                return Ok((BeamOpArg::new(TAG_U, count), count as usize));
            }
            // Float register.
            2 => BeamOpArg::new(TAG_L, reader.read_tagged()?.value),
            // Allocation list: pairs of kind and number.
            3 => {
                for _ in 0..2 * reader.read_tagged()?.value {
                    reader.read_tagged()?;
                }
                BeamOpArg::new(TAG_U, 0)
            }
            // Literal.
            4 => BeamOpArg::new(TAG_Q, reader.read_tagged()?.value),
            // Register with type hint.
            5 => {
                let register = reader.read_tagged()?;
                reader.read_tagged()?;
                BeamOpArg::new(register.tag, register.value)
            }
            _ => return Err(ReadError),
        },
        TAG_F if raw.value == 0 => BeamOpArg::new(TAG_P, 0),
        tag => BeamOpArg::new(tag, raw.value),
    };
    Ok((arg, 0))
}

/// A generic instruction of the decoded module.
#[derive(Clone, Copy)]
struct MapProofInstr<'a> {
    op: i32,
    args: &'a [BeamOpArg],
}

impl MapProofInstr<'_> {
    fn a(self, index: usize) -> BeamOpArg {
        self.args[index]
    }
}

/// The generic instructions of a module that passed the filter, as the loader's reader gives
/// them (with `int_func_start` and `int_func_end`), before any rewrite.
struct MapProofStream {
    /// `(opcode, first argument, arity)`.
    ops: Vec<(i32, u32, u32)>,
    args: Vec<BeamOpArg>,
}

impl MapProofStream {
    /// Reads the chunk with the loader's reader, freeing each operation once copied.
    fn read(st: &mut LoaderState, code: &[u8]) -> Option<Self> {
        let mut reader = BeamCodeReader::new(code, &st.beam);
        // An instruction takes at least one byte, an operand mostly one: room for the stream
        // without growing it.
        let mut stream = Self {
            ops: Vec::with_capacity(code.len() / 2),
            args: Vec::with_capacity(code.len()),
        };
        loop {
            let id = reader.next(&mut st.beam, &mut st.ops).ok()?;
            let o = st.ops.op(id);
            let op = o.op;
            stream
                .ops
                .push((op, stream.args.len() as u32, o.arity() as u32));
            stream.args.extend_from_slice(o.args());
            st.ops.free_op(id);
            if op == GENOP_INT_CODE_END_0 {
                return Some(stream);
            }
        }
    }

    fn len(&self) -> usize {
        self.ops.len()
    }

    fn instr(&self, p: usize) -> MapProofInstr<'_> {
        let (op, start, arity) = self.ops[p];
        MapProofInstr {
            op,
            args: &self.args[start as usize..(start + arity) as usize],
        }
    }

    /// The ordinals among the map updates of the stream positions `marks` (sorted), last first.
    fn ordinals(&self, marks: &[usize]) -> Vec<u32> {
        let mut ordinals = Vec::with_capacity(marks.len());
        let mut marks = marks.iter().peekable();
        let mut ordinal = 0;
        for (p, &(op, ..)) in self.ops.iter().enumerate() {
            if marks.peek().is_none() {
                break;
            }
            if !is_map_update(op) {
                continue;
            }
            if marks.next_if_eq(&&p).is_some() {
                ordinals.push(ordinal);
            }
            ordinal += 1;
        }
        debug_assert!(marks.next().is_none(), "every mark is a map update");
        ordinals.reverse();
        ordinals
    }
}
