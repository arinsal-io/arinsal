//! Beyond erts: a branch whose fail label equals its fallthrough gives its successor the facts
//! of both edges.

use arinsal_etf::OwnedTerm;

/// The loop `f/2` (`erlc -S` of `f([X | T], Acc) when is_integer(X) -> f(T, [int | Acc]);
/// f([_ | T], Acc) -> f(T, [other | Acc]); f([], Acc) -> Acc.`) with a first `is_integer` test
/// added whose fail label equals its fallthrough (label 9), so both edges of that branch reach
/// the second test. `erlc` emits such tests (five in the OTP 29.1.1 beams, e.g.
/// `ct_testspec:add_tests/2`), but none there tests the value again, so the second test that
/// exposes the facts is written by hand.
const SAME_TARGET_ASM: &str = r#"{module, tier2_same_target}.

{exports, [{f,2},{module_info,0},{module_info,1}]}.

{attributes, []}.

{labels, 10}.

{function, f, 2, 2}.
  {label,1}.
    {func_info,{atom,tier2_same_target},{atom,f},2}.
  {label,2}.
    {test,is_nonempty_list,{f,4},[{x,0}]}.
    {get_list,{x,0},{x,2},{x,0}}.
    {test,is_integer,{f,9},[{x,2}]}.
  {label,9}.
    {test,is_integer,{f,3},[{x,2}]}.
    {test_heap,2,2}.
    {put_list,{atom,int},{x,1},{x,1}}.
    {call_only,2,{f,2}}.
  {label,3}.
    {test_heap,2,2}.
    {put_list,{atom,other},{x,1},{x,1}}.
    {call_only,2,{f,2}}.
  {label,4}.
    {test,is_nil,{f,1},[{x,0}]}.
    {move,{x,1},{x,0}}.
    return.

{function, module_info, 0, 6}.
  {label,5}.
    {func_info,{atom,tier2_same_target},{atom,module_info},0}.
  {label,6}.
    {move,{atom,tier2_same_target},{x,0}}.
    {call_ext_only,1,{extfunc,erlang,get_module_info,1}}.

{function, module_info, 1, 8}.
  {label,7}.
    {func_info,{atom,tier2_same_target},{atom,module_info},1}.
  {label,8}.
    {move,{x,0},{x,1}}.
    {move,{atom,tier2_same_target},{x,0}}.
    {call_ext_only,2,{extfunc,erlang,get_module_info,2}}.
"#;

/// The facts of a branch's two edges are keyed by `(predecessor, successor)`, so
/// when `then_bb == else_bb` the successor must get the join of both narrowings; with the else
/// facts alone it is emitted as if the value were never an integer and its `is_integer` test
/// is folded to the fail path. Compared against erl with the region of `f/2` installed by the
/// compiler thread.
#[test]
fn region_joins_facts_of_both_edges_into_one_successor() {
    let actual = crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_same_target", SAME_TARGET_ASM)],
        flags: &[],
        hot: "[tier2_same_target]",
        expr: "tier2_same_target:f([1, 2.0, a, 1 bsl 70, 7], [])",
    }
    .assert_matches_erl(&["tier2_same_target:f/2"]);
    let atom = OwnedTerm::atom;
    similar_asserts::assert_eq!(
        actual,
        OwnedTerm::list(vec![
            atom("int"),
            atom("int"),
            atom("other"),
            atom("other"),
            atom("int")
        ])
    );
}
