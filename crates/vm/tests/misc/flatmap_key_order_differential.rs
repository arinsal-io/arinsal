//! Flatmap key order against `erl`.
//!
//! erts keeps flatmap keys in `erts_cmp_flatmap_keys` order (erl_utils.h): two atoms compare by
//! their tagged words, i.e. by atom index, everything else by exact term order. Atom indexes
//! are assigned in creation order (atom.c `atom_put_index`), so `maps:keys(#{a => 1, b => 2})`
//! depends on which of `a` and `b` the boot created first; in erts that varies between runs
//! because boot loads modules from concurrent processes. The cases here use atoms created in
//! a fixed order (by loading this module, or by `list_to_atom/1` at run time), so the order is
//! deterministic in both runtimes.
use super::common;
use arinsal_difftest::RefErl;

const MODULE: &str = "flatmap_key_order_diff";
const SOURCE: &str = r#"
    -module(flatmap_key_order_diff).
    -export([literal/0, runtime/0, mixed/0, bitstrings/0, insert/0]).

    %% The loader creates the atoms of the atom chunk in chunk order and sorts the literal
    %% map (beam_file.c, erts_cmp_flatmap_keys).
    literal() ->
        L = #{fko_lit_zeta => 1, fko_lit_alpha => 2, fko_lit_mid => 3},
        {maps:keys(L), maps:to_list(L), first_key(L),
         lists:sort(maps:keys(L)), fko_lit_zeta < fko_lit_alpha}.

    runtime() ->
        [Z, A, M] = [list_to_atom("fko_rt_" ++ S) || S <- ["zeta", "alpha", "mid"]],
        FromList = maps:from_list([{M, 3}, {A, 2}, {Z, 1}]),
        Put = maps:put(Z, 1, maps:put(A, 2, maps:put(M, 3, #{}))),
        Update = (maps:new())#{A => 2, M => 3, Z => 1},
        Merge = maps:merge(#{A => 2}, #{M => 3, Z => 1}),
        Rem = maps:remove(M, FromList),
        Fold = maps:fold(fun(K, _, Acc) -> [K | Acc] end, [], Put),
        {[maps:keys(X) || X <- [FromList, Put, Update, Merge, Rem]],
         maps:to_list(Update), first_key(Merge), lists:reverse(Fold),
         lists:sort([Z, A, M]), Z < A}.

    mixed() ->
        K = list_to_atom("fko_mixed_key"),
        Map = maps:from_list([{K, a}, {<<"b">>, b}, {{t}, c}, {2.0, d}, {1, e},
                              {[x], f}, {#{}, g}, {fko_lit_alpha, h}]),
        maps:keys(Map).

    bitstrings() ->
        Prefix = binary:copy(<<"abc">>, 32),
        Left = <<Prefix/binary, 1>>,
        Right = <<Prefix/binary, 2>>,
        Packed = <<5:3, Left/binary, 0:5>>,
        <<_:3, Unaligned:97/binary, _:5>> = Packed,
        Map = maps:from_list([{Right, right}, {Left, left}, {Prefix, prefix},
                              {Unaligned, replacement}, {<<"ab">>, short},
                              {<<"abc", 1:1>>, partial}, {{tuple}, tuple}]),
        {maps:to_list(Map), maps:get(Left, Map), maps:get(Unaligned, Map), Left < Right}.

    insert() ->
        Base = maps:from_list([{-20, low}, {10, high}, {-0.0, zero},
                               {fko_insert_zeta, atom_value}, {<<"b">>, binary_value}]),
        Keys = [-(1 bsl 59), -20, 0, (1 bsl 59) - 1, 0.0,
                fko_insert_alpha, {tuple}, <<"a">>, <<"c">>],
        [insert_pair(Key, Base) || Key <- Keys].

    insert_pair(Key, Base) ->
        {maps:to_list(maps:put(Key, Key, Base)),
         maps:to_list(Base#{Key => Key})}.

    first_key(Map) ->
        {Key, _, _} = maps:next(maps:iterator(Map)),
        Key.
"#;

#[test]
fn flatmap_key_order_matches_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping flatmap key order differential test");
        return;
    };
    // Compiled by a separate `erlc`: compiling in the reference node would create the atoms
    // in scan order before the load, unlike the Arinsal node, which creates them on load.
    let beam = common::erl_beam(MODULE, SOURCE).expect("erlc compiles the test module");
    reference.load(MODULE, &beam).unwrap();
    let mut vm = common::node();
    common::load_fresh(&mut vm, &beam);
    for function in ["literal", "runtime", "mixed", "bitstrings", "insert"] {
        let expected = reference.eval(&format!("{MODULE}:{function}()")).unwrap();
        let actual = vm.eval_scheduled(MODULE, function, &[], 1).unwrap().term;
        similar_asserts::assert_eq!(expected, actual, "{function}");
    }
}
