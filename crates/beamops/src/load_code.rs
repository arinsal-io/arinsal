//! The pieces of `load_code` of erts/emulator/beam/beam_load.c (OTP-29.1.1) that work on the
//! chain of generic instructions: the code reader with `last_op_next`, the transformation
//! engine on the window at the head of the chain, the selection of the specific instruction
//! and the deletion of the loaded one. The loop itself, which hands each instruction to
//! `beam_load_emit_op`, is in the JIT (`arinsal_beamjit::load_code`), next to the emit.

use crate::beam_op::*;
use crate::erts_tables::*;
use crate::loader_state::{LoaderState, erts_transform_engine};

pub use crate::loader_state::TeResult;

/// What `load_code` does with a generic instruction the code reader produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadStep {
    /// Put it last in the chain: it is transformed, selected and emitted.
    Load,
    /// Free it: only the reader's side effects (the file's dynamic literals) remain.
    Drop,
    /// Free it and end the loop.
    End,
}

/// Why a module cannot be loaded: a `BeamLoadError*` of `load_code`, already reported to the
/// logger by `beam_load_report_error` at its site; the caller only frees and returns
/// `{error, badfile}` (`goto load_error`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadCodeError {
    /// `__LINE__` of the `BeamLoadError*` site.
    pub line: u32,
    /// The formatted message.
    pub text: String,
}

impl std::fmt::Display for LoadCodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for LoadCodeError {}

/// `PLEASE_RECOMPILE`.
// Port of erts/emulator/beam/beam_load.c:52 (PLEASE_RECOMPILE), OTP-29.1.1.
pub const PLEASE_RECOMPILE: &str = concat!(
    "please re-compile this module with an Erlang/OTP ",
    env!("ARINSAL_OTP_RELEASE"),
    " compiler or update your Erlang/OTP version"
);

/// A failed selection of the specific instruction: the `beam_load.c` line of its
/// `BeamLoadError*` and the message, reported once the chain head is freed.
struct SelectError {
    line: u32,
    text: String,
}

#[cold]
#[inline(never)]
fn select_error(line: u32, text: impl Into<String>) -> SelectError {
    SelectError {
        line,
        text: text.into(),
    }
}

impl LoaderState {
    /// `BeamLoadError*(stp, fmt, ...)`: `beam_load_report_error(__LINE__, stp, fmt, ...)`, then
    /// `goto load_error`.
    // Port of erts/emulator/beam/beam_load.h:77-99 (BeamLoadError0..3), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    pub fn beam_load_error(&self, line: u32, text: impl Into<String>) -> LoadCodeError {
        let text = text.into();
        self.beam_load_report_error(line, &text);
        LoadCodeError { line, text }
    }

    /// `beam_load_report_error(line, context, fmt, ...)`: the message with the module, the
    /// function being loaded, the generic instruction and the specific instruction's operand
    /// types (or the generic operands' tags), sent to the logger with the loading process's
    /// group leader. `__FILE__` is beam_load.c's, whichever file the error site is in.
    // Port of erts/emulator/beam/beam_load.c:372-415 (beam_load_report_error), OTP-29.1.1.
    #[cold]
    #[inline(never)]
    pub fn beam_load_report_error(&self, line: u32, text: &str) {
        use arinsal_arith::printf_term::erts_printf_t;
        use arinsal_term::Term;
        let module = arinsal_term::raw::term_from_bits(self.module);
        if module == Term::NON_VALUE {
            // Suppressed by code:get_chunk/2.
            return;
        }
        let mut dsbuf = format!("beam/beam_load.c({line}): Error loading ").into_bytes();
        let function = arinsal_term::raw::term_from_bits(self.function);
        if function.as_atom().is_some() {
            dsbuf.extend_from_slice(b"function ");
            erts_printf_t(&mut dsbuf, module, -1);
            dsbuf.push(b':');
            erts_printf_t(&mut dsbuf, function, -1);
            dsbuf.extend_from_slice(format!("/{}", self.arity).as_bytes());
        } else {
            dsbuf.extend_from_slice(b"module ");
            erts_printf_t(&mut dsbuf, module, -1);
        }
        if let Some(id) = self.genop {
            let name = GEN_OPC[self.ops.opcode(id) as usize].name;
            dsbuf.extend_from_slice(format!(": op {name}").as_bytes());
        }
        if self.specific_op != -1 {
            dsbuf
                .extend_from_slice(format!(": {}", OPC[self.specific_op as usize].sign).as_bytes());
        } else if let Some(id) = self.genop {
            // `beam_load_emit_op` reports with `specific_op` set, so its operand view is not
            // live here.
            for arg in self.ops.op(id).args() {
                dsbuf.extend_from_slice(
                    format!(" {}", TAG_TO_LETTER[usize::from(arg.ty)]).as_bytes(),
                );
            }
        }
        dsbuf.extend_from_slice(b":\n  ");
        dsbuf.extend_from_slice(text.as_bytes());
        dsbuf.push(b'\n');
        crate::loader_state::erts_send_error_to_logger(
            arinsal_term::raw::term_from_bits(self.group_leader),
            &String::from_utf8_lossy(&dsbuf),
        );
    }
}

/// Beyond erts (map_ownership): whether the chain from `first` has a fun call followed, with
/// only `move`s (and `line`s) between, by a tail call of a function of the module: the shape
/// of an entry site.
fn entry_shape(st: &LoaderState, first: OpId) -> bool {
    let mut after_fun = false;
    let mut cursor = Some(first);
    while let Some(id) = cursor {
        let o = st.ops.op(id);
        match o.op {
            GENOP_CALL_FUN_1 | GENOP_CALL_FUN2_3 => after_fun = true,
            GENOP_MOVE_2 | GENOP_LINE_1 => {}
            GENOP_CALL_LAST_3 | GENOP_CALL_ONLY_2 if after_fun => return true,
            _ => after_fun = false,
        }
        cursor = o.next;
    }
    false
}

/// The locals of `load_code` that hold the chain: the code reader (`beamcodereader_new`) and
/// `last_op_next`. `Some(tail)` is the last operation of the chain, `None` with an empty chain
/// is `&stp->genop`; `tail_unknown` is C's NULL, found again by walking the chain.
// Port of erts/emulator/beam/beam_load.c:417-470 (load_code locals), OTP-29.1.1.
pub struct LoadCode<'a> {
    reader: BeamCodeReader<'a>,
    tail: Option<OpId>,
    tail_unknown: bool,
    /// Beyond erts (docs/runtime/maps-in-place-update.md): whether the module's functions
    /// may be analysed for linear maps (a property of its bytes).
    linear: bool,
    /// Beyond erts: the operations of the function being analysed.
    func: crate::map_ownership::FunctionOps,
    /// Beyond erts: what the analysis knows of the imports, and its buffers, reused for every
    /// function of the module.
    analysis: crate::map_ownership::Analysis,
    /// Beyond erts: the linear loops and the entry sites of the module, as the analysis finds
    /// them function by function; an entry site refers to a loop that may be defined after
    /// it, as a label does.
    module: crate::map_ownership::LinearModule,
    /// Beyond erts: the read ahead stopped at a malformed operation, reported when the loader
    /// asks for the next one.
    read_error: bool,
    /// Beyond erts (docs/runtime/inet-send.md): the module is a `prim_inet` with the send of the
    /// release.
    inet_send: bool,
}

impl<'a> LoadCode<'a> {
    /// `beamcodereader_new(&stp->beam, &stp->beam.code)`, `last_op_next = &stp->genop`.
    pub fn new(stp: &mut LoaderState, input: &'a [u8]) -> Self {
        Self {
            reader: BeamCodeReader::new(stp.beam.code.slice(input), &stp.beam),
            tail: None,
            tail_unknown: false,
            linear: crate::map_ownership::linear_allowed(stp),
            func: crate::map_ownership::FunctionOps::default(),
            analysis: crate::map_ownership::Analysis::new(stp),
            module: Default::default(),
            read_error: false,
            inet_send: crate::inet_send::has_shipped_send(stp, input),
        }
    }

    /// Beyond erts: the linear loops and entry sites of the functions read so far; complete
    /// when the end of the code is loaded.
    pub fn linear(&self) -> &crate::map_ownership::LinearModule {
        &self.module
    }

    /// `get_next_instr:` offer each generic instruction to `step` before linking it.
    /// Replay can discard instructions for functions it has finished emitting.
    // Port of erts/emulator/beam/beam_load.c:470-490 (load_code), OTP-29.1.1.
    #[inline(always)]
    pub fn get_next_instr_with(
        &mut self,
        st: &mut LoaderState,
        mut step: impl FnMut(&LoaderState, i32, &[BeamOpArg]) -> ReadStep,
    ) -> Result<ReadStep, LoadCodeError> {
        // Beyond erts (map_ownership::read_ahead): the reader fills the chain to the end of
        // the function, at most `AHEAD_CAP` operations; a malformed operation is reported
        // when the loader asks for it, after the ones before it were loaded.
        if self.read_error {
            return Err(st.beam_load_error(436, "invalid opcode"));
        }
        // Create a new generic operation and put it last in the chain.
        if self.tail_unknown {
            self.tail = None;
            let mut cursor = st.genop;
            while let Some(id) = cursor {
                self.tail = Some(id);
                cursor = st.ops.op(id).next;
            }
            self.tail_unknown = false;
        }
        use crate::map_ownership::class;
        let mut classes = 0;
        let mut count = 0;
        let mut first = None;
        let mut tail_calls: smallvec::SmallVec<[u64; 4]> = smallvec::SmallVec::new();
        loop {
            let Ok(last_op) = self.reader.next(&mut st.beam, &mut st.ops) else {
                // `beamcodereader_next` fails on any malformed operation: `BeamLoadError0(stp,
                // "invalid opcode")`.
                if count == 0 {
                    return Err(st.beam_load_error(436, "invalid opcode"));
                }
                self.read_error = true;
                break;
            };
            let o = st.ops.op(last_op);
            let op = o.op;
            let read = step(st, op, o.args());
            if read != ReadStep::Load {
                st.ops.free_op(last_op);
                return Ok(read);
            }
            let o = st.ops.op_mut(last_op);
            o.next = None;
            first.get_or_insert(last_op);
            let c = crate::map_ownership::OP_CLASS[op as usize];
            if c != 0 {
                match c {
                    class::LOCAL_TAIL => tail_calls.push(o.a(1).val),
                    class::CALL_EXT => {
                        let import = o.a(1);
                        if self.analysis.map_update(import) {
                            classes |= class::MAP_UPDATE;
                        }
                    }
                    _ => classes |= c,
                }
            }
            match self.tail {
                Some(previous) => st.ops.op_mut(previous).next = Some(last_op),
                None => st.genop = Some(last_op),
            }
            self.tail = Some(last_op);
            count += 1;
            if op == GENOP_INT_FUNC_END_2
                || op == GENOP_INT_CODE_END_0
                || count == crate::map_ownership::AHEAD_CAP
            {
                break;
            }
        }
        if self.inet_send
            && let Some(first) = first
        {
            crate::inet_send::mark(st, first);
        }
        // The entry label is the operation after `int_func_start`.
        if let Some(first) = first
            && !tail_calls.is_empty()
            && st.ops.op(first).op == GENOP_INT_FUNC_START_5
            && let Some(entry) = st.ops.op(first).next
            && st.ops.op(entry).op == GENOP_LABEL_1
            && tail_calls.contains(&st.ops.op(entry).a(0).val)
        {
            classes |= class::SELF_TAIL;
        }
        // A function that is no loop and tail-calls a function of the module after a fun
        // call, with only moves between, may hand the fun's result on to a linear loop (an
        // entry site).
        let entry = classes & (class::FUN_CALL | class::SELF_TAIL | class::TRY) == class::FUN_CALL
            && !tail_calls.is_empty()
            && first.is_some_and(|first| entry_shape(st, first));
        if self.linear
            && classes & class::TRY == 0
            && (classes & class::MAP_UPDATE != 0
                || classes & (class::SELF_TAIL | class::FUN_CALL)
                    == class::SELF_TAIL | class::FUN_CALL
                || entry)
            && let Some(first) = first
        {
            self.func.read(st, first);
            let self_tail = classes & class::SELF_TAIL != 0;
            let map_update = classes & class::MAP_UPDATE != 0;
            let marks = crate::map_ownership::linear_function(
                st,
                &self.func,
                self_tail,
                map_update,
                entry,
                &mut self.analysis,
            );
            let entries = self.module.entries();
            for &mark in marks {
                crate::map_ownership::apply_mark(st, &self.func, mark, entries);
            }
            self.module.add(&self.analysis.role);
        }
        st.specific_op = -1;
        Ok(ReadStep::Load)
    }

    /// Frees every instruction left in the chain (`stp->genop = NULL`, `last_op_next =
    /// &stp->genop`): the replay stops loading the module's remaining functions.
    pub fn drop_chain(&mut self, st: &mut LoaderState) {
        while let Some(genop) = st.genop {
            st.genop = st.ops.op(genop).next;
            st.ops.free_op(genop);
        }
        self.tail = None;
        self.tail_unknown = false;
    }

    /// `erts_transform_engine(stp)` on the window at the head of the chain. After `TE_OK` the
    /// tail is no longer valid (`last_op_next = NULL`), or the chain is empty
    /// (`last_op_next = &stp->genop`).
    // Port of erts/emulator/beam/beam_load.c:500-530 (load_code, do_transform), OTP-29.1.1.
    #[inline]
    pub fn erts_transform_engine(&mut self, st: &mut LoaderState, input: &[u8]) -> TeResult {
        let result = erts_transform_engine(st, input);
        if result == TeResult::Ok {
            if st.genop.is_none() {
                self.tail = None;
                self.tail_unknown = false;
            } else {
                self.tail_unknown = true;
            }
        }
        result
    }

    /// The generic instruction just loaded deleted: `stp->genop = tmp_op->next`,
    /// `beamopallocator_free_op(tmp_op)`. `false` when the chain is now empty
    /// (`last_op_next = &stp->genop`).
    // Port of erts/emulator/beam/beam_load.c:652-668 (load_code), OTP-29.1.1.
    #[inline]
    pub fn delete_genop(&mut self, st: &mut LoaderState) -> bool {
        let genop = st.genop.expect("the chain has an instruction");
        let next = st.ops.op(genop).next;
        st.ops.free_op(genop);
        st.genop = next;
        if next.is_some() {
            return true;
        }
        self.tail = None;
        self.tail_unknown = false;
        false
    }
}

impl LoaderState {
    /// `gen_opc[stp->genop->op].transform != -1`.
    #[inline]
    pub fn genop_transform(&self) -> bool {
        let genop = self.genop.expect("the chain has an instruction");
        GEN_OPC[self.ops.op(genop).op as usize].transform
    }

    /// `stp->genop->next == NULL`.
    #[inline]
    pub fn genop_is_last(&self) -> bool {
        let genop = self.genop.expect("the chain has an instruction");
        self.ops.op(genop).next.is_none()
    }

    /// `stp->genop == NULL`.
    #[inline]
    pub fn genop_is_empty(&self) -> bool {
        self.genop.is_none()
    }

    /// From the collected generic instruction, find the specific instruction:
    /// `stp->specific_op`.
    // Port of erts/emulator/beam/beam_load.c:532-648 (load_code), OTP-29.1.1.
    #[inline]
    pub fn select_specific(&mut self) -> Result<(), LoadCodeError> {
        let genop = self.genop.expect("the chain has an instruction");
        let o = self.ops.op(genop);
        match select_specific(o.op, o.args()) {
            Ok(specific) => {
                self.specific_op = specific as i32;
                Ok(())
            }
            Err(SelectError { line, text }) => {
                // `beamopallocator_free_op(&stp->op_allocator, stp->genop); stp->genop = NULL;`
                // before the report: the message names no generic instruction.
                self.ops.free_op(genop);
                self.genop = None;
                Err(self.beam_load_error(line, text))
            }
        }
    }

    /// `beamopallocator_dtor(&stp->op_allocator)`: every generic instruction freed.
    // Port of erts/emulator/beam/beam_file.c:2083-2096 (beamopallocator_dtor), OTP-29.1.1.
    pub fn beamopallocator_dtor(&mut self) {
        self.ops.dtor();
    }
}

/// The selection of the specific instruction in `load_code` (the BeamAsm variant: the first
/// specific instruction whose operand masks accept the operands). Returns its index in `OPC`.
// Port of erts/emulator/beam/beam_load.c:498-648 (load_code, specific selection), OTP-29.1.1.
#[inline(always)]
fn select_specific(op: i32, args: &[BeamOpArg]) -> Result<usize, SelectError> {
    let entry = &GEN_OPC[op as usize];
    let num_specific = entry.num_specific;
    if num_specific == 1 {
        // There is only one possible specific instruction. Note that the operands for the
        // instruction will be verified in `beam_load_emit_op`.
        return Ok(entry.specific as usize);
    }
    select_specific_multi(op, entry, args)
}

fn select_specific_multi(
    op: i32,
    entry: &GenOpEntry,
    args: &[BeamOpArg],
) -> Result<usize, SelectError> {
    let num_specific = entry.num_specific;
    if num_specific != 0 {
        // Use bit masks to quickly find the most specific of the possible specific instructions
        // associated with this generic instruction.
        let mut mask = [0u32; 3];
        let arity = entry.arity;
        debug_assert!(2 * mask.len() >= arity);
        for (arg, a) in args[..arity].iter().enumerate() {
            mask[arg / 2] |= (1u32 << a.ty) << ((arg % 2) << 4);
        }
        let start = entry.specific as usize;
        for (offset, opc_entry) in OPC[start..start + num_specific].iter().enumerate() {
            let m = &opc_entry.mask;
            if (m[0] & mask[0]) == mask[0]
                && (m[1] & mask[1]) == mask[1]
                && (m[2] & mask[2]) == mask[2]
            {
                return Ok(start + offset);
            }
        }
    }
    select_specific_error(op, entry, args)
}

#[cold]
#[inline(never)]
fn select_specific_error(
    op: i32,
    entry: &GenOpEntry,
    args: &[BeamOpArg],
) -> Result<usize, SelectError> {
    use arinsal_arith::printf_term::erts_printf_t;
    // `%T` of an atom operand.
    let atom = |arg: BeamOpArg| {
        let mut out = Vec::new();
        erts_printf_t(
            &mut out,
            arinsal_term::Term::atom(arinsal_term::Atom(arg.val as u32)),
            -1,
        );
        String::from_utf8_lossy(&out).into_owned()
    };
    // No specific instruction found. No specific instructions and no transformations means that
    // the instruction is obsolete.
    if entry.num_specific == 0 && !entry.transform {
        return Err(select_error(604, PLEASE_RECOMPILE));
    }
    // Some generic instructions have a special error message.
    match op {
        GENOP_UNSUPPORTED_GUARD_BIF_3 => Err(select_error(
            622,
            format!(
                "unsupported guard BIF: {}:{}/{}\n",
                atom(args[0]),
                atom(args[1]),
                args[2].val
            ),
        )),
        GENOP_BAD_BS_MATCH_1 => {
            let sub_command = args[0];
            if sub_command.ty == TAG_A {
                Err(select_error(
                    632,
                    format!(
                        "bs_match: invalid sub instruction '{}' (is this BEAM file generated by a future version of Erlang/OTP?)\n",
                        atom(sub_command)
                    ),
                ))
            } else {
                Err(select_error(
                    636,
                    "bs_match: invalid operands (corrupt BEAM file?)\n",
                ))
            }
        }
        _ => Err(select_error(643, "no specific operation found")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn select_specific_handles_zero_specific_ops_without_panicking() {
        let Err(err) = select_specific(GENOP_BAD_BS_MATCH_1, &[BeamOpArg::new(TAG_U, 0)]) else {
            panic!("bad_bs_match has no specific op");
        };
        assert_eq!(
            (err.line, err.text.as_str()),
            (636, "bs_match: invalid operands (corrupt BEAM file?)\n")
        );
    }
}
