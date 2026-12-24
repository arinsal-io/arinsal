use super::*;
use crate::common::args::{ArgLabel, ArgVal, Type};
use crate::common::types::{ArgType, type_id};
use crate::x86::beam_asm::register::{ARG1, ARG2, TMP1};
use crate::x86::beam_asm::{BeamAssembler, CpuFeature, TAG_PRIMARY_BOXED, process};
use crate::x86::beam_asm_module::BeamModuleAssembler;
use crate::x86::jdump::{
    beam_register, erts_boot_atom_word, erts_dump, gnu_as, gnu_as_variants, op_blocks,
};
use arinsal_term::{Term, atoms};
use arinsal_x64::buf::Section;
use similar_asserts::assert_eq;

/// Real boot modules whose dumps the x86 emitter tests compare against.
const MODULES: [&str; 17] = [
    "lists",
    "maps",
    "gen_server",
    "proc_lib",
    "global_group",
    "erl_parse",
    "erl_eval",
    "io_lib_format",
    "io_lib",
    "application_controller",
    "group",
    "ets",
    "peer",
    "file",
    "erlang",
    "erts_beamasm",
    "os",
];

/// The `i_move_sd` operands of an erts block emitted with a fresh register cache: one
/// store of an immediate, or a load into the first temporary (`TMP1`, r10) and its store.
fn i_move_operands(block: &[String]) -> Option<(ArgVal, ArgVal)> {
    match block {
        [store] => {
            let (dst, imm) = store.strip_prefix("mov ")?.split_once(", ")?;
            Some((
                ArgVal::immed(imm.parse::<i64>().ok()? as u64),
                beam_register(dst)?,
            ))
        }
        [load, store] => {
            let (reg, src) = load.strip_prefix("mov ")?.split_once(", ")?;
            let (dst, reg2) = store.strip_prefix("mov ")?.split_once(", ")?;
            (reg == "r10" && reg2 == "r10").then_some(())?;
            Some((beam_register(src)?, beam_register(dst)?))
        }
        _ => None,
    }
}

fn emitted(f: impl FnOnce(&mut BeamModuleAssembler)) -> Vec<u8> {
    let mut m = BeamModuleAssembler::new(1);
    f(&mut m);
    m.asm.a.bytes(Section::Code).to_vec()
}

fn emitted_with_fragments_at(
    start_offset: usize,
    f: impl FnOnce(&mut BeamModuleAssembler),
) -> Vec<u8> {
    let addresses = vec![Some(0x1000); super::super::beam_asm_global::GLOBAL_LABELS.len()];
    let mut m = BeamModuleAssembler::with_fragment_addresses(8, addresses);
    for _ in 0..start_offset {
        m.asm.emit(|e| e.nop());
    }
    let start = m.asm.a.offset();
    f(&mut m);
    m.asm.a.bytes(Section::Code)[start..].to_vec()
}

fn coverage_movabs_imm(bytes: &[u8]) -> Option<u64> {
    bytes.windows(10).find_map(|window| {
        (window[0] == 0x48 && window[1] == 0xb8)
            .then(|| u64::from_le_bytes(window[2..10].try_into().unwrap()))
    })
}

/// `emit_coverage` plants `mov_imm(RET, &counter); lock inc [RET]` against the same
/// table `hdr->coverage` the BIF reads. Relocate must leave that heap address intact.
#[test]
fn emit_coverage_lock_inc_updates_table_after_codegen() {
    crate::init_test_runtime();
    let table = vec![0u64; 1].into_boxed_slice();
    let ptr = table.as_ptr() as u64;
    let mut m = BeamModuleAssembler::new(1);
    m.emit_coverage(ptr as usize, 0, 8);
    m.asm.emit(|e| e.ret());
    let encoded = m.asm.a.bytes(Section::Code).to_vec();
    assert_eq!(
        coverage_movabs_imm(&encoded),
        Some(ptr),
        "pre-codegen movabs: {encoded:02x?} ptr={ptr:#x}"
    );
    let memory = m.asm.codegen();
    let mut relocated = vec![0u8; encoded.len()];
    memory.read(0, &mut relocated).unwrap();
    assert_eq!(
        coverage_movabs_imm(&relocated),
        Some(ptr),
        "post-codegen movabs: {relocated:02x?} ptr={ptr:#x}"
    );
    assert!(
        relocated
            .windows(3)
            .any(|window| window == [0xf0, 0x48, 0xff] || window == [0xf0, 0xff, 0x00]),
        "lock inc missing: {relocated:02x?}"
    );
}

fn expected_erts_block(
    block: &[String],
    start_offset: usize,
    resolve_fragment_calls: bool,
) -> Option<Vec<u8>> {
    use std::collections::HashSet;

    let labels: HashSet<&str> = block
        .iter()
        .filter_map(|line| line.strip_suffix(':'))
        .collect();
    const CALL_NOPS: [&str; 3] = ["0x90", "0x66, 0x90", "0x0f, 0x1f, 0x00"];
    let is_call_alignment_nop = |line: &str| {
        matches!(
            line.to_ascii_lowercase().replace(' ', "").as_str(),
            ".byte0x90" | ".byte0x66,0x90" | ".byte0x0f,0x1f,0x00"
        )
    };
    let mut lines = Vec::with_capacity(block.len());
    for source in block {
        let line = crate::x86::jdump::erts_to_arinsal(source);
        let (prefix, instruction) = if let Some(rest) = line.strip_prefix("short ") {
            (Some(true), rest)
        } else if let Some(rest) = line.strip_prefix("long ") {
            (Some(false), rest)
        } else {
            (None, line.as_str())
        };
        let Some((op, target)) = instruction.split_once(' ') else {
            lines.push(line);
            continue;
        };
        // `call imm(address)` (through the address table) vs. `call L<n>`, the
        // module's dispatch-table thunk of a fragment (`safe_fragment_call`).
        if op == "call" && target.parse::<u64>().is_ok() {
            if resolve_fragment_calls {
                // `fragment_call(ga->get_x())` is BeamAssembler `aligned_call(FuncPtr *)`:
                // 6-byte `REX call rel32` with a CP-aligned return address.
                while lines.last().is_some_and(|line| is_call_alignment_nop(line)) {
                    lines.pop();
                }
                let prefix_len = gnu_as(&lines)?.len();
                let padding = (4 - (start_offset + prefix_len + 6) % 4) % 4;
                if padding > 0 {
                    lines.push(format!(".byte {}", CALL_NOPS[padding - 1]));
                }
                lines.push(".byte 0x40, 0xe8, 0, 0, 0, 0".to_owned());
            } else {
                lines.push(".byte 0x40, 0xe8, 0, 0, 0, 0".to_owned());
            }
            continue;
        }
        if op == "call"
            && (matches!(
                target,
                "rax"
                    | "rcx"
                    | "rdx"
                    | "rbx"
                    | "rsp"
                    | "rbp"
                    | "rsi"
                    | "rdi"
                    | "r8"
                    | "r9"
                    | "r10"
                    | "r11"
                    | "r12"
                    | "r13"
                    | "r14"
                    | "r15"
            ) || target.starts_with("qword ptr "))
        {
            lines.push(line);
            continue;
        }
        if op == "call" && !labels.contains(target) {
            lines.push(".byte 0xe8, 0, 0, 0, 0".to_owned());
            continue;
        }
        let target_is_local = labels.contains(target);
        if !target_is_local && op.starts_with('j') {
            let condition = match op {
                "jo" => 0x0,
                "jno" => 0x1,
                "jb" | "jc" | "jnae" => 0x2,
                "jae" | "jnb" | "jnc" => 0x3,
                "je" | "jz" => 0x4,
                "jne" | "jnz" => 0x5,
                "jbe" | "jna" => 0x6,
                "ja" | "jnbe" => 0x7,
                "js" => 0x8,
                "jns" => 0x9,
                "jp" | "jpe" => 0xa,
                "jnp" | "jpo" => 0xb,
                "jl" | "jnge" => 0xc,
                "jge" | "jnl" => 0xd,
                "jle" | "jng" => 0xe,
                "jg" | "jnle" => 0xf,
                "jmp" => {
                    lines.push(if prefix == Some(true) {
                        ".byte 0xeb, 0".to_owned()
                    } else {
                        ".byte 0xe9, 0, 0, 0, 0".to_owned()
                    });
                    continue;
                }
                _ => {
                    lines.push(line);
                    continue;
                }
            };
            let short = prefix == Some(true);
            lines.push(if short {
                format!(".byte {:#04x}, 0", 0x70 + condition)
            } else {
                format!(".byte 0x0f, {:#04x}, 0, 0, 0, 0", 0x80 + condition)
            });
            continue;
        }
        lines.push(line);
    }
    gnu_as(&lines)
}

fn assert_erts_block_matches(block: &[String], emit: impl Fn(&mut BeamModuleAssembler)) {
    let expected =
        expected_erts_block(block, 0, false).expect("GNU binutils must assemble erts dump");
    let mut last = Vec::new();
    for start_offset in 0..4 {
        last = emitted_with_fragments_at(start_offset, |m| emit(m));
        if last == expected {
            return;
        }
    }
    assert_eq!(last, expected, "{block:#?}");
}

fn assert_erts_block_matches_thunk_call(block: &[String], emit: impl Fn(&mut BeamModuleAssembler)) {
    let mut last = Vec::new();
    let mut expected = Vec::new();
    for start_offset in 0..4 {
        expected = expected_erts_block(block, start_offset, true)
            .expect("GNU binutils must assemble erts dump");
        last = emitted_with_fragments_at(start_offset, |m| emit(m));
        if last == expected {
            return;
        }
    }
    assert_eq!(last, expected, "{block:#?}");
}

fn dump_block(op: &str, accept: impl Fn(&[String]) -> bool) -> Vec<String> {
    dump_blocks(op)
        .unwrap_or_else(|| panic!("OTP 29 +JDdump unavailable for {op}"))
        .into_iter()
        .find(|block| accept(block))
        .unwrap_or_else(|| panic!("OTP 29 +JDdump has no usable {op} block"))
}

fn stack_words(block: &[String]) -> Option<u64> {
    Some(
        block
            .iter()
            .find_map(|line| line.strip_prefix("sub rsp, "))
            .and_then(|words| words.parse::<u64>().ok().map(|bytes| bytes / 8))
            .unwrap_or(0),
    )
}

fn heap_test_args(block: &[String]) -> Option<(u64, u64)> {
    let live = block.iter().find_map(|line| {
        if let Some(words) = line.strip_prefix("mov ecx, ") {
            words.parse::<u64>().ok()
        } else if line == "xor ecx, ecx" {
            Some(0)
        } else {
            None
        }
    })?;
    let bytes = block.iter().find_map(|line| {
        let (_, rhs) = line.split_once(", ")?;
        let (base, disp) = parse_mem(rhs)?;
        (base == "r15" && line.starts_with("lea rdx, ")).then_some(u64::try_from(disp).ok()?)
    })?;
    Some((bytes / 8 - arinsal_term::s_reserved() as u64, live))
}

fn source_for_register(block: &[String], register: &str) -> Option<ArgVal> {
    block.iter().find_map(|line| {
        let (dst, src) = line.strip_prefix("mov ")?.split_once(", ")?;
        (dst == register).then(|| arg_slot(src)).flatten()
    })
}

fn tracked_source_for_register(block: &[String], register: &str) -> Option<ArgVal> {
    let mut values = std::collections::HashMap::<String, ArgVal>::new();
    for line in block {
        let Some((dst, src)) = line.strip_prefix("mov ").and_then(|s| s.split_once(", ")) else {
            continue;
        };
        let value = arg_slot(src)
            .or_else(|| {
                src.parse::<i64>()
                    .ok()
                    .map(|word| ArgVal::immed(word as u64))
            })
            .or_else(|| values.get(src).copied());
        if let Some(value) = value {
            values.insert(dst.to_owned(), value);
            if dst == register {
                return Some(value);
            }
        }
    }
    None
}

fn immediate_move(block: &[String], register: &str) -> Option<u64> {
    block.iter().find_map(|line| {
        let (dst, value) = line.strip_prefix("mov ")?.split_once(", ")?;
        (dst == register).then(|| value.parse().ok()).flatten()
    })
}

fn cmp_memory_immediate(block: &[String]) -> Option<(ArgVal, u64)> {
    block.iter().find_map(|line| {
        let (memory, value) = line.strip_prefix("cmp ")?.split_once(", ")?;
        Some((arg_slot(memory)?, value.parse().ok()?))
    })
}

fn stack_slot(block: &[String]) -> Option<ArgVal> {
    stored_slots(block)
        .into_iter()
        .rev()
        .find(|arg| matches!(arg, ArgVal { ty: Type::YReg, .. }))
}

fn deallocate_words(block: &[String]) -> Option<u64> {
    block
        .iter()
        .find_map(|line| {
            line.strip_prefix("add rsp, ")
                .and_then(|words| words.parse::<u64>().ok())
                .map(|bytes| bytes / 8)
        })
        .or(Some(0))
}

// Differential check against erts: every `i_move_sd` and `i_trim_t` erts emitted for real
// modules, whose operands can be read back from its text, encodes to the same bytes here.
#[test]
fn moves_and_trims_match_erts_dump() {
    let Some(dumps) = MODULES
        .iter()
        .map(|m| erts_dump(m))
        .collect::<Option<Vec<_>>>()
    else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let (mut moves, mut trims) = (0, 0);
    for dump in &dumps {
        let mut blocks = Vec::new();
        let mut actual = Vec::new();
        for block in op_blocks(dump, "i_move_sd") {
            let Some((src, dst)) = i_move_operands(&block) else {
                continue;
            };
            blocks.push(block);
            actual.push(emitted(|m| m.emit_i_move(src.r#as(), dst.r#as())));
            moves += 1;
        }
        for block in op_blocks(dump, "i_trim_t") {
            let [add] = block.as_slice() else { continue };
            let words = add
                .strip_prefix("add rsp, ")
                .unwrap()
                .parse::<u32>()
                .unwrap()
                / 8;
            blocks.push(block);
            actual.push(emitted(|m| {
                m.emit_i_trim(ArgVal::word(u64::from(words)).r#as())
            }));
            trims += 1;
        }
        let expected = gnu_as_variants(&blocks).expect("assemble OTP move and trim blocks");
        for ((actual, expected), block) in actual.into_iter().zip(expected).zip(blocks) {
            assert_eq!(actual, expected, "{block:?}");
        }
    }
    eprintln!("compared {moves} i_move_sd and {trims} i_trim_t blocks");
    assert!(
        moves > 1000 && trims > 50,
        "compared {moves} moves, {trims} trims"
    );
}

// erts' `self_d`: `common.id` at offset 0 of the process prefix.
#[test]
fn self_matches_erts_dump() {
    let Some(dump) = erts_dump("lists").or_else(|| erts_dump("gen_server")) else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let mut compared = 0;
    for module in ["gen_server", "proc_lib", "gen", "application_master"] {
        let dump = erts_dump(module).unwrap_or_else(|| dump.clone());
        for block in op_blocks(&dump, "self_d") {
            let [load, store] = block.as_slice() else {
                continue;
            };
            if load != "mov r10, qword ptr [r13]" {
                continue;
            }
            let dst = beam_register(
                store
                    .strip_prefix("mov ")
                    .unwrap()
                    .split_once(", ")
                    .unwrap()
                    .0,
            )
            .unwrap();
            let ours = [
                format!("mov r10, qword ptr [r13+{}]", process::SELF_PID),
                store.clone(),
            ];
            let Some(expected) = gnu_as(&ours) else {
                return;
            };
            assert_eq!(emitted(|m| m.emit_self(dst.r#as())), expected, "{block:?}");
            compared += 1;
        }
    }
    assert!(compared > 0);
}

// erts' register cache: a store leaves the value cached, so a following load of the same
// slot reuses the register ("skipped fetching of BEAM register").
#[test]
fn move_reuses_cached_register() {
    let bytes = emitted(|m| {
        m.emit_i_move(ArgVal::xreg(1).r#as(), ArgVal::yreg(0).r#as());
        m.emit_i_move(ArgVal::yreg(0).r#as(), ArgVal::xreg(2).r#as())
    });
    let expected = gnu_as(&[
        "mov r10, qword ptr [rbx+8]".into(),
        "mov qword ptr [rsp], r10".into(),
        "mov qword ptr [rbx+16], r10".into(),
    ]);
    if let Some(expected) = expected {
        assert_eq!(bytes, expected);
    }
}

fn asm(lines: &[&str]) -> Option<Vec<u8>> {
    gnu_as(&lines.iter().map(|line| (*line).into()).collect::<Vec<_>>())
}

// No instruction loads two X/Y slots, or the two words of a cell or a tuple, as 16 bytes, whatever
// the relation of its operands: both sources are read before a slot is written, and every value
// stays in the register cache for the next instruction.
#[test]
fn slot_pairs_move_word_by_word() {
    let (x, y) = (ArgVal::xreg, ArgVal::yreg);
    let check = |emit: &dyn Fn(&mut BeamModuleAssembler), expected: &[&str]| {
        if let Some(expected_bytes) = asm(expected) {
            assert_eq!(emitted(emit), expected_bytes, "{expected:?}");
        }
    };
    let load_x1_x2 = ["mov rdi, qword ptr [rbx+8]", "mov rsi, qword ptr [rbx+16]"];
    // Overlapping, reversed and Y destinations.
    for (dst1, dst2, store1, store2) in [
        (x(2), x(3), "[rbx+16]", "[rbx+24]"),
        (x(1), x(0), "[rbx+8]", "[rbx]"),
        (y(0), y(1), "[rsp]", "[rsp+8]"),
    ] {
        let store1 = format!("mov qword ptr {store1}, rdi");
        let store2 = format!("mov qword ptr {store2}, rsi");
        check(
            &|m| m.emit_move_two_words(x(1).r#as(), dst1.r#as(), x(2).r#as(), dst2.r#as()),
            &[load_x1_x2[0], load_x1_x2[1], &store1, &store2],
        );
    }
    check(
        &|m| m.emit_swap(x(1).r#as(), x(2).r#as()),
        &[
            load_x1_x2[0],
            load_x1_x2[1],
            "mov qword ptr [rbx+16], rdi",
            "mov qword ptr [rbx+8], rsi",
        ],
    );
    check(
        &|m| m.emit_put_cons(x(2).r#as(), x(1).r#as()),
        &[
            "mov rdi, qword ptr [rbx+16]",
            "mov rsi, qword ptr [rbx+8]",
            "mov qword ptr [r15], rdi",
            "mov qword ptr [r15+8], rsi",
            "lea rsi, [r15+1]",
        ],
    );
    // {x2, y0, y1}: the pair starts at the second element.
    check(
        &|m| {
            m.emit_put_tuple2(
                x(0).r#as(),
                ArgVal::word(3 << 6).r#as(),
                &[x(2), y(0), y(1)],
            )
        },
        &[
            "mov qword ptr [r15], 192",
            "mov rdi, qword ptr [rbx+16]",
            "mov qword ptr [r15+8], rdi",
            "mov rdi, qword ptr [rsp]",
            "mov rsi, qword ptr [rsp+8]",
            "mov qword ptr [r15+16], rdi",
            "mov qword ptr [r15+24], rsi",
            "lea r10, [r15+2]",
            "add r15, 32",
            "mov qword ptr [rbx], r10",
        ],
    );
    // The words of a cell or a tuple, for adjacent and reversed destinations.
    for (dst1, dst2, store1, store2) in [
        (x(1), x(2), "[rbx+8]", "[rbx+16]"),
        (x(2), x(1), "[rbx+16]", "[rbx+8]"),
    ] {
        let store = |to: &str, from: &str| format!("mov qword ptr {to}, {from}");
        check(
            &|m| m.emit_get_list(x(0).r#as(), dst1.r#as(), dst2.r#as()),
            &[
                "mov rdi, qword ptr [rbx]",
                "mov rsi, qword ptr [rdi-1]",
                "mov rdx, qword ptr [rdi+7]",
                &store(store1, "rsi"),
                &store(store2, "rdx"),
            ],
        );
        check(
            &|m| {
                m.emit_get_two_tuple_elements(
                    x(0).r#as(),
                    ArgVal::word(8).r#as(),
                    dst1.r#as(),
                    dst2.r#as(),
                )
            },
            &[
                "mov rdi, qword ptr [rsi+6]",
                "mov rdx, qword ptr [rsi+14]",
                &store(store1, "rdi"),
                &store(store2, "rdx"),
            ],
        );
    }
    // A swap leaves both slots cached: the second one swaps the names of the registers, and the
    // constructor stores from them.
    check(
        &|m| {
            m.emit_swap(x(1).r#as(), x(2).r#as());
            m.emit_swap(x(1).r#as(), x(2).r#as());
            m.emit_put_cons(x(1).r#as(), x(2).r#as())
        },
        &[
            load_x1_x2[0],
            load_x1_x2[1],
            "mov qword ptr [rbx+16], rdi",
            "mov qword ptr [rbx+8], rsi",
            "mov qword ptr [rbx+16], rsi",
            "mov qword ptr [rbx+8], rdi",
            "mov qword ptr [r15], rdi",
            "mov qword ptr [r15+8], rsi",
            "lea rsi, [r15+1]",
        ],
    );
    // One value cached in either scratch register: the other is loaded into the free one.
    check(
        &|m| {
            m.mov_arg_to_reg(ARG1, x(2));
            m.emit_swap(x(1).r#as(), x(2).r#as());
        },
        &[
            "mov rdi, qword ptr [rbx+16]",
            "mov rsi, qword ptr [rbx+8]",
            "mov qword ptr [rbx+16], rsi",
            "mov qword ptr [rbx+8], rdi",
        ],
    );
    check(
        &|m| {
            m.mov_arg_to_reg(ARG2, x(1));
            m.emit_swap(x(1).r#as(), x(2).r#as());
        },
        &[
            "mov rsi, qword ptr [rbx+8]",
            "mov rdi, qword ptr [rbx+16]",
            "mov qword ptr [rbx+16], rsi",
            "mov qword ptr [rbx+8], rdi",
        ],
    );
}

fn dump_blocks(op: &str) -> Option<Vec<Vec<String>>> {
    let dumps = MODULES
        .iter()
        .map(|m| erts_dump(m))
        .collect::<Option<Vec<_>>>()?;
    let mut blocks: Vec<Vec<String>> = dumps.iter().flat_map(|d| full_op_blocks(d, op)).collect();
    if let Some(dump) = crate::x86::jdump::generated_misc_emitters_dump() {
        blocks.extend(full_op_blocks(&dump, op));
    }
    Some(blocks)
}

fn full_op_blocks(dump: &str, op: &str) -> Vec<Vec<String>> {
    let is_requested_op = |name: &str| {
        let prefix_match = name == op || name.starts_with(&format!("{op}_"));
        prefix_match
            && !matches!(
                (op, name),
                ("is_eq", name) if name.starts_with("is_eq_exact_")
            )
            && !matches!(
                (op, name),
                ("is_ne", name) if name.starts_with("is_ne_exact_")
            )
            && !matches!(
                (op, name),
                ("is_ge", name) if name.starts_with("is_ge_ge_") || name.starts_with("is_ge_lt_")
            )
            && !matches!(
                (op, name),
                ("i_get", name) if name.starts_with("i_get_hash_")
                    || name.starts_with("i_get_map_")
                    || name.starts_with("i_get_tuple_")
            )
    };
    let is_header = |line: &str| {
        line.strip_prefix("# ").is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        })
    };
    let mut blocks = Vec::new();
    let mut current: Option<Vec<String>> = None;
    for line in dump.lines() {
        if is_header(line) {
            blocks.extend(current.take());
            let name = line.strip_prefix("# ").unwrap();
            if is_requested_op(name) {
                current = Some(Vec::new());
            }
        } else if let Some(block) = current.as_mut()
            && !line.starts_with('#')
        {
            block.push(line.trim().to_owned());
        }
    }
    blocks.extend(current);
    blocks
}

fn parse_mem(operand: &str) -> Option<(&str, i32)> {
    let start = operand.find('[')? + 1;
    let end = operand[start..].find(']')? + start;
    let inner = &operand[start..end];
    let (base, disp) = if let Some((base, disp)) = inner.split_once('+') {
        (base, disp.parse::<i32>().ok()?)
    } else if let Some((base, disp)) = inner.split_once('-') {
        (base, -disp.parse::<i32>().ok()?)
    } else {
        (inner, 0)
    };
    Some((base, disp))
}

fn arg_slot(operand: &str) -> Option<ArgVal> {
    let (base, disp) = parse_mem(operand)?;
    if disp < 0 || disp % 8 != 0 {
        return None;
    }
    match base {
        "rbx" => Some(ArgVal::xreg((disp / 8) as u32)),
        "rsp" => Some(ArgVal::yreg((disp / 8) as u32)),
        _ => None,
    }
}

fn source_slot(block: &[String]) -> Option<ArgVal> {
    for line in block {
        let Some((_, rhs)) = line.split_once(", ") else {
            continue;
        };
        if let Some(arg) = arg_slot(rhs) {
            return Some(arg);
        }
    }
    block.iter().find_map(|line| arg_slot(line))
}

fn stored_slots(block: &[String]) -> Vec<ArgVal> {
    block
        .iter()
        .filter_map(|line| {
            let (lhs, _) = line.split_once(", ")?;
            (lhs.starts_with("mov qword ptr [")
                || lhs.starts_with("movups xmmword ptr [")
                || lhs.starts_with("vmovups xmmword ptr ["))
            .then(|| arg_slot(lhs))
            .flatten()
        })
        .collect()
}

fn put_cons_args(block: &[String]) -> Option<(ArgVal, ArgVal)> {
    let mut regs = std::collections::HashMap::<String, ArgVal>::new();
    let mut vector = None;
    let mut values = [None, None];
    for line in block {
        if let Some(rest) = line.strip_prefix("mov ") {
            if let Some((dst, src)) = rest.split_once(", ") {
                if let Some(arg) = arg_slot(src) {
                    regs.insert(dst.to_owned(), arg);
                } else if let Some(value) = src.parse::<i64>().ok().map(|v| ArgVal::immed(v as u64))
                {
                    regs.insert(dst.to_owned(), value);
                } else if let Some(value) = regs.get(src).copied() {
                    regs.insert(dst.to_owned(), value);
                }
                if let Some(("r15", offset)) = parse_mem(dst)
                    && (0..=8).contains(&offset)
                    && offset % 8 == 0
                {
                    let index = (offset / 8) as usize;
                    values[index] = src
                        .parse::<i64>()
                        .ok()
                        .map(|v| ArgVal::immed(v as u64))
                        .or_else(|| regs.get(src).copied());
                }
            }
        } else if line.starts_with("vmovups xmm0, xmmword ptr ")
            || line.starts_with("movups xmm0, xmmword ptr ")
        {
            let (_, src) = line.split_once(", ")?;
            let first = arg_slot(src)?;
            vector = Some((first, increment_slot(first, 1)?));
        } else if line.starts_with("vpermilpd xmm0, xmmword ptr ") {
            let (_, src) = line.split_once(", ")?;
            let first = arg_slot(src)?;
            vector = Some((increment_slot(first, 1)?, first));
        } else if line.starts_with("vmovups xmmword ptr [r15")
            || line.starts_with("movups xmmword ptr [r15")
        {
            let (dst, _) = line.split_once(", ")?;
            if let Some(("r15", 0)) = parse_mem(dst) {
                values = [Some(vector?.0), Some(vector?.1)];
            }
        }
    }
    Some((values[0]?, values[1]?))
}

fn put_tuple2_args(block: &[String]) -> Option<(ArgVal, u64, Vec<ArgVal>)> {
    let mut regs = std::collections::HashMap::<String, ArgVal>::new();
    let mut vector = None;
    let mut arity_word = None;
    let mut args = Vec::new();
    let mut dst = None;
    for line in block {
        if let Some(rest) = line.strip_prefix("mov ") {
            let (lhs, rhs) = rest.split_once(", ")?;
            if let Some(("r15", offset)) = parse_mem(lhs) {
                if offset == 0 {
                    arity_word = rhs.parse::<u64>().ok();
                } else if offset >= 8 && offset % 8 == 0 {
                    let index = (offset / 8 - 1) as usize;
                    if args.len() <= index {
                        args.resize(index + 1, None);
                    }
                    args[index] = rhs
                        .parse::<i64>()
                        .ok()
                        .map(|v| ArgVal::immed(v as u64))
                        .or_else(|| regs.get(rhs).copied());
                }
            } else if let Some(arg) = arg_slot(rhs) {
                regs.insert(lhs.to_owned(), arg);
            } else if let Some(value) = rhs.parse::<i64>().ok().map(|v| ArgVal::immed(v as u64)) {
                regs.insert(lhs.to_owned(), value);
            } else if let Some(value) = regs.get(rhs).copied() {
                regs.insert(lhs.to_owned(), value);
            }
            if let Some(arg) = arg_slot(lhs) {
                dst = Some(arg);
            }
        } else if line.starts_with("vmovups xmm0, xmmword ptr ")
            || line.starts_with("movups xmm0, xmmword ptr ")
        {
            let (_, src) = line.split_once(", ")?;
            let first = arg_slot(src)?;
            vector = Some((first, increment_slot(first, 1)?));
        } else if line.starts_with("vpermilpd xmm0, xmmword ptr ") {
            let (_, src) = line.split_once(", ")?;
            let first = arg_slot(src)?;
            vector = Some((increment_slot(first, 1)?, first));
        } else if line.starts_with("vmovups xmmword ptr [r15")
            || line.starts_with("movups xmmword ptr [r15")
        {
            let (lhs, _) = line.split_once(", ")?;
            let (base, offset) = parse_mem(lhs)?;
            if base == "r15" {
                let first = (offset / 8).checked_sub(1)? as usize;
                if first + 1 < args.len() {
                    let pair = vector?;
                    args[first] = Some(pair.0);
                    args[first + 1] = Some(pair.1);
                }
            }
        }
    }
    let arity_word = arity_word?;
    let arity = (arity_word >> 6) as usize;
    let args = args.into_iter().collect::<Option<Vec<_>>>()?;
    (args.len() == arity).then_some((dst?, arity_word, args))
}

fn increment_slot(arg: ArgVal, words: i32) -> Option<ArgVal> {
    match arg {
        ArgVal {
            ty: Type::XReg,
            val: index,
        } => u32::try_from(index as i64 + i64::from(words))
            .ok()
            .map(ArgVal::xreg),
        ArgVal {
            ty: Type::YReg,
            val: index,
        } => u32::try_from(index as i64 + i64::from(words))
            .ok()
            .map(ArgVal::yreg),
        _ => None,
    }
}

fn destination_pair(block: &[String]) -> Option<(ArgVal, ArgVal)> {
    let stored = stored_slots(block);
    if stored.len() >= 2 {
        return Some((stored[0], stored[1]));
    }
    let first = *stored.first()?;
    if block.iter().any(|line| line.contains("vpermilpd")) {
        Some((increment_slot(first, 1)?, first))
    } else {
        Some((first, increment_slot(first, 1)?))
    }
}

fn tuple_element_offset(block: &[String]) -> Option<i32> {
    for line in block {
        let (_, rhs) = line.split_once(", ").unwrap_or(("", line.as_str()));
        let Some((base, disp)) = parse_mem(rhs) else {
            continue;
        };
        if base == "rsi" {
            return disp.checked_add(i32::from(TAG_PRIMARY_BOXED));
        }
    }
    None
}

fn cmp_immediates(block: &[String]) -> Vec<u64> {
    block
        .iter()
        .filter_map(|line| line.strip_prefix("cmp ")?.split_once(", ")?.1.parse().ok())
        .collect()
}

fn jump_target(line: &str) -> Option<&str> {
    let mut words = line.split_whitespace();
    let first = words.next()?;
    let instruction = if first == "short" || first == "long" {
        words.next()?
    } else {
        first
    };
    if !instruction.starts_with('j') {
        return None;
    }
    let target = line.split_whitespace().last()?.trim_end_matches(',');
    (target.starts_with('L') || target.starts_with("label_")).then_some(target)
}

fn external_labels(block: &[String]) -> Vec<String> {
    let defined: std::collections::HashSet<&str> = block
        .iter()
        .filter_map(|line| line.strip_suffix(':'))
        .collect();
    let mut labels = Vec::new();
    for target in block.iter().filter_map(|line| jump_target(line)) {
        if !defined.contains(target) && !labels.iter().any(|label| label == target) {
            labels.push(target.to_owned());
        }
    }
    labels
}

fn assert_block_matches(block: &[String], emit: impl FnOnce(&mut BeamModuleAssembler)) -> bool {
    assert_block_matches_with_labels(block, |m, _| emit(m))
}

fn assert_block_matches_with_labels(
    block: &[String],
    emit: impl FnOnce(&mut BeamModuleAssembler, &[u32]),
) -> bool {
    let Some((expected, label_count)) = expected_block_bytes(block) else {
        return false;
    };
    emitted_with_labels(label_count, emit).is_some_and(|ours| ours == expected)
}

/// erts' 16-byte pair moves as the word moves Arinsal emits for them
/// (docs/runtime/jit-slot-pair-moves.md): `vmovups xmm0, [src]` / `vpermilpd xmm0, [src], 1`
/// followed by `vmovups [dst], xmm0`. Every other line stays as erts dumped it.
fn pair_moves_as_words(block: &[String]) -> Vec<String> {
    let pair = |lines: &[String]| -> Option<[String; 4]> {
        let [load, store] = lines else { return None };
        let reversed = load.starts_with("vpermilpd xmm0, ");
        let load = load
            .strip_prefix("vpermilpd xmm0, ")
            .and_then(|src| src.strip_suffix(", 1"))
            .or_else(|| load.strip_prefix("vmovups xmm0, "))?;
        let store = store.strip_prefix("vmovups ")?.strip_suffix(", xmm0")?;
        let (src, src_disp) = parse_mem(load)?;
        let (dst, dst_disp) = parse_mem(store)?;
        // The scratch registers of erts' own word-by-word form of each instruction.
        let (first, second) = match (src, dst) {
            ("rdi", _) => ("rsi", "rdx"),
            ("rsi", _) => ("rdi", "rdx"),
            _ => ("rdi", "rsi"),
        };
        let word = |base: &str, disp: i32| format!("qword ptr [{base}{disp:+}]");
        let load1 = format!("mov {first}, {}", word(src, src_disp));
        let load2 = format!("mov {second}, {}", word(src, src_disp + 8));
        let store1 = format!("mov {}, {first}", word(dst, dst_disp));
        let store2 = format!("mov {}, {second}", word(dst, dst_disp + 8));
        Some(match (reversed, dst == "r15") {
            (false, _) => [load1, load2, store1, store2],
            // A constructor reads its operands in the order of its words, any other move in the
            // order of its sources.
            (true, true) => [
                format!("mov {first}, {}", word(src, src_disp + 8)),
                format!("mov {second}, {}", word(src, src_disp)),
                store1,
                store2,
            ],
            (true, false) => [
                load1,
                load2,
                format!("mov {}, {first}", word(dst, dst_disp + 8)),
                format!("mov {}, {second}", word(dst, dst_disp)),
            ],
        })
    };
    let mut lines = Vec::new();
    let mut index = 0;
    while index < block.len() {
        if let Some(words) = block.get(index..index + 2).and_then(pair) {
            lines.extend(words);
            index += 2;
        } else {
            lines.push(block[index].clone());
            index += 1;
        }
    }
    lines
}

fn expected_block_bytes(block: &[String]) -> Option<(Vec<u8>, usize)> {
    const FILLER: usize = 48;
    let labels = external_labels(block);
    let defined: std::collections::HashSet<&str> = block
        .iter()
        .filter_map(|line| line.strip_suffix(':'))
        .collect();
    let mut expected_lines: Vec<String> = pair_moves_as_words(block)
        .iter()
        .map(|line| crate::x86::jdump::erts_to_arinsal(line))
        .collect();
    for line in &mut expected_lines {
        if let Some(target) = line.strip_prefix("call ") {
            if target.parse::<u64>().is_ok() {
                *line = ".byte 0x40, 0xe8, 0, 0, 0, 0".to_owned();
            } else if (target.starts_with('L') || target.starts_with("label_"))
                && !defined.contains(target)
            {
                *line = ".byte 0xe8, 0, 0, 0, 0".to_owned();
            }
        }
    }
    for (index, label) in labels.iter().enumerate() {
        let replacement = format!("fail{index}");
        for line in &mut expected_lines {
            *line = line.replace(label, &replacement);
            if let Some(instruction) = line
                .strip_prefix("short ")
                .or_else(|| line.strip_prefix("long "))
                .filter(|instruction| instruction.starts_with('j'))
            {
                *line = instruction.to_owned();
            }
        }
    }
    for (index, _) in labels.iter().enumerate() {
        expected_lines.extend(std::iter::repeat_n("mov r10, r10".to_owned(), FILLER));
        expected_lines.push(format!("fail{index}:"));
    }
    Some((gnu_as(&expected_lines)?, labels.len()))
}

fn emitted_with_labels(
    label_count: usize,
    emit: impl FnOnce(&mut BeamModuleAssembler, &[u32]),
) -> Option<Vec<u8>> {
    const FILLER: usize = 48;
    let addresses = vec![Some(0x1000); super::super::beam_asm_global::GLOBAL_LABELS.len()];
    let mut m = BeamModuleAssembler::with_fragment_addresses(4, addresses);
    let fail_labels: Vec<u32> = (1..=label_count as u32).collect();
    emit(&mut m, &fail_labels);
    for index in 0..label_count {
        for _ in 0..FILLER {
            m.asm.emit(|e| e.mov_rr(TMP1, TMP1));
        }
        let label = m.resolve_beam_label(ArgVal::label(index as u32 + 1).r#as());
        m.asm.bind(label);
    }
    Some(m.asm.a.bytes(Section::Code).to_vec())
}

fn assert_source_op_matches(op: &str, emit: impl Fn(&mut BeamModuleAssembler, &[String], ArgVal)) {
    let Some(blocks) = dump_blocks(op) else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let matched = blocks.iter().any(|block| {
        let Some(src) = source_slot(block) else {
            return false;
        };
        assert_block_matches(block, |m| emit(m, block, src))
    });
    assert!(matched, "no byte-identical erts dump block for {op}");
}

fn assert_source_pair_op_matches(
    op: &str,
    emit: impl Fn(&mut BeamModuleAssembler, &[String], ArgVal, ArgVal, ArgVal),
) {
    let Some(blocks) = dump_blocks(op) else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let matched = blocks.iter().any(|block| {
        let Some(src) = source_slot(block) else {
            return false;
        };
        let Some((dst1, dst2)) = destination_pair(block) else {
            return false;
        };
        assert_block_matches(block, |m| emit(m, block, src, dst1, dst2))
    });
    assert!(matched, "no byte-identical erts dump block for {op}");
}

const TYPE_VARIANTS: [u16; 20] = [
    type_id::ANY,
    type_id::ATOM,
    type_id::BITSTRING,
    type_id::CONS,
    type_id::FLOAT,
    type_id::FUN,
    type_id::INTEGER,
    type_id::MAP,
    type_id::NIL,
    type_id::PID,
    type_id::PORT,
    type_id::REFERENCE,
    type_id::TUPLE,
    type_id::RECORD,
    type_id::ALWAYS_BOXED,
    type_id::INTEGER | type_id::ALWAYS_BOXED,
    type_id::ATOM | type_id::ALWAYS_BOXED,
    type_id::BITSTRING | type_id::ALWAYS_BOXED,
    type_id::PID | type_id::ALWAYS_BOXED,
    type_id::PORT | type_id::ALWAYS_BOXED,
];

fn test_types() -> Vec<ArgType> {
    let mut types = TYPE_VARIANTS
        .into_iter()
        .map(|union_bits| ArgType {
            union_bits,
            ..ArgType::ANY
        })
        .collect::<Vec<_>>();
    types.push(ArgType {
        union_bits: type_id::INTEGER,
        min: Some(-100),
        max: Some(100),
        unit: 1,
    });
    types
}

fn typed_pair_dump_matches(
    op: &str,
    emit: impl Fn(&mut BeamModuleAssembler, u32, ArgVal, ArgVal),
) -> bool {
    let Some(blocks) = dump_blocks(op) else {
        return false;
    };
    for block in blocks.iter().filter(|block| !block.is_empty()).take(40) {
        let (Some(lhs), Some(rhs)) = (
            tracked_source_for_register(block, "rdi"),
            tracked_source_for_register(block, "rsi"),
        ) else {
            continue;
        };
        let labels = external_labels(block);
        if labels.len() != 1 {
            continue;
        }
        let Some((expected, label_count)) = expected_block_bytes(block) else {
            continue;
        };
        let types = test_types();
        for lhs_type in &types {
            for rhs_type in &types {
                let (lhs_type, rhs_type) = (*lhs_type, *rhs_type);
                let ours = emitted_with_labels(label_count, |m, fail| {
                    let [fail] = fail else {
                        unreachable!("expected one comparison failure label");
                    };
                    let lhs = m.typed_arg(lhs, lhs_type);
                    let rhs = m.typed_arg(rhs, rhs_type);
                    emit(m, *fail, lhs, rhs)
                });
                if ours.as_deref() == Some(expected.as_slice()) {
                    return true;
                }
            }
        }
    }
    false
}

fn typed_literal_dump_matches(
    op: &str,
    emit: impl Fn(&mut BeamModuleAssembler, u32, ArgVal, ArgVal),
) -> bool {
    let Some(blocks) = dump_blocks(op) else {
        return false;
    };
    for block in blocks.iter().filter(|block| !block.is_empty()).take(80) {
        let Some((src, immediate)) = cmp_memory_immediate(block) else {
            continue;
        };
        let labels = external_labels(block);
        if labels.len() != 1 {
            continue;
        }
        let Some((expected, label_count)) = expected_block_bytes(block) else {
            continue;
        };
        for ty in test_types() {
            let ours = emitted_with_labels(label_count, |m, fail| {
                let [fail] = fail else {
                    unreachable!("expected one comparison failure label");
                };
                let src = m.typed_arg(src, ty);
                emit(m, *fail, src, ArgVal::immed(immediate))
            });
            if ours.as_deref() == Some(expected.as_slice()) {
                return true;
            }
        }
    }
    false
}

fn assert_typed_source_op_matches(
    op: &str,
    emit: impl Fn(&mut BeamModuleAssembler, &[String], u32, ArgVal),
) {
    let Some(blocks) = dump_blocks(op) else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let matched = blocks.iter().any(|block| {
        let Some(src) = source_slot(block) else {
            return false;
        };
        TYPE_VARIANTS.iter().copied().any(|union_bits| {
            let ty = ArgType {
                union_bits,
                ..ArgType::ANY
            };
            assert_block_matches(block, |m| {
                let src = m.typed_arg(src, ty);
                emit(m, block, 1, src)
            })
        })
    });
    assert!(matched, "no byte-identical erts dump block for {op}");
}

fn assert_typed_two_label_op_matches(
    op: &str,
    emit: impl Fn(&mut BeamModuleAssembler, u32, u32, ArgVal, &[u64]),
) {
    let Some(blocks) = dump_blocks(op) else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let matched = blocks.iter().any(|block| {
        let Some(src) = source_slot(block) else {
            return false;
        };
        let immediates = cmp_immediates(block);
        TYPE_VARIANTS.iter().copied().any(|union_bits| {
            let ty = ArgType {
                union_bits,
                ..ArgType::ANY
            };
            assert_block_matches_with_labels(block, |m, labels| {
                debug_assert!(labels.len() == 2, "expected two external failure labels");
                let src = m.typed_arg(src, ty);
                emit(m, labels[0], labels[1], src, &immediates)
            })
        })
    });
    assert!(matched, "no byte-identical erts dump block for {op}");
}

fn mem_operand(text: &str) -> Option<ArgVal> {
    beam_register(&text.replace("xmmword ptr", "qword ptr"))
}

fn assert_matches(block: &[String], ours: Vec<u8>) {
    let text: Vec<String> = pair_moves_as_words(block)
        .iter()
        .map(|l| {
            l.replace("rep stos qword ptr [rdi], rax", "rep stosq")
                .replace("stos qword ptr [rdi], rax", "stosq")
        })
        .collect();
    if let Some(expected) = gnu_as(&text) {
        assert_eq!(ours, expected, "{block:?}");
    }
}

// init_yregs: the Y registers are read back by replaying erts' stores (`rdi` tracking).
#[test]
fn init_yregs_matches_erts_dump() {
    let Some(blocks) = dump_blocks("init_yregs_I") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let mut compared = 0;
    for block in blocks {
        let mut ys = Vec::new();
        let mut rdi = 0u32;
        let mut count = 0u32;
        for line in &block {
            if let Some(rest) = line.strip_prefix("mov qword ptr ") {
                ys.push(
                    beam_register(&format!("qword ptr {}", rest.split_once(", ").unwrap().0))
                        .unwrap(),
                );
            } else if line == "mov rdi, rsp" {
                rdi = 0;
            } else if let Some(mem) = line.strip_prefix("lea rdi, ") {
                let ArgVal {
                    ty: Type::YReg,
                    val: y,
                } = beam_register(mem).unwrap()
                else {
                    panic!()
                };
                rdi = y as u32;
            } else if let Some(n) = line.strip_prefix("add rdi, ") {
                rdi += n.parse::<u32>().unwrap() / 8;
            } else if let Some(n) = line.strip_prefix("mov ecx, ") {
                count = n.parse().unwrap();
            } else if line.starts_with("rep stos") {
                ys.extend((rdi..rdi + count).map(ArgVal::yreg));
                rdi += count;
            } else if line.starts_with("stos") {
                ys.push(ArgVal::yreg(rdi));
                rdi += 1;
            }
        }
        let ys: Vec<u32> = ys
            .into_iter()
            .map(|y| match y {
                ArgVal {
                    ty: Type::YReg,
                    val: y,
                } => y as u32,
                _ => panic!(),
            })
            .collect();
        let args: Vec<ArgVal> = ys.iter().map(|y| ArgVal::yreg(*y)).collect();
        let size = ArgVal::word(args.len() as u64);
        assert_matches(&block, emitted(|m| m.emit_init_yregs(size.r#as(), &args)));
        compared += 1;
    }
    assert!(compared > 50, "compared {compared}");
}

// move_two_words and swap: erts' `vmovups`/`vpermilpd` pairs, compared as word moves.
#[test]
fn move_two_words_and_swap_match_erts_dump() {
    let (Some(moves), Some(swaps)) = (dump_blocks("move_two_words_sdsd"), dump_blocks("swap_dd"))
    else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    if !BeamAssembler::has_cpu_feature(CpuFeature::Avx) {
        return;
    }
    let next = |arg: ArgVal| match arg {
        ArgVal {
            ty: Type::XReg,
            val: i,
        } => ArgVal::xreg((i + 1) as u32),
        ArgVal {
            ty: Type::YReg,
            val: i,
        } => ArgVal::yreg((i + 1) as u32),
        other => other,
    };
    let mut compared = 0;
    for block in moves {
        let [load, store] = block.as_slice() else {
            continue;
        };
        let src = load
            .split_once(", ")
            .and_then(|(_, m)| mem_operand(m.trim_end_matches(", 1")));
        let dst = store
            .strip_prefix("vmovups ")
            .and_then(|rest| mem_operand(rest.split_once(", ")?.0));
        let (Some(src), Some(dst)) = (src, dst) else {
            continue;
        };
        let ours = if load.starts_with("vpermilpd") {
            emitted(|m| {
                m.emit_move_two_words(src.r#as(), next(dst).r#as(), next(src).r#as(), dst.r#as())
            })
        } else {
            emitted(|m| {
                m.emit_move_two_words(src.r#as(), dst.r#as(), next(src).r#as(), next(dst).r#as())
            })
        };
        assert_matches(&block, ours);
        compared += 1;
    }
    for block in swaps {
        let operands = match block.as_slice() {
            [load, _] if load.starts_with("vpermilpd ") => {
                let r = load
                    .split_once(", ")
                    .and_then(|(_, m)| mem_operand(m.trim_end_matches(", 1")));
                r.map(|r| (r, next(r)))
            }
            [l1, l2, _, _] => l1
                .strip_prefix("mov rdi, ")
                .and_then(beam_register)
                .zip(l2.strip_prefix("mov rsi, ").and_then(beam_register)),
            _ => None,
        };
        let Some((r1, r2)) = operands else { continue };
        assert_matches(&block, emitted(|m| m.emit_swap(r1.r#as(), r2.r#as())));
        compared += 1;
    }
    assert!(compared > 100, "compared {compared}");
}

#[test]
fn list_tuple_and_constructor_emitters_match_erts_dumps() {
    assert_source_op_matches("get_hd_Sd", |m, block, src| {
        let Some(dst) = stored_slots(block).first().copied() else {
            unreachable!("head destination missing");
        };
        m.emit_get_hd(src.r#as(), dst.r#as())
    });
    assert_source_op_matches("get_tl_Sd", |m, block, src| {
        let Some(dst) = stored_slots(block).first().copied() else {
            unreachable!("tail destination missing");
        };
        m.emit_get_tl(src.r#as(), dst.r#as())
    });
    assert_source_pair_op_matches("get_list_Sdd", |m, _, src, hd, tl| {
        m.emit_get_list(src.r#as(), hd.r#as(), tl.r#as())
    });
    assert_source_op_matches("load_tuple_ptr_s", |m, _, src| {
        m.emit_load_tuple_ptr(src.r#as())
    });
    assert_source_pair_op_matches("is_nonempty_list_get_list_fSdd", |m, _, src, hd, tl| {
        m.emit_is_nonempty_list_get_list(ArgLabel::new(1), src.r#as(), hd.r#as(), tl.r#as())
    });
    assert_source_op_matches("is_nonempty_list_get_hd_fSd", |m, block, src| {
        let Some(dst) = stored_slots(block).first().copied() else {
            unreachable!("head destination missing");
        };
        m.emit_is_nonempty_list_get_hd(ArgLabel::new(1), src.r#as(), dst.r#as())
    });
    assert_source_op_matches("is_nonempty_list_get_tl_fSd", |m, block, src| {
        let Some(dst) = stored_slots(block).first().copied() else {
            unreachable!("tail destination missing");
        };
        m.emit_is_nonempty_list_get_tl(ArgLabel::new(1), src.r#as(), dst.r#as())
    });

    let Some(blocks) = dump_blocks("i_get_tuple_element_sPS") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let matched = blocks.iter().any(|block| {
        let Some(offset) = tuple_element_offset(block) else {
            return false;
        };
        let Some(dst) = stored_slots(block).first().copied() else {
            return false;
        };
        assert_block_matches(block, |m| {
            m.emit_i_get_tuple_element(
                ArgVal::xreg(0).r#as(),
                ArgVal::word(offset as u64).r#as(),
                dst.r#as(),
            )
        })
    });
    assert!(
        matched,
        "no byte-identical erts dump block for i_get_tuple_element"
    );

    let Some(blocks) = dump_blocks("get_tuple_element_swap_sPdd") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let matched = blocks.iter().any(|block| {
        let Some(offset) = tuple_element_offset(block) else {
            return false;
        };
        let slots = stored_slots(block);
        let [dst, other_dst, ..] = slots.as_slice() else {
            return false;
        };
        assert_block_matches(block, |m| {
            m.emit_get_tuple_element_swap(
                ArgVal::xreg(0).r#as(),
                ArgVal::word(offset as u64).r#as(),
                dst.r#as(),
                other_dst.r#as(),
            )
        })
    });
    assert!(
        matched,
        "no byte-identical erts dump block for get_tuple_element_swap"
    );

    assert_source_pair_op_matches(
        "get_two_tuple_elements_sPSS",
        |m, block, src, dst1, dst2| {
            let offset = tuple_element_offset(block).expect("tuple field offset not found");
            m.emit_get_two_tuple_elements(
                src.r#as(),
                ArgVal::word(offset as u64).r#as(),
                dst1.r#as(),
                dst2.r#as(),
            )
        },
    );

    let Some(blocks) = dump_blocks("put_cons_ss") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let matched = blocks.iter().any(|block| {
        let Some((hd, tl)) = put_cons_args(block) else {
            return false;
        };
        assert_block_matches(block, |m| m.emit_put_cons(hd.r#as(), tl.r#as()))
    });
    assert!(matched, "no byte-identical erts dump block for put_cons");

    let Some(blocks) = dump_blocks("put_tuple2_SA") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let matched = blocks.iter().any(|block| {
        let Some((dst, arity_word, args)) = put_tuple2_args(block) else {
            return false;
        };
        assert_block_matches(block, |m| {
            m.emit_put_tuple2(dst.r#as(), ArgVal::word(arity_word).r#as(), &args)
        })
    });
    assert!(matched, "no byte-identical erts dump block for put_tuple2");
}

#[test]
fn remaining_misc_emitters_match_erts_dumps() {
    crate::init_test_runtime();
    if erts_dump("lists").is_none() {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    }

    assert!(typed_literal_dump_matches(
        "is_eq_exact",
        |m, fail, src, rhs| { m.emit_is_eq_exact(ArgVal::label(fail), src, rhs) }
    ));
    assert!(typed_literal_dump_matches(
        "is_ne_exact",
        |m, fail, src, rhs| { m.emit_is_ne_exact(ArgVal::label(fail), src, rhs) }
    ));
    assert!(typed_pair_dump_matches("is_eq", |m, fail, lhs, rhs| {
        m.emit_is_eq(ArgVal::label(fail), lhs, rhs)
    }));
    assert!(typed_pair_dump_matches("is_ne", |m, fail, lhs, rhs| {
        m.emit_is_ne(ArgVal::label(fail), lhs, rhs)
    }));
    assert!(typed_pair_dump_matches("is_lt", |m, fail, lhs, rhs| {
        m.emit_is_lt(ArgVal::label(fail), lhs, rhs)
    }));
    assert!(typed_pair_dump_matches("is_ge", |m, fail, lhs, rhs| {
        m.emit_is_ge(ArgVal::label(fail), lhs, rhs)
    }));

    let ge_lt_blocks = dump_blocks("is_ge_lt").unwrap();
    let ge_lt_matched = ge_lt_blocks.iter().any(|block| {
        let (Some(src), Some(min), Some(max)) = (
            tracked_source_for_register(block, "rdi"),
            immediate_move(block, "esi"),
            immediate_move(block, "edx"),
        ) else {
            return false;
        };
        let labels = external_labels(block);
        if labels.len() != 2 {
            return false;
        }
        let Some((expected, label_count)) = expected_block_bytes(block) else {
            return false;
        };
        test_types().into_iter().any(|ty| {
            emitted_with_labels(label_count, |m, fail| {
                let [fail1, fail2] = fail else {
                    unreachable!("expected two range failure labels");
                };
                let src = m.typed_arg(src, ty);
                m.emit_is_ge_lt(
                    ArgVal::label(*fail1),
                    ArgVal::label(*fail2),
                    src,
                    ArgVal::immed(min),
                    ArgVal::immed(max),
                )
            })
            .is_some_and(|ours| ours == expected)
        })
    });
    assert!(
        ge_lt_matched,
        "no byte-identical erts dump block for is_ge_lt"
    );

    let ge_ge_blocks = dump_blocks("is_ge_ge").unwrap();
    let ge_ge_matched = ge_ge_blocks.iter().any(|block| {
        let (Some(src), Some(min), Some(diff)) = (
            tracked_source_for_register(block, "rax"),
            block
                .iter()
                .find_map(|line| line.strip_prefix("sub rax, ")?.parse().ok()),
            block
                .iter()
                .find_map(|line| line.strip_prefix("cmp rax, ")?.parse().ok()),
        ) else {
            return false;
        };
        let labels = external_labels(block);
        if labels.len() != 2 {
            return false;
        }
        let Some((expected, label_count)) = expected_block_bytes(block) else {
            return false;
        };
        test_types().into_iter().any(|ty| {
            emitted_with_labels(label_count, |m, fail| {
                let [fail1, fail2] = fail else {
                    unreachable!("expected two range failure labels");
                };
                let src = m.typed_arg(src, ty);
                m.emit_is_ge_ge(
                    ArgVal::label(*fail1),
                    ArgVal::label(*fail2),
                    src,
                    ArgVal::immed(min),
                    ArgVal::immed(min.wrapping_add(diff)),
                )
            })
            .is_some_and(|ours| ours == expected)
        })
    });
    assert!(
        ge_ge_matched,
        "no byte-identical erts dump block for is_ge_ge"
    );

    let int_ge_blocks = dump_blocks("is_int_ge").unwrap();
    let int_ge_matched = int_ge_blocks.iter().any(|block| {
        let (Some(src), Some(min)) = (
            tracked_source_for_register(block, "rcx"),
            block
                .iter()
                .find_map(|line| line.strip_prefix("cmp rcx, ")?.parse().ok()),
        ) else {
            return false;
        };
        let labels = external_labels(block);
        if labels.len() != 1 {
            return false;
        }
        let Some((expected, label_count)) = expected_block_bytes(block) else {
            return false;
        };
        test_types().into_iter().any(|ty| {
            emitted_with_labels(label_count, |m, fail| {
                let [fail] = fail else {
                    unreachable!("expected one integer failure label");
                };
                let src = m.typed_arg(src, ty);
                m.emit_is_int_ge(ArgVal::label(*fail), src, ArgVal::immed(min))
            })
            .is_some_and(|ours| ours == expected)
        })
    });
    assert!(
        int_ge_matched,
        "no byte-identical erts dump block for is_int_ge"
    );

    let int_range_blocks = dump_blocks("is_int_in_range").unwrap();
    let int_range_matched = int_range_blocks.iter().any(|block| {
        let (Some(src), Some(min), Some(diff)) = (
            tracked_source_for_register(block, "rax"),
            block
                .iter()
                .find_map(|line| line.strip_prefix("sub rax, ")?.parse().ok()),
            block
                .iter()
                .find_map(|line| line.strip_prefix("cmp rax, ")?.parse().ok()),
        ) else {
            return false;
        };
        let labels = external_labels(block);
        if labels.len() != 1 {
            return false;
        }
        let Some((expected, label_count)) = expected_block_bytes(block) else {
            return false;
        };
        test_types().into_iter().any(|ty| {
            emitted_with_labels(label_count, |m, fail| {
                let [fail] = fail else {
                    unreachable!("expected one range failure label");
                };
                let src = m.typed_arg(src, ty);
                m.emit_is_int_in_range(
                    ArgVal::label(*fail),
                    src,
                    ArgVal::immed(min),
                    ArgVal::immed(min.wrapping_add(diff)),
                )
            })
            .is_some_and(|ours| ours == expected)
        })
    });
    assert!(
        int_range_matched,
        "no byte-identical erts dump block for is_int_in_range"
    );

    let range_blocks = dump_blocks("is_in_range").unwrap();
    let range_matched = range_blocks.iter().any(|block| {
        let Some(src) = tracked_source_for_register(block, "rdi") else {
            return false;
        };
        let bounds: Vec<u64> = block
            .iter()
            .filter_map(|line| line.strip_prefix("cmp rdi, ")?.parse().ok())
            .collect();
        let [min, max, ..] = bounds.as_slice() else {
            return false;
        };
        let labels = external_labels(block);
        if !(labels.len() == 1 || labels.len() == 2) {
            return false;
        }
        let Some((expected, label_count)) = expected_block_bytes(block) else {
            return false;
        };
        test_types().into_iter().any(|ty| {
            emitted_with_labels(label_count, |m, fail| {
                let (small_fail, large_fail) = match fail {
                    [only] => (*only, *only),
                    [small, large] => (*small, *large),
                    _ => unreachable!("range failure labels"),
                };
                let src = m.typed_arg(src, ty);
                m.emit_is_in_range(
                    ArgVal::label(small_fail),
                    ArgVal::label(large_fail),
                    src,
                    ArgVal::immed(*min),
                    ArgVal::immed(*max),
                )
            })
            .is_some_and(|ours| ours == expected)
        })
    });
    assert!(
        range_matched,
        "no byte-identical erts dump block for is_in_range"
    );

    let function_blocks = dump_blocks("is_function2").unwrap();
    let function_matched = function_blocks.iter().any(|block| {
        let (Some(src), Some(header)) = (
            tracked_source_for_register(block, "rdi"),
            block.iter().find_map(|line| {
                line.strip_prefix("cmp word ptr [rdi-2], ")?
                    .parse::<u64>()
                    .ok()
            }),
        ) else {
            return false;
        };
        let arity = (header.saturating_sub(FUN_SUBTAG as u64)) >> FUN_HEADER_ARITY_OFFS;
        let Some(small) = Term::small(arity as i64) else {
            return false;
        };
        assert_block_matches(block, |m| {
            m.emit_is_function2(
                ArgLabel::new(1),
                src.r#as(),
                ArgVal::immed(small.word()).r#as(),
            )
        })
    });
    assert!(
        function_matched,
        "no byte-identical erts dump block for is_function2"
    );

    let append_blocks = dump_blocks("append_cons").unwrap();
    let append_matched = append_blocks.iter().any(|block| {
        let Some(head) = tracked_source_for_register(block, "rdi") else {
            return false;
        };
        let Some(index) = block.iter().find_map(|line| {
            let lhs = line.strip_prefix("mov qword ptr ")?.split_once(", ")?.0;
            let (base, offset) = parse_mem(lhs)?;
            (base == "r15" && offset >= 0 && offset % 16 == 0).then_some((offset / 16) as u64)
        }) else {
            return false;
        };
        assert_block_matches(block, |m| {
            m.emit_append_cons(ArgVal::word(index).r#as(), head.r#as())
        })
    });
    assert!(
        append_matched,
        "no byte-identical erts dump block for append_cons"
    );

    let store_blocks = dump_blocks("store_cons").unwrap();
    let store_matched = store_blocks.iter().any(|block| {
        let len = block
            .iter()
            .find_map(|line| line.strip_prefix("add r15, ")?.parse::<u64>().ok())
            .map(|bytes| bytes / 16);
        let dst = stored_slots(block).first().copied();
        let (Some(len), Some(dst)) = (len, dst) else {
            return false;
        };
        assert_block_matches(block, |m| {
            m.emit_store_cons(ArgVal::word(len).r#as(), dst.r#as())
        })
    });
    assert!(
        store_matched,
        "no byte-identical erts dump block for store_cons"
    );

    let get_blocks = dump_blocks("i_get").unwrap();
    let get_matched = get_blocks.iter().any(|block| {
        let (Some(src), Some(dst)) = (
            tracked_source_for_register(block, "rsi"),
            stored_slots(block).first().copied(),
        ) else {
            return false;
        };
        assert_block_matches(block, |m| m.emit_i_get(src, dst))
    });
    assert!(get_matched, "no byte-identical erts dump block for i_get");

    let get_hash_blocks = dump_blocks("i_get_hash").unwrap();
    let get_hash_matched = get_hash_blocks.iter().any(|block| {
        let (Some(hash), Some(src), Some(dst)) = (
            immediate_move(block, "esi"),
            immediate_move(block, "edx"),
            stored_slots(block).first().copied(),
        ) else {
            return false;
        };
        assert_block_matches(block, |m| {
            m.emit_i_get_hash(ArgVal::immed(src), ArgVal::word(hash), dst)
        })
    });
    assert!(
        get_hash_matched,
        "no byte-identical erts dump block for i_get_hash"
    );

    let node_blocks = dump_blocks("node").unwrap();
    let node_matched = node_blocks.iter().any(|block| {
        let Some(dst) = stored_slots(block).first().copied() else {
            return false;
        };
        let mut rewritten = block.clone();
        for line in &mut rewritten {
            if line.starts_with("mov r10, ") && line[9..].parse::<u64>().is_ok() {
                *line = format!("mov r10, {}", arinsal_term::erts_this_node_addr());
                break;
            }
        }
        assert_block_matches(&rewritten, |m| m.emit_node(dst))
    });
    assert!(node_matched, "no byte-identical erts dump block for node");

    let Some(generated) = crate::x86::jdump::generated_misc_emitters_dump() else {
        eprintln!("skipping generated old-op checks: `erl` or `timeout` unavailable");
        return;
    };
    let set_tuple_blocks = full_op_blocks(&generated, "set_tuple_element");
    assert!(set_tuple_blocks.iter().any(|block| {
        assert_block_matches(block, |m| {
            m.emit_set_tuple_element(
                ArgVal::xreg(0).r#as(),
                ArgVal::xreg(1).r#as(),
                ArgVal::word(16).r#as(),
            )
        })
    }));
    let debug_line_blocks = full_op_blocks(&generated, "i_debug_line");
    let debug_line_matched = debug_line_blocks.iter().any(|block| {
        if !block.iter().any(|line| line == "align 8") {
            return false;
        }
        let Some(line) = block
            .first()
            .and_then(|line| line.strip_prefix("mov r10, "))
        else {
            return false;
        };
        let Ok(index) = line.parse::<u32>() else {
            return false;
        };
        const NOPS: [&[u8]; 8] = [
            &[],
            &[0x90],
            &[0x66, 0x90],
            &[0x0f, 0x1f, 0x00],
            &[0x0f, 0x1f, 0x40, 0x00],
            &[0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x66, 0x0f, 0x1f, 0x44, 0x00, 0x00],
            &[0x0f, 0x1f, 0x80, 0x00, 0x00, 0x00, 0x00],
        ];
        (0..8).any(|start| {
            let mut expected = vec![0x41, 0xba];
            expected.extend_from_slice(&index.to_le_bytes());
            let padding = (8 - (start + expected.len()) % 8) % 8;
            expected.extend_from_slice(NOPS[padding]);
            let ours = emitted_with_fragments_at(start, |m| {
                m.emit_i_debug_line(ArgVal::word(0), ArgVal::word(1), ArgVal::word(2))
            });
            ours == expected
        })
    });
    assert!(
        debug_line_matched,
        "no byte-identical erts dump block for i_debug_line"
    );

    let perf_blocks = dump_blocks("i_perf_counter").unwrap();
    let perf_matched = perf_blocks.iter().any(|block| {
        let mut rewritten = block.clone();
        for line in &mut rewritten {
            if line.starts_with("mov rax, ") && line[9..].parse::<u64>().is_ok() {
                *line = format!("mov rax, {}", super::perf_counter_address());
                break;
            }
        }
        let Some(expected) = expected_erts_block(&rewritten, 0, true) else {
            return false;
        };
        emitted_with_fragments_at(0, |m| m.emit_i_perf_counter()).as_slice() == expected.as_slice()
    });
    assert!(
        perf_matched,
        "no byte-identical erts dump block for i_perf_counter"
    );

    let validation_blocks = dump_blocks("i_validate").unwrap();
    assert!(validation_blocks.iter().all(Vec::is_empty));
    assert!(emitted(|m| m.emit_i_validate(ArgVal::word(0))).is_empty());
}

#[test]
fn no_c_type_test_emitters_match_erts_dumps() {
    assert_source_op_matches("is_nonempty_list_fS", |m, _, src| {
        m.emit_is_nonempty_list(ArgLabel::new(1), src.r#as())
    });
    assert_typed_source_op_matches("is_atom_fs", |m, _, fail, src| {
        m.emit_is_atom(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("is_boolean_fs", |m, _, fail, src| {
        m.emit_is_boolean(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("is_bitstring_fs", |m, _, fail, src| {
        m.emit_is_bitstring(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("is_binary_fs", |m, _, fail, src| {
        m.emit_is_binary(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("is_float_fs", |m, _, fail, src| {
        m.emit_is_float(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("is_function_fS", |m, _, fail, src| {
        m.emit_is_function(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("is_integer_fs", |m, _, fail, src| {
        m.emit_is_integer(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("is_list_fs", |m, _, fail, src| {
        m.emit_is_list(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("is_map_fs", |m, _, fail, src| {
        m.emit_is_map(ArgLabel::new(fail), src.r#as())
    });
    assert_source_op_matches("is_nil_fS", |m, _, src| {
        m.emit_is_nil(ArgLabel::new(1), src.r#as())
    });
    assert_typed_source_op_matches("is_number_fs", |m, _, fail, src| {
        m.emit_is_number(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("is_pid_fs", |m, _, fail, src| {
        m.emit_is_pid(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("is_port_fs", |m, _, fail, src| {
        m.emit_is_port(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("is_reference_fs", |m, _, fail, src| {
        m.emit_is_reference(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("i_is_tuple_fs", |m, _, fail, src| {
        m.emit_i_is_tuple(ArgLabel::new(fail), src.r#as())
    });
    assert_typed_source_op_matches("i_is_tuple_of_arity_fsA", |m, block, fail, src| {
        let Some(arity) = cmp_immediates(block).first().copied() else {
            unreachable!("tuple arity missing");
        };
        m.emit_i_is_tuple_of_arity(ArgLabel::new(fail), src.r#as(), ArgVal::word(arity).r#as())
    });
    assert_typed_two_label_op_matches(
        "i_is_tuple_of_arity_ff_ffsA",
        |m, not_tuple, bad_arity, src, immediates| {
            let Some(arity) = immediates.first().copied() else {
                unreachable!("tuple arity missing");
            };
            m.emit_i_is_tuple_of_arity_ff(
                ArgLabel::new(not_tuple),
                ArgLabel::new(bad_arity),
                src.r#as(),
                ArgVal::word(arity).r#as(),
            )
        },
    );
    assert_typed_two_label_op_matches(
        "i_is_tagged_tuple_ff_ffsAa",
        |m, not_tuple, not_record, src, immediates| {
            let [arity, tag, ..] = immediates else {
                unreachable!("tagged tuple values missing");
            };
            m.emit_i_is_tagged_tuple_ff(
                ArgLabel::new(not_tuple),
                ArgLabel::new(not_record),
                src.r#as(),
                ArgVal::word(*arity).r#as(),
                ArgVal::immed(*tag).r#as(),
            )
        },
    );
    assert_typed_source_op_matches("i_is_tagged_tuple_fsAa", |m, block, fail, src| {
        let immediates = cmp_immediates(block);
        let [arity, tag, ..] = immediates.as_slice() else {
            unreachable!("tagged tuple values missing");
        };
        m.emit_i_is_tagged_tuple(
            ArgLabel::new(fail),
            src.r#as(),
            ArgVal::word(*arity).r#as(),
            ArgVal::immed(*tag).r#as(),
        )
    });
    assert_typed_source_op_matches("i_test_arity_fsA", |m, block, fail, src| {
        let Some(arity) = cmp_immediates(block).first().copied() else {
            unreachable!("tuple arity missing");
        };
        m.emit_i_test_arity(ArgLabel::new(fail), src.r#as(), ArgVal::word(arity).r#as())
    });
}

#[test]
fn frames_and_heap_emitters_match_erts_dump() {
    let allocate = dump_block("allocate_tt", |_| true);
    let (_, live) = heap_test_args(&allocate).expect("allocate_tt operands");
    assert_erts_block_matches_thunk_call(&allocate, |m| {
        m.emit_allocate(
            ArgVal::word(stack_words(&allocate).unwrap()),
            ArgVal::word(live),
        )
    });

    let allocate_heap = dump_block("allocate_heap_tIt", |_| true);
    let (need_heap, live) = heap_test_args(&allocate_heap).expect("allocate_heap operands");
    let need_stack = stack_words(&allocate_heap).unwrap();
    assert_erts_block_matches_thunk_call(&allocate_heap, |m| {
        m.emit_allocate_heap(
            ArgVal::word(need_stack),
            ArgVal::word(need_heap),
            ArgVal::word(live),
        )
    });

    let test_heap = dump_block("test_heap_It", |_| true);
    let (need_heap, live) = heap_test_args(&test_heap).expect("test_heap operands");
    assert_erts_block_matches_thunk_call(&test_heap, |m| {
        m.emit_test_heap(ArgVal::word(need_heap), ArgVal::word(live))
    });

    let deallocate = dump_block("deallocate_t", |_| true);
    assert_erts_block_matches(&deallocate, |m| {
        m.emit_deallocate(ArgVal::word(deallocate_words(&deallocate).unwrap()))
    });
}

#[test]
fn record_emitters_and_copy_words_match_erts_dump() {
    let undefined = erts_boot_atom_word("undefined");
    let cmp_undefined = format!("cmp qword ptr [rdi+70], {undefined}");
    let update = dump_block("update_record_aIsdI", |block| {
        block.contains(&cmp_undefined)
    });
    assert_erts_block_matches(&update, |m| {
        m.emit_update_record(
            ArgVal::immed(Term::atom(atoms::REUSE).word()),
            ArgVal::word(15),
            ArgVal::xreg(1),
            ArgVal::xreg(0),
            ArgVal::word(2),
            &[ArgVal::word(9), ArgVal::immed(undefined)],
        )
    });

    let true_atom = erts_boot_atom_word("true");
    let store_true = format!("mov qword ptr [rax+30], {true_atom}");
    let safe = dump_block("update_record_in_place_IsdI", |block| {
        block.contains(&store_true)
    });
    assert_erts_block_matches(&safe, |m| {
        m.emit_update_record_in_place(
            ArgVal::word(4),
            ArgVal::xreg(1),
            ArgVal::xreg(1),
            ArgVal::word(2),
            &[ArgVal::word(4), ArgVal::immed(true_atom)],
        )
    });

    let fallback = dump_block("update_record_in_place_IsdI", |block| {
        block
            .iter()
            .any(|line| line == "mov rax, qword ptr [rsp+40]")
            && block
                .iter()
                .any(|line| line == "mov qword ptr [rax+46], rdi")
    });
    assert_erts_block_matches(&fallback, |m| {
        m.emit_update_record_in_place(
            ArgVal::word(12),
            ArgVal::yreg(5),
            ArgVal::xreg(0),
            ArgVal::word(2),
            &[ArgVal::word(6), ArgVal::yreg(6)],
        )
    });
}

#[test]
fn exception_catch_raise_and_yield_emitters_match_erts_dump() {
    for (op, emit) in [
        ("badmatch_s", 0u8),
        ("case_end_s", 1),
        ("badrecord_s", 2),
        ("try_case_end_s", 3),
    ] {
        let block = dump_block(op, |block| source_slot(block).is_some());
        let src = source_slot(&block).unwrap();
        assert_erts_block_matches(&block, |m| match emit {
            0 => m.emit_badmatch(src),
            1 => m.emit_case_end(src),
            2 => m.emit_badrecord(src),
            _ => m.emit_try_case_end(src),
        });
    }

    let if_end = dump_block("if_end", |_| true);
    assert_erts_block_matches(&if_end, |m| m.emit_if_end());

    let catch = dump_block("catch_yf", |block| stack_slot(block).is_some());
    let catch_tag = stack_slot(&catch).unwrap();
    assert_erts_block_matches(&catch, |m| m.emit_catch(catch_tag, ArgVal::label(1)));

    let catch_end = dump_block("catch_end_y", |block| stack_slot(block).is_some());
    let catch_tag = stack_slot(&catch_end).unwrap();
    assert_erts_block_matches_thunk_call(&catch_end, |m| m.emit_catch_end(catch_tag));

    let try_end = dump_block("try_end_y", |block| stack_slot(block).is_some());
    let catch_tag = stack_slot(&try_end).unwrap();
    assert_erts_block_matches(&try_end, |m| m.emit_try_end(catch_tag));

    let try_end_deallocate = dump_block("try_end_deallocate_t", |_| true);
    assert_erts_block_matches(&try_end_deallocate, |m| {
        m.emit_try_end_deallocate(ArgVal::word(deallocate_words(&try_end_deallocate).unwrap()))
    });

    let try_case = dump_block("try_case_y", |_| true);
    assert_erts_block_matches(&try_case, |m| m.emit_try_case(ArgVal::yreg(0)));

    let raise = dump_block("raise_ss", |block| {
        source_for_register(block, "rdx").is_some() && source_for_register(block, "rsi").is_some()
    });
    let trace = source_for_register(&raise, "rsi").unwrap();
    let value = source_for_register(&raise, "rdx").unwrap();
    assert_erts_block_matches(&raise, |m| m.emit_raise(trace, value));

    let mut build_stacktrace = dump_block("build_stacktrace", |block| {
        block.first().is_some_and(|line| line == "mov rsi, r10")
    });
    let mut with_cached_x0 = vec![
        "mov r10, qword ptr [rsp]".to_owned(),
        "mov qword ptr [rbx], r10".to_owned(),
    ];
    with_cached_x0.append(&mut build_stacktrace);
    assert_erts_block_matches(&with_cached_x0, |m| {
        m.emit_i_move(ArgVal::yreg(0).r#as(), ArgVal::xreg(0).r#as());
        m.emit_build_stacktrace()
    });

    let raw_raise = dump_block("raw_raise", |_| true);
    assert_erts_block_matches(&raw_raise, |m| m.emit_raw_raise());

    let yield_block = dump_block("i_yield", |_| true);
    assert_erts_block_matches(&yield_block, |m| m.emit_i_yield());
}

#[test]
fn exits_match_erts_dump() {
    let normal_exit = dump_block("normal_exit", |_| true);
    assert_erts_block_matches(&normal_exit, |m| m.emit_normal_exit());

    let continue_exit = dump_block("continue_exit", |_| true);
    assert_erts_block_matches(&continue_exit, |m| m.emit_continue_exit());
}

#[test]
fn test_yield_matches_erts_dump() {
    let dump = erts_dump("erts_code_purger").expect("OTP 29 +JDdump unavailable");
    let block = full_op_blocks(&dump, "i_test_yield")
        .into_iter()
        .next()
        .expect("OTP 29 dump has no i_test_yield block");

    let expected_context = block
        .iter()
        .filter(|line| line.as_str() != "align 4")
        .map(|line| line.replace("[start/0+24]", "[rip+9]"))
        .collect::<Vec<_>>();
    let expected = expected_erts_block(&expected_context, 0, false).expect("assemble erts block");

    let addresses = vec![Some(0x1000); super::super::beam_asm_global::GLOBAL_LABELS.len()];
    let mut m = BeamModuleAssembler::with_fragment_addresses(2, addresses);
    m.emit_label(ArgVal::label(1));
    for _ in 0..8 {
        m.asm.emit(|e| e.nop());
    }
    let start = m.asm.a.offset();
    m.emit_i_test_yield();
    assert_eq!(
        m.asm.a.bytes(Section::Code)[start..],
        *expected,
        "{block:#?}"
    );
}
