//! Beyond erts: tier-2 regions of Elixir-compiled code after a warm-up loop.
//!
//! `elixirc` compiles shapes erlc does not emit for the same source: a binary scanner whose
//! clauses hand the rest to a regular expression (`re:import/1` of an exported pattern, a
//! `bs_get_tail` after a frame and `init_yregs`), a context saved across a call and matched
//! on by the tail self-call, and an `Enum.reduce/3` fold that puts keys into a map
//! accumulator. Every function of the module is made hot, then each function runs many times
//! on each input; the results must equal erl's.

/// The scanner, modelled on smolquery's SQL lexer.
const SCAN_SOURCE: &str = include_str!("../fixtures/tier2/tier2_sql_scan.ex");

/// A warm-up loop over the regions of an Elixir-compiled scanner gives erl's results.
#[test]
fn tier2_elixir_scanner_matches_erl() {
    let ebin = crate::tier2_image::elixir_lib().join("elixir/ebin");
    let ebin = ebin.to_str().expect("UTF-8 Elixir path");
    crate::tier2_erl::Tier2Diff {
        sources: &[("Elixir.Tier2SqlScan", SCAN_SOURCE)],
        flags: &["-pa", ebin],
        hot: "['Elixir.Tier2SqlScan']",
        expr: "'Elixir.Tier2SqlScan':run(200)",
    }
    .assert_matches_erl(&[
        // Their hot paths remove x86-64 instructions and none on aarch64.
        #[cfg(target_arch = "x86_64")]
        "Elixir.Tier2SqlScan:line_comment/3",
        #[cfg(target_arch = "x86_64")]
        "Elixir.Tier2SqlScan:quoted/5",
        "Elixir.Tier2SqlScan:scan/3",
        "Elixir.Tier2SqlScan:scan_info/2",
        "Elixir.Tier2SqlScan:word/2",
    ]);
}
