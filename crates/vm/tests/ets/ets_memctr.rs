//! `ets:info(T, memory)` and `erlang:memory(ets)` against `erl`: the table memory counter is
//! bytes charged through `erts_db_alloc`/`erts_db_free` (erl_db.h), the allocator total is
//! `ets_alloc` plus the misc counter (erl_alloc.c `erts_memory`).

use arinsal_difftest::RefErl;
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const SOURCE: &str = r#"
-module(ets_memctr_diff).
-export([matrix/0, mechanisms/0, fixers/0, revival/0, name_taken/0]).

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

%% A block freed from another scheduler than the one that allocated it waits in the owner's
%% delayed dealloc queue, and erlang:memory/1 and the call counts of mem/0 are two requests that
%% can fall on either side of that free, in erl too. So one scheduler does all the table work.
%% Enabling the internal state logs a warning; the logger would use ETS while this measures.
setup() ->
  ok = logger:set_primary_config(level, error),
  _ = erts_debug:set_internal_state(available_internal_state, true),
  process_flag(scheduler, 1),
  erlang:yield().

%% Table memory is freed in the background after thread progress.
settle() -> erlang:garbage_collect(), erts_debug:set_internal_state(wait, deallocations).

%% erlang:memory(ets), and ets_alloc's alloc, free and realloc calls over all its instances.
mem() ->
  {erlang:memory(ets),
   lists:foldl(fun({instance, _, Info}, {A, F, R}) ->
                       {calls, Calls} = lists:keyfind(calls, 1, Info),
                       {A + calls(ets_alloc, Calls), F + calls(ets_free, Calls),
                        R + calls(ets_realloc, Calls)}
               end, {0, 0, 0}, erlang:system_info({allocator, ets_alloc}))}.
calls(Name, Calls) -> {Name, Giga, N} = lists:keyfind(Name, 1, Calls), Giga * 1000000000 + N.
delta({B1, {A1, F1, R1}}, {B0, {A0, F0, R0}}) -> {B1 - B0, {A1 - A0, F1 - F0, R1 - R0}}.

%% ets:insert/2 stores a list straight from the heap only with as many reductions left as it has
%% objects (can_insert_without_yield); otherwise it copies the objects first. A fresh time slice
%% takes the same path whatever the code before it cost.
insert(T, Objects) -> erlang:yield(), ets:insert(T, Objects).

obj(1, I) -> {I, I, [a, b, I]};
obj(2, I) -> {x, I, [a, b, I]}.

%% Each row: the table's info(memory) after every step, and the allocator deltas.
matrix() ->
  setup(),
  [row(Type, Prot, Opts) || Type <- types(), {Prot, Opts} <- opts()].

row(Type, Prot, Opts) ->
  Pos = case lists:keyfind(keypos, 1, Opts) of {_, P} -> P; false -> 1 end,
  settle(),
  M0 = mem(),
  T = ets:new(t, [Type, Prot | Opts]),
  E0 = ets:info(T, memory),
  M1 = mem(),
  Objs = [obj(Pos, I) || I <- lists:seq(1, 1000)],
  true = insert(T, Objs),
  E1 = ets:info(T, memory),
  M2 = mem(),
  true = insert(T, [obj(Pos, I) || I <- lists:seq(1, 1000, 3)]),
  E2 = ets:info(T, memory),
  ets:delete(T, 7),
  ets:select_delete(T, [{'_', [], [true]}]),
  E3 = ets:info(T, memory),
  true = insert(T, Objs),
  true = ets:delete_all_objects(T),
  E4 = ets:info(T, memory),
  true = insert(T, [obj(Pos, I) || I <- lists:seq(1, 20000)]),
  E5 = ets:info(T, memory),
  true = ets:delete_all_objects(T),
  E6 = ets:info(T, memory),
  true = ets:insert(T, obj(Pos, 1)),
  try ets:update_element(T, 1, {Pos + 2, {big, lists:seq(1, 50)}}) catch error:badarg -> badarg end,
  E7 = ets:info(T, memory),
  true = ets:delete(T),
  settle(),
  M3 = mem(),
  {{Type, Prot, Opts},
   {E0, E1, E2, E3, E4, E5, E6, E7},
   {delta(M1, M0), delta(M2, M1), delta(M3, M0)}}.

%% Fixation, fixed deletion, heir data, select_replace, take, update_counter and a big update.
mechanisms() ->
  setup(),
  Heir = spawn(fun() -> receive stop -> ok end end),
  [begin
     settle(),
     M0 = mem(),
     T = ets:new(t, [Type, public | Opts]),
     true = insert(T, [{I, I, [a, I]} || I <- lists:seq(1, 300)]),
     E0 = ets:info(T, memory),
     true = ets:safe_fixtable(T, true),
     E1 = ets:info(T, memory),
     M1 = mem(),
     ets:delete(T, 5),
     ets:select_delete(T, [{{'$1', '_', '_'}, [{'<', '$1', 100}], [true]}]),
     E2 = ets:info(T, memory),
     true = ets:safe_fixtable(T, false),
     E3 = ets:info(T, memory),
     M2 = mem(),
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
     M3 = mem(),
     {{Type, Opts}, N, {E0, E1, E2, E3, E4, E5, E6, E7, E8},
      {delta(M1, M0), delta(M2, M1), delta(M3, M0)}}
   end || Type <- [set, ordered_set, bag],
          Opts <- [[], [{write_concurrency, true}], [{write_concurrency, true}, {read_concurrency, true}]]].

%% A table fixed by another process: deleted while fixed, and fixer exit with the table alive.
fixers() ->
  setup(),
  [begin
     settle(),
     M0 = mem(),
     T = ets:new(t, [Type, public]),
     true = insert(T, [{I, I} || I <- lists:seq(1, 50)]),
     Me = self(),
     Fixer = fun() ->
                 true = ets:safe_fixtable(T, true),
                 ets:delete(T, 3),
                 Me ! {fixed, self()},
                 receive stop -> ok end
             end,
     {P1, R1} = spawn_opt(Fixer, [monitor, {scheduler, 1}]),
     receive {fixed, P1} -> ok end,
     E1 = ets:info(T, memory),
     MFixed = mem(),
     P1 ! stop,
     receive {'DOWN', R1, process, P1, _} -> ok end,
     settle(),
     E2 = ets:info(T, memory),
     MExited = mem(),
     {P2, R2} = spawn_opt(Fixer, [monitor, {scheduler, 1}]),
     receive {fixed, P2} -> ok end,
     true = ets:delete(T),
     P2 ! stop,
     receive {'DOWN', R2, process, P2, _} -> ok end,
     settle(),
     M3 = mem(),
     {Type, {E1, E2}, {delta(MFixed, M0), delta(MExited, M0), delta(M3, M0)}}
   end || Type <- [set, bag, ordered_set]].

%% A failed named creation frees its own backend and leaves the existing table intact.
name_taken() ->
  setup(),
  [begin
     settle(),
     M0 = mem(),
     T = ets:new(t, [named_table, Type | Opts]),
     true = ets:insert(T, {a, existing}),
     Words = ets:info(T, memory),
     M1 = mem(),
     already_exists = try ets:new(T, [named_table, Type | Opts])
                      catch error:badarg -> already_exists end,
     [{a, existing}] = ets:lookup(T, a),
     Words = ets:info(T, memory),
     settle(),
     M2 = mem(),
     true = ets:delete(T),
     settle(),
     M3 = mem(),
     {{Type, Opts}, Words, {delta(M2, M1), delta(M3, M0)}}
   end || {Type, Opts} <- [{set, []},
                           {set, [{write_concurrency, auto}, {read_concurrency, true}]},
                           {ordered_set, []},
                           {ordered_set, [{write_concurrency, true}]}]].

%% Deleting and re-inserting keys of a fixed table revives the pseudo-deleted records (db_put_hash,
%% db_put_dbterm_hash): `info(memory)` after every step of a seeded op sequence.
revival() ->
  [begin
     T = ets:new(t, [Type, public | Opts]),
     S0 = rand:seed_s(exsss, {1, 2, 3}),
     true = ets:safe_fixtable(T, true),
     {Ms, _} = lists:foldl(fun(_, {Acc, S}) ->
                               S1 = revival_op(T, S),
                               {[ets:info(T, memory) | Acc], S1}
                           end, {[], S0}, lists:seq(1, 60)),
     true = ets:safe_fixtable(T, false),
     {{Type, Opts}, lists:reverse([ets:info(T, memory) | Ms])}
   end || {Type, Opts} <- [{set, []}, {bag, []}, {duplicate_bag, []},
                           {set, [{write_concurrency, true}]},
                           {bag, [{write_concurrency, true}]}, {set, [compressed]}]].

revival_op(T, S0) ->
  {K, S1} = rand:uniform_s(8, S0),
  {O, S2} = rand:uniform_s(9, S1),
  {N, S3} = rand:uniform_s(5, S2),
  V = {v, lists:seq(1, N * N), lists:duplicate(N, <<"abcdefghijklmnopqrstuvwxyz0123456789">>)},
  case O of
    1 -> ets:delete(T, K);
    2 -> ets:insert(T, {K, V});
    3 -> ets:insert(T, [{K, V}, {K + 1, V}, {K + 2, V}, {K, element(1, V)}]);
    4 -> ets:insert_new(T, {K, V});
    5 -> ets:delete_object(T, {K, V});
    6 -> ets:take(T, K);
    7 -> try ets:update_element(T, K, {2, V}) catch error:badarg -> badarg end;
    8 -> ets:select_delete(T, [{{K, '_'}, [], [true]}]);
    9 -> ets:insert(T, [{J, V} || J <- lists:seq(K, K + 40)])
  end,
  S3.
"#;

/// Two schedulers and no async threads leave nothing else allocating from `ets_alloc` while a
/// step runs, so the calls of a step are the table's own.
const FLAGS: &[&str] = &["+S", "2:2", "+A", "0"];

/// alloc_util's best fit hands out a whole free block when it exceeds the request by less than
/// the minimum block size (56 bytes, `aoffcbf`), so a block can carry up to 48 bytes more than
/// asked for. Which blocks do depends on the allocator's earlier history, which differs between
/// runs of `erl` itself, so the bytes of a step agree within that much per block the step
/// allocates, frees or reallocates, while its `ets_alloc` calls agree exactly.
const BLOCK_REMAINDER: i64 = 48;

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
/// each allocator delta's `ets_alloc` calls equal and its bytes within the block remainders.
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
            let (w, g) = (elements(w), elements(g));
            assert_eq!(
                w[1], g[1],
                "{function}: {:?} allocator step {step}: ets_alloc {{allocs, frees, reallocs}}",
                want[0]
            );
            let calls = elements(&w[1]);
            // The last delta is the whole life of the table: everything it allocated is freed
            // again, to the byte.
            let slack = if step + 1 == steps {
                0
            } else {
                // A freed block gives back its remainder too; a reallocation swaps two blocks.
                BLOCK_REMAINDER * (int(&calls[0]) + int(&calls[1]) + 2 * int(&calls[2]))
            };
            assert!(
                (int(&w[0]) - int(&g[0])).abs() <= slack,
                "{function}: {:?} allocator step {step}: erl {} arinsal {} bytes",
                want[0],
                int(&w[0]),
                int(&g[0])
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
    drop(std::fs::remove_dir_all(&dir));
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
    for function in ["matrix", "mechanisms", "fixers", "name_taken"] {
        let expr = format!("ets_memctr_diff:{function}()");
        let expected = reference_eval(&beam, &expr);
        let actual = crate::common::peer_eval(FLAGS, &[&beam], &expr);
        assert_rows_match(function, &expected, &actual);
    }
}

/// Revived pseudo-deleted records free the replaced record and subtract its size, as
/// erl_db_hash.c db_put_hash / db_put_dbterm_hash: every `info(memory)` value equals `erl`'s.
#[test]
fn ets_fixed_table_revival_memory_matches_otp_29() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping ets fixed-table revival scenario");
        return;
    };
    let beam = reference
        .compile_named("ets_memctr_diff", SOURCE, &[])
        .unwrap();
    let expr = "ets_memctr_diff:revival()";
    let expected = reference_eval(&beam, expr);
    let actual = crate::common::peer_eval(FLAGS, &[&beam], expr);
    assert_eq!(expected, actual);
}
