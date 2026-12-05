use arinsal_difftest::RefErl;
use similar_asserts::assert_eq;

#[test]
fn heap_size_schedule_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping heap-size schedule differential test");
        return;
    };
    let module = "heap_sizes_differential";
    let beam = reference
        .compile_named(
            module,
            "-module(heap_sizes_differential). -export([run/0]). run() -> erlang:system_info(heap_sizes).",
            &[],
        )
        .unwrap();
    let expected = reference.eval("erlang:system_info(heap_sizes)").unwrap();
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap().term;

    assert_eq!(actual, expected);
}

#[test]
fn boot_gc_and_spawn_flags_match_otp() {
    let flags = [
        "+hms", "256", "+hmbs", "50000", "+hmax", "10000000", "+hmaxk", "false", "+hmaxel",
        "false", "+hmaxib", "true", "+hmqd", "off_heap", "+pad", "true",
    ];
    let Ok(reference) = RefErl::start_with_erl_args(&flags) else {
        eprintln!("erl unavailable; skipping boot heap and spawn flags differential test");
        return;
    };
    let expr = r#"begin
        Parent = self(),
        Inspect = fun() ->
            Parent ! process_info(self(), [min_heap_size, min_bin_vheap_size, max_heap_size,
                                            message_queue_data, async_dist])
        end,
        spawn(Inspect),
        Default = receive D -> D end,
        spawn_opt(Inspect, [{message_queue_data, on_heap}]),
        Override = receive O -> O end,
        {erlang:system_info(garbage_collection), erlang:system_info(max_heap_size),
         erlang:system_info(message_queue_data), erlang:system_info(async_dist), Default, Override}
    end"#;
    let expected = reference.eval(expr).expect("evaluate OTP boot defaults");
    let actual = crate::common::peer_eval(&flags, &[], expr);
    assert_eq!(actual, expected);
}

#[test]
fn system_flag_heap_minima_have_otp_integer_width() {
    let flags = ["+S", "1:1"];
    let Ok(reference) = RefErl::start_with_erl_args(&flags) else {
        eprintln!("erl unavailable; skipping heap minimum width differential test");
        return;
    };
    let expr = r#"begin
        Read = fun(Flag) ->
            Old = erlang:system_flag(Flag, 2147483647),
            Current = erlang:system_info(Flag),
            erlang:system_flag(Flag, Old),
            Current
        end,
        {Read(min_heap_size), Read(min_bin_vheap_size)}
    end"#;
    let expected = reference
        .eval(expr)
        .expect("evaluate OTP heap minimum width");
    let actual = crate::common::peer_eval(&flags, &[], expr);
    assert_eq!(actual, expected);
}
