use super::*;
use arinsal_a64::enc::Emitter;

/// The words `f` emits into a fresh assembler.
fn words(f: impl FnOnce(&mut BeamModuleAssembler)) -> Vec<u32> {
    let mut ba = BeamModuleAssembler::blank();
    let start = ba.tier2_offset() / 4;
    f(&mut ba);
    let end = ba.tier2_offset() / 4;
    ba.code.finish().expect("finish tier-2 code")[start..end].to_vec()
}

/// The words of the instructions `f` encodes.
fn expect(f: impl FnOnce(&mut Emitter) -> Result<(), arinsal_a64::enc::EncodeError>) -> Vec<u32> {
    let mut e = Emitter::new();
    f(&mut e).expect("encode expectation");
    e.words
}

const fn x(i: u32) -> Tier2Loc {
    Tier2Loc::Home(Tier2Home::X(i))
}

const fn xo(i: u32) -> Tier2Operand {
    Tier2Operand::Home(Tier2Home::X(i))
}

#[test]
fn homes_map_to_register_backed_xregs_x_array_and_stack() {
    assert_eq!(Tier2Home::X(0).loc(), HomeLoc::Reg(Gpr::x(25)));
    assert_eq!(Tier2Home::X(5).loc(), HomeLoc::Reg(Gpr::x(16)));
    assert_eq!(
        Tier2Home::X(6).loc(),
        HomeLoc::Mem(SCHEDULER_REGS, x_ref(6))
    );
    assert_eq!(Tier2Home::Y(3).loc(), HomeLoc::Mem(E, 24));
    // No value register is pinned by BeamAsm or is one of the always-scratch registers.
    for r in TIER2_VALUE_REGS {
        assert!(![8, 9, 14, 15, 16, 18].contains(&r.number) && r.number < 19);
    }
    assert!(Tier2Clobber::SCRATCH.clobbers(Gpr::x(0)));
    assert!(!Tier2Clobber::SCRATCH.clobbers(Gpr::x(10)));
    assert!(Tier2Clobber::ALL.is_all());
}

#[test]
fn moves_use_registers_for_backed_xregs_and_memory_for_the_rest() {
    assert_eq!(
        words(|ba| ba.emit_tier2_move(x(0), xo(1))),
        expect(|e| e.mov_reg(Gpr::x(25), Gpr::x(26)))
    );
    assert_eq!(
        words(|ba| ba.emit_tier2_move(x(6), xo(7))),
        expect(|e| {
            e.ldr_uoff(TMP1, SCHEDULER_REGS, x_ref(7))?;
            e.str_uoff(TMP1, SCHEDULER_REGS, x_ref(6))
        })
    );
    assert_eq!(
        words(|ba| ba.emit_tier2_move(x(6), xo(2))),
        expect(|e| e.str_uoff(Gpr::x(27), SCHEDULER_REGS, x_ref(6)))
    );
    assert_eq!(
        words(|ba| ba.emit_tier2_move(x(6), Tier2Operand::Word(0))),
        expect(|e| e.str_uoff(Gpr::xzr(), SCHEDULER_REGS, x_ref(6)))
    );
    assert_eq!(
        words(|ba| ba.emit_tier2_move(Tier2Loc::Reg(Gpr::x(10)), Tier2Operand::Immed(0x3b))),
        expect(|e| e.mov_const(Gpr::x(10), 0x3b))
    );
    assert!(words(|ba| ba.emit_tier2_move(x(3), xo(3))).is_empty());
}

#[test]
fn parallel_moves_resolve_register_and_memory_cycles() {
    // A register cycle needs only TMP1.
    assert_eq!(
        words(|ba| ba.emit_tier2_parallel_moves(&[(x(0), xo(1)), (x(1), xo(0))])),
        expect(|e| {
            e.mov_reg(TMP1, Gpr::x(25))?;
            e.mov_reg(Gpr::x(25), Gpr::x(26))?;
            e.mov_reg(Gpr::x(26), TMP1)
        })
    );
    // A memory cycle saves its first destination in TMP_MEM1q.
    let saved = tmp_mem_ref(0);
    assert_eq!(
        words(|ba| ba.emit_tier2_parallel_moves(&[(x(6), xo(7)), (x(7), xo(6))])),
        expect(|e| {
            e.ldr_uoff(TMP1, SCHEDULER_REGS, x_ref(6))?;
            e.str_uoff(TMP1, SCHEDULER_REGS, saved)?;
            e.ldr_uoff(TMP1, SCHEDULER_REGS, x_ref(7))?;
            e.str_uoff(TMP1, SCHEDULER_REGS, x_ref(6))?;
            e.ldr_uoff(TMP1, SCHEDULER_REGS, saved)?;
            e.str_uoff(TMP1, SCHEDULER_REGS, x_ref(7))
        })
    );
    // A chain runs from its free end; constants go last.
    assert_eq!(
        words(|ba| ba.emit_tier2_parallel_moves(&[
            (x(1), xo(0)),
            (x(2), xo(1)),
            (x(0), Tier2Operand::Immed(0x3b)),
        ])),
        expect(|e| {
            e.mov_reg(Gpr::x(27), Gpr::x(26))?;
            e.mov_reg(Gpr::x(26), Gpr::x(25))?;
            e.mov_const(Gpr::x(25), 0x3b)
        })
    );
}

#[test]
fn check_yield_subtracts_its_cost_and_branches_when_out() {
    let w = words(|ba| {
        let fail = ba.tier2_new_label();
        ba.emit_tier2_check_yield(3, fail);
        ba.tier2_bind(fail);
    });
    assert_eq!(w[0], expect(|e| e.subs_imm(FCALLS, FCALLS, 3, false))[0]);
    assert_eq!(w[1], expect(|e| e.b_cond(Cond::Le, 1))[0]);
    assert!(
        words(|ba| {
            let fail = ba.tier2_new_label();
            ba.emit_tier2_check_yield(0, fail);
            ba.tier2_bind(fail);
        })
        .is_empty()
    );
}

const HTOP: Gpr = Gpr::x(23);

#[test]
fn is_list_takes_cons_by_tst_and_nil_by_conditional_compare() {
    let w = words(|ba| {
        let fail = ba.tier2_new_label();
        let args = [(xo(0), Tier2Fact::ANY)];
        ba.emit_tier2_test(
            Tier2Test::IsList,
            &args,
            fail,
            &[],
            &mut Tier2EmitStats::default(),
        );
        ba.tier2_bind(fail);
    });
    assert_eq!(
        w,
        expect(|e| {
            e.tst_imm(Gpr::x(25), 2)?;
            e.mov_const(SUPER_TMP, NIL)?;
            e.ccmp_reg(Gpr::x(25), SUPER_TMP, 0b0100, Cond::Ne)?;
            e.b_cond(Cond::Ne, 1)
        })
    );
}

#[test]
fn int_in_range_compares_the_offset_unsigned() {
    // 1 =< X0 =< 10 on tagged smalls: 0x1f and 0xaf.
    let w = words(|ba| {
        let fail = ba.tier2_new_label();
        let args = [(xo(0), Tier2Fact::ANY)];
        let test = Tier2Test::IsIntInRange {
            min: 0x1f,
            max: 0xaf,
        };
        ba.emit_tier2_test(test, &args, fail, &[], &mut Tier2EmitStats::default());
        ba.tier2_bind(fail);
    });
    assert_eq!(
        w,
        expect(|e| {
            e.sub_imm(TMP1, Gpr::x(25), 0x1f, false)?;
            e.tst_imm(TMP1, 0xf)?;
            e.b_cond(Cond::Ne, 3)?;
            e.cmp_imm(TMP1, 0x90, false)?;
            e.b_cond(Cond::Hi, 1)
        })
    );
}

#[test]
fn get_list_loads_both_words_with_one_ldp() {
    assert_eq!(
        words(|ba| ba.emit_tier2_get_list(x(0), x(1), xo(2))),
        expect(|e| {
            e.and_imm(SUPER_TMP, Gpr::x(27), !7)?;
            e.ldp(Gpr::x(25), Gpr::x(26), SUPER_TMP, 0)
        })
    );
    // Adjacent X-array homes are written back with one `stp`.
    assert_eq!(
        words(|ba| ba.emit_tier2_get_list(x(6), x(7), xo(0))),
        expect(|e| {
            e.and_imm(SUPER_TMP, Gpr::x(25), !7)?;
            e.ldp(TMP1, TMP2, SUPER_TMP, 0)?;
            e.stp(TMP1, TMP2, SCHEDULER_REGS, x_ref(6) as i16)
        })
    );
}

#[test]
fn put_cons_stores_the_cell_with_one_stp_and_tags_the_pointer() {
    assert_eq!(
        words(|ba| ba.emit_tier2_put_cons(x(0), xo(1), Tier2Operand::Immed(NIL), 16)),
        expect(|e| {
            e.mov_const(TMP2, NIL)?;
            e.stp(Gpr::x(26), TMP2, HTOP, 16)?;
            e.add_imm(Gpr::x(25), HTOP, 17, false)
        })
    );
}

#[test]
fn select_val_merges_values_one_bit_apart() {
    // Smalls 1 and 3 (0x1f, 0x3f) to one target: one `orr` of bit 5 and one compare.
    let w = words(|ba| {
        let fail = ba.tier2_new_label();
        let target = ba.tier2_new_label();
        ba.emit_tier2_select_val(xo(0), fail, &[(0x1f, target), (0x3f, target)]);
        ba.tier2_bind(fail);
        ba.tier2_bind(target);
    });
    assert_eq!(
        w,
        expect(|e| {
            e.orr_imm(TMP2, Gpr::x(25), 0x20)?;
            e.cmp_imm(TMP2, 0x3f, false)?;
            e.b_cond(Cond::Eq, 2)?;
            e.b(1)
        })
    );
}

#[test]
fn jump_on_val_embeds_a_short_table_after_the_branch() {
    let w = words(|ba| {
        let fail = ba.tier2_new_label();
        let targets = [ba.tier2_new_label(), ba.tier2_new_label()];
        let stats = &mut Tier2EmitStats::default();
        ba.emit_tier2_jump_on_val(xo(0), Tier2Fact::ANY, 1, fail, &targets, stats);
        ba.tier2_bind(fail);
        for t in targets {
            ba.tier2_bind(t);
        }
    });
    let code = expect(|e| {
        e.and_imm(TMP2, Gpr::x(25), 0xf)?;
        e.cmp_imm(TMP2, 0xf, false)?;
        e.b_cond(Cond::Ne, 12)?;
        e.asr_imm(TMP1, Gpr::x(25), 4)?;
        e.sub_imm(TMP1, TMP1, 1, false)?;
        e.cmp_imm(TMP1, 2, false)?;
        e.b_cond(Cond::Cs, 8)?;
        e.adr(TMP2, 12)?;
        e.ldr_regoff(TMP2, TMP2, TMP1, 3)?;
        e.br(TMP2)
    });
    // The two 64-bit entries follow the `br`; `place()` fills them.
    assert_eq!(w.len(), code.len() + 4);
    assert_eq!(w[..code.len()], code[..]);
}

#[test]
fn select_val_tests_other_pairs_with_a_conditional_compare() {
    // Smalls 0 and 3 (0x0f, 0x3f) differ in two bits.
    let w = words(|ba| {
        let fail = ba.tier2_new_label();
        let target = ba.tier2_new_label();
        ba.emit_tier2_select_val(xo(0), fail, &[(0x0f, target), (0x3f, target)]);
        ba.tier2_bind(fail);
        ba.tier2_bind(target);
    });
    assert_eq!(
        w,
        expect(|e| {
            e.cmp_imm(Gpr::x(25), 0x3f, false)?;
            e.ccmp_imm(Gpr::x(25), 0x0f, 0b0100, Cond::Ne)?;
            e.b_cond(Cond::Eq, 2)?;
            e.b(1)
        })
    );
}
