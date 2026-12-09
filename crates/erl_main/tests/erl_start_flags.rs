//! `early_init` and `erl_start` emulator flags against `erl`: the diagnostic text, the usage
//! text and the exit status of bad flags (the first bad flag in erts order wins), and the
//! values good flags give `erlang:system_info/1`.
// Port of erts/emulator/beam/erl_init.c (early_init, erl_start), OTP-29.1.1.

use similar_asserts::assert_eq;
use std::process::Command;

fn root() -> String {
    let output = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~s\",[code:root_dir()]),halt().",
        ])
        .env("ERL_AFLAGS", "")
        .env("ERL_FLAGS", "")
        .env("ERL_ZFLAGS", "")
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap()
}

/// `(exit status, stdout, stderr)` of `executable flags -noshell -eval Eval`. The emulator path
/// erl_start prints in `unknown flag` is replaced by `EMU`.
fn run(executable: &str, root: &str, flags: &[&str], eval: &str) -> (Option<i32>, String, String) {
    let mut command = Command::new(executable);
    command
        .args(flags)
        .args(["-noshell", "-eval", eval])
        .env("ERL_AFLAGS", "")
        .env("ERL_FLAGS", "")
        .env("ERL_ZFLAGS", "")
        .env("ERL_CRASH_DUMP", "/dev/null")
        .env_remove("ERL_EPMD_PORT");
    if executable != "erl" {
        command.env("ERL_ROOTDIR", root);
    }
    let output = command.output().unwrap();
    let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    if let Some((first, rest)) = stderr.split_once(" unknown flag ") {
        assert!(!first.contains('\n'), "{first}");
        stderr = format!("EMU unknown flag {rest}");
    }
    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr,
    )
}

fn same_as_erl(flags: &[&str], eval: &str) {
    let root = root();
    let erl = run("erl", &root, flags, eval);
    let ours = run(env!("CARGO_BIN_EXE_arinsal"), &root, flags, eval);
    assert_eq!(ours, erl, "{flags:?}");
}

#[test]
fn erl_start_bad_flags_match_erl() {
    for flags in [
        &["+S", "x"][..],
        &["+S", "0:3"],
        &["+SP", "-1"],
        &["+SDcpu", "x"],
        &["+SDio", "0"],
        &["+A", "2000"],
        &["+rg", "x"],
        &["+dcgx"],
        &["+P", "5"],
        &["+Q", "legacyx"],
        &["+t", "10"],
        &["+T", "10"],
        &["+hms", "0"],
        &["+hmax", "-1"],
        &["+hmaxk", "maybe"],
        &["+hmqd", "x"],
        &["+hpds", "0"],
        &["+zdbbl", "0"],
        &["+zdntgc", "x"],
        &["+zebwt", "x"],
        &["+zosrl", "0"],
        &["+zhft", "-1"],
        &["+zq", "1"],
        &["+sbt", "zz"],
        &["+sbwt", "x"],
        &["+swt", "x"],
        &["+sws", "x"],
        &["+swct", "x"],
        &["+sss", "1"],
        &["+sfwi", "-1"],
        &["+scl", "x"],
        &["+spp", "x"],
        &["+C", "x"],
        &["+W", "x"],
        &["+n", "x"],
        &["+pc", "x"],
        &["+pad", "x"],
        &["+fnx"],
        &["+fnux"],
        &["+Dibpl", "x"],
        &["+JDdump", "x"],
        &["+JMsingle", "x"],
        &["+a", "1"],
        &["+R", "1"],
        &["+IOs", "x"],
        &["+IOt", "0"],
        &["+Zq"],
        &["+e", "-1"],
        &["+R", "30"],
        &["+i"],
        &["+sct", ""],
        &["+sct", "L0-1c0"],
        &["+sct", "L0,0c0-1"],
        &["+sct", "Lx"],
        &["+sct", "L0-x"],
        &["+sct", "c0L0"],
        &["+sct", "c0"],
        &["+sct", "L0q0"],
        &["+sct", "L0-3t0-1c0-1p0n0"],
        &["+sct", "L0c0p0n0:L1c0p0n1"],
        &["+sct", "L70000"],
    ] {
        same_as_erl(flags, "halt().");
    }
}

/// early_init reads `-S` before `erts_alloc_init` reads `-M`, and both before erl_start's
/// loop: the first bad flag in that order is the one reported.
#[test]
fn erl_start_first_bad_flag_in_erts_order_wins() {
    for flags in [
        &["+Mea", "foo", "+S", "x"][..],
        &["+P", "5", "+Mea", "foo"],
        &["+P", "5", "+S", "x"],
        &["+hms", "0", "+P", "5"],
        &["+IOs", "x", "+P", "5"],
        &["+Mea", "foo", "+IOs", "x"],
    ] {
        same_as_erl(flags, "halt().");
    }
}

#[test]
fn erl_start_good_flags_match_erl() {
    let eval = "io:format(\"~p~n\", [[erlang:system_info(K) || K <- [schedulers, \
                schedulers_online, dirty_cpu_schedulers, dirty_cpu_schedulers_online, \
                dirty_io_schedulers, thread_pool_size, process_limit, port_limit, \
                time_warp_mode, delayed_node_table_gc, break_ignored, port_parallelism, \
                atom_limit, modified_timing_level]]]), halt().";
    for flags in [
        &[][..],
        &["+S", "3:2", "+SDcpu", "2:1", "+SDio", "5"],
        &["+SP", "50:25"],
        &["+A", "4", "+P", "4096", "+Q", "2048", "+t", "100000"],
        &[
            "+zdntgc",
            "5",
            "+Bi",
            "+spp",
            "true",
            "+C",
            "single_time_warp",
            "+T",
            "3",
        ],
        &["+zdntgc", "infinity", "+B", "i"],
    ] {
        same_as_erl(flags, eval);
    }
}

/// `-R`, `-e`, `-ec`, `-r` and `ERL_MAX_ETS_TABLES` land in the erl_init.c / erl_db.c globals
/// that `system_info/1`, `ets:new/2` and `init_db` read.
#[test]
fn erl_start_erl_db_and_compat_flags_match_erl() {
    let eval = "io:format(\"~p~n\", [[erlang:system_info(K) || K <- [compat_rel, \
                ets_always_compress, ets_realloc_moves, ets_limit]] \
                ++ [ets:info(ets:new(t, []), compressed)]]), \
                T = ets:new(t, [set]), [ets:insert(T, {K, lists:seq(1, K)}) || K <- [1, 2, 3]], \
                [ets:insert(T, {K, lists:seq(1, 2 * K)}) || K <- [1, 2, 3]], \
                io:format(\"~p~n\", [lists:sort(ets:tab2list(T))]), halt().";
    for flags in [
        &[][..],
        &["+R", "27"],
        &["+ec"],
        &["+r"],
        &["+e", "100000"],
        &["+e", "1", "+ec", "+r", "+R", "28"],
    ] {
        same_as_erl(flags, eval);
    }
}

/// `-L`: the loader drops the `Line` chunk, so stack frames carry no location.
#[test]
fn erl_start_no_line_info_matches_erl() {
    let eval = "io:format(\"~p~n\", [catch lists:foldl(fun(_, _) -> error(x) end, 0, [1])]), \
                halt().";
    same_as_erl(&["+L"], eval);
    same_as_erl(&[], eval);
}

/// `-i Mod`: `erl_first_process_otp` starts `erl_init:start(Mod, BootArgs)`.
#[test]
fn erl_start_init_module_matches_erl() {
    same_as_erl(&["+i", "nosuchmod"], "halt().");
}

/// `-sct`: `erts_init_cpu_topology_string` gives `user_cpudata`.
#[test]
fn erl_start_cpu_topology_flag_matches_erl() {
    let eval = "io:format(\"~p~n\", [erlang:system_info(cpu_topology)]), halt().";
    for flags in [
        &["+sct", "L0-3c0-3"][..],
        &["+sct", "L0-3t0-1c0-1"],
        &["+sct", "L3-0c0-3p0"],
        &["+sct", "L0,1c0,1n0:L2,3c0,1n1"],
        &["+sct", "L0-1n0p0:L2-3n1p0"],
    ] {
        same_as_erl(flags, eval);
    }
}

#[test]
fn erl_start_version_flag_matches_erl() {
    same_as_erl(&["+V"], "halt().");
}
