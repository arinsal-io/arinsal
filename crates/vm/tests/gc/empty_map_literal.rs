use crate::common;
use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const MODULE: &str = "empty_map_literal_probe";
const SOURCE: &str = include_str!("../fixtures/empty_map_literal_probe.erl");

#[test]
fn runtime_map_size_matrix_matches_erl() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let args = [
        OwnedTerm::list(vec![]),
        OwnedTerm::atom("key"),
        OwnedTerm::Map(vec![(OwnedTerm::atom("key"), OwnedTerm::Int(7))]),
    ];
    let actual = common::peer_eval(&[], &[&beam], "empty_map_literal_probe:runtime()");
    assert_eq!(
        CallResult::Ok(actual),
        reference.call(MODULE, "runtime", &[])
    );
    // Per constructor of an empty map: is it the module's `#{}`, and is its decoded copy the
    // same term. erts builds a new empty map each time; Arinsal returns its one empty map
    // literal (`docs/runtime/empty-map-literal.md`).
    let identity = |same| {
        OwnedTerm::list(vec![
            OwnedTerm::tuple(vec![
                OwnedTerm::atom(same),
                OwnedTerm::atom(same),
            ]);
            6
        ])
    };
    assert_eq!(
        reference.call(MODULE, "identity", &args),
        CallResult::Ok(identity("false"))
    );
    assert_eq!(
        common::peer_eval(
            &[],
            &[&beam],
            "empty_map_literal_probe:identity([], key, #{key => 7})"
        ),
        identity("true"),
    );
}

#[test]
fn mixed_map_literal_sharing_is_visible_to_debug_bifs() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let CallResult::Ok(expected) = reference.call(MODULE, "diagnostics", &[]) else {
        panic!("OTP map diagnostics failed");
    };
    let actual = common::peer_eval(&[], &[&beam], "empty_map_literal_probe:diagnostics()");
    let (OwnedTerm::Tuple(expected), OwnedTerm::Tuple(actual)) = (&expected, &actual) else {
        panic!("expected structural and physical observations");
    };
    assert_eq!(expected[0], actual[0], "equality, order and flat size");
    // Both decodes share the permanent empty map. Each nonempty map still has its own identity.
    let physical = |same_empty: bool, shared_words, separate_words| {
        OwnedTerm::tuple(vec![
            OwnedTerm::list(vec![
                OwnedTerm::atom(if same_empty { "true" } else { "false" }),
                OwnedTerm::atom("false"),
                OwnedTerm::atom("false"),
                OwnedTerm::atom("false"),
                OwnedTerm::atom("false"),
            ]),
            OwnedTerm::atom("false"),
            OwnedTerm::Int(shared_words),
            OwnedTerm::Int(separate_words),
        ])
    };
    assert_eq!(actual[1], physical(true, 649, 1292));
    assert_eq!(expected[1], physical(false, 649, 1295));
}

#[test]
fn owned_map_growth_from_both_empty_seeds_matches_erl() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    for seed in ["literal", "from_list"] {
        for size in [0, 10, 32, 33, 100] {
            let actual = common::peer_eval(
                &[],
                &[&beam],
                &format!("empty_map_literal_probe:owned({seed}, {size}, 1, [])"),
            );
            assert_eq!(
                CallResult::Ok(actual),
                reference.call(
                    MODULE,
                    "owned",
                    &[
                        OwnedTerm::atom(seed),
                        OwnedTerm::Int(size),
                        OwnedTerm::Int(1),
                        OwnedTerm::Nil,
                    ]
                ),
                "seed {seed}, size {size}"
            );
        }
    }
}

#[test]
fn zero_operand_empty_map_assoc_matches_erl() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let assembled = reference.call(MODULE, "zero_assoc_beam", &[]);
    let CallResult::Ok(OwnedTerm::Binary(assoc)) = &assembled else {
        panic!("OTP did not assemble the zero-operand map instructions: {assembled:?}");
    };
    reference.load("empty_map_assoc", assoc).unwrap();
    let modules = [&beam[..], &assoc[..]];
    let actual = common::peer_eval(&[], &modules, "empty_map_literal_probe:zero_assoc()");
    assert_eq!(
        CallResult::Ok(actual),
        reference.call(MODULE, "zero_assoc", &[])
    );
    // erts builds a new empty map for each; Arinsal returns its empty map literal.
    assert_eq!(
        reference.call(MODULE, "zero_assoc_identity", &[]),
        CallResult::Ok(OwnedTerm::atom("false"))
    );
    assert_eq!(
        common::peer_eval(
            &[],
            &modules,
            "empty_map_literal_probe:zero_assoc_identity()"
        ),
        OwnedTerm::atom("true"),
    );
}

#[test]
fn map_size_matrix_survives_module_literal_purge_and_gc() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    let target = "empty_map_literal_target";
    let maps = [0, 10, 32, 33, 100].map(|size| {
        let fields = (1..=size)
            .map(|key| format!("{key} => -{key}"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("#{{{fields}}}")
    });
    let maps_list = maps.join(", ");
    let mixed_fields = maps
        .map(|map| format!("{map} => [{map}, {{{map}}}]"))
        .join(", ");
    let mixed = format!("{{[{maps_list}], {{{maps_list}}}, #{{{mixed_fields}}}}}");
    let target_source = format!(
        "-module({target}). -export([held/0]).
         held() -> {{owned_literal, [{maps_list}], {mixed}}}."
    );
    let target_beam = reference
        .compile_named(target, &target_source, &[])
        .unwrap();
    reference.load(target, &target_beam).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let actual = common::peer_eval(
        &[],
        &[&beam, &target_beam],
        "empty_map_literal_probe:purge()",
    );
    assert_eq!(CallResult::Ok(actual), reference.call(MODULE, "purge", &[]));
}
