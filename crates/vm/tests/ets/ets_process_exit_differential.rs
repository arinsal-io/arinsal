use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const MODULE: &str = "ets_process_exit_lifetime";
const SOURCE: &str = r#"
-module(ets_process_exit_lifetime).
-export([named_table_recreated_after_owner_exit/0, heir_transfer_order_is_newest_first/0,
         owner_exits_during_delete/0, delete_all_count/0]).

named_table_recreated_after_owner_exit() ->
    Parent = self(),
    Name = ets_exit_lifetime_named_table,
    OldOwner = spawn(fun() ->
        Table = ets:new(Name, [named_table, public]),
        Parent ! {old_table, ets:info(Table, id)},
        receive stop -> ok end
    end),
    OldRef = receive {old_table, Ref} -> Ref after 1000 -> erlang:error(old_table_timeout) end,
    OldMonitor = monitor(process, OldOwner),
    exit(OldOwner, kill),
    receive {'DOWN', OldMonitor, process, OldOwner, killed} -> ok
    after 1000 -> erlang:error(old_owner_timeout) end,
    NameFreed = ets:whereis(Name) =:= undefined,
    NewOwner = spawn(fun() ->
        Table = ets:new(Name, [named_table, public]),
        Parent ! {new_table, ets:info(Table, id)},
        receive stop -> ok end
    end),
    NewRef = receive {new_table, Ref2} -> Ref2 after 1000 -> erlang:error(new_table_timeout) end,
    NewOwnerAlive = is_process_alive(NewOwner),
    exit(NewOwner, kill),
    {NameFreed, OldRef =/= NewRef, NewOwnerAlive}.

heir_transfer_order_is_newest_first() ->
    Parent = self(),
    Owner = spawn(fun() ->
        ets:new(ets_exit_order_first, [named_table, public, {heir, Parent, first}]),
        ets:new(ets_exit_order_second, [named_table, public, {heir, Parent, second}]),
        ets:new(ets_exit_order_third, [named_table, public, {heir, Parent, third}]),
        Parent ! tables_ready,
        receive stop -> ok end
    end),
    receive tables_ready -> ok after 1000 -> erlang:error(tables_timeout) end,
    exit(Owner, kill),
    receive {'ETS-TRANSFER', _, Owner, First} ->
        receive {'ETS-TRANSFER', _, Owner, Second} ->
            receive {'ETS-TRANSFER', _, Owner, Third} -> [First, Second, Third]
            after 1000 -> erlang:error(third_transfer_timeout) end
        after 1000 -> erlang:error(second_transfer_timeout) end
    after 1000 -> erlang:error(first_transfer_timeout) end.

owner_exits_during_delete() ->
    process_flag(priority, high),
    [kill_during_delete(Options, Named) || Options <- [[set], [ordered_set],
                                                       [ordered_set, {write_concurrency, true}]],
                                           Named <- [false, true]].

kill_during_delete(Options, Named) ->
    Parent = self(),
    Scheduler = erlang:system_info(scheduler_id),
    Name = ets_exit_lifetime_delete,
    NameOptions = case Named of true -> [named_table]; false -> [] end,
    {Owner, Monitor} = spawn_opt(fun() ->
        Table = ets:new(Name, NameOptions ++ Options),
        true = ets:insert(Table, [{I, I} || I <- lists:seq(1, 100000)]),
        true = ets:safe_fixtable(Table, true),
        Parent ! {ready, self(), ets:info(Table, id)},
        receive delete -> true = ets:delete(Table) end,
        receive stop -> ok end
    end, [monitor, {priority, normal}, {scheduler, Scheduler}]),
    Tid = receive {ready, Owner, Id} -> Id
          after 10000 -> erlang:error(no_ready) end,
    true = ets:safe_fixtable(Tid, true),
    1 = erlang:trace(Owner, true, [running]),
    Owner ! delete,
    await_delete_trap(Owner),
    true = exit(Owner, kill),
    receive {'DOWN', Monitor, process, Owner, Reason} ->
        {Reason, ets:info(Tid), ets:whereis(Name)}
    after 10000 -> erlang:error(no_down) end.

await_delete_trap(Owner) ->
    receive
        {trace, Owner, out, {ets, delete_trap, 1}} -> ok;
        {trace, Owner, _, _} -> await_delete_trap(Owner)
    after 10000 -> erlang:error(no_delete_trap) end.

delete_all_count() ->
    [delete_all_count(Options) || Options <- [[set, {write_concurrency, true},
                                                    {decentralized_counters, true}],
                                               [ordered_set],
                                               [ordered_set, {write_concurrency, true}]]].

delete_all_count(Options) ->
    Table = ets:new(delete_all_count, Options),
    true = ets:insert(Table, [{I, I} || I <- lists:seq(1, 100000)]),
    Count = ets:select_delete(Table, [{'_', [], [true]}]),
    {Count, ets:info(Table, size), ets:insert_new(Table, {1, again}),
     ets:lookup(Table, 1)}.
"#;

#[test]
fn named_table_name_is_released_and_new_tid_allocated_after_owner_exit() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, "named_table_recreated_after_owner_exit", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, "named_table_recreated_after_owner_exit", &[], 2)
        .unwrap_or_else(|error| panic!("ETS owner exit: {error}"));

    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn exiting_owner_transfers_tables_in_erts_owned_list_order() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, "heir_transfer_order_is_newest_first", &[]);

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, "heir_transfer_order_is_newest_first", &[], 2)
        .unwrap_or_else(|error| panic!("ETS heir transfer order: {error}"));

    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn owner_exit_resumes_yielding_delete_for_plain_and_named_tables() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, "owner_exits_during_delete", &[]);
    assert!(matches!(expected, CallResult::Ok(_)), "{expected:?}");

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, "owner_exits_during_delete", &[], 2)
        .unwrap_or_else(|error| panic!("ETS owner exit while deleting: {error}"));

    assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn yielding_delete_all_counts_freed_rows_and_recreates_each_backend() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, "delete_all_count", &[]);
    assert!(matches!(expected, CallResult::Ok(_)), "{expected:?}");

    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled(MODULE, "delete_all_count", &[], 2)
        .unwrap_or_else(|error| panic!("yielding ETS delete all: {error}"));

    assert_eq!(expected, CallResult::Ok(actual.term));
}
