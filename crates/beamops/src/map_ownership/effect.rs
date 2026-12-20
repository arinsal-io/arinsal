//! Beyond erts: what each generic instruction does to the registers and the control flow, as
//! far as the map ownership proof needs (the instruction model of `beam_validator.erl` `vi/2`).
// Port (of the register model) of lib/compiler/src/beam_validator.erl (vi, valfun_4,
// validate_body_call, kill_state, schedule_out, prune_x_regs), OTP-29.1.1.

use super::analysis::{REGS, Reg, Regs, reg};
use super::{MapProofCall, empty_map_literal, imported_call, label};
use crate::beam_op::*;
use crate::erts_tables::*;
use crate::loader_state::LoaderState;

/// What an instruction does to the registers and the control flow. Its branch targets are
/// put in the body's target list when it is built ([`effect`]).
pub(super) enum Effect {
    Nop,
    /// `move Src Dst`: the source register, if any.
    Move(Option<Reg>, Reg),
    Swap(Reg, Reg),
    /// A test or a select: reads its operands, retains nothing, branches.
    Test(Regs),
    Jump,
    /// Leaves the function (`return`, a raise): reads its operands.
    Exit(Regs),
    /// A BIF: `borrow` when it neither retains an argument nor returns one.
    Bif {
        args: Regs,
        dst: Option<Reg>,
        borrow: bool,
    },
    /// `get_map_elements`: reads the map and the keys, defines the values.
    GetElements(Regs, Regs),
    /// `get_list`, `get_hd`, `get_tl`, `get_tuple_element`.
    Extract(Regs, Regs),
    /// `put_list`, `put_tuple2`: the operands are embedded in a new term.
    Construct(Regs, Reg),
    /// `allocate*`, `deallocate`: the Y registers start or end.
    Frame,
    /// `wait`, `wait_timeout`, `loop_rec_end`, `timeout`: the process may be scheduled out, so
    /// every X register ends (`kill_state`, `schedule_out`, `prune_x_regs`); reads `uses`.
    ScheduleOut {
        falls: bool,
        uses: Regs,
    },
    Trim(u16),
    InitY(Regs),
    Call {
        arity: u16,
        local: Option<u64>,
        tail: bool,
    },
    /// `call_fun2 Tag Arity Func`, `call_fun Arity` (non-tail): the arguments `x0..arity` and
    /// the fun in `func`.
    CallFun {
        arity: u16,
        func: Option<Reg>,
    },
    PutMap {
        /// The source register; `None` for a literal.
        src: Option<Reg>,
        dst: Reg,
        /// The registers among the keys and values.
        operands: Regs,
        empty_source: bool,
        /// A call of `maps:put/3` or `maps:update/3` (`call_light_bif`): the X registers other
        /// than the result end, as at any call.
        call: bool,
    },
    /// Anything else: every register may be read, shared or overwritten.
    Unmodelled,
}

impl Effect {
    pub(super) fn falls_through(&self) -> bool {
        !matches!(
            self,
            Effect::Jump
                | Effect::Exit(_)
                | Effect::Call { tail: true, .. }
                | Effect::ScheduleOut { falls: false, .. }
        )
    }
}

/// Puts the labels among `args` in `to`.
fn labels(args: &[BeamOpArg], to: &mut Vec<u64>) {
    to.extend(args.iter().filter_map(|&a| label(a)));
}

/// The elements of the `{list, ...}` operand at `index` (its length, then the elements).
fn list(args: &[BeamOpArg], index: usize) -> &[BeamOpArg] {
    args.get(index..)
        .map_or(&[], |rest| &rest[1.min(rest.len())..])
}

/// The effect of instruction `op` with operands `a`; its branch targets are put in `to`.
pub(super) fn effect(
    st: &LoaderState,
    imports: &[Option<MapProofCall>],
    op: i32,
    a: &[BeamOpArg],
    to: &mut Vec<u64>,
) -> Effect {
    match op {
        GENOP_LABEL_1
        | GENOP_LINE_1
        | GENOP_EXECUTABLE_LINE_2
        | GENOP_TEST_HEAP_2
        | GENOP_REMOVE_MESSAGE_0 => Effect::Nop,
        GENOP_MOVE_2 | GENOP_SWAP_2 => register_effect(op, a),
        GENOP_IS_LT_3
        | GENOP_IS_GE_3
        | GENOP_IS_EQ_3
        | GENOP_IS_NE_3
        | GENOP_IS_EQ_EXACT_3
        | GENOP_IS_NE_EXACT_3
        | GENOP_IS_INTEGER_2
        | GENOP_IS_FLOAT_2
        | GENOP_IS_NUMBER_2
        | GENOP_IS_ATOM_2
        | GENOP_IS_PID_2
        | GENOP_IS_REFERENCE_2
        | GENOP_IS_PORT_2
        | GENOP_IS_NIL_2
        | GENOP_IS_BINARY_2
        | GENOP_IS_LIST_2
        | GENOP_IS_NONEMPTY_LIST_2
        | GENOP_IS_TUPLE_2
        | GENOP_TEST_ARITY_3
        | GENOP_IS_BOOLEAN_2
        | GENOP_IS_FUNCTION_2
        | GENOP_IS_FUNCTION2_3
        | GENOP_IS_BITSTR_2
        | GENOP_IS_MAP_2
        | GENOP_HAS_MAP_FIELDS_3
        | GENOP_IS_TAGGED_TUPLE_4 => {
            labels(&a[..1], to);
            Effect::Test(Regs::of(&a[1..]))
        }
        GENOP_SELECT_VAL_3 | GENOP_SELECT_TUPLE_ARITY_3 => {
            labels(&a[1..2], to);
            labels(list(a, 2), to);
            Effect::Test(Regs::of(&a[..1]))
        }
        GENOP_JUMP_1 => match label(a[0]) {
            Some(l) => {
                to.push(l);
                Effect::Jump
            }
            None => Effect::Unmodelled,
        },
        GENOP_RETURN_0 => Effect::Exit(Regs(1)),
        GENOP_BADMATCH_1 | GENOP_CASE_END_1 | GENOP_BADRECORD_1 => Effect::Exit(Regs::of(a)),
        GENOP_IF_END_0 => Effect::Exit(Regs::EMPTY),
        GENOP_BIF0_2 | GENOP_BIF1_4 | GENOP_BIF2_5 | GENOP_BIF3_6 | GENOP_GC_BIF1_5
        | GENOP_GC_BIF2_6 | GENOP_GC_BIF3_7 => bif_effect(imports, op, a, to),
        GENOP_GET_MAP_ELEMENTS_3
        | GENOP_GET_LIST_3
        | GENOP_GET_HD_2
        | GENOP_GET_TL_2
        | GENOP_GET_TUPLE_ELEMENT_3
        | GENOP_PUT_LIST_3
        | GENOP_PUT_TUPLE2_2 => term_effect(op, a, to),
        GENOP_ALLOCATE_2 | GENOP_ALLOCATE_HEAP_3 | GENOP_DEALLOCATE_1 => Effect::Frame,
        GENOP_TRIM_2 => Effect::Trim(a[0].val.min(REGS) as u16),
        GENOP_INIT_YREGS_1 => Effect::InitY(Regs::of(list(a, 0))),
        GENOP_CALL_2
        | GENOP_CALL_LAST_3
        | GENOP_CALL_ONLY_2
        | GENOP_CALL_EXT_2
        | GENOP_CALL_EXT_LAST_3
        | GENOP_CALL_EXT_ONLY_2 => call_effect(imports, op, a),
        GENOP_PUT_MAP_ASSOC_5 | GENOP_PUT_MAP_EXACT_5 => {
            labels(&a[..1], to);
            put_map_effect(st, a)
        }
        // `bs_create_bin Fail Alloc Live Unit Dst {list, Segments}`: reads the segment values
        // and sizes into a fresh binary and retains none of them (a map segment is a badarg).
        GENOP_BS_CREATE_BIN_6 => {
            labels(&a[..1], to);
            Effect::Bif {
                args: Regs::of(list(a, 5)),
                dst: reg(a[4]),
                borrow: true,
            }
        }
        GENOP_CALL_FUN2_3 if a[1].val < REGS => Effect::CallFun {
            arity: a[1].val as u16,
            func: reg(a[2]),
        },
        GENOP_CALL_FUN_1 if a[0].val < REGS => Effect::CallFun {
            arity: a[0].val as u16,
            func: Some(a[0].val as Reg),
        },
        GENOP_LOOP_REC_2
        | GENOP_LOOP_REC_END_1
        | GENOP_WAIT_1
        | GENOP_WAIT_TIMEOUT_2
        | GENOP_TIMEOUT_0
        | GENOP_SEND_0
        | GENOP_RECV_MARKER_RESERVE_1
        | GENOP_RECV_MARKER_BIND_2
        | GENOP_RECV_MARKER_CLEAR_1
        | GENOP_RECV_MARKER_USE_1 => receive_effect(op, a, to),
        _ => {
            labels(a, to);
            Effect::Unmodelled
        }
    }
}

/// `move`, `swap`.
fn register_effect(op: i32, a: &[BeamOpArg]) -> Effect {
    match (op, reg(a[0]), reg(a[1])) {
        (GENOP_MOVE_2, src, Some(dst)) => Effect::Move(src, dst),
        (GENOP_SWAP_2, Some(x), Some(y)) => Effect::Swap(x, y),
        _ => Effect::Unmodelled,
    }
}

/// `bif*`, `gc_bif*`: `fail`, (`live`,) the import, the arguments, the destination.
fn bif_effect(
    imports: &[Option<MapProofCall>],
    op: i32,
    a: &[BeamOpArg],
    to: &mut Vec<u64>,
) -> Effect {
    let (import, args) = match op {
        GENOP_BIF0_2 => (a[0], &a[..0]),
        GENOP_BIF1_4 | GENOP_BIF2_5 | GENOP_BIF3_6 => {
            labels(&a[..1], to);
            (a[1], &a[2..a.len() - 1])
        }
        _ => {
            labels(&a[..1], to);
            (a[2], &a[3..a.len() - 1])
        }
    };
    Effect::Bif {
        args: Regs::of(args),
        dst: reg(a[a.len() - 1]),
        borrow: imported_call(imports, import) == Some(MapProofCall::Borrow),
    }
}

/// The instructions that read or build lists, tuples and map elements.
fn term_effect(op: i32, a: &[BeamOpArg], to: &mut Vec<u64>) -> Effect {
    match op {
        GENOP_GET_MAP_ELEMENTS_3 => {
            let mut uses = Regs::of(&a[1..2]);
            let mut defs = Regs::EMPTY;
            for pair in list(a, 2).chunks(2) {
                if let Some(r) = reg(pair[0]) {
                    uses.add(r);
                }
                if let Some(r) = pair.get(1).and_then(|&d| reg(d)) {
                    defs.add(r);
                }
            }
            labels(&a[..1], to);
            Effect::GetElements(uses, defs)
        }
        GENOP_GET_LIST_3 | GENOP_GET_HD_2 | GENOP_GET_TL_2 => {
            Effect::Extract(Regs::of(&a[..1]), Regs::of(&a[1..]))
        }
        GENOP_GET_TUPLE_ELEMENT_3 => Effect::Extract(Regs::of(&a[..1]), Regs::of(&a[2..])),
        GENOP_PUT_LIST_3 => match reg(a[2]) {
            Some(dst) => Effect::Construct(Regs::of(&a[..2]), dst),
            None => Effect::Unmodelled,
        },
        _ => match reg(a[0]) {
            Some(dst) => Effect::Construct(Regs::of(list(a, 1)), dst),
            None => Effect::Unmodelled,
        },
    }
}

/// Local and external calls. A `call_ext` of `maps:put/3` or `maps:update/3`, with `Key`,
/// `Value`, `Map` in x0, x1, x2 and the result in x0, is a map update.
fn call_effect(imports: &[Option<MapProofCall>], op: i32, a: &[BeamOpArg]) -> Effect {
    if op == GENOP_CALL_EXT_2 && imported_call(imports, a[1]) == Some(MapProofCall::Update) {
        return Effect::PutMap {
            src: Some(2),
            dst: 0,
            operands: Regs(0b11),
            empty_source: false,
            call: true,
        };
    }
    let local = matches!(op, GENOP_CALL_2 | GENOP_CALL_LAST_3 | GENOP_CALL_ONLY_2);
    Effect::Call {
        arity: a[0].val.min(REGS) as u16,
        local: if local { label(a[1]) } else { None },
        tail: !matches!(op, GENOP_CALL_2 | GENOP_CALL_EXT_2),
    }
}

/// `put_map_assoc`, `put_map_exact`: `fail`, the source, the destination, `live`, the pairs.
fn put_map_effect(st: &LoaderState, a: &[BeamOpArg]) -> Effect {
    match reg(a[2]) {
        Some(dst) => Effect::PutMap {
            src: reg(a[1]),
            dst,
            operands: Regs::of(list(a, 4)),
            empty_source: empty_map_literal(st, a[1]),
            call: false,
        },
        None => Effect::Unmodelled,
    }
}

/// The receive instructions, as `beam_validator.erl` `vi/2` models them.
fn receive_effect(op: i32, a: &[BeamOpArg], to: &mut Vec<u64>) -> Effect {
    match op {
        // A message is a term no register held before: `loop_rec` defines its destination,
        // unowned, on the fall-through only.
        GENOP_LOOP_REC_2 => {
            labels(&a[..1], to);
            match reg(a[1]) {
                Some(dst) => Effect::GetElements(Regs::EMPTY, Regs::only(dst)),
                None => Effect::Unmodelled,
            }
        }
        GENOP_LOOP_REC_END_1 | GENOP_WAIT_1 => {
            labels(&a[..1], to);
            Effect::ScheduleOut {
                falls: false,
                uses: Regs::EMPTY,
            }
        }
        GENOP_WAIT_TIMEOUT_2 => {
            labels(&a[..1], to);
            Effect::ScheduleOut {
                falls: true,
                uses: Regs::of(&a[1..2]),
            }
        }
        GENOP_TIMEOUT_0 => Effect::ScheduleOut {
            falls: true,
            uses: Regs::EMPTY,
        },
        // `send` is a call of erlang:send/2 (validate_body_call): the destination and the
        // message are shared from now on, every X register ends, x0 is the message.
        GENOP_SEND_0 => Effect::Call {
            arity: 2,
            local: None,
            tail: false,
        },
        GENOP_RECV_MARKER_RESERVE_1 => Effect::Extract(Regs::EMPTY, Regs::of(a)),
        // The marker keeps its reference operand.
        _ => Effect::Bif {
            args: Regs::of(a),
            dst: None,
            borrow: false,
        },
    }
}
