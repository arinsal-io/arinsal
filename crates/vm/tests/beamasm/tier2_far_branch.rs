//! Beyond erts: a region longer than the reach of a short branch.
//!
//! An AArch64 `tbz`/`cbz` reaches 32 KiB and a `b.cond` 1 MiB; BeamAsm flushes the veneers of
//! pending short branches before each instruction (`BeamModuleAssembler::emit`,
//! `check_pending_stubs`), and a region does the same before each of its own. Each round of the
//! self loop `f/3` matches 3000 list cells in a row: each match fails to a block at the end of
//! the function, far out of reach of the test that branches to it, and the region the compiler
//! thread installs (`tier2_sync`) is several times 32 KiB, which the live region memory it adds
//! shows.
//!
//! Compared against erl 29.1.1.

use std::fmt::Write;

const MATCHES: usize = 3000;

fn source() -> String {
    let mut s = String::from("-module(tier2_far_branch).\n-export([run/0, hot/0, f/3]).\n");
    s.push_str("f(L0, S0, 0) -> {S0, L0};\nf(L0, S0, N) ->\n");
    for i in 1..=MATCHES {
        let p = i - 1;
        writeln!(
            s,
            "    [H{i} | L{i}] = L{p}, S{i} = (S{p} + H{i}) band 1048575,"
        )
        .unwrap();
    }
    writeln!(s, "    f(L{MATCHES}, S{MATCHES}, N - 1).").unwrap();
    write!(
        s,
        r#"
%% Arinsal only: the bytes of live region memory, `none` on erl.
region_bytes() ->
    try element(2, erts_debug:get_internal_state(tier2_regions))
    catch error:badarg -> none
    end.

%% The functions to install, after noting the region memory before their install.
hot() ->
    ok = tier2_sync:idle(),
    put(bytes, region_bytes()),
    [{{?MODULE, f, 3}}].

run() ->
    %% The precondition: the region of `f/3` outgrows the reach of `tbz` several times.
    Large = case {{get(bytes), region_bytes()}} of
                {{none, none}} -> true;
                {{B0, B1}} -> B1 - B0 > 3 * 32 * 1024
            end,
    L = lists:seq(1, {MATCHES}),
    {{{{large_region, Large}},
     [try ?MODULE:f(A, B, N) catch C:E -> {{C, E}} end
      || {{A, B, N}} <- [{{L, 0, 1}}, {{L ++ L, 5, 2}}, {{L ++ [x], 7, 1}}, {{[1, 2, 3], 1, 1}},
                       {{[a | L], 3, 1}}, {{L ++ [a | L], 3, 2}}, {{lists:droplast(L), 0, 1}},
                       {{L, 1 bsl 70, 1}}, {{[], 0, 1}}, {{[], 0, 0}}]]}}.
"#
    )
    .unwrap();
    s
}

/// Every match of the long loop, and each way out of it, behaves as in erl.
#[test]
fn tier2_region_longer_than_branch_reach_matches_erl() {
    let source = source();
    crate::tier2_erl::Tier2Diff {
        sources: &[("tier2_far_branch", &source)],
        flags: &[],
        hot: "tier2_far_branch:hot()",
        expr: "tier2_far_branch:run()",
    }
    .assert_matches_erl(&["tier2_far_branch:f/3"]);
}
