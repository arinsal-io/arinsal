use super::*;
use arinsal_x64::buf::Section;

use crate::x86::beam_asm::register::{ARG2, ARG3};
use crate::x86::jdump::{erts_dump, gnu_as};

const MODULES: [&str; 5] = ["edlin", "erl_prim_loader", "ets", "file", "inet_parse"];

fn internal_label(line: &str) -> bool {
    let Some(name) = line.strip_suffix(':').and_then(|s| s.strip_prefix('L')) else {
        return false;
    };
    !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_digit())
}

fn blocks_with_internal_labels(dump: &str, op: &str) -> Vec<Vec<String>> {
    let mut blocks = Vec::new();
    let mut current: Option<Vec<String>> = None;
    for line in dump.lines() {
        if let Some(header) = line.strip_prefix("# ")
            && !header.is_empty()
            && header
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            blocks.extend(current.take());
            if header == op {
                current = Some(Vec::new());
            }
            continue;
        }
        let Some(block) = current.as_mut() else {
            continue;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() || line.starts_with('#') {
            continue;
        }
        if internal_label(trimmed) || line.starts_with([' ', '\t']) {
            block.push(trimmed.to_owned());
        } else {
            blocks.extend(current.take());
        }
    }
    blocks.extend(current);
    blocks
}

fn branch_target(line: &str) -> Option<&str> {
    let line = line.strip_prefix("short ").unwrap_or(line);
    let (instruction, target) = line.split_once(' ')?;
    instruction.starts_with('j').then_some(target.trim())
}

fn call_target(line: &str) -> Option<&str> {
    line.strip_prefix("call ").map(str::trim)
}

fn branch_code(line: &str) -> Option<(bool, u8, &str)> {
    let (short, line) = match line.strip_prefix("short ") {
        Some(line) => (true, line),
        None => (false, line),
    };
    let (instruction, target) = line.split_once(' ')?;
    let code = match instruction {
        "jo" => 0,
        "jno" => 1,
        "jb" | "jc" | "jnae" => 2,
        "jae" | "jnb" | "jnc" => 3,
        "je" | "jz" => 4,
        "jne" | "jnz" => 5,
        "jbe" | "jna" => 6,
        "ja" | "jnbe" => 7,
        "js" => 8,
        "jns" => 9,
        "jp" | "jpe" => 10,
        "jnp" | "jpo" => 11,
        "jl" | "jnge" => 12,
        "jge" | "jnl" => 13,
        "jle" | "jng" => 14,
        "jg" | "jnle" => 15,
        "jmp" => 0xff,
        _ => return None,
    };
    Some((short, code, target.trim()))
}

fn asm_lines(block: &[String]) -> Vec<String> {
    let mut lines = Vec::with_capacity(block.len());
    for line in block {
        if let Some((short, code, target)) = branch_code(line) {
            match (code, short) {
                (0xff, true) => {
                    lines.push(".byte 0xeb".to_owned());
                    lines.push(format!(".byte {target} - . - 1"));
                }
                (0xff, false) => {
                    lines.push(".byte 0xe9".to_owned());
                    lines.push(format!(".long {target} - . - 4"));
                }
                (code, true) => {
                    lines.push(format!(".byte 0x{:02x}", 0x70 + code));
                    lines.push(format!(".byte {target} - . - 1"));
                }
                (code, false) => {
                    lines.push(format!(".byte 0x0f, 0x{:02x}", 0x80 + code));
                    lines.push(format!(".long {target} - . - 4"));
                }
            }
        } else if let Some(target) = call_target(line) {
            if target.parse::<u64>().is_ok() {
                lines.push(".byte 0x40, 0xe8, 0, 0, 0, 0".to_owned());
            } else {
                lines.push(".byte 0xe8".to_owned());
                lines.push(format!(".long {target} - . - 4"));
            }
        } else {
            lines.push(crate::x86::jdump::erts_to_arinsal(line));
        }
    }
    lines
}

fn expected_arith_bytes(block: &[String], mfa: Option<&'static ErtsCodeMfa>) -> Option<Vec<u8>> {
    let rewritten: Vec<String> = block
        .iter()
        .cloned()
        .map(|line| {
            let Some(mfa) = mfa else { return line };
            let Some((register, value)) = line
                .strip_prefix("mov ")
                .and_then(|operands| operands.split_once(", "))
            else {
                return line;
            };
            if value
                .parse::<u64>()
                .is_ok_and(|value| value > u64::from(u32::MAX))
            {
                format!("movabs {register}, {}", mfa_address(mfa))
            } else {
                line
            }
        })
        .collect();
    let mut lines = asm_lines(&rewritten);
    let is_defined = |target: &str| rewritten.iter().any(|line| line == &format!("{target}:"));
    let mut external = std::collections::BTreeSet::new();
    for line in &rewritten {
        if let Some(target) = call_target(line).or_else(|| branch_target(line))
            && !is_defined(target)
        {
            external.insert(target.to_owned());
        }
    }
    lines.extend(external.into_iter().map(|target| format!("{target}:")));
    gnu_as(&lines)
}

fn module_block_matches(
    block: &[String],
    mfa: Option<&'static ErtsCodeMfa>,
    emit: impl FnOnce(&mut BeamModuleAssembler),
) -> bool {
    module_block_matches_after(block, mfa, |_| {}, emit)
}

fn module_block_matches_after(
    block: &[String],
    mfa: Option<&'static ErtsCodeMfa>,
    setup: impl FnOnce(&mut BeamModuleAssembler),
    emit: impl FnOnce(&mut BeamModuleAssembler),
) -> bool {
    let Some(expected) = expected_arith_bytes(block, mfa) else {
        return false;
    };
    let addresses: Vec<Option<usize>> = crate::x86::beam_asm_global::GLOBAL_LABELS
        .iter()
        .enumerate()
        .map(|(index, _)| Some(0x10000 + index * 16))
        .collect();
    let mut assembler = BeamModuleAssembler::with_fragment_addresses(4, addresses);
    setup(&mut assembler);
    let start = assembler.asm.a.offset();
    emit(&mut assembler);
    let body_len = assembler.asm.a.offset();
    for index in 1..4 {
        let label = assembler.resolve_beam_label(ArgVal::label(index).r#as());
        assembler.asm.bind(label);
    }
    for (index, _) in crate::x86::beam_asm_global::GLOBAL_LABELS
        .iter()
        .enumerate()
    {
        let address = 0x10000 + index * 16;
        let label = assembler.resolve_fragment(address);
        assembler.asm.bind(label);
    }
    let actual = &assembler.asm.a.bytes(Section::Code)[start..body_len];
    if actual != expected {
        eprintln!("block: {block:#?}");
        eprintln!("expected: {expected:02x?}");
        eprintln!("actual:   {actual:02x?}");
    }
    actual == expected
}

fn verify_helper_prefix(
    block: &[String],
    helper_start: usize,
    emit: impl FnOnce(&mut BeamModuleAssembler, Label),
) -> bool {
    let Some(branch) = block.get(helper_start..).and_then(|tail| {
        tail.iter()
            .position(|line| branch_target(line).is_some())
            .map(|offset| helper_start + offset)
    }) else {
        return false;
    };
    let Some(target) = branch_target(&block[branch]) else {
        return false;
    };
    let Some(label_offset) = block.iter().position(|line| line == &format!("{target}:")) else {
        return false;
    };
    let target_block = &block[..=label_offset];
    let Some(prefix_bytes) = gnu_as(&asm_lines(&block[..helper_start])) else {
        return false;
    };
    let mut expected_lines = asm_lines(target_block);
    let mut external_labels = std::collections::BTreeSet::new();
    for line in target_block {
        let Some(target) = call_target(line).or_else(|| branch_target(line)) else {
            continue;
        };
        if !target_block
            .iter()
            .any(|line| line == &format!("{target}:"))
        {
            external_labels.insert(target);
        }
    }
    expected_lines.extend(
        external_labels
            .into_iter()
            .map(|target| format!("{target}:")),
    );
    let Some(expected) = gnu_as(&expected_lines) else {
        return false;
    };

    let mut assembler = BeamModuleAssembler::new(1);
    assembler
        .test_file
        .push_type(crate::common::types::ArgType {
            union_bits: type_id::NUMBER,
            ..crate::common::types::ArgType::ANY
        });
    let fail = assembler.asm.new_label();
    emit(&mut assembler, fail);
    let helper_len = assembler.asm.a.offset();
    let displacement = expected[prefix_bytes.len() + helper_len - 1] as i8 as isize;
    let target_offset = helper_len as isize + displacement;
    if target_offset < helper_len as isize {
        return false;
    }
    for _ in 0..(target_offset as usize - helper_len) {
        assembler.asm.emit(|e| e.nop());
    }
    assembler.asm.bind(fail);

    assembler.asm.a.bytes(Section::Code)[..helper_len]
        == expected[prefix_bytes.len()..prefix_bytes.len() + helper_len]
}

fn any_arg() -> ArgVal {
    ArgVal::xreg(0)
}

fn number_arg() -> ArgVal {
    ArgVal::typed_x(0, 1)
}

#[test]
fn is_small_matches_erts_i_bsr_blocks() {
    let Some(dumps) = MODULES
        .iter()
        .map(|module| erts_dump(module))
        .collect::<Option<Vec<_>>>()
    else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let mut compared = 0;
    for dump in &dumps {
        for block in blocks_with_internal_labels(dump, "i_bsr_ssjd") {
            let Some(start) = block
                .windows(3)
                .position(|window| window == ["mov edi, esi", "and edi, 15", "cmp edi, 15"])
            else {
                continue;
            };
            if !verify_helper_prefix(&block, start, |assembler, fail| {
                assembler.emit_is_small(fail, any_arg().r#as(), ARG2)
            }) {
                panic!("i_bsr small test differs: {block:#?}");
            }
            compared += 1;
        }
    }
    assert!(compared > 0, "no generic small-tag checks compared");
}

#[test]
fn are_both_small_matches_erts_i_plus_blocks() {
    let Some(dumps) = MODULES
        .iter()
        .map(|module| erts_dump(module))
        .collect::<Option<Vec<_>>>()
    else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let mut compared = 0;
    for dump in &dumps {
        for block in blocks_with_internal_labels(dump, "i_plus_ssjd") {
            let Some(start) = block
                .windows(3)
                .position(|window| window == ["mov eax, esi", "and eax, edx", "test al, 1"])
            else {
                continue;
            };
            if !verify_helper_prefix(&block, start, |assembler, fail| {
                assembler.emit_are_both_small(
                    fail,
                    number_arg().r#as(),
                    ARG2,
                    number_arg().r#as(),
                    ARG3,
                )
            }) {
                panic!("i_plus pair small test differs: {block:#?}");
            }
            compared += 1;
        }
    }
    assert!(compared > 0, "no pair small-tag checks compared");
}

#[test]
fn plus_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("file") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_plus_ssjd")
        .into_iter()
        .find(|block| {
            block.iter().any(|line| line == "mov edx, 31")
                && block
                    .iter()
                    .any(|line| line == "lea rax, qword ptr [rsi-15]")
                && block
                    .iter()
                    .any(|line| line.starts_with("mov qword ptr [rbx+"))
        })
        .expect("file dump contains a generic small plus block");
    let lhs = ArgVal::yreg(1);
    let rhs = ArgVal::immed(tagged_small(1) as u64);
    let dst = ArgVal::xreg(2);
    assert!(module_block_matches(&block, None, |assembler| {
        let lhs = assembler.typed_arg(
            lhs,
            crate::common::types::ArgType {
                union_bits: type_id::NUMBER,
                ..crate::common::types::ArgType::ANY
            },
        );
        assembler.emit_i_plus(lhs.r#as(), rhs.r#as(), ArgLabel::new(0), dst.r#as())
    }));
}

#[test]
fn minus_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("file") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_minus_ssjd")
        .into_iter()
        .find(|block| {
            block
                .iter()
                .any(|line| line == "mov rsi, qword ptr [rbx+16]")
                && block
                    .iter()
                    .any(|line| line == "mov rdx, qword ptr [rbx+32]")
                && block
                    .iter()
                    .any(|line| line == "lea rcx, qword ptr [rdx-15]")
        })
        .expect("file dump contains a generic minus block");
    assert!(module_block_matches(&block, None, |assembler| {
        let ty = crate::common::types::ArgType {
            union_bits: type_id::NUMBER,
            ..crate::common::types::ArgType::ANY
        };
        let lhs = assembler.typed_arg(ArgVal::xreg(2), ty);
        let rhs = assembler.typed_arg(ArgVal::xreg(4), ty);
        assembler.emit_i_minus(
            lhs.r#as(),
            rhs.r#as(),
            ArgLabel::new(1),
            ArgVal::xreg(1).r#as(),
        )
    }));
}

#[test]
fn unary_minus_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("counters") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_unary_minus_sjd")
        .into_iter()
        .find(|block| {
            block
                .iter()
                .any(|line| line == "mov rsi, qword ptr [rbx+16]")
                && block.iter().any(|line| line == "mov qword ptr [rbx], rax")
        })
        .expect("counters dump contains a unary minus block");
    assert!(module_block_matches(&block, None, |assembler| {
        assembler.emit_i_unary_minus(
            ArgVal::xreg(2).r#as(),
            ArgLabel::new(0),
            ArgVal::xreg(0).r#as(),
        )
    }));
}

#[test]
fn bitwise_and_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("rand") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_band_ssjd")
        .into_iter()
        .find(|block| {
            block
                .iter()
                .any(|line| line == "mov rsi, qword ptr [rsp+24]")
                && block
                    .iter()
                    .any(|line| line == "mov rax, qword ptr [rsp+16]")
                && block.iter().any(|line| line == "cmp edi, 15")
        })
        .expect("rand dump contains a generic band block");
    assert!(module_block_matches(&block, None, |assembler| {
        assembler.emit_i_band(
            ArgVal::yreg(3).r#as(),
            ArgVal::yreg(2).r#as(),
            ArgLabel::new(0),
            ArgVal::xreg(2).r#as(),
        )
    }));
}

#[test]
fn bitwise_or_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("inet_parse") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_bor_jssd")
        .into_iter()
        .find(|block| {
            block
                .iter()
                .any(|line| line == "mov rsi, qword ptr [rbx+8]")
                && block
                    .iter()
                    .any(|line| line == "mov rax, qword ptr [rbx+16]")
                && block.iter().any(|line| line == "or rax, rsi")
        })
        .expect("inet_parse dump contains a generic bor block");
    assert!(module_block_matches(&block, None, |assembler| {
        let ty = crate::common::types::ArgType {
            union_bits: type_id::NUMBER,
            ..crate::common::types::ArgType::ANY
        };
        let lhs = assembler.typed_arg(ArgVal::xreg(1), ty);
        let rhs = assembler.typed_arg(ArgVal::xreg(2), ty);
        assembler.emit_i_bor(
            ArgLabel::new(0),
            lhs.r#as(),
            rhs.r#as(),
            ArgVal::xreg(0).r#as(),
        )
    }));
}

#[test]
fn bitwise_xor_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("rand") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_bxor_jssd")
        .into_iter()
        .find(|block| {
            block
                .iter()
                .any(|line| line == "mov rax, qword ptr [rbx+8]")
                && block
                    .iter()
                    .any(|line| line == "mov rsi, qword ptr [rbx+24]")
                && block
                    .iter()
                    .any(|line| line == "xor rax, rsi" || line == "xor rax, rsi")
        })
        .expect("rand dump contains a small bxor block");
    assert!(module_block_matches(&block, None, |assembler| {
        let ty = crate::common::types::ArgType {
            union_bits: type_id::INTEGER,
            min: Some(0),
            max: Some(100),
            ..crate::common::types::ArgType::ANY
        };
        let lhs = assembler.typed_arg(ArgVal::xreg(1), ty);
        let rhs = assembler.typed_arg(ArgVal::xreg(3), ty);
        assembler.emit_i_bxor(
            ArgLabel::new(0),
            lhs.r#as(),
            rhs.r#as(),
            ArgVal::xreg(1).r#as(),
        )
    }));
}

#[test]
fn bitwise_not_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("rand") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_bnot_jsd")
        .into_iter()
        .find(|block| {
            block.iter().any(|line| line == "xor rax, -16")
                && block.iter().any(|line| line == "test al, 1")
                && block
                    .iter()
                    .any(|line| line == "mov qword ptr [rbx+48], rax")
        })
        .expect("rand dump contains a bnot block");
    assert!(module_block_matches_after(
        &block,
        None,
        |assembler| { assembler.load_cached(RET, crate::x86::beam_asm::get_x_ref_at(0, 8),) },
        |assembler| {
            let src = assembler.typed_arg(
                ArgVal::xreg(0),
                crate::common::types::ArgType {
                    union_bits: type_id::NUMBER,
                    ..crate::common::types::ArgType::ANY
                },
            );
            assembler.emit_i_bnot(ArgLabel::new(0), src.r#as(), ArgVal::xreg(6).r#as())
        }
    ));
}

#[test]
fn right_shift_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("rand") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_bsr_ssjd")
        .into_iter()
        .find(|block| {
            block.iter().any(|line| line == "mov rsi, qword ptr [rbx]")
                && block
                    .iter()
                    .any(|line| line == "mov rax, qword ptr [rbx+32]")
                && block.iter().any(|line| line.starts_with("sarx "))
        })
        .expect("rand dump contains the BMI2 bsr block");
    assert!(module_block_matches(&block, None, |assembler| {
        let ty = crate::common::types::ArgType {
            union_bits: type_id::NUMBER,
            ..crate::common::types::ArgType::ANY
        };
        let lhs = assembler.typed_arg(ArgVal::xreg(0), ty);
        let rhs = assembler.typed_arg(ArgVal::xreg(4), ty);
        assembler.emit_i_bsr(
            lhs.r#as(),
            rhs.r#as(),
            ArgLabel::new(0),
            ArgVal::xreg(0).r#as(),
        )
    }));
}

#[test]
fn left_shift_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("rand") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_bsl_ssjd")
        .into_iter()
        .find(|block| {
            block.iter().any(|line| line == "mov esi, 31")
                && block
                    .iter()
                    .any(|line| line == "mov rax, qword ptr [rbx+48]")
                && block.iter().any(|line| line == "cmp rcx, 59")
        })
        .expect("rand dump contains a LZCNT bsl block");
    assert!(module_block_matches(&block, None, |assembler| {
        assembler.emit_i_bsl(
            ArgVal::immed(31).r#as(),
            ArgVal::xreg(6).r#as(),
            ArgLabel::new(0),
            ArgVal::xreg(6).r#as(),
        )
    }));
}

#[test]
fn multiply_add_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("inet_parse") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_mul_add_jssssd")
        .into_iter()
        .find(|block| {
            block
                .iter()
                .any(|line| line == "mov rsi, qword ptr [rbx+8]")
                && block.iter().any(|line| line == "mov edx, 175")
                && block.iter().any(|line| line == "mov r8d, 10")
        })
        .expect("inet_parse dump contains a small-factor mul_add block");
    assert!(module_block_matches(&block, None, |assembler| {
        let lhs = assembler.typed_arg(
            ArgVal::xreg(1),
            crate::common::types::ArgType {
                union_bits: type_id::NUMBER,
                ..crate::common::types::ArgType::ANY
            },
        );
        assembler.emit_i_mul_add(
            ArgLabel::new(0),
            lhs.r#as(),
            ArgVal::immed(tagged_small(10) as u64).r#as(),
            ArgVal::xreg(0).r#as(),
            ArgVal::immed(SMALL_ZERO as u64).r#as(),
            ArgVal::xreg(0).r#as(),
        )
    }));
}

#[test]
fn div_rem_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("net_kernel") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_div_rem_ssjdd")
        .into_iter()
        .find(|block| {
            block
                .iter()
                .any(|line| line == "mov rax, qword ptr [rbx+32]")
                && block
                    .iter()
                    .any(|line| line == "mov qword ptr [rbx+48], rax")
                && block
                    .iter()
                    .any(|line| line == "mov qword ptr [rbx+56], rdx")
        })
        .expect("net_kernel dump contains a generic div_rem block");
    assert!(module_block_matches(&block, Some(&DIV_MFA), |assembler| {
        assembler.emit_i_div_rem(
            ArgVal::xreg(4).r#as(),
            ArgVal::xreg(0).r#as(),
            ArgLabel::new(0),
            ArgVal::xreg(6).r#as(),
            ArgVal::xreg(7).r#as(),
        )
    }));
}

#[test]
fn rem_div_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("logger_formatter") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_rem_div_ssjdd")
        .into_iter()
        .find(|block| {
            block.iter().any(|line| line == "mov rax, rdi")
                && block.iter().any(|line| line == "mov r9, 1000000")
                && block
                    .iter()
                    .any(|line| line == "mov qword ptr [rbx+16], rdx")
                && block.iter().any(|line| line == "mov qword ptr [rbx], rax")
        })
        .expect("logger_formatter dump contains the rem/div paired emitter");
    assert!(module_block_matches_after(
        &block,
        Some(&REM_MFA),
        |assembler| assembler.load_cached(ARG1, crate::x86::beam_asm::get_x_ref_at(0, 8)),
        |assembler| {
            let lhs = assembler.typed_arg(
                ArgVal::xreg(0),
                crate::common::types::ArgType {
                    union_bits: type_id::INTEGER,
                    ..crate::common::types::ArgType::ANY
                },
            );
            assembler.emit_i_rem_div(
                lhs.r#as(),
                ArgVal::immed(tagged_small(1_000_000) as u64).r#as(),
                ArgLabel::new(0),
                ArgVal::xreg(2).r#as(),
                ArgVal::xreg(0).r#as(),
            )
        }
    ));
}

#[test]
fn integer_division_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("queue") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_int_div_jssd")
        .into_iter()
        .find(|block| {
            block
                .iter()
                .any(|line| line == "mov rax, qword ptr [rbx+8]")
                && block.iter().any(|line| line == "shr rax, 1")
                && block.iter().any(|line| line == "or rax, 15")
        })
        .expect("queue dump contains an integer division by two");
    assert!(module_block_matches(&block, None, |assembler| {
        let lhs = assembler.typed_arg(
            ArgVal::xreg(1),
            crate::common::types::ArgType {
                union_bits: type_id::INTEGER,
                min: Some(0),
                max: Some(100),
                ..crate::common::types::ArgType::ANY
            },
        );
        assembler.emit_i_int_div(
            ArgLabel::new(0),
            lhs.r#as(),
            ArgVal::immed(tagged_small(2) as u64).r#as(),
            ArgVal::xreg(1).r#as(),
        )
    }));
}

#[test]
fn remainder_emitter_matches_erts_block() {
    let Some(dump) = erts_dump("edlin") else {
        eprintln!("skipping: `erl +JDdump true` unavailable");
        return;
    };
    let block = blocks_with_internal_labels(&dump, "i_rem_ssjd")
        .into_iter()
        .find(|block| {
            block.iter().any(|line| line == "mov edx, 31")
                && block.iter().any(|line| line == "and rdx, rax")
                && block.iter().any(|line| line == "mov qword ptr [rbx], rdx")
        })
        .expect("edlin dump contains an optimized remainder block");
    assert!(module_block_matches_after(
        &block,
        None,
        |assembler| assembler.load_cached(RET, crate::x86::beam_asm::get_x_ref_at(0, 8)),
        |assembler| {
            let lhs = assembler.typed_arg(
                ArgVal::xreg(0),
                crate::common::types::ArgType {
                    union_bits: type_id::INTEGER,
                    min: Some(0),
                    max: Some(100),
                    ..crate::common::types::ArgType::ANY
                },
            );
            assembler.emit_i_rem(
                lhs.r#as(),
                ArgVal::immed(tagged_small(2) as u64).r#as(),
                ArgLabel::new(0),
                ArgVal::xreg(0).r#as(),
            )
        }
    ));
}
