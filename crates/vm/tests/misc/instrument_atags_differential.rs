//! Differential tests for allocation origin tags (`+M*atags`, `instrument:allocations/0,1`)
//! against reference `erl` 29.1.1.
//!
//! Port of erts/emulator/beam/erl_alloc_util.c (`set_alloc_tag`, `erts_alcu_gather_alloc_histograms`),
//! erl_port_task.c (`erts_port_task_execute` `current_port`), io.c (`try_imm_drv_call`
//! `current_port`), and erl_nif.c / jit/beam_jit_common.cpp (`current_nif`).

use arinsal_difftest::RefErl;
use arinsal_difftest::child::ChildExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MODULE: &str = r#"
-module(instrument_atags_probe).
-export([default_origins/0, all_atags_origins/0, code_atags_origins/0, yielding_and_abort/0]).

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
        .spawn()
        .unwrap_or_else(|error| panic!("spawn {}: {error}", program.display()));
    let started = Instant::now();
    while child.try_wait().expect("wait").is_none() {
        if started.elapsed() > Duration::from_secs(120) {
            let _ = child.kill();
            let _ = child.wait_polled();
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
    let _ = std::fs::remove_dir_all(&dir);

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
