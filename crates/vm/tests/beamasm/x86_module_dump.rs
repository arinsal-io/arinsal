//! Whole-module byte comparison of x86 BeamAsm output with erts 29.1.1 `erl +JDdump true`.
//!
//! Loads each boot module on this node through the real loader (`load_code` with the
//! transformation engine and the node's `beam_load_emit_op`, `x86_load_spans`) and compares
//! erts' dump function by function. Address-dependent bytes are normalised:
//!
//! * absolute immediates for **atoms** (tag `0x0b`: `mov`/`cmp` immediates and 8-byte `.db`
//!   MFA words; index bits vary, tag bits compared)
//! * absolute immediates for **literals/exports/BIF/NIF pointers** (`>= 1<<32`: `mov`
//!   immediates and `.dq`/`.quad`; the NIF stub keeps dummy pointers above `1<<47`)
//! * **rel32 to runtime symbols** (`call`/`jmp` with a numeric target; asmjit's 6-byte
//!   `REX call/jmp rel32`), `global::` fragment displacements, and rel32 to code labels
//!   not bound in the function (`L*`, `label_*`, MFA `foo/3`)
//! * `the_active_code_index` (`mov rdi, <addr>` / `mov edi, dword ptr [rdi]`)
//!
//! Local label rel32, alignment padding, and instruction selection are compared. Process
//! field displacements in the dump are rewritten with `erts_to_arinsal`.
//!
//! `erl +JDdump true` overwrites `<module>.asm` when `load_nif` emits a stub
//! (`beamasm_emit_call_nif`). A dump whose only function is `call_nif` is compared against
//! that stub, not the original `.beam`.

use arinsal_test_child::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use arinsal_beamasm::beam_asm_module::BeamModuleAssembler;
use arinsal_beamasm::common::args::ArgVal;
use arinsal_beamasm::jdump::{
    DumpComparison, DumpFunction, DumpMismatch, TEST_FUNCTION_POINTER, asmjit_align_nop_bytes,
    dump_functions, erts_boot_atom_names, erts_dump, erts_dump_boot_args, erts_to_arinsal,
    first_dump_mismatches, gnu_as, parse_align_directive,
};
use arinsal_term::{Term, global_atoms};

use crate::x86_load_spans::OpSpan;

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

/// `ops` with every instruction beyond erts (`common::beyond_erts`: token-checked updates,
/// threading sites, linear returns, token clears) mapped to the stock instruction erts emits
/// for the same generic operation or left out where erts emits none, and whether there was
/// one. A function holding one differs from erts by design: it is compared by operation
/// after this mapping, not by bytes (the token checks shift every label after them).
fn stock_ops(ops: &[OpSpan]) -> (Vec<OpSpan>, bool) {
    let mut beyond = false;
    let stock = ops
        .iter()
        .filter_map(
            |span| match crate::common::beyond_erts::stock_spelling(span.name) {
                None => Some(span.clone()),
                Some(erts) => {
                    beyond = true;
                    erts.map(|spelling| OpSpan {
                        name: (0..)
                            .map_while(arinsal_beamops::specific_op)
                            .map(|(name, _)| name)
                            .find(|name| *name == spelling)
                            .expect("a stock instruction"),
                        ..span.clone()
                    })
                }
            },
        )
        .collect();
    (stock, beyond)
}

/// stdlib/kernel modules beyond the boot set, dumped from the same `+JDdump` node.
const EXTRA_MODULES: &[&str] = &["compile", "gen_statem", "ets"];

/// The instructions whose adjacent operands erts moves with 16-byte loads and Arinsal word by
/// word (docs/runtime/jit-slot-pair-moves.md).
const WORD_MOVE_OPS: [&str; 10] = [
    "get_list_",
    "get_two_tuple_elements_",
    "i_lambda_trampoline_",
    "i_make_fun3_",
    "i_new_small_map_lit_",
    "is_nonempty_list_get_list_",
    "move_two_words_",
    "put_cons_",
    "put_tuple2_",
    "swap_",
];

/// Whether erts moves two slots at once in the function. The word moves leave other values in the
/// register cache, so the instructions after them differ too: such a function is compared by
/// operation, as the ones [`stock_ops`] maps. `instr_common::tests` compares the bytes of each of
/// these instructions, `jit_slot_pairs` their results.
fn has_pair_moves(ops: &[(String, Vec<String>)]) -> bool {
    ops.iter().any(|(name, lines)| {
        WORD_MOVE_OPS.iter().any(|op| name.starts_with(op))
            && lines
                .iter()
                .any(|line| line.starts_with("vmovups ") || line.starts_with("vpermilpd "))
    })
}

/// Whether the function has a `receive` with a timeout and no clauses. erts takes the receive lock
/// for it in a call of its own, which a wait here does without (docs/runtime/process-locks.md):
/// such a function is compared by operation, too. `instr_msg::tests` compares the other bytes of
/// the instruction.
fn has_unlocked_timeout(ops: &[(String, Vec<String>)]) -> bool {
    ops.iter()
        .any(|(name, _)| name.starts_with("wait_timeout_unlocked"))
}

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
            .output_polled()
            .ok()?;
        output
            .status
            .success()
            .then(|| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
    })
    .as_deref()
}

fn otp_beam(module: &str) -> Option<PathBuf> {
    // `erl +JDdump` of a preloaded module JITs the object `make_preload` baked into
    // `beam.smp` (`erts/preloaded/ebin`). `lib/erts-*/ebin` is a later debug_info
    // rebuild: `erl_prim_loader` Code/Type differ, so `is_ge` loses `hasUpperBound`
    // and `find_loop/8` is reported as `is_nil_fS` (the fail label's rel32 moves).
    const PRELOADED_EBIN: &str = "$HOME/dev/beam/ref/otp-29/erts/preloaded/ebin";
    let preloaded = Path::new(PRELOADED_EBIN).join(format!("{module}.beam"));
    if preloaded.is_file() {
        return Some(preloaded);
    }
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

fn atom_word(index: u32) -> u64 {
    Term::atom(arinsal_term::Atom(index)).word()
}

/// Interns the atoms of the `erl +JDdump true` process that produced [`erts_dump`] which this
/// node has not created, at erts' indices. `i_get_hash` embeds `atom_val` unmasked,
/// `erts_internal_hash` of an atom is `mix64` of the tagged word and `i_select_val` tables are
/// sorted by atom word, so the comparison needs erts' table: the node boots with the same boot
/// script ([`erts_dump_boot_args`]), which fixes the order of every boot atom, and its table
/// must equal erts' up to its length.
fn intern_erts_boot_atoms(_modules: &[&str]) {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(intern_erts_boot_atoms_once);
}

fn intern_erts_boot_atoms_once() {
    let names = erts_boot_atom_names().expect("`erl +JDdump true` atoms.bin");
    let table = global_atoms();
    let start = table.len();
    let differing = (0..start.min(names.len()))
        .filter(|&at| table.text(arinsal_term::Atom(at as u32)) != names[at].as_str())
        .collect::<Vec<_>>();
    if let Some(&first) = differing.first() {
        panic!(
            "{} of the node's {start} atoms differ from erts' booted with the same script; first at {first}: {:?} vs erts {:?}",
            differing.len(),
            table.text(arinsal_term::Atom(first as u32)),
            names[first]
        );
    }
    if start > names.len() {
        eprintln!(
            "erts boot-atom dump has {} names, table already {}",
            names.len(),
            start
        );
        return;
    }
    for (at, name) in names.iter().enumerate().skip(start) {
        let at = at as u32;
        match table.intern(name) {
            Ok(atom) if atom.0 == at => {}
            Ok(_) => {
                let placeholder = format!("\u{1}dump_gap_{at}");
                match table.intern(&placeholder) {
                    Ok(atom) if atom.0 == at => {}
                    Ok(atom) => {
                        eprintln!("erts atom index {at} for {name:?} interned as {}", atom.0);
                        return;
                    }
                    Err(error) => {
                        eprintln!("intern placeholder at {at}: {error:?}");
                        return;
                    }
                }
            }
            Err(error) => {
                eprintln!("intern {name:?} at {at}: {error:?}");
                return;
            }
        }
    }
    eprintln!(
        "interned erts boot atoms through index {} (table len {})",
        names.len() - 1,
        table.len()
    );
}

/// `+JDdump` of a NIF replacement stub (`beamasm_emit_call_nif`), not of the original module.
/// erts writes that stub to the same `<module>.asm` as the module, overwriting it.
fn dump_is_nif_stub(functions: &[DumpFunction]) -> bool {
    functions.len() == 1
        && functions[0]
            .ops
            .iter()
            .any(|(name, _)| name.starts_with("call_nif"))
}

/// Assembles the NIF stub erts dumped: `aligned_label`, `i_func_info`, `aligned_label`,
/// `i_breakpoint_trampoline`, `call_nif` (beam_jit_main.cpp:542-574 `beamasm_emit_call_nif`).
fn assemble_nif_stub(dump_function: &DumpFunction) -> Result<(Vec<u8>, Vec<OpSpan>), String> {
    let (module_name, rest) = dump_function
        .name
        .split_once(':')
        .ok_or_else(|| format!("nif stub MFA {}", dump_function.name))?;
    let (fun_name, arity) = rest
        .rsplit_once('/')
        .ok_or_else(|| format!("nif stub MFA {}", dump_function.name))?;
    let arity: u64 = arity
        .parse()
        .map_err(|_| format!("nif stub arity {}", dump_function.name))?;
    let table = global_atoms();
    let module = table
        .intern(module_name)
        .map_err(|error| format!("intern {module_name}: {error:?}"))?;
    let function = table
        .intern(fun_name)
        .map_err(|error| format!("intern {fun_name}: {error:?}"))?;
    let mut words = [TEST_FUNCTION_POINTER as u64; 3];
    if let Some((_, lines)) = dump_function
        .ops
        .iter()
        .find(|(name, _)| name.starts_with("call_nif"))
    {
        let parsed: Vec<u64> = lines
            .iter()
            .filter_map(|line| line.strip_prefix(".dq "))
            .filter_map(|hex| u64::from_str_radix(hex.trim_start_matches("0x"), 16).ok())
            .collect();
        if parsed.len() == 3 {
            words.copy_from_slice(&parsed);
        }
    }
    let mut ba =
        BeamModuleAssembler::with_fragment_addresses(3, arinsal_vm::erts_bga().bga.ptrs().to_vec());
    let mut spans = Vec::new();
    let mut push = |ba: &BeamModuleAssembler, name: &'static str, start: usize| {
        let end = ba.asm.a.bytes(arinsal_x64::buf::Section::Code).len();
        spans.push(OpSpan {
            function: dump_function.name.clone(),
            name,
            code: start..end,
            data: 0..0,
        });
    };
    let start = ba.asm.a.bytes(arinsal_x64::buf::Section::Code).len();
    ba.emit_aligned_label(ArgVal::label(1), ArgVal::word(8));
    push(&ba, "aligned_label_Lt", start);
    let start = ba.asm.a.bytes(arinsal_x64::buf::Section::Code).len();
    ba.emit_i_func_info(
        ArgVal::word(1),
        ArgVal::immed(atom_word(module.0)),
        ArgVal::immed(atom_word(function.0)),
        ArgVal::word(arity),
    );
    push(&ba, "i_func_info_IaaI", start);
    let start = ba.asm.a.bytes(arinsal_x64::buf::Section::Code).len();
    ba.emit_aligned_label(ArgVal::label(2), ArgVal::word(8));
    push(&ba, "aligned_label_Lt", start);
    let start = ba.asm.a.bytes(arinsal_x64::buf::Section::Code).len();
    ba.emit_i_breakpoint_trampoline();
    push(&ba, "i_breakpoint_trampoline", start);
    let start = ba.asm.a.bytes(arinsal_x64::buf::Section::Code).len();
    ba.emit_call_nif(
        ArgVal::word(words[0]).r#as(),
        ArgVal::word(words[1]).r#as(),
        ArgVal::word(words[2]).r#as(),
    );
    push(&ba, "call_nif_WWW", start);
    let code = ba.asm.a.bytes(arinsal_x64::buf::Section::Code).to_vec();
    Ok((code, spans))
}

/// The module loaded through the node's `load_code`: its text section and the code of each
/// instruction.
fn assemble(bytes: &[u8]) -> Result<(Vec<u8>, Vec<OpSpan>), String> {
    let mut loaded = crate::x86_load_spans::load(bytes)?;
    let code = loaded.code();
    Ok((code, std::mem::take(&mut loaded.spans)))
}

/// `i_loop_rec` of erts with the one intended difference (docs/runtime/receive-returns.md): erts
/// hands the shared fragment the address of the wait, here a branch after the call goes there.
/// Every byte of the function is still compared.
fn returning_loop_rec(lines: &[String]) -> Vec<String> {
    let mut lines = lines.to_vec();
    let address = lines
        .iter()
        .position(|line| line.starts_with("lea rsi, "))
        .expect("erts passes the address of the wait");
    let wait = lines.remove(address);
    let label = wait
        .rsplit_once('[')
        .and_then(|(_, label)| label.strip_suffix(']'))
        .expect("the label of the wait");
    let call = lines
        .iter()
        .position(|line| line.starts_with("call "))
        .expect("erts calls the shared fragment");
    lines.insert(call + 1, format!("jz {label}"));
    // The return address stays aligned: from the aligned entry, the shorter `lea` and `call`
    // take 13 bytes.
    lines.insert(call, asmjit_align_nop_bytes(3));
    lines
}

/// A local call after [`returning_loop_rec`], which is two bytes longer than erts' own: the
/// padding that aligns the return address, at `offset` of the code.
fn realigned_call(lines: &[String], offset: usize) -> Vec<String> {
    const CALL_LEN: usize = 5;
    let call = lines.iter().filter(|line| !line.starts_with(".db "));
    let nops = asmjit_align_nop_bytes((offset + CALL_LEN).next_multiple_of(4) - offset - CALL_LEN);
    std::iter::once(nops).chain(call.cloned()).collect()
}

fn function_dump_lines(ops: &[(String, Vec<String>)], starts: &[usize]) -> Vec<String> {
    let mut expected = Vec::new();
    let mut after_receive = false;
    for (index, (name, lines)) in ops.iter().enumerate() {
        let offset = starts.get(index).copied().unwrap_or(0);
        let intended;
        let lines = if name == "i_loop_rec_f" {
            after_receive = true;
            intended = returning_loop_rec(lines);
            &intended
        } else if after_receive && name == "i_call_f" {
            intended = realigned_call(lines, offset);
            &intended
        } else {
            lines
        };
        let mut leading = true;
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

struct FirstDiff {
    op: String,
    index: usize,
    offset: Option<usize>,
}

fn first_differing_op(dump_ops: &[(String, Vec<String>)], ours: &[OpSpan]) -> Option<FirstDiff> {
    let n = dump_ops.len().max(ours.len());
    for index in 0..n {
        match (dump_ops.get(index), ours.get(index)) {
            (Some((dump_op, _)), Some(span)) if dump_op.as_str() == span.name => {}
            (Some((dump_op, _)), Some(span)) => {
                return Some(FirstDiff {
                    op: format!("{dump_op} (Arinsal {})", span.name),
                    index,
                    offset: None,
                });
            }
            (Some((dump_op, _)), None) => {
                return Some(FirstDiff {
                    op: format!("{dump_op} (missing in Arinsal)"),
                    index,
                    offset: None,
                });
            }
            (None, Some(span)) => {
                return Some(FirstDiff {
                    op: format!("{} (extra in Arinsal)", span.name),
                    index,
                    offset: None,
                });
            }
            (None, None) => break,
        }
    }
    None
}

fn first_byte_difference(
    dump_ops: &[(String, Vec<String>)],
    ours: &[OpSpan],
    result: DumpMismatch,
) -> Option<FirstDiff> {
    match result {
        DumpMismatch::Match => None,
        DumpMismatch::Mismatch(offset) => {
            let at = ours.first().map_or(0, |span| span.code.start) + offset;
            for (index, (dump_op, span)) in dump_ops.iter().zip(ours).enumerate() {
                if at < span.code.end {
                    return Some(FirstDiff {
                        op: dump_op.0.clone(),
                        index,
                        offset: Some(offset),
                    });
                }
            }
            Some(FirstDiff {
                op: dump_ops
                    .last()
                    .map(|(name, _)| name.clone())
                    .unwrap_or_else(|| "layout/padding after matching ops".into()),
                index: dump_ops.len().saturating_sub(1),
                offset: Some(offset),
            })
        }
        DumpMismatch::AssemblyFailed => Some(FirstDiff {
            op: "gnu as failed".into(),
            index: 0,
            offset: None,
        }),
    }
}

/// First op whose dump-assembled size (GNU `as` of the prefix) differs from our span.
fn first_size_mismatch(
    dump_ops: &[(String, Vec<String>)],
    ours: &[OpSpan],
    code_offset: usize,
) -> Option<String> {
    let starts: Vec<usize> = ours.iter().map(|span| span.code.start).collect();
    let mut prefix: Vec<String> = Vec::new();
    if code_offset != 0 {
        prefix.push(format!(".fill {code_offset}, 1, 0"));
    }
    let mut dump_end = code_offset;
    let n = dump_ops.len().min(ours.len());
    for index in 0..n {
        let op_lines = function_dump_lines(&dump_ops[index..index + 1], &starts[index..index + 1]);
        prefix.extend(op_lines);
        let assembled = gnu_as(&prefix)?;
        let new_end = assembled.len();
        let dump_size = new_end.saturating_sub(dump_end);
        dump_end = new_end;
        let ours_size = ours[index].code.end.saturating_sub(ours[index].code.start);
        if dump_size != ours_size {
            return Some(format!(
                "{} dump={dump_size} ours={ours_size} (prev dump_end={})",
                dump_ops[index].0,
                dump_end - dump_size
            ));
        }
    }
    if dump_ops.len() != ours.len() {
        return Some(format!(
            "op count dump={} ours={}",
            dump_ops.len(),
            ours.len()
        ));
    }
    None
}

fn hex_window(bytes: &[u8], at: usize) -> String {
    let start = at.saturating_sub(8);
    let end = (at + 16).min(bytes.len());
    bytes[start..end]
        .iter()
        .enumerate()
        .map(|(i, b)| {
            if start + i == at {
                format!("[{b:02x}]")
            } else {
                format!("{b:02x}")
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

struct ModuleReport {
    #[allow(dead_code)]
    module: &'static str,
    /// Functions equal: byte-equal, or (the [`Self::linear`] and [`Self::pairs`] ones) equal by
    /// operation after [`stock_ops`].
    equal: usize,
    /// Of `equal`, the functions holding an instruction beyond erts.
    linear: usize,
    /// Of `equal`, the functions with a pair move of erts ([`has_pair_moves`]), equal by operation.
    pairs: usize,
    total: usize,
    diffs: Vec<String>,
    examples: Vec<String>,
    /// First-diffs whose dump still has `inc`/`dec qword ptr [r13+256]` (`Process.catches`).
    layout: usize,
    /// First-diffs with no CATCHES displacement in the dumped function.
    not_layout: usize,
    not_layout_diffs: Vec<String>,
    error: Option<String>,
}

fn dump_uses_erts_catches(ops: &[(String, Vec<String>)]) -> bool {
    ops.iter()
        .any(|(_, lines)| lines.iter().any(|line| line.contains("[r13+256]")))
}

fn compare_module(module: &'static str) -> ModuleReport {
    let fail = |error: String| ModuleReport {
        module,
        equal: 0,
        linear: 0,
        pairs: 0,
        total: 0,
        diffs: Vec::new(),
        examples: Vec::new(),
        layout: 0,
        not_layout: 0,
        not_layout_diffs: Vec::new(),
        error: Some(error),
    };
    let Some(dump) = erts_dump(module) else {
        return fail("no erl +JDdump".into());
    };
    let dump_functions = dump_functions(&dump);
    let (code, spans) = if dump_is_nif_stub(&dump_functions) {
        match assemble_nif_stub(&dump_functions[0]) {
            Ok(assembled) => assembled,
            Err(error) => return fail(format!("nif stub: {error}")),
        }
    } else {
        let Some(path) = otp_beam(module) else {
            return fail("no .beam in OTP lib".into());
        };
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => return fail(format!("read {}: {error}", path.display())),
        };
        match assemble(&bytes) {
            Ok(assembled) => assembled,
            Err(error) => return fail(format!("assemble: {error}")),
        }
    };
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
    let mut linear_functions = vec![false; by_function.len()];
    for ((_, ops), linear) in by_function.iter_mut().zip(&mut linear_functions) {
        let (stock, any) = stock_ops(ops);
        *ops = stock;
        *linear = any;
    }
    let is_linear = |index: usize| linear_functions.get(index).copied().unwrap_or(false);
    let spans_for = |index: usize| {
        by_function
            .get(index)
            .map(|(_, ops)| ops.as_slice())
            .unwrap_or(&[])
    };
    let mut differences: Vec<Option<FirstDiff>> = dump_functions
        .iter()
        .enumerate()
        .map(|(index, function)| first_differing_op(&function.ops, spans_for(index)))
        .collect();
    let comparable: Vec<_> = dump_functions
        .iter()
        .zip(&differences)
        .enumerate()
        .filter_map(|(index, (function, difference))| {
            if difference.is_some()
                || is_linear(index)
                || has_pair_moves(&function.ops)
                || has_unlocked_timeout(&function.ops)
            {
                return None;
            }
            let spans = spans_for(index);
            let starts: Vec<usize> = spans.iter().map(|span| span.code.start).collect();
            let start = starts.first().copied().unwrap_or(0);
            let end = spans.last().map_or(start, |span| span.code.end);
            Some((
                index,
                function_dump_lines(&function.ops, &starts),
                start..end,
            ))
        })
        .collect();
    let inputs: Vec<_> = comparable
        .iter()
        .map(|(_, lines, range)| DumpComparison {
            lines,
            ours: code.get(range.clone()).unwrap_or(&[]),
            unbound: &[],
            code_offset: range.start,
        })
        .collect();
    let byte_differences = first_dump_mismatches(&inputs);
    for ((index, _, _), result) in comparable.into_iter().zip(byte_differences) {
        differences[index] =
            first_byte_difference(&dump_functions[index].ops, spans_for(index), result);
    }
    let total = dump_functions.len();
    let mut equal = 0;
    let mut diffs = Vec::new();
    let mut examples: Vec<String> = Vec::new();
    let mut layout = 0;
    let mut not_layout = 0;
    let mut not_layout_diffs = Vec::new();
    let mut linear = 0;
    let mut pairs = 0;
    for (index, (dump_function, difference)) in dump_functions.iter().zip(differences).enumerate() {
        if difference.is_none() && is_linear(index) {
            linear += 1;
        } else if difference.is_none() && has_pair_moves(&dump_function.ops) {
            pairs += 1;
        }
        if let Some(diff) = difference {
            let ours = spans_for(index);
            if dump_uses_erts_catches(&dump_function.ops) {
                layout += 1;
            } else {
                not_layout += 1;
                not_layout_diffs.push(format!("{}: {}", dump_function.name, diff.op));
            }
            diffs.push(format!("{}: {}", dump_function.name, diff.op));
            let already = examples
                .iter()
                .any(|example| example.contains(&format!("dump {}: ", diff.op)));
            if !already && examples.len() < 60 {
                let dump_op = dump_function.ops.get(diff.index);
                let prev = diff
                    .index
                    .checked_sub(1)
                    .and_then(|i| dump_function.ops.get(i));
                let span = ours.get(diff.index);
                let start = ours.first().map_or(0, |s| s.code.start);
                let end = ours.last().map_or(start, |s| s.code.end);
                let ours_fn = code.get(start..end).unwrap_or(&[]);
                let span_hex = span
                    .map(|s| {
                        code.get(s.code.start..s.code.end)
                            .unwrap_or(&[])
                            .iter()
                            .map(|b| format!("{b:02x}"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                let window = diff
                    .offset
                    .map(|off| hex_window(ours_fn, off))
                    .unwrap_or_default();
                let size_op = first_size_mismatch(&dump_function.ops, ours, start)
                    .unwrap_or_else(|| "sizes match".into());
                examples.push(format!(
                    "{module} {} @{} off={:?} size_op={size_op}\n  prev {}: {:?}\n  dump {}: {:?}\n  ours span: {span_hex}\n  window: {window}",
                    dump_function.name,
                    diff.index,
                    diff.offset,
                    prev.map(|(n, _)| n.as_str()).unwrap_or("-"),
                    prev.map(|(_, l)| l.clone()).unwrap_or_default(),
                    dump_op.map(|(n, _)| n.as_str()).unwrap_or("-"),
                    dump_op.map(|(_, l)| l.clone()).unwrap_or_default(),
                ));
            }
        } else {
            equal += 1;
        }
    }
    ModuleReport {
        module,
        equal,
        linear,
        pairs,
        total,
        diffs,
        examples,
        layout,
        not_layout,
        not_layout_diffs,
        error: None,
    }
}

/// Boot functions byte-equal to erts on main; only ever raised.
const MIN_EQUAL_FUNCTIONS: usize = 1658;

#[test]
fn boot_modules_match_erts_dump_function_by_function() {
    // `erl` runs before this process's node starts: the node ignores SIGCHLD as erts does.
    let Some(_) = erts_dump("lists") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    otp_root();
    let boot = erts_dump_boot_args().expect("`erl +JDdump true` boot script");
    let _node = crate::common::node_booted_with(&boot);
    intern_erts_boot_atoms(&[]);
    let mut counts = Vec::new();
    let mut diffs = Vec::new();
    let mut examples = Vec::new();
    let mut equal = 0usize;
    let mut total = 0usize;
    let mut layout = 0usize;
    let mut not_layout = 0usize;
    let mut not_layout_diffs = Vec::new();
    for module in BOOT_MODULES {
        let report = compare_module(module);
        if let Some(error) = &report.error {
            diffs.push(format!("{module}: {error}"));
            counts.push(format!("{module}: error"));
            continue;
        }
        equal += report.equal;
        total += report.total;
        layout += report.layout;
        not_layout += report.not_layout;
        for diff in report.not_layout_diffs {
            not_layout_diffs.push(format!("{module} {diff}"));
        }
        counts.push(format!(
            "{}: {}/{} ({} linear, {} with pair moves)",
            module, report.equal, report.total, report.linear, report.pairs
        ));
        examples.extend(report.examples);
        for diff in report.diffs {
            diffs.push(format!("{module} {diff}"));
        }
    }
    let mut unique: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for line in &diffs {
        let op = line.rsplit_once(": ").map_or(line.as_str(), |(_, op)| op);
        *unique.entry(op).or_insert(0) += 1;
    }
    eprintln!("per-module equality (functions equal / total):");
    for line in &counts {
        eprintln!("  {line}");
    }
    eprintln!(
        "equal={equal}/{total}; layout(CATCHES 256)={layout}; not_layout={not_layout}; unique first-differing ops:"
    );
    for (op, count) in &unique {
        eprintln!("  {count} {op}");
    }
    let mut report = String::new();
    report.push_str(&format!(
        "equal={equal}/{total}\nlayout(CATCHES 256)={layout}\nnot_layout={not_layout}\n"
    ));
    for line in &counts {
        report.push_str(line);
        report.push('\n');
    }
    report.push_str("not_layout functions:\n");
    for line in &not_layout_diffs {
        report.push_str(line);
        report.push('\n');
    }
    report.push_str("unique first-differing ops:\n");
    for (op, count) in &unique {
        report.push_str(&format!("  {count} {op}\n"));
    }
    report.push_str("first-differing functions:\n");
    for line in &diffs {
        report.push_str(line);
        report.push('\n');
    }
    report.push_str("unique size-mismatch ops:\n");
    let mut size_counts: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for example in &examples {
        if let Some(size_op) = example
            .lines()
            .next()
            .and_then(|line| line.split("size_op=").nth(1))
        {
            let key = size_op.split(' ').next().unwrap_or(size_op).to_owned();
            *size_counts.entry(key).or_insert(0) += 1;
        }
    }
    for (op, count) in &size_counts {
        report.push_str(&format!("  {count} {op}\n"));
    }
    report.push_str("examples:\n");
    let mut seen_ops = std::collections::BTreeSet::new();
    let mut seen_size = std::collections::BTreeSet::new();
    for example in &examples {
        let op = example
            .lines()
            .find_map(|line| line.strip_prefix("  dump "))
            .and_then(|line| line.split(':').next())
            .unwrap_or("");
        let size_op = example
            .lines()
            .next()
            .and_then(|line| line.split("size_op=").nth(1))
            .and_then(|s| s.split(' ').next())
            .unwrap_or("");
        if !seen_ops.insert(op.to_owned()) && !seen_size.insert(size_op.to_owned()) {
            continue;
        }
        report.push_str(example);
        report.push_str("\n\n");
    }
    let dump_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tmp");
    drop(std::fs::create_dir_all(&dump_dir));
    drop(std::fs::write(dump_dir.join("dump_diff_ops.txt"), &report));
    // Ratchet while the port converges: every landing must keep at least this many boot
    // functions byte-equal to erts; raise it with each emitter fix until no function differs.
    if !diffs.is_empty() || equal < MIN_EQUAL_FUNCTIONS {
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

#[test]
fn extra_stdlib_modules_match_erts_dump_function_by_function() {
    // `erl` runs before this process's node starts: the node ignores SIGCHLD as erts does.
    erts_dump("compile").expect("OTP 29 must dump the compile module");
    otp_root();
    let boot = erts_dump_boot_args().expect("`erl +JDdump true` boot script");
    let _node = crate::common::node_booted_with(&boot);
    {
        let t = global_atoms();
        let text = (0..t.len())
            .map(|i| t.text(arinsal_term::Atom(i as u32)).to_owned() + "\n")
            .collect::<String>();
        std::fs::write(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../tmp/node_atoms.txt"),
            text,
        )
        .unwrap();
    }
    intern_erts_boot_atoms(&[]);
    let mut counts = Vec::new();
    let mut equal = 0usize;
    let mut total = 0usize;
    let mut diffs = Vec::new();
    let mut examples = Vec::new();
    for module in EXTRA_MODULES {
        let report = compare_module(module);
        if let Some(error) = &report.error {
            diffs.push(format!("{module}: {error}"));
            counts.push(format!("{module}: error ({error})"));
            continue;
        }
        equal += report.equal;
        total += report.total;
        counts.push(format!(
            "{}: {}/{} ({} linear, {} with pair moves)",
            module, report.equal, report.total, report.linear, report.pairs
        ));
        for diff in report.diffs {
            diffs.push(format!("{module} {diff}"));
        }
        examples.extend(report.examples);
    }
    eprintln!("extra-module equality (functions equal / total):");
    for line in &counts {
        eprintln!("  {line}");
    }
    eprintln!(
        "extra equal={equal}/{total}; {} functions differ",
        diffs.len()
    );
    let dump_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tmp");
    drop(std::fs::create_dir_all(&dump_dir));
    let mut report = format!("extra equal={equal}/{total}\n");
    for line in &counts {
        report.push_str(line);
        report.push('\n');
    }
    for line in &diffs {
        report.push_str(line);
        report.push('\n');
    }
    drop(std::fs::write(
        dump_dir.join("dump_diff_extra.txt"),
        &report,
    ));
    assert!(diffs.is_empty(), "{report}\n{}", examples.join("\n"));
}
