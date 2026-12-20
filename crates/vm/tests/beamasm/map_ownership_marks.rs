//! The map updates the loader marks in the map ownership suite (`fixtures/rt_map_ownership.erl`),
//! read from the `+JDdump` listing, where the transform rules of `ops.tab` lowered them to their
//! token-checked instructions (`put_map_assoc_owned`, `put_map_exact_owned`,
//! `call_maps_put_owned`, `call_maps_update_owned`) under the function's named label
//! (`oa_fill/3:`). A function is marked when its own code
//! handles one map linearly (a parameter of a self-recursive function, a lambda's accumulator,
//! or a map it builds from the empty map); whether an update writes in place is decided at run
//! time by the process's token (`uniq_map`), so the negative `own_*` loops, which hand each
//! version out or are seeded with a map that stays reachable, are marked too and copy at run
//! time. The values every loop computes are checked against erl by
//! `rt_corpus_map_ownership_match_erl`.

use crate::listing::{arinsal, erlc, module_listing};
use similar_asserts::assert_eq;
use std::collections::BTreeMap;

/// The owned instructions, named in the listing by their specific operation: the
/// token-checked updates, and the same updates in a linear fun that returns the map.
const OWNED: [&str; 8] = [
    "put_map_assoc_owned_",
    "put_map_exact_owned_",
    "call_maps_put_owned_",
    "call_maps_update_owned_",
    "put_map_assoc_linear_",
    "put_map_exact_linear_",
    "call_maps_put_linear_",
    "call_maps_update_linear_",
];

/// `function/arity` → the number of owned updates the listing logs in it.
fn owned_updates(listing: &str) -> BTreeMap<String, usize> {
    marked(listing, &OWNED)
}

/// `function/arity` → the number of instructions named by one of `ops` the listing logs in it.
fn marked(listing: &str, ops: &[&str]) -> BTreeMap<String, usize> {
    let mut marks = BTreeMap::new();
    let mut function = String::new();
    for line in listing.lines() {
        let line = line.trim_end();
        if let Some(label) = line.strip_suffix(':')
            && label.rsplit_once('/').is_some_and(|(name, arity)| {
                !name.is_empty() && arity.bytes().all(|b| b.is_ascii_digit())
            })
        {
            function = label.to_owned();
        } else if let Some(op) = line.trim_start().strip_prefix("# ")
            && ops.iter().any(|owned| op.starts_with(owned))
        {
            *marks.entry(function.clone()).or_insert(0) += 1;
        }
    }
    marks
}

/// The entry sites of a listing: every function with a candidate (`# entry site N` after its
/// `i_call_fun2_entry`/`i_call_fun_entry`), and the functions of the candidates the trailer
/// confirms (`# entry site N confirmed`, written where `load_code` ends).
fn entry_sites(listing: &str) -> (Vec<String>, Vec<String>) {
    let mut function = String::new();
    let mut candidates = BTreeMap::new();
    let mut confirmed = Vec::new();
    for line in listing.lines() {
        let line = line.trim_end();
        if let Some(label) = line.strip_suffix(':')
            && label.rsplit_once('/').is_some_and(|(name, arity)| {
                !name.is_empty() && arity.bytes().all(|b| b.is_ascii_digit())
            })
        {
            function = label.to_owned();
        } else if let Some(site) = line.trim_start().strip_prefix("# entry site ") {
            match site.strip_suffix(" confirmed") {
                Some(n) => confirmed.push(n.to_owned()),
                None => {
                    candidates.insert(site.to_owned(), function.clone());
                }
            }
        }
    }
    let mut confirmed: Vec<String> = confirmed.iter().map(|n| candidates[n].clone()).collect();
    confirmed.sort();
    let mut candidates: Vec<String> = candidates.into_values().collect();
    candidates.sort();
    candidates.dedup();
    (candidates, confirmed)
}

#[test]
fn map_ownership_marks_owned_loops_only() {
    let source = include_str!("../fixtures/rt_map_ownership.erl");
    let beam = erlc("rt_map_ownership", source, &[]).expect("erlc on PATH");
    let listing = module_listing(&arinsal(), &[], "rt_map_ownership", &beam)
        .expect("arinsal +JDdump listing of rt_map_ownership");
    let expected: BTreeMap<String, usize> = [
        ("-captured_self_loop/0-Loop/2-0-/3", 1),
        ("-expect_keep/2-fun-0-/2", 2),
        ("-expect_paused/3-fun-0-/3", 2),
        ("-own_recv_sys/0-fun-2-/2", 1),
        ("boom/3", 2),
        ("bump/3", 1),
        ("churn/4", 1),
        ("coll_loop/3", 1),
        ("deep_loop/3", 1),
        ("ext_fill/3", 1),
        ("fi_loop/3", 1),
        ("fill/3", 1),
        ("gc_loop/3", 1),
        ("grow/3", 1),
        ("grow_update/3", 1),
        ("join_loop/3", 3),
        ("keys_loop/3", 1),
        ("miss_loop/3", 2),
        ("oa_fill/3", 1),
        ("oa_grow/3", 2),
        ("ob_loop/4", 2),
        ("obp_loop/3", 1),
        ("obs_loop/3", 1),
        ("obt_loop/3", 1),
        ("obu_loop/3", 1),
        ("oexc_loop/3", 2),
        ("ofi_loop/3", 1),
        ("og_loop/3", 2),
        ("ogs_loop/2", 3),
        ("okc_loop/3", 1),
        ("oo_loop/3", 1),
        ("orv_loop/1", 1),
        ("osy_loop/2", 1),
        ("otr_loop/3", 2),
        ("ox_loop/3", 2),
        ("rep_loop/4", 1),
        ("same_loop/3", 1),
        ("skip/3", 1),
        ("struct_loop/3", 1),
        ("two/4", 1),
        ("two_maps_same/4", 1),
    ]
    .into_iter()
    .map(|(function, n)| (function.to_owned(), n))
    .collect();
    assert_eq!(owned_updates(&listing), expected);
}

/// The direct `maps:put/3` calls of `fixtures/rt_map_ownership_bif.erl` (compiled without type
/// optimisation, so they stay calls): the owned loops call `call_maps_put_owned`, the loop
/// that keeps every version is not.
#[test]
fn map_ownership_marks_direct_map_bif_calls() {
    let source = include_str!("../fixtures/rt_map_ownership_bif.erl");
    let beam = erlc("rt_map_ownership_bif", source, &[]).expect("erlc on PATH");
    let listing = module_listing(&arinsal(), &[], "rt_map_ownership_bif", &beam)
        .expect("arinsal +JDdump listing of rt_map_ownership_bif");
    let expected: BTreeMap<String, usize> = [("bp_loop/3", 1), ("bs_loop/3", 1), ("bt_loop/3", 1)]
        .into_iter()
        .map(|(function, n)| (function.to_owned(), n))
        .collect();
    assert_eq!(owned_updates(&listing), expected);
}

#[test]
fn map_ownership_marks_growth_from_both_empty_seeds() {
    let source = include_str!("../fixtures/empty_map_literal_probe.erl");
    let module = "empty_map_literal_probe";
    let beam = erlc(module, source, &[]).expect("erlc on PATH");
    let listing = module_listing(&arinsal(), &[], module, &beam).expect("arinsal +JDdump listing");
    assert_eq!(
        owned_updates(&listing),
        BTreeMap::from([("grow/3".to_owned(), 2)])
    );
}

/// The loops of the map update GC differential (`gc/map_single_update_gc_differential.rs`),
/// whose values erl decides, that the loader marks: the self-recursive ones over one map,
/// including those whose exit hands the map to `maps:to_list/1` (the token is cleared before
/// the call) and those whose values are built by `bs_create_bin`.
#[test]
fn map_ownership_marks_gc_differential_loops() {
    let source = include_str!("../fixtures/map_single_update_gc.erl");
    let module = "map_single_update_gc";
    let beam = erlc(module, source, &[]).expect("erlc on PATH");
    let listing = module_listing(&arinsal(), &[], module, &beam).expect("arinsal +JDdump listing");
    assert_eq!(
        owned_updates(&listing),
        BTreeMap::from([
            ("assoc/4".to_owned(), 1),
            ("boxed/3".to_owned(), 1),
            ("exact/4".to_owned(), 1),
            ("owned_boxed/3".to_owned(), 1),
            ("owned_safe/4".to_owned(), 1),
            ("vector/3".to_owned(), 2),
        ])
    );
}

/// The entry site counter-examples (`fixtures/rt_map_entry.erl`, checked against erl by
/// `rt_corpus_map_entry_match_erl`): the fun calls the loader writes as entry sites are those
/// followed, through moves alone, by a tail call of another function that passes the fun's
/// result once and whose fun is a parameter kept in a Y slot. Whether one becomes a threading
/// site is decided at the end of the module by the function it hands on to (`e_two/4`,
/// `e_wrong/3`, `e_keep/3`, `e_lpk/3` and `e_lpt/4` do not: the fixture's values against erl
/// show it). A result handed on twice (`e_twice/3`), a fun that is dead after its call
/// (`e_own/3`, `e_two_dead/4`) and anything but moves before the tail call (`e_escape/3`,
/// `e_branch/3`, `e_update/3`, `e_wrongarg/3`) leave the stock call.
#[test]
fn map_ownership_marks_entry_sites() {
    let source = include_str!("../fixtures/rt_map_entry.erl");
    let module = "rt_map_entry";
    let beam = erlc(module, source, &[]).expect("erlc on PATH");
    let listing = module_listing(&arinsal(), &[], module, &beam).expect("arinsal +JDdump listing");
    let entries: Vec<String> = marked(&listing, &["i_call_fun2_entry_", "i_call_fun_entry_"])
        .into_keys()
        .collect();
    let (candidates, confirmed) = entry_sites(&listing);
    assert_eq!(entries, candidates);
    assert_eq!(
        candidates,
        [
            "e_keep/3",
            "e_lit/2",
            "e_lpk/3",
            "e_lpo/3",
            "e_lpt/4",
            "e_ok/3",
            "e_ok2/3",
            "e_two/4",
            "e_two_o/4",
            "e_wrong/3",
        ]
    );
    assert_eq!(
        confirmed,
        ["e_lit/2", "e_lpo/3", "e_ok/3", "e_ok2/3", "e_two_o/4"]
    );
    let sites: Vec<String> = marked(&listing, &["i_call_fun2_linear_", "i_call_fun_linear_"])
        .into_keys()
        .collect();
    assert_eq!(
        sites,
        ["lp/3", "lp2/3", "lp3/4", "lp_two/4", "lpo/3", "lpo2/4"]
    );
}

/// The entry sites of the OTP and Elixir corpus: the modules with a candidate (the fun call
/// shape) in the 1,952 modules of OTP 29.1.1 and Elixir 1.20.4, loaded as they are. Only
/// `lists:foldl/3` and `Elixir.Enum:reduce/3` hand the fun's result on to a linear loop of their
/// module that calls the same fun; the others keep the stock call.
#[test]
fn map_ownership_marks_entry_sites_corpus() {
    let which = |program: &str, args: &[&str]| {
        let output = std::process::Command::new(program)
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("{program} on PATH: {e}"));
        assert!(output.status.success(), "{program}: {output:?}");
        String::from_utf8(output.stdout)
            .expect("paths in UTF-8")
            .lines()
            .map(std::path::PathBuf::from)
            .collect::<Vec<_>>()
    };
    let otp = ["lists", "digraph_utils", "graph", "asn1ct_check"];
    let elixir = ["Elixir.Enum", "Elixir.HashDict", "Elixir.HashSet"];
    let mut paths = which(
        "erl",
        &[
            "-noshell",
            "-eval",
            "[io:format(\"~s~n\", [code:which(M)]) \
             || M <- [lists, digraph_utils, graph, asn1ct_check]], halt().",
        ],
    );
    paths.extend(which(
        "elixir",
        &[
            "-e",
            "for m <- [Enum, HashDict, HashSet], do: IO.puts(:code.which(m))",
        ],
    ));
    let modules: Vec<(String, &std::path::Path)> = otp
        .iter()
        .chain(&elixir)
        .map(|m| m.to_string())
        .zip(paths.iter().map(|p| p.as_path()))
        .collect();
    assert_eq!(modules.len(), otp.len() + elixir.len(), "{paths:?}");
    let dir = crate::listing::scratch_dir("entry-corpus");
    crate::listing::dump_listings(&arinsal(), &[], &modules, &dir)
        .expect("arinsal +JDdump listings of the corpus");
    let mut candidates = Vec::new();
    let mut confirmed = Vec::new();
    for (module, _) in &modules {
        let listing = std::fs::read(dir.join(format!("{module}.asm"))).expect("a listing");
        let (c, f) = entry_sites(&String::from_utf8_lossy(&listing));
        candidates.extend(c.into_iter().map(|f| format!("{module}:{f}")));
        confirmed.extend(f.into_iter().map(|f| format!("{module}:{f}")));
    }
    drop(std::fs::remove_dir_all(&dir));
    assert_eq!(
        candidates,
        [
            "lists:foldl/3",
            "digraph_utils:pretraverse/6",
            "graph:pretraverse/6",
            "asn1ct_check:traverse/2",
            "Elixir.Enum:reduce/3",
            "Elixir.HashDict:do_reduce_each/4",
            "Elixir.HashSet:do_fold_each/3",
            "Elixir.HashSet:do_reduce_each/4",
        ]
    );
    assert_eq!(confirmed, ["lists:foldl/3", "Elixir.Enum:reduce/3"]);
}

/// The token counter-examples (`fixtures/rt_map_token.erl`, checked against erl by
/// `rt_corpus_map_token_match_erl`) attack only what the loader marks: the user threading
/// sites `thread/3`, `thread_hook/4` and `tka_thread/3` (lists:foldl/3 and maps:fold/3 are
/// marked in stdlib)
/// and `upd_thread/3` and `two_sites/4`, which clear the token before their sites, and the
/// lambdas that return their accumulator linearly, `stats_step/2` among them as the body of
/// `fun stats_step/2`. The funs that hand the accumulator
/// out before updating it (pdict, ETS, persistent_term, a message, an iterator, a BIF or NIF
/// that may return it) are linear in nothing and copy.
#[test]
fn map_ownership_marks_token_counter_examples() {
    let source = include_str!("../fixtures/rt_map_token.erl");
    let module = "rt_map_token";
    let beam = erlc(module, source, &[]).expect("erlc on PATH");
    let listing = module_listing(&arinsal(), &[], module, &beam).expect("arinsal +JDdump listing");
    let sites = ["i_call_fun2_linear_", "i_call_fun_linear_"];
    assert_eq!(
        marked(&listing, &sites),
        BTreeMap::from([
            ("thread/3".to_owned(), 1),
            ("thread_hook/4".to_owned(), 1),
            ("tka_thread/3".to_owned(), 1),
            ("two_sites/4".to_owned(), 2),
            ("upd_thread/3".to_owned(), 1),
        ])
    );
    // The token crosses a site only into the fun whose checked return made it: a loop that
    // updates the value itself, or whose sites call different funs, clears it before each
    // site; a loop that only hands the fun's result back keeps the stock call alone.
    let cleared = |function: &str| {
        let mut current = String::new();
        let mut clear = false;
        let mut each = Vec::new();
        for line in listing.lines().map(str::trim_end) {
            if let Some(label) = line.strip_suffix(':')
                && label.contains('/')
                && !label.starts_with(' ')
            {
                current = label.to_owned();
                clear = false;
            } else if current == function
                && let Some(op) = line.trim_start().strip_prefix("# ")
            {
                if op.starts_with("clear_uniq_map") {
                    clear = true;
                } else if sites.iter().any(|s| op.starts_with(s)) {
                    each.push(clear);
                    clear = false;
                }
            }
        }
        each
    };
    assert_eq!(cleared("thread/3"), [false]);
    assert_eq!(cleared("thread_hook/4"), [false]);
    assert_eq!(cleared("tka_thread/3"), [false]);
    assert_eq!(cleared("upd_thread/3"), [true]);
    assert_eq!(cleared("two_sites/4"), [true, true]);
    // The linear funs that return their accumulator: each checks its caller where an update
    // makes the token (each update carries the fun's frame size and lambda; the return is the
    // stock one).
    let linear_funs: Vec<String> = marked(&listing, &OWNED[4..]).into_keys().collect();
    assert_eq!(
        linear_funs,
        [
            "-acc_returned_old/0-fun-1-/3",
            "-acc_returned_old/0-fun-2-/3",
            "-apply_fun/0-fun-0-/2",
            "-assoc_pairs_fold/0-fun-0-/2",
            "-captured_iterated/0-fun-0-/2",
            "-captured_iterated/0-fun-1-/4",
            "-captured_iterated/0-fun-2-/3",
            "-captured_iterated/0-fun-4-/4",
            "-clause_stacktrace/0-fun-0-/2",
            "-clause_stacktrace/0-fun-1-/2",
            "-clause_stacktrace/0-fun-2-/2",
            "-clause_stacktrace/0-fun-3-/2",
            "-fold_in_refused_fun/0-fun-0-/2",
            "-fold_in_refused_fun/0-fun-1-/3",
            "-fold_over_token/0-fun-0-/3",
            "-fold_over_token/0-fun-1-/2",
            "-fold_over_token/0-fun-2-/3",
            "-fold_over_token/0-fun-3-/2",
            "-fold_over_token/0-fun-4-/3",
            "-fold_result_refolded/0-fun-0-/2",
            "-fold_result_refolded/0-fun-1-/3",
            "-gc_between/0-fun-0-/2",
            "-gc_between/0-fun-1-/2",
            "-hibernate_in_fun/0-fun-0-/3",
            "-hibernate_in_fun/0-fun-1-/3",
            "-literal_unchanged/0-fun-0-/2",
            "-literal_unchanged/0-fun-1-/2",
            "-literal_unchanged/0-fun-2-/2",
            "-literal_unchanged/0-fun-3-/2",
            "-literal_unchanged/0-fun-4-/2",
            "-loop_site_handoff/0-fun-0-/2",
            "-loop_site_handoff/0-fun-2-/2",
            "-nested_same_fun/0-fun-0-/2",
            "-out_of_line_raise/0-fun-3-/2",
            "-out_of_line_raise/0-fun-5-/2",
            "-out_of_line_raise/0-fun-7-/2",
            "-out_of_line_raise/0-fun-9-/2",
            "-refused_fun_runs_loop/0-fun-0-/2",
            "-rtr_fun/0-fun-0-/2",
            "-save_calls/0-fun-0-/2",
            "-stats_fold_shapes/0-fun-2-/2",
            "-store_then_tail_call/0-fun-0-/2",
            "-throw_after_update/0-fun-0-/2",
            "-throw_after_update/0-fun-1-/2",
            "-throw_after_update/0-fun-2-/2",
            "-throw_after_update/0-fun-4-/2",
            "-tka_fun/0-fun-0-/2",
            "-verified_then_wrapped/0-fun-0-/2",
            "stats_step/2",
        ]
    );
}
