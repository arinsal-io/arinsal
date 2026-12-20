//! Beyond erts: the Y slots of a frame a region allocates hold terms before anything can raise
//! or collect, as in the baseline, where the compiler writes every Y slot first.
//!
//! Each loop below walks a binary (the match is the work its region removes, so the compiler
//! thread installs it) and allocates its frame in the region on every round, keeping its
//! arguments in registers instead of writing the Y slots at once. An earlier call leaves a
//! return address (`v/1`, a frame of zero slots) or a boxed term (`p/1`) in the stack word the
//! new frame's slot reuses. A raise from inside the region (direct `badarith`, a guard BIF's
//! `badarg`) then must not show that return address as a frame of the stack trace, and a
//! collection inside the region must not scan the stale word. Compared against erl 29.1.1.

const SOURCE: &str = r#"
-module(tier2_frame_init).
-export([run/0, s3/3, sbif/3, sgc/3, g/1, h/1, v/1, p/1]).

s3(A, <<B, R/binary>>, Acc) ->
    X = case A of 1 -> g(B); _ -> A + B end,
    h(X),
    s3(A, R, [X | Acc]);
s3(_, <<>>, Acc) -> Acc.

sbif(A, <<B, R/binary>>, Acc) ->
    X = case A of 1 -> g(B); _ -> element(B, A) end,
    h(X),
    sbif(A, R, [X | Acc]);
sbif(_, <<>>, Acc) -> Acc.

sgc(A, <<B, R/binary>>, Acc) ->
    X = case A of 1 -> g(B); _ -> {A, B, [A, B, A, B, A, B]} end,
    h(X),
    sgc(A, R, Acc + B);
sgc(_, <<>>, Acc) -> Acc.

g(X) -> X.
h(X) -> X.

%% A frame of zero slots: its call leaves this function's return address where the next
%% frame's first Y slot goes.
v(X) -> h(X), ok.

%% A frame holding a tuple: the slot keeps a pointer to it after the return.
p(X) -> T = {X, [X]}, h(T), size(T).

%% The exception and stack trace of `F(A, Bin, [])` after `Prep` left its words on the stack;
%% the frames of the shell evaluator below differ with the evaluated expression, and the file
%% of a location with the directory the module was compiled in.
raise(Prep, F, A, Bin) ->
    ?MODULE:Prep(Bin),
    try {ok, ?MODULE:F(A, Bin, [])}
    catch C:E:S ->
        {C, E, [{M, F1, A1, proplists:get_value(line, L)}
                || {M, F1, A1, L} <- S, M =:= ?MODULE orelse M =:= erlang]}
    end.

%% `sgc` many times in a process with a small heap: its tuple and list test collects inside
%% the region with stale words below the stack pointer.
collect(Prep) ->
    Self = self(),
    {Pid, Ref} = spawn_opt(fun() ->
        Res = [begin
                   ?MODULE:Prep(N),
                   Junk = lists:seq(1, N rem 50),
                   R = ?MODULE:sgc(x, list_to_binary(lists:seq(1, N rem 20)), 0),
                   {R, length(Junk)}
               end || N <- lists:seq(1, 3000)],
        Self ! {self(), lists:sum([R + L || {R, L} <- Res])}
    end, [monitor, {min_heap_size, 1}]),
    receive
        {Pid, Res} ->
            receive {'DOWN', Ref, _, _, _} -> ok end,
            Res;
        {'DOWN', Ref, _, _, Why} ->
            {down, Why}
    end.

run() ->
    Raises = [raise(Prep, F, A, Bin) || Prep <- [v, p], F <- [s3, sbif, sgc],
                                        A <- [1, a, 7, {p, q, r}],
                                        Bin <- [<<1>>, <<1, 2, 3>>]],
    Collects = [collect(Prep) || Prep <- [v, p]],
    {Raises, Collects}.
"#;

/// Raises and collections inside a region's frame match erl: no stale return address shows
/// up as a frame, and no stale word is collected.
#[test]
fn tier2_region_frame_slots_hold_terms_before_raise_and_gc() {
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_frame_init", SOURCE)],
        flags: &[],
        hot: "[{tier2_frame_init, F, 3} || F <- [s3, sbif, sgc]]",
        expr: "tier2_frame_init:run()",
    }
    .assert_matches_erl(&[
        "tier2_frame_init:s3/3",
        "tier2_frame_init:sbif/3",
        "tier2_frame_init:sgc/3",
    ]);
}
