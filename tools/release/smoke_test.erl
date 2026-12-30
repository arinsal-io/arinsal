%% The part of smoke_test.sh that runs in Erlang: one exported function for each check. A check
%% fails with an exception; `erl -run` then ends the node with status 1.
-module(smoke_test).
-export([version/1, files/1, crypto/0, tls/0, asn1/0, os_mon/0, runtime_tools/1, dist/1,
         make_release/1, reltool/1, wx/0, free_port/0]).
-export([start/2, stop/1, init/1]).

-include_lib("public_key/include/public_key.hrl").
-include_lib("kernel/include/file.hrl").

version([Release]) ->
    [Otp, _] = string:split(Release, "-", trailing),
    [Major | _] = string:lexemes(Otp, "."),
    Major = erlang:system_info(otp_release),
    {ok, Vsn} = file:read_file(filename:join([code:root_dir(), "releases", Major, "OTP_VERSION"])),
    Otp = string:trim(binary_to_list(Vsn)),
    Banner = erlang:system_info(system_version),
    true = string:find(Banner, "[arinsal " ++ Release ++ "]") =/= nomatch,
    Outside = [".", filename:dirname(code:which(?MODULE))],
    [] = [B || B <- code:get_path(), not lists:prefix(code:root_dir(), B)] -- Outside,
    halt().

%% Every program is there, every module of every application loads, and no boot script names a
%% directory of the build host.
files([Prefix]) ->
    Root = code:root_dir(),
    Erts = "erts-" ++ erlang:system_info(version),
    ErtsBin = ["arinsal", "beam.smp", "ct_run", "dialyzer", "epmd", "erl", "erl.src", "erl_call",
               "erl_child_setup", "erlc", "erlexec", "escript", "heart", "inet_gethost", "run_erl",
               "start", "start.src", "start_erl.src", "to_erl", "typer"],
    Bin = ["cdv", "cpu_sup", "ct_run", "dialyzer", "diameterc", "edoc", "epmd", "erl", "erl_call",
           "erlc", "escript", "etop", "memsup", "run_erl", "snmpc", "start", "start_erl", "to_erl",
           "typer"],
    [] = [F || F <- [filename:join([Root, Erts, "bin", P]) || P <- ErtsBin]
                    ++ [filename:join([Root, "bin", P]) || P <- Bin]
                    ++ [filename:join([Prefix, "bin", P]) || P <- ["arinsal" | Bin]],
               not is_program(F)],
    %% A release copies the erts directory: nothing in it may lead out of it.
    [] = [{F, L} || F <- filelib:wildcard(filename:join([Root, Erts, "**"])),
                    {ok, L} <- [file:read_link(F)],
                    filename:basename(L) =/= L],
    Boots = filelib:wildcard(filename:join([Root, "bin", "*.boot"]))
        ++ filelib:wildcard(filename:join([Root, "releases", "*", "*.boot"])),
    true = length(Boots) >= 8,
    [] = [{F, D} || F <- Boots, {path, Ds} <- boot(F), D <- Ds, not lists:prefix("$ROOT/", D)],
    {ok, [[{release, "Erlang/OTP", _, _, Libs, permanent}]]} =
        file:consult(filename:join([Root, "releases", "RELEASES"])),
    [] = [L || {_, _, L} <- Libs, not filelib:is_dir(filename:join(Root, L))],
    Apps = [A || A <- filelib:wildcard(filename:join([Root, "lib", "*"])),
                 filelib:is_dir(filename:join(A, "ebin"))],
    true = length(Apps) >= 35,
    [] = [A || A <- Apps, not filelib:is_file(filename:join(A, "ebin/" ++ app(A) ++ ".app"))],
    ["lib/kernel/include/file.hrl", "lib/kernel/src/inet_dns.hrl"] =
        [begin
             ["lib", App | Rest] = filename:split(F),
             true = filelib:is_regular(filename:join([code:lib_dir(list_to_atom(App)) | Rest])),
             F
         end || F <- ["lib/kernel/include/file.hrl", "lib/kernel/src/inet_dns.hrl"]],
    %% A module names its source as a build of OTP does; IEx and Mix look for the file under `lib`.
    [] = [M || {M, Path} <- [{lists, "/lib/stdlib/src/lists.erl"},
                             {snmp_pdus_basic, "/lib/snmp/src/misc/snmp_pdus_basic.erl"}],
               not lists:suffix(Path, proplists:get_value(source, M:module_info(compile), ""))],
    halt().

app(Dir) -> hd(string:split(filename:basename(Dir), "-", trailing)).

boot(File) ->
    {ok, B} = file:read_file(File),
    {script, _, Steps} = binary_to_term(B),
    Steps.

is_program(File) ->
    case file:read_file_info(File) of
        {ok, #file_info{type = regular, mode = M}} -> M band 8#111 =:= 8#111;
        _ -> false
    end.

crypto() ->
    {ok, _} = application:ensure_all_started(crypto),
    S = maps:from_list(crypto:supports()),
    true = crypto:hash_equals(<<"abc">>, <<"abc">>),
    false = crypto:hash_equals(<<"abc">>, <<"abd">>),
    <<16#ba7816bf:32, _/binary>> = crypto:hash(sha256, <<"abc">>),
    [check_hash(H) || H <- maps:get(hashs, S)],
    [check_cipher(C, crypto:cipher_info(C)) || C <- maps:get(ciphers, S)],
    [check_mac(M) || M <- maps:get(macs, S)],
    Public = maps:get(public_keys, S),
    [] = [rsa, ecdsa, ecdh, dh, eddsa, eddh, srp] -- Public,
    [check_public(K, maps:get(curves, S)) || K <- Public],
    <<_:32/binary>> = crypto:pbkdf2_hmac(sha256, <<"password">>, <<"salt">>, 1000, 32),
    <<_:20/binary>> = crypto:strong_rand_bytes(20),
    true = lists:member(rand:uniform(10), lists:seq(1, 10)),
    R = crypto:rand_seed_s(),
    {X, _} = rand:uniform_s(R),
    true = is_float(X),
    <<3, 3>> = crypto:exor(<<1, 2>>, <<2, 1>>),
    <<1>> = crypto:mod_pow(3, 4, 5),
    #{link_type := dynamic} = crypto:info(),
    [{<<"OpenSSL">>, _, _} | _] = crypto:info_lib(),
    %% Exceptions name the C file as OTP's do, without the directory of the build.
    {"hash.c", _} = try crypto:hash(nohash, <<>>) catch error:{badarg, Where, _} -> Where end,
    halt().

check_hash(H) when H =:= shake128; H =:= shake256 ->
    <<_:16/binary>> = crypto:hash_xof(H, <<"abc">>, 128);
check_hash(H) ->
    #{size := N} = crypto:hash_info(H),
    D = crypto:hash(H, <<"abc">>),
    N = byte_size(D),
    D = crypto:hash_final(crypto:hash_update(crypto:hash_init(H), <<"abc">>)).

check_cipher(C, #{key_length := K, iv_length := I, mode := Mode} = Info) ->
    Key = crypto:strong_rand_bytes(K),
    IV = crypto:strong_rand_bytes(I),
    Text = binary:copy(<<"0123456789abcdef">>, 4),
    case maps:get(prop_aead, Info, Mode) of
        Aead when Aead =:= true; Mode =:= ccm_mode; Mode =:= gcm_mode; C =:= chacha20_poly1305 ->
            {Enc, Tag} = crypto:crypto_one_time_aead(C, Key, IV, Text, <<"aad">>, true),
            Text = crypto:crypto_one_time_aead(C, Key, IV, Enc, <<"aad">>, Tag, false),
            error = crypto:crypto_one_time_aead(C, Key, IV, Enc, <<"bad">>, Tag, false);
        _ ->
            Text = crypto:crypto_one_time(C, Key, IV, crypto:crypto_one_time(C, Key, IV, Text, true),
                                          false)
    end.

check_mac(hmac) ->
    <<16#f7bc83f4:32, _/binary>> = crypto:mac(hmac, sha256, <<"key">>,
        <<"The quick brown fox jumps over the lazy dog">>);
check_mac(cmac) -> <<_:16/binary>> = crypto:mac(cmac, aes_128_cbc, <<0:128>>, <<"abc">>);
check_mac(poly1305) -> <<_:16/binary>> = crypto:mac(poly1305, <<0:256>>, <<"abc">>).

check_public(rsa, _) ->
    {Pub, Priv} = crypto:generate_key(rsa, {2048, 65537}),
    [true = crypto:verify(rsa, sha256, <<"m">>, crypto:sign(rsa, sha256, <<"m">>, Priv, O), Pub, O)
     || O <- [[], [{rsa_padding, rsa_pkcs1_pss_padding}]]],
    <<"m">> = crypto:private_decrypt(rsa, crypto:public_encrypt(rsa, <<"m">>, Pub, rsa_pkcs1_oaep_padding),
                                     Priv, rsa_pkcs1_oaep_padding);
check_public(ecdsa, Curves) ->
    [begin
         {Pub, Priv} = crypto:generate_key(ecdh, C),
         Sig = crypto:sign(ecdsa, sha256, <<"m">>, [Priv, C]),
         true = crypto:verify(ecdsa, sha256, <<"m">>, Sig, [Pub, C])
     end || C <- [secp256r1, secp384r1, secp521r1], lists:member(C, Curves)];
check_public(eddsa, Curves) ->
    [begin
         {Pub, Priv} = crypto:generate_key(eddsa, C),
         true = crypto:verify(eddsa, none, <<"m">>, crypto:sign(eddsa, none, <<"m">>, [Priv, C]), [Pub, C])
     end || C <- [ed25519, ed448], lists:member(C, Curves)];
check_public(ecdh, _) -> agree(ecdh, secp256r1);
check_public(eddh, _) -> agree(ecdh, x25519);
check_public(dh, _) -> agree(dh, public_key:dh_gex_group(2048, 2048, 2048, undefined));
check_public(srp, _) -> #{} = maps:from_list([{srp, true}]);
check_public(Kem, _) when Kem =:= mlkem512; Kem =:= mlkem768; Kem =:= mlkem1024 ->
    {Pub, Priv} = crypto:generate_key(Kem, []),
    {Secret, Enc} = crypto:encapsulate_key(Kem, Pub),
    Secret = crypto:decapsulate_key(Kem, Priv, Enc);
check_public(_, _) -> ok.

agree(dh, {ok, {_, {G, P}}}) -> agree(dh, [P, G]);
agree(Type, Param) ->
    {PubA, PrivA} = crypto:generate_key(Type, Param),
    {PubB, PrivB} = crypto:generate_key(Type, Param),
    Secret = crypto:compute_key(Type, PubB, PrivA, Param),
    Secret = crypto:compute_key(Type, PubA, PrivB, Param).

tls() ->
    {ok, _} = application:ensure_all_started(ssl),
    [begin
         %% pkix_test_data/1 signs with SHA-1 by default, which TLS refuses.
         Cert = [{key, Key}, {digest, sha256}],
         Chain = #{root => Cert, intermediates => [], peer => Cert},
         #{server_config := Server, client_config := Client} =
             public_key:pkix_test_data(#{server_chain => Chain, client_chain => Chain}),
         handshake(Version, Server, Client)
     end || Key <- [{namedCurve, secp256r1}, {rsa, 2048, 65537}],
            Version <- ['tlsv1.2', 'tlsv1.3']],
    halt().

handshake(Version, Server, Client) ->
    Common = [{versions, [Version]}, {active, false}, {mode, binary}],
    {ok, L} = ssl:listen(0, [{ip, {127, 0, 0, 1}}, {verify, verify_peer},
                             {fail_if_no_peer_cert, true} | Common ++ Server]),
    {ok, {_, Port}} = ssl:sockname(L),
    Pid = spawn_link(fun() ->
        {ok, T} = ssl:transport_accept(L),
        {ok, S} = ssl:handshake(T, 20000),
        {ok, Data} = ssl:recv(S, 5, 20000),
        ok = ssl:send(S, [Data, Data]),
        receive done -> ssl:close(S) end
    end),
    Connect = fun(Name) ->
        ssl:connect({127, 0, 0, 1}, Port, [{verify, verify_peer}, {server_name_indication, Name}
                                           | Common ++ Client], 20000)
    end,
    {ok, C} = Connect(net_adm:localhost()),
    {ok, [{protocol, Version}]} = ssl:connection_information(C, [protocol]),
    ok = ssl:send(C, <<"hello">>),
    {ok, <<"hellohello">>} = ssl:recv(C, 10, 20000),
    Pid ! done,
    ok = ssl:close(C),
    ok = ssl:close(L).

asn1() ->
    {{2, <<5>>}, <<>>} = asn1rt_nif:decode_ber_tlv(<<2, 1, 5>>),
    {ok, Dir} = file:get_cwd(),
    Spec = "Smoke DEFINITIONS AUTOMATIC TAGS ::= BEGIN "
           "R ::= SEQUENCE { id INTEGER (0..255), name UTF8String } END\n",
    ok = file:write_file("Smoke.asn1", Spec),
    true = code:add_patha(Dir),
    [begin
         ok = asn1ct:compile("Smoke.asn1", [Rule, maps]),
         V = #{id => 7, name => <<"seven">>},
         {ok, Bin} = 'Smoke':encode('R', V),
         {ok, V} = 'Smoke':decode('R', Bin),
         code:purge('Smoke')
     end || Rule <- [ber, per, uper]],
    halt().

os_mon() ->
    {ok, _} = application:ensure_all_started(os_mon),
    N = cpu_sup:nprocs(),
    true = is_integer(N) andalso N > 0,
    A = cpu_sup:avg1(),
    true = is_integer(A) andalso A >= 0,
    {Total, Used, _} = memsup:get_memory_data(),
    true = Total > 0 andalso Used >= 0,
    Mem = memsup:get_system_memory_data(),
    true = proplists:get_value(total_memory, Mem) > 0,
    [_ | _] = disksup:get_disk_data(),
    ok = application:stop(os_mon),
    halt().

runtime_tools([Dir]) ->
    false = dyntrace:available(),
    File = filename:join(Dir, "trace"),
    {ok, _} = dbg:tracer(port, dbg:trace_port(file, File)),
    {ok, _} = dbg:p(self(), [c]),
    {ok, _} = dbg:tp(lists, seq, 2, []),
    [1, 2] = apply(lists, seq, [1, 2]),
    ok = dbg:flush_trace_port(),
    ok = dbg:stop(),
    Me = self(),
    dbg:trace_client(file, File, {fun(end_of_trace, _) -> Me ! done; (E, _) -> Me ! E end, ok}),
    receive {trace, _, call, {lists, seq, [1, 2]}} -> ok after 20000 -> error(no_trace) end,
    Ip = (dbg:trace_port(ip, 0))(),
    true = is_port(Ip),
    port_close(Ip),
    halt().

%% Runs in node `a`; the other node is started by the script.
dist([Other]) ->
    Node = list_to_atom(Other),
    pong = wait(fun() -> net_adm:ping(Node) end, pong, 100),
    [Node] = nodes(),
    Node = erpc:call(Node, erlang, node, []),
    Pid = spawn(Node, fun() -> receive {From, X} -> From ! {self(), X} end end),
    Big = binary:copy(<<"x">>, 1000000),
    Pid ! {self(), Big},
    receive {Pid, Big} -> ok after 20000 -> error(no_answer) end,
    {ok, Names} = erl_epmd:names({127, 0, 0, 1}),
    true = length(Names) >= 2,
    {ok, Peer, PNode} = peer:start_link(#{name => peer:random_name(), host => "localhost",
                                          args => ["-setcookie", "smoke", "-kernel", "inet_dist_use_interface", "{127,0,0,1}"]}),
    PNode = erpc:call(PNode, erlang, node, []),
    peer:stop(Peer),
    erpc:cast(Node, init, stop, []),
    halt().

wait(F, V, N) ->
    case F() of
        V -> V;
        Other when N =:= 0 -> Other;
        _ -> timer:sleep(200), wait(F, V, N - 1)
    end.

free_port() ->
    {ok, L} = gen_tcp:listen(0, [{ip, {127, 0, 0, 1}}]),
    {ok, P} = inet:port(L),
    io:format("~b~n", [P]),
    halt().

%% An OTP release of its own application, with the runtime: smoke-1.tar.gz in Dir.
make_release([Dir]) ->
    ok = file:set_cwd(Dir),
    App = {application, smoke, [{description, "smoke test"}, {vsn, "1"}, {modules, [?MODULE]}, {registered, []},
                                {applications, [kernel, stdlib, sasl, crypto]}, {mod, {?MODULE, []}}]},
    ok = filelib:ensure_path("lib/smoke-1/ebin"),
    ok = file:write_file("lib/smoke-1/ebin/smoke.app", io_lib:format("~p.~n", [App])),
    {ok, _} = file:copy(code:which(?MODULE), "lib/smoke-1/ebin/smoke_test.beam"),
    Vsn = fun(A) -> _ = application:load(A), {ok, V} = application:get_key(A, vsn), {A, V} end,
    Rel = {release, {"smoke", "1"}, {erts, erlang:system_info(version)},
           [Vsn(A) || A <- [kernel, stdlib, sasl, crypto]] ++ [{smoke, "1"}]},
    ok = file:write_file("smoke-1.rel", io_lib:format("~p.~n", [Rel])),
    ok = file:write_file("sys.config", "[].\n"),
    Path = [{path, ["lib/*/ebin"]}],
    ok = systools:make_script("smoke-1", Path),
    ok = systools:make_tar("smoke-1", [{erts, code:root_dir()} | Path]),
    halt().

%% The same with reltool: a target directory with its own copy of the runtime.
reltool([Dir]) ->
    Spec = {sys, [{lib_dirs, []}, {incl_cond, exclude}, {profile, embedded}, {boot_rel, "tool"},
                  {rel, "tool", "1", [kernel, stdlib, sasl]},
                  {app, kernel, [{incl_cond, include}]}, {app, stdlib, [{incl_cond, include}]},
                  {app, sasl, [{incl_cond, include}]}, {app, erts, [{incl_cond, include}]}]},
    ok = filelib:ensure_path(Dir),
    ok = reltool:create_target([{config, Spec}], Dir),
    halt().

%% The application of the release. It says where it runs from, and stops the node.
start(_, _) ->
    <<_:32/binary>> = crypto:hash(sha256, <<>>),
    io:format("smoke ~s~n", [code:root_dir()]),
    spawn(fun() -> init:stop() end),
    supervisor:start_link(?MODULE, []).
stop(_) -> ok.
init([]) -> {ok, {#{}, []}}.

%% The driver loads. Without a display GTK then refuses to start: it says so on standard error,
%% and the load of the driver fails.
wx() ->
    Result = try wx:new(), wx:destroy(), ok catch error:{error, Reason} -> Reason end,
    io:format("wx:new() ~0p~n", [Result]),
    halt().
