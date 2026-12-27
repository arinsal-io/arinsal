//! How long a free block keeps its pages (docs/runtime/resident-memory.md): a second at least
//! from the moment it became free, also when the looks at free blocks take long.

use crate::common;
use arinsal_difftest::ScratchDir;
use arinsal_etf::OwnedTerm;

const MODULE: &str = "free_block_age";

const SOURCE: &str = r#"-module(free_block_age).
-export([rounds/1]).

rounds(Ns) -> [one(N) || N <- Ns].

%% N binaries of 8 KB in a table, every third deleted: holes with one whole page each at most,
%% whose pages go back in one long look. More binaries of 30 KB, made after them, lie in the
%% carriers a look comes to last; every fourth is deleted when nine in ten of the first holes
%% have lost their page. Returns the milliseconds from that moment to the one where pages of
%% the late holes were gone.
one(N) ->
    Late = N div 20 + 2800,
    H = ets:new(h, [set]),
    L = ets:new(l, [set]),
    Part = binary:copy(<<1>>, 100),
    fill(H, 1, N, Part, 81),
    fill(L, 1, Late, Part, 300),
    erlang:garbage_collect(),
    Holes = delete(H, 3, N, 3, 0),
    Start = rss(),
    wait_below(Start - Holes * 9 div 10, erlang:monotonic_time(millisecond) + 30000),
    Freed = erlang:monotonic_time(millisecond),
    LateHoles = delete(L, 4, Late, 4, 0),
    %% What may still come back of the first holes, and 2,000 pages for everything else.
    Left = Holes - Holes * 9 div 10 + 2000,
    true = LateHoles * 6 > 2 * Left,
    Gone = rss() - Left,
    At = wait_below(Gone, Freed + 30000),
    ets:delete(H),
    ets:delete(L),
    At - Freed.

fill(T, K, N, Part, Copies) when K =< N ->
    ets:insert(T, {K, binary:copy(Part, Copies)}),
    fill(T, K + 1, N, Part, Copies);
fill(_, _, _, _, _) -> ok.

delete(T, K, N, Step, Done) when K =< N ->
    ets:delete(T, K),
    delete(T, K + Step, N, Step, Done + 1);
delete(_, _, _, _, Done) -> Done.

%% The time at which the resident pages were at `Rss` or below.
wait_below(Rss, Until) ->
    T = erlang:monotonic_time(millisecond),
    case rss() of
        R when R =< Rss -> T;
        R when T >= Until -> error({pages_not_given_back, R, Rss});
        _ -> receive after 1 -> wait_below(Rss, Until) end
    end.

rss() ->
    {ok, Statm} = file:read_file("/proc/self/statm"),
    [_, Resident | _] = binary:split(Statm, <<" ">>, [global]),
    binary_to_integer(Resident).
"#;

/// A look that gives back the pages of 20,000 to 37,000 holes takes about a second. The blocks
/// freed near its end are seen at its end, and the next look comes to them a second later, not
/// with the next periodic request for a look: that one can come at any moment after, and in one
/// of the three rounds, with looks of different length, it did so 0.4 s after the blocks were
/// freed. Carriers of 512 KB, because a look takes at most 100 blocks of one.
#[test]
fn a_free_block_keeps_its_pages_for_a_second() {
    let Some(beam) = common::erl_beam(MODULE, SOURCE) else {
        eprintln!("skipped: erlc is not available");
        return;
    };
    let dir = ScratchDir::new("free-block-age");
    std::fs::write(dir.path().join(format!("{MODULE}.beam")), beam).expect("write beam");
    let cli = common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let ages = common::eval_once(
        &cli,
        &["+S", "1:1", "+MBlmbcs", "512"],
        dir.path(),
        "list_to_tuple(free_block_age:rounds([60000, 85000, 110000]))",
    );
    let Some(OwnedTerm::Tuple(ages)) = &ages else {
        panic!("{ages:?}");
    };
    eprintln!("{ages:?}");
    assert_eq!(ages.len(), 3);
    for age in ages {
        let OwnedTerm::Int(age) = age else {
            panic!("{age:?}");
        };
        // Both moments are read in whole milliseconds.
        assert!(
            *age >= 999,
            "pages given back {age} ms after the block was freed"
        );
    }
}
