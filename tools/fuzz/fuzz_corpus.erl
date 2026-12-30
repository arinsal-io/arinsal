%% The random comparisons that were there before tools/fuzz, behind its interface. Two of them
%% write programs (tier2_fuzz, map_token_fuzz). The others are modules that draw while they run:
%% their program is the call with the seed, and a smaller one does fewer steps.
-module(fuzz_corpus).
-export([program/3]).

%% Loops and calls for the optimising compiler (tools/tier2_fuzz/src/generator.rs).
program(jit, Seed, _Name) ->
    Text = os:cmd(os:getenv("TIER2_FUZZ") ++ " generate " ++ integer_to_list(Seed)),
    {Text, #{}};
%% Loops and folds that update a map (tools/map_token_fuzz/map_token_fuzz.erl).
program(folds, Seed, _Name) ->
    {map_token_fuzz:source(Seed), #{runner => map_token_fuzz}};
program(Family, Seed, Name) ->
    {Call, Options} = call(Family, integer_to_list(Seed)),
    {["-module(", Name, ").\n-export([fuzz_cases/0, main/0]).\n\nfuzz_cases() -> [{main, []}].\n\nmain() -> ", Call, ".\n"],
     maps:merge(#{stages => [cold]}, Options)}.

%% Processes at the same time, against rules (tools/sig_fuzz/sig_fuzz.erl).
call(signals, Seed) ->
    {["ets:info(sf_cov) =:= undefined andalso sig_fuzz:setup(erl_only()), sig_fuzz:round(", Seed, ").\n\n"
      "%% What erl does wrong and Arinsal does not is left out on erl.\n"
      "erl_only() -> try is_atom(erts_debug:get_internal_state(tier2)) catch error:badarg -> true end"],
     #{timeout => 260000}};
%% Sockets and ports (tools/port_fuzz/port_fuzz.erl).
call(ports, Seed) -> {["port_fuzz:run(", Seed, ")"], #{timeout => 200000}};
%% Match specifications (crates/vm/tests/ets/ets_random_specs.erl).
call(specs, Seed) -> {["[ets_random_specs:run(", Seed, " * 10 + I, ", Seed, " * 10 + I) || I <- lists:seq(0, 9)]"], #{timeout => 20000}};
%% One table with readers on every scheduler (crates/vm/tests/ets/ets_lock_free_reads.erl).
call(shared_table, Seed) ->
    {["ets_lock_free_reads:model([element(1 + ", Seed, " rem 4, {set, ordered_set, bag, duplicate_bag}), {write_concurrency, ", Seed, " rem 3 =:= 0}], ", Seed, ")"],
     #{timeout => 60000, schedulers => 4}};
%% The modules of crates/vm/tests/fixtures.
call(equality, Seed) -> {["term_equality_random:run(", Seed, ", 200)"], #{stages => [cold, installed], timeout => 20000}};
call(identity, Seed) -> {["term_identity_random:run(", Seed, ", 60)"], #{stages => [cold, installed], timeout => 20000}};
call(order, Seed) -> {["term_order_random:run(", Seed, ", 200)"], #{timeout => 20000}};
call(list_walks, Seed) -> {["list_walks:run(", Seed, ")"], #{timeout => 60000}};
call(queue, Seed) -> {["{selective_receive_random:run(", Seed, ", 80), selective_receive_random:traced(", Seed, ", 80)}"], #{timeout => 20000}};
call(exchange, Seed) -> {["exchange_random:check(", Seed, ", 20 + ", Seed, " rem 60)"], #{timeout => 60000, schedulers => 2}};
call(nifs, Seed) ->
    {["persistent_term:get(nif_call, none) =:= none andalso begin ok = nif_call:load(), persistent_term:put(nif_call, loaded) end,\n"
      "    [nif_call:one(", Seed, " * 20 + I) || I <- lists:seq(0, 19)]"], #{timeout => 60000}}.
