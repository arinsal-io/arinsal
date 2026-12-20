//! `erlang:memory/0,1`, `system_info(allocated_areas)` and `system_info({allocator_sizes, _})`
//! have the shapes of OTP 29.1.1, the totals add up as erts_memory defines them, and queued
//! messages are accounted in `processes` (empty nodes use `MSG_REF`; nodes with combined heap
//! fragments use `MSG` blocks of eheap_alloc).
use crate::common::{EvalError, Vm};
use arinsal_difftest::{CallResult, CompareMode, RefErl, compare};

const SOURCE: &str = r#"
-module(vm_memory_accounting).
-export([shapes/0, relations/0, messages/0, code_loading/0]).

shapes() ->
    Mem = erlang:memory(),
    Areas = erlang:system_info(allocated_areas),
    Allocs = erlang:system_info(alloc_util_allocators),
    Sizes = [{A, [{N, [K || {K, _} <- I]} || {instance, N, I} <- erlang:system_info({allocator_sizes, A}), N =:= 0]}
             || A <- Allocs],
    {[K || {K, _} <- Mem],
     [list_to_tuple([element(1, E), tuple_size(E)]) || E <- Areas],
     Allocs,
     Sizes}.

relations() ->
    M = erlang:memory(),
    Get = fun(K) -> proplists:get_value(K, M) end,
    Total = Get(total), Procs = Get(processes), Sys = Get(system),
    [Total >= Get(atom),
     Procs =< Total,
     Get(processes_used) =< Procs,
     Get(atom_used) =< Get(atom),
     Sys =:= Total - Procs,
     Total >= Get(binary) + Get(code) + Get(ets),
     erlang:memory(total) > 0,
     lists:sort([K || {K, _} <- erlang:memory([total, processes, binary])]) =:= [binary, processes, total]].

messages() ->
    N = 20000,
    P = spawn(fun() -> receive stop -> ok end end),
    erlang:garbage_collect(),
    Before = erlang:memory(processes),
    lists:foreach(fun(_) -> P ! ok end, lists:seq(1, N)),
    After = erlang:memory(processes),
    {message_queue_len, Len} = erlang:process_info(P, message_queue_len),
    P ! stop,
    PerMsg = (After - Before) div N,
    {Len =:= N, PerMsg >= 32, PerMsg =< 400}.

code_loading() ->
    LL = fun() ->
        lists:sum([Sz || {instance, _, Props} <- erlang:system_info({allocator_sizes, ll_alloc}),
                         {K, V} <- Props,
                         K =:= mbcs orelse K =:= sbcs orelse K =:= mbcs_pool,
                         {blocks, Bs} <- V,
                         {_, L} <- Bs,
                         T <- L, element(1, T) =:= size, Sz <- [element(2, T)]])
    end,
    CodeAreas = fun() ->
        [{K, V} || E <- erlang:system_info(allocated_areas),
                   K <- [element(1, E)],
                   lists:member(K, [module_table, export_table, export_list,
                                    fun_table, fun_list, module_refs, loaded_code]),
                   V <- [element(2, E)]]
    end,
    N = 60,
    Beams = lists:map(fun(I) ->
        Mod = list_to_atom("vm_codemem_mod_" ++ integer_to_list(I)),
        Exports = [{list_to_atom("f_" ++ integer_to_list(J)), 0} || J <- lists:seq(1, 10)],
        Funs = [{function, 3 + J, list_to_atom("f_" ++ integer_to_list(J)), 0,
                 [{clause, 3 + J, [], [],
                   if J =< 4 -> [{'fun', 3 + J, {clauses, [{clause, 3 + J, [], [], [{integer, 3 + J, J}]}]}}];
                      true -> [{integer, 3 + J, J}]
                   end}]} || J <- lists:seq(1, 10)],
        {ok, Mod, Bin} = compile:forms([{attribute, 1, module, Mod},
                                        {attribute, 2, export, Exports} | Funs], []),
        {Mod, Bin}
    end, lists:seq(1, N)),
    %% Compiling makes compiler functions hot, and Arinsal's compiler thread installs their
    %% regions meanwhile: region code counts in `loaded_code`, so an install between two
    %% readings below would move `code` but not the areas read after it. The barrier lets the
    %% compiles requested so far finish first (on erl it returns at once).
    ok = tier2_sync:idle(),
    erlang:garbage_collect(),
    M0 = erlang:memory(),
    AA0 = CodeAreas(),
    LL0 = LL(),
    lists:foreach(fun({Mod, Bin}) -> {module, Mod} = code:load_binary(Mod, "mem", Bin) end, Beams),
    ok = tier2_sync:idle(),
    erlang:garbage_collect(),
    M1 = erlang:memory(),
    AA1 = CodeAreas(),
    LL1 = LL(),
    %% Keep Beams live across M1 so GC does not free the 60 compiled binaries from binary_alloc.
    N = length(Beams),
    G = fun(K, L) -> proplists:get_value(K, L) end,
    DMod = G(module_table, AA1) - G(module_table, AA0),
    DExpTab = G(export_table, AA1) - G(export_table, AA0),
    DExpList = G(export_list, AA1) - G(export_list, AA0),
    DFunTab = G(fun_table, AA1) - G(fun_table, AA0),
    DFunList = G(fun_list, AA1) - G(fun_list, AA0),
    DRefs = G(module_refs, AA1) - G(module_refs, AA0),
    DLoaded = G(loaded_code, AA1) - G(loaded_code, AA0),
    DLlAreas = DMod + DExpTab + DExpList + DFunTab + DFunList,
    DCodeAreas = DLlAreas + DRefs + DLoaded,
    DCode = G(code, M1) - G(code, M0),
    DSys = G(system, M1) - G(system, M0),
    DLl = LL1 - LL0,
    true = DCode =:= DCodeAreas,
    true = DMod > 0,
    true = DFunList > 0,
    true = DLoaded > 0,
    true = DLl >= DLlAreas,
    true = (DLl - DLlAreas) * 10 < DLlAreas,
    true = DSys >= DCode,
    true = DSys < DCode + DLlAreas,
    {DExpList, DRefs}.
"#;

/// The compile queue barrier `code_loading/0` measures behind.
const TIER2_SYNC_SOURCE: &str = include_str!("../fixtures/tier2/tier2_sync.erl");

fn eval(vm: &mut Vm, function: &str) -> CallResult {
    match vm.eval_scheduled("vm_memory_accounting", function, &[], 2) {
        Ok(outcome) => CallResult::Ok(outcome.term),
        Err(EvalError::Raised(raised)) => CallResult::Exception {
            class: format!("{:?}", raised.class).to_lowercase(),
            reason: raised.reason,
            stack_top: Some(raised.stack),
        },
        Err(error) => CallResult::TransportError(error.to_string()),
    }
}

fn run(function: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping memory accounting differential test");
        return;
    };
    let beam = reference
        .compile_named("vm_memory_accounting", SOURCE, &[])
        .unwrap();
    reference.load("vm_memory_accounting", &beam).unwrap();
    let sync = reference
        .compile_named("tier2_sync", TIER2_SYNC_SOURCE, &[])
        .unwrap();
    reference.load("tier2_sync", &sync).unwrap();
    let expected = reference.call("vm_memory_accounting", function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &sync);
    crate::common::load_fresh(&mut vm, &beam);
    let actual = eval(&mut vm, function);
    compare(&expected, &actual, CompareMode::Exact)
        .unwrap_or_else(|error| panic!("{function}: {error}"));
}

#[test]
fn memory_and_allocator_shapes_match_otp() {
    run("shapes");
}

#[test]
fn memory_totals_add_up_like_erts_memory() {
    run("relations");
}

#[test]
fn queued_messages_are_accounted_in_processes() {
    run("messages");
}

#[test]
fn code_memory_and_allocated_areas_after_loading_modules() {
    run("code_loading");
}
