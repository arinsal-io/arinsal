//! prim_file handle NIFs against erl 29.1.1, called from processes as erts requires
//! (open_nif monitors its caller): handle IO and sparse offsets, the pointer read, allocate
//! and truncate, iovec continuation after 64 cells and argument errors, closing a handle
//! whose owner died (owner_death_callback -> erts_prim_file -> delayed_close_nif),
//! file_desc_to_ref, and socket sendfile reaching the descriptor through the `efile`
//! dyncall (erts/emulator/nifs/common/prim_file_nif.c).

use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::OwnedTerm;
use arinsal_term::Term;

const SOURCE: &str = r##"
-module(prim_file_handles).
-export([run/1]).

dir(Tag) ->
    Base = case os:getenv("TMPDIR") of false -> "/tmp"; T -> T end,
    D = filename:join(Base, "prim_file_handles_" ++ os:getpid() ++ "_" ++ atom_to_list(Tag)),
    case prim_file:make_dir(D) of ok -> ok; {error, eexist} -> ok end,
    D.

cleanup(D, Files) ->
    [prim_file:delete(filename:join(D, F)) || F <- Files],
    prim_file:del_dir(D).

%% #file_info{} without the times and the inode, which differ between the two runs.
info({ok, Info}) ->
    {ok, lists:foldl(fun(I, T) -> setelement(I, T, 0) end, Info, [5, 6, 7, 12])};
info(Other) -> Other.

run(0) ->
    D = dir(io),
    F = filename:join(D, "data"),
    {ok, Fd} = prim_file:open(F, [read, write, binary]),
    R = [prim_file:write(Fd, <<"abc">>),
         prim_file:position(Fd, bof),
         prim_file:read(Fd, 3),
         prim_file:pread(Fd, 1, 2),
         prim_file:pwrite(Fd, 4294967310, <<"Z">>),
         prim_file:pread(Fd, 4294967310, 1),
         prim_file:datasync(Fd),
         prim_file:sync(Fd),
         prim_file:advise(Fd, 0, 8, sequential),
         prim_file:advise(Fd, 0, 8, bogus),
         byte_size(prim_file:get_handle(Fd)),
         info(prim_file:read_handle_info(Fd, [{time, posix}])),
         prim_file:position(Fd, {eof, -1}),
         prim_file:read(Fd, 5),
         prim_file:read(Fd, 1),
         prim_file:position(Fd, {bof, -1}),
         prim_file:close(Fd),
         prim_file:close(Fd),
         prim_file:read(Fd, 1),
         prim_file:read_handle_info(Fd)],
    cleanup(D, ["data"]),
    R;

run(1) ->
    D = dir(pointer),
    F = filename:join(D, "pointer"),
    {ok, Fd} = prim_file:open(F, [read, write, binary]),
    R = [prim_file:write(Fd, <<4:32, 16:32>>),
         prim_file:pwrite(Fd, 16, <<"data">>),
         prim_file:ipread_s32bu_p32bu(Fd, 0, 4),
         prim_file:ipread_s32bu_p32bu(Fd, 0, 3),
         prim_file:ipread_s32bu_p32bu(Fd, 100, 4),
         prim_file:pwrite(Fd, 32, <<8:32, 1000:32>>),
         prim_file:ipread_s32bu_p32bu(Fd, 32, infinity),
         prim_file:allocate(Fd, 20, 32),
         element(2, info(prim_file:read_file_info(F))),
         prim_file:position(Fd, 3),
         prim_file:truncate(Fd),
         element(2, info(prim_file:read_file_info(F))),
         prim_file:close(Fd)],
    cleanup(D, ["pointer"]),
    R;

run(2) ->
    D = dir(iovec),
    F = filename:join(D, "segments"),
    {ok, Fd} = prim_file:open(F, [read, write, binary]),
    Segments = [<<I, (binary:copy(<<I>>, 127 * (I rem 2)))/binary>> || I <- lists:seq(0, 64)],
    R = [catch prim_file:write(Fd, an_atom),
         catch prim_file:read(Fd, 1.0),
         catch prim_file:pread(Fd, 1.0, 1),
         catch prim_file:pwrite(Fd, 1.0, <<"x">>),
         catch prim_file:position(Fd, {bof, 1.0}),
         prim_file:write(Fd, Segments),
         prim_file:pwrite(Fd, 100000, Segments),
         prim_file:pread(Fd, 0, 10000) =:= {ok, iolist_to_binary(Segments)},
         prim_file:pread(Fd, 100000, 10000) =:= {ok, iolist_to_binary(Segments)},
         prim_file:close(Fd)],
    cleanup(D, ["segments"]),
    R;

run(3) ->
    %% The owner dies without closing: the resource monitor fires and erts_prim_file closes
    %% the descriptor (prim_file.erl lets only the owner use the handle, so the descriptor
    %% number is watched: file_desc_to_ref fails with ebadf once it is closed).
    D = dir(owner),
    F = filename:join(D, "owned"),
    Parent = self(),
    {Owner, Ref} = spawn_monitor(fun() ->
        {ok, Fd} = prim_file:open(F, [read, write, binary]),
        ok = prim_file:write(Fd, <<"owned">>),
        <<N:32/native>> = prim_file:get_handle(Fd),
        Parent ! {fd, N}
    end),
    N = receive {fd, N0} -> N0 end,
    receive {'DOWN', Ref, process, Owner, normal} -> ok end,
    R = [wait_closed(N, 500), prim_file:read_file(F)],
    cleanup(D, ["owned"]),
    R;

run(4) ->
    %% file_desc_to_ref wraps a descriptor the other handle owns.
    D = dir(desc),
    F = filename:join(D, "desc"),
    ok = prim_file:write_file(F, <<"fd">>),
    {ok, Fd} = prim_file:open(F, [read, binary]),
    <<N:32/native>> = prim_file:get_handle(Fd),
    {ok, Wrapped} = prim_file:file_desc_to_ref(N, [read, binary]),
    R = [prim_file:file_desc_to_ref(-1, [read]),
         prim_file:read(Wrapped, 2),
         prim_file:read(Fd, 2),
         prim_file:close(Fd),
         prim_file:read(Wrapped, 1)],
    cleanup(D, ["desc"]),
    R;

run(5) ->
    %% socket:sendfile takes the descriptor through the prim_file efile dyncall.
    D = dir(sendfile),
    F = filename:join(D, "payload"),
    Payload = binary:copy(<<"0123456789abcdef">>, 4096),
    ok = prim_file:write_file(F, Payload),
    {ok, L} = socket:open(inet, stream, tcp),
    ok = socket:bind(L, #{family => inet, addr => {127,0,0,1}, port => 0}),
    ok = socket:listen(L),
    {ok, #{port := Port}} = socket:sockname(L),
    {ok, C} = socket:open(inet, stream, tcp),
    ok = socket:connect(C, #{family => inet, addr => {127,0,0,1}, port => Port}),
    {ok, A} = socket:accept(L),
    {ok, Fd} = file:open(F, [read, raw, binary]),
    Sent = socket:sendfile(C, Fd, 100, 10000, infinity),
    {ok, Got} = socket:recv(A, 10000),
    ok = file:close(Fd),
    Closed = socket:sendfile(C, Fd, 0, 1, infinity),
    [socket:close(S) || S <- [C, A, L]],
    cleanup(D, ["payload"]),
    [Sent, Got =:= binary:part(Payload, 100, 10000), Closed].

wait_closed(N, 0) -> prim_file:file_desc_to_ref(N, [read]);
wait_closed(N, Tries) ->
    case prim_file:file_desc_to_ref(N, [read]) of
        {error, ebadf} = Closed -> Closed;
        _ -> receive after 2 -> wait_closed(N, Tries - 1) end
    end.
"##;

fn assert_scenario(reference: &RefErl, scenario: i64) {
    let beam = reference
        .compile_named("prim_file_handles", SOURCE, &[])
        .expect("compile prim_file_handles");
    reference
        .load("prim_file_handles", &beam)
        .expect("load into erl");
    let expected = reference.call("prim_file_handles", "run", &[OwnedTerm::Int(scenario)]);
    let mut vm = crate::common::node();
    crate::common::load_fresh(&mut vm, &beam);
    let actual = vm
        .eval_scheduled(
            "prim_file_handles",
            "run",
            &[Term::small(scenario).unwrap()],
            2,
        )
        .unwrap_or_else(|error| panic!("scenario {scenario}: {error}"));
    similar_asserts::assert_eq!(
        expected,
        CallResult::Ok(actual.term.clone()),
        "scenario {scenario}"
    );
}

fn reference(name: &str) -> Option<RefErl> {
    match RefErl::start() {
        Ok(reference) => Some(reference),
        Err(_) => {
            eprintln!("erl unavailable; skipping {name}");
            None
        }
    }
}

#[test]
fn prim_file_handle_io_matches_otp() {
    let Some(reference) = reference("prim_file_handle_io_matches_otp") else {
        return;
    };
    assert_scenario(&reference, 0);
}

#[test]
fn prim_file_ipread_allocate_truncate_match_otp() {
    let Some(reference) = reference("prim_file_ipread_allocate_truncate_match_otp") else {
        return;
    };
    assert_scenario(&reference, 1);
}

#[test]
fn prim_file_iovec_continuation_and_arguments_match_otp() {
    let Some(reference) = reference("prim_file_iovec_continuation_and_arguments_match_otp") else {
        return;
    };
    assert_scenario(&reference, 2);
}

#[test]
fn prim_file_owner_death_closes_handle_as_otp() {
    let Some(reference) = reference("prim_file_owner_death_closes_handle_as_otp") else {
        return;
    };
    assert_scenario(&reference, 3);
}

#[test]
fn prim_file_file_desc_to_ref_matches_otp() {
    let Some(reference) = reference("prim_file_file_desc_to_ref_matches_otp") else {
        return;
    };
    assert_scenario(&reference, 4);
}

#[test]
fn prim_file_socket_sendfile_dyncall_matches_otp() {
    let Some(reference) = reference("prim_file_socket_sendfile_dyncall_matches_otp") else {
        return;
    };
    assert_scenario(&reference, 5);
}
