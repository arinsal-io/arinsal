//! `mbuf_size` of the `gc_*` trace events and of `process_info(garbage_collection_info)` while
//! messages wait in the queue: with an on-heap queue the fragments of the messages count as heap.

const SOURCE: &str = r#"
-module(gc_info_msgq).
-export([run/0]).
run() -> register(main, self()), [{Queue, From, Token, one(Queue, From, Token)}
          || Queue <- [on_heap, off_heap], From <- [self, other], Token <- [true, false]]
    ++ [{Queue, remote(Queue)} || Queue <- [on_heap, off_heap]].
one(Queue, From, Token) ->
    Me = self(),
    Session = trace:session_create(?MODULE, Me, []),
    Pid = spawn_opt(fun() -> receive go -> ok end, Me ! {info, body(From, Token)} end,
                    [{message_queue_data, Queue}, {min_heap_size, 610}]),
    1 = trace:process(Session, Pid, true, [garbage_collection]),
    Pid ! go,
    From =:= other andalso receive ready -> send(Pid, Token), Pid ! sent end,
    Info = receive {info, I} -> I end,
    Ref = trace:delivered(Session, Pid),
    receive {trace_delivered, Pid, Ref} -> ok end,
    true = trace:session_destroy(Session),
    {Info, events()}.
%% The second request finds the signal queues empty and reads the waiting process directly.
remote(Queue) ->
    Pid = spawn_opt(fun() -> receive stop -> ok end end,
                    [{message_queue_data, Queue}, {min_heap_size, 610}]),
    send(Pid, false),
    Infos = [process_info(Pid, garbage_collection_info) || _ <- [1, 2]],
    Pid ! stop,
    Infos.
body(From, Token) ->
    case From of
        self -> send(self(), Token);
        other -> main ! ready, receive sent -> ok end
    end,
    receive none -> ok after 0 -> ok end,
    Before = sizes(),
    true = garbage_collect(),
    {Before, sizes()}.
send(To, Token) ->
    Token andalso seq_trace:set_token(label, 17),
    [To ! {N, lists:seq(1, 100 * N), <<N:64>>} || N <- [1, 2, 3]],
    seq_trace:set_token([]).
%% The total is that of the three block sizes, as erl_gc.c says.
sizes() ->
    [{total_heap_size, Total}, {garbage_collection_info, Info}] =
        process_info(self(), [total_heap_size, garbage_collection_info]),
    {Total, [proplists:get_value(K, Info) || K <- [old_heap_block_size, heap_block_size, mbuf_size]]}.
events() ->
    receive {trace, _, Tag, Info} -> [{Tag, lists:sort(Info)} | events()] after 0 -> [] end.
"#;

/// Messages larger than the free heap keep their data in a fragment of their own until the next
/// collection. The sizes and the events are those of erl for both kinds of queue, with a
/// `seq_trace` token and without, for a request of the process itself and of another one.
#[test]
fn queued_messages_count_in_mbuf_size() {
    const MODULE: &str = "gc_info_msgq";
    let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("{MODULE}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create the code directory");
    let beam = crate::common::erl_beam(MODULE, SOURCE).expect("erlc");
    std::fs::write(dir.join(format!("{MODULE}.beam")), beam).expect("write beam");
    let cli = crate::common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    // One scheduler: a message from another process finds the receiver waiting.
    let run =
        |program| crate::common::eval_once(program, &["+S", "1:1"], &dir, "gc_info_msgq:run()");
    let (erl, arinsal) = (run(std::path::Path::new("erl")), run(&cli));
    assert!(erl.is_some(), "no result from erl");
    similar_asserts::assert_eq!(erl: erl, arinsal: arinsal);
    std::fs::remove_dir_all(&dir).expect("remove the code directory");
}
