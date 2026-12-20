//! Map ownership soundness suite against erl 29.1.1 (`fixtures/rt_map_ownership.erl`), the
//! gate of in-place map updates: the loop and chain shapes such an update targets, each run
//! with an old version still reachable (alias, fun, tuple/list/pdict/ETS/persistent_term,
//! send, exception, GC, HAMT children, NIF, trace and reload of a paused loop, gen_server
//! state). Final values, retained versions checked during and after the loop, layouts and the
//! identities erl_map.c keeps must equal erl's; the update instructions the cases rely on
//! must be in the compiled code.

use crate::rt_corpus_driver::Corpus;
use arinsal_etf::OwnedTerm;

fn classify(case: &OwnedTerm) -> Option<&'static str> {
    matches!(case, OwnedTerm::Atom(_)).then_some("ownership")
}

#[test]
fn rt_corpus_map_ownership_match_erl() {
    Corpus {
        module: "rt_map_ownership",
        source: include_str!("../fixtures/rt_map_ownership.erl"),
        group: "ownership",
        groups: &["ownership"],
        classify,
        op_shapes: true,
        code_path: false,
    }
    .run();
}

/// The direct `maps:put/3` calls of code compiled without type optimisation
/// (`fixtures/rt_map_ownership_bif.erl`), lowered to `call_light_bif`.
#[test]
fn rt_corpus_map_ownership_bif_match_erl() {
    Corpus {
        module: "rt_map_ownership_bif",
        source: include_str!("../fixtures/rt_map_ownership_bif.erl"),
        group: "ownership",
        groups: &["ownership"],
        classify,
        op_shapes: true,
        code_path: false,
    }
    .run();
}
