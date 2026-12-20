//! The frame counts of [`Analysis::depths`] on functions built by hand, against the Y-slot
//! count `beam_validator.erl` keeps (`numy`) for every frame instruction.

use super::*;
use similar_asserts::assert_eq;

const X0: BeamOpArg = BeamOpArg::new(TAG_X, 0);
const Y0_ARG: BeamOpArg = BeamOpArg::new(TAG_Y, 0);

fn u(val: u64) -> BeamOpArg {
    BeamOpArg::new(TAG_U, val)
}

fn f(label: u64) -> BeamOpArg {
    BeamOpArg::new(TAG_F, label)
}

/// The function label of every built function; its entry label is the next one.
const FUNC: u64 = 10;

/// `int_func_start`, the entry label, `body`, `int_func_end`, chained as the reader chains
/// them: `depths` of its body, by position in the function (`None`: no path reaches it), or
/// `None` when two paths meet with different frames.
fn depths(body: &[(i32, &[BeamOpArg])]) -> Option<Vec<Option<u16>>> {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut st = LoaderState::new();
    let start = [u(FUNC), u(0), u(0), u(0), u(1)];
    let entry = [u(FUNC + 1)];
    let end = [u(0), u(0)];
    let ops = [
        (GENOP_INT_FUNC_START_5, &start[..]),
        (GENOP_LABEL_1, &entry[..]),
    ]
    .into_iter()
    .chain(body.iter().copied())
    .chain([(GENOP_INT_FUNC_END_2, &end[..])]);
    let mut first = None;
    let mut last: Option<OpId> = None;
    for (op, args) in ops {
        let id = st.new_op(op, args.len());
        for (at, &value) in args.iter().enumerate() {
            st.ops.op_mut(id).set_a(at, value);
        }
        match last {
            Some(prev) => st.ops.op_mut(prev).next = Some(id),
            None => first = Some(id),
        }
        last = Some(id);
    }
    let mut chain = FunctionOps::default();
    chain.read(&st, first.unwrap());
    let func = Func {
        st: &st,
        ops: &chain.ops,
    };
    let mut a = Analysis::new(&st);
    a.body(&st, &func).expect("the analysis models the body");
    if !a.depths(&func) {
        return None;
    }
    let mut by_pos = vec![None; func.len()];
    for (i, &p) in a.pos.iter().enumerate() {
        by_pos[p as usize] = (a.depth[i] != NO_DEPTH).then_some(a.depth[i]);
    }
    // Positions of the body only: `int_func_start` and the entry label are not in it.
    Some(by_pos[BASE + 1..func.len() - 1].to_vec())
}

#[test]
fn allocate_forms_set_the_frame_and_deallocate_drops_it() {
    for (op, args) in [
        (GENOP_ALLOCATE_2, &[u(2), u(1)][..]),
        (GENOP_ALLOCATE_HEAP_3, &[u(2), u(4), u(1)][..]),
        (GENOP_ALLOCATE_ZERO_2, &[u(2), u(1)][..]),
        (GENOP_ALLOCATE_HEAP_ZERO_3, &[u(2), u(4), u(1)][..]),
    ] {
        let body: [(i32, &[BeamOpArg]); 4] = [
            (op, args),
            (GENOP_MOVE_2, &[X0, Y0_ARG]),
            (GENOP_DEALLOCATE_1, &[u(2)]),
            (GENOP_RETURN_0, &[]),
        ];
        assert_eq!(
            depths(&body),
            Some(vec![Some(0), Some(2), Some(2), Some(0)]),
            "{op}"
        );
    }
}

#[test]
fn trim_drops_the_slots_it_names() {
    let body: [(i32, &[BeamOpArg]); 5] = [
        (GENOP_ALLOCATE_2, &[u(3), u(1)]),
        (GENOP_TRIM_2, &[u(2), u(1)]),
        (GENOP_MOVE_2, &[X0, Y0_ARG]),
        (GENOP_DEALLOCATE_1, &[u(1)]),
        (GENOP_RETURN_0, &[]),
    ];
    assert_eq!(
        depths(&body),
        Some(vec![Some(0), Some(3), Some(1), Some(1), Some(0)])
    );
}

#[test]
fn a_branch_carries_the_frame_before_its_test() {
    // `is_nil` branches to label 12 with the frame it has; the fall-through path reaches the
    // label with the same frame.
    let body: [(i32, &[BeamOpArg]); 7] = [
        (GENOP_ALLOCATE_2, &[u(1), u(1)]),
        (GENOP_IS_NIL_2, &[f(FUNC + 2), X0]),
        (GENOP_MOVE_2, &[X0, Y0_ARG]),
        (GENOP_LABEL_1, &[u(FUNC + 2)]),
        (GENOP_MOVE_2, &[Y0_ARG, X0]),
        (GENOP_DEALLOCATE_1, &[u(1)]),
        (GENOP_RETURN_0, &[]),
    ];
    assert_eq!(
        depths(&body),
        Some(vec![
            Some(0),
            Some(1),
            Some(1),
            None,
            Some(1),
            Some(1),
            Some(0)
        ])
    );
}

#[test]
fn a_backward_branch_reaches_its_label_with_the_loop_frame() {
    let body: [(i32, &[BeamOpArg]); 8] = [
        (GENOP_ALLOCATE_2, &[u(1), u(1)]),
        (GENOP_LABEL_1, &[u(FUNC + 2)]),
        (GENOP_IS_NIL_2, &[f(FUNC + 3), X0]),
        (GENOP_MOVE_2, &[X0, Y0_ARG]),
        (GENOP_JUMP_1, &[f(FUNC + 2)]),
        (GENOP_LABEL_1, &[u(FUNC + 3)]),
        (GENOP_DEALLOCATE_1, &[u(1)]),
        (GENOP_RETURN_0, &[]),
    ];
    assert_eq!(
        depths(&body),
        Some(vec![
            Some(0),
            None,
            Some(1),
            Some(1),
            Some(1),
            None,
            Some(1),
            Some(0)
        ])
    );
}

#[test]
fn paths_meeting_with_different_frames_are_not_counted() {
    let body: [(i32, &[BeamOpArg]); 6] = [
        (GENOP_IS_NIL_2, &[f(FUNC + 2), X0]),
        (GENOP_ALLOCATE_2, &[u(1), u(1)]),
        (GENOP_LABEL_1, &[u(FUNC + 2)]),
        (GENOP_MOVE_2, &[X0, X0]),
        (GENOP_DEALLOCATE_1, &[u(0)]),
        (GENOP_RETURN_0, &[]),
    ];
    assert_eq!(depths(&body), None);
}

/// An entry site is a threading site only when every function it hands on to is a linear loop
/// in the argument it is handed and iterates the fun the site called (if the token crosses
/// that loop's sites at all), whatever the order the functions are analysed in.
#[test]
fn entry_site_needs_its_loops() {
    let role = |linear_loop, handoffs: &[(u32, u64, u16, u32)]| FunctionRole {
        linear_loop,
        handoffs: handoffs.to_vec(),
        entries: handoffs.iter().map(|h| h.0 + 1).max().unwrap_or(0),
    };
    let mut m = LinearModule::default();
    // Entry sites 0 and 1 of one function: the result as argument 1 of label 7 with the fun
    // in argument 0; as argument 2 of label 7.
    m.add(&role(None, &[(0, 7, 1, 0b001), (1, 7, 2, 0b001)]));
    // Before the loop is analysed nothing is a site.
    assert!(!m.entry_site(0));
    // Label 7: a linear loop in parameter 1 whose sites call parameter 0.
    m.add(&role(Some((7, 1, Some(0))), &[]));
    assert!(m.entry_site(0));
    assert!(
        !m.entry_site(1),
        "handed to a parameter the loop is not linear in"
    );
    // Site 2: the loop is handed another fun (its fun parameter 0 does not hold the site's).
    m.add(&role(None, &[(0, 7, 1, 0b100)]));
    assert!(!m.entry_site(2));
    // Site 3: two hand-offs, one into a function that is no linear loop.
    m.add(&role(None, &[(0, 7, 1, 0b001), (0, 9, 1, 0b001)]));
    assert!(!m.entry_site(3));
    // Label 11: a loop whose sites clear the token first asks nothing of the fun.
    m.add(&role(Some((11, 0, None)), &[]));
    m.add(&role(None, &[(0, 11, 0, 0)]));
    assert!(m.entry_site(4));
    // A site with no hand-off, and a number no site has.
    assert!(!m.entry_site(5));
}
