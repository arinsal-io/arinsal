//! Differential tests vs erl 29.1.1 for loaded-driver `erts_port_output` (`outputv` and flat
//! `output`): single scan, single copy of small bytes into one `cbin`, refc binary retention,
//! `SMALL_WRITE_VEC` / `ERL_SMALL_IO_BIN_LIMIT` packing, unaligned bitstrings, writable binaries,
//! deeply nested lists, bad iodata, busy/nosuspend, and forced scheduling (`+n a`).

use arinsal_difftest::child::CommandExt as _;
use arinsal_difftest::{CallOptions, CallResult, RefErl, pretty};
use arinsal_etf::OwnedTerm;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::common;

const ERL_SOURCE: &str = r#"
-module(port_outputv_diff).
-export([run/1]).

run(Dir) ->
    ok = erl_ddll:load_driver(Dir, outputv_drv),
    ok = erl_ddll:load_driver(Dir, output_flat_drv),
    PV = open_port({spawn_driver, outputv_drv}, [binary]),
    PF = open_port({spawn_driver, output_flat_drv}, [binary]),

    Big = binary:copy(<<1, 2, 3, 4, 5, 6, 7>>, 150),          %% 1050 B refc (>= 256)
    Sub = binary:part(Big, 13, 500),                           %% 500 B aligned sub of refc
    SmallRefc = binary:copy(<<$S>>, 100),                      %% 100 B refc (< 256)
    HugeRefc = binary:copy(<<$H>>, 300),                       %% 300 B refc (>= 256)
    <<_:3, UnalignedSmall:20/binary, _:5>> =
        <<0:3, (binary:copy(<<$U>>, 20))/binary, 0:5>>,
    <<_:5, UnalignedRefc:120/binary, _:3>> =
        <<0:5, (binary:copy(<<$R>>, 120))/binary, 0:3>>,
    Writable = build_writable(<<>>, 200),

    Empty = [vcheck(PV, D) || D <- [<<>>, [], [<<>>], [[], [<<>>]]]],
    Single = [vcheck(PV, D) || D <- [<<"hello">>, Big, Sub, SmallRefc]],
    MixedUnpacked = vcheck(PV, [<<"ab">>, "cd", Big, [10, 20, <<"ef">>], SmallRefc, [[30] | Sub]]),
    SharedRefc = vcheck(PV, [Big, <<"mid">>, Big]),
    %% >= 16 segments (SMALL_WRITE_VEC): SmallRefc (< 256) packs into cbin, HugeRefc stays refc.
    PackedInput = [[SmallRefc, $x] || _ <- lists:seq(1, 10)] ++ [HugeRefc, <<"end">>, Sub],
    Packed = vcheck(PV, PackedInput),
    %% More than SMALL_WRITE_VEC large refc binaries (> 16 entries even after packing -> TMP path).
    LargeVecInput = lists:duplicate(20, HugeRefc) ++ [<<"tail">>],
    LargeVec = vcheck(PV, LargeVecInput),
    ReceiveTrace = trace_outputv(PV, [[], Sub, LargeVecInput]),
    Unaligned = [vcheck(PV, UnalignedSmall),
                 vcheck(PV, UnalignedRefc),
                 vcheck(PV, [<<"p">>, UnalignedRefc, Big, UnalignedSmall])],
    WritableRes = vcheck(PV, [<<"w:">>, Writable, <<"!">>]),
    Deep = vcheck(PV, lists:foldl(fun(I, Acc) -> [I rem 256, Acc] end, Big, lists:seq(1, 2500))),

    %% Retain across GC via driver_enqv.
    RetainRes = test_retain_across_gc(PV),

    %% Busy port: nosuspend returns false, blocking command resumes after unbusy.
    BusyRes = test_busy(PV, Big),

    %% Bad iodata on outputv driver.
    BadVec = [bad_cmd(outputv_drv, D)
              || D <- [65, <<1:3>>, <<Big/binary, 1:3>>, [1 | 2], [256], [bad_atom]]],

    %% Flat output driver: small (<= 1024 stack single-pass), boundary, large (> 1024), bad.
    FlatSmall = fcheck(PF, [<<"abc">>, [$d, $e], <<"f">>]),
    Flat1024 = fcheck(PF, [binary:copy(<<$A>>, 1000), lists:duplicate(24, $B)]),
    Flat1025 = fcheck(PF, [binary:copy(<<$A>>, 1000), lists:duplicate(25, $B)]),
    FlatLarge = fcheck(PF, [<<"hdr">>, Big, UnalignedRefc, [SmallRefc | Sub], lists:duplicate(3000, $Z)]),
    BadFlat = [bad_cmd(output_flat_drv, D)
               || D <- [65, <<1:3>>, <<Big/binary, 1:3>>, [1 | 2], [256]]],

    true = port_close(PV),
    true = port_close(PF),
    #{empty => Empty,
      single => Single,
      mixed_unpacked => MixedUnpacked,
      shared_refc => SharedRefc,
      packed => Packed,
      large_vec => LargeVec,
      receive_trace => ReceiveTrace,
      unaligned => Unaligned,
      writable => WritableRes,
      deep => Deep,
      retain => RetainRes,
      busy => BusyRes,
      bad_vec => BadVec,
      flat => [FlatSmall, Flat1024, Flat1025, FlatLarge],
      bad_flat => BadFlat}.

build_writable(Acc, 0) -> Acc;
build_writable(Acc, N) -> build_writable(<<Acc/binary, (N rem 256)>>, N - 1).

vcheck(P, Data) ->
    true = port_command(P, Data),
    Meta = receive {P, {data, M}} -> M after 5000 -> timeout_meta end,
    Payload = receive {P, {data, B}} -> B after 5000 -> timeout_payload end,
    Expected = iolist_to_binary(Data),
    {Meta, Payload =:= Expected, byte_size(Payload)}.

trace_outputv(P, Inputs) ->
    1 = erlang:trace(P, true, ['receive']),
    Self = self(),
    Results = [begin
        Output = vcheck(P, Data),
        receive
            {trace, P, 'receive', {Self, {command, Bins}}} ->
                {Output, iolist_to_binary(Bins) =:= iolist_to_binary(Data),
                 [{byte_size(B), binary:referenced_byte_size(B)} || B <- Bins]}
        after 5000 ->
            exit(missing_outputv_receive_trace)
        end
    end || Data <- Inputs],
    1 = erlang:trace(P, false, ['receive']),
    Results.

fcheck(P, Data) ->
    true = port_command(P, Data),
    Payload = receive {P, {data, B}} -> B after 5000 -> timeout_flat end,
    Expected = iolist_to_binary(Data),
    {Payload =:= Expected, byte_size(Payload), erlang:md5(Payload) =:= erlang:md5(Expected)}.

bad_cmd(Drv, Data) ->
    P = open_port({spawn_driver, Drv}, [binary]),
    Res = try port_command(P, Data) of
              V -> {ok, V}
          catch
              error:Reason -> {error, Reason}
          end,
    true = port_close(P),
    Res.

test_retain_across_gc(P) ->
    "retain" = port_control(P, 1, []),
    {ExpectedMd5, ExpectedSize, EnqMsg} = send_and_drop(P),
    garbage_collect(),
    %% Trigger another GC in a fresh process too.
    Got = port_control(P, 3, []),
    "0" = port_control(P, 6, []),
    "inspect" = port_control(P, 2, []),
    {EnqMsg, byte_size(Got) =:= ExpectedSize, erlang:md5(Got) =:= ExpectedMd5}.

send_and_drop(P) ->
    Fresh = list_to_binary([(I * 13 + 7) rem 256 || I <- lists:seq(1, 4096)]),
    Sub = binary:part(Fresh, 100, 2000),
    Input = [<<"prefix-">>, Fresh, <<"-mid-">>, Sub, <<"-end">>],
    Expected = iolist_to_binary(Input),
    true = port_command(P, Input),
    EnqMsg = receive {P, {data, M}} -> M after 5000 -> timeout_enq end,
    {erlang:md5(Expected), byte_size(Expected), EnqMsg}.

test_busy(P, Big) ->
    "busy" = port_control(P, 4, []),
    NoSusp = port_command(P, [<<"ns">>, Big], [nosuspend]),
    Self = self(),
    Waiter = spawn_link(fun() ->
        R = port_command(P, [<<"queued">>, Big]),
        Self ! {waiter_done, R}
    end),
    timer:sleep(30),
    StillBlocked = receive {waiter_done, _} -> false after 0 -> true end,
    "unbusy" = port_control(P, 5, []),
    WaiterRes = receive {waiter_done, R} -> R after 5000 -> timeout_waiter end,
    Meta = receive {P, {data, M}} -> M after 5000 -> timeout_meta end,
    Payload = receive {P, {data, B}} -> B after 5000 -> timeout_payload end,
    _ = Waiter,
    {NoSusp, StillBlocked, WaiterRes, Meta, Payload =:= iolist_to_binary([<<"queued">>, Big])}.
"#;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../drv/tests/fixtures")
}

fn otp_include() -> PathBuf {
    let output = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~s/usr/include\",[code:root_dir()]),halt().",
        ])
        .output_polled()
        .expect("erl on PATH");
    assert!(output.status.success());
    PathBuf::from(String::from_utf8(output.stdout).unwrap())
}

fn compile_driver(dir: &Path, name: &str, defines: &[&str]) {
    let status = Command::new("cc")
        .args([
            "-shared",
            "-fPIC",
            #[cfg(target_os = "macos")]
            "-undefined",
            #[cfg(target_os = "macos")]
            "dynamic_lookup",
            "-I",
        ])
        .arg(otp_include())
        .args(defines)
        .arg(fixtures().join("outputv_drv.c"))
        .arg("-o")
        .arg(dir.join(format!("{name}.so")))
        .status_polled()
        .expect("cc");
    assert!(status.success(), "compile {name}.so");
}

fn run_mode(tag: &str, erl_args: &[&str]) {
    let dir =
        std::env::temp_dir().join(format!("arinsal-port-outputv-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    compile_driver(&dir, "outputv_drv", &["-DOUTPUTV_MODE"]);
    compile_driver(&dir, "output_flat_drv", &[]);

    let erl = RefErl::start_with_erl_args(erl_args).expect("erl reference node");
    let beam = erl
        .compile_named("port_outputv_diff", ERL_SOURCE, &[])
        .unwrap_or_else(|e| panic!("compile port_outputv_diff: {e}"));
    std::fs::write(dir.join("port_outputv_diff.beam"), &beam).unwrap();
    erl.load("port_outputv_diff", &beam).unwrap();

    let dir_str = dir.to_str().unwrap();
    let dir_arg = OwnedTerm::list(dir_str.bytes().map(|b| OwnedTerm::Int(b.into())).collect());
    let options = CallOptions {
        timeout_ms: Some(30_000),
        ..CallOptions::default()
    };
    let expected = match erl
        .call_opts("port_outputv_diff", "run", &[dir_arg], &options)
        .result
    {
        CallResult::Ok(term) => term,
        other => panic!("port_outputv_diff:run ({tag}) on erl: {other:?}"),
    };
    drop(erl);

    let expr = format!("port_outputv_diff:run({dir_str:?})");
    let actual = common::peer_eval_dir(erl_args, &dir, &expr);
    let _ = std::fs::remove_dir_all(&dir);

    let sort_map = |term: &OwnedTerm| match term {
        OwnedTerm::Map(entries) => {
            let mut entries = entries.clone();
            entries.sort_by(|a, b| arinsal_etf::erl_cmp(&a.0, &b.0));
            OwnedTerm::Map(entries)
        }
        other => other.clone(),
    };
    let (actual, expected) = (sort_map(&actual), sort_map(&expected));
    if actual != expected {
        if let (OwnedTerm::Map(a), OwnedTerm::Map(e)) = (&actual, &expected) {
            let mut diffs = Vec::new();
            for (k, v) in e {
                let other = a.iter().find(|(ak, _)| ak == k).map(|(_, av)| av);
                if other != Some(v) {
                    diffs.push(format!(
                        "{}:\n  erl      {}\n  arinsal  {}",
                        pretty(k),
                        pretty(v),
                        other.map_or("<missing>".into(), pretty)
                    ));
                }
            }
            panic!("port_outputv_diff ({tag}) differs:\n{}", diffs.join("\n"));
        }
        panic!(
            "port_outputv_diff ({tag}) differs:\n  erl      {}\n  arinsal  {}",
            pretty(&expected),
            pretty(&actual)
        );
    }
}

#[test]
fn loaded_driver_outputv_immediate_matches_erts() {
    if !common::isolate_dyld_environment("loaded_driver_outputv_immediate_matches_erts") {
        return;
    }
    run_mode("imm", &[]);
}

#[test]
fn loaded_driver_outputv_scheduled_matches_erts() {
    if !common::isolate_dyld_environment("loaded_driver_outputv_scheduled_matches_erts") {
        return;
    }
    run_mode("sched", &["+n", "a"]);
}
