//! Differential test for `i_bs_match_test_heap` under BeamAsm.
//!
//! erts runs the heap test of a fused `bs_match` + `test_heap` after every match command, with
//! the instruction's `Live` (beam_jit_bs.cpp, beam_jit_opt_bsm_segments). `Live` counts the
//! registers live after a successful match, so X registers at or above it may still be live at
//! the fail label: Elixir's `OptionParser.next_with_config/2` lost its config argument when the
//! match context was parked over X1 before `ensure_exactly` failed.

use arinsal_difftest::child::CommandExt as _;
use arinsal_difftest::{CallResult, RefErl};
use arinsal_etf::{EncodeOptions, decode, encode};
use std::path::PathBuf;
use std::process::Command;

const ERLANG_SOURCE: &str = include_str!("../fixtures/jit_bs_match_heap.erl");
const ASM_SOURCE: &str = include_str!("../fixtures/jit_bs_match_heap_asm.S");

fn run_both(reference: &RefErl, module: &str, beam: &[u8]) {
    reference.load(module, beam).unwrap();
    let expected = reference.call(module, "run", &[]);
    let mut vm = crate::common::node();
    crate::common::load_fixture(&mut vm, beam).unwrap();
    let actual = vm.eval_scheduled(module, "run", &[], 2).unwrap();
    let canonical = decode(&encode(&actual.term, EncodeOptions::default())).unwrap();
    similar_asserts::assert_eq!(
        expected,
        CallResult::Ok(canonical),
        "{module}:run/0 differs from erl"
    );
}

/// Bit-syntax clause families whose exact-size match fuses with the following heap test while
/// the fail path still reads arguments above the post-match live count.
#[test]
fn bs_match_test_heap_families_match_erl() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping jit_bs_match_heap differential test");
        return;
    };
    let beam = reference
        .compile_named("jit_bs_match_heap", ERLANG_SOURCE, &[])
        .unwrap();
    run_both(&reference, "jit_bs_match_heap", &beam);
}

/// Reduced hand-written form of the OptionParser pattern.
#[test]
fn bs_match_test_heap_keeps_registers_live_at_fail_label() {
    let Ok(reference) = RefErl::start() else {
        eprintln!("erl unavailable; skipping jit_bs_match_heap_asm differential test");
        return;
    };
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("jit_bs_match_heap_asm");
    std::fs::create_dir_all(&root).unwrap();
    let source = root.join("jit_bs_match_heap_asm.S");
    std::fs::write(&source, ASM_SOURCE).unwrap();
    let output = Command::new("erlc")
        .arg("-o")
        .arg(&root)
        .arg(&source)
        .output_polled()
        .expect("erlc must be on PATH");
    assert!(
        output.status.success(),
        "erlc failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let beam = std::fs::read(root.join("jit_bs_match_heap_asm.beam")).unwrap();
    run_both(&reference, "jit_bs_match_heap_asm", &beam);
}

#[test]
fn module_string_table_matches_erl() {
    let reference = RefErl::start().expect("reference erl");
    let beam = reference
        .compile_named(
            "jit_string_table",
            r#"
                -module(jit_string_table).
                -export([run/0]).
                run() ->
                    {match(<<"alpha:123">>), match(<<"beta:456">>), match(<<"other">>)}.
                match(<<"alpha:", Rest/binary>>) -> <<"first:", Rest/binary, "!">>;
                match(<<"beta:", Rest/binary>>) -> <<"second:", Rest/binary, "?">>;
                match(_) -> no_match.
            "#,
            &[],
        )
        .unwrap();
    run_both(&reference, "jit_string_table", &beam);
}

#[test]
fn bs_match_utf8_contexts_and_tails_match_erl() {
    let reference = RefErl::start().expect("reference erl");
    let beam = reference
        .compile_named(
            "jit_utf8_match",
            r#"
                -module(jit_utf8_match).
                -export([run/0]).

                run() ->
                    Inputs = [<<>>, <<0>>, <<127>>, <<16#c2,16#a2>>,
                              <<16#e2,16#82,16#ac>>, <<16#f4,16#8f,16#bf,16#bf>>,
                              <<16#80>>, <<16#c0,16#af>>, <<16#e0,16#80,16#80>>,
                              <<16#ed,16#a0,16#80>>, <<16#f0,16#80,16#80,16#af>>,
                              <<16#f4,16#90,16#80,16#80>>, <<16#e2,16#82>>,
                              <<16#c2,16#41>>, <<16#ff>>],
                    [views(Input) || Input <- Inputs].

                views(Input) ->
                    Payload = binary:copy(<<"text">>, 24),
                    Long = <<Input/binary, Payload/binary>>,
                    Padded = <<5:3, Long/binary, 0:5>>,
                    Size = byte_size(Long),
                    <<_:3, Unaligned:Size/binary, _:5>> = Padded,
                    {step(Input), step(Long), step(Unaligned)}.

                step(<<Codepoint/utf8, Rest/binary>>) -> {ok, Codepoint, Rest};
                step(<<Byte, Rest/binary>>) -> {invalid, Byte, Rest};
                step(<<>>) -> eof.
            "#,
            &[],
        )
        .unwrap();
    run_both(&reference, "jit_utf8_match", &beam);
}
