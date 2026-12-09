//! Differential tests of `system_info/1`, `statistics/1` and the allocator information
//! against the reference `erl`.

use super::*;
use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::{VecHeap, from_owned, to_owned};
use arinsal_test_child::CommandExt as _;
use similar_asserts::assert_eq;

fn system_info_test_item(
    _vm: &crate::eval_carrier::Vm,
    p: &mut crate::CP<'_>,
    selector: Term,
) -> Option<Term> {
    Some(crate::natives::erl_bif_info::system_info(p, selector))
}

#[test]
fn scheduler_startup_system_info_matches_otp_on_scheduler_path() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping scheduler startup system_info differential test");
        return;
    };
    let beam = reference
        .compile_named(
            "scheduler_startup_info_probe",
            "-module(scheduler_startup_info_probe). -export([run/0]). run() -> {erlang:system_info(scheduler_bind_type), erlang:system_info(port_parallelism)}.",
            &[],
        )
        .unwrap();
    reference
        .load("scheduler_startup_info_probe", &beam)
        .unwrap();
    let expected = reference.call("scheduler_startup_info_probe", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("scheduler_startup_info_probe", "run", &[], 1)
        .unwrap_or_else(|error| panic!("scheduler startup system_info VM error: {error:?}"));
    assert_eq!(expected, CallResult::Ok(actual.term));
}

/// `info_1_tuple` and the atom chain of `system_info_1`: malformed tuples and unknown
/// selectors are `badarg` as in erts.
#[test]
fn system_info_badarg_selectors_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping system_info badarg differential test");
        return;
    };
    let beam = reference
        .compile_named(
            "system_info_badarg_probe",
            "-module(system_info_badarg_probe). -export([run/0]). \
             run() -> [try erlang:system_info(S) of _ -> ok catch C:R -> {C, R} end \
             || S <- [{}, {wordsize}, {wordsize, foo}, {wordsize, internal, x}, {allocator}, \
             {allocator_sizes, a, b, c}, {memory_internal, a}, {cpu_topology, 1}, \
             {internal_cpu_topology, foo}, {no_such_item, x}, 42, \"info\", no_such_item]].",
            &[],
        )
        .unwrap();
    reference.load("system_info_badarg_probe", &beam).unwrap();
    let expected = reference.call("system_info_badarg_probe", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("system_info_badarg_probe", "run", &[], 1)
        .unwrap_or_else(|error| panic!("system_info badarg VM error: {error:?}"));
    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn beam_jump_table_system_info_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping BEAM jump-table differential test");
        return;
    };
    let beam = reference
        .compile_named(
            "beam_jump_table_probe",
            "-module(beam_jump_table_probe). -export([run/0]). run() -> erlang:system_info(beam_jump_table).",
            &[],
        )
        .unwrap();
    reference.load("beam_jump_table_probe", &beam).unwrap();
    let expected = reference.call("beam_jump_table_probe", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("beam_jump_table_probe", "run", &[], 1)
        .unwrap_or_else(|error| panic!("BEAM jump-table VM error: {error:?}"));
    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn all_scheduler_state_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping all scheduler state differential test");
        return;
    };
    let beam = reference
        .compile_named(
            "all_scheduler_state_probe",
            "-module(all_scheduler_state_probe). -export([run/0]). run() -> erlang:system_info(all_schedulers_state).",
            &[],
        )
        .unwrap();
    reference.load("all_scheduler_state_probe", &beam).unwrap();
    let expected = reference.call("all_scheduler_state_probe", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("all_scheduler_state_probe", "run", &[], 10)
        .unwrap_or_else(|error| panic!("all scheduler state VM error: {error:?}"));
    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn debug_compiled_system_info_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping system_info differential test");
        return;
    };
    let vm = crate::boot::test_node();
    let expected = reference.call(
        "erlang",
        "system_info",
        &[OwnedTerm::atom("debug_compiled")],
    );
    let selector = Term::atom(global_atoms().intern("debug_compiled").unwrap());
    let actual =
        system_info_test_item(&vm, &mut crate::boot::test_empty_process().c_p(), selector).unwrap();
    assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
}

#[test]
fn ets_always_compress_system_info_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping ETS compression system_info differential test");
        return;
    };
    let vm = crate::boot::test_node();
    let expected = reference.call(
        "erlang",
        "system_info",
        &[OwnedTerm::atom("ets_always_compress")],
    );
    let selector = Term::atom(global_atoms().intern("ets_always_compress").unwrap());
    let actual =
        system_info_test_item(&vm, &mut crate::boot::test_empty_process().c_p(), selector).unwrap();
    assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
}

#[test]
fn max_integer_system_info_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping max_integer differential test");
        return;
    };
    let vm = crate::boot::test_node();
    let expected = reference.call("erlang", "system_info", &[OwnedTerm::atom("max_integer")]);
    let selector = Term::atom(global_atoms().intern("max_integer").unwrap());
    let actual =
        system_info_test_item(&vm, &mut crate::boot::test_empty_process().c_p(), selector).unwrap();
    assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
}

#[test]
fn cpu_quota_system_info_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping CPU quota system_info differential test");
        return;
    };
    let vm = crate::boot::test_node();
    let expected = reference.call("erlang", "system_info", &[OwnedTerm::atom("cpu_quota")]);
    let selector = Term::atom(global_atoms().intern("cpu_quota").unwrap());
    let actual =
        system_info_test_item(&vm, &mut crate::boot::test_empty_process().c_p(), selector).unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
}

#[test]
fn wordsize_and_ethread_info_system_selectors_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping system_info selector differential test");
        return;
    };
    for selector in [
        OwnedTerm::Tuple(vec![
            OwnedTerm::atom("wordsize"),
            OwnedTerm::atom("internal"),
        ]),
        OwnedTerm::Tuple(vec![
            OwnedTerm::atom("wordsize"),
            OwnedTerm::atom("external"),
        ]),
        OwnedTerm::atom("ethread_info"),
    ] {
        let expected = reference.call("erlang", "system_info", std::slice::from_ref(&selector));
        let node = crate::boot::test_node();
        let mut heap = VecHeap::new();
        let selector_term = from_owned(&selector, &mut heap).unwrap();
        let mut process = crate::boot::test_empty_process();
        let actual = system_info_test_item(&node, &mut process.c_p(), selector_term).unwrap();
        drop(node);
        assert_eq!(expected, CallResult::Ok(to_owned(actual).unwrap()));
    }
}

#[test]
fn sched_acct_system_scheduler_facts_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping scheduler facts differential test");
        return;
    };
    let vm = crate::boot::test_node();
    for selector in [
        "schedulers",
        "schedulers_online",
        "dirty_cpu_schedulers",
        "dirty_cpu_schedulers_online",
        "dirty_io_schedulers",
    ] {
        let expected = reference.call("erlang", "system_info", &[OwnedTerm::atom(selector)]);
        let input = Term::atom(global_atoms().intern(selector).unwrap());
        let actual =
            system_info_test_item(&vm, &mut crate::boot::test_empty_process().c_p(), input)
                .unwrap();
        assert_eq!(
            CallResult::Ok(to_owned(actual).unwrap()),
            expected,
            "{selector}"
        );
    }
}

#[test]
fn alloc_a4_allocator_options_match_otp() {
    use OwnedTerm as O;

    fn startup_term(program: &std::path::Path, arguments: &[&str], eval: &str) -> O {
        let output = arinsal_difftest::child::timeout()
            .args(["-s", "KILL", "120"])
            .arg(program)
            .args(arguments)
            .args([
                "-noshell",
                "-noinput",
                "-eval",
                &format!(
                    "io:put_chars(standard_io,binary:encode_hex(term_to_binary(begin {eval} end))),halt()."
                ),
            ])
            .output_polled()
            .expect("allocator options node");
        assert!(
            output.status.success(),
            "{} {arguments:?} failed: {}",
            program.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        let encoded = std::str::from_utf8(&output.stdout).unwrap();
        let bytes = encoded
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect::<Vec<_>>();
        arinsal_etf::decode(&bytes).unwrap()
    }

    // Each case starts a peer OS process, so erl_init.c (early_init) sees +S and +M.
    let executable = std::env::current_exe().unwrap();
    let arinsal = executable
        .ancestors()
        .skip(1)
        .map(|dir| dir.join("arinsal"))
        .find(|path| path.is_file())
        .expect("build the arinsal CLI before running allocator startup differentials");
    let erl = std::path::Path::new("erl");
    let default_eval = "{[erlang:system_info({allocator,A}) || A <- [temp_alloc,sl_alloc,std_alloc,ll_alloc,eheap_alloc,ets_alloc,fix_alloc,literal_alloc,binary_alloc,driver_alloc]],erlang:system_info(allocator),erlang:system_info(alloc_util_allocators)}";
    let default_output = startup_term(erl, &[], default_eval);
    let default_actual = startup_term(&arinsal, &[], default_eval);
    let O::Tuple(default_values) = &default_output else {
        panic!("OTP default allocator query was not a tuple");
    };
    let O::List {
        elems: default_infos,
        ..
    } = &default_values[0]
    else {
        panic!("OTP default allocator options were not a list");
    };
    let O::Tuple(actual_values) = &default_actual else {
        panic!("Arinsal default allocator query was not a tuple");
    };
    let O::List {
        elems: actual_infos,
        ..
    } = &actual_values[0]
    else {
        panic!("Arinsal default allocator options were not a list");
    };

    fn project(value: &O) -> O {
        let O::List { elems, .. } = value else {
            return value.clone();
        };
        O::List {
            elems: elems
                .iter()
                .filter_map(|entry| {
                    let O::Tuple(fields) = entry else {
                        return None;
                    };
                    if fields.len() != 3 {
                        return None;
                    }
                    let O::List { elems, .. } = &fields[2] else {
                        return None;
                    };
                    let selected = elems
                        .iter()
                        .filter_map(|item| {
                            let O::Tuple(section) = item else {
                                return None;
                            };
                            let Some(O::Atom(key)) = section.first() else {
                                return None;
                            };
                            match key.as_str() {
                                "options" | "versions" => None,
                                "mbcs" | "sbcs" => {
                                    let O::List { elems, .. } = &section[1] else {
                                        return None;
                                    };
                                    let shape = elems
                                        .iter()
                                        .filter_map(|entry| {
                                            let O::Tuple(parts) = entry else {
                                                return None;
                                            };
                                            let O::Atom(name) = parts.first()? else {
                                                return None;
                                            };
                                            // Only multiblock carriers exist in every instance: which
                                            // instance holds a single-block carrier (a large heap)
                                            // depends on where boot work ran, and varies from one
                                            // erl run to the next.
                                            let carrier_present = key == "mbcs"
                                                && name == "carriers"
                                                && matches!(parts.get(1), Some(O::Int(count)) if *count > 0);
                                            Some(O::Tuple(vec![
                                                O::Atom(name.clone()),
                                                O::Atom(
                                                    if carrier_present { "present" } else { "section" }
                                                        .into(),
                                                ),
                                            ]))
                                        })
                                        .collect();
                                    Some(O::Tuple(vec![
                                        O::Atom(key.clone()),
                                        O::List { elems: shape, tail: Box::new(O::Nil) },
                                    ]))
                                }
                                "calls" => {
                                    let O::List { elems, .. } = &section[1] else {
                                        return None;
                                    };
                                    let names = elems
                                        .iter()
                                        .filter_map(|entry| match entry {
                                            O::Tuple(parts) => parts.first().cloned(),
                                            _ => None,
                                        })
                                        .collect();
                                    Some(O::Tuple(vec![
                                        O::Atom(key.clone()),
                                        O::List { elems: names, tail: Box::new(O::Nil) },
                                    ]))
                                }
                                _ => None,
                            }
                        })
                        .collect();
                    Some(O::Tuple(vec![fields[1].clone(), O::List { elems: selected, tail: Box::new(O::Nil) }]))
                })
                .collect(),
            tail: Box::new(O::Nil),
        }
    }

    fn project_allocator_options(value: &O) -> O {
        let O::List { elems, .. } = value else {
            return value.clone();
        };
        O::List {
            elems: elems
                .iter()
                .filter_map(|entry| {
                    let O::Tuple(fields) = entry else {
                        return None;
                    };
                    if fields.len() != 3 {
                        return None;
                    }
                    let O::List { elems, .. } = &fields[2] else {
                        return None;
                    };
                    let sections = elems
                        .iter()
                        .filter(|item| {
                            matches!(item, O::Tuple(parts) if parts.first().is_some_and(|key| matches!(key, O::Atom(name) if name == "options" || name == "versions")))
                        })
                        .cloned()
                        .collect();
                    Some(O::Tuple(vec![
                        fields[1].clone(),
                        O::List { elems: sections, tail: Box::new(O::Nil) },
                    ]))
                })
                .collect(),
            tail: Box::new(O::Nil),
        }
    }

    for (index, name) in [
        "temp_alloc",
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "literal_alloc",
        "binary_alloc",
        "driver_alloc",
    ]
    .into_iter()
    .enumerate()
    {
        let actual = &actual_infos[index];
        let projected_actual = project(actual);
        let expected = project(&default_infos[index]);
        similar_asserts::assert_eq!(projected_actual, expected, "{name}");
        similar_asserts::assert_eq!(
            project_allocator_options(actual),
            project_allocator_options(&default_infos[index]),
            "{name} allocator options"
        );
    }

    for (index, selector) in [(1, "allocator"), (2, "alloc_util_allocators")] {
        similar_asserts::assert_eq!(actual_values[index], default_values[index], "{selector}");
    }

    let flags = [
        "+S", "2:2", "+MHsbct", "100", "+MSas", "ageffcbf", "+MEacul", "75", "+MBatags", "true",
        "+MHt", "false", "+MHt", "true", "+MMmcs", "5",
    ];
    let eval = "{[erlang:system_info({allocator,A}) || A <- [eheap_alloc,sl_alloc,ets_alloc,binary_alloc]],erlang:system_info(allocator)}";
    let O::Tuple(ref flagged_expected) = startup_term(erl, &flags, eval) else {
        panic!("OTP flagged allocator result was not a tuple");
    };
    let O::Tuple(ref flagged_actual) = startup_term(&arinsal, &flags, eval) else {
        panic!("Arinsal flagged allocator result was not a tuple");
    };
    let O::List {
        elems: expected_infos,
        ..
    } = &flagged_expected[0]
    else {
        panic!("OTP flagged allocator options were not a list");
    };
    let O::List {
        elems: actual_infos,
        ..
    } = &flagged_actual[0]
    else {
        panic!("Arinsal flagged allocator options were not a list");
    };
    similar_asserts::assert_eq!(actual_infos.len(), expected_infos.len());
    for (actual, expected) in actual_infos.iter().zip(expected_infos) {
        similar_asserts::assert_eq!(
            project_allocator_options(actual),
            project_allocator_options(expected),
            "allocator options with +M switches"
        );
    }
    similar_asserts::assert_eq!(
        flagged_actual[1],
        flagged_expected[1],
        "global allocator configuration with +M switches"
    );
    let flags = ["+MZe", "true"];
    let eval = "I = erlang:system_info({allocator,test_alloc}), {I, [{N,proplists:is_defined(mbcs_pool,P)} || {instance,N,P} <- I], erlang:system_info(allocator), erlang:system_info(alloc_util_allocators)}";
    let O::Tuple(ref test_expected) = startup_term(erl, &flags, eval) else {
        panic!("OTP test allocator query was not a tuple");
    };
    let O::Tuple(ref test_actual) = startup_term(&arinsal, &flags, eval) else {
        panic!("Arinsal test allocator query was not a tuple");
    };
    similar_asserts::assert_eq!(
        project_allocator_options(&test_actual[0]),
        project_allocator_options(&test_expected[0]),
        "enabled test allocator options"
    );
    similar_asserts::assert_eq!(test_actual[1..], test_expected[1..]);

    let flags = [
        "+S", "1:1", "+MFacnl", "0", "+MDacul", "30", "+MDacful", "50",
    ];
    let eval = "[{A,[{N,proplists:get_value(options,P),proplists:is_defined(mbcs_pool,P),proplists:is_defined(fix_types,P)} || {instance,N,P} <- erlang:system_info({allocator,A})]} || A <- [std_alloc,fix_alloc]]";
    similar_asserts::assert_eq!(
        startup_term(&arinsal, &flags, eval),
        startup_term(erl, &flags, eval)
    );
}

#[test]
fn alloc_mflags_enable_and_instrument_match_otp() {
    use OwnedTerm as O;

    fn startup_term(program: &std::path::Path, arguments: &[&str], eval: &str) -> O {
        let output = arinsal_difftest::child::timeout()
            .args(["-s", "KILL", "120"])
            .arg(program)
            .args(arguments)
            .args([
                "-noshell",
                "-noinput",
                "-eval",
                &format!(
                    "io:put_chars(standard_io,binary:encode_hex(term_to_binary(begin {eval} end))),halt()."
                ),
            ])
            .output_polled()
            .expect("allocator mflags node");
        assert!(
            output.status.success(),
            "{} {arguments:?} failed: {}",
            program.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        let encoded = std::str::from_utf8(&output.stdout).unwrap();
        let bytes = encoded
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect::<Vec<_>>();
        arinsal_etf::decode(&bytes).unwrap()
    }

    let executable = std::env::current_exe().unwrap();
    let arinsal = executable
        .ancestors()
        .skip(1)
        .map(|dir| dir.join("arinsal"))
        .find(|path| path.is_file())
        .expect("build the arinsal CLI before running allocator mflags differentials");
    let erl = std::path::Path::new("erl");

    let eval = r#"
        Shape = fun(false) -> false; (L) when is_list(L) -> {enabled, length(L)} end,
        AllAllocs = [temp_alloc, sl_alloc, std_alloc, ll_alloc, eheap_alloc,
                     ets_alloc, fix_alloc, literal_alloc, binary_alloc, driver_alloc,
                     test_alloc],
        AllocInfos = [{A, Shape(erlang:system_info({allocator, A}))} || A <- AllAllocs],
        AllocSizes = [{A, Shape(erlang:system_info({allocator_sizes, A}))}
                      || A <- [ets_alloc, binary_alloc, temp_alloc, literal_alloc]],
        AllocUtil = erlang:system_info(alloc_util_allocators),
        AllocatorOpts = erlang:system_info(allocator),
        DynEts = erlang:system_flag(erts_alloc, {ets_alloc, sbct, 262144}),
        MemEts = try erlang:memory(ets) of _ -> ok catch C:R -> {C, R} end,
        InstrAllocs = case instrument:allocations() of
            {ok, {S1, _, M1}} -> {ok, S1, maps:size(M1) > 0};
            Other1 -> Other1
        end,
        InstrAllocsEts = case instrument:allocations(#{allocator_types => [ets_alloc]}) of
            {ok, {S2, _, _}} -> {ok, S2};
            Other2 -> Other2
        end,
        InstrCarriers = case instrument:carriers() of
            {ok, {S3, L3}} -> {ok, S3, lists:usort([element(1, T) || T <- L3])};
            Other3 -> Other3
        end,
        InstrCarriersEts = case instrument:carriers(#{allocator_types => [ets_alloc]}) of
            {ok, {S4, L4}} -> {ok, S4, length(L4) > 0};
            Other4 -> Other4
        end,
        {AllocInfos, AllocSizes, AllocUtil, AllocatorOpts, DynEts, MemEts,
         InstrAllocs, InstrAllocsEts, InstrCarriers, InstrCarriersEts}
    "#;

    for flags in [
        &["+Meamin"][..],
        &["+Meamax"][..],
        &["+MEe", "false"][..],
        &["+MEefalse"][..],
        &["+Mue", "false"][..],
        &["+Meamin", "+MEe", "true"][..],
        &["+Mlpm", "no"][..],
        &["+Mlpmno"][..],
    ] {
        similar_asserts::assert_eq!(
            startup_term(&arinsal, flags, eval),
            startup_term(erl, flags, eval),
            "flags={flags:?}"
        );
    }

    // Invalid flags match OTP 29.1.1 non-zero exit and diagnostic first line.
    for bad_flags in [
        &["+Meaconfig"][..],
        &["+Mear11"][..],
        &["+MTe", "false"][..],
        &["+MIe", "false"][..],
        &["+Mee", "false"][..],
        &["+Mlpm", "bogus"][..],
    ] {
        let run_bad = |program: &std::path::Path| {
            let output = arinsal_difftest::child::timeout()
                .args(["-s", "KILL", "30"])
                .arg(program)
                .args(bad_flags)
                .args(["-noshell", "-eval", "halt()."])
                .output_polled()
                .expect("bad allocator flag node");
            assert!(
                !output.status.success(),
                "{} {bad_flags:?} unexpectedly succeeded",
                program.display()
            );
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .next()
                .unwrap_or("")
                .trim_end_matches('\r')
                .to_owned()
        };
        similar_asserts::assert_eq!(run_bad(&arinsal), run_bad(erl), "bad_flags={bad_flags:?}");
    }
}

#[test]
fn sched_acct_queue_statistics_shapes_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping queue shape differential test");
        return;
    };
    let mut vm = crate::boot::test_node();
    for selector in [
        "run_queue_lengths",
        "run_queue_lengths_all",
        "active_tasks",
        "active_tasks_all",
    ] {
        let expected = reference.call("erlang", "statistics", &[OwnedTerm::atom(selector)]);
        let mut heap = VecHeap::new();
        let input = from_owned(&OwnedTerm::atom(selector), &mut heap).unwrap();
        let actual = vm
            .eval_scheduled("erlang", "statistics", &[input], 1)
            .unwrap()
            .term;
        match (&actual, &expected) {
            (
                OwnedTerm::List { elems: actual, .. },
                CallResult::Ok(OwnedTerm::List {
                    elems: expected, ..
                }),
            ) => assert_eq!(actual.len(), expected.len(), "{selector}"),
            _ => panic!("queue statistics should be lists"),
        }
    }
}

#[test]
fn sched_acct_run_queue_totals_equal_scheduler_slots() {
    let _node = crate::boot::test_node();
    let lengths = crate::erts_run_queues_len(false, false);
    let all = crate::erts_run_queues_len(false, true);
    assert_eq!(lengths.iter().sum::<u64>(), 0);
    assert_eq!(all.iter().sum::<u64>(), 0);
    assert!(all.len() > lengths.len());
}

#[test]
fn statistics_deltas_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping statistics delta differential test");
        return;
    };
    let module = "stat_delta_diff";
    let source = r#"
-module(stat_delta_diff).
-export([run/0]).
run() -> [sample(Key) || Key <- [runtime, wall_clock, reductions, exact_reductions]].
sample(Key) ->
{Before, _} = erlang:statistics(Key),
receive after 3 -> ok end,
{After, Delta} = erlang:statistics(Key),
After >= Before andalso Delta =:= After - Before.
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let mut vm = crate::boot::test_node();
    let name = arinsal_term::Term::atom(arinsal_term::global_atoms().intern(module).unwrap());
    let mut heap = arinsal_term::VecHeap::new();
    let code =
        arinsal_term::from_owned(&arinsal_etf::OwnedTerm::Binary(beam.clone()), &mut heap).unwrap();
    // erlang.erl:load_module/2 invokes prepare_loading/2 and finish_loading/1.
    vm.eval_scheduled("erlang", "load_module", &[name, code], 1)
        .unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap().term;
    assert_eq!(expected, CallResult::Ok(actual));
}

#[test]
fn statistics_shapes_and_badarg_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping statistics differential test");
        return;
    };
    let mut vm = crate::boot::test_node();
    for key in [
        "runtime",
        "wall_clock",
        "reductions",
        "exact_reductions",
        "run_queue",
        "run_queue_lengths",
        "total_run_queue_lengths",
        "context_switches",
        "io",
        "scheduler_wall_time",
        "total_active_tasks",
        "active_tasks",
        "microstate_accounting",
    ] {
        let expected = reference.call("erlang", "statistics", &[OwnedTerm::atom(key)]);
        let mut input_heap = VecHeap::new();
        let input = from_owned(&OwnedTerm::atom(key), &mut input_heap).unwrap();
        let actual = vm
            .eval_scheduled("erlang", "statistics", &[input], 1)
            .map(|result| result.term);
        match (actual, expected) {
            (Ok(OwnedTerm::Int(_)), CallResult::Ok(OwnedTerm::Int(_)))
            | (Ok(OwnedTerm::Tuple(_)), CallResult::Ok(OwnedTerm::Tuple(_)))
            | (Ok(OwnedTerm::List { .. }), CallResult::Ok(OwnedTerm::List { .. }))
            | (Ok(OwnedTerm::Atom(_)), CallResult::Ok(OwnedTerm::Atom(_))) => {}
            (actual, expected) => {
                panic!("statistics({key}) shape mismatch: {actual:?} / {expected:?}")
            }
        }
    }
    let mut heap = VecHeap::new();
    let invalid = from_owned(&OwnedTerm::atom("invalid"), &mut heap).unwrap();
    assert!(
        vm.eval_scheduled("erlang", "statistics", &[invalid], 1)
            .is_err()
    );
}

#[test]
fn system_info_heap_terms_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping system_info heap terms differential test");
        return;
    };
    let mut vm = crate::boot::test_node();
    let module = "sys_heap_terms_diff";
    let source = r#"
-module(sys_heap_terms_diff).
-export([run/0]).

run() ->
AllocUtils = erlang:system_info(alloc_util_allocators),
MaxHeap = erlang:system_info(max_heap_size),
MaxHeapSize = maps:get(size, MaxHeap),
MaxHeapKill = maps:get(kill, MaxHeap),
MaxHeapLog = maps:get(error_logger, MaxHeap),
MaxHeapBin = maps:get(include_shared_binaries, MaxHeap),
CompileInfo = erlang:system_info(compile_info),
CompileKeys = [K || {K, V} <- CompileInfo, is_list(V)],
Embedded = erlang:system_info(embedded_3pps),
EmbeddedOk = is_map(Embedded)
    andalso lists:sort(maps:keys(Embedded)) =:= [excluded, included]
    andalso is_list(maps:get(included, Embedded))
    andalso is_list(maps:get(excluded, Embedded)),
EmuArgs = erlang:system_info(emu_args),
EmuArgsOk = is_list(EmuArgs) andalso lists:all(fun is_list/1, EmuArgs),
DumpsOk = is_binary(erlang:system_info(info))
    andalso is_binary(erlang:system_info(procs))
    andalso is_binary(erlang:system_info(loaded))
    andalso is_binary(erlang:system_info(dist)),
WordInt = erlang:system_info({wordsize, internal}),
WordExt = erlang:system_info({wordsize, external}),
WordBad = try erlang:system_info({wordsize, bogus}) catch error:R -> R end,
{AllocUtils,
 {MaxHeapSize, MaxHeapKill, MaxHeapLog, MaxHeapBin},
 CompileKeys,
 EmbeddedOk,
 EmuArgsOk,
 DumpsOk,
 {WordInt, WordExt, WordBad}}.
"#;
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let name = Term::atom(global_atoms().intern(module).unwrap());
    let mut heap = VecHeap::new();
    let code = from_owned(&OwnedTerm::Binary(beam), &mut heap).unwrap();
    vm.eval_scheduled("erlang", "load_module", &[name, code], 1)
        .unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap().term;
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}
