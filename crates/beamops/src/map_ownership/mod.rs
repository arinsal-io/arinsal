//! Beyond erts (docs/runtime/maps-in-place-update.md): the load-time linearity analysis that
//! marks map updates which may write their flatmap source in place, next to
//! erts/emulator/beam/beam_load.c (`load_code`).
//!
//! erts updates tuples in place when the compiler proves the old tuple dead
//! (`beam_ssa_destructive_update.erl` gives `update_record` the `inplace` hint, and ops.tab
//! lowers `update_record a==am_inplace` to `update_record_in_place`); it has no such hint for
//! maps, and `.beam` files are never modified. So the loader reads one function at a time
//! (`read_ahead`) and analyses its generic operations before they are transformed (`linear`).
//! Its marks reach the transformation engine as the `inplace` hint of an update, which the
//! predicate `map_update_owned()` reads and ops.tab lowers to the token-checked
//! `put_map_*_owned` and `call_maps_*_owned` instructions, or as operations the analysis
//! writes into the chain itself (`clear_uniq_map`, the `*_linear` updates of a linear fun,
//! `i_call_fun2_linear`, `i_call_fun_linear`).
//!
//! Nothing is proved about callers: a marked update writes in place only when its source is
//! the process's map token block (`uniq_map`), the one flatmap known at run time to have a
//! single live reference; otherwise it runs the stock update, whose fresh result becomes the
//! token. The analysis proves that a function hands such a value on only to places that
//! cannot read an old version again, and clears the token where it cannot.
//!
//! The analysis uses the register model of `beam_validator.erl` (X registers die at calls, Y
//! registers live in the frame, `trim` renumbers them) and the alias rules of
//! `beam_ssa_alias.erl` (a value stored in a term, passed to an unknown callee or used by an
//! unmodelled instruction is shared). A receive loop is modelled as `beam_validator.erl` does:
//! a message is a term no register held before, `send` is a call of `erlang:send/2`, and a
//! suspension (`wait`, `wait_timeout`, `loop_rec_end`) ends the X registers.
// Port (of the analysis rules) of lib/compiler/src/beam_ssa_alias.erl (aa_is, aa_merge_ss,
// aa_alias_surviving_args, aa_alias_repeated_args, aa_fixpoint),
// lib/compiler/src/beam_ssa_destructive_update.erl (find_applicable_instructions) and the
// register model of lib/compiler/src/beam_validator.erl (vi, kill_heap_allocation,
// trim, prune_x_regs), OTP-29.1.1.

mod analysis;
mod effect;
mod linear;
mod read_ahead;

pub use linear::LinearModule;
pub(crate) use linear::{Analysis, FunctionOps, apply_mark, linear_function};
pub(crate) use read_ahead::{AHEAD_CAP, OP_CLASS, class};

use crate::beam_op::*;
use crate::loader_state::{ImportEntry, LoaderState, am};

/// Whether the module's updates may be marked: a NIF can replace any function. The answer
/// depends on the module's bytes alone: a fun entry is shared by every loaded instance of one
/// MD5 (`erts_put_fun_entry2`), and a threading site hands its token block to whichever
/// instance the entry dispatches to, so every instance must carry the same marks and clears.
/// A function with debugger instrumentation (`debug_line`) is never analysed, whatever the
/// node's debugger flags are (`linear::body`).
pub(crate) fn linear_allowed(st: &LoaderState) -> bool {
    st.may_load_nif == 0
}

/// What the proof knows of each import of the module, by import index.
pub(crate) fn import_calls(st: &LoaderState) -> Vec<Option<MapProofCall>> {
    (0..st.beam.imports.count())
        .map(|i| map_proof_call(st.import(i)))
        .collect()
}

/// What the proof knows of a called function.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MapProofCall {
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

/// What the proof knows of the import operand `import`, from the module's `imports`.
fn imported_call(imports: &[Option<MapProofCall>], import: BeamOpArg) -> Option<MapProofCall> {
    if import.ty != TAG_U {
        return None;
    }
    imports.get(import.val as usize).copied().flatten()
}

/// Whether `arg` is the empty map literal.
fn empty_map_literal(st: &LoaderState, arg: BeamOpArg) -> bool {
    arg.ty == TAG_Q
        && st
            .get_literal(arg.val as i64)
            .and_then(|term| arinsal_term::raw::MapRef::try_from(term).ok())
            .is_some_and(|map| map.is_empty())
}

fn label(arg: BeamOpArg) -> Option<u64> {
    (arg.ty == TAG_F).then_some(arg.val)
}
