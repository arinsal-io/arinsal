//! Differential tests for allocation origin tags (`+M*atags`, `instrument:allocations/0,1`)
//! against reference `erl` 29.1.1.
//!
//! Port of erts/emulator/beam/erl_alloc_util.c (`set_alloc_tag`, `erts_alcu_gather_alloc_histograms`),
//! erl_port_task.c (`erts_port_task_execute` `current_port`), io.c (`try_imm_drv_call`
//! `current_port`), and erl_nif.c / jit/beam_jit_common.cpp (`current_nif`).

use arinsal_difftest::RefErl;
use arinsal_difftest::child::ChildExt as _;
use arinsal_difftest::child::CommandExt as _;
use similar_asserts::assert_eq;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MODULE: &str = r#"
-module(instrument_atags_probe).
-export([
    default_origins/0,
    all_atags_origins/0,
    code_atags_origins/0,
    yielding_and_abort/0,
    carriers_shape_and_pool/0,
    carriers_yielding_and_abort/0,
    freed_blocks/0
]).

default_origins() ->
    C = crypto:hash_init(sha256),
    B = crypto:strong_rand_bytes(256),
    P = open_port({spawn_executable, "/bin/cat"}, [binary]),
    port_command(P, binary:copy(<<$x>>, 512)),
    Bin = receive {P, {data, D}} -> D after 5000 -> <<>> end,
    Z = zlib:open(),
    ok = zlib:deflateInit(Z),
    _ZOut = zlib:deflate(Z, binary:copy(<<$a>>, 8192)),
    {ok, {Start, Unscanned, M}} = instrument:allocations(),
    {ok, {_, _, MPort}} = instrument:allocations(#{flags => [per_port]}),
    {ok, {_, _, MProc}} = instrument:allocations(#{flags => [per_process]}),
    SpawnTypes = lists:sort(maps:keys(maps:get(spawn, M, #{}))),
    ZlibTypes = lists:sort(maps:keys(maps:get(zlib, M, #{}))),
    CryptoTypes = lists:sort(maps:keys(maps:get(crypto, M, #{}))),
    Res = {
        Start,
        Unscanned =:= 0,
        maps:is_key(system, M),
        maps:is_key(spawn, M),
        maps:is_key(zlib, M),
        maps:is_key(crypto, M),
        SpawnTypes,
        ZlibTypes,
        CryptoTypes,
        maps:is_key(P, MPort),
        maps:is_key(self(), MProc)
    },
    _ = {C, B, Bin},
    port_close(P),
    zlib:close(Z),
    io:format("~p~n", [Res]),
    halt().

all_atags_origins() ->
    {ok, S} = gen_udp:open(0, [{inet_backend, inet}, {ip, {127,0,0,1}}, binary, {active, true}]),
    P = open_port({spawn_executable, "/bin/cat"}, [binary]),
    port_command(P, binary:copy(<<$x>>, 512)),
    Bin = receive {P, {data, D}} -> D after 5000 -> <<>> end,
    Z = zlib:open(),
    ok = zlib:deflateInit(Z),
    _ZOut = zlib:deflate(Z, binary:copy(<<$a>>, 8192)),
    {ok, {_, Unscanned, M}} = instrument:allocations(),
    {ok, {_, _, MPort}} = instrument:allocations(#{flags => [per_port]}),
    {ok, {_, _, MProc}} = instrument:allocations(#{flags => [per_process]}),
    Res = {
        Unscanned =:= 0,
        maps:is_key(system, M),
        maps:is_key(spawn, M),
        maps:is_key(udp_inet, M),
        maps:is_key(zlib, M),
        maps:is_key(P, MPort),
        maps:is_key(S, MPort),
        maps:is_key(self(), MProc)
    },
    _ = Bin,
    gen_udp:close(S),
    port_close(P),
    zlib:close(Z),
    io:format("~p~n", [Res]),
    halt().

allocate_bins() ->
    [binary:copy(<<$q>>, 256) || _ <- lists:seq(1, 8)].

code_atags_origins() ->
    Keep = allocate_bins(),
    {ok, {_, Unscanned1, MfaMap}} = instrument:allocations(#{flags => [per_mfa]}),
    {ok, {_, Unscanned2, ModMap}} = instrument:allocations(),
    Mfas = [K || K <- maps:keys(MfaMap), is_tuple(K), tuple_size(K) =:= 3],
    HasProbeMod = maps:is_key(instrument_atags_probe, ModMap),
    HasProbeMfa = lists:any(
        fun({M, _F, _A}) -> M =:= instrument_atags_probe end,
        Mfas
    ),
    Res = {
        Unscanned1 =:= 0,
        Unscanned2 =:= 0,
        length(Mfas) > 10,
        HasProbeMod,
        HasProbeMfa
    },
    _ = Keep,
    io:format("~p~n", [Res]),
    halt().

yielding_and_abort() ->
    %% Spawn enough processes holding distinct refc binaries (> BLOCKSCAN_REDUCTIONS in debug
    %% builds) so both carrier scanning and gather_ahist_finish yield across aux-work ticks.
    Parent = self(),
    Holders = [
        spawn(fun() ->
            Bins = [binary:copy(<<I>>, 128) || _ <- lists:seq(1, 3)],
            Parent ! {ready, self()},
            receive stop -> _ = Bins end
        end)
        || I <- lists:seq(1, 450)
    ],
    lists:foreach(fun(Pid) -> receive {ready, Pid} -> ok end end, Holders),
    %% Spawn concurrent scanners and kill half mid-scan to exercise gather_ahist_abort +
    %% scanner_queue handoff cleanly.
    KillTargets = [
        spawn(fun() ->
            _ = instrument:allocations(#{flags => [per_process]}),
            Parent ! {unexpected_finish, self()}
        end)
        || _ <- lists:seq(1, 8)
    ],
    lists:foreach(fun(Pid) -> exit(Pid, kill) end, KillTargets),
    {ok, {_, Unscanned, MProc}} = instrument:allocations(#{flags => [per_process]}),
    FoundHolders = length([Pid || Pid <- Holders, maps:is_key(Pid, MProc)]),
    lists:foreach(fun(Pid) -> Pid ! stop end, Holders),
    Res = {
        Unscanned =:= 0,
        FoundHolders =:= length(Holders)
    },
    io:format("~p~n", [Res]),
    halt().

make_pooled_bins() ->
    All = [binary:copy(<<I>>, 2048) || I <- lists:seq(1, 300)],
    [B || {I, B} <- lists:zip(lists:seq(1, length(All)), All), I rem 4 =:= 0].

hist_sum(H) ->
    lists:sum(tuple_to_list(H)).

verify_carrier_tuple({AllocType, InPool, TotalSize, UnscannedSize, Allocations, FreeHist}, Width, KnownAllocs) ->
    AllocCount = lists:sum([C || {_T, C, _S} <- Allocations]),
    FreeCount = hist_sum(FreeHist),
    AllocEntriesOk = lists:all(
        fun({T, C, S}) ->
            is_atom(T) andalso lists:member(T, KnownAllocs)
                andalso is_integer(C) andalso C > 0
                andalso is_integer(S) andalso S > 0 andalso S =< TotalSize
        end,
        Allocations
    ),
    FreeEntriesOk = lists:all(fun(N) -> is_integer(N) andalso N >= 0 end, tuple_to_list(FreeHist)),
    lists:member(AllocType, KnownAllocs)
        andalso is_boolean(InPool)
        andalso is_integer(TotalSize) andalso TotalSize > 0
        andalso is_integer(UnscannedSize) andalso UnscannedSize >= 0 andalso UnscannedSize < TotalSize
        andalso is_list(Allocations) andalso AllocEntriesOk
        andalso is_tuple(FreeHist) andalso tuple_size(FreeHist) =:= Width andalso FreeEntriesOk
        andalso (Width =< 1 orelse element(1, FreeHist) =:= 0)
        andalso (AllocCount + FreeCount) >= 1
        andalso FreeCount =< (AllocCount + 1).

carriers_shape_and_pool() ->
    KnownAllocs = erlang:system_info(alloc_util_allocators),
    Parent = self(),
    %% Create both pooled MBC carriers (25% utilization < 70% acul) and SBC carriers (> 64KB sbct).
    PoolHolder = spawn(fun() ->
        Keep = make_pooled_bins(),
        SbcBins = [binary:copy(<<I>>, 70000) || I <- lists:seq(1, 5)],
        erlang:garbage_collect(),
        Parent ! {pool_ready, self()},
        receive stop -> _ = {Keep, SbcBins} end
    end),
    receive {pool_ready, PoolHolder} -> ok end,
    timer:sleep(20),
    T = ets:new(carriers_probe_tab, [set]),
    ets:insert(T, [{K, binary:copy(<<K>>, 128)} || K <- lists:seq(1, 32)]),

    {ok, {Start0, AllCarriers}} = instrument:carriers(),
    AllValid = lists:all(fun(C) -> verify_carrier_tuple(C, 14, KnownAllocs) end, AllCarriers),
    FoundAllocs = lists:usort([A || {A, _, _, _, _, _} <- AllCarriers]),
    AllKnownPresent = lists:all(fun(A) -> lists:member(A, FoundAllocs) end, KnownAllocs),

    %% Per-scheduler carrier counts: ets_alloc instance 0 has mmbc0=0 (no initial carrier),
    %% while scheduler instances 1..N have carriers; eheap_alloc and binary_alloc have >= 1 on 0..N.
    {ok, {512, Ets0}} = instrument:carriers(#{allocator_types => [ets_alloc], scheduler_ids => [0]}),
    {ok, {512, Ets1}} = instrument:carriers(#{allocator_types => [ets_alloc], scheduler_ids => [1]}),
    {ok, {512, Ets2}} = instrument:carriers(#{allocator_types => [ets_alloc], scheduler_ids => [2]}),
    {ok, {512, Eheap0}} = instrument:carriers(#{allocator_types => [eheap_alloc], scheduler_ids => [0]}),
    {ok, {512, Eheap1}} = instrument:carriers(#{allocator_types => [eheap_alloc], scheduler_ids => [1]}),
    {ok, {512, Eheap2}} = instrument:carriers(#{allocator_types => [eheap_alloc], scheduler_ids => [2]}),

    {ok, {256, BinCarriers}} = instrument:carriers(#{
        allocator_types => [binary_alloc],
        histogram_start => 256,
        histogram_width => 8
    }),
    BinValid = lists:all(fun(C) -> verify_carrier_tuple(C, 8, KnownAllocs) end, BinCarriers),
    HasInPool = lists:any(
        fun({binary_alloc, InPool, _Sz, 0, Allocs, _H}) ->
            InPool =:= true andalso Allocs =/= []
        end,
        BinCarriers
    ),
    HasNotInPool = lists:any(fun({binary_alloc, InPool, _, _, _, _}) -> InPool =:= false end, BinCarriers),
    SbcCarriers = [
        C || {binary_alloc, false, Sz, 0, [{binary_alloc, 1, Sz}], {0,0,0,0,0,0,0,0}} = C <- BinCarriers,
             Sz >= 70000
    ],

    SysRes = instrument:carriers(#{allocator_types => [sys_alloc]}),
    TestRes = instrument:carriers(#{allocator_types => [test_alloc]}),
    BogusBadarg = case catch instrument:carriers(#{allocator_types => [bogus_alloc]}) of
        {'EXIT', {badarg, _}} -> true;
        _ -> false
    end,
    Ref0 = make_ref(),
    Count0 = erts_internal:gather_carrier_info({temp_alloc, 0, 0, 512, 0, Ref0}),
    Cs0 = receive {Ref0, L0} -> L0 end,
    EmptyHistOk = Count0 =:= 1 andalso Cs0 =/= []
        andalso lists:all(fun({temp_alloc, false, Sz, 0, _, H}) -> Sz > 0 andalso H =:= {} end, Cs0),

    ets:delete(T),
    PoolHolder ! stop,
    Res = {
        Start0,
        AllValid,
        AllKnownPresent,
        Ets0 =:= [],
        length(Ets1) >= 1,
        length(Ets2) >= 1,
        length(Eheap0) >= 1,
        length(Eheap1) >= 1,
        length(Eheap2) >= 1,
        BinValid,
        HasInPool,
        HasNotInPool,
        length(SbcCarriers) >= 5,
        SysRes,
        TestRes,
        BogusBadarg,
        EmptyHistOk
    },
    io:format("~p~n", [Res]),
    halt().

%% Blocks of binary_alloc on scheduler 1: by its statistics, as bytes of erlang:memory/1 and by a
%% scan of its carriers.
binary_blocks() ->
    [Mbcs] = [M || {instance, 1, I} <- erlang:system_info({allocator, binary_alloc}),
                   {mbcs, M} <- I],
    {blocks, Blocks} = lists:keyfind(blocks, 1, Mbcs),
    No = lists:sum([element(2, lists:keyfind(count, 1, Info)) || {_, Info} <- Blocks]),
    Bytes = erlang:memory(binary),
    {ok, {_, 0, Origins}} = instrument:allocations(#{
        allocator_types => [binary_alloc], scheduler_ids => [1]
    }),
    Scanned = lists:sum([
        lists:sum(tuple_to_list(H)) || T <- maps:values(Origins), H <- maps:values(T)
    ]),
    {No, Bytes, Scanned}.

binaries(N, Size) -> [binary:copy(<<I>>, Size) || I <- lists:seq(1, N)].

every_second([A, _ | T]) -> [A | every_second(T)];
every_second([]) -> [].

freed_blocks() ->
    %% A second round of a size takes the blocks the first one freed.
    _ = freed_blocks(100),
    ok = settled(binary_blocks(), 0),
    Steps = [freed_blocks(Size) || Size <- [100, 100, 1000, 1000, 4000]],
    io:format("~p~n", [Steps]),
    halt().

%% The processes of the boot free and allocate binaries of their own for a while.
settled(_, 5) -> ok;
settled(Blocks, Same) ->
    timer:sleep(20),
    [garbage_collect(P) || P <- processes()],
    case binary_blocks() of
        Blocks -> settled(Blocks, Same + 1);
        Other -> settled(Other, 0)
    end.

freed_blocks(Size) ->
    garbage_collect(),
    {No0, Bytes0, Scanned0} = binary_blocks(),
    Delta = fun({No, Bytes, Scanned}) ->
        %% The exact bytes depend on the holes the blocks were cut from.
        {No - No0, (Bytes - Bytes0) >= (No - No0) * Size, Scanned - Scanned0}
    end,
    All = binaries(60, Size),
    D1 = Delta(binary_blocks()),
    Half = every_second(All),
    garbage_collect(),
    D2 = Delta(binary_blocks()),
    More = binaries(15, Size),
    D3 = Delta(binary_blocks()),
    true = byte_size(iolist_to_binary([Half, More])) =:= 45 * Size,
    garbage_collect(),
    D4 = Delta(binary_blocks()),
    {D1, D2, D3, D4}.

carriers_yielding_and_abort() ->
    %% Generate > 500 SBC carriers (> debug BLOCKSCAN_REDUCTIONS=400) so both blockscan_sweep_sbcs
    %% and gather_cinfo_finish yield across aux-work ticks, and interleave concurrent aborts plus
    %% instrument:allocations() sharing ErtsAlcuBlockscanYieldData.
    Parent = self(),
    Holder = spawn(fun() ->
        Sbcs = [<<I, 0:(1 bsl 10)/unit:8>> || I <- lists:seq(1, 500)],
        Mbcs = [<<I, 0:64/unit:8>> || I <- lists:seq(1, 500)],
        Parent ! {ready, self()},
        receive stop -> _ = {Sbcs, Mbcs} end
    end),
    receive {ready, Holder} -> ok end,
    KillTargets = [
        spawn(fun() ->
            _ = instrument:carriers(#{allocator_types => [binary_alloc]}),
            _ = instrument:allocations(#{allocator_types => [binary_alloc]}),
            Parent ! {unexpected_finish, self()}
        end)
        || _ <- lists:seq(1, 8)
    ],
    lists:foreach(fun(Pid) -> exit(Pid, kill) end, KillTargets),
    {ok, {1024, BinCarriers}} = instrument:carriers(#{
        allocator_types => [binary_alloc],
        histogram_start => 1024,
        histogram_width => 4
    }),
    {ok, {512, Unscanned, Allocs}} = instrument:allocations(#{
        allocator_types => [binary_alloc],
        histogram_start => 512,
        histogram_width => 4
    }),
    KnownAllocs = erlang:system_info(alloc_util_allocators),
    Valid = lists:all(fun(C) -> verify_carrier_tuple(C, 4, KnownAllocs) end, BinCarriers),
    Holder ! stop,
    Res = {
        Valid,
        length(BinCarriers) >= 500,
        Unscanned =:= 0,
        maps:size(Allocs) >= 1
    },
    io:format("~p~n", [Res]),
    halt().
"#;

fn run_vm(program: &Path, dir: &Path, extra_args: &[&str], eval: &str) -> String {
    let mut cmd = Command::new(program);
    cmd.args(extra_args)
        .args(["-noshell", "-pa"])
        .arg(dir)
        .args(["-eval", eval])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn_reaped()
        .unwrap_or_else(|error| panic!("spawn {}: {error}", program.display()));
    let started = Instant::now();
    while child.try_wait().expect("wait").is_none() {
        if started.elapsed() > Duration::from_secs(120) {
            drop(child.kill());
            drop(child.wait_polled());
            panic!("{} did not finish", program.display());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let output = child.wait_with_output_polled().expect("output");
    assert!(
        output.status.success(),
        "{} failed ({:?}):\nstdout: {}\nstderr: {}",
        program.display(),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn run_differential(extra_args: &[&str], eval: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping instrument atags differential test");
        return;
    };
    let module = reference
        .compile_named("instrument_atags_probe", MODULE, &[])
        .expect("compile instrument_atags_probe");
    drop(reference);
    let unique = format!(
        "arinsal-atags-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    );
    let dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&dir).expect("temp dir");
    std::fs::write(dir.join("instrument_atags_probe.beam"), &module).expect("write beam");

    let expected = run_vm(Path::new("erl"), &dir, extra_args, eval);
    let arinsal = crate::common::arinsal_binary()
        .expect("arinsal binary not found; run `cargo build -p arinsal_erl_main`");
    let actual = run_vm(&arinsal, &dir, extra_args, eval);
    drop(std::fs::remove_dir_all(&dir));

    assert_eq!(actual, expected, "args={extra_args:?} eval={eval}");
}

#[test]
fn instrument_allocations_default_port_and_nif_origins_match_erl() {
    run_differential(&[], "instrument_atags_probe:default_origins().");
}

#[test]
fn instrument_allocations_muatags_true_imm_drv_port_nif_match_erl() {
    run_differential(
        &["+Muatags", "true"],
        "instrument_atags_probe:all_atags_origins().",
    );
}

#[test]
fn instrument_allocations_muatags_code_mfa_origins_match_erl() {
    run_differential(
        &["+Muatags", "code"],
        "instrument_atags_probe:code_atags_origins().",
    );
}

#[test]
fn instrument_allocations_yielding_multi_carrier_and_abort_match_erl() {
    run_differential(&[], "instrument_atags_probe:yielding_and_abort().");
}

#[test]
fn instrument_carriers_muatags_true_shape_pool_and_per_scheduler_match_erl() {
    run_differential(
        &[
            "+S", "2:2", "+Muatags", "true", "+MBacul", "70", "+MBsmbcs", "64", "+MBlmbcs", "64",
            "+MBmmbcs", "64", "+MBsbct", "64",
        ],
        "instrument_atags_probe:carriers_shape_and_pool().",
    );
}

#[test]
fn instrument_carriers_yielding_and_abort_match_erl() {
    run_differential(
        &[
            "+S", "2:2", "+Muatags", "true", "+MBsbct", "1", "+Muacul", "70",
        ],
        "instrument_atags_probe:carriers_yielding_and_abort().",
    );
}

/// Freed blocks a scheduler keeps for reuse are free in every report (docs/runtime/block-cache.md).
#[test]
fn freed_blocks_are_free_in_statistics_and_scans_match_erl() {
    run_differential(&["+S", "1:1"], "instrument_atags_probe:freed_blocks().");
}
