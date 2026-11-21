//! Whole-module byte comparison of x86 BeamAsm output with erts 29.1.1 `erl +JDdump true`.
//!
//! Assembles each boot module through `arinsal_beamops::load_code` and `beamasm_emit!` (the
//! same `beam_load_emit_op` / `beamasm_emit` path as `beamasm_integration/x86.rs`) and
//! compares erts' dump function by function. Address-dependent bytes are normalised:
//!
//! * absolute immediates for **atoms** (tag `0x0b`: `mov`/`cmp` immediates and 8-byte `.db`
//!   MFA words; index bits vary, tag bits compared)
//! * absolute immediates for **literals/exports/BIF/NIF pointers** (`>= 1<<32`: `mov`
//!   immediates and `.dq`/`.quad`; includes dummy test pointers above `1<<47`)
//! * **rel32 to runtime symbols** (`call`/`jmp` with a numeric target; asmjit's 6-byte
//!   `REX call/jmp rel32`), `global::` fragment displacements, and rel32 to code labels
//!   not bound in the function (`L*`, `label_*`, MFA `foo/3`)
//! * `the_active_code_index` (`mov rdi, <addr>` / `mov edi, dword ptr [rdi]`)
//!
//! Local label rel32, alignment padding, and instruction selection are compared. Process
//! field displacements in the dump are rewritten with `erts_to_arinsal`.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use arinsal_beam::BeamFile;
use arinsal_beamops::{LiteralElement, NewLiteral, OpSink, SpecificOperand, TransformArena};
use arinsal_term::raw::term_from_bits;
use arinsal_term::{Atom, Term, TermBuilder, VecHeap, decode_literal};

use super::beam_asm::AsmError;
use super::beam_asm_global::{BeamGlobalAssembler, GLOBAL_LABELS};
use super::beam_asm_module::BeamModuleAssembler;
use super::jdump::{
    asmjit_align_nop_bytes, dump_functions, erts_dump, erts_to_arinsal,
    first_mismatch_with_global_jumps_at, parse_align_directive,
};
use crate::common::args::{ArgVal, REG_MASK};
use crate::common::types::ArgType;

const BOOT_MODULES: &[&str] = &[
    "erts_internal",
    "init",
    "erlang",
    "erl_prim_loader",
    "prim_file",
    "lists",
    "maps",
    "gen_server",
    "proc_lib",
    "application_controller",
    "persistent_term",
    "code_server",
];

const NIL: u64 = 0x3b;
const TEST_FUNCTION_POINTER: usize = 0x1234_5678_9abc_def0;
const TEST_EXPORT_POINTER: usize = 0x2345_6789_abcd_ef01;

fn otp_root() -> Option<&'static Path> {
    static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
    ROOT.get_or_init(|| {
        let output = Command::new("timeout")
            .args([
                "30",
                "erl",
                "-noshell",
                "-eval",
                "io:format(\"~s\",[code:root_dir()]),halt().",
            ])
            .output()
            .ok()?;
        output
            .status
            .success()
            .then(|| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
    })
    .as_deref()
}

fn otp_beam(module: &str) -> Option<PathBuf> {
    let root = otp_root()?;
    let lib = root.join("lib");
    let entries = std::fs::read_dir(&lib).ok()?;
    for entry in entries.flatten() {
        let beam = entry.path().join("ebin").join(format!("{module}.beam"));
        if beam.is_file() {
            return Some(beam);
        }
    }
    None
}

fn make_small(value: i64) -> u64 {
    ((value as u64) << 4) | 0xf
}

fn is_ssmall(value: i64) -> bool {
    (-(1_i64 << 59)..(1_i64 << 59)).contains(&value)
}

fn word(operand: &SpecificOperand, sign: char) -> Result<u64, String> {
    match operand {
        SpecificOperand::Unsigned(value) => Ok(*value),
        other => Err(format!("bad tag {other:?} for '{sign}'; expected u")),
    }
}

fn register(beam: &BeamFile, operand: &SpecificOperand) -> Result<ArgVal, String> {
    let (index, type_index) = match *operand {
        SpecificOperand::X(index) | SpecificOperand::Y(index) => (index, 0),
        SpecificOperand::TypedX { index, type_index }
        | SpecificOperand::TypedY { index, type_index } => {
            let type_index = match beam.types.as_ref() {
                Some(types) if (type_index as usize) < types.entries.len() => type_index,
                Some(types) => {
                    return Err(format!(
                        "type index {type_index} out of range ({} entries)",
                        types.entries.len()
                    ));
                }
                None => 0,
            };
            (index, type_index)
        }
        _ => return Err(format!("{operand:?} is not a register")),
    };
    if index > REG_MASK {
        return Err(format!("register {index} out of range"));
    }
    Ok(match operand {
        SpecificOperand::X(_) | SpecificOperand::TypedX { .. } => {
            ArgVal::typed_x(index, type_index)
        }
        _ => ArgVal::typed_y(index, type_index),
    })
}

fn atom_word(index: u32) -> u64 {
    Term::atom(arinsal_term::Atom(index)).word()
}

fn module_types(beam: &BeamFile) -> Vec<ArgType> {
    beam.types.as_ref().map_or_else(
        || vec![ArgType::ANY],
        |types| {
            types
                .entries
                .iter()
                .map(|entry| ArgType {
                    union_bits: entry.union_bits,
                    min: entry.lower_bound,
                    max: entry.upper_bound,
                    unit: entry.unit,
                })
                .collect()
        },
    )
}

fn global_assembler() -> (BeamGlobalAssembler, arinsal_x64::exec::CodeMemory) {
    let mut ga =
        BeamGlobalAssembler::new(crate::common::process_offsets::ProcessOffsets::ERTS_X86_64)
            .unwrap();
    for label in GLOBAL_LABELS {
        let label_id = ga.label(label);
        if ga.asm.a.label_location(label_id).is_none() {
            ga.asm.align_code(8).unwrap();
            ga.asm.bind(label_id).unwrap();
            ga.asm.emit(|e| e.ud2()).unwrap();
        }
    }
    let memory = ga.codegen().unwrap();
    (ga, memory)
}

fn boxed_header(heap: &mut VecHeap, header: u64) -> Result<u64, String> {
    let mut builder = TermBuilder::new(heap);
    let mut block = builder
        .reserve_boxed_words(1, 0)
        .map_err(|error| format!("boxed header: {error:?}"))?;
    block
        .write_header(header)
        .map_err(|error| format!("boxed header: {error:?}"))?;
    Ok(block
        .finish()
        .map_err(|error| format!("boxed header: {error:?}"))?
        .word())
}

fn intern_file_literals(beam: &BeamFile, heap: &mut VecHeap) -> Result<Vec<u64>, String> {
    let mut words = Vec::with_capacity(beam.literals.len());
    for (index, raw) in beam.literals.iter().enumerate() {
        let term =
            decode_literal(&raw.0, heap).ok_or_else(|| format!("decode file literal {index}"))?;
        words.push(term.word());
    }
    Ok(words)
}

fn extra_literal(
    ba: &BeamModuleAssembler,
    heap: &mut VecHeap,
    literal: &NewLiteral,
) -> Result<u64, String> {
    match literal {
        NewLiteral::Bignum(text) => {
            let value: i128 = text
                .parse()
                .map_err(|error| format!("bignum {text}: {error}"))?;
            Ok(TermBuilder::new(heap)
                .int_from_i128(value)
                .map_err(|error| format!("bignum {text}: {error:?}"))?
                .word())
        }
        NewLiteral::Tuple(elements) => {
            let mut terms = Vec::with_capacity(elements.len());
            for element in elements {
                terms.push(match *element {
                    LiteralElement::Atom(atom) => Term::atom(Atom(atom)),
                    LiteralElement::Small(value) => TermBuilder::new(heap)
                        .int_from_i64(value)
                        .map_err(|error| format!("tuple small: {error:?}"))?,
                    LiteralElement::Nil => Term::NIL,
                    LiteralElement::Literal(index) => {
                        term_from_bits(ba.beamfile_get_literal(i64::from(index)))
                    }
                });
            }
            Ok(TermBuilder::new(heap)
                .tuple(&terms)
                .map_err(|error| format!("tuple literal: {error:?}"))?
                .word())
        }
        // Header tag bits of `FUN` / `RECORD` (erl_term.h): enough for `getTypeUnion`.
        NewLiteral::FunPlaceholder { .. } => boxed_header(heap, 0x14),
        NewLiteral::Record { .. } => boxed_header(heap, 0x1c),
    }
}

/// `beam_load_emit_op` for this module: dummy BIF/export pointers, real literal terms.
fn massage(
    beam: &BeamFile,
    sign: &str,
    operands: &[SpecificOperand],
    ba: &mut BeamModuleAssembler,
    heap: &mut VecHeap,
    next_dynamic: &mut i64,
) -> Result<Vec<ArgVal>, String> {
    let tagged_integer = |value: i64,
                          ba: &mut BeamModuleAssembler,
                          heap: &mut VecHeap,
                          next_dynamic: &mut i64|
     -> Result<ArgVal, String> {
        if is_ssmall(value) {
            return Ok(ArgVal::Immediate(make_small(value)));
        }
        let index = *next_dynamic;
        *next_dynamic -= 1;
        let word = TermBuilder::new(heap)
            .int_from_i64(value)
            .map_err(|error| format!("dynamic integer {value}: {error:?}"))?
            .word();
        ba.set_beam_literal(index, word);
        Ok(ArgVal::Literal(index))
    };
    let mut args = Vec::new();
    let mut rest = operands.iter();
    for letter in sign.chars() {
        let curr = rest
            .next()
            .ok_or_else(|| format!("operand '{letter}' missing"))?;
        args.push(match (letter, curr) {
            ('n', SpecificOperand::Nil) => ArgVal::Immediate(NIL),
            ('x' | 'd' | 'S' | 's', SpecificOperand::X(_) | SpecificOperand::TypedX { .. })
            | ('y' | 'd' | 'S' | 's', SpecificOperand::Y(_) | SpecificOperand::TypedY { .. }) => {
                register(beam, curr)?
            }
            ('a' | 'c' | 's', SpecificOperand::Atom(index)) => ArgVal::Immediate(atom_word(*index)),
            ('c' | 's', SpecificOperand::SmallInt(value)) => {
                tagged_integer(*value, ba, heap, next_dynamic)?
            }
            ('c' | 's', SpecificOperand::Nil) => ArgVal::Immediate(NIL),
            ('c' | 's' | 'q', SpecificOperand::Literal(index)) => {
                ArgVal::Literal(i64::from(*index))
            }
            ('t' | 'I' | 'W', operand) => ArgVal::Word(word(operand, letter)?),
            ('A', operand) => ArgVal::Word(word(operand, letter)? << 6),
            ('f' | 'j', SpecificOperand::Label(label)) => ArgVal::Label(*label),
            ('L', operand) => ArgVal::Label(
                u32::try_from(word(operand, letter)?).map_err(|_| "label number overflow")?,
            ),
            ('e', operand) => {
                let index = word(operand, letter)?;
                if index >= beam.imports.len() as u64 {
                    return Err(format!("invalid import table index {index}"));
                }
                ArgVal::Export(index as u32)
            }
            ('b', operand) => {
                let index = word(operand, letter)?;
                if index >= beam.imports.len() as u64 {
                    return Err(format!("invalid import table index {index}"));
                }
                ArgVal::Word(TEST_FUNCTION_POINTER as u64)
            }
            ('P', operand) => ArgVal::Word((word(operand, letter)? + 1) * 8),
            ('l', SpecificOperand::FloatRegister(index)) => ArgVal::FReg(index * 8),
            ('F', operand) => ArgVal::FunEntry(
                u32::try_from(word(operand, letter)?).map_err(|_| "lambda index overflow")?,
            ),
            ('H', SpecificOperand::Label(label)) => ArgVal::Catch(*label),
            ('M', operand) => ArgVal::BytePtr(word(operand, letter)?),
            ('i', SpecificOperand::SmallInt(value)) => ArgVal::Immediate(*value as u64),
            ('i', SpecificOperand::Unsigned(value)) => ArgVal::Immediate(*value),
            ('i', SpecificOperand::Atom(index)) => ArgVal::Immediate(atom_word(*index)),
            (letter, other) => return Err(format!("bad tag {other:?} for '{letter}'")),
        });
    }
    for curr in rest {
        args.push(match curr {
            SpecificOperand::SmallInt(value) => tagged_integer(*value, ba, heap, next_dynamic)?,
            SpecificOperand::Nil => ArgVal::Immediate(NIL),
            SpecificOperand::Atom(index) => ArgVal::Immediate(atom_word(*index)),
            SpecificOperand::Unsigned(value) => ArgVal::Word(*value),
            SpecificOperand::ArityVal(header) => ArgVal::Immediate(*header),
            SpecificOperand::Label(label) => ArgVal::Label(*label),
            SpecificOperand::X(_)
            | SpecificOperand::TypedX { .. }
            | SpecificOperand::Y(_)
            | SpecificOperand::TypedY { .. } => register(beam, curr)?,
            SpecificOperand::Literal(index) => ArgVal::Literal(i64::from(*index)),
            other => return Err(format!("unsupported primitive type {other:?}")),
        });
    }
    Ok(args)
}

struct OpSpan {
    function: String,
    name: &'static str,
    code: Range<usize>,
}

struct Loader<'a> {
    beam: &'a BeamFile,
    ba: &'a mut BeamModuleAssembler,
    heap: &'a mut VecHeap,
    spans: Vec<OpSpan>,
    function: String,
    next_dynamic: i64,
}

impl OpSink for Loader<'_> {
    fn new_literal(&mut self, index: u32, literal: &NewLiteral) -> Result<(), String> {
        let word = extra_literal(self.ba, self.heap, literal)?;
        self.ba.set_beam_literal(i64::from(index), word);
        Ok(())
    }

    fn emit(
        &mut self,
        _op: u16,
        specific: u16,
        operands: &[SpecificOperand],
    ) -> Result<(), String> {
        let info = arinsal_beamops::specific_op_info(specific).ok_or("no specific op")?;
        let args = massage(
            self.beam,
            info.sign,
            operands,
            self.ba,
            self.heap,
            &mut self.next_dynamic,
        )?;
        if info.name.starts_with("call_bif_mfa") {
            self.ba.set_call_bif_mfa_function(TEST_FUNCTION_POINTER);
        }
        if info.name == "send" || info.name.starts_with("send_") {
            self.ba
                .set_send_target(TEST_EXPORT_POINTER, TEST_FUNCTION_POINTER);
        }
        if info.name.starts_with("i_func_info")
            && let Some(SpecificOperand::Atom(name)) = operands.get(2)
            && let Some(SpecificOperand::Unsigned(arity)) = operands.get(3)
        {
            let function = arinsal_term::global_atoms()
                .text(arinsal_term::Atom(*name))
                .unwrap_or("?");
            let module = self.beam.module.as_str();
            self.function = format!("{module}:{function}/{arity}");
        }
        let start = self.ba.asm.a.bytes(arinsal_x64::buf::Section::Code).len();
        arinsal_beamops::beamasm_emit!(self.ba, usize::from(specific), &args)
            .map_err(|error: AsmError| format!("{}: {error:?}", info.name))?;
        let end = self.ba.asm.a.bytes(arinsal_x64::buf::Section::Code).len();
        self.spans.push(OpSpan {
            function: self.function.clone(),
            name: info.name,
            code: start..end,
        });
        Ok(())
    }
}

fn assemble(ga: &BeamGlobalAssembler, beam: &BeamFile) -> Result<(Vec<u8>, Vec<OpSpan>), String> {
    let module = arinsal_term::global_atoms()
        .intern(&beam.module)
        .map_err(|error| format!("intern {}: {error:?}", beam.module))?;
    let mut heap = VecHeap::new();
    let file_literals = intern_file_literals(beam, &mut heap)?;
    let mut ba = BeamModuleAssembler::new_module_with_module(
        ga,
        beam.code.label_count,
        beam.code.function_count as usize,
        module_types(beam),
        beam.lambdas
            .iter()
            .map(|lambda| (lambda.index, lambda.label, lambda.num_free)),
        Some(module),
    )
    .map_err(|error| format!("assembler: {error:?}"))?;
    for (index, word) in file_literals.iter().enumerate() {
        ba.set_beam_literal(index as i64, *word);
    }
    let mut loader = Loader {
        beam,
        ba: &mut ba,
        heap: &mut heap,
        spans: Vec::new(),
        function: String::new(),
        next_dynamic: -1,
    };
    arinsal_beamops::load_code(beam, false, true, &mut TransformArena::new(), &mut loader)
        .map_err(|error| error.to_string())?;
    let spans = std::mem::take(&mut loader.spans);
    drop(loader);
    let code = ba.asm.a.bytes(arinsal_x64::buf::Section::Code).to_vec();
    Ok((code, spans))
}

fn function_dump_lines(ops: &[(String, Vec<String>)], starts: &[usize]) -> Vec<String> {
    let mut expected = Vec::new();
    for (index, (_, lines)) in ops.iter().enumerate() {
        let mut leading = true;
        let offset = starts.get(index).copied().unwrap_or(0);
        for line in lines {
            if line.is_empty() {
                continue;
            }
            let line = erts_to_arinsal(line);
            let line = line
                .strip_prefix("align ")
                .map(|alignment| format!(".balign {alignment}"))
                .unwrap_or(line);
            if leading {
                if line.ends_with(':') {
                    expected.push(line);
                    continue;
                }
                if let Some(align) = parse_align_directive(&line) {
                    let padding = (align - offset % align) % align;
                    let nops = asmjit_align_nop_bytes(padding);
                    if !nops.is_empty() {
                        expected.push(nops);
                    }
                    leading = false;
                    continue;
                }
                leading = false;
            }
            expected.push(line);
        }
    }
    expected
}

fn first_differing_op(
    dump_ops: &[(String, Vec<String>)],
    ours: &[OpSpan],
    code: &[u8],
) -> Option<String> {
    let n = dump_ops.len().max(ours.len());
    for index in 0..n {
        match (dump_ops.get(index), ours.get(index)) {
            (Some((dump_op, _)), Some(span)) if dump_op.as_str() == span.name => {}
            (Some((dump_op, _)), Some(span)) => {
                return Some(format!("{dump_op} (Arinsal {})", span.name));
            }
            (Some((dump_op, _)), None) => return Some(format!("{dump_op} (missing in Arinsal)")),
            (None, Some(span)) => return Some(format!("{} (extra in Arinsal)", span.name)),
            (None, None) => break,
        }
    }
    let start = ours.first().map_or(0, |span| span.code.start);
    let end = ours.last().map_or(start, |span| span.code.end);
    let starts: Vec<usize> = ours.iter().map(|span| span.code.start).collect();
    let expected = function_dump_lines(dump_ops, &starts);
    let ours_bytes = code.get(start..end).unwrap_or(&[]);
    match first_mismatch_with_global_jumps_at(&expected, ours_bytes, &[], start) {
        Some(None) => None,
        Some(Some(offset)) => {
            let at = start + offset;
            for (dump_op, span) in dump_ops.iter().zip(ours) {
                if at < span.code.end {
                    return Some(dump_op.0.clone());
                }
            }
            dump_ops
                .last()
                .map(|(name, _)| name.clone())
                .or(Some("layout/padding after matching ops".into()))
        }
        None => Some("gnu as failed".into()),
    }
}

struct ModuleReport {
    #[allow(dead_code)]
    module: &'static str,
    equal: usize,
    total: usize,
    diffs: Vec<String>,
    error: Option<String>,
}

fn compare_module(ga: &BeamGlobalAssembler, module: &'static str) -> ModuleReport {
    let Some(dump) = erts_dump(module) else {
        return ModuleReport {
            module,
            equal: 0,
            total: 0,
            diffs: Vec::new(),
            error: Some("no erl +JDdump".into()),
        };
    };
    let Some(path) = otp_beam(module) else {
        return ModuleReport {
            module,
            equal: 0,
            total: 0,
            diffs: Vec::new(),
            error: Some("no .beam in OTP lib".into()),
        };
    };
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            return ModuleReport {
                module,
                equal: 0,
                total: 0,
                diffs: Vec::new(),
                error: Some(format!("read {}: {error}", path.display())),
            };
        }
    };
    let beam = match arinsal_beam::parse(&bytes) {
        Ok(beam) => beam,
        Err(error) => {
            return ModuleReport {
                module,
                equal: 0,
                total: 0,
                diffs: Vec::new(),
                error: Some(format!("parse: {error:?}")),
            };
        }
    };
    let (code, spans) = match assemble(ga, &beam) {
        Ok(assembled) => assembled,
        Err(error) => {
            return ModuleReport {
                module,
                equal: 0,
                total: 0,
                diffs: Vec::new(),
                error: Some(format!("assemble: {error}")),
            };
        }
    };
    let dump_functions = dump_functions(&dump);
    // Same grouping as `jdump::dump_functions`: prologue ops belong to the next `i_func_info`.
    let mut by_function: Vec<(String, Vec<OpSpan>)> = Vec::new();
    let mut pending: Vec<OpSpan> = Vec::new();
    let mut current: Option<(String, Vec<OpSpan>)> = None;
    for span in spans {
        if span.name.starts_with("int_code_end") {
            if let Some(function) = current.take() {
                by_function.push(function);
            }
            break;
        }
        let prologue = span.name.starts_with("i_func_label")
            || span.name.starts_with("func_line")
            || span.name == "empty_func_line";
        if prologue {
            if current
                .as_ref()
                .is_some_and(|(_, ops)| ops.iter().any(|op| op.name.starts_with("i_func_info")))
            {
                by_function.push(current.take().unwrap());
            }
            pending.push(span);
            continue;
        }
        if span.name.starts_with("i_func_info") {
            if let Some(function) = current.take() {
                by_function.push(function);
            }
            let mut ops = std::mem::take(&mut pending);
            ops.push(span);
            let name = ops.last().map(|op| op.function.clone()).unwrap_or_default();
            current = Some((name, ops));
            continue;
        }
        match current.as_mut() {
            Some((_, ops)) => ops.push(span),
            None => pending.push(span),
        }
    }
    if let Some(function) = current.take() {
        by_function.push(function);
    }
    let total = dump_functions.len();
    let mut equal = 0;
    let mut diffs = Vec::new();
    for (index, dump_function) in dump_functions.iter().enumerate() {
        let ours = by_function
            .get(index)
            .map(|(_, ops)| ops.as_slice())
            .unwrap_or(&[]);
        if let Some(op) = first_differing_op(&dump_function.ops, ours, &code) {
            diffs.push(format!("{}: {op}", dump_function.name));
        } else {
            equal += 1;
        }
    }
    ModuleReport {
        module,
        equal,
        total,
        diffs,
        error: None,
    }
}

/// Boot functions byte-equal to erts on main; only ever raised.
const MIN_EQUAL_FUNCTIONS: usize = 1343;

#[test]
fn boot_modules_match_erts_dump_function_by_function() {
    let Some(_) = erts_dump("lists") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let (ga, _global) = global_assembler();
    let mut counts = Vec::new();
    let mut diffs = Vec::new();
    let mut equal = 0usize;
    for module in BOOT_MODULES {
        let report = compare_module(&ga, module);
        if let Some(error) = &report.error {
            diffs.push(format!("{module}: {error}"));
            counts.push(format!("{module}: error"));
            continue;
        }
        equal += report.equal;
        counts.push(format!("{}: {}/{}", module, report.equal, report.total));
        for diff in report.diffs {
            diffs.push(format!("{module} {diff}"));
        }
    }
    eprintln!("per-module equality (functions equal / total):");
    for line in &counts {
        eprintln!("  {line}");
    }
    // Ratchet while the port converges: every landing must keep at least this many boot
    // functions byte-equal to erts; raise it with each emitter fix until no function differs.
    if equal < MIN_EQUAL_FUNCTIONS {
        let mut unique: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
        for line in &diffs {
            let op = line.rsplit_once(": ").map_or(line.as_str(), |(_, op)| op);
            *unique.entry(op).or_insert(0) += 1;
        }
        eprintln!("unique first-differing ops:");
        for (op, count) in &unique {
            eprintln!("  {count} {op}");
        }
        eprintln!("first differing BEAM op per function:");
        for line in &diffs {
            eprintln!("  {line}");
        }
        panic!(
            "{}; unique first ops: {}; {} functions differ",
            counts.join("; "),
            unique
                .iter()
                .map(|(op, count)| format!("{count} {op}"))
                .collect::<Vec<_>>()
                .join(", "),
            diffs.len()
        );
    }
}
