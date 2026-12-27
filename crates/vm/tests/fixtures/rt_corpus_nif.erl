-module(rt_corpus_nif).
-export([init/1, env_keep/1, env_get/1, destroyed/0, map_get/2, map_pairs/1, map_walk/1, map_walk_env/1, map_put/3]).
-nifs([env_keep/1, env_get/1, destroyed/0, map_get/2, map_pairs/1, map_walk/1, map_walk_env/1, map_put/3]).

%% Loader of fixtures/rt_corpus_nif.c, shared by the rt_corpus suites. Path has no extension.
init(Path) when is_binary(Path) -> init(binary_to_list(Path));
init(Path) ->
    case erlang:load_nif(Path, 0) of
        ok -> ok;
        {error, {reload, _}} -> ok;
        Other -> Other
    end.

env_keep(_) -> erlang:nif_error(not_loaded).
env_get(_) -> erlang:nif_error(not_loaded).
destroyed() -> erlang:nif_error(not_loaded).
map_get(_, _) -> erlang:nif_error(not_loaded).
map_pairs(_) -> erlang:nif_error(not_loaded).
map_walk(_) -> erlang:nif_error(not_loaded).
map_walk_env(_) -> erlang:nif_error(not_loaded).
map_put(_, _, _) -> erlang:nif_error(not_loaded).
