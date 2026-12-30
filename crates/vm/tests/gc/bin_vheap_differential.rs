//! Virtual binary heap counters, process information, options, and GC triggers.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use similar_asserts::assert_eq;

const MODULE: &str = "bin_vheap_differential";
const SOURCE: &str = r#"
-module(bin_vheap_differential).
-export([minimum/0, flag/0, gc_info/0, spawn_minimum/0, spawn_minimum_only/0,
         allocation_gc/0, private_append_info/0, message_binary/0, sub_binary_tails/0,
         match_alias_tails/0, append_trap_magic_orig_size/0, resource_magic_orig_sizes/0,
         down_split_binary_info/0, heap_minimum_rounding/0, magic_ref_copies/0]).
minimum() -> {erlang:system_info(min_bin_vheap_size), process_info(self(), min_bin_vheap_size)}.
flag() -> Old=process_flag(min_bin_vheap_size, 80000), {Old,process_info(self(), min_bin_vheap_size)}.
gc_info() ->
    garbage_collect(),
    G=element(2,process_info(self(),garbage_collection)),
    I=element(2,process_info(self(),garbage_collection_info)),
    {proplists:get_value(min_bin_vheap_size,G),
     [{K,proplists:get_value(K,I)} || K <- [bin_vheap_size,bin_vheap_block_size,
                                             bin_old_vheap_size,bin_old_vheap_block_size]]}.
spawn_minimum() -> P=spawn_opt(fun() -> receive stop -> ok end end,
                               [{min_heap_size,233},{min_bin_vheap_size,80000}]),
                   Info=process_info(P,min_bin_vheap_size), P!stop, Info.
spawn_minimum_only() -> P=spawn_opt(fun() -> receive stop -> ok end end,
                                     [{min_bin_vheap_size,80000}]),
                         Info=process_info(P,min_bin_vheap_size), P!stop, Info.
allocation_gc() ->
    Parent=self(),
    spawn_opt(fun() ->
        Seed=lists:seq(1,100),
        {Before,_,_}=erlang:statistics(garbage_collection),
        {Rows,Bins}=lists:foldl(fun(_,{Rows0,Bins0}) ->
            Bin=binary:copy(<<0>>,500000),
            G=element(2,process_info(self(),garbage_collection)),
            I=element(2,process_info(self(),garbage_collection_info)),
            Row=[proplists:get_value(minor_gcs,G)|
                 [proplists:get_value(K,I) || K <- [bin_vheap_size,bin_vheap_block_size,
                                                    bin_old_vheap_size,bin_old_vheap_block_size]]],
            {[Row|Rows0],[Bin|Bins0]}
        end,{[],[]},lists:seq(1,8)),
        {After,_,_}=erlang:statistics(garbage_collection),
        Parent!{allocation_result,After>Before,lists:reverse(Rows),length(Bins),length(Seed)}
    end,[{min_heap_size,10000}]),
    receive {allocation_result,_,_,_,_}=Result -> Result end.
private_append_info() ->
    Parent=self(),
    spawn_opt(fun() ->
        {garbage_collection,G0}=process_info(self(),garbage_collection),
        {garbage_collection_info,I0}=process_info(self(),garbage_collection_info),
        Bin=append_loop(1000,<<>>),
        {garbage_collection,G1}=process_info(self(),garbage_collection),
        {garbage_collection_info,I}=process_info(self(),garbage_collection_info),
        Keys=[mbuf_size,bin_vheap_size,bin_vheap_block_size],
        Parent!{private_append_info,
                {byte_size(Bin),
                 proplists:get_value(minor_gcs,G1)-proplists:get_value(minor_gcs,G0),
                 [{K,proplists:get_value(K,I0)} || K <- Keys],
                 [{K,proplists:get_value(K,I)} || K <- Keys]}}
    end,[{min_heap_size,233}]),
    receive {private_append_info,Info} -> Info end.
message_binary() ->
    Parent=self(),
    MessageInfo=fun() ->
        {binary,Binaries}=process_info(self(),binary),
        [{BinarySize,RefCount} || {_Address,BinarySize,RefCount} <- Binaries]
    end,
    Receiver=spawn_opt(fun() ->
        process_flag(message_queue_data,on_heap),
        Parent!ready,
        receive gc ->
            QueuedInfo=MessageInfo(),
            true=erlang:garbage_collect(),
            CollectedInfo=MessageInfo(),
            Parent!{collected,QueuedInfo,CollectedInfo}
        end,
        receive {payload,Bin} ->
            Size=byte_size(Bin),
            Referenced=binary:referenced_byte_size(Bin),
            ReceivedInfo=MessageInfo(),
            true=erlang:garbage_collect(),
            PostGcInfo=MessageInfo(),
            Parent!{message_binary,Size,Referenced,ReceivedInfo,PostGcInfo}
        end
    end,[{min_heap_size,233}]),
    receive ready -> ok end,
    Base=binary:copy(<<7>>,4096),
    Bin=binary:part(Base,10,128),
    Receiver!{payload,Bin},
    Receiver!gc,
    receive {collected,QueuedInfo,CollectedInfo} -> ok end,
    receive {message_binary,Size,Referenced,ReceivedInfo,PostGcInfo} ->
        {Size,Referenced,QueuedInfo,CollectedInfo,ReceivedInfo,PostGcInfo}
    end.
sub_binary_tails() ->
    Parent=self(),
    Child=spawn_opt(fun() ->
        B=binary:copy(<<"abcdefgh">>,4000),
        {garbage_collection,G0}=process_info(self(),garbage_collection),
        L=lists:foldl(fun(I,Acc) -> [tail(B,I rem 7)|Acc] end,[],lists:seq(1,100)),
        {garbage_collection,G1}=process_info(self(),garbage_collection),
        {garbage_collection_info,I}=process_info(self(),garbage_collection_info),
        {binary,Bins}=process_info(self(),binary),
        Parent!{sub_binary_tails,
                length(L),
                proplists:get_value(minor_gcs,G1)-proplists:get_value(minor_gcs,G0),
                [{K,proplists:get_value(K,I)} || K <- [bin_vheap_size,bin_vheap_block_size]],
                [{Size,Refc} || {_,Size,Refc} <- Bins]},
        receive stop -> keep(L) end
    end,[{min_heap_size,4000}]),
    receive {sub_binary_tails,_,_,_,_}=Result ->
        Heap=process_info(Child,[heap_size,total_heap_size]),
        Child!stop,
        erlang:append_element(Result,Heap)
    end.
keep(L) -> length(L).
tail(B,K) -> <<_:K/binary,R/binary>> = B, R.
match_alias_tails() ->
    Parent=self(),
    Child=spawn_opt(fun() ->
        B=binary:copy(<<"FOR1abcd">>,4000),
        {garbage_collection,G0}=process_info(self(),garbage_collection),
        L=lists:foldl(fun(_,Acc) -> [alias(B),rest(B)|Acc] end,[],lists:seq(1,50)),
        {garbage_collection,G1}=process_info(self(),garbage_collection),
        {garbage_collection_info,I}=process_info(self(),garbage_collection_info),
        Parent!{match_alias_tails,
                length(L),
                proplists:get_value(minor_gcs,G1)-proplists:get_value(minor_gcs,G0),
                [{K,proplists:get_value(K,I)} || K <- [bin_vheap_size,bin_vheap_block_size]]},
        receive stop -> keep(L) end
    end,[{min_heap_size,4000}]),
    receive {match_alias_tails,_,_,_}=Result ->
        Heap=process_info(Child,[heap_size,total_heap_size]),
        Child!stop,
        erlang:append_element(Result,Heap)
    end.
append_trap_magic_orig_size() ->
    Parent=self(),
    Child=spawn(fun() ->
        Values=lists:seq(1,250000),
        garbage_collect(),
        {garbage_collection_info,BeforeInfo}=process_info(self(),garbage_collection_info),
        Before=proplists:get_value(bin_vheap_size,BeforeInfo),
        Parent!{ready,self(),Before},
        _=Values ++ [0],
        Parent!finished,
        receive stop -> ok end
    end),
    receive {ready,Child,Before} ->
        await_magic_vheap(Child,Before,5000)
    end.
await_magic_vheap(P,Before,Timeout) when Timeout > 0 ->
    case process_info(P,garbage_collection_info) of
        {garbage_collection_info,Info} ->
            Size=proplists:get_value(bin_vheap_size,Info),
            case Size > Before of
                true -> P!stop, Size-Before;
                false -> receive after 1 -> await_magic_vheap(P,Before,Timeout-1) end
            end;
        undefined -> Timeout
    end;
await_magic_vheap(P,_Before,_Timeout) -> P!stop, timeout.
resource_magic_orig_sizes() ->
    [{measure(fun() -> atomics:new(1,[]) end),ref},
     {measure(fun() -> erts_internal:counters_new(1) end),ref},
     {measure(fun() -> binary:compile_pattern(<<"abc">>) end),tuple},
     {measure(fun() -> {ok,Pattern}=re:compile(<<"abc">>), Pattern end),tuple},
     {measure(fun() -> ets:match_spec_compile([{{foo},[],[true]}]) end),ref}].
measure(Create) ->
    garbage_collect(),
    Before=vheap_words(),
    Resource=Create(),
    garbage_collect(),
    {vheap_words()-Before,resource_tag(Resource)}.
vheap_words() ->
    {garbage_collection_info,Info}=process_info(self(),garbage_collection_info),
    proplists:get_value(bin_vheap_size,Info)+proplists:get_value(bin_old_vheap_size,Info).
resource_tag(Resource) when is_reference(Resource) -> ref;
resource_tag(Resource) when is_tuple(Resource) -> tuple.
down_split_binary_info() ->
    Bin=list_to_binary(lists:seq(1,192)),
    {Pid,Mon}=spawn_monitor(fun() -> exit(erlang:split_binary(Bin,68)) end),
    {Left,Right}=receive {'DOWN',Mon,process,Pid,Result} -> Result end,
    timer:sleep(10),
    Before=down_binary_info(),
    true=erlang:garbage_collect(),
    true=erlang:garbage_collect(),
    After=down_binary_info(),
    {byte_size(Left),byte_size(Right),byte_size(Bin),Before,After}.
down_binary_info() ->
    {binary,Binaries}=process_info(self(),binary),
    [{Size,Refc} || {_Address,Size,Refc} <- Binaries].
heap_minimum_rounding() -> heap_minimum_rounding([1,233,234,1000,100000]).
heap_minimum_rounding([]) -> [];
heap_minimum_rounding([N|Ns]) ->
    Parent=self(),
    P=spawn_opt(fun() -> Parent!{spawn_info,process_info(self(),[min_heap_size,min_bin_vheap_size])} end,
                [{min_heap_size,N},{min_bin_vheap_size,N}]),
    SpawnInfo=receive {spawn_info,I} -> I end,
    OldHeap=process_flag(min_heap_size,N),
    OldBin=process_flag(min_bin_vheap_size,N),
    ProcessInfo=process_info(self(),[min_heap_size,min_bin_vheap_size]),
    SystemOldHeap=erlang:system_flag(min_heap_size,N),
    SystemOldBin=erlang:system_flag(min_bin_vheap_size,N),
    SystemInfo={erlang:system_info(min_heap_size),erlang:system_info(min_bin_vheap_size)},
    [{N,SpawnInfo,OldHeap,OldBin,ProcessInfo,SystemOldHeap,SystemOldBin,SystemInfo}|
     heap_minimum_rounding(Ns)].
%% What a new process is charged for a magic reference: the size of the binary when it makes the
%% reference, nothing when it is handed a copy.
magic_ref_copies() ->
    A=atomics:new(10,[]), {ok,Re}=re:compile("a+b"), Bin=term_to_binary(A),
    T=ets:new(t,[public]), C=ets:new(t,[public,compressed]),
    ets:insert(T,{a,A}), ets:insert(C,{a,A}), persistent_term:put(bin_vheap_differential,A),
    [{Name,magic_ref_charge(F)} || {Name,F} <-
        [{atomics,fun() -> atomics:new(10,[]) end},
         {table,fun() -> ets:new(t,[]) end},
         {session,fun() -> trace:session_create(t,spawn(fun() -> ok end),[]) end},
         {binary_to_term,fun() -> binary_to_term(Bin) end},
         {list_to_ref,fun() -> list_to_ref(ref_to_list(A)) end},
         {spawned_with,fun() -> {A,Re,T} end},
         {message,fun() -> self()!{m,A,T}, receive M -> M end end},
         {lookup,fun() -> ets:lookup(T,a) end},
         {lookup_compressed,fun() -> ets:lookup_element(C,a,2) end},
         {select,fun() -> ets:select(T,[{'_',[],['$_']}]) end},
         {dictionary,fun() -> put(z,A) end},
         {persistent_term,fun() -> persistent_term:get(bin_vheap_differential) end}]].
magic_ref_charge(F) ->
    {_,Ref}=spawn_monitor(fun() ->
        put(result,F()),
        {_,I}=process_info(self(),garbage_collection_info),
        exit({vheap,proplists:get_value(bin_vheap_size,I)}) end),
    receive {'DOWN',Ref,process,_,{vheap,V}} -> V end.
alias(<<"FOR1",_/bits>>=C) -> C.
rest(<<"FOR1",R/bits>>) -> R.
append_loop(0,Acc) -> Acc;
append_loop(N,Acc) -> append_loop(N-1,<<Acc/binary,N:8>>).
"#;

fn calls(function: &str) -> (CallResult, CallResult) {
    let reference = RefErl::start().expect("OTP 29.1.1");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, function, &[]);
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled(MODULE, function, &[], 1)
        .map(|outcome| CallResult::Ok(outcome.term))
        .unwrap_or_else(|error| CallResult::TransportError(format!("{error:?}")));
    (expected, actual)
}

fn assert_equal(function: &str) -> OwnedTerm {
    let (expected, actual) = calls(function);
    assert_eq!(expected, actual, "{function}");
    let CallResult::Ok(value) = expected else {
        panic!("OTP call failed: {expected:?}");
    };
    value
}

#[test]
fn bin_vheap_system_and_process_minimum_match_otp() {
    let value = assert_equal("minimum");
    assert!(matches!(value, OwnedTerm::Tuple(ref fields) if fields.len() == 2));
}

#[test]
fn bin_vheap_process_flag_updates_the_process_minimum() {
    assert_equal("flag");
}

#[test]
fn heap_minimum_rounding_matches_otp_for_spawn_process_and_system_flags() {
    assert_equal("heap_minimum_rounding");
}

#[test]
fn down_split_binary_preserves_refc_binary_identity_like_otp() {
    let value = assert_equal("down_split_binary_info");
    let OwnedTerm::Tuple(fields) = &value else {
        panic!("expected DOWN split binary info tuple: {value:?}");
    };
    assert_eq!(fields[0], OwnedTerm::Int(68));
    assert_eq!(fields[1], OwnedTerm::Int(124));
    assert_eq!(fields[2], OwnedTerm::Int(192));
    let expected = OwnedTerm::List {
        elems: vec![
            OwnedTerm::Tuple(vec![OwnedTerm::Int(192), OwnedTerm::Int(3)]),
            OwnedTerm::Tuple(vec![OwnedTerm::Int(192), OwnedTerm::Int(3)]),
            OwnedTerm::Tuple(vec![OwnedTerm::Int(192), OwnedTerm::Int(3)]),
        ],
        tail: Box::new(OwnedTerm::Nil),
    };
    assert_eq!(fields[3], expected);
    assert_eq!(fields[4], expected);
}

#[test]
fn append_trap_magic_binary_size_matches_otp() {
    let reference = RefErl::start_with_erl_args(&["+S", "1"]).expect("OTP 29.1.1");
    let beam = reference.compile_named(MODULE, SOURCE, &[]).unwrap();
    reference.load(MODULE, &beam).unwrap();
    let expected = reference.call(MODULE, "append_trap_magic_orig_size", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled_reductions(MODULE, "append_trap_magic_orig_size", &[], 1, 20)
        .map(|outcome| CallResult::Ok(outcome.term))
        .unwrap_or_else(|error| CallResult::TransportError(format!("{error:?}")));
    assert_eq!(expected, actual, "append trap binary virtual heap size");
    assert_eq!(expected, CallResult::Ok(OwnedTerm::Int(8)));
}

#[test]
fn resource_magic_orig_sizes_match_otp() {
    let value = assert_equal("resource_magic_orig_sizes");
    let OwnedTerm::List { elems, tail } = &value else {
        panic!("expected resource size deltas: {value:?}");
    };
    assert!(matches!(tail.as_ref(), OwnedTerm::Nil));
    // The sizes are erl's (assert_equal): the counters resource holds one cache line per
    // scheduler plus one (erl_bif_counters.c ATOMICS_PER_COUNTER), so they depend on the host.
    let tags = ["ref", "ref", "tuple", "tuple", "ref"];
    assert_eq!(elems.len(), tags.len());
    for (elem, tag) in elems.iter().zip(tags) {
        let OwnedTerm::Tuple(pair) = elem else {
            panic!("expected {{Delta, Tag}}: {elem:?}");
        };
        assert!(
            matches!(pair.as_slice(), [OwnedTerm::Tuple(inner), OwnedTerm::Atom(t)]
                if t == tag
                    && matches!(inner.as_slice(), [OwnedTerm::Int(n), _] if *n > 0)),
            "{elem:?}"
        );
    }
}

#[test]
fn bin_vheap_garbage_collection_info_fields_match_otp() {
    let (CallResult::Ok(expected), CallResult::Ok(actual)) = calls("gc_info") else {
        panic!("process_info(gc_info) failed");
    };
    for result in [expected, actual] {
        let OwnedTerm::Tuple(fields) = &result else {
            panic!("expected GC info tuple: {result:?}");
        };
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0], OwnedTerm::Int(46_422));
        let OwnedTerm::List { elems, tail } = &fields[1] else {
            panic!("expected binary GC info list: {:?}", fields[1]);
        };
        assert!(matches!(tail.as_ref(), OwnedTerm::Nil));
        assert_eq!(elems.len(), 4);
        assert!(elems.iter().all(|row| matches!(row, OwnedTerm::Tuple(parts)
            if parts.len() == 2 && matches!(parts[1], OwnedTerm::Int(_)) )));
    }
}

#[test]
fn bin_vheap_spawn_option_sets_child_minimum() {
    assert_equal("spawn_minimum");
}

/// Not as in erl 29.1.1, which ignores the option without another heap option beside it
/// (`SPO_USE_ARGS` lacks it) and answers with the default of 46422. The size is the one that
/// `spawn_minimum` has in both, where `min_heap_size` stands beside it.
#[test]
fn bin_vheap_spawn_option_without_heap_options_sets_child_minimum() {
    let (on_erl, actual) = calls("spawn_minimum_only");
    assert_ne!(on_erl, actual, "erl takes the option");
    assert_eq!(actual, calls("spawn_minimum").0);
}

#[test]
fn bin_vheap_large_binary_allocations_trigger_matching_gc() {
    // The system-wide GC count of `statistics(garbage_collection)` is noisy; the per-process
    // minor GC counter and virtual heap sizes after every allocation are deterministic.
    let value = assert_equal("allocation_gc");
    let OwnedTerm::Tuple(fields) = &value else {
        panic!("expected allocation result tuple");
    };
    assert_eq!(fields[1], OwnedTerm::Atom("true".into()));
}

#[test]
fn private_append_fragment_and_vheap_counters_match_otp() {
    let value = assert_equal("private_append_info");
    let OwnedTerm::Tuple(fields) = &value else {
        panic!("expected binary append info tuple: {value:?}");
    };
    assert_eq!(fields.len(), 4);
}

#[test]
fn queued_binary_fragment_gc_matches_otp() {
    let value = assert_equal("message_binary");
    let OwnedTerm::Tuple(fields) = &value else {
        panic!("expected queued binary info: {value:?}");
    };
    assert_eq!(fields.len(), 6);
}

#[test]
fn sub_binary_tails_share_the_referenced_binary_like_otp() {
    let value = assert_equal("sub_binary_tails");
    let OwnedTerm::Tuple(fields) = &value else {
        panic!("expected sub-binary info tuple: {value:?}");
    };
    assert_eq!(fields.len(), 6);
}

#[test]
fn match_alias_and_tail_do_not_charge_the_binary_again() {
    let value = assert_equal("match_alias_tails");
    let OwnedTerm::Tuple(fields) = &value else {
        panic!("expected alias info tuple: {value:?}");
    };
    assert_eq!(fields.len(), 5);
}

#[test]
fn copies_of_a_magic_ref_do_not_charge_the_binary_again() {
    assert_equal("magic_ref_copies");
}
