%% Of the beams that differ, the ones with the same terms: the external format writes the keys of a
%% small map in the order in which the node created the atoms, and that is not the same in two runs
%% of a parallel compiler.
%% usage: same_terms.escript <expected dir> <actual dir>, with a beam's path on each line of stdin
-mode(compile).

main([Expected, Actual]) ->
    [io:format("~ts~n", [Name]) || Name <- names(), terms(Expected, Name) =:= terms(Actual, Name)].

names() ->
    case io:get_line("") of
        eof -> [];
        Line -> [string:trim(Line) | names()]
    end.

terms(Dir, Name) ->
    {ok, Beam} = file:read_file(filename:join(Dir, Name)),
    {ok, _, Chunks} = beam_lib:all_chunks(Beam),
    [{Id, term(Id, Chunk)} || {Id, Chunk} <- Chunks].

term(Id, <<131, _/binary>> = Chunk) when Id =:= "Dbgi"; Id =:= "ExCk"; Id =:= "Docs" ->
    binary_to_term(Chunk);
term(_, Chunk) ->
    Chunk.
