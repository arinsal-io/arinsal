//! Differential tests of process, port and message tracing against the reference `erl`.

use arinsal_difftest::{CallResult, RefErl};

fn trace_pattern_diff(name: &str, source: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping trace_pattern differential test");
        return;
    };
    let beam = reference.compile_named(name, source, &[]).unwrap();
    reference.load(name, &beam).unwrap();
    let expected = reference.call(name, "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled(name, "run", &[], 1).unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

/// Run one scenario of `tests/fixtures/trace_terms.erl` on both runtimes.
fn trace_terms(scenario: &str) {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping trace term differential test");
        return;
    };
    let source = include_str!("../../tests/fixtures/trace_terms.erl");
    let beam = reference.compile_named("trace_terms", source, &[]).unwrap();
    reference.load("trace_terms", &beam).unwrap();
    let argument = [arinsal_etf::OwnedTerm::atom(scenario)];
    let expected = reference.call("trace_terms", "run", &argument);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let scenario = arinsal_term::Term::atom(
        arinsal_term::global_atoms()
            .intern(scenario)
            .expect("scenario atom"),
    );
    let actual = vm
        .eval_scheduled("trace_terms", "run", &[scenario], 2)
        .unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn seq_trace_events_carry_any_term_like_otp() {
    trace_terms("seq_terms");
}

#[test]
fn seq_trace_spawn_messages_match_otp() {
    trace_terms("spawn_events");
}

#[test]
fn seq_trace_serial_after_synchronous_spawn_matches_otp() {
    trace_terms("spawn_serial");
}

#[test]
fn match_spec_trace_actions_match_otp() {
    trace_terms("match_actions");
}

#[test]
fn trace_info_match_spec_source_matches_otp() {
    trace_terms("ms_source");
}

#[test]
fn system_profile_arguments_match_otp() {
    trace_terms("profile_args");
}

#[test]
fn system_profile_port_receiver_matches_otp() {
    trace_terms("profile_port");
}

#[test]
fn trace_delivered_and_external_port_monitor_match_otp() {
    trace_terms("delivered");
}

#[test]
fn trace_session_info_order_matches_otp() {
    trace_terms("session_info");
}

#[test]
fn trace_info_flag_lists_match_otp() {
    trace_terms("flag_lists");
}

#[test]
fn trace_cpu_timestamp_matches_otp() {
    trace_terms("cpu_timestamp");
}

#[test]
fn trace_pattern_refresh_updates_matching_function_entries_like_otp() {
    trace_pattern_diff(
        "trace_refresh_entries",
        "-module(trace_refresh_entries). -export([run/0,f/0,g/0]). run() -> N=erlang:trace_pattern({trace_refresh_entries,'_','_'},true,[local]), F0=erlang:trace_info({trace_refresh_entries,f,0},traced), G0=erlang:trace_info({trace_refresh_entries,g,0},traced), 1=erlang:trace_pattern({trace_refresh_entries,f,0},false,[local]), F1=erlang:trace_info({trace_refresh_entries,f,0},traced), G1=erlang:trace_info({trace_refresh_entries,g,0},traced), {N,F0,G0,F1,G1}. f() -> ok. g() -> ok.",
    );
}

#[test]
#[ignore = "manual benchmark for no-op trace refreshes"]
fn trace_refresh_noop_benchmark() {
    let reference = RefErl::start().expect("OTP 29.1.1 is required for this benchmark");
    let source = "-module(trace_refresh_bench). -export([run/0]). run() -> loop(1000). loop(0) -> ok; loop(N) -> erlang:trace_pattern({'_','_','_'},false,[local]), erlang:trace(all,false,[all]), loop(N-1).";
    let beam = reference
        .compile_named("trace_refresh_bench", source, &[])
        .unwrap();
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let start = std::time::Instant::now();
    vm.eval_scheduled("trace_refresh_bench", "run", &[], 1)
        .unwrap();
    eprintln!(
        "trace refresh benchmark: 1000 rounds in {:?}",
        start.elapsed()
    );
}

#[test]
fn send_event_pattern_false_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_send_pattern",
        "-module(trace_t3a_send_pattern). -export([run/0]). run() -> Parent=self(), S=trace:session_create(s,Parent,[]), 1=trace:send(S,false,[]), P=spawn(fun() -> receive go -> Parent ! done end end), trace:process(S,P,true,[send]), P ! go, receive done -> ok after 1000 -> timeout end, Result=receive {trace,P,send,_,_} -> unexpected after 0 -> quiet end, trace:session_destroy(S), Result.",
    );
}

#[test]
fn trace_pattern_and_trace_info_errors_match_otp() {
    // erl_bif_trace.c (trace_pattern, trace_info, trace_info_pid): the `p->fvalue` cause of
    // each failing branch, `[global, global]`, and the `badopt` of an unknown trace_info
    // atom.
    trace_pattern_diff(
        "trace_t9_errors",
        "-module(trace_t9_errors). -export([run/0]). \
         e(F) -> try F() catch C:E:S -> {C, E, case S of [{_, _, _, I} | _] -> \
         case lists:keyfind(error_info, 1, I) of {_, M} -> maps:get(cause, M, none); \
         false -> none end; _ -> none end} end. \
         run() -> P = whereis(init), \
         [e(fun() -> erlang:trace_pattern({a,b,1}, true, [foo]) end), \
          e(fun() -> erlang:trace_pattern({a,b,1}, foo, [local]) end), \
          e(fun() -> erlang:trace_pattern({a,b,1}, [{'_',[],[]}], [call_count]) end), \
          e(fun() -> erlang:trace_pattern(foo, true, []) end), \
          e(fun() -> erlang:trace_pattern(send, restart, []) end), \
          e(fun() -> erlang:trace_pattern(send, true, [local]) end), \
          e(fun() -> erlang:trace_pattern({a,b,1}, true, [global, global]) end), \
          e(fun() -> erlang:trace_pattern({a,b,1}, true, [local, global]) end), \
          e(fun() -> erlang:trace_pattern({a,b,1}, true, [local | x]) end), \
          e(fun() -> erlang:trace_info(new, foo) end), \
          e(fun() -> erlang:trace_info(new_ports, foo) end), \
          e(fun() -> erlang:trace_info(system, foo) end), \
          e(fun() -> erlang:trace_info(foo, flags) end), \
          e(fun() -> erlang:trace_info(1, flags) end), \
          e(fun() -> erlang:trace_info(send, foo) end), \
          e(fun() -> erlang:trace_info(on_load, foo) end), \
          e(fun() -> erlang:trace_info({a,b}, traced) end), \
          e(fun() -> erlang:trace_info({a,b,1}, foo) end), \
          e(fun() -> erlang:trace_info(P, foo) end), \
          e(fun() -> erlang:trace_info(new, flags) end), \
          e(fun() -> erlang:trace_info(new_processes, tracer) end), \
          e(fun() -> erlang:trace_info({lists,reverse,2}, all) end)].",
    );
}

#[test]
fn event_match_spec_info_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_event_info",
        "-module(trace_t3a_event_info). -export([run/0]). run() -> 1=erlang:trace_pattern(send,false,[]), Before=erlang:trace_info(send,match_spec), 1=erlang:trace_pattern(send,true,[]), Enabled=erlang:trace_info(send,match_spec), Spec=[{'_',[],[{message,4711}]}], 1=erlang:trace_pattern(send,Spec,[]), Active=erlang:trace_info(send,match_spec), 1=erlang:trace_pattern(send,false,[]), Disabled=erlang:trace_info(send,match_spec), {Before,Enabled,Active,Disabled}.",
    );
}

#[test]
fn receive_event_match_spec_uses_sender_and_message_like_otp() {
    trace_pattern_diff(
        "trace_t3a_receive_match_spec",
        "-module(trace_t3a_receive_match_spec). -export([run/0]). run() -> Parent=self(), S=trace:session_create(s,Parent,[]), 1=trace:recv(S,[{[node(),'$1',go],[{is_pid,'$1'}],[]}],[]), P=spawn(fun() -> receive go -> Parent!hello end end), 1=trace:process(S,P,true,['receive']), P!go, receive hello -> ok end, Result=receive {trace,P,'receive',go} -> is_pid(P) after 1000 -> missing end, trace:session_destroy(S), Result.",
    );
}

#[test]
fn receive_timer_source_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_receive_timer_source",
        "-module(trace_t3a_receive_timer_source). -export([run/0]). run() -> Parent=self(), S=trace:session_create(s,Parent,[]), 1=trace:recv(S,[{[clock_service,undefined,'_'],[],[]}],[]), P=spawn(fun() -> receive go -> ok end, erlang:send_after(1,self(),ping), receive ping -> ok end end), 1=trace:process(S,P,true,['receive']), P ! go, Result=receive {trace,P,'receive',ping} -> clock_service_source after 1000 -> missing end, trace:session_destroy(S), Result.",
    );
}

#[test]
fn receive_timeout_event_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_receive_timeout",
        "-module(trace_t3a_receive_timeout). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> ok end, receive after 1 -> ok end end), 1=erlang:trace(P,true,['receive']), P ! go, receive {trace,P,'receive',timeout} -> ok after 1000 -> missing end.",
    );
}

#[test]
fn trace_existing_then_all_clear_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_existing_clear",
        "-module(trace_t3a_existing_clear). -export([run/0]). run() -> Tracer=spawn(fun receiver/0), N=erlang:trace(existing,true,[send,{tracer,Tracer}]), {flags,[send]}=erlang:trace_info(self(),flags), {tracer,Tracer}=erlang:trace_info(self(),tracer), M=erlang:trace(all,false,[all]), {flags,[]}=erlang:trace_info(self(),flags), {tracer,[]}=erlang:trace_info(self(),tracer), N=:=M. receiver() -> receive _ -> receiver() end.",
    );
}

#[test]
fn trace_spawn_link_events_match_otp() {
    trace_pattern_diff(
        "trace_t3a_spawn_link_events",
        "-module(trace_t3a_spawn_link_events). -export([run/0,child/1]). run() -> Parent=self(), 1=erlang:trace(Parent,true,[procs,set_on_first_spawn]), ParentFlags=erlang:trace_info(Parent,flags), Child=spawn_link(trace_t3a_spawn_link_events,child,[Parent]), ChildFlags=erlang:trace_info(Child,flags), Spawned=receive {trace,Child,spawned,Parent,_MFA} -> true after 1000 -> false end, Linked=receive {trace,Child,getting_linked,Parent} -> true after 1000 -> false end, Child!go, receive done -> ok end, {ParentFlags,ChildFlags,Spawned,Linked}. child(Parent) -> receive go -> Parent!done end.",
    );
}

#[test]
fn tracer_can_set_call_pattern_while_tracee_waits() {
    trace_pattern_diff(
        "trace_t3a_tracer_sets_pattern",
        "-module(trace_t3a_tracer_sets_pattern). -export([run/0,foo/0]). run() -> Parent=self(), Tracer=spawn(fun() -> 1=erlang:trace(Parent,true,[call]), receive {apply,From} -> N=erlang:trace_pattern({trace_t3a_tracer_sets_pattern,foo,0},true,[]), From!{apply_result,N} end end), Tracer!{apply,self()}, N=receive {apply_result,Result} -> Result after 1000 -> timeout end, foo(), Event=receive {trace,Parent,call,{trace_t3a_tracer_sets_pattern,foo,[]}} -> true after 1000 -> false end, {N,Event}. foo() -> ok.",
    );
}

#[test]
fn child_can_set_call_pattern_without_tracing_the_caller() {
    trace_pattern_diff(
        "trace_t3a_child_sets_pattern",
        "-module(trace_t3a_child_sets_pattern). -export([run/0]). run() -> Parent=self(), Tracer=spawn(fun() -> receive apply_pattern -> N=erlang:trace_pattern({trace_t3a_child_sets_pattern,no_such,0},true,[]), Parent!{pattern_result,N} end end), Tracer!apply_pattern, receive {pattern_result,N} -> N after 1000 -> timeout end.",
    );
}

#[test]
fn send_event_match_spec_uses_destination_and_message_arguments() {
    trace_pattern_diff(
        "trace_t3a_send_match_spec",
        "-module(trace_t3a_send_match_spec). -export([run/0]). run() -> Parent=self(), S=trace:session_create(s,Parent,[]), 1=trace:send(S,[{['$1','_'],[{is_pid,'$1'}],[{message,4711}]}],[]), P=spawn(fun() -> receive go -> Parent!hello end end), 1=trace:process(S,P,true,[send]), P!go, receive {trace,P,send,hello,Parent,4711} -> {is_pid(P),is_pid(Parent),4711} after 1000 -> missing end.",
    );
}

#[test]
fn trace_pattern_local_call_event_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_call",
        "-module(trace_t3a_call). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_call,f,0},true,[local]), P ! go, receive {trace,P,call,{trace_t3a_call,f,[]}} -> ok after 1000 -> missing end. f() -> ok.",
    );
}

#[test]
fn trace_pattern_call_count_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_count",
        "-module(trace_t3a_count). -export([run/0]). run() -> erlang:trace_pattern({trace_t3a_count,f,0},true,[call_count]), f(), erlang:trace_info({trace_t3a_count,f,0},call_count). f() -> ok.",
    );
}

#[test]
fn trace_pattern_match_spec_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_ms",
        "-module(trace_t3a_ms). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(ok), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_ms,f,1}, [{'_',[],[]}],[local]), P ! go, receive {trace,P,call,{trace_t3a_ms,f,[ok]}} -> ok after 1000 -> missing end. f(_) -> ok.",
    );
}

#[test]
fn trace_pattern_message_action_keeps_heap_terms_alive_like_otp() {
    trace_pattern_diff(
        "trace_t3a_ms_message",
        "-module(trace_t3a_ms_message). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f({payload,42}), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_ms_message,f,1}, [{['$1'],[],[{message,['$1']}]}],[local]), P ! go, receive {trace,P,call,{trace_t3a_ms_message,f,[{payload,42}]},[{payload,42}]} -> receive done -> ok after 1000 -> no_done end; Other -> Other after 1000 -> missing end. f(_) -> ok.",
    );
}

#[test]
fn trace_pattern_matches_function_arguments_like_otp() {
    trace_pattern_diff(
        "trace_t3a_ms_args",
        "-module(trace_t3a_ms_args). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(a), f(#{b=>c}), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_ms_args,f,1}, [{['$1'],[{'==','$1',#{b=>c}}],[{return_trace}]}],[local]), P ! go, receive {trace,P,call,{trace_t3a_ms_args,f,[#{b:=c}]}} -> receive {trace,P,return_from,{trace_t3a_ms_args,f,1},ok} -> ok after 1000 -> missing_return end after 1000 -> missing_call end. f(_) -> ok.",
    );
}

#[test]
fn trace_pattern_global_export_call_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_global",
        "-module(trace_t3a_global). -export([run/0, f/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> trace_t3a_global:f(), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_global,f,0},true,[global]), P ! go, receive {trace,P,call,{trace_t3a_global,f,[]}} -> ok after 1000 -> missing end. f() -> ok.",
    );
}

#[test]
fn trace_pattern_return_trace_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_return",
        "-module(trace_t3a_return). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_return,f,0}, [{'_',[],[{return_trace}]}],[local]), P ! go, receive {trace,P,return_from,{trace_t3a_return,f,0},ok} -> ok after 1000 -> missing end. f() -> ok.",
    );
}

#[test]
fn trace_pattern_message_true_omits_extra_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_message_true",
        "-module(trace_t3a_message_true). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(a,a), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_message_true,f,2}, [{'_',[],[{message,4711},{message,true}]}],[local]), P ! go, receive {trace,P,call,{trace_t3a_message_true,f,[a,a]}} -> receive done -> ok after 1000 -> no_done end; Other -> Other after 1000 -> missing end. f(_,_) -> ok.",
    );
}

#[test]
fn trace_pattern_silent_flag_updates_match_otp() {
    trace_pattern_diff(
        "trace_t3a_silent_flag",
        "-module(trace_t3a_silent_flag). -export([run/0,f/1]). run() -> Parent=self(), P=spawn(fun() -> receive go -> trace_t3a_silent_flag:f(start), trace_t3a_silent_flag:f(c), trace_t3a_silent_flag:f(stop), trace_t3a_silent_flag:f(d), Parent ! done end end), erlang:trace(P,true,[call,silent]), erlang:trace_pattern({trace_t3a_silent_flag,f,1}, [{[start],[],[{silent,false},{message,start}]},{[stop],[],[{silent,true},{message,stop}]},{['$1'],[],[{message,'$1'}]}],[global]), P ! go, receive done -> flush([]) end. flush(A) -> receive {trace,_,call,Call,Extra} -> flush([{Call,Extra}|A]); {trace,_,call,Call} -> flush([{Call,none}|A]) after 20 -> lists:reverse(A) end. f(_) -> ok.",
    );
}

#[test]
fn trace_pattern_silent_global_match_spec_matches_suite() {
    trace_pattern_diff(
        "trace_t3a_silent_global_suite",
        "-module(trace_t3a_silent_global_suite). -export([run/0,runner/1,f1/1]).\nrun() -> Parent=self(), P=spawn(trace_t3a_silent_global_suite,runner,[Parent]), erlang:trace(P,true,[call,silent]), erlang:trace_pattern({trace_t3a_silent_global_suite,f1,1}, [{[start],[],[{silent,false},{message,start}]},{[stop],[],[{silent,true},{message,stop}]},{[miss],[],[{silent,neither_true_nor_false},{message,miss}]},{['$1'],[],[{message,'$1'}]}],[global]), P ! go, receive done -> flush([]) end.\nrunner(Parent) -> receive go -> trace_t3a_silent_global_suite:f1(a), trace_t3a_silent_global_suite:f1(miss), trace_t3a_silent_global_suite:f1(b), trace_t3a_silent_global_suite:f1(start), trace_t3a_silent_global_suite:f1(c), f1(d), trace_t3a_silent_global_suite:f1(miss), trace_t3a_silent_global_suite:f1(e), trace_t3a_silent_global_suite:f1(stop), trace_t3a_silent_global_suite:f1(f), Parent ! done end.\nflush(A) -> receive {trace,_,call,Call,Extra} -> flush([{call,Call,Extra}|A]); {trace,_,call,Call} -> flush([{call,Call,none}|A]) after 20 -> lists:reverse(A) end.\nf1(_) -> ok.",
    );
}

#[test]
fn trace_pattern_silent_local_match_spec_matches_suite() {
    trace_pattern_diff(
        "trace_t3a_silent_local_suite",
        "-module(trace_t3a_silent_local_suite). -export([run/0,runner/1,f1/1]).\nrun() -> Parent=self(), P=spawn(trace_t3a_silent_local_suite,runner,[Parent]), erlang:trace(P,true,[call,silent]), erlang:trace_pattern({trace_t3a_silent_local_suite,f1,1}, [{[start],[],[{silent,false},{message,start}]},{[stop],[],[{silent,true},{message,stop}]},{['$1'],[],[{message,'$1'}]}],[local]), P ! go, receive done -> flush([]) end.\nrunner(Parent) -> receive go -> trace_t3a_silent_local_suite:f1(a), f1(b), trace_t3a_silent_local_suite:f1(start), trace_t3a_silent_local_suite:f1(c), f1(d), f1(stop), trace_t3a_silent_local_suite:f1(e), f1(f), Parent ! done end.\nflush(A) -> receive {trace,_,call,Call,Extra} -> flush([{call,Call,Extra}|A]); {trace,_,call,Call} -> flush([{call,Call,none}|A]) after 20 -> lists:reverse(A) end.\nf1(_) -> ok.",
    );
}

#[test]
fn trace_pattern_caller_line_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_caller_line",
        "-module(trace_t3a_caller_line). -export([run/0,runner/1,f2/0,f3/0]).\nrun() -> Parent=self(), P=spawn(trace_t3a_caller_line,runner,[Parent]), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_caller_line,f2,0}, [{[],[],[{message,{caller_line}}]}],[global]), P ! go, receive {trace,P,call,{trace_t3a_caller_line,f2,[]},Caller} -> Caller after 1000 -> missing end.\nrunner(Parent) -> receive go -> f3(), Parent ! done end.\nf3() -> trace_t3a_caller_line:f2(), ok.\nf2() -> ok.",
    );
}

#[test]
fn trace_pattern_message_false_keeps_return_trace_matches_otp() {
    trace_pattern_diff(
        "trace_t3b_msg_false",
        "-module(trace_t3b_msg_false). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(1), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3b_msg_false,f,1}, [{'_',[],[{return_trace},{message,false}]}],[local]), P ! go, receive {trace,P,return_from,{trace_t3b_msg_false,f,1},ok} -> receive {trace,P,call,_} -> call_traced after 200 -> ok end after 1000 -> missing end. f(_) -> ok.",
    );
}

#[test]
fn trace_pattern_bif_return_and_apply_match_otp() {
    trace_pattern_diff(
        "trace_t3b_bif_apply",
        "-module(trace_t3b_bif_apply). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> catch erlang:apply(erlang,error,[x]), catch erlang:throw(y), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({erlang,error,1}, [{'_',[],[{exception_trace}]}],[global]), erlang:trace_pattern({erlang,throw,1}, [{'_',[],[{exception_trace}]}],[global]), P ! go, receive done -> ok end, flush(). flush() -> receive {trace,_,Tag,MFA,R} -> [{Tag,MFA,R}|flush()]; {trace,_,Tag,MFA} -> [{Tag,MFA}|flush()] after 300 -> [] end.",
    );
}

#[test]
fn trace_pattern_on_load_state_matches_otp() {
    trace_pattern_diff(
        "trace_t3b_on_load",
        "-module(trace_t3b_on_load). -export([run/0]). run() -> A=erlang:trace_pattern(on_load, [], []), B=erlang:trace_info(on_load, traced), C=erlang:trace_pattern(on_load, true, [local]), D=erlang:trace_info(on_load, traced), E=erlang:trace_pattern(on_load, false, [local]), F=erlang:trace_info(on_load, match_spec), G=catch erlang:trace_pattern({'_',foo,1}, true, []), {A,B,C,D,E,F,element(1,G)}.",
    );
}

#[test]
fn trace_pattern_exception_trace_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_exception",
        "-module(trace_t3a_exception). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> try f() catch error:boom -> ok end, Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_exception,f,0}, [{'_',[],[{exception_trace}]}],[local]), P ! go, receive {trace,P,exception_from,{trace_t3a_exception,f,0},{error,boom}} -> ok after 1000 -> missing end. f() -> erlang:error(boom).",
    );
}

#[test]
fn trace_pattern_exception_trace_includes_successful_return_like_otp() {
    trace_pattern_diff(
        "trace_t3a_exception_return",
        "-module(trace_t3a_exception_return). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> receive go -> f(), Parent ! done end end), erlang:trace(P,true,[call]), erlang:trace_pattern({trace_t3a_exception_return,f,0}, [{'_',[],[{exception_trace}]}],[local]), P ! go, receive {trace,P,return_from,{trace_t3a_exception_return,f,0},ok} -> receive done -> ok after 1000 -> trace_only end after 1000 -> missing end. f() -> ok.",
    );
}

#[test]
fn trace_pattern_return_to_matches_otp() {
    trace_pattern_diff(
        "trace_t3a_return_to",
        "-module(trace_t3a_return_to). -export([run/0]). run() -> Parent=self(), P=spawn(fun() -> worker(Parent) end), erlang:trace(P,true,[call,return_to]), erlang:trace_pattern({trace_t3a_return_to,f,0},true,[local]), P ! go, receive {trace,P,return_to,{trace_t3a_return_to,worker,1}} -> ok after 1000 -> missing end. worker(Parent) -> receive go -> f(), Parent ! done end. f() -> ok.",
    );
}

#[test]
fn return_to_trace_preserves_live_y_registers_like_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping return_to stack differential test");
        return;
    };
    let source = "-module(trace_t3a_return_to_stack). -export([run/0,g/1,h/1]). run() -> [t(Action,FlagMode) || Action <- [none,return_trace,exception_trace], FlagMode <- [call,return_to]]. t(Action,FlagMode) -> Tracer=spawn(fun() -> receive after infinity -> ok end end), OldGL=group_leader(), GL=spawn(fun Loop() -> receive {io_request,From,ReplyAs,_} -> From ! {io_reply,ReplyAs,ok}, Loop(); stop -> ok end end), true=group_leader(GL,self()), Actions=case Action of none -> []; return_trace -> [return_trace]; exception_trace -> [exception_trace] end, Mprog=[{'_',[],Actions}], Flags=case FlagMode of call -> [call]; return_to -> [call,return_to] end, erlang:trace_pattern({trace_t3a_return_to_stack,'_','_'},Mprog,[local]), erlang:trace(self(),true,[{tracer,Tracer}|Flags]), A=g(3), R=try io:format(\"\",[]) of V -> V catch C:E -> {C,E} end, erlang:trace(self(),false,[{tracer,Tracer}|Flags]), erlang:trace_pattern({trace_t3a_return_to_stack,'_','_'},false,[local]), true=group_leader(OldGL,self()), GL ! stop, {A,R}. g(X) -> h(X)+1. h(X) -> X*2.";
    let module = "trace_t3a_return_to_stack";
    let beam = reference.compile_named(module, source, &[]).unwrap();
    reference.load(module, &beam).unwrap();
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let actual = vm.eval_scheduled(module, "run", &[], 1).unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn trace_send_flag_is_recorded_and_cleared() {
    trace_pattern_diff(
        "trace_u_send",
        "-module(trace_u_send). -export([run/0]). run() -> P=self(), 1=erlang:trace(P,true,[send]), On=erlang:trace_info(P,flags), 1=erlang:trace(P,false,[send]), {On,erlang:trace_info(P,flags)}.",
    );
}

#[test]
fn trace_receive_flag_is_recorded() {
    trace_pattern_diff(
        "trace_u_recv",
        "-module(trace_u_recv). -export([run/0]). run() -> P=self(), 1=erlang:trace(P,true,['receive']), On=erlang:trace_info(P,flags), 1=erlang:trace(P,false,['receive']), {On,erlang:trace_info(P,flags)}.",
    );
}

#[test]
fn trace_procs_flags_are_recorded() {
    trace_pattern_diff(
        "trace_u_procs",
        "-module(trace_u_procs). -export([run/0]). run() -> P=self(), 1=erlang:trace(P,true,[procs,set_on_spawn,set_on_link]), On=erlang:trace_info(P,flags), 1=erlang:trace(P,false,[procs,set_on_spawn,set_on_link]), {On,erlang:trace_info(P,flags)}.",
    );
}

#[test]
fn trace_timestamp_flags_are_recorded() {
    trace_pattern_diff(
        "trace_u_ts",
        "-module(trace_u_ts). -export([run/0]). run() -> P=self(), 1=erlang:trace(P,true,[timestamp,monotonic_timestamp,strict_monotonic_timestamp]), On=erlang:trace_info(P,flags), 1=erlang:trace(P,false,[timestamp,monotonic_timestamp,strict_monotonic_timestamp]), {On,erlang:trace_info(P,flags)}.",
    );
}

#[test]
fn trace_receive_message_shape_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping trace differential test");
        return;
    };
    let beam = reference.compile_named("trace_t1_shape", "-module(trace_t1_shape). -export([run/0]). run() -> Parent=self(), Child=spawn(fun() -> receive ping -> ok end end), erlang:trace(Child,true,['receive']), Child ! ping, receive {trace,Child,'receive',ping} -> {trace,is_pid(Child),'receive',ping} after 1000 -> timeout end.", &[]).unwrap();
    reference.load("trace_t1_shape", &beam).unwrap();
    let expected = reference.call("trace_t1_shape", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled("trace_t1_shape", "run", &[], 2).unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn trace_send_message_shape_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping trace send differential test");
        return;
    };
    let source = "-module(trace_t1_send). -export([run/0]). run() -> Parent=self(), Child=spawn(fun() -> receive go -> Parent ! done end end), erlang:trace(Child,true,[send]), Child ! go, receive {trace,Child,send,done,Parent} -> {send,is_pid(Child)} after 1000 -> timeout end.";
    let beam = reference
        .compile_named("trace_t1_send", source, &[])
        .unwrap();
    reference.load("trace_t1_send", &beam).unwrap();
    let expected = reference.call("trace_t1_send", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled("trace_t1_send", "run", &[], 2).unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn trace_timestamp_event_shape_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping trace timestamp differential test");
        return;
    };
    let source = "-module(trace_t1_timestamp). -export([run/0]). run() -> Parent=self(), Child=spawn(fun() -> receive ping -> ok end end), erlang:trace(Child,true,['receive',timestamp]), Child ! ping, receive {trace_ts,Child,'receive',ping,Stamp} -> {timestamp,is_tuple(Stamp),tuple_size(Stamp)} after 1000 -> timeout end.";
    let beam = reference
        .compile_named("trace_t1_timestamp", source, &[])
        .unwrap();
    reference.load("trace_t1_timestamp", &beam).unwrap();
    let expected = reference.call("trace_t1_timestamp", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("trace_t1_timestamp", "run", &[], 2)
        .unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn trace_info_flags_and_tracer_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping trace_info differential test");
        return;
    };
    let source = "-module(trace_t1_info). -export([run/0]). run() -> P=self(), erlang:trace(P,true,[send,timestamp]), {erlang:trace_info(P,flags),element(1,erlang:trace_info(P,tracer)),is_pid(element(2,erlang:trace_info(P,tracer)))}.";
    let beam = reference
        .compile_named("trace_t1_info", source, &[])
        .unwrap();
    reference.load("trace_t1_info", &beam).unwrap();
    let expected = reference.call("trace_t1_info", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm.eval_scheduled("trace_t1_info", "run", &[], 2).unwrap();
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn trace_sessions_keep_independent_process_flags() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping trace session differential test");
        return;
    };
    let source = "-module(trace_t4_sessions). -export([run/0]). run() -> Parent=self(), A=trace:session_create(a,Parent,[]), B=trace:session_create(b,Parent,[]), P=spawn(fun() -> receive go -> Parent ! payload, receive stop -> ok end end end), trace:process(A,P,true,[send]), trace:process(B,P,true,['receive']), P ! go, R1=receive {trace,P,send,payload,Parent} -> true after 1000 -> false end, R2=receive {trace,P,'receive',go} -> true after 1000 -> false end, I1=trace:info(A,P,flags), I2=trace:info(B,P,flags), P ! stop, trace:session_destroy(A), trace:session_destroy(B), {R1,R2,I1,I2}.";
    let beam = reference
        .compile_named("trace_t4_sessions", source, &[])
        .unwrap();
    reference.load("trace_t4_sessions", &beam).unwrap();
    let expected = reference.call("trace_t4_sessions", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("trace_t4_sessions", "run", &[], 2)
        .unwrap_or_else(|error| panic!("session VM error: {error:?}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn trace_session_destroy_is_idempotent() {
    trace_pattern_diff(
        "trace_destroy_breakpoint",
        r#"
            -module(trace_destroy_breakpoint).
            -export([run/0]).
            run() ->
                MFA = {erlang, self, 0},
                S = trace:session_create(trace_test, self(), []),
                1 = trace:function(S, MFA, true, []),
                {traced, global} = trace:info(S, MFA, traced),
                [{trace_test, _}] = Before = trace:session_info(MFA),
                true = trace:session_destroy(S),
                [] = trace:session_info(MFA),
                false = trace:session_destroy(S),
                Before.
        "#,
    );
}

#[test]
fn trace_sessions_store_flags_independently() {
    trace_pattern_diff(
        "trace_u_sessions",
        "-module(trace_u_sessions). -export([run/0]). run() -> P=self(), A=trace:session_create(a,P,[]), B=trace:session_create(b,P,[]), 1=trace:process(A,P,true,[send]), 1=trace:process(B,P,true,['receive']), R={trace:info(A,P,flags),trace:info(B,P,flags)}, trace:session_destroy(A), trace:session_destroy(B), R.",
    );
}

#[test]
fn trace_session_info_all_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping trace session info differential test");
        return;
    };
    let source = "-module(trace_t4_session_info). -export([run/0]). run() -> Before=trace:session_info(all), S=trace:session_create(sample,self(),[]), During=trace:session_info(all), 1=trace:process(S,self(),true,[send]), Tracees=trace:session_info(self()), true=trace:session_destroy(S), After=trace:session_info(all), {Before,During,Tracees,After}.";
    let beam = reference
        .compile_named("trace_t4_session_info", source, &[])
        .unwrap();
    reference.load("trace_t4_session_info", &beam).unwrap();
    let expected = reference.call("trace_t4_session_info", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("trace_t4_session_info", "run", &[], 2)
        .unwrap_or_else(|error| panic!("session info VM error: {error:?}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn trace_session_info_process_and_port_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping per-tracee session info differential test");
        return;
    };
    let source = "-module(trace_t4_tracee_info). -export([run/0]). run() -> S=trace:session_create(sample,self(),[]), 1=trace:process(S,self(),true,[procs]), Port=hd(erlang:ports()), 1=trace:port(S,Port,true,[ports]), Result={trace:session_info(self()),trace:session_info(Port)}, trace:session_destroy(S), Result.";
    let beam = reference
        .compile_named("trace_t4_tracee_info", source, &[])
        .unwrap();
    reference.load("trace_t4_tracee_info", &beam).unwrap();
    let expected = reference.call("trace_t4_tracee_info", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("trace_t4_tracee_info", "run", &[], 2)
        .unwrap_or_else(|error| panic!("per-tracee session info VM error: {error:?}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn trace_session_destroy_while_tracee_is_suspended_matches_otp() {
    trace_pattern_diff(
        "trace_t4_destroy_mid_trace",
        "-module(trace_t4_destroy_mid_trace). -export([run/0]). run() -> Parent=self(), Session=trace:session_create(sample,Parent,[]), Tracee=spawn(fun() -> receive begin_trace -> Parent!ready, receive continue_trace -> Parent!finished end end end), 1=trace:process(Session,Tracee,true,[send]), Tracee!begin_trace, receive ready -> ok end, true=trace:session_destroy(Session), Tracee!continue_trace, receive finished -> ok end, Event=receive {trace,Tracee,send,finished,Parent} -> leaked after 25 -> clean end, {Event,trace:session_info(Tracee)}.",
    );
}

#[test]
fn trace_session_destroy_info_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping trace session destroy differential test");
        return;
    };
    let source = "-module(trace_t4_destroy_info). -export([run/0,exported/1]). run() -> S=trace:session_create(sample,self(),[]), Exp={trace_t4_destroy_info,exported,1}, Loc={trace_t4_destroy_info,local,1}, CallMS=[{[arg],[],[]}], SendMS=[{[self(),message],[],[]}], RecvMS=[{[node(),self(),message],[],[]}], A=trace:function(S,Exp,CallMS,[global]), B=trace:function(S,Loc,CallMS,[local]), C=trace:function(S,on_load,CallMS,[local]), D=trace:send(S,SendMS,[]), E=trace:recv(S,RecvMS,[]), F=trace:process(S,new_processes,true,[all]), G=trace:port(S,new_ports,true,[all]), H=trace:process(S,self(),true,[procs]), [Port|_]=erlang:ports(), I=trace:port(S,Port,true,[ports]), Info={[A,B,C,D,E,F,G,H,I],[trace:session_info(X) || X <- [Exp,Loc,on_load,send,'receive',new_processes,new_ports,self(),Port]],[trace:info(S,X,traced) || X <- [Exp,Loc,on_load]],[trace:info(S,X,flags) || X <- [new_processes,new_ports,self(),Port]],[norm_ms(trace:info(S,send,match_spec)),norm_ms(trace:info(S,'receive',match_spec))]}, true=trace:session_destroy(S), After=[trace:session_info(X) || X <- [Exp,Loc,on_load,send,'receive',new_processes,new_ports,self(),Port]], {Info,After}. norm_ms({match_spec,[{[Pid,message],[],[]}]}) -> {match_spec,[{[is_pid(Pid),message],[],[]}]}; norm_ms({match_spec,[{[Node,Pid,message],[],[]}]}) -> {match_spec,[{[Node,is_pid(Pid),message],[],[]}]}. exported(_) -> ok. local(_) -> ok.";
    let beam = reference
        .compile_named("trace_t4_destroy_info", source, &[])
        .unwrap();
    reference.load("trace_t4_destroy_info", &beam).unwrap();
    let expected = reference.call("trace_t4_destroy_info", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("trace_t4_destroy_info", "run", &[], 2)
        .unwrap_or_else(|error| panic!("trace session destroy VM error: {error:?}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn trace_session_gc_drop_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping trace session GC differential test");
        return;
    };
    let source = "-module(trace_t4_session_gc). -export([run/0,helper/0]). run() -> erts_debug:set_internal_state(available_internal_state,true), Before=trace:session_info(all), make_session(self()), erase(session), garbage_collect(), wait(5), After=trace:session_info(all), Functions=trace:session_info({trace_t4_session_gc,helper,0}), {Before,After,Functions}. make_session(Parent) -> Session=trace:session_create(sample,Parent,[]), put(session,Session), 1=trace:process(Session,Parent,true,[send]), 1=trace:function(Session,{trace_t4_session_gc,helper,0},true,[global]), ok. wait(0) -> ok; wait(N) -> ok=erts_debug:set_internal_state(wait,thread_progress), wait(N-1). helper() -> ok.";
    let beam = reference
        .compile_named("trace_t4_session_gc", source, &[])
        .unwrap();
    reference.load("trace_t4_session_gc", &beam).unwrap();
    let expected = reference.call("trace_t4_session_gc", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("trace_t4_session_gc", "run", &[], 2)
        .unwrap_or_else(|error| panic!("trace session GC VM error: {error:?}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn trace_session_dropped_with_process_dictionary_entry_matches_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping process dictionary session GC test");
        return;
    };
    // The dictionary is a GC root on the process heap: erasing the only strong handle and
    // collecting destroys the session, and the weak handle then fails with badarg.
    let source = "-module(trace_t8_dict_gc). -export([run/0]). run() -> erts_debug:set_internal_state(available_internal_state,true), [put({k,I},lists:seq(1,I*7)) || I <- lists:seq(1,13)], Weak=make_session(), erase(session), garbage_collect(), wait(5), After=trace:session_info(all), {'EXIT',{Reason,_}}=(catch trace:info(Weak,on_load,traced)), {After,Reason,length(get())}. make_session() -> {_,Weak}=Session=trace:session_create(sample,self(),[]), put(session,Session), 1=trace:process(Weak,self(),true,[procs]), Weak. wait(0) -> ok; wait(N) -> ok=erts_debug:set_internal_state(wait,thread_progress), wait(N-1).";
    let beam = reference
        .compile_named("trace_t8_dict_gc", source, &[])
        .unwrap();
    reference.load("trace_t8_dict_gc", &beam).unwrap();
    let expected = reference.call("trace_t8_dict_gc", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("trace_t8_dict_gc", "run", &[], 2)
        .unwrap_or_else(|error| panic!("dictionary session GC VM error: {error:?}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn weak_trace_session_handles_match_otp() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping weak trace session differential test");
        return;
    };
    let source = "-module(trace_t4_weak_handle). -export([run/0,helper/0]). run() -> Parent=self(), {_,Weak}=trace:session_create(sample,Parent,[]), 1=trace:process(Weak,Parent,true,[send]), 1=trace:function(Weak,{trace_t4_weak_handle,helper,0},true,[local]), [Weak]=trace:session_info({trace_t4_weak_handle,helper,0}), Flags=trace:info(Weak,Parent,flags), Destroyed=trace:session_destroy(Weak), {Flags,Destroyed,trace:session_info(all)}. helper() -> ok.";
    let beam = reference
        .compile_named("trace_t4_weak_handle", source, &[])
        .unwrap();
    reference.load("trace_t4_weak_handle", &beam).unwrap();
    let expected = reference.call("trace_t4_weak_handle", "run", &[]);
    let mut vm = crate::boot::test_node();
    crate::fixture_code::load(&mut vm, &beam).unwrap();
    let actual = vm
        .eval_scheduled("trace_t4_weak_handle", "run", &[], 2)
        .unwrap_or_else(|error| panic!("weak session handle VM error: {error:?}"));
    similar_asserts::assert_eq!(expected, CallResult::Ok(actual.term));
}

#[test]
fn trace_session_routes_call_events_and_keeps_legacy_info_isolated() {
    trace_pattern_diff(
        "trace_t4_session_call",
        "-module(trace_t4_session_call). -export([run/0, f/0]). run() -> Parent=self(), S=trace:session_create(sample,undefined,[]), Tracer=spawn(fun() -> 1=trace:process(S,Parent,true,[call]), Count=trace:function(S,{trace_t4_session_call,f,0},true,[global]), Parent!{ready,Count}, receive Event={trace,Parent,call,{trace_t4_session_call,f,[]}} -> Parent!Event after 1000 -> ok end end), {ready,PatternCount}=receive Ready -> Ready after 1000 -> timeout end, SessionFlags=trace:info(S,Parent,flags), LegacyFlags=erlang:trace_info(Parent,flags), Pattern=trace:info(S,{trace_t4_session_call,f,0},traced), trace_t4_session_call:f(), Event=receive {trace,Pid,call,{trace_t4_session_call,f,[]}} when Pid =:= Parent -> {trace,is_pid(Pid),call,{trace_t4_session_call,f,[]}} after 1000 -> missing end, {is_pid(Tracer),PatternCount,SessionFlags,LegacyFlags,Pattern,Event}. f() -> ok.",
    );
}

#[test]
fn call_trace_flags_do_not_cross_trace_sessions() {
    trace_pattern_diff(
        "trace_t4_session_call_isolation",
        "-module(trace_t4_session_call_isolation). -export([run/0,f/0]). run() -> Parent=self(), A=trace:session_create(a,Parent,[]), B=trace:session_create(b,Parent,[]), 1=trace:process(A,Parent,true,[call]), 1=trace:function(B,{trace_t4_session_call_isolation,f,0},true,[global]), trace_t4_session_call_isolation:f(), Event=receive {trace,Parent,call,{trace_t4_session_call_isolation,f,[]}} -> unexpected after 0 -> quiet end, trace:session_destroy(A), trace:session_destroy(B), Event. f() -> ok.",
    );
}

#[test]
fn trace_session_inherits_process_flags_on_spawn() {
    trace_pattern_diff(
        "trace_t4_session_spawn",
        "-module(trace_t4_session_spawn). -export([run/0]). run() -> Parent=self(), S=trace:session_create(sample,undefined,[]), 1=trace:process(S,Parent,true,[send,set_on_spawn]), P=spawn(fun() -> Parent!ready, receive hello -> Parent!ack end end), receive ready -> ok after 1000 -> timeout end, P!hello, receive ack -> ok after 1000 -> timeout end, (fun Collect(0,Acc) -> lists:reverse(Acc); Collect(N,Acc) -> receive {trace,Tracee,send,Message,To} when (Tracee =:= Parent orelse Tracee =:= P) andalso (Message =:= hello orelse Message =:= ack) -> Collect(N-1,[{is_pid(Tracee),Message,is_pid(To)}|Acc]) after 1000 -> timeout end end)(2,[]).",
    );
}

#[test]
fn trace_pattern_with_empty_flags_is_a_global_call_trace() {
    trace_pattern_diff(
        "trace_t5_empty_flags",
        "-module(trace_t5_empty_flags). -export([run/0,f/1]). f(X) -> X. run() -> Me=self(), T=spawn(fun() -> receive {go,From} -> erlang:trace(From,true,[call]), erlang:trace_pattern({trace_t5_empty_flags,f,1},[],[]), From ! armed, receive stop -> ok end end end), T!{go,Me}, receive armed -> ok end, trace_t5_empty_flags:f(1), receive {trace,Me,call,{trace_t5_empty_flags,f,[1]}} -> T!stop, ok after 1000 -> timeout end.",
    );
}

#[test]
fn match_trace_action_updates_tracee_before_next_receive() {
    trace_pattern_diff(
        "trace_t3_match_action_order",
        "-module(trace_t3_match_action_order). -export([run/0,control/3]). run() -> Parent=self(), Tracee=spawn(fun() -> receive stop -> Parent!done end end), 1=erlang:trace(Tracee,true,['receive',{tracer,Parent}]), 1=erlang:trace_pattern({trace_t3_match_action_order,control,3},[{['$1','$2','$3'],[],[{trace,'$1','$2','$3'}]}],[{meta,Parent}]), _Controller=spawn(fun() -> control(Tracee,['receive'],[]), Tracee!stop end), receive done -> ok after 1000 -> timeout end, Result=receive {trace,Tracee,'receive',stop} -> unexpected after 0 -> quiet end, erlang:trace_pattern({trace_t3_match_action_order,control,3},false,[meta]), Result. control(_,_,_) -> ok.",
    );
}

#[test]
fn match_trace_action_does_not_restore_a_dead_tracer() {
    trace_pattern_diff(
        "trace_t3_dead_tracer_action",
        "-module(trace_t3_dead_tracer_action). -export([run/0,f/1]). run() -> Self=self(), TFun=fun F() -> receive M -> Self!M, F() end end, {Tracer,MRef}=spawn_monitor(TFun), MetaTracer=spawn_link(TFun), 1=erlang:trace_pattern({trace_t3_dead_tracer_action,f,1},[{'_',[],[{message,false},{trace,[],[call,{const,{tracer,Tracer}}]}]}],[{meta,MetaTracer}]), f(1), {tracer,Tracer}=erlang:trace_info(self(),tracer), exit(Tracer,stop), receive {'DOWN',MRef,_,_,_} -> ok end, f(2), Result=erlang:trace_info(self(),tracer), erlang:trace_pattern({trace_t3_dead_tracer_action,f,1},false,[meta]), Result. f(_) -> ok.",
    );
}

#[test]
fn send_pattern_message_results_outlive_the_match_program() {
    trace_pattern_diff(
        "trace_t7_send_message",
        "-module(trace_t7_send_message). -export([run/0,sender/0]). sender() -> receive {go,To,M} -> To ! M, sender() end. run() -> R=spawn(fun L() -> receive _ -> L() end end), S=spawn(trace_t7_send_message,sender,[]), 1=erlang:trace(S,true,[send]), erlang:trace_pattern(send,[{['_','_'],[],[{message,\"4711\"}]}],[]), Strings=[begin S ! {go,R,m}, receive {trace,S,send,m,R,X} -> X after 1000 -> timeout end end || _ <- lists:seq(1,8)], erlang:trace_pattern(send,[{['_','_'],[],[{message,{process_dump}}]}],[]), S ! {go,R,m}, Dump=receive {trace,S,send,m,R,D} -> is_binary(D) after 1000 -> timeout end, {Strings,Dump}.",
    );
}

#[test]
fn new_process_tracing_reaches_funs_spawned_with_spawn_1() {
    trace_pattern_diff(
        "trace_t6_new_fun_spawn",
        "-module(trace_t6_new_fun_spawn). -export([run/0]). run() -> Me=self(), T=spawn(fun() -> erlang:trace(new,true,[send]), Me!armed, receive stop -> ok end end), receive armed -> ok end, W=spawn(fun() -> receive go -> Me!done end end), {flags,F}=erlang:trace_info(W,flags), W!go, receive done -> ok end, T!stop, F.",
    );
}
