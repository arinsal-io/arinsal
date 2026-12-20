//! Tests of the x86 code generation of erts/emulator/beam/jit/x86/beam_asm_module.cpp and
//! jit/beam_jit_common.cpp (`codegen`, `getCode`, `patch*`) and of beam_asm_global.cpp's
//! global code, emitted directly into the assemblers and byte-compared with erts' own code
//! (`erl +JDdump true`), OTP-29.1.1. Modules loaded through the real `load_code` are compared
//! in arinsal_vm's `beamasm` tests (`x86_codegen_load`, `x86_module_dump`).

use std::ops::Range;

use arinsal_term::Term;
use similar_asserts::assert_eq;

use super::beam_asm_global::{BeamGlobalAssembler, GLOBAL_LABELS};
use super::beam_asm_module::{BeamCodeHeader, BeamModuleAssembler, Patch};
use super::jdump::{
    TEST_FUNCTION_POINTER, erts_dump_of, erts_to_arinsal, full_dump_blocks, gnu_as,
    matches_with_global_jumps, matches_with_global_jumps_at, module_code_lines,
};
use crate::common::args::ArgLabel;
use crate::common::args::ArgVal;

fn atom_word(name: &str) -> u64 {
    Term::atom(arinsal_term::global_atoms().intern(name).unwrap()).word()
}

/// The global code as erts emits it, with every fragment not ported yet bound to `ud2`, so
/// that the labels the ported fragments jump to resolve. None of them is reached here.
fn global_assembler() -> (BeamGlobalAssembler, arinsal_x64::exec::CodeMemory) {
    crate::init_test_runtime();
    let mut ga =
        BeamGlobalAssembler::new(crate::common::process_offsets::ProcessOffsets::ERTS_X86_64);
    for label in GLOBAL_LABELS {
        let l = ga.label(label);
        if ga.asm.a.label_location(l).is_none() {
            ga.asm.align_code(8);
            ga.asm.bind(l);
            ga.asm.emit(|e| e.ud2());
        }
    }
    let memory = ga.codegen();
    (ga, memory)
}

fn global_assembler_code() -> (
    Vec<u8>,
    Vec<(super::beam_asm_global::GlobalLabels, Range<usize>)>,
) {
    let mut ga =
        BeamGlobalAssembler::new(crate::common::process_offsets::ProcessOffsets::ERTS_X86_64);
    for label in GLOBAL_LABELS {
        let label_id = ga.label(label);
        if ga.asm.a.label_location(label_id).is_none() {
            ga.asm.align_code(8);
            ga.asm.bind(label_id);
            ga.asm.emit(|e| e.ud2());
        }
    }
    let ranges = ga.ranges();
    let code = std::mem::take(&mut ga.asm.a).finish().unwrap().code;
    (code, ranges)
}

fn global_dump_fragment(dump: &str, name: &str) -> Option<Vec<String>> {
    let label = format!("global::{name}:");
    let lines = dump.lines().collect::<Vec<_>>();
    let start = lines.iter().position(|line| line.trim() == label)?;
    let end = lines[start + 1..]
        .iter()
        .position(|line| line.trim().starts_with("global::"))
        .map_or(lines.len(), |offset| start + 1 + offset);
    Some(
        lines[start + 1..end]
            .iter()
            .map(|line| line.trim().to_owned())
            .collect(),
    )
}

#[test]
fn trace_emitters_match_erts_boot_dump() {
    let Some(erts) = super::jdump::erts_dump("erts_beamasm") else {
        eprintln!("skipping: no erl +JDdump");
        return;
    };
    let Some(gen_server) = super::jdump::erts_dump("gen_server") else {
        eprintln!("skipping: no gen_server +JDdump");
        return;
    };
    let (ga, _global) = global_assembler();
    type Emit = fn(&mut BeamModuleAssembler);
    for (dump, op, emit) in [
        (
            &erts,
            "return_trace",
            BeamModuleAssembler::emit_return_trace as Emit,
        ),
        (
            &erts,
            "i_call_trace_return",
            BeamModuleAssembler::emit_i_call_trace_return as Emit,
        ),
        (
            &erts,
            "i_return_to_trace",
            BeamModuleAssembler::emit_i_return_to_trace as Emit,
        ),
        (
            &gen_server,
            "i_hibernate",
            BeamModuleAssembler::emit_i_hibernate as Emit,
        ),
    ] {
        let blocks = full_dump_blocks(dump);
        let reference = blocks
            .iter()
            .find(|(name, _)| name == op)
            .unwrap_or_else(|| panic!("erts dump did not contain {op}"));
        let mut module = BeamModuleAssembler::new_module(&ga, 2, 0);
        let start = module.asm.a.bytes(arinsal_x64::buf::Section::Code).len();
        emit(&mut module);
        let code = module.asm.a.bytes(arinsal_x64::buf::Section::Code);
        let expected = module_code_lines(&reference.1, op, start);
        assert_eq!(
            matches_with_global_jumps_at(&expected, &code[start..], &[], start),
            Some(true),
            "{op}: expected={expected:?}; actual={:02x?}",
            &code[start..],
        );
    }
}

#[test]
fn bif_entry_emitters_match_erts_dump() {
    crate::init_test_runtime();
    let Some(dump) = super::jdump::erts_dump("atomics") else {
        eprintln!("skipping: no atomics +JDdump");
        return;
    };
    let blocks = full_dump_blocks(&dump);
    let reference = blocks
        .iter()
        .find(|(name, _)| name == "call_bif_mfa_aaI")
        .expect("erts atomics dump has no call_bif_mfa");
    let (ga, _global) = global_assembler();
    let module_atom = ArgVal::immed(atom_word("atomics"));
    let function_atom = ArgVal::immed(atom_word("put"));
    for use_mfa in [false, true] {
        let mut module = BeamModuleAssembler::new_module(&ga, 3, 1);
        module.emit_i_func_label(ArgVal::label(1));
        module.emit_i_func_info(ArgVal::word(1), module_atom, function_atom, ArgVal::word(3));
        module.emit_aligned_label(ArgVal::label(2), ArgVal::word(4));
        let start = module.asm.a.bytes(arinsal_x64::buf::Section::Code).len();
        if use_mfa {
            module.emit_call_bif_mfa(
                module_atom.r#as(),
                function_atom.r#as(),
                ArgVal::word(3).r#as(),
            );
        } else {
            module.emit_call_bif(ArgVal::word(TEST_FUNCTION_POINTER as u64).r#as());
        }
        let code = module.asm.a.bytes(arinsal_x64::buf::Section::Code);
        let mut expected = module_code_lines(&reference.1, &reference.0, start);
        if use_mfa {
            // `bif_table[erts_active_export_entry(atomics, put, 3)->bif_number].f`.
            let atom = |word: ArgVal| Term::from_immed_word(word.val).unwrap().as_atom().unwrap();
            let export = arinsal_beamops::erts_active_export_entry((
                atom(module_atom),
                atom(function_atom),
                3,
            ))
            .unwrap();
            let func = arinsal_beamops::bif_table[export.bif_number() as usize].f as usize;
            for line in &mut expected {
                if let Some(op) = line.strip_suffix(&format!(", {TEST_FUNCTION_POINTER}")) {
                    *line = format!("{op}, {func}");
                }
            }
        }
        assert_eq!(
            matches_with_global_jumps_at(&expected, &code[start..], &[], start),
            Some(true),
            "{}: expected={expected:?}; actual={:02x?}",
            reference.0,
            &code[start..],
        );
    }
}

#[test]
fn call_nif_emitter_matches_erts_dump() {
    let Some(dump) = super::jdump::erts_dump("prim_file") else {
        eprintln!("skipping: no prim_file +JDdump");
        return;
    };
    let blocks = full_dump_blocks(&dump);
    let reference = blocks
        .iter()
        .find(|(name, _)| name == "call_nif_WWW")
        .expect("erts prim_file dump has no call_nif");
    let words = reference
        .1
        .iter()
        .filter_map(|line| line.strip_prefix(".dq "))
        .map(|word| u64::from_str_radix(word.trim_start_matches("0x"), 16).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(words.len(), 3, "{reference:?}");
    let (ga, _global) = global_assembler();
    let yield_helper = ga
        .asm
        .get_code(ga.label(super::beam_asm_global::GlobalLabels::CallNifYieldHelper))
        .unwrap();
    let mut module = BeamModuleAssembler::new_module(&ga, 2, 1);
    // `call_nif` addresses its function's `current_label` (instr_bif.cpp:1089).
    module.emit_label(ArgVal::label(1));
    let start = module.asm.a.bytes(arinsal_x64::buf::Section::Code).len();
    module.emit_call_nif(
        ArgVal::word(words[0]).r#as(),
        ArgVal::word(words[1]).r#as(),
        ArgVal::word(words[2]).r#as(),
    );
    let code = module.asm.a.bytes(arinsal_x64::buf::Section::Code);
    let mut expected = module_code_lines(&reference.1, &reference.0, start);
    for line in &mut expected {
        if line == &format!("mov r9, {TEST_FUNCTION_POINTER}") {
            *line = format!("mov r9, {yield_helper}");
        }
    }
    assert_eq!(
        matches_with_global_jumps_at(&expected, &code[start..], &[], start),
        Some(true),
        "{}: expected={expected:?}; actual={:02x?}",
        reference.0,
        &code[start..],
    );
}

#[test]
fn call_nif_global_fragments_match_erts_dump() {
    use super::beam_asm_global::GlobalLabels;

    let Some(dump) = super::jdump::erts_dump("beam_asm_global") else {
        eprintln!("skipping: no beam_asm_global +JDdump");
        return;
    };
    let (code, ranges) = global_assembler_code();
    for (label, name) in [
        (GlobalLabels::CallNifEarly, "call_nif_early"),
        (GlobalLabels::CallNifShared, "call_nif_shared"),
        (GlobalLabels::DispatchNif, "dispatch_nif"),
        (GlobalLabels::CallNifYieldHelper, "call_nif_yield_helper"),
    ] {
        let expected = global_dump_fragment(&dump, name)
            .unwrap_or_else(|| panic!("erts dump has no global::{name}"));
        let mut expected = expected
            .into_iter()
            .filter(|line| !line.starts_with("global::"))
            .map(|line| erts_to_arinsal(&line))
            .collect::<Vec<_>>();
        if expected.last().is_some_and(|line| line == "align 8") {
            expected.pop();
        }
        let layout = expected
            .iter()
            .map(|line| {
                if let Some((op, _)) = line.split_once(" global::") {
                    match op {
                        "jmp" => ".byte 0xe9, 0, 0, 0, 0".to_owned(),
                        "short jmp" => ".byte 0xeb, 0".to_owned(),
                        _ => panic!("unexpected global branch: {line}"),
                    }
                } else if let Some(target) = line.strip_prefix("call ")
                    && target.parse::<u64>().is_ok()
                {
                    ".byte 0x40, 0xe8, 0, 0, 0, 0".to_owned()
                } else {
                    line.clone()
                }
            })
            .collect::<Vec<_>>();
        let body_len = gnu_as(&layout)
            .unwrap_or_else(|| panic!("GNU as could not size global::{name}"))
            .len();
        let range = ranges
            .iter()
            .find(|(found, _)| *found == label)
            .map(|(_, range)| range.clone())
            .unwrap_or_else(|| panic!("Arinsal has no {label:?} fragment"));
        assert_eq!(
            matches_with_global_jumps(&expected, &code[range.start..range.start + body_len], &[],),
            Some(true),
            "global::{name}: expected={expected:?}; actual={:02x?}",
            &code[range.start..range.start + body_len],
        );
    }
}

/// The patch sites of a module after codegen: an import, a literal, a string and a fun entry
/// loaded into X registers by `mov_arg`, patched through the writable view the way
/// `beam_load_finish_emit` / `beam_load_finalize_code` do, then read back by running the code.
#[test]
fn patches_reach_the_generated_code() {
    crate::init_test_runtime();
    let (ga, _global) = global_assembler();
    let (module, function) = (atom_word("x86_first"), atom_word("loaded"));
    let mut file = arinsal_beam::BeamFile::default();
    let first = arinsal_beam::beamfile_add_literal(&mut file, Term::NIL, false);
    let second = arinsal_beam::beamfile_add_literal(&mut file, Term::NIL, false);
    file.lambdas.alloc(
        2,
        arinsal_beam::BeamFileLambdaEntry {
            index: 0,
            old_uniq: 0,
            function: Term::from_immed_word(function).unwrap(),
            num_free: 0,
            arity: 0,
            label: 2,
        },
    );
    let closure = &mut file.lambdas.entries_mut()[1];
    closure.index = 1;
    closure.num_free = 1;
    closure.arity = 1;
    let file = crate::common::raw::TestBeamFile::from_file(file);
    let mut m =
        BeamModuleAssembler::new_module_with_logger(&ga, 3, 1, None, file.beam_file_ref(), None);
    assert_eq!(
        m.lambda_trampoline(0),
        m.resolve_beam_label(ArgLabel::new(2))
    );
    assert!(m.lambda_trampoline(1) != m.resolve_beam_label(ArgLabel::new(2)));
    m.emit_i_func_label(ArgVal::label(1));
    m.emit_i_func_info(
        ArgVal::word(1),
        ArgVal::immed(module),
        ArgVal::immed(function),
        ArgVal::word(0),
    );
    m.emit_aligned_label(ArgVal::label(2), ArgVal::word(4));
    m.emit_on_load();
    m.emit_i_breakpoint_trampoline();
    m.emit_i_test_yield();
    {
        for (x, arg) in [
            ArgVal::export(3),
            ArgVal::literal(first),
            ArgVal::byte_ptr(5),
            ArgVal::fun_entry(0),
            ArgVal::literal(second),
        ]
        .into_iter()
        .enumerate()
        {
            m.mov_arg_to_reg(super::beam_asm::register::ARG1, arg);
            m.mov_arg_from_reg(ArgVal::xreg(x as u32), super::beam_asm::register::ARG1);
        }
    }
    m.emit_return();
    m.emit_int_code_end();

    let (mut memory, code_hdr) = m.codegen(&BeamCodeHeader::default());
    let rw = memory.writable(0, memory.capacity()).unwrap();
    m.patch_import(rw, 3, 0x1000);
    m.patch_literal(rw, first, 0x2002);
    m.patch_literal(rw, second, 0x2222);
    m.patch_strings(rw, 0x3000);
    m.patch_lambda(rw, 0, 0x4000);

    // `on_load` is the `ErtsCodeInfo` in front of the entry, also the first function.
    let entry = m.get_code(2).unwrap();
    assert_eq!(m.get_on_load(), Some(m.get_code(1).unwrap()));
    assert_eq!(
        m.get_on_load(),
        Some(entry - core::mem::size_of::<crate::common::beam_asm_h::ErtsCodeInfo>())
    );
    assert!(code_hdr < m.get_code(1).unwrap());

    let read = |patch: &Patch| {
        let offset = m.asm.label_offset_from_base(patch.at).unwrap() + patch.ptr_offs;
        let mut bytes = [0; 8];
        memory.read(offset, &mut bytes).unwrap();
        u64::from_le_bytes(bytes)
    };
    assert_eq!(
        [
            read(&m.imports[&3][0]),
            read(&m.literals[&first][0]),
            read(&m.strings[0]),
            read(&m.lambdas[&0].patches[0]),
            read(&m.literals[&second][0]),
        ],
        [0x1000, 0x2002, 0x3005, 0x4000, 0x2222]
    );
}

/// erts' dump lines of `block` as GNU `as` input: the rel32 of every call and jump to a
/// dispatch-table thunk (layout dependent) as zero, `entry` as the local label `entry`.
fn as_text(block: &[&str], entry: &str) -> Vec<String> {
    block
        .iter()
        .filter(|l| !l.starts_with('#'))
        .map(|l| {
            let l = l.trim();
            if l.starts_with("call L") {
                ".byte 0xe8, 0, 0, 0, 0".to_string()
            } else if l.starts_with("long jle L") {
                ".byte 0x0f, 0x8e, 0, 0, 0, 0".to_string()
            } else if l.starts_with("jl L") {
                ".byte 0x0f, 0x8c, 0, 0, 0, 0".to_string()
            } else if let Some(alignment) = l.strip_prefix("align ") {
                format!(".balign {alignment}")
            } else if l.starts_with("short jmp ") {
                l.replace("short jmp", "jmp")
            } else {
                l.replace(".db ", ".byte ")
                    .replace(&format!("qword ptr [{entry}+"), "[rip+entry+")
                    .replace(&format!("{entry}:"), "entry:")
            }
        })
        .collect()
}

/// The MFA words of an `i_func_info` block: the third `.db` line, after the breakpoint flag
/// and `gen_bp`.
fn block_mfa(block: &[&str]) -> [u64; 3] {
    let mfa_line = block
        .iter()
        .filter(|l| l.starts_with(".db "))
        .nth(2)
        .unwrap();
    let mfa: Vec<u8> = mfa_line[4..]
        .split(", ")
        .map(|b| u8::from_str_radix(b.trim_start_matches("0x"), 16).unwrap())
        .collect();
    let word = |i: usize| u64::from_le_bytes(mfa[i * 8..i * 8 + 8].try_into().unwrap());
    [word(0), word(1), word(2)]
}

/// `i_func_label`, `func_line`, `i_func_info`, `aligned_label`, `i_breakpoint_trampoline` and
/// `i_test_yield` of function label 1 (entry label 2) with `mfa`, as the loader emits them.
fn emit_prologue(m: &mut BeamModuleAssembler, mfa: [u64; 3]) {
    m.emit_i_func_label(ArgVal::label(1));
    m.emit_func_line(ArgVal::word(0));
    m.emit_i_func_info(
        ArgVal::word(1),
        ArgVal::immed(mfa[0]),
        ArgVal::immed(mfa[1]),
        ArgVal::word(mfa[2]),
    );
    m.emit_aligned_label(ArgVal::label(2), ArgVal::word(4));
    m.emit_i_breakpoint_trampoline();
    m.emit_i_test_yield();
}

/// Zeroes the thunk rel32s of a prologue from [`emit_prologue`]: `call i_func_info_shared` at
/// 0, `call i_breakpoint_trampoline_shared` after the short jump and its pad at the entry
/// (40), `jle i_test_yield_shared` after `lea` and `dec`.
fn zero_prologue_rel32(code: &mut [u8]) {
    for (opcode_at, width) in [(0, 1), (40 + 3, 1), (40 + 8 + 7 + 3, 2)] {
        code[opcode_at + width..opcode_at + width + 4].fill(0);
    }
}

/// erts' function prologues in its own dump of `lists` (`erl +JDdump true`): `i_func_label`,
/// `func_line`, `i_func_info`, `aligned_label`, `i_breakpoint_trampoline` and `i_test_yield`,
/// byte for byte. The rel32 of the calls and jump to the module's dispatch-table thunks is
/// layout dependent and compared as zero on both sides.
#[test]
fn function_prologues_match_erts_dump() {
    use super::jdump::erts_dump;
    let Some(dump) = erts_dump("lists") else {
        eprintln!("skipping: no erl +JDdump");
        return;
    };
    let (ga, _global) = global_assembler();
    let lines: Vec<&str> = dump.lines().collect();
    let expected_ops = [
        "# i_func_label_L",
        "# func_line_I",
        "# i_func_info_IaaI",
        "# aligned_label_Lt",
        "# i_breakpoint_trampoline",
        "# i_test_yield",
    ];
    let mut compared = 0;
    for (start, _) in lines
        .iter()
        .enumerate()
        .filter(|(_, l)| **l == "# i_func_label_L")
    {
        // The block runs to the `align 4` that ends `i_test_yield`.
        let Some(len) = lines[start..].iter().position(|l| *l == "    align 4") else {
            continue;
        };
        let Some(end) = lines[start + len + 1..]
            .iter()
            .position(|l| *l == "    align 4")
            .map(|i| start + len + 1 + i + 1)
        else {
            continue;
        };
        let block = &lines[start..end];
        let ops: Vec<&str> = block
            .iter()
            .copied()
            .filter(|l| l.starts_with("# ") && !l.contains(':'))
            .collect();
        // A `nop` of `flush_last_error` depends on the previous function's last instruction.
        if ops != expected_ops || block[1] == "    nop" {
            continue;
        }
        let mfa = block_mfa(block);
        let entry = block
            .iter()
            .find(|l| l.ends_with(':') && l.contains('/'))
            .unwrap()
            .trim_end_matches(':');

        let text = as_text(block, entry);
        let Some(theirs) = gnu_as(&text) else {
            eprintln!("skipping: no binutils");
            return;
        };

        let mut m = BeamModuleAssembler::new_module(&ga, 3, 1);
        let at = m.asm.a.offset();
        emit_prologue(&mut m, mfa);
        let mut ours = m.asm.a.bytes(arinsal_x64::buf::Section::Code)[at..].to_vec();
        zero_prologue_rel32(&mut ours);
        assert_eq!(ours, theirs, "{block:#?}");
        compared += 1;
    }
    assert!(compared >= 20, "only {compared} prologues compared");
}

/// erts' `int_code_end` in its dump of `lists`: `emit_nyi("int_code_end")` (enter the
/// runtime, the message address in `ARG1`, the `REX call` of `i_emit_nyi`), then the
/// dispatch-table thunks.
#[test]
fn int_code_end_matches_erts_dump() {
    use super::jdump::{erts_dump, erts_to_arinsal};
    let Some(dump) = erts_dump("lists") else {
        eprintln!("skipping: no erl +JDdump");
        return;
    };
    let lines: Vec<&str> = dump.lines().collect();
    let start = lines.iter().position(|l| *l == "# int_code_end").unwrap();
    // `Lnnn:` (code_end), the runtime entry, `mov rdi, msg`, `call i_emit_nyi`.
    let runtime: Vec<String> = lines[start + 2..start + 5]
        .iter()
        .map(|l| erts_to_arinsal(l.trim()))
        .collect();
    assert!(lines[start + 5].trim().starts_with("mov rdi, "));
    assert!(lines[start + 6].trim().starts_with("call "));
    let Some(theirs) = gnu_as(&runtime) else {
        eprintln!("skipping: no binutils");
        return;
    };
    let mut m = BeamModuleAssembler::with_fragment_addresses(1, Vec::new());
    m.emit_int_code_end();
    let ours = m.asm.a.bytes(arinsal_x64::buf::Section::Code).to_vec();
    assert_eq!(&ours[..theirs.len()], &theirs[..]);
    let rest = &ours[theirs.len()..];
    // `mov rdi, imm64` (the message is a static C string), then `REX call rel32`.
    assert_eq!(&rest[..2], &[0x48, 0xbf]);
    let msg = u64::from_le_bytes(rest[2..10].try_into().unwrap());
    assert_eq!(msg != 0, true);
    assert_eq!(&rest[10..12], &[0x40, 0xe8]);
    assert_eq!(rest.len(), 16);
}

#[test]
fn nyi_instruction_emitters_match_erts_emit_nyi() {
    use super::jdump::{erts_dump, erts_to_arinsal};
    let Some(dump) = erts_dump("lists") else {
        eprintln!("skipping: no erl +JDdump");
        return;
    };
    let lines: Vec<&str> = dump.lines().collect();
    let start = lines
        .iter()
        .position(|line| *line == "# int_code_end")
        .unwrap();
    let runtime: Vec<String> = lines[start + 2..start + 5]
        .iter()
        .map(|line| erts_to_arinsal(line.trim()))
        .collect();
    let Some(reference_prefix) = gnu_as(&runtime) else {
        eprintln!("skipping: no binutils");
        return;
    };

    type Emit = fn(&mut BeamModuleAssembler);
    for (name, emit) in [
        (
            "call_error_handler",
            BeamModuleAssembler::emit_call_error_handler as Emit,
        ),
        (
            "i_debug_breakpoint",
            BeamModuleAssembler::emit_i_debug_breakpoint as Emit,
        ),
        (
            "i_generic_breakpoint",
            BeamModuleAssembler::emit_i_generic_breakpoint as Emit,
        ),
        ("trace_jump_W", |module: &mut BeamModuleAssembler| {
            module.emit_trace_jump(ArgVal::word(0))
        }),
    ] {
        // These four erts emitters delegate to the same emit_nyi() body as int_code_end;
        // only the diagnostic string differs.
        let mut module = BeamModuleAssembler::with_fragment_addresses(1, Vec::new());
        emit(&mut module);
        let code = module.asm.a.bytes(arinsal_x64::buf::Section::Code);
        similar_asserts::assert_eq!(&code[..reference_prefix.len()], &reference_prefix, "{name}");
        let message = &code[reference_prefix.len()..];
        assert_eq!(message.len(), 16, "{name}");
        assert_eq!(&message[..2], &[0x48, 0xbf], "{name}");
        assert_ne!(
            u64::from_le_bytes(message[2..10].try_into().unwrap()),
            0,
            "{name}"
        );
        assert_eq!(&message[10..12], &[0x40, 0xe8], "{name}");
    }
}

/// erts' `i_nif_padding` after a `-nifs()` function in a module that may call `load_nif`:
/// zeros up to `BEAM_NATIVE_MIN_FUNC_SZ` words from the function's entry. The code header
/// in front of the module is `sizeof(BeamCodeHeader)` plus one pointer per function.
#[test]
fn nif_padding_and_code_header_match_erts_dump() {
    const SOURCE: &str = "-module(x86_nifpad).
-export([f/1, init/0]).
-nifs([f/1]).
f(X) -> X.
init() -> erlang:load_nif(\"nonexistent\", 0).
";
    let Some(dumps) = erts_dump_of(&[("x86_nifpad", SOURCE, &[])]) else {
        return;
    };
    let lines: Vec<&str> = dumps[0].lines().collect();

    // The header: `align 8`, its label, then the zeros of `embed_zeros`.
    let header_zeros = lines[2].matches("0x00").count();
    let functions = lines.iter().filter(|l| **l == "# i_func_info_IaaI").count();
    let (ga, _global) = global_assembler();
    let m = BeamModuleAssembler::new_module(&ga, 3, functions);
    // Beyond erts: the header has one word more, `linear_sites` (the module's site table).
    let linear_sites = core::mem::size_of_val(&BeamCodeHeader::default().linear_sites);
    assert_eq!(m.asm.a.offset(), header_zeros + linear_sites);
    assert_eq!(
        header_zeros + linear_sites,
        core::mem::size_of::<BeamCodeHeader>() + 8 * functions
    );

    // `f/1`: the prologue, `nif_start` (load time only), `return`, then `i_nif_padding`.
    let start = lines.iter().position(|l| *l == "# x86_nifpad:f/1").unwrap() - 4;
    let end = start
        + lines[start..]
            .iter()
            .position(|l| *l == "# i_nif_padding")
            .unwrap()
        + 2;
    let block = &lines[start..end];
    let text = as_text(block, "f/1");
    let Some(theirs) = gnu_as(&text) else {
        eprintln!("skipping: no binutils");
        return;
    };

    let mut m = BeamModuleAssembler::new_module(&ga, 3, functions);
    let at = m.asm.a.offset();
    emit_prologue(&mut m, block_mfa(block));
    m.emit_return();
    m.emit_i_nif_padding();
    let mut ours = m.asm.a.bytes(arinsal_x64::buf::Section::Code)[at..].to_vec();
    zero_prologue_rel32(&mut ours);
    // `jl dispatch_return` after the 24-byte trampoline and test, and `dec`.
    ours[40 + 24 + 3 + 2..40 + 24 + 3 + 6].fill(0);
    assert_eq!(ours, theirs, "{block:#?}");
    assert_eq!(
        ours.len() - 40,
        8 * crate::common::beam_asm_h::BEAM_NATIVE_MIN_FUNC_SZ
    );
}

/// erts' `i_line_breakpoint_trampoline` after an `i_debug_line` of a module compiled with
/// `+beam_debug_info` under `+D`: a disabled breakpoint (`jmp short +6`) over an aligned call,
/// whose thunk jumps to `i_line_breakpoint_trampoline_shared`, the shape erts'
/// `is_line_breakpoint_trampoline` recognizes.
#[test]
fn line_breakpoint_trampoline_matches_erts_dump() {
    const SOURCE: &str = "-module(x86_dbg).
-export([f/1]).
f(X) ->
    Y = X,
    Y.
";
    let Some(dumps) = erts_dump_of(&[("x86_dbg", SOURCE, &["+beam_debug_info"])]) else {
        return;
    };
    // `short jmp Lnext`, `.db 0x90`, `call Lthunk`, `Lnext:`.
    let lines: Vec<&str> = dumps[0].lines().collect();
    let blocks: Vec<&[&str]> = lines
        .iter()
        .enumerate()
        .filter(|(_, l)| **l == "# i_line_breakpoint_trampoline")
        .map(|(i, _)| &lines[i + 1..i + 5])
        .collect();
    assert!(blocks.len() >= 2);
    let (ga, _global) = global_assembler();
    for block in blocks {
        let text: Vec<String> = block
            .iter()
            .map(|l| {
                let l = l.trim();
                if l.starts_with("call L") {
                    ".byte 0xe8, 0, 0, 0, 0".to_string()
                } else {
                    l.replace("short jmp", "jmp").replace(".db ", ".byte ")
                }
            })
            .collect();
        let Some(theirs) = gnu_as(&text) else {
            eprintln!("skipping: no binutils");
            return;
        };

        let mut m = BeamModuleAssembler::new_module(&ga, 1, 0);
        // `i_debug_line` ends 8-byte aligned.
        m.asm.align_code(8);
        let at = m.asm.a.offset();
        m.emit_i_line_breakpoint_trampoline();
        let mut ours = m.asm.a.bytes(arinsal_x64::buf::Section::Code)[at..].to_vec();
        ours[4..8].fill(0);
        assert_eq!(ours, theirs, "{block:#?}");

        // `is_line_breakpoint_trampoline`: the call goes to a thunk `REX jmp rel32` to the
        // shared fragment.
        m.emit_int_code_end();
        let (memory, _) = m.codegen(&BeamCodeHeader::default());
        let base = memory.as_ptr() as usize;
        // SAFETY: every address read is inside the module image `memory` keeps mapped.
        let byte = |address: usize| unsafe { *memory.as_ptr().add(address - base) };
        let rel32 = |address: usize| {
            i32::from_le_bytes(core::array::from_fn(|i| byte(address + i))) as isize
        };
        let pc = base + at;
        assert_eq!(
            [byte(pc), byte(pc + 1), byte(pc + 2), byte(pc + 3)],
            [0xeb, 6, 0x90, 0xe8]
        );
        let thunk = pc.wrapping_add_signed(8 + rel32(pc + 4));
        assert_eq!([byte(thunk), byte(thunk + 1)], [0x40, 0xe9]);
        let target = thunk.wrapping_add_signed(6 + rel32(thunk + 2));
        assert_eq!(
            Some(target),
            ga.get_ptr(super::beam_asm_global::GlobalLabels::ILineBreakpointTrampolineShared)
        );
    }
}
