//! Differential coverage for map updates that allocate in heap fragments.

use crate::common;
use similar_asserts::assert_eq;

const MODULE: &str = "map_single_update_gc";
const SOURCE: &str = include_str!("../fixtures/map_single_update_gc.erl");

#[test]
fn single_pair_map_updates_with_heap_fragments_match_erl() {
    let Some(beam) = common::erl_beam(MODULE, SOURCE) else {
        eprintln!("erlc unavailable; skipping single-pair map update GC differential test");
        return;
    };
    let expected =
        common::erl_once(MODULE, SOURCE, "map_single_update_gc:run()").expect("erl one-shot");
    assert_eq!(
        expected,
        common::arinsal_once(MODULE, &beam, "map_single_update_gc:run()")
    );
}

#[test]
fn hamt_update_gc_trace_matches_erl() {
    let Some(beam) = common::erl_beam(MODULE, SOURCE) else {
        eprintln!("erlc unavailable; skipping HAMT update GC differential test");
        return;
    };
    let cli = common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let dir = std::env::temp_dir().join(format!("arinsal-map-gc-trace-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create one-shot code dir");
    std::fs::write(dir.join(format!("{MODULE}.beam")), beam).expect("write beam");
    let flags = ["+S", "1:1"];
    let expr = "map_single_update_gc:trace_hamt()";
    let expected = common::eval_once(std::path::Path::new("erl"), &flags, &dir, expr);
    let actual = common::eval_once(&cli, &flags, &dir, expr);
    drop(std::fs::remove_dir_all(&dir));
    assert_eq!(
        expected.expect("erl one-shot"),
        actual.expect("Arinsal one-shot")
    );
}

/// `+JPperf fp` selects `ERTS_FRAME_LAYOUT_FP_RA` and changes the space reserved below the stack.
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
#[test]
fn single_pair_map_updates_with_heap_fragments_match_erl_with_frame_pointers() {
    let Some(beam) = common::erl_beam(MODULE, SOURCE) else {
        eprintln!("erlc unavailable; skipping single-pair map update GC differential test");
        return;
    };
    let expected =
        common::erl_once(MODULE, SOURCE, "map_single_update_gc:run()").expect("erl one-shot");
    let cli = common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let dir = std::env::temp_dir().join(format!("arinsal-map-gc-fp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create one-shot code dir");
    std::fs::write(dir.join(format!("{MODULE}.beam")), &beam).expect("write beam");
    let actual = common::eval_once(&cli, &["+JPperf", "fp"], &dir, "map_single_update_gc:run()");
    drop(std::fs::remove_dir_all(&dir));
    assert_eq!(Some(expected), actual);
}
