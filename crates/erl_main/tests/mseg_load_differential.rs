//! A node under a load of large blocks, beside OTP 29.1.1: heaps collected on schedulers and on
//! dirty schedulers, binaries and ETS tables of up to some MB, while schedulers go offline and
//! come back. What the processes compute, the sums of `erlang:memory/0` and of `mseg_alloc`, and
//! that the node gives its free segments back.

use similar_asserts::assert_eq;
use std::process::{Command, Output};

/// `Load(N)`: `N` processes that hold large blocks of each kind, check them and return a hash of
/// what they read. `Sums()`: the counters of the segments and those of the
/// carriers, in use and in the pool, which describe the same memory.
const LOAD: &str = r#"
    Heap = fun(I) ->
        L = lists:seq(I, I + 20000 + (I * 7919) rem 200000),
        erlang:garbage_collect(),
        {length(L), lists:sum(L)}
    end,
    Binary = fun(I) ->
        B = binary:copy(<<I:32>>, 100000 + (I * 104729) rem 1000000),
        Longer = lists:foldl(fun(J, A) -> <<A/binary, J:64, B:20000/binary>> end, B,
                             lists:seq(1, 20)),
        {byte_size(Longer), erlang:crc32(Longer)}
    end,
    Table = fun(I) ->
        T = ets:new(t, [lists:nth(I rem 2 + 1, [set, ordered_set])]),
        [ets:insert(T, [{I + K * 100 + J, <<K:800>>} || J <- lists:seq(1, 100)])
         || K <- lists:seq(1, 60)],
        Sum = ets:foldl(fun({K, <<V:800>>}, A) -> A + K * V end, 0, T),
        [ets:insert(T, {{large, J}, lists:seq(J, J + 40000)}) || J <- lists:seq(1, 5)],
        Large = [lists:sum(ets:lookup_element(T, {large, J}, 2)) || J <- lists:seq(1, 5)],
        {ets:info(T, size), Sum, Large}
    end,
    Work = fun(P) ->
        lists:foldl(fun(R, A) ->
            I = P * 1000 + R,
            erlang:phash2({A, (lists:nth((P + R) rem 3 + 1, [Heap, Binary, Table]))(I)})
        end, 0, lists:seq(1, 9))
    end,
    Load = fun(N) ->
        Ps = [spawn_monitor(fun() -> exit({hash, Work(P)}) end) || P <- lists:seq(1, N)],
        fun() ->
            [receive {'DOWN', M, process, P, {hash, H}} -> H;
                     {'DOWN', M, process, P, Other} -> Other end || {P, M} <- Ps]
        end
    end,
    Segments = fun() ->
        S = erlang:system_info(schedulers),
        [begin
             {memkind, K} = lists:keyfind(memkind, 1, L),
             {status, St} = lists:keyfind(status, 1, K),
             {_, Size, _, _} = lists:keyfind(segments_size, 1, St),
             {_, N} = lists:keyfind(cached_segments, 1, St),
             {case Ix =< S of true -> normal; false -> dirty end, Size, N}
         end || {instance, Ix, L} <- erlang:system_info({allocator, mseg_alloc})]
    end,
    Cached = fun(Kind) -> lists:sum([N || {K, _, N} <- Segments(), K =:= Kind]) end,
    Sums = fun() ->
        InUse = lists:sum([Z || {_, Z, _} <- Segments()]),
        As = erlang:system_info(alloc_util_allocators) -- [literal_alloc, exec_alloc],
        Carriers = [element(2, C) || {_, Is} <- erlang:system_info({allocator, As}), is_list(Is),
                    {instance, _, L} <- Is, {Kind, Q} <- L, is_list(Q),
                    C <- Q, element(1, C) =:= mseg_alloc_carriers_size orelse
                            Kind =:= mbcs_pool andalso element(1, C) =:= carriers_size],
        [{default_mmap, D} | _] = erlang:system_info({allocator, erts_mmap}),
        Mapped = lists:sum([U || {_, P} <- D, {sizes, Z} <- P, {used, U} <- Z]),
        {InUse, lists:sum(Carriers), Mapped - InUse}
    end,
    Memory = fun() ->
        M = maps:from_list(erlang:memory()),
        #{total := T, processes := P, processes_used := Pu, system := S, atom := A,
          atom_used := Au, binary := B, code := C, ets := E} = M,
        [T =:= P + S, Pu =< P, Au =< A, A + B + C + E =< S]
    end,
"#;

/// Runs the load twice while schedulers go offline and come back. After each time Arinsal is
/// watched until no segment is cached and its counters agree: the test ends when that is so, or
/// the runtime is stopped after its time. (OTP unmaps one segment a second, and its count of the
/// bytes mapped by the system is not exact after such a load: `ERTS_MMAP_SIZE_OS_INC` in
/// erl_mmap.c adds to it without a lock.) What reads all counters makes large terms, which need
/// segments: it has a heap of its own that is large enough from the start.
const RUN: &str = r#"
    Online = fun Online(Pid) ->
        [erlang:system_flag(schedulers_online, N) || N <- [1, 3, 2, 4]],
        [erlang:system_flag(dirty_cpu_schedulers_online, N) || N <- [1, 4]],
        receive stop -> Pid ! stopped after 0 -> Online(Pid) end
    end,
    AtRest = fun AtRest(Others) ->
        case Cached(normal) of
            0 ->
                {_, M} = spawn_opt(fun() -> exit(Sums()) end,
                                   [monitor, {min_heap_size, 4000000}]),
                receive
                    {'DOWN', M, _, _, {U, U, O}} when Others =:= any; O =:= Others -> O;
                    {'DOWN', M, _, _, {_, _, _}} -> AtRest(Others)
                end;
            _ -> receive after 1000 -> AtRest(Others) end
        end
    end,
    Self = self(),
    Once = fun(Others) ->
        Wait = Load(12),
        Toggle = spawn(fun() -> Online(Self) end),
        Hashes = Wait(),
        Toggle ! stop,
        receive stopped -> ok end,
        erlang:garbage_collect(),
        {Hashes, Memory(), case OTP of true -> any; false -> AtRest(Others) end}
    end,
    {H1, M1, O} = Once(any),
    {H2, M2, _} = Once(O),
    io:format("~p~n~p~n~p ~p~ndirty ~p", [H1, H2, M1, M2, Cached(dirty)]),
    halt().
"#;

fn run(runtime: &str, flags: &[&str], program: &str, dump: &str) -> Output {
    let mut command: Command = if runtime == "erl" {
        arinsal_difftest::reference::erl().expect("reference OTP emulator")
    } else {
        // A limit for a node that hangs. One that works needs 11 s on an idle machine and 131 s
        // beside 32 busy loops on 8 CPUs, most of it for its caches to empty.
        let mut command = arinsal_difftest::child::timeout();
        command.arg("280").arg(env!("CARGO_BIN_EXE_arinsal"));
        command
    };
    command
        .arg("-noshell")
        .args(["+S", "4", "+SDcpu", "4"])
        .args(flags)
        .args([
            "-eval",
            &format!("OTP = {},{LOAD}{program}", runtime == "erl"),
        ])
        .env("ERL_AFLAGS", "")
        .env("ERL_FLAGS", "")
        .env("ERL_ZFLAGS", "")
        .env("ERL_OTP29_FLAGS", "")
        .env("ERL_CRASH_DUMP", dump)
        .output()
        .expect("run the node")
}

fn stdout(runtime: &str, flags: &[&str], program: &str) -> String {
    let output = run(runtime, flags, program, "/dev/null");
    assert!(
        output.status.success(),
        "{runtime} {flags:?} exited {:?}: {}{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8 output")
}

fn compare(flags: &[&str]) {
    let node = |runtime| {
        let output = stdout(runtime, flags, RUN);
        let (results, dirty) = output.split_once("dirty ").expect("the line at rest");
        (results.to_owned(), dirty.to_owned())
    };
    let ((results, dirty), (reference, _)) = (node("arinsal"), node("erl"));
    assert_eq!(results, reference, "flags {flags:?}");
    // OTP never empties the caches of dirty instances.
    assert_eq!(dirty, "0", "segments in the caches of dirty instances");
}

#[test]
fn a_load_of_large_blocks_computes_as_otp_and_leaves_no_free_segment() {
    compare(&[]);
}

#[test]
fn a_load_of_large_blocks_with_instances_for_dirty_schedulers() {
    compare(&["+Mdai", "max"]);
}

#[test]
fn a_load_of_large_blocks_with_a_cache_of_one_segment() {
    compare(&["+MMmcs", "1", "+Mdai", "2"]);
}

/// A super carrier that the load does not fit in, so segments of both areas and of the system lie
/// in the caches.
#[test]
fn a_load_of_large_blocks_with_a_super_carrier() {
    compare(&["+MMscs", "64", "+MMsco", "false", "+MMmcs", "30"]);
}

/// Programs are started and a crash dump is written while other threads hold and release the locks
/// of the segment instances all the time.
const PORTS_AND_DUMP: &str = r#"
    Wait = Load(12),
    Hammer = fun Hammer(I) -> Heap(I), Hammer(I rem 1000 + 1) end,
    [spawn(fun() -> Hammer(I * 50) end) || I <- lists:seq(1, 8)],
    Echo = fun(N) ->
        Text = integer_to_list(N),
        P = open_port({spawn_executable, "/bin/echo"},
                      [{args, [Text]}, {line, 100}, exit_status]),
        receive {P, {data, {eol, Text}}} -> ok end,
        receive {P, {exit_status, S}} -> S end
    end,
    Statuses = [Echo(N) || N <- lists:seq(1, 60)],
    io:format("~p~n~p", [Statuses, Wait()]),
    erlang:halt("dump under load").
"#;

/// What a dump says of the allocators: the names of its sections, and those of the counters of
/// `mseg_alloc` in each.
fn allocator_sections(dump: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_mseg = false;
    for line in dump.lines() {
        if let Some(section) = line.strip_prefix('=') {
            in_mseg = section.starts_with("allocator:mseg_alloc");
            if section.starts_with("allocator:") {
                names.push(section.to_owned());
            }
        } else if in_mseg {
            names.push(line.split(':').next().unwrap_or(line).to_owned());
        }
    }
    names
}

#[test]
fn programs_start_and_a_crash_dump_is_complete_under_a_load_of_large_blocks() {
    let node = |runtime: &str| {
        let file = std::env::temp_dir().join(format!("mseg_{}_{runtime}.dump", std::process::id()));
        let output = run(
            runtime,
            &["+Mdai", "2"],
            PORTS_AND_DUMP,
            file.to_str().unwrap(),
        );
        // The file goes before anything can fail.
        let dump = std::fs::read(&file);
        let removed = std::fs::remove_file(&file);
        assert_eq!(output.status.code(), Some(1), "{runtime}");
        removed.expect("the crash dump");
        let dump = String::from_utf8_lossy(&dump.expect("the crash dump")).into_owned();
        assert!(dump.contains("Slogan: dump under load"), "{runtime}");
        assert!(dump.ends_with("=end\n"), "{runtime}: the dump is cut off");
        let results = String::from_utf8(output.stdout).expect("UTF-8 output");
        (results, allocator_sections(&dump))
    };
    let (results, sections) = node("arinsal");
    assert!(
        sections
            .iter()
            .any(|name| name.starts_with("allocator:mseg_alloc"))
    );
    assert_eq!((results, sections), node("erl"));
}
