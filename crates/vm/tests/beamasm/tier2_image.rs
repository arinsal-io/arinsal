//! Beyond erts: the optimizing tier's function image and hotness. The image of every OTP and Elixir
//! module, replayed from what its load kept, must reproduce the installed code: every function's
//! `ErtsCodeInfo` offset and the end of the code. A function that keeps a process busy becomes hot
//! through the schedule-out samples, and the compiler thread builds its image.

use arinsal_difftest::child::CommandExt as _;
use arinsal_etf::OwnedTerm;
use std::path::PathBuf;

/// The Elixir `lib` directory (the parent of every Elixir application): `ARINSAL_ELIXIR_ROOT`
/// or the `elixir` on `PATH`, as the BeamAsm corpus test finds it.
pub(crate) fn elixir_lib() -> PathBuf {
    std::env::var_os("ARINSAL_ELIXIR_ROOT")
        .map(|root| PathBuf::from(root).join("lib"))
        .or_else(|| {
            let output = std::process::Command::new("elixir")
                .args(["-e", "IO.write(:code.lib_dir(:elixir))"])
                .output_polled()
                .ok()?;
            let text = String::from_utf8(output.stdout).ok()?;
            // `lib/elixir` -> `lib`.
            (output.status.success() && !text.trim().is_empty())
                .then(|| PathBuf::from(text.trim()).parent().map(PathBuf::from))?
        })
        .expect("Elixir lib: set ARINSAL_ELIXIR_ROOT or put elixir on PATH")
}

/// Every module on the code path (the OTP of this run plus Elixir) loaded, then each one's
/// image replayed and checked. The result is `{OtpChecked, ElixirChecked, None, Bad}`: modules
/// of both releases were checked, none lacked an image and no image differed from its
/// installed code.
#[test]
fn image_of_every_otp_and_elixir_module_matches_installed_code() {
    let elixir = elixir_lib();
    let actual = crate::common::peer_eval(
        &[],
        &[],
        &format!(
            "begin false = erts_debug:set_internal_state(available_internal_state, true), \
             [code:add_pathz(D) || D <- filelib:wildcard(filename:join(\"{}\", \"*/ebin\"))], \
             Fs = [F || D <- code:get_path(), F <- filelib:wildcard(filename:join(D, \"*.beam\"))], \
             _ = [code:ensure_loaded(list_to_atom(filename:basename(F, \".beam\"))) || F <- Fs], \
             R = [{{M, erts_debug:get_internal_state({{tier2_image, M}})}} \
                  || {{M, _}} <- code:all_loaded()], \
             Checked = [M || {{M, {{_, _, _}}}} <- R], \
             {{lists:member(compile, Checked), lists:member('Elixir.Enum', Checked), \
               [M || {{M, none}} <- R], [X || {{_, {{mismatch, _}}}} = X <- R]}} end",
            elixir.display()
        ),
    );
    let expected = OwnedTerm::Tuple(vec![
        OwnedTerm::atom("true"),
        OwnedTerm::atom("true"),
        OwnedTerm::Nil,
        OwnedTerm::Nil,
    ]);
    similar_asserts::assert_eq!(actual, expected);
}

/// A tail-recursive loop that runs for many slices is sampled at schedule-out (each slice
/// ends at its entry, `i_test_yield`) and becomes hot. It is compiled, and its region is
/// installed by the install rule (its iteration stays in the region with `N` typed). Nothing
/// requests it but the samples: after each round of four busy processes the test waits for the
/// compiler thread to serve what the samples queued (`tier2_idle`), and the region is there
/// within a bounded number of rounds.
#[test]
fn busy_loop_becomes_hot_and_its_image_is_checked() {
    let beam = crate::common::erl_beam(
        "tier2_hot_loop",
        "-module(tier2_hot_loop).\n-export([run/1]).\n\
         run(0) -> done;\nrun(N) -> run(N - 1).\n",
    )
    .expect("erlc compiles the test module");
    let actual = crate::common::peer_eval(
        &[],
        &[&beam],
        "begin false = erts_debug:set_internal_state(available_internal_state, true), \
         {module, _} = code:ensure_loaded(tier2_hot_loop), \
         Round = fun W(K) when K > 20 -> {never_installed, K}; \
                     W(K) -> \
                         Ps = [spawn_monitor(fun() -> done = tier2_hot_loop:run(20000000) end) \
                               || _ <- lists:seq(1, 4)], \
                         [receive {'DOWN', R, _, _, normal} -> ok end || {_, R} <- Ps], \
                         ok = erts_debug:get_internal_state(tier2_idle), \
                         case erts_debug:get_internal_state( \
                                {tier2_installed, tier2_hot_loop, run, 1}) of \
                             true -> installed; \
                             false -> W(K + 1) \
                         end \
                 end, \
         installed = Round(1), \
         C = erts_debug:get_internal_state(tier2), \
         {proplists:get_value(hot, C) > 0, proplists:get_value(images, C) > 0, \
          proplists:get_value(compile_pending, C), proplists:get_value(installed, C) > 0} end",
    );
    similar_asserts::assert_eq!(
        actual,
        OwnedTerm::Tuple(vec![
            OwnedTerm::atom("true"),
            OwnedTerm::atom("true"),
            OwnedTerm::Int(0),
            OwnedTerm::atom("true"),
        ])
    );
}
