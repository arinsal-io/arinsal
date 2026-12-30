//! A spawned process starts on a heap that holds its copied arguments and the reserved words,
//! rounded up to a heap size, like erts' `erl_create_process`: `heap_size` and `total_heap_size`
//! right after the spawn match erl for small and large arguments and for `min_heap_size`.

use arinsal_difftest::{CallResult, RefErl};

const SOURCE: &str = r#"-module(spawn_heap_size).
-export([run/0, wait/2]).

run() ->
    [probe(N, Opts) || N <- [0, 1, 50, 1000, 40000, 100000, 800000],
                       Opts <- [[], [{min_heap_size, 5000}]]].

probe(N, Opts) ->
    L = lists:seq(1, N),
    Pid = spawn_opt(spawn_heap_size, wait, [L, self()], Opts),
    receive {ready, Pid} -> ok end,
    {heap_size, H} = process_info(Pid, heap_size),
    {total_heap_size, T} = process_info(Pid, total_heap_size),
    Pid ! stop,
    {N, Opts, H, T}.

wait(L, Parent) ->
    Parent ! {ready, self()},
    receive stop -> length(L) end.
"#;

#[test]
fn spawned_process_heap_is_sized_like_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping spawn_heap_size differential test");
        return;
    };
    let beam = reference
        .compile_named("spawn_heap_size", SOURCE, &[])
        .expect("compile spawn_heap_size");
    reference
        .load("spawn_heap_size", &beam)
        .expect("load into erl");
    let expected = reference.call("spawn_heap_size", "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load into arinsal");
    let actual = vm
        .eval_scheduled("spawn_heap_size", "run", &[], 2)
        .expect("scheduled run");
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

/// `min_bin_vheap_size` is taken alone, as it is beside any other heap option. erl 29.1.1 ignores
/// it then, and beside `link`, `monitor` or `message_queue_data`: the mask of the options that
/// `erl_create_process` looks at lacks it (erl_process.h, SPO_USE_ARGS). So the expected values are
/// those of erl with `{priority, normal}` in the list, which is the default.
#[test]
fn min_bin_vheap_size_is_taken_without_another_heap_option() {
    const SOURCE: &str = r#"-module(spawn_bin_vheap).
-export([alone/0, beside/0]).

alone() -> run([]).
beside() -> run([{priority, normal}]).

run(More) ->
    [{Opts, probe(How, Opts ++ More)}
     || Size <- [0, 100, 46422, 46423, 100000, 4000000], How <- [spawn_opt, request],
        Opts <- [[{min_bin_vheap_size, Size}], [{min_bin_vheap_size, Size}, link],
                 [{message_queue_data, off_heap}, {min_bin_vheap_size, Size}]]].

probe(How, Opts) ->
    F = fun() -> receive stop -> ok end end,
    Pid = case How of
              spawn_opt -> spawn_opt(F, Opts);
              request ->
                  Id = spawn_request(F, Opts),
                  receive {spawn_reply, Id, ok, P} -> P end
          end,
    %% Every other option keeps its default.
    Info = process_info(Pid, [garbage_collection, priority, message_queue_data]),
    Pid ! stop,
    Info.
"#;
    let reference = RefErl::start().expect("erl");
    let beam = reference
        .compile_named("spawn_bin_vheap", SOURCE, &[])
        .expect("compile spawn_bin_vheap");
    reference
        .load("spawn_bin_vheap", &beam)
        .expect("load into erl");
    let expected = reference.call("spawn_bin_vheap", "beside", &[]);
    assert_ne!(reference.call("spawn_bin_vheap", "alone", &[]), expected);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).expect("load into arinsal");
    for function in ["beside", "alone"] {
        let actual = vm
            .eval_scheduled("spawn_bin_vheap", function, &[], 2)
            .expect("scheduled run");
        similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
    }
}
