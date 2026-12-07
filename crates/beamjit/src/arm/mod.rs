//! The arm64 module assembler driver: hands each specific instruction of the loader to the
//! AArch64 `BeamModuleAssembler` of `arinsal_beamasm`, the arm side of
//! erts/emulator/beam/jit/beam_jit_main.cpp (`beamasm_emit`, `beamasm_codegen`) and
//! jit/arm/beam_asm_module.cpp (`BeamModuleAssembler::emit`), OTP-29.1.1.
//!
//! The instruction dispatch is generated from the ARM specific-op table.

use crate::beam_asm::CompileError;
use arinsal_beam::{self as beam, BeamFile};
use arinsal_beamasm::{
    NativeEntry,
    beam_asm_global::BeamGlobalAssembler,
    common::types::constant_type_union,
    fun::FunCallTag,
    guard::CompareShared,
    module::{ArgVal, BeamModuleAssembler, FinalizedModule},
    types::{ArgType, TypedArg},
};
use arinsal_beamops::CoverageMode;
use arinsal_beamops::{
    self as beamops, BeamOpArg, OpSink, SpecificOp, TAG_A, TAG_F, TAG_I, TAG_L, TAG_N, TAG_P,
    TAG_Q, TAG_U, TAG_V, TAG_X, TAG_Y, erts_tables,
};
use arinsal_term::{Atom, Term};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

/// The one authoritative table of specific operations currently emitted here.
#[derive(Clone, Copy, Debug)]
pub struct PortedOp {
    /// OTP specific-op name.
    pub name: &'static str,
    emitter: EmitterKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EmitterKind {
    Metadata,
    Move,
    Swap,
    Allocate,
    AllocateZero,
    Deallocate,
    Trim,
    InitYregs,
    Return,
    DeallocateReturn,
    MoveDeallocateReturn,
    Call,
    CallLast,
    CallOnly,
    ProcessDictionaryGet,
    Plus,
    Minus,
    Times,
    IntDiv,
    Rem,
    Band,
    Bor,
    Bxor,
    Bsl,
    Bsr,
    Bnot,
    UnaryMinus,
    Guard,
    Construct,
    Heap,
    Fused,
    CallExternal,
    LoadNif,
    GuardBif,
    SelectVal,
    SelectTupleArity,
    JumpOnVal,
    SelectVal2,
    SelectTupleArity2,
    JumpOnValZero,
    Jump,
    Swap2,
    Swap3,
    Swap4,
    GetTupleElementSwap,
    MulAdd,
    LengthSetup,
    Length,
    PairedRangeGuard,
    MapLookup,
    MapElements,
    BifMfa,
    BsMatch,
    MapUpdate,
    MapCreate,
    BsConstruct,
    Fun,
    Catch,
    Apply,
    Float,
    Receive,
    Bif,
    Records,
}

/// Operations that have an emitter in the current module assembler slice.
pub static PORTED_OPS: &[PortedOp] = &[
    PortedOp {
        name: "i_func_label",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "i_func_info",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "label",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "aligned_label",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "line",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "executable_line",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "on_load",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "func_line",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "empty_func_line",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "nif_start",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "func_prologue",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "i_flush_stubs",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "i_nif_padding",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "i_test_yield",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "i_breakpoint_trampoline",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "i_debug_line",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "i_line_breakpoint_trampoline",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "i_move",
        emitter: EmitterKind::Move,
    },
    PortedOp {
        name: "move",
        emitter: EmitterKind::Move,
    },
    PortedOp {
        name: "swap",
        emitter: EmitterKind::Swap,
    },
    PortedOp {
        name: "allocate",
        emitter: EmitterKind::Allocate,
    },
    PortedOp {
        name: "allocate_zero",
        emitter: EmitterKind::AllocateZero,
    },
    PortedOp {
        name: "deallocate",
        emitter: EmitterKind::Deallocate,
    },
    PortedOp {
        name: "trim",
        emitter: EmitterKind::Trim,
    },
    PortedOp {
        name: "init_yregs",
        emitter: EmitterKind::InitYregs,
    },
    PortedOp {
        name: "return",
        emitter: EmitterKind::Return,
    },
    PortedOp {
        name: "deallocate_return",
        emitter: EmitterKind::DeallocateReturn,
    },
    PortedOp {
        name: "move_deallocate_return",
        emitter: EmitterKind::MoveDeallocateReturn,
    },
    PortedOp {
        name: "i_call",
        emitter: EmitterKind::Call,
    },
    PortedOp {
        name: "i_call_last",
        emitter: EmitterKind::CallLast,
    },
    PortedOp {
        name: "i_call_only",
        emitter: EmitterKind::CallOnly,
    },
    PortedOp {
        name: "get",
        emitter: EmitterKind::ProcessDictionaryGet,
    },
    PortedOp {
        name: "i_get",
        emitter: EmitterKind::ProcessDictionaryGet,
    },
    PortedOp {
        name: "i_get_hash",
        emitter: EmitterKind::ProcessDictionaryGet,
    },
    PortedOp {
        name: "i_plus",
        emitter: EmitterKind::Plus,
    },
    PortedOp {
        name: "i_minus",
        emitter: EmitterKind::Minus,
    },
    PortedOp {
        name: "i_times",
        emitter: EmitterKind::Times,
    },
    PortedOp {
        name: "i_mul_add",
        emitter: EmitterKind::MulAdd,
    },
    PortedOp {
        name: "i_int_div",
        emitter: EmitterKind::IntDiv,
    },
    PortedOp {
        name: "i_rem",
        emitter: EmitterKind::Rem,
    },
    PortedOp {
        name: "i_band",
        emitter: EmitterKind::Band,
    },
    PortedOp {
        name: "i_bor",
        emitter: EmitterKind::Bor,
    },
    PortedOp {
        name: "i_bxor",
        emitter: EmitterKind::Bxor,
    },
    PortedOp {
        name: "i_bsl",
        emitter: EmitterKind::Bsl,
    },
    PortedOp {
        name: "i_bsr",
        emitter: EmitterKind::Bsr,
    },
    PortedOp {
        name: "i_bnot",
        emitter: EmitterKind::Bnot,
    },
    PortedOp {
        name: "i_unary_minus",
        emitter: EmitterKind::UnaryMinus,
    },
    // Guard and data operations already implemented by BeamModuleAssembler.
    PortedOp {
        name: "is_integer",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_atom",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_float",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_boolean",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_binary",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_bitstring",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_number",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_pid",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_port",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_reference",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_function",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_function2",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_list",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_nonempty_list",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_nil",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_map",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_tuple",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "i_is_tuple",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "i_test_arity",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "test_arity",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_tagged_tuple",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "i_is_tuple_of_arity",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "i_is_tuple_of_arity_ff",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "i_is_tagged_tuple",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "i_is_tagged_tuple_ff",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_eq_exact",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_ne_exact",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_eq",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_ne",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_lt",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_ge",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "put_list",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "put_list2",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "put_tuple2",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "get_list",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "get_hd",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "get_tl",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "load_tuple_ptr",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "i_get_tuple_element",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "get_tuple_element",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "set_tuple_element",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "update_record",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "update_record_in_place",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "get_two_tuple_elements",
        emitter: EmitterKind::Construct,
    },
    PortedOp {
        name: "test_heap",
        emitter: EmitterKind::Heap,
    },
    PortedOp {
        name: "allocate_heap",
        emitter: EmitterKind::Heap,
    },
    PortedOp {
        name: "allocate_heap_zero",
        emitter: EmitterKind::Heap,
    },
    PortedOp {
        name: "store_two_values",
        emitter: EmitterKind::Fused,
    },
    PortedOp {
        name: "load_two_xregs",
        emitter: EmitterKind::Fused,
    },
    PortedOp {
        name: "move_trim",
        emitter: EmitterKind::Fused,
    },
    PortedOp {
        name: "move_call_last",
        emitter: EmitterKind::Fused,
    },
    PortedOp {
        name: "put_list_deallocate",
        emitter: EmitterKind::Fused,
    },
    PortedOp {
        name: "i_call_ext",
        emitter: EmitterKind::CallExternal,
    },
    PortedOp {
        name: "i_yield",
        emitter: EmitterKind::CallExternal,
    },
    PortedOp {
        name: "i_hibernate",
        emitter: EmitterKind::CallExternal,
    },
    PortedOp {
        name: "i_perf_counter",
        emitter: EmitterKind::CallExternal,
    },
    PortedOp {
        name: "i_load_nif",
        emitter: EmitterKind::LoadNif,
    },
    PortedOp {
        name: "i_call_on_load_function",
        emitter: EmitterKind::CallExternal,
    },
    PortedOp {
        name: "i_call_ext_last",
        emitter: EmitterKind::CallExternal,
    },
    PortedOp {
        name: "i_call_ext_only",
        emitter: EmitterKind::CallExternal,
    },
    PortedOp {
        name: "call_light_bif",
        emitter: EmitterKind::CallExternal,
    },
    PortedOp {
        name: "bif_hd",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_tl",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_element",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_node",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_bit_size",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_byte_size",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_tuple_size",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_map_get",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_is_map_key",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_max",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_min",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_map_size",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_is_eq_exact",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_is_ne_exact",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_is_ge",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_is_lt",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_length",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_self",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "self",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_abs",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "move_two_trim",
        emitter: EmitterKind::Fused,
    },
    PortedOp {
        name: "move_call_ext_last",
        emitter: EmitterKind::Fused,
    },
    PortedOp {
        name: "mark_unreachable",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "int_code_end",
        emitter: EmitterKind::Metadata,
    },
    PortedOp {
        name: "is_int_ge",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_any_native_record",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_native_record",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_record_accessible",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "get_record_field",
        emitter: EmitterKind::Records,
    },
    PortedOp {
        name: "i_get_record_elements",
        emitter: EmitterKind::Records,
    },
    PortedOp {
        name: "i_create_local_native_record",
        emitter: EmitterKind::Records,
    },
    PortedOp {
        name: "i_create_native_record",
        emitter: EmitterKind::Records,
    },
    PortedOp {
        name: "i_update_native_record",
        emitter: EmitterKind::Records,
    },
    PortedOp {
        name: "is_int_in_range",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_in_range",
        emitter: EmitterKind::Guard,
    },
    PortedOp {
        name: "is_ge_lt",
        emitter: EmitterKind::PairedRangeGuard,
    },
    PortedOp {
        name: "is_ge_ge",
        emitter: EmitterKind::PairedRangeGuard,
    },
    PortedOp {
        name: "i_get_map_element",
        emitter: EmitterKind::MapLookup,
    },
    PortedOp {
        name: "i_get_map_element_hash",
        emitter: EmitterKind::MapLookup,
    },
    PortedOp {
        name: "i_get_map_elements",
        emitter: EmitterKind::MapElements,
    },
    PortedOp {
        name: "get_map_elements",
        emitter: EmitterKind::MapElements,
    },
    PortedOp {
        name: "update_map_assoc",
        emitter: EmitterKind::MapUpdate,
    },
    PortedOp {
        name: "update_map_exact",
        emitter: EmitterKind::MapUpdate,
    },
    PortedOp {
        name: "new_map",
        emitter: EmitterKind::MapCreate,
    },
    PortedOp {
        name: "i_new_small_map_lit",
        emitter: EmitterKind::MapCreate,
    },
    PortedOp {
        name: "call_bif_mfa",
        emitter: EmitterKind::BifMfa,
    },
    PortedOp {
        name: "i_bs_start_match3",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "bs_get_integer2",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_match",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_match_test_heap",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_get_binary2",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_get_bin_and_tail",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_get_utf8",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_get_utf16",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_get_float2",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "get_float2",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_skip_utf8",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_skip_utf16",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_validate_unicode_retract",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_match_string",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_skip_bits2",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "i_bs_create_bin",
        emitter: EmitterKind::BsConstruct,
    },
    PortedOp {
        name: "i_rem_div",
        emitter: EmitterKind::Rem,
    },
    PortedOp {
        name: "i_div_rem",
        emitter: EmitterKind::Rem,
    },
    PortedOp {
        name: "i_m_div",
        emitter: EmitterKind::IntDiv,
    },
    PortedOp {
        name: "catch",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "try",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "catch_end",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "try_case",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "try_end",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "try_end_deallocate",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "bs_init_writable",
        emitter: EmitterKind::BsConstruct,
    },
    PortedOp {
        name: "try_end_move_deallocate",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "try_case_end",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "case_end",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "badmatch",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "if_end",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "badrecord",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "raise",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "raw_raise",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "node",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "build_stacktrace",
        emitter: EmitterKind::Catch,
    },
    PortedOp {
        name: "i_make_fun3",
        emitter: EmitterKind::Fun,
    },
    PortedOp {
        name: "i_lambda_trampoline",
        emitter: EmitterKind::Fun,
    },
    PortedOp {
        name: "i_call_fun",
        emitter: EmitterKind::Fun,
    },
    PortedOp {
        name: "i_call_fun_last",
        emitter: EmitterKind::Fun,
    },
    PortedOp {
        name: "i_call_fun2",
        emitter: EmitterKind::Fun,
    },
    PortedOp {
        name: "i_call_fun2_last",
        emitter: EmitterKind::Fun,
    },
    PortedOp {
        name: "send",
        emitter: EmitterKind::Fun,
    },
    PortedOp {
        name: "apply",
        emitter: EmitterKind::Apply,
    },
    PortedOp {
        name: "i_bif1",
        emitter: EmitterKind::Bif,
    },
    PortedOp {
        name: "i_bif2",
        emitter: EmitterKind::Bif,
    },
    PortedOp {
        name: "i_bif3",
        emitter: EmitterKind::Bif,
    },
    PortedOp {
        name: "nofail_bif1",
        emitter: EmitterKind::Bif,
    },
    PortedOp {
        name: "nofail_bif2",
        emitter: EmitterKind::Bif,
    },
    PortedOp {
        name: "recv_marker_reserve",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "recv_marker_bind",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "recv_marker_clear",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "recv_marker_use",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "i_loop_rec",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "remove_message",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "loop_rec_end",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "wait_unlocked",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "wait_locked",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "wait_timeout_unlocked",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "wait_timeout_locked",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "timeout",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "timeout_locked",
        emitter: EmitterKind::Receive,
    },
    PortedOp {
        name: "fload",
        emitter: EmitterKind::Float,
    },
    PortedOp {
        name: "fstore",
        emitter: EmitterKind::Float,
    },
    PortedOp {
        name: "fconv",
        emitter: EmitterKind::Float,
    },
    PortedOp {
        name: "i_fadd",
        emitter: EmitterKind::Float,
    },
    PortedOp {
        name: "i_fsub",
        emitter: EmitterKind::Float,
    },
    PortedOp {
        name: "i_fmul",
        emitter: EmitterKind::Float,
    },
    PortedOp {
        name: "i_fdiv",
        emitter: EmitterKind::Float,
    },
    PortedOp {
        name: "i_fnegate",
        emitter: EmitterKind::Float,
    },
    PortedOp {
        name: "apply_last",
        emitter: EmitterKind::Apply,
    },
    PortedOp {
        name: "i_apply",
        emitter: EmitterKind::Apply,
    },
    PortedOp {
        name: "i_apply_last",
        emitter: EmitterKind::Apply,
    },
    PortedOp {
        name: "i_apply_only",
        emitter: EmitterKind::Apply,
    },
    PortedOp {
        name: "i_apply_fun",
        emitter: EmitterKind::Apply,
    },
    PortedOp {
        name: "i_apply_fun_last",
        emitter: EmitterKind::Apply,
    },
    PortedOp {
        name: "i_apply_fun_only",
        emitter: EmitterKind::Apply,
    },
    PortedOp {
        name: "i_bs_get_position",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "bs_set_position",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "bs_get_tail",
        emitter: EmitterKind::BsMatch,
    },
    PortedOp {
        name: "swap2",
        emitter: EmitterKind::Swap2,
    },
    PortedOp {
        name: "swap3",
        emitter: EmitterKind::Swap3,
    },
    PortedOp {
        name: "swap4",
        emitter: EmitterKind::Swap4,
    },
    PortedOp {
        name: "get_tuple_element_swap",
        emitter: EmitterKind::GetTupleElementSwap,
    },
    PortedOp {
        name: "i_length_setup",
        emitter: EmitterKind::LengthSetup,
    },
    PortedOp {
        name: "i_length",
        emitter: EmitterKind::Length,
    },
    PortedOp {
        name: "bif_and",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_or",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "bif_not",
        emitter: EmitterKind::GuardBif,
    },
    PortedOp {
        name: "i_select_val_lins",
        emitter: EmitterKind::SelectVal,
    },
    PortedOp {
        name: "i_select_val_bins",
        emitter: EmitterKind::SelectVal,
    },
    PortedOp {
        name: "i_select_val2",
        emitter: EmitterKind::SelectVal2,
    },
    PortedOp {
        name: "i_select_tuple_arity",
        emitter: EmitterKind::SelectTupleArity,
    },
    PortedOp {
        name: "i_select_tuple_arity2",
        emitter: EmitterKind::SelectTupleArity2,
    },
    PortedOp {
        name: "i_jump_on_val",
        emitter: EmitterKind::JumpOnVal,
    },
    PortedOp {
        name: "i_jump_on_val_zero",
        emitter: EmitterKind::JumpOnValZero,
    },
    PortedOp {
        name: "jump",
        emitter: EmitterKind::Jump,
    },
];

/// A successfully compiled BEAM function.
pub struct CompiledFunction {
    /// Function name: the text of `atom`.
    pub name: &'static str,
    /// Function arity.
    pub arity: u8,
    /// The label of its `func_info` in the source module (`i_func_label`).
    pub label: u32,
    /// The entry label: the label that follows its `func_info` (the target of exports and
    /// lambdas).
    pub entry_label: u32,
    /// The global atom index of the function name.
    pub atom: u32,
}

/// What `load_code` found out while it emitted a module into `stp->ba`.
pub struct EmittedModule {
    /// Module name.
    pub name: String,
    /// The emitted functions.
    pub functions: Vec<CompiledFunction>,
    /// The index in `functions` of the `-on_load` function.
    pub on_load: Option<usize>,
}

/// Parsed module and its native function entries.
pub struct CompiledModule {
    /// Module name.
    pub name: String,
    /// Native functions that can be entered while this object is alive.
    pub functions: Vec<CompiledFunction>,
    /// The index in `functions` of the `-on_load` function.
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp (emit_on_load, getOnLoad),
    // OTP-29.1.1.
    pub on_load: Option<usize>,
    /// Owns the executable mapping containing `functions` entries.
    pub native: FinalizedModule,
    literal_area: Option<arinsal_term::LiteralAreaOwner>,
}

impl CompiledModule {
    /// Returns a safe native entry handle tied to this module's executable mapping.
    pub fn entry(&self, function: &CompiledFunction) -> Option<NativeEntry<'_>> {
        self.native.function_entry(function.label)
    }
}

/// Parse a module and emit all its functions.
pub fn compile_module(
    beam_bytes: &[u8],
    ga: &BeamGlobalAssembler,
) -> Result<CompiledModule, CompileError> {
    let mut stp = beamops::LoaderState::new();
    beamops::beamfile_read(beam_bytes, &mut stp.beam)
        .map_err(|error| CompileError::Parse(format!("{error:?}")))?;
    let name = module_name(&stp.beam);
    let fail = |error: String| CompileError::Assemble(format!("{name}: {error}"));
    let imports = crate::bif_imports(&stp.beam);
    stp.beam_load_prepare_emit(&imports, false, CoverageMode::None)
        .map_err(|error| fail(error.to_string()))?;
    let compiled = finish_compile_module(&mut stp, beam_bytes, ga);
    // `beam_load_prepared_dtor`.
    crate::raw::beamasm_delete_assembler(&mut stp);
    compiled
}

/// The emit and `beam_load_finish_emit` of [`compile_module`].
fn finish_compile_module(
    stp: &mut beamops::LoaderState,
    beam_bytes: &[u8],
    ga: &BeamGlobalAssembler,
) -> Result<CompiledModule, CompileError> {
    let emitted = emit_parsed_module(stp, beam_bytes, ga)?;
    let strings = stp.strings(beam_bytes);
    crate::raw::beamasm_ba_mut(stp)
        .expect("stp->ba of load_code")
        .embed_rodata("str", strings);
    let mut compiled = beamasm_codegen(stp, emitted)?;
    let name = &compiled.name;
    let beam = &mut stp.beam;
    let area = beam::beamfile_move_literals(beam);
    let statics = 0..beam.static_literals.count() as i64;
    let dynamics = (0..beam.dynamic_literals.count() as i64).map(|i| !i);
    for index in statics.chain(dynamics) {
        let literal = beam::beamfile_get_literal(beam, index);
        compiled
            .native
            .patch_literal(index, literal.tagged_word())
            .map_err(|error| {
                CompileError::Assemble(format!("{name}: literal {index}: {error:?}"))
            })?;
    }
    compiled
        .native
        .patch_strings()
        .map_err(|error| CompileError::Assemble(format!("{name}: string table: {error:?}")))?;
    compiled.literal_area = Some(area);
    Ok(compiled)
}

/// The text of the module atom of `beam`.
fn module_name(beam: &BeamFile) -> &'static str {
    arinsal_term::global_atoms()
        .text(beam.module_atom())
        .unwrap_or_default()
}

/// The operation of `beamasm_emit`: a generic operation number with its operands.
struct OpView<'a> {
    id: u16,
    operands: &'a [BeamOpArg],
    massaged: &'a [ArgVal],
    /// `stp->beam.strings` in the bytes the module was read from.
    strings: &'a [u8],
}

impl OpView<'_> {
    fn name(&self) -> &'static str {
        beamops::generic_op_name(self.id)
    }

    fn operands(&self) -> &[BeamOpArg] {
        self.operands
    }
}

/// The module assembler as the receiver of `load_code`: the functions are emitted one after
/// the other as the operations arrive (`beamasm_emit` of erts), with no pass over them first.
struct ModuleCompiler<'a> {
    ga: &'a BeamGlobalAssembler,
    compiled: Vec<CompiledFunction>,
    on_load: Option<usize>,
    massaged: Vec<ArgVal>,
    /// `stp->beam.strings` in the bytes the module was read from.
    strings: &'a [u8],
}

impl ModuleCompiler<'_> {
    /// `i_func_label` starts a function; its name and arity arrive with its `i_func_info`
    /// (`name_function`), as the `int_func_start` generator of erts orders them.
    fn begin_function(&mut self, assembler: &mut BeamModuleAssembler, label: u32) {
        assembler.begin_dump_function_unnamed();
        self.compiled.push(CompiledFunction {
            name: "",
            arity: 0,
            label,
            entry_label: 0,
            atom: 0,
        });
    }

    /// `i_func_info` names the function that `begin_function` started.
    fn name_function(
        &mut self,
        assembler: &mut BeamModuleAssembler,
        operands: &[BeamOpArg],
    ) -> Result<(), String> {
        let (Some(atom_op), Some(arity)) = (
            operands.get(2).filter(|op| op.ty == TAG_A),
            operands.get(3).and_then(|operand| as_u32(Some(operand))),
        ) else {
            return Err("i_func_info expects atom and arity operands".to_owned());
        };
        let atom = atom_op.val as u32;
        let name = beamops::atom_name(atom).unwrap_or("<unknown>");
        let arity = arity.min(255) as u8;
        let index = self
            .compiled
            .len()
            .checked_sub(1)
            .ok_or("i_func_info outside a function")?;
        let function = &mut self.compiled[index];
        function.name = name;
        function.arity = arity;
        function.atom = atom;
        assembler.name_dump_function(name, arity);
        Ok(())
    }
}

impl OpSink for ModuleCompiler<'_> {
    fn emit(
        &mut self,
        state: &mut beamops::LoaderState,
        op: u16,
        specific: u16,
        operands: &[BeamOpArg],
    ) -> Result<(), String> {
        crate::raw::with_ba(state, |assembler, state| {
            self.emit_op(assembler, state, op, specific, operands)
        })
    }
}

impl ModuleCompiler<'_> {
    /// `beam_load_emit_op(stp, tmp_op)` into `stp->ba`.
    // Port of erts/emulator/beam/jit/asm_load.c:357-772 (beam_load_emit_op), OTP-29.1.1.
    fn emit_op(
        &mut self,
        assembler: &mut BeamModuleAssembler,
        state: &mut beamops::LoaderState,
        op: u16,
        specific: u16,
        operands: &[BeamOpArg],
    ) -> Result<(), String> {
        let id = i32::from(op);
        if id == erts_tables::GENOP_I_BS_CREATE_BIN_4 {
            crate::beam_load_emit_op(state, "jItd", operands, &mut self.massaged).map_err(
                |error| {
                    let view = OpView {
                        id: op,
                        operands,
                        massaged: &[],
                        strings: &[],
                    };
                    describe(&view, &EmitError::Operand(error.into()))
                },
            )?;
        }
        if id == erts_tables::GENOP_I_FUNC_LABEL_1 {
            let label = operands
                .first()
                .filter(|arg| arg.ty == TAG_U)
                .ok_or("i_func_label without a label")?;
            let label = state.define_label(label.val).map_err(String::from)?;
            self.begin_function(assembler, label);
        } else if id == erts_tables::GENOP_LABEL_1 {
            if let Some(arg) = operands.first().filter(|arg| arg.ty == TAG_U) {
                state.define_label(arg.val).map_err(String::from)?;
            }
        } else if id == erts_tables::GENOP_I_FUNC_INFO_4 {
            state.enter_function().map_err(String::from)?;
            self.name_function(assembler, operands)?;
        } else if id == erts_tables::GENOP_ALIGNED_LABEL_2
            || id == erts_tables::GENOP_FUNC_PROLOGUE_2
        {
            if let Some(arg) = operands.first().filter(|arg| arg.ty == TAG_U) {
                state.define_label(arg.val).map_err(String::from)?;
            }
            // The first label after the `func_info` is the entry label.
            if let Some(function) = self.compiled.last_mut()
                && function.entry_label == 0
            {
                function.entry_label = as_u32(operands.first()).unwrap_or(0);
            }
        } else if id == erts_tables::GENOP_NIF_START_0 {
            state.mark_nif().map_err(String::from)?;
        } else if id == erts_tables::GENOP_FUNC_LINE_1 || id == erts_tables::GENOP_EMPTY_FUNC_LINE_0
        {
            // The first line instruction of a function, preceding the func_info instruction.
            state.set_func_line();
        } else if id == erts_tables::GENOP_ON_LOAD_0 {
            self.on_load = self.compiled.len().checked_sub(1);
        } else if id == erts_tables::GENOP_INT_CODE_END_0 {
            state.check_function_count().map_err(String::from)?;
        }

        let Self {
            ga,
            massaged,
            strings,
            ..
        } = self;
        let view = OpView {
            id: op,
            operands,
            massaged,
            strings,
        };
        let dump_enabled = assembler.dump_enabled();
        let start = if dump_enabled {
            assembler.code_offset()
        } else {
            0
        };
        let shared: &beamops::LoaderState = state;
        crate::raw::emit_with_file(assembler, shared.beam(), |assembler| {
            dispatch_specific_op(specific, assembler, &view, shared, ga)
        })
        .map_err(|error| describe(&view, &error))?;
        // Port of erts/emulator/beam/jit/asm_load.c:663-772 (beam_load_emit_op after
        // `beamasm_emit`): the line entries, the coverage counters and the debug locations.
        let coverage_mode = CoverageMode::from_word(
            state
                .load_hdr()
                .expect("load_hdr of beam_load_prepare_emit")
                .coverage_mode,
        );
        let pos = assembler.code_offset();
        let item = || number(operands.first()).map(u64::from);
        let mut slot = None;
        if id == erts_tables::GENOP_FUNC_LINE_1 {
            // The beginning of a new function: insert the line entry even if it repeats the
            // previous one.
            state.add_line_entry(pos, item()?, true)?;
        } else if id == erts_tables::GENOP_LINE_1 {
            state.add_line_entry(pos, item()?, false)?;
        } else if id == erts_tables::GENOP_EXECUTABLE_LINE_2 {
            state.add_line_entry(pos, item()?, false)?;
            if matches!(
                coverage_mode,
                CoverageMode::Line | CoverageMode::LineCounters
            ) {
                let loc_index = state.current_li - 1;
                state.set_line_coverage(loc_index, number(operands.get(1))?);
                slot = Some(loc_index as usize);
            }
        } else if id == erts_tables::GENOP_I_DEBUG_LINE_3 {
            let index = u64::from(number(operands.get(1))?).wrapping_sub(1) as usize;
            let item_count = state.beam().debug.item_count();
            if index >= item_count {
                return Err(format!(
                    "debug_line index {index} out of range (only {item_count} entries)"
                ));
            }
            // Each i_debug_line is a distinct instrumentation point and none may be missed (so
            // they all can be selected): keep duplicates.
            state.add_line_entry(pos, item()?, true)?;
            let location_index = state.current_li - 1;
            let item = &mut state.beam_mut().debug.items_mut()[index];
            debug_assert_eq!(item.location_index, u32::MAX);
            item.location_index = location_index;
        } else if id == erts_tables::GENOP_INT_CODE_END_0 {
            if matches!(
                coverage_mode,
                CoverageMode::Line | CoverageMode::LineCounters
            ) {
                let current_li = state.current_li;
                state
                    .load_hdr_mut()
                    .expect("load_hdr of beam_load_prepare_emit")
                    .line_coverage_len = u64::from(current_li);
            }
        } else if id == erts_tables::GENOP_I_TEST_YIELD_0
            && matches!(
                coverage_mode,
                CoverageMode::Function | CoverageMode::FunctionCounters
            )
        {
            slot = Some(state.function_number() - 1);
        }
        if let Some(slot) = slot {
            // `beamasm_emit_coverage(stp->ba, stp->coverage, index, size)`.
            let stores_flags = matches!(coverage_mode, CoverageMode::Function | CoverageMode::Line);
            let size = if stores_flags { 1 } else { 8 };
            assembler
                .emit_coverage(state.coverage() + slot * size, stores_flags)
                .map_err(|error| format!("{error:?}"))?;
        }
        if dump_enabled {
            let end = assembler.code_offset();
            assembler.record_dump_instruction(
                format!("{} {:?}", view.name(), view.operands()),
                start,
                end,
            );
        }
        Ok(())
    }
}

fn describe(op: &OpView<'_>, error: &EmitError) -> String {
    format!("{}: {error}; operands {:?}", op.name(), op.operands())
}

/// `stp->ba = beamasm_new_assembler(...)`, then `load_code`: every function of the module
/// emitted into `stp->ba` (`beam_load_emit_op`).
// Port of erts/emulator/beam/jit/asm_load.c:47-53 (beam_load_prepare_emit) and
// beam_load.c (load_code) with jit/asm_load.c (beam_load_emit_op), OTP-29.1.1.
pub fn emit_parsed_module(
    state: &mut beamops::LoaderState,
    input: &[u8],
    ga: &BeamGlobalAssembler,
) -> Result<EmittedModule, CompileError> {
    let beam = state.beam();
    let name = module_name(beam);
    let fail = |error: String| CompileError::Assemble(format!("{name}: {error}"));
    let mut assembler = BeamModuleAssembler::new();
    assembler.set_function_count(beam.code.function_count as usize);
    assembler.set_beam_types(crate::beam_asm::beam_types(beam));
    assembler.set_yield_fragments(ga.yield_entries());
    assembler.set_arith_compare_shared(ga.arith_compare_shared());
    assembler.set_eq_exact_list_shared(ga.is_eq_exact_list_shared());
    assembler.set_element_guard_shared(ga.bif_element_guard_shared());
    assembler.set_bif_fragments(ga.bif_fragments());
    assembler.set_map_error_fragments(
        ga.map_get_badmap(),
        ga.map_get_badkey(),
        ga.map_size_error(),
    );
    assembler.enable_dump(name);
    let mut compiler = ModuleCompiler {
        ga,
        compiled: Vec::new(),
        on_load: None,
        massaged: Vec::new(),
        strings: state.strings(input),
    };

    // The lambdas of functions that are emitted get their table entries first, so the
    // `make_fun` and `call_fun` operations find them.
    for (index, lambda) in beam.lambdas.entries().iter().enumerate() {
        let total_arity = u8::try_from(lambda.arity).map_err(|_| {
            fail(format!(
                "lambda {} has invalid total arity {}",
                lambda.index, lambda.arity
            ))
        })?;
        let num_free = u8::try_from(lambda.num_free).map_err(|_| {
            fail(format!(
                "lambda {} has invalid free variable count {}",
                lambda.index, lambda.num_free
            ))
        })?;
        assembler
            .register_lambda(index as u32, lambda.label as u32, total_arity, num_free)
            .map_err(|error| fail(format!("lambda {index}: {error:?}")))?;
    }
    crate::raw::set_ba(state, assembler);
    beamops::load_code(state, input, &mut compiler).map_err(|error| fail(error.to_string()))?;

    let ModuleCompiler {
        compiled, on_load, ..
    } = compiler;
    Ok(EmittedModule {
        name: name.to_owned(),
        functions: compiled,
        on_load,
    })
}

/// `beamasm_codegen(stp->ba, ...)`: the executable mapping of the module emitted into
/// `stp->ba`, with the sections `beam_load_finish_emit` embedded.
// Port of erts/emulator/beam/jit/beam_jit_main.cpp:620-633 (beamasm_codegen), OTP-29.1.1.
pub fn beamasm_codegen(
    state: &mut beamops::LoaderState,
    emitted: EmittedModule,
) -> Result<CompiledModule, CompileError> {
    let fail = |error: String| CompileError::Assemble(format!("{}: {error}", emitted.name));
    let assembler = crate::raw::beamasm_ba_mut(state).expect("stp->ba of load_code");
    assembler
        .emit_missing_lambda_trampolines()
        .map_err(|error| fail(format!("{error:?}")))?;
    let native = assembler
        .codegen()
        .map_err(|error| fail(format!("{error:?}")))?;
    for function in &emitted.functions {
        if !native.entries.contains_key(&function.label) {
            return Err(fail(format!(
                "function {}/{} has no native entry",
                function.name, function.arity
            )));
        }
    }
    Ok(CompiledModule {
        name: emitted.name,
        functions: emitted.functions,
        on_load: emitted.on_load,
        native,
        literal_area: None,
    })
}

/// FNV-1a over an operation name: the index is read once per instruction, and SipHash costs more
/// than the lookup is worth for a key of a dozen bytes.
#[derive(Default, Clone, Copy)]
struct OpNameHasher(u64);

impl std::hash::Hasher for OpNameHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        let mut hash = if self.0 == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            self.0
        };
        for byte in bytes {
            hash = (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = hash;
    }
}

type PortedIndex = std::collections::HashMap<
    &'static str,
    EmitterKind,
    std::hash::BuildHasherDefault<OpNameHasher>,
>;

fn ported_index() -> &'static PortedIndex {
    static INDEX: std::sync::OnceLock<PortedIndex> = std::sync::OnceLock::new();
    INDEX.get_or_init(|| PORTED_OPS.iter().map(|op| (op.name, op.emitter)).collect())
}

/// Report missing operations in order, without counting repeated uses twice.
pub fn missing_ops(ops: &[SpecificOp]) -> Vec<String> {
    let known = ported_index();
    let mut missing = BTreeSet::new();
    let mut ordered = Vec::new();
    for op in ops {
        let name = op.name();
        if !known.contains_key(name) && missing.insert(name) {
            ordered.push(name.to_owned());
        }
    }
    ordered
}

/// Compile all `.beam` files under one or more directories and print a coverage summary.
pub fn coverage(directories: &[String]) -> Result<(), CompileError> {
    let mut files = Vec::new();
    for directory in directories {
        collect_beams(Path::new(directory), &mut files)?;
    }
    files.sort();
    let mut module_count = 0usize;
    let mut functions = 0usize;
    let mut native_functions = 0usize;
    let mut blocked: BTreeMap<String, usize> = BTreeMap::new();
    for path in files {
        let bytes = fs::read(&path)
            .map_err(|error| CompileError::Io(path.display().to_string(), error.to_string()))?;
        let mut beam = BeamFile::default();
        beamops::beamfile_read(&bytes, &mut beam)
            .map_err(|error| CompileError::Parse(format!("{error:?}")))?;
        let name = module_name(&beam);
        let specialized = beamops::transform_module(&bytes)
            .map_err(|error| CompileError::Assemble(format!("{name}: {error}")))?;
        module_count += 1;
        let mut labels = BTreeSet::new();
        let mut candidates = Vec::new();
        for ops in specialized {
            let (name, arity, label) = function_identity(&ops);
            labels.extend(ops.iter().filter_map(|op| match op.name() {
                "i_func_label" | "label" | "aligned_label" => as_u32(op.operands().first()),
                _ => None,
            }));
            let missing = missing_ops(&ops);
            candidates.push((name, arity, label, ops, missing));
        }
        let mut is_native = candidates
            .iter()
            .map(|(_, _, _, _, missing)| missing.is_empty())
            .collect::<Vec<_>>();
        for (index, (_, _, _, ops, _)) in candidates.iter().enumerate() {
            if is_native[index]
                && ops
                    .iter()
                    .filter_map(call_target)
                    .any(|target| !labels.contains(&target))
            {
                is_native[index] = false;
            }
        }
        functions += candidates.len();
        for (index, (_, _, _, _, missing)) in candidates.into_iter().enumerate() {
            if is_native[index] {
                native_functions += 1;
            } else {
                for op in missing {
                    *blocked.entry(op).or_default() += 1;
                }
            }
        }
    }
    let percent = if functions == 0 {
        0.0
    } else {
        (native_functions as f64 * 100.0) / functions as f64
    };
    println!(
        "Modules: {module_count}; functions: {functions}; fully native: {native_functions} ({percent:.2}%)"
    );
    println!("Top missing ops (functions blocked):");
    let mut ranking = blocked.into_iter().collect::<Vec<_>>();
    ranking.sort_by(|(a_name, a_count), (b_name, b_count)| {
        b_count.cmp(a_count).then_with(|| a_name.cmp(b_name))
    });
    for (name, count) in ranking.into_iter().take(30) {
        println!("{count:>8}  {name}");
    }
    Ok(())
}

fn collect_beams(path: &Path, result: &mut Vec<std::path::PathBuf>) -> Result<(), CompileError> {
    let entries = fs::read_dir(path)
        .map_err(|error| CompileError::Io(path.display().to_string(), error.to_string()))?;
    for entry in entries {
        let entry = entry
            .map_err(|error| CompileError::Io(path.display().to_string(), error.to_string()))?;
        let entry_path = entry.path();
        if entry_path.is_dir() {
            collect_beams(&entry_path, result)?;
        } else if entry_path
            .extension()
            .is_some_and(|extension| extension == "beam")
        {
            result.push(entry_path);
        }
    }
    Ok(())
}

fn function_identity(ops: &[SpecificOp]) -> (String, u8, u32) {
    let mut label = 0;
    let mut name = "<unknown>".to_owned();
    let mut arity = 0;
    for op in ops {
        match op.name() {
            "i_func_label" => label = as_u32(op.operands().first()).unwrap_or(label),
            "i_func_info" if op.operands().len() >= 4 => {
                if let Some(index) = as_u32(op.operands().get(2)) {
                    name = beamops::atom_name(index).unwrap_or("<unknown>").to_owned();
                }
                arity = as_u32(op.operands().get(3)).unwrap_or(0).min(255) as u8;
            }
            _ => {}
        }
    }
    (name, arity, label)
}

fn as_u32(value: Option<&BeamOpArg>) -> Option<u32> {
    let op = *value?;
    match op.ty {
        TAG_F | TAG_A => Some(op.val as u32),
        TAG_P => Some(0),
        TAG_U => u32::try_from(op.val).ok(),
        TAG_I => u32::try_from(op.val as i64).ok(),
        _ => None,
    }
}

fn call_target(op: &SpecificOp) -> Option<u32> {
    match op.name() {
        "i_call" | "i_call_only" | "i_call_last" => as_u32(op.operands().first()),
        "move_call_last" => as_u32(op.operands().get(2)),
        _ => None,
    }
}

/// Maps `i_call_fun2` Safe operand: atom → Dynamic, lambda index → Lambda(id).
// Port of erts/emulator/beam/jit/arm/ops.tab:879-880 (`aF`) and instr_fun.cpp:402-423, OTP-29.1.1.
fn fun_call_tag(value: Option<&BeamOpArg>) -> Result<FunCallTag, EmitError> {
    let op = *value.ok_or_else(|| EmitError::Operand("missing call_fun2 tag".to_owned()))?;
    match op.ty {
        TAG_A => {
            let index = op.val as u32;
            let name = beamops::atom_name(index)
                .ok_or_else(|| EmitError::Operand(format!("unknown call_fun2 atom {index}")))?;
            if name == "safe" {
                Ok(FunCallTag::DynamicSafe)
            } else if name == "unsafe" {
                Ok(FunCallTag::Dynamic)
            } else {
                Err(EmitError::Operand(format!(
                    "unsupported call_fun2 tag atom {name}"
                )))
            }
        }
        TAG_I => {
            let index = u32::try_from(op.val as i64).map_err(|_| {
                EmitError::Operand("call_fun2 lambda index out of range".to_owned())
            })?;
            Ok(FunCallTag::Lambda(index))
        }
        TAG_U => {
            let index = u32::try_from(op.val).map_err(|_| {
                EmitError::Operand("call_fun2 lambda index out of range".to_owned())
            })?;
            Ok(FunCallTag::Lambda(index))
        }
        _ => Err(EmitError::Operand(
            "call_fun2 tag must be atom or lambda index".to_owned(),
        )),
    }
}

/// `ArgXRegister(index)`, within the scheduler's X register array; the target assembler
/// decides which X registers it keeps in machine registers.
fn x_register(index: u32) -> Result<ArgVal, String> {
    match index {
        0..1024 => Ok(ArgVal::X(index)),
        _ => Err("X register index exceeds scheduler register array".to_owned()),
    }
}

fn arg(value: Option<&BeamOpArg>, _beam: &BeamFile) -> Result<ArgVal, String> {
    let op = *value.ok_or_else(|| "missing operand".to_owned())?;
    match op.ty {
        TAG_X => x_register(op.reg_index()),
        TAG_Y => Ok(ArgVal::Y(op.reg_index())),
        TAG_F => Ok(ArgVal::Label(op.val as u32)),
        TAG_P => Ok(ArgVal::Label(0)),
        // Port of erts/emulator/beam/jit/asm_load.c (beam_load_emit_op), OTP-29.1.1.
        // The loader has already interned atoms. Export operands remain import slots.
        TAG_A => Ok(ArgVal::Immediate(Term::atom(Atom(op.val as u32)).word())),
        TAG_Q => Ok(ArgVal::Literal(op.val as i64)),
        TAG_I => Ok(ArgVal::Immediate(op.val.wrapping_shl(4) | 0xf)),
        TAG_U => Ok(ArgVal::Immediate(op.val)),
        // Port of erts/emulator/beam/jit/asm_load.c:604-607 (case TAG_v), OTP-29.1.1:
        // preserve the tuple's make_arityval header immediate.
        TAG_V => Ok(ArgVal::Immediate(op.val)),
        TAG_N => Ok(ArgVal::Immediate(0x3b)),
        _ => Err("operand form is not accepted by the module assembler".to_owned()),
    }
}

fn typed_arg(
    value: Option<&BeamOpArg>,
    state: &beamops::LoaderState,
) -> Result<arinsal_beamasm::types::TypedArg, String> {
    Ok(arinsal_beamasm::types::TypedArg::new(
        arg(value, state.beam())?,
        operand_type(value, state),
    ))
}

/// The compiler type of an operand: its `Type` chunk entry for a typed register, the type of a
/// literal, otherwise `Any`.
// Port of erts/emulator/beam/jit/beam_jit_common.hpp:229-282 (getTypeEntry, getTypeUnion),
// OTP-29.1.1.
fn operand_type(value: Option<&BeamOpArg>, state: &beamops::LoaderState) -> ArgType {
    match value {
        Some(op) if (op.ty == TAG_X || op.ty == TAG_Y) && op.reg_type() != 0 => {
            crate::beam_asm::beam_types(state.beam())
                .get(op.reg_type() as usize)
                .copied()
                .unwrap_or(ArgType::ANY)
        }
        Some(op) if op.ty == TAG_Q => {
            state
                .get_literal(op.val as i64)
                .map_or(ArgType::ANY, |literal| ArgType {
                    union_bits: constant_type_union(literal),
                    min: None,
                    max: None,
                    unit: 1,
                })
        }
        _ => ArgType::ANY,
    }
}

/// Whether OTP's Type chunk proves a BIF's map operand is exactly a map.
fn operand_is_exact_map(value: Option<&BeamOpArg>, state: &beamops::LoaderState) -> bool {
    operand_type(value, state).union_bits == arinsal_beamasm::types::type_id::MAP
}

/// Whether a typed BIF operand may be immediate, matching erts `maybe_one_of`.
fn operand_maybe_one_of(
    value: Option<&BeamOpArg>,
    state: &beamops::LoaderState,
    mask: u16,
) -> bool {
    operand_type(value, state).union_bits & mask != 0
}

/// Orders a map instruction's key/value vector by flatmap key order.
// Port of erts/emulator/beam/beam_transform_helpers.c:54-110 (beam_load_map_key_sort),
// OTP-29.1.1: a single pair is already sorted; several pairs need literal keys.
/// `Live` of a bit-syntax match command: `nil` when the command cannot allocate.
fn number(value: Option<&BeamOpArg>) -> Result<u32, String> {
    let Some(op) = value else {
        return Err("expected nonnegative integer operand".to_owned());
    };
    match op.ty {
        TAG_F => Ok(op.val as u32),
        TAG_P => Ok(0),
        TAG_U => {
            u32::try_from(op.val).map_err(|_| "expected nonnegative integer operand".to_owned())
        }
        // TAG_i is still a tagged signed immediate; a few emitter paths use this helper for
        // operands that are defined as a label-or-integer word.
        TAG_I => u32::try_from(op.val as i64)
            .map_err(|_| "expected nonnegative integer operand".to_owned()),
        _ => Err("expected nonnegative integer operand".to_owned()),
    }
}

/// Operand that is either an untagged count or an existing term for the bit-syntax API.
fn small_or_arg(value: Option<&BeamOpArg>, beam: &BeamFile) -> Result<ArgVal, EmitError> {
    match value {
        Some(op) if op.ty == TAG_U && op.val < (1 << 59) => {
            Ok(ArgVal::Immediate((op.val << 4) | 0xf))
        }
        Some(op) if op.ty == TAG_U => Err(EmitError::Operand(
            "unsigned operand does not fit a small integer".to_owned(),
        )),
        other => arg(other, beam).map_err(EmitError::Operand),
    }
}

/// Converts an untagged tuple arity to the header immediate used by BeamAsm.
// Port of erts/emulator/beam/jit/asm_load.c:486-490 (case 'A'), OTP-29.1.1.
fn arity_value(value: Option<&BeamOpArg>, beam: &BeamFile) -> Result<ArgVal, EmitError> {
    match value {
        Some(op) if op.ty == TAG_U => Ok(ArgVal::Immediate(op.val << 6)),
        Some(op) if op.ty == TAG_V => Ok(ArgVal::Immediate(op.val)),
        other => arg(other, beam).map_err(EmitError::Operand),
    }
}

/// Preserves a flags value as an operand for the module assembler's `bs_get_flags`.
fn bs_flags_arg(value: Option<&BeamOpArg>, beam: &BeamFile) -> Result<ArgVal, EmitError> {
    match value {
        Some(op) if op.ty == TAG_Q => Ok(ArgVal::Literal(op.val as i64)),
        Some(op) if op.ty == TAG_U || op.ty == TAG_I => Ok(ArgVal::Word(op.val)),
        other => arg(other, beam).map_err(EmitError::Operand),
    }
}

fn count_at_least(args: &[BeamOpArg], minimum: usize, name: &str) -> Result<(), EmitError> {
    if args.len() < minimum {
        Err(EmitError::Operand(format!(
            "{name} expects at least {minimum} operands, got {}",
            args.len()
        )))
    } else {
        Ok(())
    }
}

fn tuple_byte_offset(value: Option<&BeamOpArg>) -> Result<u32, String> {
    // ARM tuple loads use zero-based positions after the tuple header word.
    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:378-389, OTP-29.1.1.
    number(value)?
        .checked_add(1)
        .ok_or_else(|| "tuple element offset overflow".to_owned())?
        .checked_mul(8)
        .ok_or_else(|| "tuple element offset overflow".to_owned())
}

fn erlang_get_import(beam: &BeamFile, index: u32) -> bool {
    let Some(import) = beam.imports.entries().get(index as usize) else {
        return false;
    };
    let text = |term: arinsal_term::Term| {
        term.as_atom()
            .and_then(|atom| arinsal_term::global_atoms().text(atom))
    };
    text(import.module) == Some("erlang")
        && text(import.function) == Some("get")
        && import.arity == 1
}

include!(concat!(env!("OUT_DIR"), "/arm_specific_dispatch.rs"));

fn emit_op<const GENERIC: i32, const EMITTER: u8>(
    assembler: &mut BeamModuleAssembler,
    op: &OpView<'_>,
    state: &beamops::LoaderState,
    ga: &BeamGlobalAssembler,
) -> Result<(), EmitError> {
    let beam = state.beam();
    let emitter = emitter_from_id(EMITTER);
    // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:452 (BeamModuleAssembler::emit),
    // OTP-29.1.1: `tbz`/`tbnz` reach only ±32KB, so each instruction flushes a veneer before a
    // forward short branch (such as `is_map`'s boxed test) falls out of range.
    assembler.check_pending_stubs()?;
    let args = op.operands();
    let value = |index| arg(args.get(index), beam).map_err(EmitError::Operand);
    let count = |expected| {
        if args.len() == expected {
            Ok(())
        } else {
            Err(EmitError::Operand(format!(
                "{} expects {expected} operands, got {}",
                op.name(),
                args.len()
            )))
        }
    };
    let n = |index| number(args.get(index)).map_err(EmitError::Operand);
    if GENERIC == erts_tables::GENOP_I_GET_MAP_ELEMENTS_3 {
        count_at_least(args, 3, op.name())?;
        let size = usize::try_from(n(2)?)
            .map_err(|_| EmitError::Operand("map element size overflows usize".to_owned()))?;
        if !size.is_multiple_of(3) || args.len() != 3 + size {
            return Err(EmitError::Operand(
                "i_get_map_elements expects key/destination/hash triples".to_owned(),
            ));
        }
        // Port of beam/ops.tab:1190-1195 and erts/emulator/beam/jit/arm/instr_map.cpp:391-490,
        // OTP-29.1.1. The loader-sorted key triplets carry their internal hashes.
        let triples = args[3..]
            .iter()
            .map(|operand| arg(Some(operand), beam).map_err(EmitError::Operand))
            .collect::<Result<Vec<_>, _>>()?;
        let result = assembler.emit_i_get_map_elements(n(0)?, value(1)?, &triples);
        return result.map_err(|error| EmitError::Assembler(format!("{error:?}")));
    }
    // Guard-context arithmetic branches to its failure label instead of raising.
    assembler.set_arith_fail(0);
    if matches!(
        emitter,
        EmitterKind::Plus
            | EmitterKind::Minus
            | EmitterKind::Times
            | EmitterKind::IntDiv
            | EmitterKind::Rem
            | EmitterKind::Band
            | EmitterKind::Bor
            | EmitterKind::Bxor
            | EmitterKind::Bsl
            | EmitterKind::Bsr
            | EmitterKind::Bnot
            | EmitterKind::UnaryMinus
            | EmitterKind::MulAdd
    ) && let Some(fail) = args.first().and_then(|operand| as_u32(Some(operand)))
    {
        assembler.set_arith_fail(fail);
    }
    let result = match emitter {
        EmitterKind::Metadata => match GENERIC {
            erts_tables::GENOP_I_FLUSH_STUBS_0 => {
                count(0)?;
                assembler.flush_yield_stubs()
            }
            erts_tables::GENOP_I_NIF_PADDING_0 => {
                count(0)?;
                assembler.emit_i_nif_padding()
            }
            erts_tables::GENOP_I_FUNC_LABEL_1 => {
                count(1)?;
                assembler.emit_i_func_label(n(0)?)
            }
            erts_tables::GENOP_LABEL_1 => {
                count(1)?;
                assembler.emit_label(n(0)?)
            }
            erts_tables::GENOP_FUNC_PROLOGUE_2 => {
                count(2)?;
                // Port of erts/emulator/beam/jit/arm/ops.tab:905-906, OTP-29.1.1.
                assembler.emit_i_entry_label(n(0)?)
            }
            erts_tables::GENOP_ALIGNED_LABEL_2 => {
                count(2)?;
                assembler.emit_i_entry_label(n(0)?)
            }
            erts_tables::GENOP_I_FUNC_INFO_4 => {
                count(4)?;
                let atom = |index: usize| match args.get(index) {
                    Some(op) if op.ty == TAG_A => Ok(Term::atom(Atom(op.val as u32)).word()),
                    _ => Err(EmitError::Operand(
                        "i_func_info expects atom operands".to_owned(),
                    )),
                };
                assembler.emit_i_func_info(n(0)?, atom(1)?, atom(2)?, n(3)?.min(255) as u8)
            }
            erts_tables::GENOP_LINE_1
            | erts_tables::GENOP_FUNC_LINE_1
            | erts_tables::GENOP_EXECUTABLE_LINE_2 => {
                // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp (emit_line,
                // emit_func_line, emit_executable_line), OTP-29.1.1: `line` flushes a pending
                // exception return address first. `beam_load_emit_op` adds the line entry.
                let is_line = GENERIC == erts_tables::GENOP_LINE_1;
                count(if GENERIC == erts_tables::GENOP_EXECUTABLE_LINE_2 {
                    2
                } else {
                    1
                })?;
                if is_line {
                    assembler.flush_last_error()?;
                }
                Ok(())
            }
            erts_tables::GENOP_I_BREAKPOINT_TRAMPOLINE_0 => {
                // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:224-237, OTP-29.1.1.
                assembler.emit_i_breakpoint_trampoline(ga.breakpoint())
            }
            erts_tables::GENOP_I_DEBUG_LINE_3 => {
                // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3203-3222, OTP-29.1.1.
                count(3)?;
                let line = n(0)
                    .ok()
                    .filter(|&index| index > 0)
                    .and_then(|index| beam.lines.items().get(index as usize))
                    .and_then(|item| u32::try_from(item.location).ok())
                    .unwrap_or(0);
                let live = u16::try_from(n(2)?)
                    .map_err(|_| EmitError::Operand("debug line live exceeds u16".into()))?;
                assembler.emit_i_debug_line(line, live)
            }
            erts_tables::GENOP_I_LINE_BREAKPOINT_TRAMPOLINE_0 => {
                // Port of erts/emulator/beam/jit/arm/beam_asm_module.cpp:337-348, OTP-29.1.1.
                count(0)?;
                assembler.emit_i_line_breakpoint_trampoline(ga.line_breakpoint())
            }
            erts_tables::GENOP_I_TEST_YIELD_0 => {
                // Port of erts/emulator/beam/jit/arm/instr_common.cpp:3097-3115, OTP-29.1.1.
                count(0)?;
                assembler.test_yield()
            }
            erts_tables::GENOP_NIF_START_0 => {
                // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:627, OTP-29.1.1.
                count(0)?;
                Ok(())
            }
            _ => Ok(()),
        },
        EmitterKind::Move => {
            count(2)?;
            assembler.move_(value(0)?, value(1)?)
        }
        EmitterKind::Swap => {
            count(2)?;
            assembler.swap(value(0)?, value(1)?)
        }
        EmitterKind::Swap2 => {
            count(3)?;
            // Port of erts/emulator/beam/jit/arm/ops.tab:408-411, OTP-29.1.1.
            assembler.swap(value(0)?, value(1)?)?;
            assembler.swap(value(1)?, value(2)?)
        }
        EmitterKind::Swap3 | EmitterKind::Swap4 => {
            let swaps = if emitter == EmitterKind::Swap3 { 3 } else { 4 };
            count(swaps + 1)?;
            for index in 0..swaps {
                assembler.swap(value(index)?, value(index + 1)?)?;
            }
            Ok(())
        }
        EmitterKind::GetTupleElementSwap => {
            count(4)?;
            let offset = tuple_byte_offset(args.get(1))?;
            assembler.emit_get_tuple_element_swap(value(0)?, offset, value(2)?, value(3)?)
        }
        EmitterKind::LengthSetup => {
            count(3)?;
            // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:198-228, OTP-29.1.1.
            assembler.emit_i_length_setup(n(0)?, n(1)?, value(2)?)
        }
        EmitterKind::Length => {
            count(3)?;
            // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:320-339, OTP-29.1.1.
            assembler.emit_bif_length(n(0)?, n(1)?, value(2)?)
        }
        EmitterKind::Allocate => {
            count(2)?;
            assembler.allocate_checked(n(0)?, n(1)?)
        }
        EmitterKind::AllocateZero => {
            count(2)?;
            assembler.allocate_zero_checked(n(0)?, n(1)?)
        }
        EmitterKind::Deallocate => {
            count(1)?;
            assembler.deallocate(n(0)?)
        }
        EmitterKind::Trim => {
            count(2)?;
            assembler.trim(n(0)?, n(1)?)
        }
        EmitterKind::InitYregs => {
            // `init_yregs I *`: the count, then the registers.
            count_at_least(args, 1, op.name())?;
            let registers = n(0)? as usize;
            if args.len() != 1 + registers {
                return Err(EmitError::Operand(
                    "init_yregs expects a count and that many Y registers".to_owned(),
                ));
            }
            let mut indices = Vec::with_capacity(registers);
            for register in &args[1..] {
                if register.ty != TAG_Y {
                    return Err(EmitError::Operand(
                        "init_yregs list must contain Y registers".to_owned(),
                    ));
                }
                indices.push(register.reg_index());
            }
            assembler.init_yregs_list(&indices)?;
            Ok(())
        }
        EmitterKind::Return => {
            count(0)?;
            assembler.return_()
        }
        EmitterKind::DeallocateReturn => {
            count(1)?;
            assembler.deallocate_return(n(0)?)
        }
        EmitterKind::MoveDeallocateReturn => {
            if args.is_empty() {
                assembler.move_deallocate_return(ArgVal::Y(0), ArgVal::X(0), 1)
            } else {
                count(3)?;
                assembler.move_deallocate_return(value(0)?, value(1)?, n(2)?)
            }
        }
        EmitterKind::Call => {
            count(1)?;
            assembler.call(n(0)?)
        }
        EmitterKind::CallLast => {
            count(2)?;
            assembler.call_last(n(0)?, n(1)?)
        }
        EmitterKind::CallOnly => {
            count(1)?;
            assembler.call_only(n(0)?)
        }
        EmitterKind::ProcessDictionaryGet => {
            let destination = if GENERIC == erts_tables::GENOP_I_GET_2 {
                count(2)?;
                value(1)?
            } else {
                count(3)?;
                value(2)?
            };
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp:319-329, OTP-29.1.1.
            assembler.emit_process_dictionary_get(
                value(0)?,
                destination,
                crate::raw::erts_pd_hash_get as *const () as usize,
            )
        }
        EmitterKind::Plus => {
            count(5)?;
            assembler.emit_i_plus_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                n(0)?,
            )
        }
        EmitterKind::Minus => {
            count(5)?;
            assembler.emit_i_minus_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                n(0)?,
            )
        }
        EmitterKind::Times => {
            count(5)?;
            assembler.emit_i_times_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                n(0)?,
            )
        }
        EmitterKind::MulAdd => {
            count(6)?;
            // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:542-731, OTP-29.1.1.
            assembler.emit_i_mul_add_with_fail(
                TypedArg::new(value(1)?, operand_type(args.get(1), state)),
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                TypedArg::new(value(4)?, operand_type(args.get(4), state)),
                value(5)?,
                n(0)?,
            )
        }
        EmitterKind::IntDiv if GENERIC == erts_tables::GENOP_I_M_DIV_5 => {
            count(5)?;
            assembler.emit_i_m_div_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                n(0)?,
            )
        }
        EmitterKind::IntDiv => {
            count(5)?;
            assembler.emit_i_int_div_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                n(0)?,
            )
        }
        EmitterKind::Rem if GENERIC == erts_tables::GENOP_I_DIV_REM_6 => {
            // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1055-1065, OTP-29.1.1.
            count(6)?;
            assembler.emit_i_div_rem_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                value(5)?,
                n(0)?,
            )
        }
        EmitterKind::Rem if GENERIC == erts_tables::GENOP_I_REM_DIV_6 => {
            // Port of erts/emulator/beam/jit/arm/instr_arith.cpp:1043-1053, OTP-29.1.1.
            count(6)?;
            assembler.emit_i_rem_div_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                value(5)?,
                n(0)?,
            )
        }
        EmitterKind::Rem => {
            count(5)?;
            assembler.emit_i_rem_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                n(0)?,
            )
        }
        EmitterKind::Band => {
            count(5)?;
            assembler.emit_i_band_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                n(0)?,
            )
        }
        EmitterKind::Bor => {
            count(5)?;
            assembler.emit_i_bor_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                n(0)?,
            )
        }
        EmitterKind::Bxor => {
            count(5)?;
            assembler.emit_i_bxor_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                n(0)?,
            )
        }
        EmitterKind::Bsl => {
            count(5)?;
            assembler.emit_i_bsl_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                n(0)?,
            )
        }
        EmitterKind::Bsr => {
            count(5)?;
            assembler.emit_i_bsr_with_fail(
                TypedArg::new(value(2)?, operand_type(args.get(2), state)),
                TypedArg::new(value(3)?, operand_type(args.get(3), state)),
                value(4)?,
                n(0)?,
            )
        }
        EmitterKind::Bnot => {
            count(4)?;
            assembler.emit_i_bnot_with_fail(value(2)?, value(3)?, n(0)?)
        }
        EmitterKind::UnaryMinus => {
            count(4)?;
            assembler.emit_i_unary_minus_with_fail(value(2)?, value(3)?, n(0)?)
        }
        EmitterKind::Guard => {
            let fail = n(0)?;
            'body: {
                if GENERIC == erts_tables::GENOP_IS_IN_RANGE_5 {
                    // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2537-2634, OTP-29.1.1.
                    count(5)?;
                    let source = TypedArg::new(value(2)?, operand_type(args.get(2), state));
                    assembler.emit_is_ge(source, value(3)?, fail)?;
                    assembler.emit_is_ge(value(4)?, source, n(1)?)?;
                    break 'body;
                }
                let source_index = usize::from(matches!(
                    GENERIC,
                    erts_tables::GENOP_I_IS_TUPLE_OF_ARITY_FF_4
                        | erts_tables::GENOP_I_IS_TAGGED_TUPLE_FF_5
                )) + 1;
                let source = value(source_index)?;
                let typed_source =
                    TypedArg::new(source, operand_type(args.get(source_index), state));
                if GENERIC == erts_tables::GENOP_IS_INT_IN_RANGE_4 {
                    count(4)?;
                    if fail == 0 {
                        return Err(EmitError::Operand(
                            "range guard requires a failure label".to_owned(),
                        ));
                    }
                    assembler.emit_is_int_in_range(typed_source, value(2)?, value(3)?, fail)?;
                    break 'body;
                }
                if GENERIC == erts_tables::GENOP_I_IS_TUPLE_OF_ARITY_FF_4 {
                    count(4)?;
                    assembler.emit_is_tuple_of_arity(
                        typed_source,
                        arity_value(args.get(3), beam)?,
                        fail,
                        n(1)?,
                    )?;
                    break 'body;
                }
                if GENERIC == erts_tables::GENOP_I_IS_TAGGED_TUPLE_FF_5 {
                    count(5)?;
                    assembler.emit_is_tagged_tuple_ff(
                        typed_source,
                        arity_value(args.get(3), beam)?,
                        value(4)?,
                        fail,
                        n(1)?,
                    )?;
                    break 'body;
                }
                match GENERIC {
                    erts_tables::GENOP_IS_INTEGER_2 => {
                        assembler.emit_is_integer(typed_source, fail)?
                    }
                    erts_tables::GENOP_IS_ATOM_2 => assembler.emit_is_atom(typed_source, fail)?,
                    erts_tables::GENOP_IS_FLOAT_2 => assembler.emit_is_float(typed_source, fail)?,
                    erts_tables::GENOP_IS_BOOLEAN_2 => {
                        assembler.emit_is_boolean(typed_source, fail)?
                    }
                    erts_tables::GENOP_IS_BINARY_2 => {
                        assembler.emit_is_binary(typed_source, fail)?
                    }
                    erts_tables::GENOP_IS_BITSTRING_2 => {
                        assembler.emit_is_bitstring(typed_source, fail)?
                    }
                    erts_tables::GENOP_IS_NUMBER_2 => {
                        assembler.emit_is_number(typed_source, fail)?
                    }
                    erts_tables::GENOP_IS_PID_2 => assembler.emit_is_pid(typed_source, fail)?,
                    erts_tables::GENOP_IS_PORT_2 => assembler.emit_is_port(typed_source, fail)?,
                    erts_tables::GENOP_IS_REFERENCE_2 => {
                        assembler.emit_is_reference(typed_source, fail)?
                    }
                    erts_tables::GENOP_IS_FUNCTION_2 => {
                        assembler.emit_is_function(typed_source, fail)?
                    }
                    erts_tables::GENOP_IS_FUNCTION2_3 => {
                        assembler.emit_is_function2_dynamic(typed_source, value(2)?, fail)?
                    }
                    erts_tables::GENOP_IS_ANY_NATIVE_RECORD_2 => {
                        assembler.emit_is_any_native_record(fail, source)?
                    }
                    erts_tables::GENOP_IS_NATIVE_RECORD_4 => {
                        // Port of erts/emulator/beam/jit/arm/instr_records.cpp:29-71, OTP-29.1.1.
                        count(4)?;
                        assembler.emit_is_native_record(fail, source, value(2)?, value(3)?)?;
                    }
                    erts_tables::GENOP_IS_RECORD_ACCESSIBLE_3 => {
                        // Port of erts/emulator/beam/jit/arm/instr_records.cpp:73-115, OTP-29.1.1.
                        count(3)?;
                        let external = matches!(
                            args.get(2),
                            Some(op) if op.ty == TAG_A && beamops::atom_name(op.val as u32) == Some("external")
                        );
                        let module = Term::atom(state.module_atom()).word();
                        assembler.emit_is_record_accessible(
                            fail,
                            source,
                            external,
                            ArgVal::Immediate(module),
                        )?;
                    }
                    erts_tables::GENOP_IS_LIST_2 => assembler.emit_is_list(typed_source, fail)?,
                    erts_tables::GENOP_IS_NONEMPTY_LIST_2 => {
                        assembler.emit_is_nonempty_list(typed_source, fail)?
                    }
                    erts_tables::GENOP_IS_NIL_2 => assembler.emit_is_nil(typed_source, fail)?,
                    erts_tables::GENOP_IS_MAP_2 => assembler.emit_is_map(typed_source, fail)?,
                    erts_tables::GENOP_IS_TUPLE_2 | erts_tables::GENOP_I_IS_TUPLE_2 => {
                        assembler.emit_is_tuple(typed_source, fail)?
                    }
                    erts_tables::GENOP_I_IS_TUPLE_OF_ARITY_3 => {
                        assembler.emit_is_tuple_of_arity(
                            typed_source,
                            arity_value(args.get(2), beam)?,
                            fail,
                            fail,
                        )?;
                    }
                    erts_tables::GENOP_TEST_ARITY_3 | erts_tables::GENOP_I_TEST_ARITY_3 => {
                        assembler.emit_test_arity(
                            typed_source,
                            arity_value(args.get(2), beam)?,
                            fail,
                        )?;
                    }
                    erts_tables::GENOP_IS_TAGGED_TUPLE_4
                    | erts_tables::GENOP_I_IS_TAGGED_TUPLE_4 => {
                        assembler.emit_is_tagged_tuple(
                            typed_source,
                            arity_value(args.get(2), beam)?,
                            value(3)?,
                            fail,
                        )?;
                    }
                    erts_tables::GENOP_IS_EQ_EXACT_3
                    | erts_tables::GENOP_IS_NE_EXACT_3
                    | erts_tables::GENOP_IS_EQ_3
                    | erts_tables::GENOP_IS_NE_3
                    | erts_tables::GENOP_IS_LT_3
                    | erts_tables::GENOP_IS_GE_3
                    | erts_tables::GENOP_IS_INT_GE_3 => {
                        let lhs = value(1)?;
                        let rhs = value(2)?;
                        match GENERIC {
                            erts_tables::GENOP_IS_EQ_EXACT_3 => assembler.emit_is_eq_exact(
                                typed_arg(args.get(1), state)?,
                                typed_arg(args.get(2), state)?,
                                fail,
                            )?,
                            erts_tables::GENOP_IS_NE_EXACT_3 => assembler.emit_is_ne_exact(
                                typed_arg(args.get(1), state)?,
                                typed_arg(args.get(2), state)?,
                                fail,
                            )?,
                            erts_tables::GENOP_IS_EQ_3 => assembler.emit_is_eq(
                                typed_arg(args.get(1), state)?,
                                typed_arg(args.get(2), state)?,
                                fail,
                            )?,
                            erts_tables::GENOP_IS_NE_3 => assembler.emit_is_ne(
                                typed_arg(args.get(1), state)?,
                                typed_arg(args.get(2), state)?,
                                fail,
                            )?,
                            erts_tables::GENOP_IS_LT_3 => assembler.emit_is_lt(
                                typed_arg(args.get(1), state)?,
                                typed_arg(args.get(2), state)?,
                                fail,
                            )?,
                            erts_tables::GENOP_IS_GE_3 => assembler.emit_is_ge(
                                typed_arg(args.get(1), state)?,
                                typed_arg(args.get(2), state)?,
                                fail,
                            )?,
                            // Port of erts/emulator/beam/jit/arm/instr_common.cpp (emit_is_int_ge),
                            // OTP-29.1.1: fails unless the source is an integer AND >= Min.
                            erts_tables::GENOP_IS_INT_GE_3 => assembler.emit_is_int_ge(
                                TypedArg::new(lhs, operand_type(args.get(1), state)),
                                rhs,
                                fail,
                            )?,
                            _ => {
                                return Err(EmitError::Operand(format!(
                                    "unknown op {}",
                                    op.name()
                                )));
                            }
                        }
                    }
                    _ => {
                        return Err(EmitError::Operand(format!(
                            "no guard emitter for {}",
                            op.name()
                        )));
                    }
                }
            }
            Ok(())
        }
        EmitterKind::PairedRangeGuard => {
            count(5)?;
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp:2696-2755, OTP-29.1.1.
            let source = TypedArg::new(value(2)?, operand_type(args.get(2), state));
            assembler.emit_is_ge(source, value(3)?, n(0)?)?;
            if GENERIC == erts_tables::GENOP_IS_GE_LT_5 {
                // `is_ge_lt` is `is_ge Src A` followed by `is_lt B Src` (instr_common.cpp:2713-2716).
                assembler.emit_is_lt(value(4)?, source, n(1)?)?;
            } else {
                assembler.emit_is_ge(source, value(4)?, n(1)?)?;
            }
            Ok(())
        }
        EmitterKind::MapLookup => {
            // Port of erts/emulator/beam/jit/arm/instr_map.cpp:362-390 and 511-542,
            // OTP-29.1.1: immediate keys are looked up inline, others in the runtime.
            if GENERIC == erts_tables::GENOP_I_GET_MAP_ELEMENT_HASH_5 {
                count(5)?;
                // The hash is the loader's `hashmap_make_hash` of the key (gen.get_map_element).
                assembler.emit_i_get_map_element_hash(
                    n(0)?,
                    value(1)?,
                    value(2)?,
                    value(3)?,
                    value(4)?,
                )?;
            } else {
                count(4)?;
                assembler.emit_i_get_map_element(n(0)?, value(1)?, value(2)?, value(3)?)?;
            }
            Ok(())
        }
        EmitterKind::MapElements => unreachable!("map elements were emitted before dispatch"),
        EmitterKind::MapUpdate => {
            if GENERIC == erts_tables::GENOP_UPDATE_MAP_ASSOC_4 {
                count_at_least(args, 4, op.name())?;
                let size = usize::try_from(n(3)?)
                    .map_err(|_| EmitError::Operand("map update size overflow".to_owned()))?;
                if args.len() != 4 + size {
                    return Err(EmitError::Operand("map update size mismatch".to_owned()));
                }
                let updates = args[4..]
                    .iter()
                    .map(|item| arg(Some(item), beam).map_err(EmitError::Operand))
                    .collect::<Result<Vec<_>, _>>()?;
                assembler.emit_update_map_assoc(value(0)?, value(1)?, n(2)?, &updates)
            } else {
                count_at_least(args, 5, op.name())?;
                let size = usize::try_from(n(4)?)
                    .map_err(|_| EmitError::Operand("map update size overflow".to_owned()))?;
                if args.len() != 5 + size {
                    return Err(EmitError::Operand("map update size mismatch".to_owned()));
                }
                let updates = args[5..]
                    .iter()
                    .map(|item| arg(Some(item), beam).map_err(EmitError::Operand))
                    .collect::<Result<Vec<_>, _>>()?;
                assembler.emit_update_map_exact(value(0)?, n(1)?, value(2)?, n(3)?, &updates)
            }
        }
        EmitterKind::MapCreate if GENERIC == erts_tables::GENOP_NEW_MAP_3 => {
            // Port of erts/emulator/beam/jit/arm/instr_map.cpp:228-265, OTP-29.1.1.
            count_at_least(args, 3, op.name())?;
            let size = usize::try_from(n(2)?)
                .map_err(|_| EmitError::Operand("map size overflow".to_owned()))?;
            if size % 2 != 0 || args.len() != 3 + size {
                return Err(EmitError::Operand("new_map size mismatch".to_owned()));
            }
            let pairs = args[3..]
                .iter()
                .map(|item| arg(Some(item), beam).map_err(EmitError::Operand))
                .collect::<Result<Vec<_>, _>>()?;
            assembler.emit_new_map(value(0)?, n(1)?, &pairs)
        }
        EmitterKind::MapCreate => {
            // Port of erts/emulator/beam/jit/arm/generators.tab:250-300 (gen.new_small_map_lit)
            // and instr_map.cpp:258-305, OTP-29.1.1: the sorted literal keys are one tuple
            // literal; only the values are operands.
            count_at_least(args, 4, op.name())?;
            let size = usize::try_from(n(3)?)
                .map_err(|_| EmitError::Operand("map literal size overflow".to_owned()))?;
            if args.len() != 4 + size {
                return Err(EmitError::Operand("map literal size mismatch".to_owned()));
            }
            let values = args[4..]
                .iter()
                .map(|item| arg(Some(item), beam).map_err(EmitError::Operand))
                .collect::<Result<Vec<_>, _>>()?;
            let words = u32::try_from(values.len() + 3)
                .map_err(|_| EmitError::Operand("map literal size overflow".to_owned()))?;
            assembler.emit_test_heap(words, n(1)?)?;
            assembler.emit_i_new_small_map_lit(value(0)?, value(2)?, &values)
        }
        EmitterKind::BsConstruct if GENERIC == erts_tables::GENOP_BS_INIT_WRITABLE_0 => {
            count(0)?;
            // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:985-1000, OTP-29.1.1.
            assembler.emit_bs_init_writable(ArgVal::X(0))
        }
        EmitterKind::BsConstruct => {
            // Port of erts/emulator/beam/jit/arm/ops.tab:1107 and instr_bs.cpp:1442,
            // OTP-29.1.1: `Fail Alloc Live Dst` followed by six typed operands per segment.
            count_at_least(args, 4, op.name())?;
            let tail = &args[4..];
            if tail.is_empty() || !tail.len().is_multiple_of(6) {
                return Err(EmitError::Operand(
                    "binary segments must have six operands".to_owned(),
                ));
            }
            let operands = op.massaged;
            let string =
                ArgVal::Immediate(arinsal_term::Term::atom(arinsal_term::atoms::STRING).word());
            for segment in operands[4..].as_chunks::<6>().0 {
                if segment[0] == string {
                    let start = segment[4]
                        .word()
                        .and_then(|offset| usize::try_from(offset).ok())
                        .ok_or_else(|| EmitError::Operand("string table offset".to_owned()))?;
                    let length = segment[5]
                        .small_signed()
                        .and_then(|size| usize::try_from(size).ok())
                        .ok_or_else(|| EmitError::Operand("string segment length".to_owned()))?;
                    op.strings
                        .get(start..start.saturating_add(length))
                        .ok_or_else(|| EmitError::Operand("string table range".to_owned()))?;
                }
            }
            assembler.emit_i_bs_create_bin(n(0)?, n(1)?, n(2)?, operands[3], &operands[4..])
        }
        EmitterKind::Bif => {
            // Port of erts/emulator/beam/jit/arm/ops.tab:812-836 and instr_bif.cpp:110-200.
            let (arity, has_fail) = match GENERIC {
                erts_tables::GENOP_I_BIF1_4 => (1, true),
                erts_tables::GENOP_I_BIF2_5 => (2, true),
                erts_tables::GENOP_I_BIF3_6 => (3, true),
                erts_tables::GENOP_NOFAIL_BIF1_3 => (1, false),
                _ => (2, false),
            };
            count(arity + 2 + usize::from(has_fail))?;
            let (fail, bif_at) = if has_fail {
                (n(arity)?, arity + 1)
            } else {
                (0, arity)
            };
            let Some(import) = as_u32(args.get(bif_at)) else {
                return Err(EmitError::Operand(
                    "BIF operand must be an import".to_owned(),
                ));
            };
            let mut sources = Vec::with_capacity(arity);
            for index in 0..arity {
                sources.push(value(index)?);
            }
            // Port of erts/emulator/beam/jit/arm/ops.tab:768 (`bif erlang:get/1` => `get`)
            // and common_generators.tab (`gen.get` => `i_get`), OTP-29.1.1.
            if arity == 1 && erlang_get_import(beam, import) {
                return assembler
                    .emit_process_dictionary_get(
                        sources[0],
                        value(bif_at + 1)?,
                        crate::raw::erts_pd_hash_get as *const () as usize,
                    )
                    .map_err(EmitError::from);
            }
            let bif = state
                .bif_function(import as usize)
                .map_err(|e| EmitError::Operand(e.into()))?;
            assembler.emit_i_bif(bif, &sources, fail, value(bif_at + 1)?)
        }
        EmitterKind::Records => {
            // Port of erts/emulator/beam/jit/arm/instr_records.cpp:117-274, OTP-29.1.1.
            // The ARM loader's map_key_sort rewrite has ordered the record keys.
            let record_pairs = |first: usize| -> Result<Vec<(ArgVal, ArgVal)>, EmitError> {
                let size = usize::try_from(n(first - 1)?)
                    .map_err(|_| EmitError::Operand("record operand size overflow".to_owned()))?;
                if size % 2 != 0 || args.len() != first + size {
                    return Err(EmitError::Operand(format!("{} size mismatch", op.name())));
                }
                let mut pairs = Vec::with_capacity(size / 2);
                for pair in args[first..].as_chunks::<2>().0 {
                    let key = arg(Some(&pair[0]), beam).map_err(EmitError::Operand)?;
                    if !matches!(key, ArgVal::Immediate(_)) {
                        return Err(EmitError::Operand(
                            "native record field names must be atoms".to_owned(),
                        ));
                    }
                    pairs.push((key, arg(Some(&pair[1]), beam)?));
                }
                Ok(pairs)
            };
            match GENERIC {
                erts_tables::GENOP_GET_RECORD_FIELD_5 => {
                    count(5)?;
                    assembler.emit_get_record_field(
                        n(0)?,
                        value(1)?,
                        value(2)?,
                        value(3)?,
                        value(4)?,
                    )
                }
                erts_tables::GENOP_I_GET_RECORD_ELEMENTS_3 => {
                    count_at_least(args, 3, op.name())?;
                    let pairs: Vec<ArgVal> = record_pairs(3)?
                        .into_iter()
                        .flat_map(|(key, dst)| [key, dst])
                        .collect();
                    assembler.emit_i_get_record_elements(n(0)?, value(1)?, &pairs)
                }
                erts_tables::GENOP_I_CREATE_LOCAL_NATIVE_RECORD_4
                | erts_tables::GENOP_I_CREATE_NATIVE_RECORD_4 => {
                    count_at_least(args, 4, op.name())?;
                    let staged: Vec<ArgVal> = record_pairs(4)?
                        .into_iter()
                        .flat_map(|(key, val)| [key, val])
                        .collect();
                    if GENERIC == erts_tables::GENOP_I_CREATE_LOCAL_NATIVE_RECORD_4 {
                        assembler.emit_i_create_local_native_record(
                            value(0)?,
                            value(1)?,
                            n(2)?,
                            &staged,
                        )
                    } else {
                        assembler.emit_i_create_native_record(value(0)?, value(1)?, n(2)?, &staged)
                    }
                }
                erts_tables::GENOP_I_UPDATE_NATIVE_RECORD_4 => {
                    count_at_least(args, 4, op.name())?;
                    let staged: Vec<ArgVal> = record_pairs(4)?
                        .into_iter()
                        .flat_map(|(key, val)| [key, val])
                        .collect();
                    assembler.emit_i_update_native_record(value(0)?, value(1)?, n(2)?, &staged)
                }
                _ => return Err(EmitError::Operand(format!("unknown op {}", op.name()))),
            }
        }
        EmitterKind::Receive => {
            // Port of erts/emulator/beam/jit/arm/instr_msg.cpp:25-295, OTP-29.1.1.
            match GENERIC {
                erts_tables::GENOP_RECV_MARKER_RESERVE_1 => {
                    count(1)?;
                    assembler.emit_recv_marker_reserve(value(0)?)
                }
                erts_tables::GENOP_RECV_MARKER_BIND_2 => {
                    count(2)?;
                    assembler.emit_recv_marker_bind(value(0)?, value(1)?)
                }
                erts_tables::GENOP_RECV_MARKER_CLEAR_1 => {
                    count(1)?;
                    assembler.emit_recv_marker_clear(value(0)?)
                }
                erts_tables::GENOP_RECV_MARKER_USE_1 => {
                    count(1)?;
                    assembler.emit_recv_marker_use(value(0)?)
                }
                erts_tables::GENOP_I_LOOP_REC_1 => {
                    count(1)?;
                    assembler.emit_i_loop_rec(n(0)?)
                }
                erts_tables::GENOP_REMOVE_MESSAGE_0 => {
                    count(0)?;
                    assembler.emit_remove_message()
                }
                erts_tables::GENOP_LOOP_REC_END_1 => {
                    count(1)?;
                    assembler.emit_loop_rec_end(n(0)?)
                }
                erts_tables::GENOP_WAIT_UNLOCKED_1 => {
                    count(1)?;
                    assembler.emit_wait_unlocked(n(0)?)
                }
                erts_tables::GENOP_WAIT_LOCKED_1 => {
                    count(1)?;
                    assembler.emit_wait_locked(n(0)?)
                }
                erts_tables::GENOP_WAIT_TIMEOUT_UNLOCKED_2 => {
                    count(2)?;
                    assembler.emit_wait_timeout_unlocked(value(0)?, n(1)?)
                }
                erts_tables::GENOP_WAIT_TIMEOUT_LOCKED_2 => {
                    count(2)?;
                    assembler.emit_wait_timeout_locked(value(0)?, n(1)?)
                }
                erts_tables::GENOP_TIMEOUT_0 => {
                    count(0)?;
                    assembler.emit_timeout()
                }
                _ => {
                    count(0)?;
                    assembler.emit_timeout_locked()
                }
            }
        }
        EmitterKind::Float => {
            // Port of erts/emulator/beam/jit/arm/instr_float.cpp:55-232, OTP-29.1.1.
            let fr = |index: usize| -> Result<u32, EmitError> {
                match args.get(index) {
                    Some(op) if op.ty == TAG_L => Ok(op.val as u32),
                    _ => Err(EmitError::Operand("expected a float register".to_owned())),
                }
            };
            match GENERIC {
                erts_tables::GENOP_FLOAD_2 => {
                    count(2)?;
                    assembler.emit_fload_native(value(0)?, fr(1)?)
                }
                erts_tables::GENOP_FSTORE_2 => {
                    count(2)?;
                    assembler.emit_fstore_native(fr(0)?, value(1)?)
                }
                erts_tables::GENOP_FCONV_2 => {
                    count(2)?;
                    assembler.emit_fconv_native(value(0)?, fr(1)?, crate::raw::big_to_double)
                }
                erts_tables::GENOP_I_FNEGATE_2 => {
                    count(2)?;
                    assembler.emit_i_fnegate(fr(0)?, fr(1)?)
                }
                name => {
                    count(3)?;
                    let float_op = match name {
                        erts_tables::GENOP_I_FADD_3 => arinsal_beamasm::float::FloatOp::Add,
                        erts_tables::GENOP_I_FSUB_3 => arinsal_beamasm::float::FloatOp::Sub,
                        erts_tables::GENOP_I_FMUL_3 => arinsal_beamasm::float::FloatOp::Mul,
                        _ => arinsal_beamasm::float::FloatOp::Div,
                    };
                    assembler.emit_float_instr(float_op, fr(0)?, fr(1)?, fr(2)?)
                }
            }
            .map_err(EmitError::from)?;
            Ok(())
        }
        EmitterKind::Apply => {
            use arinsal_beamasm::misc::{ApplyKind, emit_apply_call, emit_apply_tail};
            // Port of erts/emulator/beam/jit/arm/instr_call.cpp:205-320, OTP-29.1.1.
            let (kind, tail, dealloc) = match GENERIC {
                erts_tables::GENOP_APPLY_1 => (ApplyKind::Fixed(n(0)?), false, None),
                erts_tables::GENOP_APPLY_LAST_2 => (ApplyKind::Fixed(n(0)?), true, Some(1)),
                erts_tables::GENOP_I_APPLY_0 => (ApplyKind::Apply3, false, None),
                erts_tables::GENOP_I_APPLY_LAST_1 => (ApplyKind::Apply3, true, Some(0)),
                erts_tables::GENOP_I_APPLY_ONLY_0 => (ApplyKind::Apply3, true, None),
                erts_tables::GENOP_I_APPLY_FUN_0 => (ApplyKind::Apply2, false, None),
                erts_tables::GENOP_I_APPLY_FUN_LAST_1 => (ApplyKind::Apply2, true, Some(0)),
                _ => (ApplyKind::Apply2, true, None),
            };
            count(match GENERIC {
                erts_tables::GENOP_APPLY_LAST_2 => 2,
                erts_tables::GENOP_APPLY_1
                | erts_tables::GENOP_I_APPLY_LAST_1
                | erts_tables::GENOP_I_APPLY_FUN_LAST_1 => 1,
                _ => 0,
            })?;
            if tail {
                let deallocate = match dealloc {
                    Some(index) => n(index)?,
                    None => 0,
                };
                emit_apply_tail(assembler, kind, deallocate)
            } else {
                emit_apply_call(assembler, kind)
            }
            .map_err(EmitError::from)?;
            Ok(())
        }
        EmitterKind::Catch => match GENERIC {
            erts_tables::GENOP_CATCH_2 | erts_tables::GENOP_TRY_2 => {
                count(2)?;
                assembler.emit_catch(value(0)?, n(1)?)
            }
            erts_tables::GENOP_CATCH_END_1 => {
                count(1)?;
                assembler.emit_catch_end(value(0)?, ga.catch_end_shared())
            }
            erts_tables::GENOP_TRY_CASE_1 => {
                count(1)?;
                assembler.emit_try_case(value(0)?)
            }
            erts_tables::GENOP_TRY_END_1 => {
                count(1)?;
                assembler.emit_try_end(value(0)?)
            }
            erts_tables::GENOP_TRY_END_DEALLOCATE_1 => {
                count(1)?;
                assembler.emit_try_end_deallocate(n(0)?)
            }
            erts_tables::GENOP_TRY_END_MOVE_DEALLOCATE_3 => {
                count(3)?;
                assembler.emit_try_end_move_deallocate(value(0)?, value(1)?, n(2)?)
            }
            erts_tables::GENOP_TRY_CASE_END_1 => {
                count(1)?;
                assembler.emit_try_case_end(value(0)?)
            }
            erts_tables::GENOP_BADMATCH_1 => {
                count(1)?;
                assembler.emit_badmatch(value(0)?)
            }
            erts_tables::GENOP_CASE_END_1 => {
                count(1)?;
                assembler.emit_case_end(value(0)?)
            }
            erts_tables::GENOP_IF_END_0 => {
                count(0)?;
                assembler.emit_if_end()
            }
            erts_tables::GENOP_BADRECORD_1 => {
                count(1)?;
                assembler.emit_badrecord(value(0)?)
            }
            erts_tables::GENOP_RAISE_2 => {
                count(2)?;
                assembler.emit_i_raise(value(0)?, value(1)?)
            }
            erts_tables::GENOP_RAW_RAISE_0 => {
                count(0)?;
                assembler.emit_raw_raise(crate::raw::raw_raise as *const () as usize)
            }
            erts_tables::GENOP_NODE_1 => {
                count(1)?;
                assembler.emit_node(value(0)?, arinsal_term::erts_this_node_addr())
            }
            erts_tables::GENOP_BUILD_STACKTRACE_0 => {
                count(0)?;
                assembler.emit_build_stacktrace(crate::raw::build_stacktrace)
            }
            _ => Err(arinsal_beamasm::module::ModuleError::InvalidOperand(
                "unknown exception op",
            )),
        },
        EmitterKind::Fun => match GENERIC {
            erts_tables::GENOP_I_LAMBDA_TRAMPOLINE_4 => {
                count(4)?;
                // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:167-205, OTP-29.1.1.
                assembler.emit_i_lambda_trampoline(
                    n(0)?,
                    n(1)?,
                    n(2)?.min(u8::MAX as u32) as u8,
                    n(3)?.min(u8::MAX as u32) as u8,
                )
            }
            erts_tables::GENOP_I_MAKE_FUN3_4 => {
                count_at_least(args, 4, op.name())?;
                // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:211-251, OTP-29.1.1.
                let environment_values = args[4..]
                    .iter()
                    .map(|item| arg(Some(item), beam).map_err(EmitError::Operand))
                    .collect::<Result<Vec<_>, _>>()?;
                if environment_values.len() != n(3)? as usize {
                    return Err(EmitError::Operand(
                        "fun environment size mismatch".to_owned(),
                    ));
                }
                assembler.emit_i_make_fun3(value(1)?, n(0)?, n(2)? as u8, &environment_values)
            }
            erts_tables::GENOP_I_CALL_FUN_1 => {
                count(1)?;
                // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:457-462, OTP-29.1.1.
                let arity = n(0)?.min(u8::MAX as u32) as u8;
                assembler.emit_i_call_fun(arity)
            }
            erts_tables::GENOP_I_CALL_FUN_LAST_2 => {
                count(2)?;
                // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:464-470, OTP-29.1.1.
                let arity = n(0)?.min(u8::MAX as u32) as u8;
                assembler.emit_i_call_fun_last(arity, n(1)?)
            }
            erts_tables::GENOP_I_CALL_FUN2_3 => {
                count(3)?;
                // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:402-423, OTP-29.1.1.
                let tag = fun_call_tag(args.first())?;
                let arity = n(1)?.min(u8::MAX as u32) as u8;
                let func = arg(args.get(2), beam).map_err(EmitError::Operand)?;
                assembler.emit_i_call_fun2(tag, arity, func)
            }
            erts_tables::GENOP_I_CALL_FUN2_LAST_4 => {
                count(4)?;
                // Port of erts/emulator/beam/jit/arm/instr_fun.cpp:425-455, OTP-29.1.1.
                let tag = fun_call_tag(args.first())?;
                let arity = n(1)?.min(u8::MAX as u32) as u8;
                let func = arg(args.get(2), beam).map_err(EmitError::Operand)?;
                assembler.emit_i_call_fun2_last(tag, arity, func, n(3)?)
            }
            erts_tables::GENOP_SEND_0 => {
                count(0)?;
                // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:612-624 (emit_send), OTP-29.1.1.
                let (entry, bif) = crate::raw::send_target();
                assembler.emit_send(ga.call_light_bif(), entry, bif)
            }
            _ => unreachable!(),
        },
        EmitterKind::BifMfa => {
            count(3)?;
            // Port of erts/emulator/beam/jit/arm/instr_bif.cpp:820-838 (emit_call_bif_mfa),
            // OTP-29.1.1: `bif_table[e->bif_number].f` of the active export, called through
            // `call_bif_shared` with this function's MFA.
            let (Some(module_op), Some(function_op)) = (
                args.first().filter(|op| op.ty == TAG_A),
                args.get(1).filter(|op| op.ty == TAG_A),
            ) else {
                return Err(EmitError::Operand("call_bif_mfa operands".to_owned()));
            };
            let arity = u8::try_from(n(2)?)
                .map_err(|_| EmitError::Operand("call_bif_mfa arity".to_owned()))?;
            let func = crate::raw::bif_mfa(
                module_op.val as u32,
                function_op.val as u32,
                u32::from(arity),
            )
            .map_err(EmitError::Operand)?;
            assembler.emit_call_bif_mfa(func, ga.call_bif_shared())
        }
        EmitterKind::Construct => match GENERIC {
            erts_tables::GENOP_PUT_LIST_3 => {
                count(3)?;
                assembler.emit_put_list(value(0)?, value(1)?, value(2)?)
            }
            erts_tables::GENOP_PUT_LIST2_4 => {
                count(4)?;
                // Port of erts/emulator/beam/jit/arm/instr_common.cpp:775-792, OTP-29.1.1.
                assembler.emit_put_list2(value(0)?, value(1)?, value(2)?, value(3)?)
            }
            erts_tables::GENOP_PUT_TUPLE2_2 => {
                // `put_tuple2 S A *`: the destination, the element count, the elements.
                count_at_least(args, 2, op.name())?;
                if args.len() != 2 + n(1)? as usize {
                    return Err(EmitError::Operand(
                        "put_tuple2 expects its element count operands".to_owned(),
                    ));
                }
                let elements = args[2..]
                    .iter()
                    .map(|item| arg(Some(item), beam).map_err(EmitError::Operand))
                    .collect::<Result<smallvec::SmallVec<[ArgVal; 8]>, _>>()?;
                assembler.emit_put_tuple2(value(0)?, &elements)
            }
            erts_tables::GENOP_GET_LIST_3 => {
                count(3)?;
                assembler.emit_get_list(value(0)?, value(1)?, value(2)?)
            }
            erts_tables::GENOP_GET_HD_2 => {
                count(2)?;
                assembler.emit_get_hd(value(0)?, value(1)?)
            }
            erts_tables::GENOP_GET_TL_2 => {
                count(2)?;
                assembler.emit_get_tl(value(0)?, value(1)?)
            }
            erts_tables::GENOP_LOAD_TUPLE_PTR_1 => {
                count(1)?;
                assembler.emit_load_tuple_ptr(value(0)?, value(0)?)
            }
            erts_tables::GENOP_GET_TUPLE_ELEMENT_3 | erts_tables::GENOP_I_GET_TUPLE_ELEMENT_3 => {
                count(3)?;
                let offset = tuple_byte_offset(args.get(1))?;
                assembler.emit_get_tuple_element(value(0)?, offset, value(2)?)
            }
            erts_tables::GENOP_GET_TWO_TUPLE_ELEMENTS_4 => {
                count(4)?;
                // Port of erts/emulator/beam/jit/arm/instr_common.cpp:408-421, OTP-29.1.1.
                let offset = tuple_byte_offset(args.get(1))?;
                assembler.emit_get_two_tuple_elements(value(0)?, offset, value(2)?, value(3)?)
            }
            erts_tables::GENOP_SET_TUPLE_ELEMENT_3 => {
                count(3)?;
                assembler.emit_set_tuple_element(
                    value(0)?,
                    value(1)?,
                    tuple_byte_offset(args.get(2))?,
                )
            }
            erts_tables::GENOP_UPDATE_RECORD_5 => {
                count_at_least(args, 5, op.name())?;
                let arity = n(1)?;
                let pairs = &args[5..];
                if pairs.len() != n(4)? as usize || !pairs.len().is_multiple_of(2) {
                    return Err(EmitError::Operand(
                        "update_record expects index/value pairs".to_owned(),
                    ));
                }
                let updates = pairs
                    .chunks(2)
                    .map(|pair| Ok((number(pair.first())?, arg(pair.get(1), beam)?)))
                    .collect::<Result<Vec<_>, String>>()?;
                let reuse = matches!(
                    args.first(),
                    Some(op) if op.ty == TAG_A && beamops::atom_name(op.val as u32) == Some("reuse")
                );
                assembler.emit_update_record(reuse, value(2)?, value(3)?, arity, &updates)
            }
            erts_tables::GENOP_UPDATE_RECORD_IN_PLACE_4 => {
                if args.len() < 4 || !(args.len() - 4).is_multiple_of(2) {
                    return Err(EmitError::Operand(
                        "update_record_in_place expects index/value pairs".to_owned(),
                    ));
                }
                let arity = n(0)?;
                let updates = args[4..]
                    .chunks(2)
                    .map(|pair| Ok((number(pair.first())?, arg(pair.get(1), beam)?)))
                    .collect::<Result<Vec<_>, String>>()?;
                // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1000-1096, OTP-29.1.1.
                assembler.emit_update_record_in_place(value(1)?, value(2)?, arity, &updates)
            }
            _ => return Err(EmitError::Operand(format!("unknown op {}", op.name()))),
        },
        EmitterKind::Heap => match GENERIC {
            erts_tables::GENOP_TEST_HEAP_2 => {
                count(2)?;
                let (words, live) = (number(args.first())?, number(args.get(1))?);
                assembler.emit_test_heap(words, live)
            }
            erts_tables::GENOP_ALLOCATE_HEAP_3 => {
                count(3)?;
                assembler.emit_allocate_heap(
                    number(args.first())?,
                    number(args.get(1))?,
                    number(args.get(2))?,
                )
            }
            erts_tables::GENOP_ALLOCATE_HEAP_ZERO_3 => {
                count(3)?;
                assembler.emit_allocate_heap_zero(
                    number(args.first())?,
                    number(args.get(1))?,
                    number(args.get(2))?,
                )
            }
            _ => return Err(EmitError::Operand(format!("unknown op {}", op.name()))),
        },
        EmitterKind::Fused => match GENERIC {
            erts_tables::GENOP_STORE_TWO_VALUES_4 => {
                count(4)?;
                assembler.emit_store_two_values(value(0)?, value(1)?, value(2)?, value(3)?)
            }
            erts_tables::GENOP_LOAD_TWO_XREGS_4 => {
                count(4)?;
                assembler.emit_load_two_xregs(value(0)?, value(1)?, value(2)?, value(3)?)
            }
            erts_tables::GENOP_MOVE_TRIM_3 => {
                count(3)?;
                // Port of erts/emulator/beam/jit/arm/instr_common.cpp:559-600, OTP-29.1.1.
                assembler.move_trim(value(0)?, value(1)?, n(2)?)
            }
            erts_tables::GENOP_MOVE_CALL_LAST_4 => {
                count(4)?;
                // Port of erts/emulator/beam/jit/arm/instr_call.cpp:83-115, OTP-29.1.1.
                assembler.move_call_last(value(0)?, value(1)?, n(2)?, n(3)?)
            }
            erts_tables::GENOP_PUT_LIST_DEALLOCATE_4 => {
                count(4)?;
                // Port of erts/emulator/beam/jit/arm/instr_common.cpp:723-773, OTP-29.1.1.
                assembler.emit_put_list_deallocate(value(0)?, value(1)?, value(2)?, n(3)?)
            }
            erts_tables::GENOP_MOVE_TWO_TRIM_5 => {
                count(5)?;
                // Port of erts/emulator/beam/jit/arm/instr_common.cpp:521-557, OTP-29.1.1: both
                // Y sources are read before either destination is written, then the frame is
                // trimmed.
                let (ArgVal::Y(src1), ArgVal::Y(src2)) = (value(0)?, value(2)?) else {
                    return Err(EmitError::Operand(
                        "move_two_trim sources must be Y registers".into(),
                    ));
                };
                assembler.move_two_trim(src1, value(1)?, src2, value(3)?, n(4)?)
            }
            erts_tables::GENOP_MOVE_CALL_EXT_LAST_4 => {
                count(4)?;
                // Port of erts/emulator/beam/jit/arm/ops.tab:852 and instr_call.cpp:175-200, OTP-29.1.1.
                assembler.move_(value(0)?, value(1)?)?;
                let import = n(2)?;
                assembler.deallocate(n(3)?)?;
                assembler.dispatch_import(import, true)
            }
            _ => return Err(EmitError::Operand(format!("unknown op {}", op.name()))),
        },
        EmitterKind::LoadNif => {
            count(0)?;
            assembler.emit_i_load_nif()
        }
        EmitterKind::CallExternal => match GENERIC {
            erts_tables::GENOP_I_CALL_EXT_1 => {
                count(1)?;
                assembler.dispatch_import(n(0)?, false)
            }
            erts_tables::GENOP_I_CALL_EXT_ONLY_1 => {
                count(1)?;
                assembler.dispatch_import(n(0)?, true)
            }
            erts_tables::GENOP_I_YIELD_0 => {
                count(0)?;
                assembler.emit_i_yield()
            }
            erts_tables::GENOP_I_PERF_COUNTER_0 => {
                count(0)?;
                assembler.emit_i_perf_counter(
                    arinsal_erts_process::sys_time::erts_sys_perf_counter as *const () as usize,
                )
            }
            erts_tables::GENOP_I_HIBERNATE_0 => {
                // Port of erts/emulator/beam/jit/arm/ops.tab:669-673 (`call_ext u==0
                // u$func:erlang:hibernate/0 => i_hibernate`), OTP-29.1.1: hibernate/0 is no
                // BIF; its export is erlang.erl's fallback, which calls itself.
                count(0)?;
                assembler.emit_i_hibernate()
            }
            erts_tables::GENOP_I_CALL_ON_LOAD_FUNCTION_0 => {
                // Port of erts/emulator/beam/jit/arm/ops.tab:630-638, OTP-29.1.1: the loader
                // turns the call_on_load_function/1 call into this instruction.
                count(0)?;
                assembler.emit_i_call_on_load_function()
            }
            erts_tables::GENOP_CALL_LIGHT_BIF_1 | erts_tables::GENOP_CALL_LIGHT_BIF_2 => {
                count(2)?;
                let import = n(1)?;
                if beam.imports.entries().get(import as usize).is_none() {
                    return Err(EmitError::Operand("light BIF import is missing".to_owned()));
                }
                let bif = state
                    .bif_function(import as usize)
                    .map_err(|e| EmitError::Operand(e.into()))?;
                assembler.dispatch_light_bif(ga.call_light_bif(), import, bif)
            }
            erts_tables::GENOP_I_CALL_EXT_LAST_2 => {
                count(2)?;
                let import = n(0)?;
                assembler.deallocate(n(1)?)?;
                assembler.dispatch_import(import, true)
            }
            _ => return Err(EmitError::Operand(format!("unknown op {}", op.name()))),
        },
        EmitterKind::GuardBif => {
            match GENERIC {
                erts_tables::GENOP_BIF_AND_4 => {
                    count(4)?;
                    assembler.emit_bif_and(n(0)?, value(1)?, value(2)?, value(3)?)
                }
                erts_tables::GENOP_BIF_OR_4 => {
                    count(4)?;
                    assembler.emit_bif_or(n(0)?, value(1)?, value(2)?, value(3)?)
                }
                erts_tables::GENOP_BIF_NOT_3 => {
                    count(3)?;
                    assembler.emit_bif_not(n(0)?, value(1)?, value(2)?)
                }
                erts_tables::GENOP_BIF_HD_2 | erts_tables::GENOP_BIF_TL_2 => {
                    count(2)?;
                    if GENERIC == erts_tables::GENOP_BIF_HD_2 {
                        assembler.emit_bif_hd(value(0)?, value(1)?)
                    } else {
                        assembler.emit_bif_tl(value(0)?, value(1)?)
                    }
                }
                erts_tables::GENOP_BIF_ELEMENT_4 => {
                    count(4)?;
                    assembler.emit_bif_element(
                        n(0)?,
                        typed_arg(args.get(1), state)?,
                        typed_arg(args.get(2), state)?,
                        value(3)?,
                    )
                }
                erts_tables::GENOP_BIF_NODE_3
                | erts_tables::GENOP_BIF_BIT_SIZE_3
                | erts_tables::GENOP_BIF_BYTE_SIZE_3
                | erts_tables::GENOP_BIF_TUPLE_SIZE_3
                | erts_tables::GENOP_BIF_MAP_SIZE_3 => {
                    count(3)?;
                    let source = value(1)?;
                    let destination = value(2)?;
                    match GENERIC {
                        erts_tables::GENOP_BIF_NODE_3 => {
                            assembler.emit_bif_node(n(0)?, source, destination)
                        }
                        erts_tables::GENOP_BIF_BIT_SIZE_3 => {
                            assembler.emit_bif_bit_size(n(0)?, source, destination)
                        }
                        erts_tables::GENOP_BIF_BYTE_SIZE_3 => {
                            assembler.emit_bif_byte_size(n(0)?, source, destination)
                        }
                        erts_tables::GENOP_BIF_TUPLE_SIZE_3 => {
                            assembler.emit_bif_tuple_size(n(0)?, source, destination)
                        }
                        erts_tables::GENOP_BIF_MAP_SIZE_3 => assembler.emit_bif_map_size_typed(
                            n(0)?,
                            typed_arg(args.get(1), state)?,
                            destination,
                        ),
                        _ => return Err(EmitError::Operand(format!("unknown op {}", op.name()))),
                    }
                }
                erts_tables::GENOP_BIF_MAP_GET_4 | erts_tables::GENOP_BIF_IS_MAP_KEY_5 => {
                    let (key_at, map_at, dest_at) = if GENERIC == erts_tables::GENOP_BIF_MAP_GET_4 {
                        count(4)?;
                        (1, 2, 3)
                    } else {
                        count(5)?;
                        (2, 3, 4)
                    };
                    if GENERIC == erts_tables::GENOP_BIF_MAP_GET_4 {
                        assembler.emit_bif_map_get(
                            n(0)?,
                            value(key_at)?,
                            value(map_at)?,
                            value(dest_at)?,
                            operand_is_exact_map(args.get(map_at), state),
                            operand_maybe_one_of(
                                args.get(key_at),
                                state,
                                arinsal_beamasm::types::type_id::MAYBE_IMMEDIATE,
                            ),
                        )
                    } else if !operand_is_exact_map(args.get(map_at), state) {
                        // Port of erts/emulator/beam/jit/arm/instr_guard_bifs.cpp:799-807
                        // (`emit_bif_is_map_key`): a map that is not known to be one goes
                        // through `emit_i_bif2`, so the operands and the BIF's MFA are in
                        // place for `handle_error`.
                        let Some(import) = as_u32(args.first()) else {
                            return Err(EmitError::Operand(
                                "BIF operand must be an import".to_owned(),
                            ));
                        };
                        let bif = state
                            .bif_function(import as usize)
                            .map_err(|e| EmitError::Operand(e.into()))?;
                        assembler.emit_i_bif(
                            bif,
                            &[value(key_at)?, value(map_at)?],
                            n(1)?,
                            value(dest_at)?,
                        )
                    } else {
                        assembler.emit_bif_is_map_key_typed(
                            typed_arg(args.get(key_at), state)?,
                            typed_arg(args.get(map_at), state)?,
                            value(dest_at)?,
                        )
                    }
                }
                erts_tables::GENOP_BIF_MAX_3 | erts_tables::GENOP_BIF_MIN_3 => {
                    count(3)?;
                    if GENERIC == erts_tables::GENOP_BIF_MAX_3 {
                        assembler.emit_bif_max(
                            typed_arg(args.first(), state)?,
                            typed_arg(args.get(1), state)?,
                            value(2)?,
                        )
                    } else {
                        assembler.emit_bif_min(
                            typed_arg(args.first(), state)?,
                            typed_arg(args.get(1), state)?,
                            value(2)?,
                        )
                    }
                }
                erts_tables::GENOP_BIF_IS_EQ_EXACT_3
                | erts_tables::GENOP_BIF_IS_NE_EXACT_3
                | erts_tables::GENOP_BIF_IS_GE_3
                | erts_tables::GENOP_BIF_IS_LT_3 => {
                    count(3)?;
                    // Port of erts/emulator/beam/jit/arm/ops.tab:819-840 and
                    // instr_guard_bifs.cpp:157-262, OTP-29.1.1.
                    let operation = match GENERIC {
                        erts_tables::GENOP_BIF_IS_EQ_EXACT_3 => 19,
                        erts_tables::GENOP_BIF_IS_NE_EXACT_3 => 20,
                        erts_tables::GENOP_BIF_IS_LT_3 => 23,
                        _ => 24,
                    };
                    assembler.emit_bif_compare(
                        operation,
                        typed_arg(args.first(), state)?,
                        typed_arg(args.get(1), state)?,
                        value(2)?,
                        CompareShared {
                            eq_exact: ga.bif_is_eq_exact_shared(),
                            ne_exact: ga.bif_is_ne_exact_shared(),
                            arith: ga.arith_compare_shared(),
                            element_guard: ga.bif_element_guard_shared(),
                            eq_exact_list: ga.is_eq_exact_list_shared(),
                        },
                    )
                }
                erts_tables::GENOP_SELF_1 => {
                    count(1)?;
                    assembler.emit_bif_self(value(0)?)
                }
                _ => return Err(EmitError::Operand(format!("unknown op {}", op.name()))),
            }
            .map_err(EmitError::from)?;
            Ok(())
        }
        EmitterKind::SelectVal | EmitterKind::SelectTupleArity => {
            count_at_least(args, 3, op.name())?;
            let size = usize::try_from(n(2)?)
                .map_err(|_| EmitError::Operand("select size overflows usize".to_owned()))?;
            if !size.is_multiple_of(2) || args.len() != 3 + size {
                return Err(EmitError::Operand(format!(
                    "{} size does not match its value and label pairs",
                    op.name()
                )));
            }
            let is_tuple_arity = emitter == EmitterKind::SelectTupleArity;
            let payload = args[3..]
                .iter()
                .enumerate()
                .map(|(i, item)| {
                    if is_tuple_arity && i < size / 2 {
                        arity_value(Some(item), beam)
                    } else {
                        arg(Some(item), beam).map_err(EmitError::Operand)
                    }
                })
                .collect::<Result<smallvec::SmallVec<[ArgVal; 16]>, _>>()?;
            // The loader's gen.select_val and gen.select_tuple_arity (generators.tab) already
            // sorted the values (beam_load_sort_select_vals) and laid the operands out as the
            // emitter takes them: all values, then all labels.
            let pairs = payload;
            if emitter == EmitterKind::SelectVal {
                // The Type chunk's entry for the source lets the untagged form skip its tag test.
                let source = typed_arg(args.first(), state).map_err(EmitError::Operand)?;
                // Port of erts/emulator/beam/jit/arm/instr_select.cpp:107-190, OTP-29.1.1.
                if GENERIC == erts_tables::GENOP_I_SELECT_VAL_LINS_3 {
                    assembler.emit_i_select_val_lins(source, value(1)?, size, &pairs)
                } else {
                    assembler.emit_i_select_val_bins(source, value(1)?, size, &pairs)
                }
            } else {
                let source = arg(args.first(), beam).map_err(EmitError::Operand)?;
                assembler.emit_i_select_tuple_arity(source, value(1)?, size, &pairs)
            }
        }
        EmitterKind::SelectVal2 | EmitterKind::SelectTupleArity2 => {
            count(6)?;
            let src = arg(args.first(), beam).map_err(EmitError::Operand)?;
            let fail = value(1)?;
            let is_tuple_arity = emitter == EmitterKind::SelectTupleArity2;
            let first = if is_tuple_arity {
                arity_value(args.get(2), beam)?
            } else {
                value(2)?
            };
            let first_label = value(3)?;
            let second = if is_tuple_arity {
                arity_value(args.get(4), beam)?
            } else {
                value(4)?
            };
            let second_label = value(5)?;
            if emitter == EmitterKind::SelectVal2 {
                assembler.emit_i_select_val2(src, fail, first, first_label, second, second_label)
            } else {
                assembler.emit_i_select_tuple_arity2(
                    src,
                    fail,
                    first,
                    first_label,
                    second,
                    second_label,
                )
            }
        }
        EmitterKind::JumpOnVal | EmitterKind::JumpOnValZero => {
            let (base, size_at, target_at) = if GENERIC == erts_tables::GENOP_I_JUMP_ON_VAL_4 {
                count_at_least(args, 5, op.name())?;
                // The base is a full machine word, so a negative base arrives as its
                // two's-complement bit pattern.
                let base = match args.get(2) {
                    Some(op) if op.ty == TAG_U => op.val,
                    _ => {
                        return Err(EmitError::Operand(
                            "jump table base must be an integer".to_owned(),
                        ));
                    }
                };
                (
                    base,
                    usize::try_from(n(3)?).map_err(|_| {
                        EmitError::Operand("jump table size overflows usize".to_owned())
                    })?,
                    4,
                )
            } else {
                count_at_least(args, 3, op.name())?;
                (
                    0,
                    usize::try_from(n(2)?).map_err(|_| {
                        EmitError::Operand("jump table size overflows usize".to_owned())
                    })?,
                    3,
                )
            };
            if args.len() != target_at + size_at {
                return Err(EmitError::Operand(
                    "jump table size does not match destinations".to_owned(),
                ));
            }
            let targets = args[target_at..]
                .iter()
                .map(|item| arg(Some(item), beam).map_err(EmitError::Operand))
                .collect::<Result<Vec<_>, _>>()?;
            let source = arg(args.first(), beam).map_err(EmitError::Operand)?;
            if GENERIC == erts_tables::GENOP_I_JUMP_ON_VAL_4 {
                assembler.emit_i_jump_on_val(source, value(1)?, base, size_at, &targets)
            } else {
                assembler.emit_i_jump_on_val_zero(source, value(1)?, size_at, &targets)
            }
        }
        EmitterKind::Jump => {
            count(1)?;
            // Port of erts/emulator/beam/jit/arm/instr_common.cpp:1127-1129, OTP-29.1.1.
            assembler.jump(n(0)?)
        }
        EmitterKind::BsMatch => {
            match GENERIC {
                erts_tables::GENOP_I_BS_START_MATCH3_4 => {
                    count(4)?;
                    assembler.emit_i_bs_start_match3(value(0)?, n(1)?, n(2)?, value(3)?)
                }
                erts_tables::GENOP_BS_GET_INTEGER2_7 => {
                    // Fail Ms Live Sz Unit Flags Dst
                    count(7)?;
                    let flags = assembler.bs_get_flags(bs_flags_arg(args.get(5), beam)?)?;
                    let size = small_or_arg(args.get(3), beam)?;
                    let unit = n(4)?;
                    assembler.emit_bs_get_integer2(
                        value(1)?,
                        n(0)?,
                        n(2)?,
                        size,
                        unit,
                        flags,
                        value(6)?,
                    )
                }
                erts_tables::GENOP_I_BS_MATCH_2 | erts_tables::GENOP_I_BS_MATCH_TEST_HEAP_4 => {
                    use arinsal_beamasm::bs_segments::BsmCommand;
                    count_at_least(args, 2, op.name())?;
                    let ctx = value(1)?;
                    let fail = n(0)?;
                    let mut at = 2;
                    // Port of erts/emulator/beam/jit/arm/instr_bs.cpp:2916-2940 (Need, Live):
                    // the heap test of `i_bs_match_test_heap` is merged into the segment list.
                    let (mut need, mut live) = (0u64, 0u32);
                    if GENERIC == erts_tables::GENOP_I_BS_MATCH_TEST_HEAP_4 {
                        count_at_least(args, 4, op.name())?;
                        need = u64::from(number(args.get(2)).map_err(EmitError::Operand)?);
                        live = n(3)?;
                        at = 4;
                    }
                    let word = |index: usize| -> Result<u64, EmitError> {
                        match args.get(index) {
                            Some(op) if op.ty == TAG_U => Ok(op.val),
                            _ => Err(EmitError::Operand(
                                "bitstring match command expects an integer operand".to_owned(),
                            )),
                        }
                    };
                    let live_at = |index: usize| -> Result<Option<u32>, EmitError> {
                        if matches!(args.get(index), Some(op) if op.ty == TAG_N) {
                            Ok(None)
                        } else {
                            n(index).map(Some)
                        }
                    };
                    // `bs_get_flags`: native endianness is little on this target.
                    let raw_flags = |index: usize| -> Result<u64, EmitError> {
                        assembler
                            .bs_get_flags(bs_flags_arg(args.get(index), beam)?)
                            .map_err(|error| EmitError::Assembler(format!("{error:?}")))
                    };
                    let mut commands = Vec::new();
                    while at < args.len() {
                        let Some(atom_op) = args.get(at).filter(|op| op.ty == TAG_A) else {
                            return Err(EmitError::Operand(
                                "bitstring match expects command atoms".to_owned(),
                            ));
                        };
                        let Some(name) = beamops::atom_name(atom_op.val as u32) else {
                            return Err(EmitError::Operand(
                                "bitstring match command atom is out of range".to_owned(),
                            ));
                        };
                        match name {
                            "ensure_exactly" => {
                                commands.push(BsmCommand::EnsureExactly {
                                    size: word(at + 1)?,
                                });
                                at += 2;
                            }
                            "ensure_at_least" => {
                                commands.push(BsmCommand::EnsureAtLeast {
                                    size: word(at + 1)?,
                                    unit: word(at + 2)?,
                                });
                                at += 3;
                            }
                            "skip" => {
                                commands.push(BsmCommand::Skip {
                                    size: word(at + 1)?,
                                });
                                at += 2;
                            }
                            "integer" | "binary" => {
                                // {Name, Live, Flags, Size, Unit, Dst}
                                let (live, flags, size, unit, dst) = (
                                    live_at(at + 1)?,
                                    raw_flags(at + 2)?,
                                    word(at + 3)?,
                                    word(at + 4)?,
                                    value(at + 5)?,
                                );
                                commands.push(if name == "integer" {
                                    BsmCommand::Integer {
                                        live,
                                        flags,
                                        size,
                                        unit,
                                        dst,
                                    }
                                } else {
                                    BsmCommand::Binary {
                                        live,
                                        flags,
                                        size,
                                        unit,
                                        dst,
                                    }
                                });
                                at += 6;
                            }
                            "get_tail" => {
                                // {Name, Live, Unit, Dst}
                                commands.push(BsmCommand::GetTail {
                                    live: live_at(at + 1)?,
                                    dst: value(at + 3)?,
                                });
                                at += 4;
                            }
                            "=:=" => {
                                // {Name, Live, Bits, Value}
                                commands.push(BsmCommand::Eq {
                                    live: live_at(at + 1)?,
                                    size: word(at + 2)?,
                                    value: word(at + 3)?,
                                });
                                at += 4;
                            }
                            other => {
                                return Err(EmitError::Operand(format!(
                                    "unsupported bitstring match command {other}"
                                )));
                            }
                        }
                    }
                    assembler.emit_i_bs_match_segments(ctx, fail, need, live, &commands)
                }
                erts_tables::GENOP_I_BS_GET_POSITION_2 => {
                    count(2)?;
                    assembler.emit_i_bs_get_position(value(0)?, value(1)?)
                }
                erts_tables::GENOP_BS_SET_POSITION_2 => {
                    count(2)?;
                    assembler.emit_i_bs_set_position(value(0)?, value(1)?)
                }
                erts_tables::GENOP_BS_GET_TAIL_3 => {
                    count(3)?;
                    assembler.emit_bs_get_tail(value(0)?, value(1)?, n(2)?)
                }
                erts_tables::GENOP_I_BS_GET_BINARY2_6 => {
                    count(6)?;
                    assembler.emit_i_bs_get_binary2(
                        value(0)?,
                        n(1)?,
                        n(2)?,
                        value(3)?,
                        n(4)?,
                        value(5)?,
                    )
                }
                _ if op.name() == "i_bs_get_binary_all2" => {
                    count(5)?;
                    assembler.emit_i_bs_get_binary_all2(value(0)?, n(1)?, n(2)?, n(3)?, value(4)?)
                }
                erts_tables::GENOP_I_BS_GET_BIN_AND_TAIL_7 => {
                    count(7)?;
                    // Port of erts/emulator/beam/jit/arm/ops.tab:992-997 and
                    // instr_bs.cpp:506-577,407-455, OTP-29.1.1.
                    assembler.emit_i_bs_get_binary2(
                        value(0)?,
                        n(1)?,
                        n(2)?,
                        value(3)?,
                        n(4)?,
                        value(5)?,
                    )?;
                    assembler.emit_bs_get_tail(value(0)?, value(6)?, n(2)?)
                }
                erts_tables::GENOP_I_BS_GET_UTF8_3 => {
                    count(3)?;
                    assembler.emit_i_bs_get_utf8(value(0)?, n(1)?, value(2)?)
                }
                erts_tables::GENOP_I_BS_SKIP_UTF8_2 => {
                    count(2)?;
                    assembler.emit_i_bs_skip_utf8(value(0)?, n(1)?)
                }
                erts_tables::GENOP_I_BS_SKIP_UTF16_3 => {
                    count(3)?;
                    assembler.emit_i_bs_skip_utf16(
                        value(0)?,
                        n(1)?,
                        ArgVal::Immediate(u64::from(n(2)?)),
                    )
                }
                erts_tables::GENOP_I_BS_VALIDATE_UNICODE_RETRACT_3 => {
                    count(3)?;
                    assembler.emit_i_bs_validate_unicode_retract(n(0)?, value(1)?, value(2)?)
                }
                erts_tables::GENOP_I_BS_GET_UTF16_4 => {
                    count(4)?;
                    assembler.emit_i_bs_get_utf16(
                        value(0)?,
                        n(1)?,
                        ArgVal::Immediate(u64::from(n(2)?)),
                        value(3)?,
                    )
                }
                erts_tables::GENOP_I_BS_GET_FLOAT2_6 => {
                    count(6)?;
                    assembler.emit_i_bs_get_float2(
                        value(0)?,
                        n(1)?,
                        n(2)?,
                        value(3)?,
                        n(4)?,
                        value(5)?,
                    )
                }
                erts_tables::GENOP_I_BS_MATCH_STRING_4 => {
                    count(4)?;
                    // Port of instr_bs.cpp:191-234: the runtime call reads the string-table
                    // bytes directly from the loaded module's string table.
                    let bits = u64::from(n(2)?);
                    let start = usize::try_from(n(3)?)
                        .map_err(|_| EmitError::Operand("string offset overflow".to_owned()))?;
                    let end = start.saturating_add(usize::try_from(bits.div_ceil(8)).unwrap_or(0));
                    op.strings.get(start..end).ok_or_else(|| {
                        EmitError::Operand("match string is outside the string table".to_owned())
                    })?;
                    assembler.emit_i_bs_match_string(
                        value(0)?,
                        n(1)?,
                        bits,
                        ArgVal::BytePtr(start as u64),
                    )
                }
                erts_tables::GENOP_I_BS_SKIP_BITS2_4 => {
                    count(4)?;
                    assembler.emit_i_bs_skip_bits2(value(0)?, value(1)?, n(3)?, n(2)?)
                }
                _ => Err(arinsal_beamasm::module::ModuleError::InvalidOperand(
                    "unknown bit syntax match op",
                )),
            }
        }
    };
    result.map_err(|error| EmitError::Assembler(format!("{error:?}")))
}

fn ported(name: &str) -> Option<EmitterKind> {
    ported_index().get(name).copied()
}

#[derive(Debug)]
enum EmitError {
    Operand(String),
    Assembler(String),
}
impl From<String> for EmitError {
    fn from(error: String) -> Self {
        Self::Operand(error)
    }
}
impl From<arinsal_beamasm::module::ModuleError> for EmitError {
    fn from(error: arinsal_beamasm::module::ModuleError) -> Self {
        Self::Assembler(format!("{error:?}"))
    }
}
impl std::fmt::Display for EmitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Operand(value) | Self::Assembler(value) => f.write_str(value),
        }
    }
}
/// Operation-to-emitter lookup used by coverage consumers.
pub fn emitter_for(name: &str) -> bool {
    ported(name).is_some()
}
