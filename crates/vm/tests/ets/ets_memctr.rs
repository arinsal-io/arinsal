//! `ets:info(T, memory)` and `erlang:memory(ets)` against `erl`: the table memory counter is
//! bytes charged through `erts_db_alloc`/`erts_db_free` (erl_db.h), the allocator total is
//! `ets_alloc` plus the misc counter (erl_alloc.c `erts_memory`).

use arinsal_difftest::RefErl;
use arinsal_etf::OwnedTerm;

const SOURCE: &str = r#"
-module(ets_memctr_diff).
-export([matrix/0, mechanisms/0, fixers/0]).

types() -> [set, bag, duplicate_bag, ordered_set].
opts() ->
  [{public, []},
   {private, []},
   {public, [{write_concurrency, true}]},
   {public, [{read_concurrency, true}]},
   {public, [{write_concurrency, true}, {read_concurrency, true}]},
   {public, [{write_concurrency, auto}]},
   {public, [{write_concurrency, true}, {decentralized_counters, false}]},
   {public, [named_table]},
   {public, [compressed]},
   {public, [{keypos, 2}]}].

%% Table memory is freed in the background after thread progress.
settle() -> erlang:garbage_collect(), timer:sleep(50).

obj(1, I) -> {I, I, [a, b, I]};
obj(2, I) -> {x, I, [a, b, I]}.

%% Each row: the table's info(memory) after every step, and the allocator deltas.
matrix() ->
  [row(Type, Prot, Opts) || Type <- types(), {Prot, Opts} <- opts()].

row(Type, Prot, Opts) ->
  Pos = case lists:keyfind(keypos, 1, Opts) of {_, P} -> P; false -> 1 end,
  settle(),
  M0 = erlang:memory(ets),
  T = ets:new(t, [Type, Prot | Opts]),
  E0 = ets:info(T, memory),
  M1 = erlang:memory(ets),
  Objs = [obj(Pos, I) || I <- lists:seq(1, 1000)],
  true = ets:insert(T, Objs),
  E1 = ets:info(T, memory),
  M2 = erlang:memory(ets),
  true = ets:insert(T, [obj(Pos, I) || I <- lists:seq(1, 1000, 3)]),
  E2 = ets:info(T, memory),
  ets:delete(T, 7),
  ets:select_delete(T, [{'_', [], [true]}]),
  E3 = ets:info(T, memory),
  true = ets:insert(T, Objs),
  true = ets:delete_all_objects(T),
  E4 = ets:info(T, memory),
  true = ets:insert(T, [obj(Pos, I) || I <- lists:seq(1, 20000)]),
  E5 = ets:info(T, memory),
  true = ets:delete_all_objects(T),
  E6 = ets:info(T, memory),
  true = ets:insert(T, obj(Pos, 1)),
  try ets:update_element(T, 1, {Pos + 2, {big, lists:seq(1, 50)}}) catch error:badarg -> badarg end,
  E7 = ets:info(T, memory),
  true = ets:delete(T),
  settle(),
  M3 = erlang:memory(ets),
  {{Type, Prot, Opts},
   {E0, E1, E2, E3, E4, E5, E6, E7},
   {M1 - M0, M2 - M1, M3 - M0}}.

%% Fixation, fixed deletion, heir data, select_replace, take, update_counter and a big update.
mechanisms() ->
  Heir = spawn(fun() -> receive stop -> ok end end),
  [begin
     settle(),
     M0 = erlang:memory(ets),
     T = ets:new(t, [Type, public | Opts]),
     true = ets:insert(T, [{I, I, [a, I]} || I <- lists:seq(1, 300)]),
     E0 = ets:info(T, memory),
     true = ets:safe_fixtable(T, true),
     E1 = ets:info(T, memory),
     M1 = erlang:memory(ets),
     ets:delete(T, 5),
     ets:select_delete(T, [{{'$1', '_', '_'}, [{'<', '$1', 100}], [true]}]),
     E2 = ets:info(T, memory),
     true = ets:safe_fixtable(T, false),
     E3 = ets:info(T, memory),
     M2 = erlang:memory(ets),
     true = ets:setopts(T, {heir, Heir, {data, lists:seq(1, 100)}}),
     E4 = ets:info(T, memory),
     true = ets:setopts(T, {heir, none}),
     E5 = ets:info(T, memory),
     N = try ets:select_replace(T, [{{'$1', '$2', '_'}, [], [{{'$1', '$2', {const, [big, lists:seq(1, 30)]}}}]}])
         catch error:badarg -> badarg end,
     E6 = ets:info(T, memory),
     true = [] =/= ets:take(T, 200),
     E7 = ets:info(T, memory),
     try ets:update_counter(T, 250, {2, 5}) catch error:badarg -> badarg end,
     E8 = ets:info(T, memory),
     true = ets:delete(T),
     settle(),
     M3 = erlang:memory(ets),
     {{Type, Opts}, N, {E0, E1, E2, E3, E4, E5, E6, E7, E8}, {M1 - M0, M2 - M1, M3 - M0}}
   end || Type <- [set, ordered_set, bag],
          Opts <- [[], [{write_concurrency, true}], [{write_concurrency, true}, {read_concurrency, true}]]].

%% A table fixed by another process: deleted while fixed, and fixer exit with the table alive.
fixers() ->
  [begin
     settle(),
     M0 = erlang:memory(ets),
     T = ets:new(t, [Type, public]),
     true = ets:insert(T, [{I, I} || I <- lists:seq(1, 50)]),
     Me = self(),
     Fixer = fun() ->
                 true = ets:safe_fixtable(T, true),
                 ets:delete(T, 3),
                 Me ! {fixed, self()},
                 receive stop -> ok end
             end,
     {P1, R1} = spawn_monitor(Fixer),
     receive {fixed, P1} -> ok end,
     E1 = ets:info(T, memory),
     MFixed = erlang:memory(ets),
     P1 ! stop,
     receive {'DOWN', R1, process, P1, _} -> ok end,
     settle(),
     E2 = ets:info(T, memory),
     MExited = erlang:memory(ets),
     {P2, R2} = spawn_monitor(Fixer),
     receive {fixed, P2} -> ok end,
     true = ets:delete(T),
     P2 ! stop,
     receive {'DOWN', R2, process, P2, _} -> ok end,
     settle(),
     M3 = erlang:memory(ets),
     {Type, {E1, E2}, {MFixed - M0, MExited - M0, M3 - M0}}
   end || Type <- [set, bag, ordered_set]].
"#;

/// Two schedulers and no async threads leave nothing else allocating from `ets_alloc` while a
/// step runs, so `erl` repeats its allocator deltas exactly.
const FLAGS: &[&str] = &["+S", "2:2", "+A", "0"];

/// An `ets_alloc` block is the request plus its header; when the free block alloc_util picks is
/// larger than the request by less than the minimum block size, the whole block is handed out.
/// Which free block that is depends on the earlier allocation history of the allocator, so
/// `erl` and Arinsal differ by such a remainder (24 or 40 bytes seen) for the same table
/// operations while every counter agrees to the byte.
const ALLOCATOR_BLOCK_SLACK: i64 = 64;

fn int(term: &OwnedTerm) -> i64 {
    match term {
        OwnedTerm::Int(value) => *value,
        other => panic!("integer expected, got {other:?}"),
    }
}

fn elements(term: &OwnedTerm) -> &[OwnedTerm] {
    match term {
        OwnedTerm::Tuple(items) => items,
        OwnedTerm::List { elems, .. } => elems,
        other => panic!("tuple or list expected, got {other:?}"),
    }
}

/// Rows `{Key, Counters, Allocator deltas}`: keys and every `ets:info(T, memory)` value equal,
/// allocator deltas within the noise bound.
fn assert_rows_match(function: &str, expected: &OwnedTerm, actual: &OwnedTerm) {
    let (expected, actual) = (elements(expected), elements(actual));
    assert_eq!(expected.len(), actual.len(), "{function}: row count");
    for (want, got) in expected.iter().zip(actual) {
        let (want, got) = (elements(want), elements(got));
        let last = want.len() - 1;
        for index in 0..last {
            assert_eq!(want[index], got[index], "{function}: {:?}", want[0]);
        }
        let (want_mem, got_mem) = (elements(&want[last]), elements(&got[last]));
        let steps = want_mem.len();
        for (step, (w, g)) in want_mem.iter().zip(got_mem).enumerate() {
            // The last delta is the whole life of the table: everything it allocated is freed
            // again, to the byte.
            let slack = if step + 1 == steps {
                0
            } else {
                ALLOCATOR_BLOCK_SLACK
            };
            assert!(
                (int(w) - int(g)).abs() <= slack,
                "{function}: {:?} allocator step {step}: erl {} arinsal {}",
                want[0],
                int(w),
                int(g)
            );
        }
    }
}

/// `erl` and the Arinsal CLI evaluate `expr` the same way: one-shot, same flags, same code path,
/// so both runtimes allocate from a comparable `ets_alloc` history.
fn reference_eval(beam: &[u8], expr: &str) -> OwnedTerm {
    let dir = std::env::temp_dir().join(format!("arinsal-memctr-erl-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create reference code dir");
    std::fs::write(dir.join("ets_memctr_diff.beam"), beam).expect("write beam");
    let result = crate::common::eval_once(std::path::Path::new("erl"), FLAGS, &dir, expr);
    let _ = std::fs::remove_dir_all(&dir);
    result.unwrap_or_else(|| panic!("erl one-shot failed for {expr}"))
}

#[test]
fn ets_table_memory_counter_matches_otp_29() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping ets_memctr differential scenarios");
        return;
    };
    let beam = reference
        .compile_named("ets_memctr_diff", SOURCE, &[])
        .unwrap();
    for function in ["matrix", "mechanisms", "fixers"] {
        let expr = format!("ets_memctr_diff:{function}()");
        let expected = reference_eval(&beam, &expr);
        let actual = crate::common::peer_eval(FLAGS, &[&beam], &expr);
        assert_rows_match(function, &expected, &actual);
    }
}
