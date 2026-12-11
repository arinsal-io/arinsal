//! Tests of the ported predicate and generator bodies on operations built by hand, with the
//! results the C bodies give (beam/generators.tab, beam/predicates.tab, beam_transform_helpers.c).

use crate::beam_op::*;
use crate::erts_tables::*;
use crate::loader_state::{LoaderState, RestArgs, am, bif_id};
use crate::transform_helpers::{generators, predicates};
use arinsal_term::{Term, atoms, global_atoms};
use arinsal_test_child::CommandExt as _;
use similar_asserts::assert_eq;

fn arg(ty: u8, val: u64) -> BeamOpArg {
    BeamOpArg::new(ty, val)
}

/// The loader state of `lists` after `beam_load_prepare_emit`.
fn lists_stp() -> Option<LoaderState> {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let output = arinsal_test_child::timeout()
        .args([
            "30",
            "erl",
            "-noshell",
            "-eval",
            "io:format(\"~s\", [code:which(lists)]), halt().",
        ])
        .output_polled()
        .ok()?;
    let path = String::from_utf8(output.stdout).ok()?;
    let bytes = std::fs::read(path.trim()).ok()?;
    let mut stp = LoaderState::new();
    crate::beamfile_read(&bytes, &mut stp.beam).ok()?;
    stp.prepare_code_tables(false, crate::CoverageMode::None)
        .ok()?;
    Some(stp)
}

/// An operation with the given operands, as a rule leaves it for a generator.
fn op_with(st: &mut LoaderState, args: &[BeamOpArg]) -> RestArgs {
    let id = st.new_op(GENOP_SELECT_VAL_3, args.len());
    st.ops.op_mut(id).spill(args.len(), 0);
    for (at, value) in args.iter().enumerate() {
        st.ops.op_mut(id).set_a(at, *value);
    }
    RestArgs {
        op: id,
        start: 0,
        len: args.len(),
    }
}

fn pairs(values: &[(u64, u64)]) -> Vec<BeamOpArg> {
    values
        .iter()
        .flat_map(|(v, l)| [arg(TAG_I, *v), arg(TAG_F, *l)])
        .collect()
}

#[test]
fn am_constants_are_the_atom_table_indexes() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    assert_eq!(am("all"), u64::from(atoms::ALL.0));
    assert_eq!(am("erlang"), u64::from(atoms::ERLANG.0));
    assert_eq!(am("no_fail"), u64::from(atoms::NO_FAIL.0));
    for name in [
        "perf_counter",
        "call_on_load_function",
        "=:=",
        "ensure_exactly",
    ] {
        assert_eq!(
            u64::from(global_atoms().intern(name).unwrap().0),
            am(name),
            "{name}"
        );
    }
}

#[test]
fn bif_ids_name_the_bif_table_entries() {
    let spec = |id: u16| &arinsal_spec::BIFS[usize::from(id)];
    assert_eq!(spec(bif_id("splus_2")).name, "+");
    assert_eq!(spec(bif_id("and_2")).name, "and");
    assert_eq!(spec(bif_id("tuple_size_1")).name, "tuple_size");
    assert_eq!(spec(bif_id("node_0")).arity, 0);
}

#[test]
fn select_val_sorts_the_values_and_splits_the_labels() {
    let Some(mut st) = lists_stp() else {
        eprintln!("erl unavailable; skipping");
        return;
    };
    let rest = op_with(&mut st, &pairs(&[(5, 50), (3, 30), (9, 90)]));
    let op =
        generators::select_val(&mut st, arg(TAG_X, 0), arg(TAG_F, 1), arg(TAG_U, 6), rest).unwrap();
    let o = st.ops.op(op);
    assert_eq!(o.op, GENOP_I_SELECT_VAL_LINS_3);
    let vals: Vec<(u8, u64)> = o.args().iter().map(|a| (a.ty, a.val)).collect();
    assert_eq!(
        vals,
        [
            (TAG_X, 0),
            (TAG_F, 1),
            (TAG_U, 6),
            (TAG_I, 3),
            (TAG_I, 5),
            (TAG_I, 9),
            (TAG_F, 30),
            (TAG_F, 50),
            (TAG_F, 90)
        ]
    );
}

#[test]
fn select_val_sorts_literal_words_before_splitting_the_labels() {
    let mut st = lists_stp().expect("OTP 29.1.1 is required for this test");
    let atoms = global_atoms();
    let low = Term::atom(atoms.intern("zz_select_literal").unwrap());
    let high = Term::atom(atoms.intern("aa_select_literal").unwrap());
    assert!(low.word() < high.word());

    let low = arg(TAG_Q, st.add_literal(low, false) as u64);
    let high = arg(TAG_Q, st.add_literal(high, false) as u64);
    assert!(high.val < low.val);
    let low_target = arg(TAG_F, 10);
    let high_target = arg(TAG_F, 20);
    let rest = op_with(&mut st, &[high, high_target, low, low_target]);
    let select =
        generators::select_val(&mut st, arg(TAG_X, 0), arg(TAG_F, 1), arg(TAG_U, 4), rest).unwrap();
    assert_eq!(
        &st.ops.op(select).args()[3..],
        &[low, high, low_target, high_target]
    );
}

#[test]
fn jump_tab_fills_gaps_with_the_failure_label() {
    let Some(mut st) = lists_stp() else {
        eprintln!("erl unavailable; skipping");
        return;
    };
    let rest = op_with(&mut st, &pairs(&[(10, 1), (12, 2), (13, 3)]));
    assert!(predicates::use_jump_tab(&mut st, arg(TAG_U, 6), rest, 3));
    let op =
        generators::jump_tab(&mut st, arg(TAG_X, 0), arg(TAG_F, 99), arg(TAG_U, 6), rest).unwrap();
    let o = st.ops.op(op);
    assert_eq!(o.op, GENOP_I_JUMP_ON_VAL_4);
    let table: Vec<u64> = o.args()[4..].iter().map(|a| a.val).collect();
    assert_eq!(table, [1, 99, 2, 3]);
    assert_eq!((o.a(2).val, o.a(3).val), (10, 4));
}

#[test]
fn map_key_sort_orders_keys_like_a_flatmap() {
    let Some(mut st) = lists_stp() else {
        eprintln!("erl unavailable; skipping");
        return;
    };
    let rest = op_with(
        &mut st,
        &[
            arg(TAG_I, 7),
            arg(TAG_X, 1),
            arg(TAG_N, 0),
            arg(TAG_X, 2),
            arg(TAG_I, 3),
            arg(TAG_X, 3),
        ],
    );
    assert!(predicates::map_key_sort(&mut st, arg(TAG_U, 6), rest));
    let keys: Vec<(u8, u64)> = (0..3)
        .map(|k| {
            let a = rest.get(&st, 2 * k);
            (a.ty, a.val)
        })
        .collect();
    // Numbers sort before NIL in term order.
    assert_eq!(keys, [(TAG_I, 3), (TAG_I, 7), (TAG_N, 0)]);
    assert_eq!(rest.get(&st, 1).val, 3);
    assert_eq!(rest.get(&st, 5).val, 2);
    // A variable key among several is refused.
    let bad = op_with(
        &mut st,
        &[arg(TAG_X, 0), arg(TAG_X, 1), arg(TAG_I, 3), arg(TAG_X, 3)],
    );
    assert!(!predicates::map_key_sort(&mut st, arg(TAG_U, 4), bad));
}

#[test]
fn new_small_map_lit_reuses_the_dynamic_key_tuple() {
    let Some(mut st) = lists_stp() else {
        eprintln!("erl unavailable; skipping");
        return;
    };
    let first = op_with(&mut st, &[arg(TAG_I, 3), arg(TAG_X, 1)]);
    let second = op_with(&mut st, &[arg(TAG_I, 3), arg(TAG_X, 2)]);
    let third = op_with(&mut st, &[arg(TAG_I, 7), arg(TAG_X, 3)]);
    let emit = |st: &mut LoaderState, rest| {
        let op =
            generators::new_small_map_lit(st, arg(TAG_X, 0), arg(TAG_U, 4), arg(TAG_U, 2), rest)
                .unwrap();
        let key = st.ops.op(op).a(2);
        assert_eq!(key.ty, TAG_Q);
        key.val as i64
    };
    // `gen.new_small_map_lit` passes deduplicate=1 to `beamfile_add_literal` in both JITs. The
    // dynamic table already holds what `beamfile_read` added (the line table's file names).
    let next = !(st.beam().dynamic_literals.count() as i64);
    assert_eq!(emit(&mut st, first), next);
    assert_eq!(emit(&mut st, second), next);
    assert_eq!(emit(&mut st, third), next - 1);
}

#[test]
fn registers_compare_without_their_type_index() {
    let Some(mut st) = lists_stp() else {
        eprintln!("erl unavailable; skipping");
        return;
    };
    let typed = arg(TAG_X, 3 | (5 << 10));
    assert!(predicates::equal(&mut st, typed, arg(TAG_X, 3)));
    assert!(!predicates::distinct(&mut st, typed, arg(TAG_X, 3)));
    assert!(predicates::equal(&mut st, arg(TAG_N, 0), arg(TAG_N, 5)));
    #[cfg(target_arch = "aarch64")]
    {
        assert!(predicates::consecutive_xregs(
            &mut st,
            arg(TAG_X, 6),
            arg(TAG_X, 7)
        ));
        assert!(!predicates::consecutive_xregs(
            &mut st,
            arg(TAG_X, 5),
            arg(TAG_X, 6)
        ));
    }
}

#[test]
fn bs_match_with_an_unknown_command_becomes_bad_bs_match() {
    let Some(mut st) = lists_stp() else {
        eprintln!("erl unavailable; skipping");
        return;
    };
    let unknown = arg(TAG_A, am("hibernate"));
    let rest = op_with(&mut st, &[unknown]);
    let op =
        generators::bs_match(&mut st, arg(TAG_F, 1), arg(TAG_X, 0), arg(TAG_U, 1), rest).unwrap();
    assert_eq!(st.ops.op(op).op, GENOP_BAD_BS_MATCH_1);
    assert_eq!(st.ops.op(op).a(0), unknown);
}
