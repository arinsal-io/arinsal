//! Creation order of atoms and exports at boot, against `erl`.
//!
//! The atom table and the export tables are index tables: atom indexes follow creation order
//! (atom.c `atom_put_index`) and `erlang:get_module_info(M, exports)` lists the active export
//! table in reverse index order (erl_bif_info.c `exported_from_module`). erts creates its static
//! atoms (atom.names, bif.tab), the exports of `erts_bif_info_init`, of the BIF table and of
//! the other `erl_init` initialisers in a fixed order, then loads the preloaded modules one by
//! one. Everything after that is concurrent: `init` prepares the modules of the boot script in
//! parallel (erl_prim_loader `efile_get_mods_par`), so both runtimes vary there from run to
//! run. The cases compare only the part that is deterministic in erts.
use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

/// Runs `expr` in `program -noshell` and returns its stdout lines starting with `BO `.
fn run(program: &Path, expr: &str) -> Vec<String> {
    let output = Command::new(program)
        .args(["-noshell", "-eval", expr])
        .output_polled()
        .unwrap_or_else(|error| panic!("run {}: {error}", program.display()));
    assert!(
        output.status.success(),
        "{} failed: {}",
        program.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| line.starts_with("BO "))
        .map(str::to_owned)
        .collect()
}

fn compare(expr: &str, at_least: usize) {
    let Ok(erl) = which_erl() else {
        eprintln!("erl unavailable; skipping boot order differential test");
        return;
    };
    let arinsal = crate::common::arinsal_binary().expect("build arinsal first");
    let expected = run(&erl, expr);
    assert!(
        expected.len() >= at_least,
        "reference printed {} lines",
        expected.len()
    );
    let actual = run(&arinsal, expr);
    similar_asserts::assert_eq!(expected, actual);
}

fn which_erl() -> Result<std::path::PathBuf, ()> {
    Command::new("erl")
        .arg("-version")
        .output_polled()
        .map(|_| "erl".into())
        .map_err(|_| ())
}

/// The atoms from index 0 up to `erlangrc`, the last atom the boot script creates before `init`
/// starts loading its modules in parallel: the static atoms, the atoms of the preloaded modules
/// and the arguments and the script of the boot.
#[test]
fn atom_creation_order_up_to_the_parallel_load_matches_erl() {
    compare(
        "erts_debug:set_internal_state(available_internal_state, true), \
         At = fun(I) -> erts_debug:get_internal_state({atom, I}) end, \
         Last = (fun F(I) -> case At(I) of erlangrc -> I; _ -> F(I + 1) end end)(0), \
         [io:format(\"BO ~w ~w~n\", [I, At(I)]) || I <- lists:seq(0, Last)], halt().",
        3000,
    );
}

/// The exports of the preloaded modules, which carry the exports put by `erts_bif_info_init`,
/// `init_emulator`, `init_db`, `init_dist`, `erts_init_bif`, `erts_beam_bif_load_init` and the
/// rest of `erl_init`, followed by the functions of the module itself.
#[test]
fn preloaded_export_order_matches_erl() {
    compare(
        "[io:format(\"BO ~w ~w~n\", [M, lists:reverse(erlang:get_module_info(M, exports))]) \
         || M <- [erlang, erts_internal, erts_code_purger, init, erl_prim_loader, prim_file, \
                  prim_inet, prim_net, prim_socket, prim_buffer, prim_eval, prim_zip, zlib, \
                  atomics, counters, persistent_term, erl_tracer, socket_registry, erl_init, \
                  erts_literal_area_collector, erts_dirty_process_signal_handler, \
                  erts_trace_cleaner]], halt().",
        20,
    );
}
