//! Beyond erts (docs/runtime/maps-in-place-update.md): the loader reads one function at a
//! time, next to erts/emulator/beam/beam_load.c (`load_code`).
//!
//! erts `load_code` reads one generic operation whenever the transformation engine needs one.
//! Here the reader fills the chain to the function's `int_func_end` (at most [`AHEAD_CAP`]
//! operations), classifying each operation as it is read, so the linearity analysis can run
//! on the generic operations of a function before the first one is transformed. The
//! transformation rules match the same sequences: a rule that found the window too short in
//! erts finds the next operations already in the chain. A malformed operation is reported
//! when the loader reaches it, after the operations before it were loaded, as in erts.

use crate::erts_tables::*;

/// The most operations read ahead of the transformation engine.
pub(crate) const AHEAD_CAP: usize = 512;

/// Classes of generic operations, or-ed over a function. `LOCAL_TAIL` and `CALL_EXT` are
/// resolved by their operands into `SELF_TAIL` and `MAP_UPDATE`.
pub(crate) mod class {
    pub const MAP_UPDATE: u8 = 1;
    pub const SELF_TAIL: u8 = 2;
    pub const FUN_CALL: u8 = 4;
    pub const TRY: u8 = 8;
    pub const LOCAL_TAIL: u8 = 16;
    pub const CALL_EXT: u8 = 32;
}

const fn op_classes() -> [u8; NUM_GENERIC_OPS] {
    let mut t = [0u8; NUM_GENERIC_OPS];
    t[GENOP_PUT_MAP_ASSOC_5 as usize] = class::MAP_UPDATE;
    t[GENOP_PUT_MAP_EXACT_5 as usize] = class::MAP_UPDATE;
    t[GENOP_CALL_EXT_2 as usize] = class::CALL_EXT;
    t[GENOP_CALL_LAST_3 as usize] = class::LOCAL_TAIL;
    t[GENOP_CALL_ONLY_2 as usize] = class::LOCAL_TAIL;
    t[GENOP_CALL_FUN_1 as usize] = class::FUN_CALL;
    t[GENOP_CALL_FUN2_3 as usize] = class::FUN_CALL;
    t[GENOP_TRY_2 as usize] = class::TRY;
    t[GENOP_CATCH_2 as usize] = class::TRY;
    t
}

/// The class of each generic opcode.
pub(crate) static OP_CLASS: [u8; NUM_GENERIC_OPS] = op_classes();
