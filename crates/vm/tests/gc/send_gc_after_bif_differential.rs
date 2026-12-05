//! Garbage collection after the `send` instruction against erl 29.1.1: erts runs `send` through
//! the light-BIF path, so a send that returns with heap fragments larger than the free heap
//! collects at once. The process builds a tuple that does not fit its heap, returns to a shallow
//! stack and sends; the heap and stack sizes of every collection must equal erl's.

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;

const SOURCE: &str = r##"
-module(send_gc_after_bif_differential).
-export([run/1, body/4, deep/3, t/3]).

run(K) ->
    [one(Kind, K) || Kind <- [send, send_name, bif]].

one(Kind, K) ->
    Me = self(),
    catch unregister(send_gc_target),
    true = register(send_gc_target, Me),
    Tracer = spawn(fun() -> collect([]) end),
    {P, Mon} = spawn_monitor(send_gc_after_bif_differential, body, [Me, Kind, 10, K]),
    receive {ready, P} -> ok end,
    wait_waiting(P),
    1 = erlang:trace(P, true, [garbage_collection, {tracer, Tracer}]),
    P ! {go, Me},
    receive done -> ok end,
    %% P enqueues its trace messages to the tracer before it exits; `done` alone is sent before
    %% the collection that follows the send, so the dump could overtake that event.
    receive {'DOWN', Mon, process, P, normal} -> ok end,
    %% The tracee's trace messages may still sit in its trace_msg_q; trace_delivered/1 is the barrier.
    TD = erlang:trace_delivered(P),
    receive {trace_delivered, P, TD} -> ok end,
    Tracer ! {dump, self()},
    receive {events, L} -> {Kind, [event(E) || {trace, _, gc_minor_start, _} = E <- L]} end.

%% Tracing starts only once P is blocked in `receive {go, _}` (it announces `ready` right before
%% it; a bare status check could catch the receive inside `ensure_loaded`), so the collections
%% traced are those of `deep`/`send` and not of P's start-up.
wait_waiting(P) ->
    case process_info(P, status) of
        {status, waiting} -> ok;
        _ -> erlang:yield(), wait_waiting(P)
    end.

body(Parent, Kind, D, K) ->
    code:ensure_loaded(send_gc_after_bif_differential),
    Parent ! {ready, self()},
    receive {go, Me} -> ok end,
    send_gc_after_bif_differential:deep(Kind, D, K),
    case Kind of
        send -> Me ! done;
        send_name -> send_gc_target ! done;
        bif -> erlang:phash2(K), Me ! done
    end.

deep(Kind, 0, K) -> t(Kind, K, x);
deep(Kind, D, K) -> {deep(Kind, D - 1, K), D}.

t(_Kind, K, _) ->
    P = erlang:make_tuple(K, 0),
    X = integer_to_list(5555),
    {P, X, length(X)}.

event({trace, _, _, Info}) ->
    [proplists:get_value(K, Info) || K <- [heap_size, stack_size]].

collect(Acc) ->
    receive
        {dump, From} -> From ! {events, lists:reverse(Acc)};
        {trace, _, _, _} = E -> collect([E | Acc]);
        _ -> collect(Acc)
    end.
"##;

fn assert_matches_otp(k: i64) {
    let reference = match RefErl::start() {
        Ok(reference) => reference,
        Err(_) => {
            eprintln!("erl unavailable; skipping send GC differential");
            return;
        }
    };
    let beam = reference
        .compile_named("send_gc_after_bif_differential", SOURCE, &[])
        .expect("compile send_gc_after_bif_differential");
    reference
        .load("send_gc_after_bif_differential", &beam)
        .expect("load into erl");
    let expected = reference.call(
        "send_gc_after_bif_differential",
        "run",
        &[OwnedTerm::Int(k)],
    );
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled(
            "send_gc_after_bif_differential",
            "run",
            &[Term::small(k).unwrap()],
            2,
        )
        .unwrap_or_else(|error| panic!("K {k}: {error}"));
    assert_eq!(expected, CallResult::Ok(actual.term.clone()), "K {k}");
}

#[test]
fn send_after_fragment_matches_otp_192() {
    assert_matches_otp(192);
}

#[test]
fn send_after_fragment_matches_otp_193() {
    assert_matches_otp(193);
}

#[test]
fn send_after_fragment_matches_otp_194() {
    assert_matches_otp(194);
}

#[test]
fn send_after_fragment_matches_otp_range() {
    for k in 185..=200 {
        assert_matches_otp(k);
    }
}
