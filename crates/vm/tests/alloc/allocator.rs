//! Tests of `arinsal_alloc::allocator`.

use arinsal_alloc::alloc_util::Strategy;
use arinsal_alloc::allocator::{ALLOC_UTIL_ALLOCATORS, defaults, instance_count};
use arinsal_test_child::CommandExt;
use std::process::Command;

#[test]
fn alloc_a4_instance_counts_match_otp() {
    let Ok(output) = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "As=erlang:system_info(alloc_util_allocators), io:format(\"~s\", [string:join([atom_to_list(A) ++ \":\" ++ integer_to_list(length([I || I={instance,_,_} <- erlang:system_info({allocator,A})])) || A <- As], \",\")]), halt().",
        ])
        .output_polled()
    else {
        eprintln!("skipping alloc_a4_instance_counts_match_otp: erl is unavailable");
        return;
    };
    assert!(output.status.success());
    let reference = String::from_utf8(output.stdout).unwrap();
    let schedulers = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~p\",[erlang:system_info(schedulers)]),halt().",
        ])
        .output_polled()
        .unwrap();
    let schedulers: usize = String::from_utf8(schedulers.stdout)
        .unwrap()
        .parse()
        .unwrap();
    let expected = defaults(schedulers)
        .iter()
        .map(|spec| format!("{}:{}", spec.name, instance_count(spec, schedulers, 0)))
        .collect::<Vec<_>>()
        .join(",");
    assert_eq!(reference, expected);
    assert_eq!(
        ALLOC_UTIL_ALLOCATORS,
        defaults(schedulers)
            .iter()
            .map(|spec| spec.name)
            .collect::<Vec<_>>()
    );
}

fn strategy_atom(strategy: Strategy) -> &'static str {
    strategy.as_name()
}

/// Every instance runs the strategy erts reports in its `as` option.
#[test]
fn instance_strategies_match_erl() {
    let Ok(output) = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "As=erlang:system_info(alloc_util_allocators), lists:foreach(fun(A) -> io:format(\"~p:~s~n\", [A, string:join([atom_to_list(proplists:get_value(as, proplists:get_value(options, I))) || {instance,_,I} <- erlang:system_info({allocator,A})], \",\")]) end, As), halt().",
        ])
        .output_polled()
    else {
        eprintln!("skipping instance_strategies_match_erl: erl is unavailable");
        return;
    };
    assert!(output.status.success());
    let reference = String::from_utf8(output.stdout).unwrap();
    let schedulers = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~p\",[erlang:system_info(schedulers)]),halt().",
        ])
        .output_polled()
        .unwrap();
    let schedulers: usize = String::from_utf8(schedulers.stdout)
        .unwrap()
        .parse()
        .unwrap();
    let mut expected = String::new();
    for spec in defaults(schedulers) {
        let names = (0..instance_count(&spec, schedulers, 0))
            .map(|instance| {
                // start_au_allocator: the thread-safe instances of the thread-specific
                // temp_alloc cannot run afit.
                if spec.name == "temp_alloc"
                    && spec.strategy == Strategy::Afit
                    && (instance == 0 || instance > schedulers)
                {
                    strategy_atom(Strategy::GoodFit)
                } else {
                    strategy_atom(spec.strategy)
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        expected.push_str(&format!("{}:{}\n", spec.name, names));
    }
    assert_eq!(reference, expected);
}
