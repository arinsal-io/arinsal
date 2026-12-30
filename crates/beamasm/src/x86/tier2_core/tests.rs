use super::*;
use arinsal_x64::buf::{RelocationKind, Section};

#[test]
fn parallel_moves_resolve_chains_and_cycles() {
    let mut ba = BeamModuleAssembler::new(4);
    let start = ba.asm.get_offset();
    // Self-move emits nothing.
    ba.emit_tier2_parallel_moves(&[(
        Tier2Loc::Home(Tier2Home::X(0)),
        Tier2Operand::Home(Tier2Home::X(0)),
    )]);
    assert_eq!(ba.asm.get_offset(), start);

    // 2-cycle swap (X0 <-> X1) + constant into X2.
    ba.emit_tier2_parallel_moves(&[
        (
            Tier2Loc::Home(Tier2Home::X(0)),
            Tier2Operand::Home(Tier2Home::X(1)),
        ),
        (
            Tier2Loc::Home(Tier2Home::X(1)),
            Tier2Operand::Home(Tier2Home::X(0)),
        ),
        (Tier2Loc::Home(Tier2Home::X(2)), Tier2Operand::Immed(0x3b)),
    ]);
    let code = ba.asm.a.finish().expect("finish parallel moves");
    assert!(!code.code.is_empty());
}

#[test]
fn type_facts_shrink_code_and_count_omitted_subchecks() {
    use super::super::beam_asm_global::{BeamGlobalAssembler, GLOBAL_LABELS};
    use crate::common::process_offsets::ProcessOffsets;

    crate::init_test_runtime();
    let mut ga = BeamGlobalAssembler::new(ProcessOffsets::ERTS_X86_64);
    for label in GLOBAL_LABELS {
        let l = ga.label(label);
        if ga.asm.a.label_location(l).is_none() {
            ga.asm.align_code(8);
            ga.asm.bind(l);
            ga.asm.emit(|e| e.ud2());
        }
    }
    let _global_mem = ga.codegen();

    let emit_len = |test: Tier2Test, fact: Tier2Fact| -> (usize, usize) {
        let mut ba = BeamModuleAssembler::new_module(&ga, 4, 0);
        let fail = ba.asm.new_label();
        let mut stats = Tier2EmitStats::default();
        let args = match test {
            Tier2Test::IsEqExact
            | Tier2Test::IsNeExact
            | Tier2Test::IsEq
            | Tier2Test::IsNe
            | Tier2Test::IsLt
            | Tier2Test::IsGe => vec![
                (Tier2Operand::Home(Tier2Home::X(0)), fact),
                (Tier2Operand::Home(Tier2Home::X(1)), fact),
            ],
            Tier2Test::IsFunction2 => vec![
                (Tier2Operand::Home(Tier2Home::X(0)), fact),
                (Tier2Operand::Immed((2 << 4) | 0x0f), Tier2Fact::small(2)),
            ],
            _ => vec![(Tier2Operand::Home(Tier2Home::X(0)), fact)],
        };
        let start = ba.asm.get_offset();
        ba.emit_tier2_test(test, &args, fail, &[], &mut stats);
        let body_len = ba.asm.get_offset() - start;
        ba.asm.bind(fail);
        ba.emit_dispatch_table();
        let _code = ba.asm.a.finish().expect("finish test");
        (body_len, stats.subchecks_omitted)
    };

    let boxed_fact = |bits: u16| Tier2Fact {
        union_bits: bits,
        min: None,
        max: None,
        exact_tuple_arity: None,
    };
    let small_fact = Tier2Fact {
        union_bits: type_id::INTEGER,
        min: Some(0),
        max: Some(100),
        exact_tuple_arity: None,
    };

    for (test, narrowed) in [
        (Tier2Test::IsFloat, boxed_fact(type_id::FLOAT)),
        (Tier2Test::IsMap, boxed_fact(type_id::MAP)),
        (Tier2Test::IsBitstr, boxed_fact(type_id::BITSTRING)),
        (Tier2Test::IsBinary, boxed_fact(type_id::BITSTRING)),
        (Tier2Test::IsFunction, boxed_fact(type_id::FUN)),
        (Tier2Test::IsReference, boxed_fact(type_id::REFERENCE)),
        (Tier2Test::IsTuple, boxed_fact(type_id::TUPLE)),
        (Tier2Test::IsTupleOfArity(3), boxed_fact(type_id::TUPLE)),
        (
            Tier2Test::IsTaggedTuple {
                arity: 2,
                tag: AM_TRUE as u64,
            },
            Tier2Fact {
                union_bits: type_id::TUPLE,
                min: None,
                max: None,
                exact_tuple_arity: Some(2),
            },
        ),
        (Tier2Test::IsInteger, small_fact),
        (Tier2Test::IsNumber, small_fact),
        (
            Tier2Test::IsAtom,
            boxed_fact(type_id::ATOM | type_id::TUPLE),
        ),
        (Tier2Test::IsList, boxed_fact(type_id::CONS | type_id::ATOM)),
        (Tier2Test::IsEqExact, small_fact),
        (Tier2Test::IsNeExact, small_fact),
        (Tier2Test::IsEq, small_fact),
        (Tier2Test::IsNe, small_fact),
        (Tier2Test::IsLt, small_fact),
        (Tier2Test::IsGe, small_fact),
        (
            Tier2Test::IsIntInRange {
                min: 0x0f,
                max: (10 << 4) | 0x0f,
            },
            small_fact,
        ),
        (Tier2Test::IsIntGe { min: 0x0f }, small_fact),
    ] {
        let (any_len, any_omitted) = emit_len(test, Tier2Fact::ANY);
        let (narrow_len, narrow_omitted) = emit_len(test, narrowed);
        assert!(
            narrow_omitted > any_omitted,
            "{test:?}: expected subchecks_omitted to increase ({any_omitted} -> {narrow_omitted})"
        );
        assert!(
            narrow_len < any_len,
            "{test:?}: expected code size to shrink ({any_len} -> {narrow_len})"
        );
    }
}

#[test]
fn select_emitters_encode_linear_binary_arity_and_jump_table() {
    let mut ba = BeamModuleAssembler::new(4);
    let fail = ba.asm.new_label();
    let l1 = ba.asm.new_label();
    let l2 = ba.asm.new_label();
    let mut stats = Tier2EmitStats::default();

    // Linear select with two-way power-of-2 optimization (false/true -> l1).
    ba.emit_tier2_select_val(
        Tier2Operand::Home(Tier2Home::X(0)),
        fail,
        &[
            (AM_FALSE as u64, l1),
            (AM_TRUE as u64, l1),
            (NIL as u64, l2),
        ],
    );

    // Binary search select (> 10 arms).
    let big_cases: Vec<(u64, Label)> = (0..16u64)
        .map(|i| ((i << 4) | 0x0f, if i % 2 == 0 { l1 } else { l2 }))
        .collect();
    ba.emit_tier2_select_val(Tier2Operand::Home(Tier2Home::X(0)), fail, &big_cases);

    // Tuple arity select with TUPLE fact omits both boxed and header checks.
    let tuple_fact = Tier2Fact {
        union_bits: type_id::TUPLE,
        min: None,
        max: None,
        exact_tuple_arity: None,
    };
    ba.emit_tier2_select_tuple_arity(
        Tier2Operand::Home(Tier2Home::X(0)),
        tuple_fact,
        fail,
        &[(1 << 6, l1), (2 << 6, l2)],
        &mut stats,
    );
    assert_eq!(stats.subchecks_omitted, 2);

    // Jump table in Section::Data with small-int fact omits small-tag check.
    ba.emit_tier2_jump_on_val(
        Tier2Operand::Home(Tier2Home::X(0)),
        Tier2Fact::small(0),
        0,
        fail,
        &[l1, l2, l1, l2],
        &mut stats,
    );
    assert_eq!(stats.subchecks_omitted, 3);

    ba.asm.bind(l1);
    ba.asm.bind(l2);
    ba.asm.bind(fail);
    let code = ba.asm.a.finish().expect("finish select emitters");
    assert!(code.data.len() >= 4 * 8, "jump table must live in .rodata");
}

#[test]
fn reexec_exit_stub_restores_homes_fcalls_and_jumps() {
    let mut ba = BeamModuleAssembler::new(4);
    let stub = ba.asm.new_label();
    let target = 0x0000_1234_5678_9abcusize;
    ba.emit_tier2_reexec_exit_stub(
        stub,
        &crate::x86::tier2_exit::Tier2ExitState {
            elided: None,
            slots: vec![
                (Tier2Home::X(0), Tier2Operand::Home(Tier2Home::X(2))),
                (Tier2Home::X(1), Tier2Operand::Immed(NIL as u64)),
            ],
            cursors: Vec::new(),
            trap_count: None,
            leave_frame: false,
            baseline_pc: target,
            fcalls_delta: 1,
            cached: Vec::new(),
        },
    );
    let code = ba.asm.a.finish().expect("finish reexec exit stub");
    let has_target = code.relocations.iter().any(|r| {
        matches!(
            (r.section, r.kind),
            (Section::Code, RelocationKind::AddressEntry { address, .. })
                if address == target as u64
        )
    });
    assert!(has_target);
}

/// Every small-integer op encodes for unknown, number-typed and proved-small operands and for a
/// constant right operand; facts that prove the operands small and the result in range remove the
/// tag tests and the overflow check.
#[test]
fn small_int_arith_encodes_and_facts_remove_checks() {
    const OPS: [Tier2IntOp; 10] = [
        Tier2IntOp::Add,
        Tier2IntOp::Sub,
        Tier2IntOp::Mul,
        Tier2IntOp::IntDiv,
        Tier2IntOp::Rem,
        Tier2IntOp::Band,
        Tier2IntOp::Bor,
        Tier2IntOp::Bxor,
        Tier2IntOp::Bsl,
        Tier2IntOp::Bsr,
    ];
    let number = Tier2Fact {
        union_bits: type_id::NUMBER,
        ..Tier2Fact::ANY
    };
    let small = Tier2Fact {
        union_bits: type_id::INTEGER,
        min: Some(1),
        max: Some(40),
        exact_tuple_arity: None,
    };
    let x0 = Tier2Operand::Home(Tier2Home::X(0));
    let x1 = Tier2Operand::Home(Tier2Home::X(1));
    let three = Tier2Operand::Immed((3 << 4) | 0x0f);

    let emit = |op: Tier2IntOp, l: Tier2Fact, r: (Tier2Operand, Tier2Fact), result_small| {
        let mut ba = BeamModuleAssembler::new(4);
        let exit = ba.asm.new_label();
        let mut stats = Tier2EmitStats::default();
        let start = ba.asm.get_offset();
        let tests = ba.emit_tier2_int_arith(
            op,
            Tier2Loc::Home(Tier2Home::X(2)),
            (x0, l),
            r,
            result_small,
            false,
            exit,
            &mut stats,
        );
        let len = ba.asm.get_offset() - start;
        ba.asm.bind(exit);
        ba.asm.emit(|e| e.ud2());
        ba.asm.a.finish().expect("finish arith");
        (len, tests, stats.subchecks_omitted)
    };

    for op in OPS {
        let (any_len, any_tests, _) = emit(op, Tier2Fact::ANY, (x1, Tier2Fact::ANY), false);
        assert_eq!(
            any_tests, 2,
            "{op:?}: two unknown operands, one combined test each"
        );
        let (num_len, num_tests, _) = emit(op, number, (x1, number), false);
        assert_eq!(num_tests, 2, "{op:?}");
        assert!(
            num_len <= any_len,
            "{op:?}: number facts shorten the tag test"
        );
        let (small_len, small_tests, omitted) = emit(op, small, (x1, small), true);
        assert_eq!(
            small_tests, 0,
            "{op:?}: proved-small operands need no tag test"
        );
        assert!(omitted >= 2, "{op:?}");
        assert!(small_len < any_len, "{op:?}: facts remove code");
        let (_, const_tests, _) = emit(op, Tier2Fact::ANY, (three, Tier2Fact::small(3)), false);
        assert_eq!(const_tests, 1, "{op:?}: a constant operand is never tested");
    }

    for op in [Tier2IntUnaryOp::Neg, Tier2IntUnaryOp::Bnot] {
        let mut ba = BeamModuleAssembler::new(4);
        let exit = ba.asm.new_label();
        let mut stats = Tier2EmitStats::default();
        assert_eq!(
            ba.emit_tier2_int_unary(
                op,
                Tier2Loc::Home(Tier2Home::X(1)),
                (x0, Tier2Fact::ANY),
                false,
                exit,
                &mut stats
            ),
            1
        );
        assert_eq!(
            ba.emit_tier2_int_unary(
                op,
                Tier2Loc::Home(Tier2Home::X(1)),
                (x0, small),
                true,
                exit,
                &mut stats
            ),
            0
        );
        ba.asm.bind(exit);
        ba.asm.emit(|e| e.ud2());
        ba.asm.a.finish().expect("finish unary");
    }
}

/// Emits one region op into a fresh module assembler and returns its machine code. The expected
/// encodings in the list/tuple tests below were checked with `objdump -D -b binary -mi386:x86-64`.
fn t2_6_code(emit: impl FnOnce(&mut BeamModuleAssembler, Label)) -> Vec<u8> {
    let mut ba = BeamModuleAssembler::new(4);
    let fail = ba.asm.new_label();
    let start = ba.asm.get_offset();
    emit(&mut ba, fail);
    let end = ba.asm.get_offset();
    ba.asm.bind(fail);
    ba.asm.emit(|e| e.ud2());
    let code = ba.asm.a.finish().expect("finish list/tuple op");
    code.code[start..end].to_vec()
}

fn t2_6_hex(code: &[u8]) -> String {
    code.iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Each list/tuple op encodes to BeamAsm's instruction forms (X0 = `[rbx]`,
/// X1 = `[rbx+8]`, `HTOP` = r15, `E` = rsp). Construction writes at `HTOP + pending` and leaves
/// `HTOP` to the commit.
#[test]
fn t2_6_list_tuple_ops_encode_beamasm_forms() {
    let x0 = Tier2Operand::Home(Tier2Home::X(0));
    let nil = Tier2Operand::Immed(NIL as u64);
    let x1 = Tier2Loc::Home(Tier2Home::X(1));
    // mov r10,[rbx]; vmovq xmm0,[r10-1]; vmovq [rbx+8],xmm0: no value register is written.
    assert_eq!(
        t2_6_hex(&t2_6_code(
            |ba, _| ba.emit_tier2_get_list_field(x1, x0, false)
        )),
        "4c 8b 13 c4 c1 7a 7e 42 ff c5 f9 d6 43 08"
    );
    // vmovq xmm0,[r10+7]: the tail word of the cell.
    assert_eq!(
        t2_6_hex(&t2_6_code(
            |ba, _| ba.emit_tier2_get_list_field(x1, x0, true)
        )),
        "4c 8b 13 c4 c1 7a 7e 42 07 c5 f9 d6 43 08"
    );
    // mov r10,[rbx]; vmovq xmm0,[r10+0x16] (element 3 = boxed word 3, minus the boxed tag)
    assert_eq!(
        t2_6_hex(&t2_6_code(
            |ba, _| ba.emit_tier2_get_tuple_element(x1, x0, 2)
        )),
        "4c 8b 13 c4 c1 7a 7e 42 16 c5 f9 d6 43 08"
    );
    // mov r10,[rbx]; mov [r15+16],r10; mov qword [r15+24],NIL; lea r10,[r15+17]; mov [rbx+8],r10
    assert_eq!(
        t2_6_hex(&t2_6_code(|ba, _| ba.emit_tier2_put_cons(x1, x0, nil, 16))),
        "4c 8b 13 4d 89 57 10 49 c7 47 18 3b 00 00 00 4d 8d 57 11 4c 89 53 08"
    );
    // mov qword [r15+8],make_arityval(2); elements at +16 and +24; lea r10,[r15+10]
    assert_eq!(
        t2_6_hex(&t2_6_code(|ba, _| ba.emit_tier2_put_tuple(
            x1,
            &[x0, nil],
            8
        ))),
        "49 c7 47 08 80 00 00 00 4c 8b 13 4d 89 57 10 49 c7 47 18 3b 00 00 00 4d 8d 57 0a 4c 89 53 08"
    );
    // mov r10d,NIL; mov [rsp],r10; mov [rsp+8],r10
    assert_eq!(
        t2_6_hex(&t2_6_code(
            |ba, _| ba.emit_tier2_init_yregs(&[Tier2Home::Y(0), Tier2Home::Y(1)])
        )),
        "41 ba 3b 00 00 00 4c 89 14 24 4c 89 54 24 08"
    );
    // add r15,24; a zero commit emits nothing.
    assert_eq!(
        t2_6_hex(&t2_6_code(|ba, _| ba.emit_tier2_commit_htop(24))),
        "49 83 c7 18"
    );
    assert!(t2_6_code(|ba, _| ba.emit_tier2_commit_htop(0)).is_empty());
}

/// The region heap test is `emit_gc_test`'s comparison over the pending terms and never calls
/// the collector: `lea r10,[r15 + pending + (need + S_RESERVED) * 8]; cmp r10,rsp; ja fail`
/// (erts uses rdx; tier-2 uses `TMP1` and keeps every value register for values).
/// `allocate` tests stack + heap words, then grows the frame.
#[test]
fn t2_6_heap_check_and_allocate_exit_instead_of_collecting() {
    let disp = |pending: i32, words: i32| {
        (pending + (words + arinsal_term::s_reserved() as i32) * 8) as u8
    };
    let check = t2_6_code(|ba, f| ba.emit_tier2_heap_check(16, 3, f));
    assert_eq!(
        t2_6_hex(&check),
        t2_6_hex(&[
            0x4d,
            0x8d,
            0x57,
            disp(16, 3),
            0x49,
            0x39,
            0xe2,
            0x0f,
            0x87,
            0,
            0,
            0,
            0
        ])
    );
    // Heap test of 2 + 3 words, ja over the frame, sub rsp,16.
    let alloc = t2_6_code(|ba, f| {
        ba.emit_tier2_heap_check(0, 2 + 3, f);
        ba.emit_tier2_allocate_frame(2);
    });
    assert_eq!(
        t2_6_hex(&alloc),
        t2_6_hex(&[
            0x4d,
            0x8d,
            0x57,
            disp(0, 5),
            0x49,
            0x39,
            0xe2,
            0x0f,
            0x87,
            4,
            0,
            0,
            0,
            0x48,
            0x83,
            0xec,
            0x10
        ])
    );
    // A heap-only allocate does not touch the frame.
    assert_eq!(
        t2_6_code(|ba, f| {
            ba.emit_tier2_heap_check(0, 3, f);
            ba.emit_tier2_allocate_frame(0);
        })
        .len(),
        13
    );
    // No call instruction (e8 / ff /2) anywhere: the collector runs in the baseline.
    assert!(!check.contains(&0xe8) && !alloc.contains(&0xe8));
}

/// `min/2` and `max/2` select with `cmovg` / `cmovl` like `emit_bif_min_max`; proved-small
/// operands drop the tag test and the generic `arith_compare_shared` path.
#[test]
fn t2_6_min_max_cmov_and_small_facts_drop_generic_path() {
    use super::super::beam_asm_global::{BeamGlobalAssembler, GLOBAL_LABELS};
    use crate::common::process_offsets::ProcessOffsets;

    crate::init_test_runtime();
    let mut ga = BeamGlobalAssembler::new(ProcessOffsets::ERTS_X86_64);
    for label in GLOBAL_LABELS {
        let l = ga.label(label);
        if ga.asm.a.label_location(l).is_none() {
            ga.asm.align_code(8);
            ga.asm.bind(l);
            ga.asm.emit(|e| e.ud2());
        }
    }
    let _global_mem = ga.codegen();
    let x0 = Tier2Operand::Home(Tier2Home::X(0));
    let x1 = Tier2Operand::Home(Tier2Home::X(1));
    let emit = |max: bool, fact: Tier2Fact| {
        let mut ba = BeamModuleAssembler::new_module(&ga, 4, 0);
        let mut stats = Tier2EmitStats::default();
        let start = ba.asm.get_offset();
        ba.emit_tier2_min_max(
            max,
            Tier2Loc::Home(Tier2Home::X(2)),
            (x0, fact),
            (x1, fact),
            &[Tier2Held {
                reg: enc::R8,
                home: Tier2Home::X(3),
                dirty: true,
            }],
            &mut stats,
        );
        let end = ba.asm.get_offset();
        ba.emit_dispatch_table();
        let code = ba.asm.a.finish().expect("finish min/max");
        (code.code[start..end].to_vec(), stats.subchecks_omitted)
    };
    let small = Tier2Fact::small(7);
    for max in [false, true] {
        // cmovg rdi,rsi (min) / cmovl rdi,rsi (max): 48 0f 4f fe / 48 0f 4c fe.
        let cmov: &[u8] = if max {
            &[0x48, 0x0f, 0x4c, 0xfe]
        } else {
            &[0x48, 0x0f, 0x4f, 0xfe]
        };
        let (any, any_omitted) = emit(max, Tier2Fact::ANY);
        let (proved, proved_omitted) = emit(max, small);
        assert!(any.windows(4).any(|w| w == cmov), "max={max}");
        similar_asserts::assert_eq!((any_omitted, proved_omitted), (0, 1));
        // The unknown case pushes both operands around the shared comparison; the proved
        // case is three-address through TMP1 for a slot destination: mov r10,[rbx];
        // cmp r10,[rbx+8]; cmovg/cmovl r10,[rbx+8]; mov [rbx+16],r10.
        assert!(
            any.windows(2).any(|w| w == [0x57, 0x56]),
            "push rdi; push rsi"
        );
        // The held r8 goes to its home, not below E: mov [rbx+24],r8 / mov r8,[rbx+24].
        assert!(
            any.windows(4).any(|w| w == [0x4c, 0x89, 0x43, 0x18]),
            "store r8"
        );
        assert!(
            any.windows(4).any(|w| w == [0x4c, 0x8b, 0x43, 0x18]),
            "reload r8"
        );
        assert!(!any.windows(2).any(|w| w == [0x41, 0x50]), "no push r8");
        let cc = if max { 0x4c } else { 0x4f };
        similar_asserts::assert_eq!(
            t2_6_hex(&proved),
            t2_6_hex(&[
                0x4c, 0x8b, 0x13, 0x4c, 0x3b, 0x53, 0x08, 0x4c, 0x0f, cc, 0x53, 0x08, 0x4c, 0x89,
                0x53, 0x10
            ])
        );
    }
}

/// `get_list` reads the cell pointer once and moves each half as one word, for adjacent
/// destinations too, and `put_cons` stores adjacent operands word by word: a 16-byte load of two
/// words written apart waits for both stores (docs/runtime/jit-slot-pair-moves.md).
#[test]
fn t2_6_get_list_and_put_cons_move_word_by_word() {
    let x0 = Tier2Operand::Home(Tier2Home::X(0));
    let x1 = Tier2Operand::Home(Tier2Home::X(1));
    let x2 = Tier2Operand::Home(Tier2Home::X(2));
    if !super::super::beam_asm::BeamAssembler::has_cpu_feature(
        super::super::beam_asm::CpuFeature::Avx,
    ) {
        return;
    }
    // mov r10,[rbx]; vmovq xmm0,[r10-1]; vmovq [hd],xmm0; vmovq xmm0,[r10+7]; vmovq [tl],xmm0: the
    // cell pointer stays in r10 and the halves go through xmm0, so no value register is written
    // and the head may land before the tail is read.
    for (hd, tl, code) in [
        (
            3,
            0,
            "4c 8b 13 c4 c1 7a 7e 42 ff c5 f9 d6 43 18 c4 c1 7a 7e 42 07 c5 f9 d6 03",
        ),
        (
            1,
            2,
            "4c 8b 13 c4 c1 7a 7e 42 ff c5 f9 d6 43 08 c4 c1 7a 7e 42 07 c5 f9 d6 43 10",
        ),
        (
            2,
            1,
            "4c 8b 13 c4 c1 7a 7e 42 ff c5 f9 d6 43 10 c4 c1 7a 7e 42 07 c5 f9 d6 43 08",
        ),
    ] {
        let (hd, tl) = (Tier2Home::X(hd), Tier2Home::X(tl));
        let ours =
            t2_6_code(|ba, _| ba.emit_tier2_get_list(Tier2Loc::Home(hd), Tier2Loc::Home(tl), x0));
        assert_eq!(t2_6_hex(&ours), code);
    }
    // Reversed pair in X1/X2 as `rev/2` has it: mov r10,[rbx+16]; mov [r15],r10; mov r10,[rbx+8];
    // mov [r15+8],r10; lea r10,[r15+1]; mov [rbx+8],r10.
    let cons =
        t2_6_code(|ba, _| ba.emit_tier2_put_cons(Tier2Loc::Home(Tier2Home::X(1)), x2, x1, 0));
    assert_eq!(
        t2_6_hex(&cons),
        "4c 8b 53 10 4d 89 17 4c 8b 53 08 4d 89 57 08 4d 8d 57 01 4c 89 53 08"
    );
    // Consecutive operands at a pending offset: mov r10,[rbx+8]; mov [r15+16],r10;
    // mov r10,[rbx+16]; mov [r15+24],r10; lea r10,[r15+17]; mov [rbx+24],r10.
    let cons =
        t2_6_code(|ba, _| ba.emit_tier2_put_cons(Tier2Loc::Home(Tier2Home::X(3)), x1, x2, 16));
    assert_eq!(
        t2_6_hex(&cons),
        "4c 8b 53 08 4d 89 57 10 4c 8b 53 10 4d 89 57 18 4d 8d 57 11 4c 89 53 18"
    );
}

/// `+` of a register and a slot into a register reads both in place and writes no value register
/// but its destination (`TMP1` carries the tag test), and an overflow exits before anything else is
/// written.
#[test]
fn three_address_add_writes_only_its_destination() {
    let x1 = Tier2Operand::Home(Tier2Home::X(1));
    let mut stats = Tier2EmitStats::default();
    let code = t2_6_code(|ba, exit| {
        ba.emit_tier2_int_arith(
            Tier2IntOp::Add,
            Tier2Loc::Reg(arinsal_x64::enc::R9),
            (Tier2Operand::Reg(arinsal_x64::enc::R8), Tier2Fact::ANY),
            (x1, Tier2Fact::ANY),
            false,
            true,
            exit,
            &mut stats,
        );
    });
    // mov r10,r8; and r10,[rbx+8]; and r10d,15; cmp r10d,15; jne exit;
    // lea r9,[r8-15]; add r9,[rbx+8]; jo exit
    assert_eq!(
        t2_6_hex(&code),
        "4d 89 c2 4c 23 53 08 41 83 e2 0f 41 83 fa 0f 0f 85 0e 00 00 00 \
         4d 8d 48 f1 4c 03 4b 08 0f 80 00 00 00 00"
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    );
    // `-` of two words sets the tag after the overflow test: sub; jo; or 15.
    let code = t2_6_code(|ba, exit| {
        ba.emit_tier2_int_arith(
            Tier2IntOp::Sub,
            Tier2Loc::Reg(arinsal_x64::enc::R9),
            (Tier2Operand::Reg(arinsal_x64::enc::R8), Tier2Fact::small(3)),
            (x1, Tier2Fact::small(1)),
            false,
            true,
            exit,
            &mut stats,
        );
    });
    // mov r9,r8; sub r9,[rbx+8]; jo exit; or r9,15
    assert_eq!(
        t2_6_hex(&code),
        "4d 89 c1 4c 2b 4b 08 0f 80 04 00 00 00 49 83 c9 0f"
    );
}

/// `=:=` of two unknown terms compares in place and calls out only on its slow path, which stores
/// the stale registers it is given to their homes, moves the operands into the call's arguments in
/// one parallel move (here a swap through `TMP1`) before entering the runtime, tests the result,
/// and reloads every given register from its home after leaving.
#[test]
fn eq_exact_slow_path_spills_the_given_registers_to_their_homes() {
    use arinsal_x64::enc::{R8, RAX, RDI, RSI};
    let held = [
        Tier2Held {
            reg: R8,
            home: Tier2Home::X(5),
            dirty: true,
        },
        Tier2Held {
            reg: RAX,
            home: Tier2Home::X(6),
            dirty: false,
        },
        Tier2Held {
            reg: RDI,
            home: Tier2Home::Y(0),
            dirty: true,
        },
        Tier2Held {
            reg: RSI,
            home: Tier2Home::X(7),
            dirty: false,
        },
    ];
    let code = t2_6_code(|ba, fail| {
        let mut stats = Tier2EmitStats::default();
        ba.emit_tier2_test(
            Tier2Test::IsEqExact,
            &[
                (Tier2Operand::Reg(RSI), Tier2Fact::ANY),
                (Tier2Operand::Reg(RDI), Tier2Fact::ANY),
            ],
            fail,
            &held,
            &mut stats,
        );
    });
    let hex = t2_6_hex(&code);
    // cmp rsi,rdi in place, then the tag test through r10 (mov r10,rsi; or r10,rdi).
    assert!(hex.starts_with("48 39 fe"), "{hex}");
    assert!(hex.contains("49 89 f2 49 09 fa"), "{hex}");
    // mov [rbx+0x28],r8; mov [rsp],rdi (only the stale homes, `y0` while `E` is the Erlang
    // stack); mov r10,rdi; mov rdi,rsi; mov rsi,r10 (the operands swap into ARG1/ARG2).
    assert!(
        hex.contains("4c 89 43 28 48 89 3c 24 49 89 fa 48 89 f7 4c 89 d6"),
        "{hex}"
    );
    // test eax,eax; leaving the runtime; mov r8,[rbx+0x28]; mov rax,[rbx+0x30];
    // mov rdi,[rsp]; mov rsi,[rbx+0x38].
    assert!(hex.contains("85 c0"), "{hex}");
    assert!(
        hex.contains("4c 8b 43 28 48 8b 43 30 48 8b 3c 24 48 8b 73 38"),
        "{hex}"
    );
    assert_no_erlang_stack_push(&hex);
}

/// No `push`/`pop` of a value register and no move of `E` (rsp): a slow-path call may use
/// only `S_REDZONE` words below `E` (erl_vm.h), which its return address takes.
fn assert_no_erlang_stack_push(hex: &str) {
    for op in [
        "41 50",
        "41 51",
        "41 53",
        "41 58",
        "41 59",
        "41 5b",
        "48 8d 64 24",
    ] {
        assert!(!hex.contains(op), "{op} in {hex}");
    }
}

/// `<` of two unknown terms with five value registers live across it (the `gb_trees:lookup_1/2`
/// loop holds the key, the tree and the node key in r8, r9, r11) calls `arith_compare_shared` on
/// its slow path with only its return address below `E`; pushing the registers there overran the
/// stack gap into the heap top, where the collector found the return address as a list pointer.
#[test]
fn is_lt_slow_path_keeps_the_erlang_stack_within_the_redzone() {
    use super::super::beam_asm_global::{BeamGlobalAssembler, GLOBAL_LABELS};
    use crate::common::process_offsets::ProcessOffsets;
    use arinsal_x64::enc::{R8, R9, R11, RCX, RDX};

    crate::init_test_runtime();
    let mut ga = BeamGlobalAssembler::new(ProcessOffsets::ERTS_X86_64);
    for label in GLOBAL_LABELS {
        let l = ga.label(label);
        if ga.asm.a.label_location(l).is_none() {
            ga.asm.align_code(8);
            ga.asm.bind(l);
            ga.asm.emit(|e| e.ud2());
        }
    }
    let _global_mem = ga.codegen();
    let held: Vec<Tier2Held> = [R8, R9, R11, RCX, RDX]
        .into_iter()
        .zip(0u32..)
        .map(|(reg, k)| Tier2Held {
            reg,
            home: Tier2Home::X(2 + k),
            dirty: k % 2 == 0,
        })
        .collect();
    for test in [Tier2Test::IsLt, Tier2Test::IsGe, Tier2Test::IsEq] {
        let mut ba = BeamModuleAssembler::new_module(&ga, 8, 0);
        let fail = ba.asm.new_label();
        let mut stats = Tier2EmitStats::default();
        let start = ba.asm.get_offset();
        ba.emit_tier2_test(
            test,
            &[
                (Tier2Operand::Reg(R8), Tier2Fact::ANY),
                (Tier2Operand::Reg(R11), Tier2Fact::ANY),
            ],
            fail,
            &held,
            &mut stats,
        );
        let end = ba.asm.get_offset();
        ba.asm.bind(fail);
        ba.emit_dispatch_table();
        let code = ba.asm.a.finish().expect("finish test");
        let hex = t2_6_hex(&code.code[start..end]);
        // mov [rbx+0x10],r8; mov [rbx+0x20],r11; mov [rbx+0x30],rdx (the stale ones), the
        // call (e8), then mov r8,[rbx+0x10]; mov r9,[rbx+0x18]; mov r11,[rbx+0x20];
        // mov rcx,[rbx+0x28]; mov rdx,[rbx+0x30].
        let spill = "4c 89 43 10 4c 89 5b 20 48 89 53 30 e8";
        let reload = "4c 8b 43 10 4c 8b 4b 18 4c 8b 5b 20 48 8b 4b 28 48 8b 53 30";
        assert!(hex.contains(spill), "{test:?}: {hex}");
        assert!(hex.contains(reload), "{test:?}: {hex}");
        assert_no_erlang_stack_push(&hex);
    }
}

/// A checked `bsl` by a small constant multiplies, so that the overflow flag tells; a known left
/// operand leaves one comparison of the count with its largest shift.
#[test]
fn shift_left_checks_the_product_or_the_count() {
    use arinsal_x64::enc::{R8, R9};
    let r8 = Tier2Operand::Reg(R8);
    let mut stats = Tier2EmitStats::default();
    let mut code = |l, r, small| {
        let code = t2_6_code(|ba, exit| {
            let dst = Tier2Loc::Reg(R9);
            ba.emit_tier2_int_arith(Tier2IntOp::Bsl, dst, l, r, small, true, exit, &mut stats);
        });
        t2_6_hex(&code)
    };
    let six = (Tier2Operand::Immed((6 << 4) | 0x0f), Tier2Fact::small(6));
    // imul rax,r8,64; jo exit; lea rax,[rax-945]; mov r9,rax
    assert_eq!(
        code((r8, Tier2Fact::small(3)), six, false),
        "49 6b c0 40 0f 80 0a 00 00 00 48 8d 80 4f fc ff ff 49 89 c1"
    );
    // lea rax,[r8-15]; shl rax,6; or rax,15; mov r9,rax
    assert_eq!(
        code((r8, Tier2Fact::small(3)), six, true),
        "49 8d 40 f1 48 c1 e0 06 48 83 c8 0f 49 89 c1"
    );
    for c in 0..=63 {
        let count = (
            Tier2Operand::Immed((c << 4) | 0x0f),
            Tier2Fact::small(c as i64),
        );
        let code = code((r8, Tier2Fact::ANY), count, false);
        // imul rax,r8,imm32 or imm8
        let product = code.contains("49 69 c0") || code.contains("49 6b c0");
        assert_eq!(product, c <= 27, "bsl {c}");
    }
    let one = (Tier2Operand::Immed((1 << 4) | 0x0f), Tier2Fact::small(1));
    let count = Tier2Fact {
        union_bits: type_id::INTEGER,
        min: Some(0),
        max: Some(59),
        exact_tuple_arity: None,
    };
    // mov rsi,r8; mov rcx,rsi; sar rcx,4; cmp rcx,58; ja exit; mov eax,16; shl rax,cl; or rax,15; mov r9,rax
    assert_eq!(
        code(one, (r8, count), false),
        "4c 89 c6 48 89 f1 48 c1 f9 04 48 83 f9 3a 0f 87 0f 00 00 00 b8 10 00 00 00 48 d3 e0 48 83 c8 0f 49 89 c1"
    );
    let count = Tier2Fact {
        max: Some(58),
        ..count
    };
    // the same without the comparison
    assert_eq!(
        code(one, (r8, count), false),
        "4c 89 c6 48 89 f1 48 c1 f9 04 b8 10 00 00 00 48 d3 e0 48 83 c8 0f 49 89 c1"
    );
}

/// The product that stands for the shift is taken of the tagged word: it overflows exactly where
/// the shifted integer is no small one, and otherwise has it above the tag bits it takes away.
#[test]
fn the_product_of_the_tagged_word_overflows_as_the_shift() {
    let small = i128::from(arinsal_term::MIN_SMALL)..=i128::from(arinsal_term::MAX_SMALL);
    use super::arith::PRODUCT_COUNT_MAX;
    let carried = |c: i64| (15i64 << c) - 15;
    assert!(fits_i32(carried(PRODUCT_COUNT_MAX)) && !fits_i32(carried(PRODUCT_COUNT_MAX + 1)));
    for c in 0..=PRODUCT_COUNT_MAX {
        let end = 1i64 << (59 - c);
        for k in [-end - 1, -end, 1 - end, -1, 0, 1, end - 1, end, end + 1] {
            if !small.contains(&i128::from(k)) {
                continue;
            }
            let shifted = i128::from(k) << c;
            let product = ((k << 4) | 15).checked_mul(1 << c);
            assert_eq!(product.is_some(), small.contains(&shifted), "{k} bsl {c}");
            if let Some(product) = product {
                assert_eq!(product - ((15 << c) - 15), ((k << c) << 4) | 15);
            }
        }
    }
}

/// The tests of a loop's preheader: a small, and a small that is not negative.
#[test]
fn small_and_from_zero_tests_read_the_register_in_place() {
    use crate::common::tier2::TIER2_FROM_ZERO;
    let r8 = Tier2Operand::Reg(arinsal_x64::enc::R8);
    let number = Tier2Fact {
        union_bits: type_id::INTEGER,
        ..Tier2Fact::ANY
    };
    let mut stats = Tier2EmitStats::default();
    let mut code = |test, fact| {
        let code =
            t2_6_code(|ba, fail| ba.emit_tier2_test(test, &[(r8, fact)], fail, &[], &mut stats));
        t2_6_hex(&code)
    };
    let (min, max) = TIER2_FROM_ZERO;
    let from_zero = Tier2Test::IsIntInRange { min, max };
    // lea r10d,[r8+1]; test r10b,15; jne fail
    assert_eq!(
        code(Tier2Test::IsSmall, Tier2Fact::ANY),
        "45 8d 50 01 41 f6 c2 0f 0f 85 00 00 00 00"
    );
    // test r8b,1; je fail
    assert_eq!(
        code(Tier2Test::IsSmall, number),
        "41 f6 c0 01 0f 84 00 00 00 00"
    );
    // lea rax,[r8-15]; test al,15; jne fail; test rax,rax; js fail
    assert_eq!(
        code(from_zero, Tier2Fact::ANY),
        "49 8d 40 f1 a8 0f 0f 85 09 00 00 00 48 85 c0 0f 88 00 00 00 00"
    );
    // lea rax,[r8-15]; test rax,rax; js fail
    assert_eq!(
        code(from_zero, Tier2Fact::small(1)),
        "49 8d 40 f1 48 85 c0 0f 88 00 00 00 00"
    );
}
