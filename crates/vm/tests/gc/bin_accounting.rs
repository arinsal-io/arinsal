//! Scheduler-path differential checks for global refcounted binary memory.

use crate::common::Vm;
use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::{EncodeOptions, decode, encode};

const SOURCE: &str = r#"
-module(bin_accounting_diff).
-export([run/0, badarg/0, table_id/0]).

table_id() ->
    _ = erts_debug:set_internal_state(available_internal_state, true),
    _ = erlang:memory(binary),
    _ = erlang:garbage_collect(),
    _ = erts_debug:set_internal_state(wait, deallocations),
    Before = erlang:memory(binary),
    Tid = ets:new(bin_accounting_tid, [set]),
    AfterNew = erlang:memory(binary),
    true = ets:delete(Tid),
    _ = erlang:garbage_collect(),
    _ = erts_debug:set_internal_state(wait, deallocations),
    AfterDelete = erlang:memory(binary),
    {AfterNew - Before, AfterDelete - Before}.

run() ->
    Before = erlang:memory(binary),
    TotalBefore = erlang:memory(total),
    _ = ets:new(bin_accounting, [named_table, public, set]),
    {Allocated, TotalAllocated, EtsRetained, PersistentRetained} = retain(Before, TotalBefore),
    _ = erlang:garbage_collect(),
    AfterProcessGc = erlang:memory(binary),
    _ = ets:delete(bin_accounting),
    _ = persistent_term:erase({bin_accounting, key}),
    _ = erlang:garbage_collect(),
    AfterOwnersRemoved = erlang:memory(binary),
    {Allocated > Before, TotalAllocated > TotalBefore,
     EtsRetained >= Allocated, PersistentRetained >= EtsRetained,
     AfterProcessGc >= Allocated, AfterOwnersRemoved < AfterProcessGc}.

retain(Before, TotalBefore) ->
    Bin = binary:copy(<<1>>, 200000),
    Allocated = erlang:memory(binary),
    TotalAllocated = erlang:memory(total),
    _ = ets:insert(bin_accounting, {key, Bin}),
    EtsRetained = erlang:memory(binary),
    _ = persistent_term:put({bin_accounting, key}, Bin),
    PersistentRetained = erlang:memory(binary),
    {Allocated, TotalAllocated, EtsRetained, PersistentRetained}.

badarg() -> try erlang:memory(not_a_category) catch error:badarg -> badarg end.
"#;

fn call(vm: &mut Vm, function: &str) -> CallResult {
    let actual = vm
        .eval_scheduled("bin_accounting_diff", function, &[], 2)
        .unwrap();
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    CallResult::Ok(canonical)
}

#[test]
fn binary_memory_lifetime_matches_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping binary memory differential test");
        return;
    };
    let beam = reference
        .compile_named("bin_accounting_diff", SOURCE, &[])
        .unwrap();
    reference.load("bin_accounting_diff", &beam).unwrap();
    let expected = reference.call("bin_accounting_diff", "run", &[]);
    let expected_error = reference.call("bin_accounting_diff", "badarg", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);

    similar_asserts::assert_eq!(expected, call(&mut vm, "run"));
    similar_asserts::assert_eq!(expected_error, call(&mut vm, "badarg"));
}

#[test]
fn ets_table_id_binary_memory_matches_erts() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping ETS table ID binary memory differential test");
        return;
    };
    let beam = reference
        .compile_named("bin_accounting_diff", SOURCE, &[])
        .unwrap();
    reference.load("bin_accounting_diff", &beam).unwrap();
    let expected = reference.call("bin_accounting_diff", "table_id", &[]);
    let actual = crate::common::peer_eval(&[], &[&beam], "bin_accounting_diff:table_id()");

    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

/// Loads a beam file already held by the caller and returns the exact `memory(binary)` delta
/// (literal binary plus the prepared `LoaderState` magic binary). The file is read before the
/// first reading, so the beam binary itself is counted on both sides; deallocations are awaited
/// as in `table_id/0`. Enabling the internal state logs a warning that logger formats
/// asynchronously (loading modules whose file binaries come and go in `memory(binary)`), also on
/// erts, so the primary level is raised before it is enabled. Every process is collected first:
/// the ones that loaded code during the boot still hold prepared code, and a collection of
/// theirs between the readings would release it.
const LITERAL_PROBE_SOURCE: &str = r#"
-module(bin_accounting_literal_probe).
-export([run/1]).

run(Path) ->
    File = binary_to_list(Path),
    ok = logger:set_primary_config(level, error),
    _ = erts_debug:set_internal_state(available_internal_state, true),
    {ok, Beam} = file:read_file(File),
    _ = [erlang:garbage_collect(P) || P <- processes()],
    _ = erts_debug:set_internal_state(wait, deallocations),
    Before = erlang:memory(binary),
    {module, bin_accounting_literal} = code:load_binary(bin_accounting_literal, File, Beam),
    _ = erts_debug:set_internal_state(wait, deallocations),
    After = erlang:memory(binary),
    After - Before.
"#;

#[test]
fn module_literal_binary_memory_matches_erts() {
    // erl_alloc_util.c (mbc_alloc_finalize) charges the whole block when its
    // remainder is too small to split. Single-block carriers charge just the
    // aligned binary block, giving the literal and LoaderState an exact delta.
    const FLAGS: &[&str] = &["+MBsbct", "0"];
    let Ok(reference) = RefErl::start_with_erl_args(FLAGS) else {
        eprintln!("erl unavailable; skipping module literal binary differential test");
        return;
    };
    // A string-literal binary: the compiler keeps it in the module's literal chunk. A
    // `<<16#5a:1600000>>` expression is built at run time by `bs_create_bin`, so loading that
    // module allocates no binary and memory(binary) only moves with unrelated frees.
    let source = format!(
        "-module(bin_accounting_literal).\n-export([value/0]).\nvalue() -> {{literal, <<\"{}\">>}}.\n",
        "Z".repeat(200_000)
    );
    let literal = reference
        .compile_named("bin_accounting_literal", &source, &[])
        .unwrap();
    let probe = reference
        .compile_named("bin_accounting_literal_probe", LITERAL_PROBE_SOURCE, &[])
        .unwrap();
    reference
        .load("bin_accounting_literal_probe", &probe)
        .unwrap();
    let dir = arinsal_difftest::ScratchDir::new("bin-accounting-literal");
    let file = dir.path().join("bin_accounting_literal.beam");
    std::fs::write(&file, &literal).unwrap();
    let file_term = arinsal_etf::OwnedTerm::Binary(file.to_str().unwrap().as_bytes().to_vec());
    let expected = reference.call("bin_accounting_literal_probe", "run", &[file_term]);
    let actual = crate::common::peer_eval(
        FLAGS,
        &[&probe],
        &format!(
            "bin_accounting_literal_probe:run(<<\"{}\">>)",
            file.to_str().unwrap()
        ),
    );
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual));
}

const CROSS_SCHEDULER_SOURCE: &str = r#"
-module(bin_accounting_cross).
-export([run/0]).

%% Enabling the internal state logs a warning. Formatting it loads modules, whose file
%% binaries come and go in memory(binary) while this measures, so the warning is filtered.
run() ->
    ok = logger:set_primary_config(level, error),
    _ = erts_debug:set_internal_state(available_internal_state, true),
    _ = erts_debug:set_internal_state(wait, deallocations),
    Base = erlang:memory(binary),
    Self = self(),
    Consumer = spawn_opt(fun() ->
                                 receive {bin, Bin} -> Self ! {held, byte_size(Bin)} end,
                                 receive stop -> ok end
                         end, [{scheduler, 2}]),
    Producer = spawn_opt(fun() ->
                                 Bin = binary:copy(<<1>>, 400000),
                                 Consumer ! {bin, Bin},
                                 Self ! produced
                         end, [{scheduler, 1}]),
    receive produced -> ok end,
    receive {held, Size} -> ok end,
    Allocated = erlang:memory(binary),
    MRef = erlang:monitor(process, Consumer),
    Consumer ! stop,
    receive {'DOWN', MRef, process, Consumer, _} -> ok end,
    _ = Producer,
    _ = erts_debug:set_internal_state(wait, deallocations),
    After = erlang:memory(binary),
    {Size, Allocated >= Base + 400000, After < Base + 100000}.
"#;

#[test]
fn binary_freed_on_another_scheduler_is_gone_after_wait_deallocations() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping cross-scheduler binary differential test");
        return;
    };
    let beam = reference
        .compile_named("bin_accounting_cross", CROSS_SCHEDULER_SOURCE, &[])
        .unwrap();
    reference.load("bin_accounting_cross", &beam).unwrap();
    let expected = reference.call("bin_accounting_cross", "run", &[]);
    let actual = crate::common::peer_eval(&[], &[&beam], "bin_accounting_cross:run()");
    let canonical = decode(&encode(&actual, EncodeOptions::default())).unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(canonical));
}
