//! `set_heir` / `free_heir_data` / `give_away_to_heir` of erl_db.c against erl 29.1.1: the heir
//! and memory `ets:info` reports, and the `'ETS-TRANSFER'` messages an owner exit sends.
//!
//! erts copies a boxed gift for a heir that is not alive and, since `free_heir_data` frees
//! only while a heir is named, never frees it: erl 29.1.1 keeps it in `ets:info(T, memory)`.
//! Freeing such a table trips erts' DEBUG ASSERTs on the table memory (`free_dbtable`,
//! `db_free_table_continue_hash`), which Arinsal's debug build ports. Those tables therefore
//! live in a keeper process that never exits; the owner-exit cases use immediate gifts.

use arinsal_difftest::{CallResult, RefErl};
use similar_asserts::assert_eq;

const SOURCE: &str = r#"
-module(ets_heir_diff).
-export([new_heir/0, setopts_heir/0, owner_exit/0, delete_with_heir/0]).

%% Run F in a process that keeps its tables: it never exits.
in_keeper(F) ->
  Parent = self(),
  spawn(fun() -> Parent ! {kept, F()}, receive after infinity -> ok end end),
  receive {kept, Result} -> Result end.

dead() ->
  {Pid, Ref} = spawn_monitor(fun() -> ok end),
  receive {'DOWN', Ref, process, Pid, _} -> Pid end.

gift() -> {gift, lists:seq(1, 40)}.

who(Pid, Names) ->
  case lists:keyfind(Pid, 2, Names) of
    {Name, _} -> Name;
    false -> Pid
  end.

info(T, Names) ->
  {who(ets:info(T, heir), Names), ets:info(T, memory)}.

%% ets:new/2 with every heir form: self(), a dead pid, a live pid, none.
new_heir() ->
  in_keeper(fun new_heir_kept/0).

new_heir_kept() ->
  Dead = dead(),
  Live = spawn(fun() -> receive stop -> ok end end),
  Names = [{self, self()}, {dead, Dead}, {live, Live}],
  Base = ets:info(ets:new(base, []), memory),
  Rows = [{Opt, info(ets:new(t, [Heir]), Names)}
          || {Opt, Heir} <- [{self_data, {heir, self(), gift()}},
                             {self_nodata, {heir, self()}},
                             {dead_data, {heir, Dead, gift()}},
                             {dead_imm, {heir, Dead, 7}},
                             {dead_nodata, {heir, Dead}},
                             {live_data, {heir, Live, gift()}},
                             {live_nodata, {heir, Live}},
                             {none, {heir, none}}]],
  Live ! stop,
  Bad = [err(fun() -> ets:new(t, [Opt]) end)
         || Opt <- [{heir, none, x}, {heir, foo}, {heir, foo, x}]],
  {Base, Rows, Bad}.

err(F) ->
  try F() catch error:Reason -> Reason end.

%% ets:setopts/2 heir none/self/dead/live, in an order that frees and replaces the gift.
setopts_heir() ->
  in_keeper(fun setopts_heir_kept/0).

setopts_heir_kept() ->
  Dead = dead(),
  Live = spawn(fun() -> receive stop -> ok end end),
  Names = [{self, self()}, {dead, Dead}, {live, Live}],
  T = ets:new(t, []),
  Steps = [{heir, Dead, gift()}, {heir, none}, {heir, self(), gift()}, {heir, self()},
           {heir, Live, gift()}, {heir, none}, {heir, Dead}, {heir, Live, gift()},
           {heir, self(), 7}, [{heir, Live}, {protection, public}]],
  Rows = [{ets:setopts(T, S), info(T, Names)} || S <- Steps],
  Bad = [err(fun() -> ets:setopts(T, O) end)
         || O <- [{heir, none, x}, {heir, foo}, [{heir, none}, {heir, none}]]],
  Live ! stop,
  {Rows, ets:info(T, protection), Bad}.

%% The owner exits after naming each kind of heir: the table goes to a live heir (with
%% 'ETS-TRANSFER' when a gift was given) and is deleted otherwise.
owner_exit() ->
  Parent = self(),
  Dead = dead(),
  %% Each fun runs in the owner, so self() there is the owner.
  Cases = [{parent_data, fun() -> [{heir, Parent, gift()}] end, fun() -> [] end},
           {parent_nodata, fun() -> [{heir, Parent}] end, fun() -> [] end},
           {parent_imm, fun() -> [{heir, Parent, 7}] end, fun() -> [] end},
           {self_data, fun() -> [{heir, self(), gift()}] end, fun() -> [] end},
           {dead_data, fun() -> [{heir, Dead, dead_gift}] end, fun() -> [] end},
           {none, fun() -> [] end, fun() -> [] end},
           {set_parent, fun() -> [] end, fun() -> [{heir, Parent, set}] end},
           {set_dead, fun() -> [{heir, Parent, x}] end, fun() -> [{heir, Dead, 7}] end},
           {set_self, fun() -> [{heir, Parent, x}] end, fun() -> [{heir, self(), gift()}] end},
           {set_none, fun() -> [{heir, Parent, x}] end, fun() -> [{heir, none}] end}],
  [{Name, owner_exit_case(Parent, Opts, Set)} || {Name, Opts, Set} <- Cases].

owner_exit_case(Parent, Opts, Set) ->
  {Child, Ref} = spawn_monitor(fun() ->
    T = ets:new(t, Opts()),
    [true = ets:setopts(T, S) || S <- Set()],
    Parent ! {table, self(), T}
  end),
  T = receive {table, Child, Tab} -> Tab end,
  receive {'DOWN', Ref, process, Child, normal} -> ok end,
  Names = [{parent, Parent}, {child, Child}],
  Owner = who(ets:info(T, owner), Names),
  Msgs = flush([]),
  {Owner, who(ets:info(T, heir), Names),
   [{'ETS-TRANSFER', Tid =:= T, who(From, Names), Data}
    || {'ETS-TRANSFER', Tid, From, Data} <- Msgs],
   [M || M <- Msgs, element(1, M) =/= 'ETS-TRANSFER']}.

flush(Acc) ->
  receive M -> flush([M | Acc]) after 100 -> lists:reverse(Acc) end.

%% ets:delete/1 disables inheritance: the heir receives nothing.
delete_with_heir() ->
  Parent = self(),
  {Child, Ref} = spawn_monitor(fun() ->
    T = ets:new(t, [{heir, Parent, gift()}]),
    true = ets:delete(T),
    Parent ! {deleted, T}
  end),
  T = receive {deleted, Tab} -> Tab end,
  receive {'DOWN', Ref, process, Child, normal} -> ok end,
  {ets:info(T), flush([])}.
"#;

fn run(function: &str, reference: &RefErl, beam: &[u8]) {
    let expected = reference.call("ets_heir_diff", function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, beam).unwrap();
    let actual = vm
        .eval_scheduled("ets_heir_diff", function, &[], 2)
        .unwrap_or_else(|error| panic!("{function}: {error}"));
    assert_eq!(expected, CallResult::Ok(actual.term), "{function}");
}

fn module(reference: &RefErl) -> Vec<u8> {
    let beam = reference
        .compile_named("ets_heir_diff", SOURCE, &[])
        .unwrap();
    reference.load("ets_heir_diff", &beam).unwrap();
    beam
}

#[test]
fn ets_new_heir_matches_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = module(&reference);
    run("new_heir", &reference, &beam);
}

#[test]
fn ets_setopts_heir_matches_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = module(&reference);
    run("setopts_heir", &reference, &beam);
}

#[test]
fn ets_owner_exit_give_away_to_heir_matches_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = module(&reference);
    run("owner_exit", &reference, &beam);
}

#[test]
fn ets_delete_disables_heir_matches_otp_29() {
    let reference = RefErl::start().expect("OTP 29 reference runtime");
    let beam = module(&reference);
    run("delete_with_heir", &reference, &beam);
}
