//! Beyond erts (docs/runtime/inet-send.md): finds the send of the release's `prim_inet`, so that
//! `load_code` can put `i_inet_send` in front of its body.
//!
//! The instruction does what the code of `prim_inet:send/3` and `send/4` does together, so it may
//! stand only in front of exactly that code. The loader therefore reads both functions first and
//! compares them, instruction by instruction, with the ones of the release: opcodes, registers,
//! constants, called functions and branch targets. Only what the code cannot observe is left out,
//! line numbers and the compiler's type hints. A `prim_inet` with any other send is loaded as erts
//! loads it.

use crate::beam_op::*;
use crate::erts_tables::*;
use crate::loader_state::LoaderState;
use arinsal_arith::printf_term::erts_printf_t;
use arinsal_term::{Atom, Term, global_atoms};

/// `prim_inet:send/3` and `send/4` of the release as [`listing`] writes them.
const SEND: &[u8] = include_bytes!("inet_send.txt");

fn is_atom(arg: BeamOpArg, name: &str) -> bool {
    arg.ty == TAG_A && global_atoms().text(Atom(arg.val as u32)) == name
}

fn number(out: &mut Vec<u8>, number: i64) {
    out.extend_from_slice(number.to_string().as_bytes());
}

/// The operand of `op` that is an index into the import table.
fn import_operand(op: i32) -> Option<usize> {
    match op {
        GENOP_CALL_EXT_2 | GENOP_CALL_EXT_LAST_3 | GENOP_CALL_EXT_ONLY_2 => Some(1),
        GENOP_BIF0_2 => Some(0),
        GENOP_BIF1_4 | GENOP_BIF2_5 => Some(1),
        GENOP_GC_BIF1_5 | GENOP_GC_BIF2_6 | GENOP_GC_BIF3_7 => Some(2),
        _ => None,
    }
}

/// Appends one line for the operation `op` with `args`. Labels are written relative to `base`.
fn list(st: &LoaderState, op: i32, args: &[BeamOpArg], base: u64, out: &mut Vec<u8>) {
    let import = import_operand(op);
    out.extend_from_slice(GEN_OPC[op as usize].name.as_bytes());
    for (i, arg) in args.iter().enumerate() {
        out.push(b' ');
        out.push(TAG_TO_LETTER[usize::from(arg.ty)] as u8);
        if Some(i) == import {
            let import = &st.beam.imports.entries()[arg.val as usize];
            erts_printf_t(out, import.module, -1);
            out.push(b':');
            erts_printf_t(out, import.function, -1);
            out.push(b'/');
            number(out, import.arity as i64);
            continue;
        }
        match arg.ty {
            TAG_A => erts_printf_t(out, Term::atom(Atom(arg.val as u32)), -1),
            TAG_Q => {
                let literal = arinsal_beam::beamfile_get_literal(&st.beam, arg.val as i32 as i64);
                erts_printf_t(out, literal, -1);
            }
            TAG_X | TAG_Y => {
                number(out, (arg.val & (MAX_REG - 1)) as i64);
            }
            TAG_F => {
                number(out, arg.val.wrapping_sub(base) as i64);
            }
            TAG_U if op == GENOP_LABEL_1 => {
                number(out, arg.val.wrapping_sub(base) as i64);
            }
            _ => {
                number(out, arg.val as i64);
            }
        }
    }
    out.push(b'\n');
}

/// The listing of `send/3` and `send/4` of the module in `st`; `None` when it does not have both,
/// one after the other.
fn listing(st: &mut LoaderState, input: &[u8]) -> Option<Vec<u8>> {
    let mut reader = BeamCodeReader::new(st.beam.code.slice(input), &st.beam);
    let mut out = Vec::new();
    // The label of `send/3`, and the arity of the function being listed.
    let mut base = 0;
    let mut arity = None;
    loop {
        let id = reader.next(&mut st.beam, &mut st.ops).ok()?;
        let op = st.ops.op(id).op;
        let mut done = op == GENOP_INT_CODE_END_0;
        let o = st.ops.op(id);
        let args = o.args();
        match op {
            GENOP_INT_FUNC_START_5 => {
                let is_send = is_atom(args[3], "send") && matches!(args[4].val, 3 | 4);
                done |= arity.is_some() && !is_send;
                if is_send {
                    if arity.is_none() {
                        base = args[0].val;
                    }
                    arity = Some(args[4].val);
                    out.extend_from_slice(b"send/");
                    number(&mut out, args[4].val as i64);
                    out.push(b'\n');
                }
            }
            GENOP_LINE_1 => {}
            GENOP_INT_FUNC_END_2 => done |= arity == Some(4),
            _ if arity.is_some() => list(st, op, args, base, &mut out),
            _ => {}
        }
        st.ops.free_op(id);
        if done {
            return (arity == Some(4)).then_some(out);
        }
    }
}

/// Whether the module being loaded is a `prim_inet` whose `send/3` and `send/4` are the
/// release's. Not when it counts coverage: that would miss the calls of `send/4`.
pub(crate) fn has_shipped_send(st: &mut LoaderState, input: &[u8]) -> bool {
    if global_atoms().text(st.beam.module_atom()) != "prim_inet"
        || st
            .load_hdr()
            .is_some_and(|hdr| hdr.coverage_mode != crate::CoverageMode::None as u64)
    {
        return false;
    }
    listing(st, input).is_some_and(|listing| listing == SEND)
}

/// Puts `i_inet_send` in front of the first instruction of the body of `send/3`, after the guard
/// tests of its head, when the function that starts at `first` is that one.
pub(crate) fn mark(st: &mut LoaderState, first: OpId) {
    let start = st.ops.op(first);
    if start.op != GENOP_INT_FUNC_START_5 || !is_atom(start.a(3), "send") || start.a(4).val != 3 {
        return;
    }
    let mut before = first;
    while let Some(next) = st.ops.op(before).next {
        if st.ops.op(next).op == GENOP_ALLOCATE_2 {
            let send = st.new_op(GENOP_I_INET_SEND_0, 0);
            st.ops.op_mut(send).next = Some(next);
            st.ops.op_mut(before).next = Some(send);
            return;
        }
        before = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The listing of the send in the release's own `prim_inet`, against the one compiled in. After
    /// an update of OTP a difference here means: read the new code, and change the operation or
    /// the listing.
    #[test]
    fn listing_is_the_release_s() {
        arinsal_vm::nif_test_support::start_nif_test_scheduler();
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../third_party/otp/erts/preloaded/ebin/prim_inet.beam"
        );
        let bytes = std::fs::read(path).expect("the OTP submodule");
        let mut st = LoaderState::new();
        crate::beamfile_read(&bytes, &mut st.beam).expect("a BEAM file");
        let text = listing(&mut st, &bytes).expect("send/3 and send/4");
        similar_asserts::assert_eq!(
            String::from_utf8(text).unwrap(),
            std::str::from_utf8(SEND).unwrap()
        );
        assert!(has_shipped_send(&mut st, &bytes));
        let mut st = LoaderState::new();
        let path = path.replace("prim_inet", "prim_file");
        let bytes = std::fs::read(path).expect("the OTP submodule");
        crate::beamfile_read(&bytes, &mut st.beam).expect("a BEAM file");
        assert!(!has_shipped_send(&mut st, &bytes));
    }
}
