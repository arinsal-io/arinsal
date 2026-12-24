use super::*;
use crate::common::args::{ArgLabel, ArgVal};
use crate::common::bs::{Action, beam_jit_bsm_init, opt_bsm_segments};
use crate::common::types::{ArgType, type_id};
use crate::x86::beam_asm::Update;
use crate::x86::beam_asm::register::{ARG1, ARG3, ARG3D, ARG5, RET, RETD};
use crate::x86::beam_asm_global::{BeamGlobalAssembler, GLOBAL_LABELS, GlobalLabels};
use crate::x86::beam_asm_module::BeamModuleAssembler;
use crate::x86::jdump::{beam_register, erts_to_arinsal, gnu_as};
use crate::x86::rt::{addr, erts_bs_get_utf8};
use arinsal_term::{Term, atoms};
use arinsal_x64::buf::Section;
use arinsal_x64::enc::{self, Gp, Mem, dword_ptr, qword_ptr};
use similar_asserts::assert_eq;
use std::path::PathBuf;
use std::process::Command;

/// Modules with heavy bit syntax, loaded after boot so `+JDdump` writes their code too.
const BS_MODULES: &str = "[binary, unicode, base64, string, erl_scan, zlib, uri_string, \
        json, unicode_util, inet_parse, beam_lib, zip, erl_tar, erl_parse, epp, calendar, \
        io_lib_format, io_lib, compile, beam_asm, beam_dict, beam_disasm, beam_ssa_codegen, \
        ssl_cipher, public_key, inet_dns, tls_record, ssh_message, ssh_bits, erl_epmd, \
        dist_util, inet_db, disk_log_1, disk_log, dets_v9, file_io_server, erl_ddll, \
        erts_debug, net_kernel, global, prim_inet, sys_core_fold, cerl, ram_file, \
        beam_validator, rand, c, observer_backend, httpd_util, asn1rt_nif]";

/// `erl +JDdump true` of the boot modules plus [`BS_MODULES`], shared by every test
/// process (the first one dumps into a private directory and renames it into place).
fn dump_dir() -> Option<PathBuf> {
    let dir = std::env::temp_dir().join("arinsal-x86-jdump-otp29-bs");
    if dir.join("binary.asm").exists() {
        return Some(dir);
    }
    let private = std::env::temp_dir().join(format!("arinsal-x86-jdump-bs-{}", std::process::id()));
    std::fs::create_dir_all(&private).ok()?;
    let eval = format!("[code:ensure_loaded(M) || M <- {BS_MODULES}], halt().");
    let dumped = Command::new("erl")
        .args(["+JDdump", "true", "-noshell", "-eval", &eval])
        .current_dir(&private)
        .status()
        .is_ok_and(|status| status.success());
    if !dumped || std::fs::rename(&private, &dir).is_err() {
        drop(std::fs::remove_dir_all(&private));
    }
    dir.join("binary.asm").exists().then_some(dir)
}

/// Every `# <op>` block of every dumped module, comments and local labels included. A
/// block ends at the next instruction header (`# name`, one word; `# get_tail` and
/// `# done` are bs comments).
fn blocks(op: &str) -> Option<Vec<Vec<String>>> {
    let dir = dump_dir()?;
    let is_header = |line: &str| {
        line.strip_prefix("# ").is_some_and(|name| {
            !name.is_empty()
                && name != "get_tail"
                && name != "done"
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
    };
    let mut blocks = Vec::new();
    let mut paths: Vec<_> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .collect();
    paths.sort();
    for path in paths {
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let mut current: Option<Vec<String>> = None;
        for line in text.lines() {
            if is_header(line)
                || line.starts_with("label_")
                || line.ends_with(':') && !line.starts_with('L') && !line.starts_with(' ')
            {
                blocks.extend(current.take());
                if line == format!("# {op}") {
                    current = Some(Vec::new());
                }
            } else if let Some(block) = current.as_mut() {
                block.push(line.trim().to_string());
            }
        }
        blocks.extend(current);
    }
    Some(blocks)
}

fn instrs(block: &[String]) -> Vec<&str> {
    block
        .iter()
        .map(String::as_str)
        .filter(|l| !l.starts_with('#'))
        .collect()
}

/// The bytes erts emitted for `block`, or `None` for a block whose shape the byte test
/// cannot reproduce (a short jump to a label outside the block).
fn expected(block: &[String]) -> Option<Vec<u8>> {
    expected_with_pad(block, 0, false)
}

fn expected_with_pad(
    block: &[String],
    start_pad: usize,
    align_absolute_calls: bool,
) -> Option<Vec<u8>> {
    fn branch_placeholder(line: &str) -> Option<String> {
        let short = line.starts_with("short ");
        let line = line.strip_prefix("short ").unwrap_or(line);
        let (op, target) = line.split_once(' ')?;
        if !(target.starts_with('L') || target.starts_with("label_")) {
            return None;
        }
        if op == "jmp" {
            return Some(if short {
                ".byte 0xeb, 0".to_string()
            } else {
                ".byte 0xe9, 0, 0, 0, 0".to_string()
            });
        }
        let condition = match op {
            "jo" => 0x70,
            "jno" => 0x71,
            "jb" | "jc" | "jnae" => 0x72,
            "jae" | "jnb" | "jnc" => 0x73,
            "je" | "jz" => 0x74,
            "jne" | "jnz" => 0x75,
            "jbe" | "jna" => 0x76,
            "ja" | "jnbe" => 0x77,
            "js" => 0x78,
            "jns" => 0x79,
            "jp" | "jpe" => 0x7a,
            "jnp" | "jpo" => 0x7b,
            "jl" | "jnge" => 0x7c,
            "jge" | "jnl" => 0x7d,
            "jle" | "jng" => 0x7e,
            "jg" | "jnle" => 0x7f,
            _ => return None,
        };
        Some(if short {
            format!(".byte {condition:#04x}, 0")
        } else {
            format!(".byte 0x0f, {:#04x}, 0, 0, 0, 0", condition + 0x10)
        })
    }

    let lines = instrs(block);
    let local: Vec<&str> = lines.iter().filter_map(|l| l.strip_suffix(':')).collect();
    let mut out = vec![".byte 0x90".to_string(); start_pad];
    let mut measured = out.clone();
    let mut aligned_call_pending = false;
    let mut test_heap_fragment_call = false;
    let mut allocated_fragment_call = false;
    let is_call_alignment_nop = |line: &str| {
        matches!(
            line.to_ascii_lowercase().replace(' ', "").as_str(),
            ".byte0x90"
                | ".byte0x66,0x90"
                | ".byte0x0f,0x1f,0x00"
                | ".db0x90"
                | ".db0x66,0x90"
                | ".db0x0f,0x1f,0x00"
        )
    };
    for line in block {
        if line.starts_with('#') {
            test_heap_fragment_call |= line.starts_with("# test_heap ");
            allocated_fragment_call |=
                line == "# allocate heap bitstring" || line == "# allocate binary";
            aligned_call_pending |=
                line == "# allocate heap bitstring" || line == "# allocate binary";
            continue;
        }
        if line.ends_with(':') {
            out.push(line.to_string());
            measured.push(line.to_string());
            continue;
        }
        let target = line.rsplit(' ').next().unwrap_or("");
        if let Some(placeholder) = branch_placeholder(line) {
            measured.push(placeholder);
            let external = (target.starts_with('L') || target.starts_with("label_"))
                && !local.contains(&target);
            if line.starts_with("short ") && external {
                if !align_absolute_calls {
                    return None;
                }
                let opcode = match line.strip_prefix("short ")?.split_once(' ')?.0 {
                    "jmp" => 0xeb,
                    "jo" => 0x70,
                    "jno" => 0x71,
                    "jb" | "jc" | "jnae" => 0x72,
                    "jae" | "jnb" | "jnc" => 0x73,
                    "je" | "jz" => 0x74,
                    "jne" | "jnz" => 0x75,
                    "jbe" | "jna" => 0x76,
                    "ja" | "jnbe" => 0x77,
                    "js" => 0x78,
                    "jns" => 0x79,
                    "jp" | "jpe" => 0x7a,
                    "jnp" | "jpo" => 0x7b,
                    "jl" | "jnge" => 0x7c,
                    "jge" | "jnl" => 0x7d,
                    "jle" | "jng" => 0x7e,
                    "jg" | "jnle" => 0x7f,
                    _ => return None,
                };
                out.push(format!(".byte {opcode:#04x}, 0"));
            } else {
                let mut line = erts_to_arinsal(line);
                if line.starts_with('j') && external && !line.starts_with('{') {
                    line = format!("{{disp32}} {line}");
                }
                out.push(line);
            }
            continue;
        }
        let target = line.rsplit(' ').next().unwrap_or("");
        let external =
            (target.starts_with('L') || target.starts_with("label_")) && !local.contains(&target);
        if let Some(target) = line.strip_prefix("call ")
            && (target.parse::<u64>().is_ok() || align_absolute_calls && !local.contains(&target))
        {
            let mut last_instruction = out.len();
            while last_instruction > 0 && is_call_alignment_nop(&out[last_instruction - 1]) {
                last_instruction -= 1;
            }
            let garbage_collect_call = test_heap_fragment_call
                || out
                    .get(last_instruction.wrapping_sub(1))
                    .is_some_and(|line| line.starts_with("mov ecx, ") || line == "xor ecx, ecx");
            // `fragment_call(ga->get_x())` is 6-byte `aligned_call(FuncPtr *)`.
            // `call L*` (`safe_fragment_call` / `resolve_fragment`) stays 5-byte; `mov ecx`
            // before a numeric call is `emit_gc_test`, before `call L*` is store_unaligned.
            let abs_fragment_call = allocated_fragment_call
                || test_heap_fragment_call
                || (garbage_collect_call && target.parse::<u64>().is_ok());
            let module_fragment_call = abs_fragment_call || external;
            if module_fragment_call {
                while out.last().is_some_and(|line| is_call_alignment_nop(line)) {
                    out.pop();
                }
                while measured
                    .last()
                    .is_some_and(|line| is_call_alignment_nop(line))
                {
                    measured.pop();
                }
                if abs_fragment_call {
                    let offset = gnu_as(&measured)?.len();
                    let nop_count = (4 - (offset + 6) % 4) % 4;
                    let nops = match nop_count {
                        0 => None,
                        1 => Some(".byte 0x90"),
                        2 => Some(".byte 0x66, 0x90"),
                        3 => Some(".byte 0x0f, 0x1f, 0x00"),
                        _ => unreachable!(),
                    };
                    if let Some(nops) = nops {
                        out.push(nops.to_string());
                        measured.push(nops.to_string());
                    }
                    out.push(".byte 0x40, 0xe8, 0, 0, 0, 0".to_string());
                    measured.push(".byte 0x40, 0xe8, 0, 0, 0, 0".to_string());
                } else {
                    out.push(".byte 0xe8, 0, 0, 0, 0".to_string());
                    measured.push(".byte 0xe8, 0, 0, 0, 0".to_string());
                }
            } else {
                if align_absolute_calls && aligned_call_pending && target.parse::<u64>().is_ok() {
                    // `aligned_call(FuncPtr *)` aligns the return address before its
                    // six-byte absolute call.
                    let offset = gnu_as(&measured)?.len();
                    let nop_count = (4 - (offset + 6) % 4) % 4;
                    let nops = match nop_count {
                        0 => None,
                        1 => Some(".byte 0x90"),
                        2 => Some(".byte 0x66, 0x90"),
                        3 => Some(".byte 0x0f, 0x1f, 0x00"),
                        _ => unreachable!(),
                    };
                    if let Some(nops) = nops {
                        out.push(nops.to_string());
                        measured.push(nops.to_string());
                    }
                }
                // `runtime_call` emits an absolute, relocated six-byte call.
                out.push(".byte 0x40, 0xe8, 0, 0, 0, 0".to_string());
                measured.push(".byte 0x40, 0xe8, 0, 0, 0, 0".to_string());
            }
            aligned_call_pending = false;
            test_heap_fragment_call = false;
            allocated_fragment_call = false;
            continue;
        }
        if let Some(target) = line.strip_prefix("call ") {
            aligned_call_pending = false;
            test_heap_fragment_call = false;
            allocated_fragment_call = false;
            if local.contains(&target) {
                measured.push(".byte 0xe8, 0, 0, 0, 0".to_string());
            } else {
                measured.push(".byte 0x40, 0xe8, 0, 0, 0, 0".to_string());
            }
        } else {
            measured.push(erts_to_arinsal(line));
        }
        let mut line = erts_to_arinsal(line);
        // erts stores the two erl_bits_state words at [rbx-16] and [rbx-8], which is
        // ERL_BITS_STATE_DISP after the ErtsSchedulerRegisters layout port.
        if align_absolute_calls {
            let erts_second_bits_word = "[rbx-8]";
            if line.contains(erts_second_bits_word) {
                line = line.replace(
                    erts_second_bits_word,
                    &format!("[rbx{}]", crate::ERL_BITS_STATE_DISP + 8),
                );
            }
        }
        if line.starts_with('j') && external && !line.starts_with('{') {
            line = format!("{{disp32}} {line}");
        }
        out.push(line);
    }
    let bytes = gnu_as(&out)?;
    Some(bytes[start_pad..].to_vec())
}

const BS_CREATE_BIN_FIXTURE: &str = r#"
-module(bs_create_bin_fixture).
-export([integer_literal/1, integer_variable/2, integer_unit/2, float32/1,
         binary_variable/2, utf8/1, utf16/1, utf32/1, string_segment/1,
         append/2, private_append/1, errors/2, zero_small/0, zero_large/0]).
integer_literal(A) -> <<A:9, 3:7>>.
integer_variable(A, N) -> <<A:N>>.
integer_unit(A, N) -> <<A:N/unit:8>>.
float32(F) -> <<F:32/float>>.
binary_variable(B, N) -> <<B:N/binary>>.
utf8(C) -> <<C/utf8>>.
utf16(C) -> <<C/utf16>>.
utf32(C) -> <<C/utf32>>.
string_segment(A) -> <<A:8, "abcdefghijk">>.
append(A, B) -> <<A/binary, B/binary>>.
private_append(A) -> <<(<<>>)/binary, A:8>>.
errors(A, N) -> <<A:N/unit:3>>.
zero_small() -> <<0:8>>.
zero_large() -> <<0:1024>>.
"#;

fn create_bin_fixture() -> (Vec<u8>, String) {
    let root =
        std::env::temp_dir().join(format!("arinsal-x86-bs-create-bin-{}", std::process::id()));
    let dump = root.join("dump");
    std::fs::create_dir_all(&dump).expect("create bs_create_bin fixture directory");
    let source = root.join("bs_create_bin_fixture.erl");
    std::fs::write(&source, BS_CREATE_BIN_FIXTURE).expect("write bs_create_bin fixture source");
    let compiled = Command::new("timeout")
        .args(["60", "erlc", "-o"])
        .arg(&root)
        .arg(&source)
        .status()
        .expect("wait for erlc to compile bs_create_bin fixture");
    assert!(
        compiled.success(),
        "erlc failed to compile bs_create_bin fixture"
    );

    let loaded = Command::new("timeout")
        .args(["60", "erl", "+JDdump", "true", "-pa"])
        .arg(&root)
        .args([
            "-noshell",
            "-noinput",
            "-eval",
            "{module, bs_create_bin_fixture} = code:ensure_loaded(bs_create_bin_fixture), halt().",
        ])
        .current_dir(&dump)
        .status()
        .expect("wait for erl +JDdump to load bs_create_bin fixture");
    assert!(
        loaded.success(),
        "erl +JDdump failed to load bs_create_bin fixture"
    );

    let beam = std::fs::read(root.join("bs_create_bin_fixture.beam"))
        .expect("read compiled bs_create_bin fixture");
    // AsmJit section annotations can contain non-UTF-8 bytes, as in the boot dumps.
    let dump = std::fs::read(dump.join("bs_create_bin_fixture.asm"))
        .expect("read OTP 29 bs_create_bin fixture dump");
    drop(std::fs::remove_dir_all(&root));
    (beam, String::from_utf8_lossy(&dump).into_owned())
}

fn fixture_atom(name: &str) -> arinsal_term::Atom {
    match name {
        "integer" => atoms::INTEGER,
        "float" => atoms::FLOAT,
        "binary" => atoms::BINARY,
        "utf8" => atoms::UTF8,
        "utf16" => atoms::UTF16,
        "utf32" => atoms::UTF32,
        "string" => atoms::STRING,
        "append" => atoms::APPEND,
        "private_append" => atoms::PRIVATE_APPEND,
        "all" => atoms::ALL,
        "undefined" => atoms::UNDEFINED,
        other => panic!("unexpected bs_create_bin fixture atom {other}"),
    }
}

fn fixture_reg(operand: &arinsal_beam::Operand) -> ArgVal {
    use arinsal_beam::Operand;
    match operand {
        Operand::X(reg) => ArgVal::xreg(*reg),
        Operand::Y(reg) => ArgVal::yreg(*reg),
        Operand::TypedReg { reg, type_index } => match reg.as_ref() {
            Operand::X(reg) => ArgVal::typed_x(*reg, *type_index),
            Operand::Y(reg) => ArgVal::typed_y(*reg, *type_index),
            other => panic!("typed bs_create_bin operand is not a register: {other:?}"),
        },
        other => panic!("unexpected bs_create_bin register operand {other:?}"),
    }
}

fn fixture_immediate(
    beam: &arinsal_beamops::disasm::Disassembly,
    operand: &arinsal_beam::Operand,
) -> ArgVal {
    use arinsal_beam::Operand;
    match operand {
        Operand::Int(value) => ArgVal::immed(make_small(*value as u64) as u64),
        Operand::U(value) => ArgVal::immed(make_small(*value) as u64),
        Operand::Atom(index) => {
            let name = beam.atom(*index).expect("bs_create_bin atom index");
            atom_arg(fixture_atom(name))
        }
        Operand::Nil => ArgVal::immed(Term::NIL.word()),
        other => panic!("unexpected bs_create_bin immediate {other:?}"),
    }
}

fn fixture_segments(
    beam: &arinsal_beamops::disasm::Disassembly,
    operand: &arinsal_beam::Operand,
) -> Vec<ArgVal> {
    use arinsal_beam::Operand;
    let Operand::List(items) = operand else {
        panic!("bs_create_bin segments must be a BEAM list")
    };
    let mut args = Vec::with_capacity(items.len());
    for fields in items.as_chunks::<6>().0 {
        let Operand::Atom(type_index) = fields[0] else {
            panic!("bs_create_bin segment type must be an atom")
        };
        let type_name = beam.atom(type_index).expect("bs_create_bin type atom");
        args.push(atom_arg(fixture_atom(type_name)));
        args.push(ArgVal::word(operand_word(&fields[1])));
        args.push(ArgVal::word(operand_word(&fields[2])));
        assert!(
            matches!(fields[3], Operand::Nil),
            "fixture uses no binary flags"
        );
        args.push(ArgVal::word(0));
        if type_name == "string" {
            let Operand::U(offset) = &fields[4] else {
                panic!("string segment must use a string-table offset")
            };
            // erts passes the offset as an `ArgWord` (`seg.src.as<ArgWord>()`).
            args.push(ArgVal::word(*offset));
        } else {
            args.push(match &fields[4] {
                Operand::X(_) | Operand::Y(_) | Operand::TypedReg { .. } => fixture_reg(&fields[4]),
                Operand::Int(_) | Operand::U(_) | Operand::Atom(_) | Operand::Nil => {
                    fixture_immediate(beam, &fields[4])
                }
                other => panic!("unexpected bs_create_bin source {other:?}"),
            });
        }
        args.push(match &fields[5] {
            Operand::X(_) | Operand::Y(_) | Operand::TypedReg { .. } => fixture_reg(&fields[5]),
            Operand::Int(_) | Operand::U(_) | Operand::Atom(_) | Operand::Nil => {
                fixture_immediate(beam, &fields[5])
            }
            other => panic!("unexpected bs_create_bin size {other:?}"),
        });
    }
    assert_eq!(
        args.len(),
        items.len(),
        "bs_create_bin fixture segment arity"
    );
    args
}

fn operand_word(operand: &arinsal_beam::Operand) -> u64 {
    match operand {
        arinsal_beam::Operand::U(value) => *value,
        arinsal_beam::Operand::Int(value) => *value as u64,
        other => panic!("expected bs_create_bin ArgWord, got {other:?}"),
    }
}

fn create_bin_blocks(dump: &str) -> Vec<Vec<String>> {
    let mut blocks = Vec::new();
    let mut current: Option<Vec<String>> = None;
    for line in dump.lines() {
        let header = line.strip_prefix("# ").is_some_and(|name| {
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        });
        if (header && line != "# done")
            || line.starts_with("label_")
            || line.ends_with(':') && !line.starts_with('L') && !line.starts_with(' ')
        {
            blocks.extend(current.take());
            if line == "# i_bs_create_bin_jItd" {
                current = Some(Vec::new());
            }
        } else if let Some(block) = current.as_mut() {
            block.push(line.trim().to_string());
        }
    }
    blocks.extend(current);
    blocks
}

#[test]
fn bs_create_bin_segments_match_erts_dump() {
    // The node ignores SIGCHLD during erts_sys_unix_later_init. Wait for the
    // fixture's compiler and reference node before starting it.
    let (beam, dump) = create_bin_fixture();
    crate::init_test_runtime();
    let beam = arinsal_beamops::disasm::read(&beam).expect("OTP-29 fixture BEAM must parse");

    let blocks = create_bin_blocks(&dump);
    let instructions: Vec<_> = beam
        .code
        .iter()
        .filter(|instruction| instruction.op.name() == "bs_create_bin")
        .collect();
    assert_eq!(blocks.len(), instructions.len());

    let mut segment_kinds = std::collections::HashSet::new();
    let mut saw_literal_size = false;
    let mut saw_variable_size = false;
    let mut saw_non_unit_one = false;
    let mut saw_error_path = false;
    for (instruction, block) in instructions.iter().zip(&blocks) {
        let operands = &instruction.args;
        assert_eq!(operands.len(), 6, "bs_create_bin generic operand count");
        let fail = match operands[0] {
            arinsal_beam::Operand::Label(label) => ArgVal::label(label),
            ref operand => panic!("unexpected bs_create_bin fail operand {operand:?}"),
        };
        let alloc = ArgVal::word(operand_word(&operands[1]));
        let live = ArgVal::word(operand_word(&operands[2]));
        let dst = fixture_reg(&operands[4]);
        let segments = fixture_segments(&beam, &operands[5]);
        if let arinsal_beam::Operand::List(fields) = &operands[5] {
            for segment in fields.as_chunks::<6>().0 {
                let arinsal_beam::Operand::Atom(type_index) = segment[0] else {
                    panic!("bs_create_bin segment type must be an atom")
                };
                let type_name = beam.atom(type_index).unwrap();
                segment_kinds.insert(type_name.to_owned());
                saw_non_unit_one |= operand_word(&segment[2]) != 1;
                saw_literal_size |= matches!(
                    segment[5],
                    arinsal_beam::Operand::Int(_) | arinsal_beam::Operand::U(_)
                );
                saw_variable_size |= matches!(
                    segment[5],
                    arinsal_beam::Operand::X(_)
                        | arinsal_beam::Operand::Y(_)
                        | arinsal_beam::Operand::TypedReg { .. }
                );
            }
        }
        saw_error_path |= block.iter().any(|line| line == "# handle error");
        let block = if block.iter().any(|line| line == PRIVATE_APPEND) {
            private_append_by_fragment(block)
        } else {
            block.clone()
        };
        let mut matched = false;
        let mut mismatch = None;
        for pad in 0..4 {
            let expected = expected_with_pad(&block, pad, true)
                .expect("GNU binutils must assemble erts block");
            let mut module =
                BeamModuleAssembler::with_fragment_addresses(4096, fragment_addresses());
            for _ in 0..pad {
                module.asm.emit(|e| e.nop());
            }
            let start = module.asm.a.offset();
            crate::common::raw::set_test_beam_file(&mut module, &beam.beam);
            module.emit_i_bs_create_bin(
                fail.r#as(),
                alloc.r#as(),
                live.r#as(),
                dst.r#as(),
                &segments,
            );
            let actual = module.asm.a.bytes(Section::Code)[start..].to_vec();
            if actual == expected {
                matched = true;
                break;
            }
            mismatch = Some((actual, expected));
        }
        if let Some((actual, expected)) = mismatch.filter(|_| !matched) {
            let first = actual
                .iter()
                .zip(&expected)
                .position(|(left, right)| left != right)
                .unwrap_or(actual.len().min(expected.len()));
            eprintln!(
                "BSC first byte mismatch {first}; lengths {} vs {}",
                actual.len(),
                expected.len()
            );
            eprintln!(
                "actual: {:?}",
                &actual[first.saturating_sub(8)..(first + 32).min(actual.len())]
            );
            eprintln!(
                "expected: {:?}",
                &expected[first.saturating_sub(8)..(first + 32).min(expected.len())]
            );
        }
        assert!(matched, "i_bs_create_bin bytes differ: {block:#?}");
    }

    for kind in [
        "integer",
        "float",
        "binary",
        "utf8",
        "utf16",
        "utf32",
        "string",
        "append",
        "private_append",
    ] {
        assert!(segment_kinds.contains(kind), "fixture omits {kind} segment");
    }
    assert!(saw_literal_size, "fixture omits literal segment sizes");
    assert!(saw_variable_size, "fixture omits variable segment sizes");
    assert!(saw_non_unit_one, "fixture omits a segment with unit != 1");
    assert!(saw_error_path, "fixture omits generated error handling");
    eprintln!("compared {} i_bs_create_bin blocks", instructions.len());
}

/// The BEAM registers a block reads or writes, in order of appearance.
fn slots(block: &[String]) -> Vec<ArgVal> {
    let mut out = Vec::new();
    for line in instrs(block) {
        for part in line.split(", ") {
            let operand = part.split_once(' ').map_or(part, |(_, rest)| {
                if rest.starts_with("qword ptr") {
                    rest
                } else {
                    part
                }
            });
            if let Some(slot) = beam_register(operand)
                && !out.contains(&slot)
            {
                out.push(slot);
            }
        }
    }
    out
}

/// The `label_N` BEAM labels a block jumps to.
fn beam_labels(block: &[String]) -> Vec<u32> {
    let mut out = Vec::new();
    for line in instrs(block) {
        if let Some(n) = line
            .rsplit(' ')
            .next()
            .and_then(|t| t.strip_prefix("label_"))
            && let Ok(n) = n.parse::<u32>()
            && !out.contains(&n)
        {
            out.push(n);
        }
    }
    out
}

/// The immediate of the first `<mnemonic> <reg>, <imm>` line.
fn imm_of(block: &[String], prefix: &str) -> Option<i64> {
    instrs(block)
        .iter()
        .find_map(|l| l.strip_prefix(prefix)?.parse::<i64>().ok())
}

/// The live count a GC test passes in ECX (`xor ecx, ecx` / `mov ecx, N`), and one less
/// for the stashed preserved term.
fn lives(block: &[String]) -> Vec<u64> {
    let lines = instrs(block);
    let n = if lines.contains(&"xor ecx, ecx") {
        Some(0)
    } else {
        imm_of(block, "mov ecx, ").map(|n| n as u64)
    };
    let mut out = match n {
        Some(0) => vec![0],
        Some(n) => vec![n, n - 1],
        None => vec![0],
    };
    // `mov_arg(ARG6, Live)` of beam_jit_bs_get_integer.
    if let Some(live) = imm_of(block, "mov r9d, ") {
        out.push(live as u64);
    }
    out
}

/// A register a block found in the register cache (`simplified`/`skipped fetching`): the
/// test warms the cache with X(63) in it.
fn warm_reg(block: &[String]) -> Option<Gp> {
    let first = block.first()?;
    let gp = |name: &str| -> Option<Gp> {
        let names = ["rax", "rcx", "rdx", "rbx", "rsp", "rbp", "rsi", "rdi"];
        names
            .iter()
            .position(|n| *n == name)
            .map(|i| Gp::q(i as u8))
    };
    if first == "# simplified fetching of BEAM register" {
        let (_, src) = block.get(1)?.strip_prefix("mov ")?.split_once(", ")?;
        gp(src)
    } else if first == "# skipped fetching of BEAM register" {
        // The first instruction uses the cached register; only ctx fetches into
        // ARG1/ARG2/ARG4 are skipped in the blocks compared here.
        None
    } else {
        None
    }
}

const WARM: ArgVal = ArgVal::xreg(63);

const PRIVATE_APPEND: &str = "# private append to binary";

/// The erts block of a private append with its runtime call replaced by the call of
/// `bs_private_append_shared` (docs/runtime/binary-append.md): the runtime is left before the
/// append, not at the end of the instruction. Every other line is that of erts.
fn private_append_by_fragment(block: &[String]) -> Vec<String> {
    const LEAVE_RUNTIME: [&str; 3] = [
        "mov rsp, qword ptr [r13+88]",
        "mov r15, qword ptr [r13+80]",
        "mov r14d, dword ptr [r13+120]",
    ];
    let mut lines = block.to_vec();
    let last_leave = lines.iter().rposition(|l| l == "# leave runtime").unwrap();
    assert_eq!(lines[last_leave + 1..last_leave + 4], LEAVE_RUNTIME);
    lines.drain(last_leave..last_leave + 4);

    let append = lines.iter().position(|l| l == PRIVATE_APPEND).unwrap();
    assert_eq!(
        lines[append + 3..append + 5],
        ["mov rsi, r13", "lea rdi, qword ptr [rbx-16]"]
    );
    assert!(lines[append + 5].starts_with("call "));
    lines.splice(
        append + 3..append + 6,
        ["call L_bs_private_append_shared".to_owned()],
    );
    lines.splice(append + 1..append + 1, LEAVE_RUNTIME.map(str::to_owned));
    lines
}

fn fragment_addresses() -> Vec<Option<usize>> {
    (0..GLOBAL_LABELS.len())
        .map(|i| Some(0x7000_0000 + 64 * i))
        .collect()
}

/// Emits with a fresh module assembler (with X(63) cached in `warm` first) and compares
/// the bytes after the warm-up with `expected`.
fn emits(
    expected: &[u8],
    warm: Option<(Gp, ArgVal)>,
    emit: &dyn Fn(&mut BeamModuleAssembler),
) -> bool {
    // Aligned calls pad by the code offset modulo 4, unknown for an erts block.
    (0..4).any(|pad| {
        let mut m = BeamModuleAssembler::with_fragment_addresses(4096, fragment_addresses());
        m.asm.a.embed(&[0x90; 3][..pad]);
        if let Some((reg, slot)) = warm {
            m.load_cached(reg, super::super::beam_asm::get_arg_ref(slot, 8));
        }
        let start = m.asm.a.offset();
        emit(&mut m);
        &m.asm.a.bytes(Section::Code)[start..] == expected
    })
}

fn types() -> [ArgType; 5] {
    let int = |min, max| ArgType {
        union_bits: type_id::INTEGER,
        min: Some(min),
        max: Some(max),
        unit: 1,
    };
    [
        ArgType::ANY,
        int(-(1 << 59), (1 << 59) - 1),
        int(0, 1 << 20),
        int(0, 7),
        // A bounded integer that may also be something else.
        ArgType {
            union_bits: type_id::INTEGER | type_id::ATOM,
            ..int(0, 7)
        },
    ]
}

/// Counts the blocks of `op` some operand combination reproduces byte for byte, and
/// asserts that at least `min` of them do.
fn check_op(
    op: &str,
    min: usize,
    mut candidates: impl FnMut(
        &[String],
        &[ArgVal],
        Option<Gp>,
    ) -> Vec<Box<dyn Fn(&mut BeamModuleAssembler)>>,
) {
    let Some(blocks) = blocks(op) else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    if gnu_as(&[]).is_none() {
        eprintln!("skipping: GNU binutils unavailable");
        return;
    }
    let mut compared = 0;
    let mut matched = 0;
    let mut failed: Vec<&Vec<String>> = Vec::new();
    for block in &blocks {
        let warm = warm_reg(block);
        if block
            .iter()
            .any(|l| l == "# skipped fetching of BEAM register")
            || (block
                .iter()
                .any(|l| l.ends_with("fetching of BEAM register"))
                && warm.is_none())
        {
            continue;
        }
        let Some(expected) = expected(block) else {
            continue;
        };
        let slots = slots(block);
        // The cached register holds some BEAM register: X(63), or one the block names.
        let warm_slots: Vec<Option<ArgVal>> = match warm {
            Some(_) => std::iter::once(WARM)
                .chain(slots.iter().copied())
                .map(Some)
                .collect(),
            None => vec![None],
        };
        compared += 1;
        let hit = warm_slots.iter().any(|warm_slot| {
            let mut slots = slots.clone();
            if let Some(slot) = warm_slot {
                slots.retain(|s| s != slot);
                slots.insert(0, *slot);
            }
            let warm = warm.zip(*warm_slot);
            candidates(block, &slots, warm.map(|w| w.0))
                .iter()
                .any(|emit| emits(&expected, warm, emit.as_ref()))
        });
        if hit {
            matched += 1;
        } else {
            failed.push(block);
        }
    }
    eprintln!("{op}: {matched}/{compared} blocks byte-identical");
    assert!(
        matched >= min && matched == compared,
        "{op}: {matched}/{compared} matched; first mismatch: {:#?}",
        failed.first()
    );
}

type Emit = Box<dyn Fn(&mut BeamModuleAssembler)>;

#[test]
fn start_match3_matches_erts_dump() {
    check_op("i_bs_start_match3_Stjd", 50, |block, slots, _| {
        let mut out: Vec<Emit> = Vec::new();
        let fail = beam_labels(block).first().copied().unwrap_or(0);
        for &src in slots {
            for &dst in slots {
                for live in lives(block) {
                    for ty in types() {
                        out.push(Box::new(move |m| {
                            let src = m.typed_arg(src, ty);
                            m.emit_i_bs_start_match3(
                                src.r#as(),
                                ArgVal::word(live).r#as(),
                                ArgLabel::new(fail),
                                dst.r#as(),
                            )
                        }));
                    }
                }
            }
        }
        out
    });
}

/// Units a block may use: the `mov edx, U` of a multiplication, and powers of two.
fn units(block: &[String]) -> Vec<u64> {
    let mut out = vec![1, 8, 16, 32, 2, 4, 64];
    if let Some(u) = imm_of(block, "mov edx, ") {
        out.push(u as u64);
    }
    out
}

/// Size operands: the BEAM registers of the block, and the small whose untagged value
/// times `unit` a block loads as an immediate.
fn sizes(block: &[String], slots: &[ArgVal], unit: u64, reg: &str) -> Vec<ArgVal> {
    let mut out = slots.to_vec();
    let n = if instrs(block).contains(&format!("xor {reg}, {reg}").as_str()) {
        Some(0)
    } else {
        imm_of(block, &format!("mov {reg}, "))
    };
    if let Some(n) = n
        && unit != 0
        && (n as u64).is_multiple_of(unit)
    {
        out.push(ArgVal::immed(make_small(n as u64 / unit) as u64));
    }
    out
}

fn fail_label(block: &[String]) -> u32 {
    beam_labels(block).first().copied().unwrap_or(0)
}

#[test]
fn match_string_and_positions_match_erts_dump() {
    check_op("i_bs_match_string_SfWM", 4, |block, slots, _| {
        let fail = fail_label(block);
        let bits = instrs(block)
            .iter()
            .find_map(|l| {
                l.strip_prefix("lea rdx, qword ptr [rsi+")?
                    .strip_suffix(']')?
                    .parse()
                    .ok()
            })
            .unwrap_or(0u64);
        let mut out: Vec<Emit> = Vec::new();
        for &ctx in slots {
            out.push(Box::new(move |m| {
                m.emit_i_bs_match_string(
                    ctx.r#as(),
                    ArgLabel::new(fail),
                    ArgVal::word(bits).r#as(),
                    ArgVal::byte_ptr(0).r#as(),
                )
            }));
        }
        out
    });
    check_op("i_bs_get_position_SS", 50, |_, slots, _| {
        let mut out: Vec<Emit> = Vec::new();
        for &ctx in slots {
            for &dst in slots {
                out.push(Box::new(move |m| {
                    m.emit_i_bs_get_position(ctx.r#as(), dst.r#as())
                }));
            }
        }
        out
    });
    check_op("bs_set_position_SS", 50, |_, slots, _| {
        let mut out: Vec<Emit> = Vec::new();
        for &ctx in slots {
            for &pos in slots {
                out.push(Box::new(move |m| {
                    m.emit_bs_set_position(ctx.r#as(), pos.r#as())
                }));
            }
        }
        out
    });
}

#[test]
fn get_tail_and_skips_match_erts_dump() {
    check_op("bs_get_tail_Sdt", 50, |block, slots, _| {
        let mut out: Vec<Emit> = Vec::new();
        for &ctx in slots {
            for &dst in slots {
                for live in lives(block) {
                    out.push(Box::new(move |m| {
                        m.emit_bs_get_tail(ctx.r#as(), dst.r#as(), ArgVal::word(live).r#as())
                    }));
                }
            }
        }
        out
    });
    check_op("i_bs_skip_bits2_Ssft", 20, |block, slots, _| {
        let fail = fail_label(block);
        let mut out: Vec<Emit> = Vec::new();
        for unit in units(block) {
            for bits in sizes(block, slots, unit, "eax") {
                for &ctx in slots {
                    for ty in types() {
                        out.push(Box::new(move |m| {
                            let bits = m.typed_arg(bits, ty);
                            m.emit_i_bs_skip_bits2(
                                ctx.r#as(),
                                bits.r#as(),
                                ArgLabel::new(fail),
                                ArgVal::word(unit).r#as(),
                            )
                        }));
                    }
                }
            }
        }
        out
    });
}

#[test]
fn get_binary_and_float_match_erts_dump() {
    check_op("i_bs_get_binary2_Sftstd", 30, |block, slots, _| {
        let fail = fail_label(block);
        let mut out: Vec<Emit> = Vec::new();
        for unit in units(block) {
            for size in sizes(block, slots, unit, "esi") {
                for &ctx in slots {
                    for &dst in slots {
                        for live in lives(block) {
                            for ty in types() {
                                out.push(Box::new(move |m| {
                                    let size = m.typed_arg(size, ty);
                                    m.emit_i_bs_get_binary2(
                                        ctx.r#as(),
                                        ArgLabel::new(fail),
                                        ArgVal::word(live).r#as(),
                                        size.r#as(),
                                        ArgVal::word(unit).r#as(),
                                        dst.r#as(),
                                    )
                                }));
                            }
                        }
                    }
                }
            }
        }
        out
    });
    check_op("i_bs_get_bin_and_tail_SftStdd", 3, |block, slots, _| {
        let fail = fail_label(block);
        let mut out: Vec<Emit> = Vec::new();
        for unit in units(block) {
            for &size in slots {
                for &ctx in slots {
                    for &dst1 in slots {
                        for &dst2 in slots {
                            for live in lives(block) {
                                for ty in types() {
                                    out.push(Box::new(move |m| {
                                        let size = m.typed_arg(size, ty);
                                        m.emit_i_bs_get_bin_and_tail(
                                            ctx.r#as(),
                                            ArgLabel::new(fail),
                                            ArgVal::word(live).r#as(),
                                            size.r#as(),
                                            ArgVal::word(unit).r#as(),
                                            dst1.r#as(),
                                            dst2.r#as(),
                                        )
                                    }));
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    });
    check_op("i_bs_get_float2_Sftstd", 1, |block, slots, _| {
        let fail = fail_label(block);
        let flags = imm_of(block, "mov edx, ").unwrap_or(0) as u64;
        let mut out: Vec<Emit> = Vec::new();
        for sz in sizes(block, slots, flags >> 3, "esi") {
            for &ctx in slots {
                for &dst in slots {
                    for live in lives(block) {
                        for ty in types() {
                            out.push(Box::new(move |m| {
                                let sz = m.typed_arg(sz, ty);
                                m.emit_i_bs_get_float2(
                                    ctx.r#as(),
                                    ArgLabel::new(fail),
                                    ArgVal::word(live).r#as(),
                                    sz.r#as(),
                                    ArgVal::word(flags).r#as(),
                                    dst.r#as(),
                                )
                            }));
                        }
                    }
                }
            }
        }
        out
    });
}

#[test]
fn unicode_matches_erts_dump() {
    check_op("i_bs_get_utf8_Sfd", 10, |block, slots, _| {
        let fail = fail_label(block);
        let mut out: Vec<Emit> = Vec::new();
        for &ctx in slots {
            for &dst in slots {
                out.push(Box::new(move |m| {
                    m.emit_i_bs_get_utf8(ctx.r#as(), ArgLabel::new(fail), dst.r#as())
                }));
            }
        }
        out
    });
    check_op("i_bs_skip_utf8_Sf", 1, |block, slots, _| {
        let fail = fail_label(block);
        let mut out: Vec<Emit> = Vec::new();
        for &ctx in slots {
            out.push(Box::new(move |m| {
                m.emit_i_bs_skip_utf8(ctx.r#as(), ArgLabel::new(fail))
            }));
        }
        out
    });
    let utf16_flags = |block: &[String]| -> u64 {
        if instrs(block).contains(&"xor esi, esi") {
            0
        } else {
            imm_of(block, "mov esi, ").unwrap_or(0) as u64
        }
    };
    check_op("i_bs_get_utf16_Sftd", 2, |block, slots, _| {
        let fail = fail_label(block);
        let flags = utf16_flags(block);
        let mut out: Vec<Emit> = Vec::new();
        for &ctx in slots {
            for &dst in slots {
                out.push(Box::new(move |m| {
                    m.emit_i_bs_get_utf16(
                        ctx.r#as(),
                        ArgLabel::new(fail),
                        ArgVal::word(flags).r#as(),
                        dst.r#as(),
                    )
                }));
            }
        }
        out
    });
    check_op("i_bs_skip_utf16_Sft", 0, |block, slots, _| {
        let fail = fail_label(block);
        let flags = utf16_flags(block);
        let mut out: Vec<Emit> = Vec::new();
        for &ctx in slots {
            out.push(Box::new(move |m| {
                m.emit_i_bs_skip_utf16(ctx.r#as(), ArgLabel::new(fail), ArgVal::word(flags).r#as())
            }));
        }
        out
    });
    check_op("i_bs_validate_unicode_retract_jsS", 3, |block, slots, _| {
        let fail = fail_label(block);
        let mut out: Vec<Emit> = Vec::new();
        for &src in slots {
            for &ms in slots {
                out.push(Box::new(move |m| {
                    m.emit_i_bs_validate_unicode_retract(ArgLabel::new(fail), src.r#as(), ms.r#as())
                }));
            }
        }
        out
    });
    check_op("bs_init_writable", 5, |_, _, _| {
        vec![Box::new(|m: &mut BeamModuleAssembler| m.emit_bs_init_writable()) as Emit]
    });
}

#[test]
fn get_integer2_matches_erts_dump() {
    check_op("bs_get_integer2_fStsttd", 10, |block, slots, _| {
        let fail = fail_label(block);
        let mut out: Vec<Emit> = Vec::new();
        // The fixed size of the bs_match form, from its `ensure_at_least` comment.
        let fixed = block.iter().find_map(|l| {
            l.strip_prefix("# ensure_at_least ")?
                .split(' ')
                .next()?
                .parse::<u64>()
                .ok()
        });
        for unit in [1, 8] {
            let mut sizes = sizes(block, slots, unit, "esi");
            if let Some(bits) = fixed
                && bits % unit == 0
            {
                sizes.push(ArgVal::immed(make_small(bits / unit) as u64));
            }
            for sz in sizes {
                for &ctx in slots {
                    for &dst in slots {
                        for live in lives(block) {
                            for flags in [0, 2, 4, 6, 16, 20] {
                                for ty in types() {
                                    out.push(Box::new(move |m| {
                                        let sz = m.typed_arg(sz, ty);
                                        m.emit_bs_get_integer2(
                                            ArgLabel::new(fail),
                                            ctx.r#as(),
                                            ArgVal::word(live).r#as(),
                                            sz.r#as(),
                                            ArgVal::word(unit).r#as(),
                                            ArgVal::word(flags).r#as(),
                                            dst.r#as(),
                                        )
                                    }));
                                }
                            }
                        }
                    }
                }
            }
        }
        out
    });
}

/// The `bs_match` command lists a block's action comments can come from: each
/// extract/read/get comment is one command, `ensure_*`, `=:=`, `skip`/`drop` and
/// `get_tail` one each; `read` and `test_heap` are planned by `beam_jit_opt_bsm_segments`.
/// Integer flags are not in the dump, so every combination is listed. Returns the lists
/// and the trailing test_heap's live count, or `None` for a block with an unknown comment.
fn match_commands(block: &[String]) -> Option<(Vec<Vec<ArgVal>>, u64, u64)> {
    let mut actions: Vec<(String, Vec<&str>)> = Vec::new();
    const ACTIONS: [&str; 13] = [
        "ensure_at_least ",
        "ensure_exactly ",
        "=:= ",
        "test_heap ",
        "read ",
        "extract integer ",
        "extract binary ",
        "read integer ",
        "get integer ",
        "get binary ",
        "get_tail",
        "skip ",
        "drop ",
    ];
    for line in block {
        if let Some(comment) = line.strip_prefix("# ") {
            if ACTIONS.iter().any(|a| comment.starts_with(a)) {
                actions.push((comment.to_string(), Vec::new()));
            }
        } else if let Some((_, lines)) = actions.last_mut() {
            lines.push(line);
        }
    }
    let store = |lines: &[&str]| -> Option<ArgVal> {
        lines.iter().find_map(|l| {
            let (dst, _) = l.strip_prefix("mov ")?.split_once(", ")?;
            beam_register(dst)
        })
    };
    let gc_live = |lines: &[&str]| -> Option<u64> {
        if lines.contains(&"xor ecx, ecx") {
            Some(0)
        } else {
            lines
                .iter()
                .find_map(|l| l.strip_prefix("mov ecx, ")?.parse().ok())
        }
    };
    let num = |s: &str| s.parse::<i64>().ok().map(|v| v as u64);
    // The loader's flattened `{Command, Operands...}` list.
    let word = ArgVal::word;
    let live_arg =
        |live: Option<u32>| live.map_or(ArgVal::immed(Term::NIL.word()), |l| word(l.into()));
    let mut commands: Vec<Vec<ArgVal>> = Vec::new();
    let mut integers: Vec<usize> = Vec::new();
    let mut live: Option<u32> = None;
    let mut test_heaps: Vec<(u64, u64)> = Vec::new();
    for (comment, lines) in &actions {
        let args: Vec<&str> = comment.split(' ').collect();
        let command = match args.as_slice() {
            ["ensure_at_least", size, unit] => vec![
                atom_arg(atoms::ENSURE_AT_LEAST),
                word(num(size)?),
                word(num(unit)?),
            ],
            ["ensure_exactly", size] => {
                vec![atom_arg(atoms::ENSURE_EXACTLY), word(num(size)?)]
            }
            ["=:=", size, value] => vec![
                atom_arg(atoms::EQ),
                live_arg(live),
                word(num(size)?),
                word(num(value)?),
            ],
            ["test_heap", size] => {
                let l = gc_live(lines)?;
                live = Some(l as u32);
                test_heaps.push((num(size)?, l));
                continue;
            }
            ["read", _] => continue,
            ["extract", "integer", size] | ["read", "integer", size] | ["get", "integer", size] => {
                integers.push(commands.len());
                vec![
                    atom_arg(atoms::INTEGER),
                    live_arg(live),
                    word(0),
                    word(num(size)?),
                    word(1),
                    store(lines).unwrap_or(ArgVal::xreg(1023)),
                ]
            }
            ["extract", "binary", size] | ["get", "binary", size] => vec![
                atom_arg(atoms::BINARY),
                live_arg(live),
                word(0),
                word(num(size)?),
                word(1),
                store(lines)?,
            ],
            ["get_tail"] => vec![
                atom_arg(atoms::GET_TAIL),
                live_arg(live),
                word(1),
                store(lines)?,
            ],
            ["skip", size] | ["drop", size] => {
                vec![atom_arg(atoms::SKIP), word(num(size)?)]
            }
            _ => return None,
        };
        commands.push(command);
    }
    // Need: the test_heap total minus what the commands themselves need.
    let planned = opt_bsm_segments(
        &beam_jit_bsm_init(&commands.concat(), |_| unreachable!()),
        0,
        0,
    );
    let own: u64 = planned
        .iter()
        .filter(|s| s.action == Action::TestHeap)
        .map(|s| s.size)
        .sum();
    let total: u64 = test_heaps.iter().map(|(n, _)| n).sum();
    let need = total.checked_sub(own)?;
    let trailing_live = test_heaps.last().map_or(0, |(_, l)| *l);
    let flag_sets = [0, BSF_SIGNED, BSF_LITTLE, BSF_SIGNED | BSF_LITTLE];
    let combos = flag_sets.len().pow(integers.len().min(4) as u32);
    let mut lists = Vec::new();
    for combo in 0..combos {
        let mut list = commands.clone();
        for (k, &index) in integers.iter().enumerate() {
            let flags = flag_sets[(combo / flag_sets.len().pow(k.min(3) as u32)) % 4];
            // The flags operand of `{integer, Live, Flags, ...}`.
            list[index][2] = word(flags);
        }
        lists.push(list.concat());
    }
    Some((lists, need, trailing_live))
}

fn check_match(op: &str, min: usize) {
    check_op(op, min, |block, slots, _| {
        let fail = fail_label(block);
        let Some((lists, need, live)) = match_commands(block) else {
            return Vec::new();
        };
        let mut out: Vec<Emit> = Vec::new();
        for &ctx in slots.iter().take(2) {
            for list in &lists {
                let list = list.clone();
                out.push(Box::new(move |m| {
                    m.emit_i_bs_match_test_heap(
                        ArgLabel::new(fail),
                        ctx.r#as(),
                        ArgVal::word(need).r#as(),
                        ArgVal::word(live).r#as(),
                        &list,
                    )
                }));
            }
        }
        out
    });
}

#[test]
fn bs_match_matches_erts_dump() {
    check_match("i_bs_match_fS", 300);
}

#[test]
fn bs_match_test_heap_matches_erts_dump() {
    check_match("i_bs_match_test_heap_fSIt", 20);
}

// bs_test_tail2 and i_bs_get_binary_all2 are bs_match forms (only in code from OTP 25 and
// earlier, none in the dump): the same bytes as the equivalent command lists.
#[test]
fn old_match_forms_are_bs_match() {
    let bytes = |emit: &dyn Fn(&mut BeamModuleAssembler)| {
        let mut m = BeamModuleAssembler::with_fragment_addresses(4, fragment_addresses());
        emit(&mut m);
        m.asm.a.bytes(Section::Code).to_vec()
    };
    let (ctx, dst) = (ArgVal::xreg(1), ArgVal::yreg(2));
    assert_eq!(
        bytes(&|m| m.emit_bs_test_tail2(ArgLabel::new(1), ctx.r#as(), ArgVal::word(16).r#as())),
        bytes(&|m| m.emit_i_bs_match(
            ArgLabel::new(1),
            ctx.r#as(),
            &[atom_arg(atoms::ENSURE_EXACTLY), ArgVal::word(16)]
        ))
    );
    assert_eq!(
        bytes(&|m| m.emit_i_bs_get_binary_all2(
            ctx.r#as(),
            ArgLabel::new(1),
            ArgVal::word(3).r#as(),
            ArgVal::word(8).r#as(),
            dst.r#as()
        )),
        bytes(&|m| m.emit_i_bs_match(
            ArgLabel::new(1),
            ctx.r#as(),
            &[
                atom_arg(atoms::ENSURE_AT_LEAST),
                ArgVal::word(0),
                ArgVal::word(8),
                atom_arg(atoms::GET_TAIL),
                ArgVal::word(3),
                ArgVal::word(8),
                dst,
            ]
        ))
    );
    // skip_utf16 is get_utf16 without the store.
    let get = bytes(&|m| {
        m.emit_i_bs_get_utf16(
            ctx.r#as(),
            ArgLabel::new(1),
            ArgVal::word(2).r#as(),
            dst.r#as(),
        )
    });
    let skip =
        bytes(&|m| m.emit_i_bs_skip_utf16(ctx.r#as(), ArgLabel::new(1), ArgVal::word(2).r#as()));
    assert!(get.starts_with(&skip) && get.len() > skip.len());
}

// The CPU feature arms this host does not take (no MOVBE: `mov` + `bswap`/`xchg`; no
// BMI2: `erts_bs_get_utf8` instead of the PEXT fragments): every encoder form they emit
// encodes.
#[test]
fn other_cpu_feature_arms_encode() {
    let mut e = enc::Emitter::new();
    fn base_index(size: u8) -> Mem {
        Mem::base_index(ARG1, ARG5, 0, 0, size)
    }
    type Form = dyn Fn(&mut enc::Emitter) -> Result<(), enc::EncodeError>;
    let forms: [&Form; 12] = [
        &|e| e.mov_rm(RETD, Mem::base_index(ARG3, RET, 0, 0, 4)),
        &|e| e.bswap(RETD),
        &|e| e.mov_rm(ARG3, qword_ptr(ARG1, 0)),
        &|e| e.bswap(ARG3),
        &|e| e.mov_rm(ARG3D, dword_ptr(ARG1, -2)),
        &|e| e.bswap(ARG3D),
        &|e| e.mov_rm(RET.r16(), base_index(2)),
        &|e| e.xchg_rr(enc::AL, enc::AH),
        &|e| e.mov_rm(RETD, dword_ptr(ARG1, -1)),
        &|e| e.mov_rm(RETD, base_index(4)),
        &|e| e.mov_rm(RET, qword_ptr(ARG1, -3)),
        &|e| e.bswap(RET),
    ];
    for form in forms {
        form(&mut e).unwrap();
    }
    assert!(!e.is_empty());
    let mut m = BeamModuleAssembler::with_fragment_addresses(4, fragment_addresses());
    m.asm.emit_enter_runtime(Update::NONE);
    m.asm.runtime_call(addr(erts_bs_get_utf8 as *const ()));
    m.asm.emit_leave_runtime(Update::NONE);
    m.asm.emit_test_the_non_value(RET);
}

// erts' module code calls these fragments; their emitters exist (byte-compared with the
// dump by beam_asm_global's fragments_match_erts_dump).
#[test]
fn bs_fragments_are_emitted() {
    use GlobalLabels as G;
    for label in [
        G::BsSizeCheckShared,
        G::BsGetTailShared,
        G::BsGetUtf8Shared,
        G::BsGetUtf8ShortShared,
        G::BsCreateBinErrorShared,
        G::GetSint64Shared,
        G::ConstructUtf8Shared,
        G::StoreUnaligned,
    ] {
        assert!(BeamGlobalAssembler::emit_ptr(label).is_some(), "{label:?}");
    }
    let ga = BeamGlobalAssembler::new(crate::common::process_offsets::ProcessOffsets::ERTS_X86_64);
    let m = BeamModuleAssembler::with_global(4, &ga, 0x1000);
    assert_ne!(m.ga_get(G::BsGetTailShared), 0);
    assert_ne!(m.ga_get(G::BsGetUtf8ShortShared), 0);
}
