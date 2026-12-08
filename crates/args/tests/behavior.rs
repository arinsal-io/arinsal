use std::collections::BTreeMap;
use std::process::Command;

use arinsal_args::{ArgsError, Limit, SchedulerCount, TimeWarp, parse};
use similar_asserts::assert_eq;

fn environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("ROOTDIR".into(), "/otp/from-wrapper".into()),
        (
            "BINDIR".into(),
            concat!(
                "/otp/from-wrapper/erts-",
                env!("ARINSAL_ERTS_VERSION"),
                "/bin"
            )
            .into(),
        ),
        ("PROGNAME".into(), "erl".into()),
        ("HOME".into(), "/tmp/arinsal-test-home".into()),
    ])
}

/// erl_init.c takes the value of these flags attached as well (`get_arg(argv[i]+2, ...)`); OTP's
/// erlc starts its emulator with `+A0`.
#[test]
fn attached_values_parse_as_separate_ones() {
    for (attached, separate) in [
        (&["erl", "+A0"][..], &["erl", "+A", "0"][..]),
        (&["erl", "+A4"], &["erl", "+A", "4"]),
        (&["erl", "+a64"], &["erl", "+a", "64"]),
        (&["erl", "+e10000"], &["erl", "+e", "10000"]),
        (&["erl", "+Wi"], &["erl", "+W", "i"]),
        (&["erl", "+R27"], &["erl", "+R", "27"]),
    ] {
        let attached_launch = parse(attached, &environment(), &cpus());
        assert!(attached_launch.is_ok(), "{attached:?}: {attached_launch:?}");
        assert_eq!(
            attached_launch.unwrap().emulator,
            parse(separate, &environment(), &cpus()).unwrap().emulator,
            "{attached:?}"
        );
    }
}

#[test]
fn typed_emulator_flags_and_launch_metadata() {
    let argv = [
        "erl",
        "+A",
        "4",
        "+S",
        "4:3",
        "+SDcpu",
        "2:1",
        "+SDio",
        "3",
        "+P",
        "2000000",
        "+Q",
        "100000",
        "+t",
        "8192",
        "+T",
        "7",
        "+hms",
        "233",
        "+hmbs",
        "464",
        "+zdbbl",
        "1024",
        "+C",
        "multi_time_warp",
        "+c",
        "true",
        "+Spool",
        "batch:2,3",
        "-boot",
        "start",
        "-mode",
        "embedded",
        "-noshell",
        "-sname",
        "worker",
        "-env",
        "PORT",
        "4321",
    ];
    let launch = parse(&argv, &environment(), &cpus()).unwrap();
    assert_eq!(launch.emulator.async_threads, Some(4));
    assert_eq!(
        launch.emulator.schedulers,
        Some(SchedulerCount {
            total: 4,
            online: Some(3)
        })
    );
    assert_eq!(
        launch.emulator.dirty_cpu_schedulers,
        Some(SchedulerCount {
            total: 2,
            online: Some(1)
        })
    );
    assert_eq!(launch.emulator.dirty_io_schedulers, Some(3));
    assert_eq!(launch.emulator.process_limit, Some(Limit::Value(2_000_000)));
    assert_eq!(launch.emulator.port_limit, Some(Limit::Value(100_000)));
    assert_eq!(launch.emulator.atom_limit, Some(8192));
    assert_eq!(launch.emulator.modified_timing_level, Some(7));
    assert_eq!(launch.emulator.min_heap_size, Some(233));
    assert_eq!(launch.emulator.min_binary_heap_size, Some(464));
    assert_eq!(launch.emulator.distribution_buffer_busy_limit, Some(1024));
    assert_eq!(launch.emulator.time_warp, Some(TimeWarp::Multi));
    assert_eq!(launch.emulator.time_correction, Some(true));
    assert_eq!(launch.emulator.core_pools[0].name, "batch");
    assert_eq!(launch.emulator.core_pools[0].cpus, [2, 3]);
    assert_eq!(launch.boot_script.as_deref(), Some("start"));
    assert_eq!(launch.mode.as_deref(), Some("embedded"));
    assert!(launch.noshell);
    assert_eq!(launch.sname.as_deref(), Some("worker"));
    assert_eq!(launch.set_env.get("PORT").map(String::as_str), Some("4321"));
    assert!(launch.init.get_argument("env").is_none());
}

#[test]
fn source_order_and_plain_arguments() {
    let mut env = environment();
    env.insert("ERL_AFLAGS".into(), "-mark a -extra aflag".into());
    env.insert("ERL_FLAGS".into(), "-mark flags -extra zed".into());
    env.insert("ERL_ZFLAGS".into(), "-mark zflags".into());
    let launch = parse(
        &["erl", "-mark", "cli", "-extra", "one", "two"],
        &env,
        &cpus(),
    )
    .unwrap();
    let marks = launch.init.get_argument("mark").unwrap();
    assert_eq!(
        marks.iter().map(|v| v[0].as_str()).collect::<Vec<_>>(),
        ["a", "cli", "flags", "zflags"]
    );
    assert_eq!(launch.init.plain_args, ["aflag", "one", "two", "zed"]);
}

#[test]
fn rejects_unknown_and_invalid_emulator_options() {
    let env = environment();
    assert!(matches!(
        parse(&["erl", "+unknown"], &env, &cpus()),
        Err(ArgsError::UnknownEmulatorFlag(_))
    ));
    assert!(matches!(
        parse(&["erl", "+#", "1"], &env, &cpus()),
        Err(ArgsError::UnknownEmulatorFlag(_))
    ));
    // erl 29.1.1: erlexec passes unknown +M tokens on as `-M...` for erl_alloc.c::handle_args,
    // which reports them when the emulator starts (crates/erl_main/tests/flags.rs).
    assert_eq!(
        parse(&["erl", "+Mfoo", "1"], &env, &cpus())
            .unwrap()
            .emulator
            .alloc_argv,
        ["-Mfoo"]
    );
    assert!(matches!(
        parse(&["erl", "+JPunknown", "true"], &env, &cpus()),
        Err(ArgsError::UnknownEmulatorFlag(_))
    ));
    assert!(matches!(
        parse(&["erl", "+P", "1"], &env, &cpus()),
        Err(ArgsError::InvalidValue { .. })
    ));
    assert!(matches!(
        parse(&["erl", "+t", "1"], &env, &cpus()),
        Err(ArgsError::InvalidValue { .. })
    ));
    assert!(matches!(
        parse(&["erl", "+S"], &env, &cpus()),
        Err(ArgsError::ErlDiagnostic(message)) if message.starts_with("Missing argument(s) for '+S'.")
    ));
    assert!(matches!(
        parse(&["erl", "-make"], &env, &cpus()),
        Err(ArgsError::UnsupportedOption(_))
    ));
}

#[test]
fn jd_dump_is_a_typed_emulator_flag() {
    let env = environment();
    assert!(
        parse(&["erl", "+JDdump", "true"], &env, &cpus())
            .unwrap()
            .emulator
            .jit_asm_dump
    );
    assert!(
        !parse(&["erl", "+JDdump", "false"], &env, &cpus())
            .unwrap()
            .emulator
            .jit_asm_dump
    );
    assert!(matches!(
        parse(&["erl", "+JDdump", "invalid"], &env, &cpus()),
        Err(ArgsError::ErlDiagnostic(message)) if message.starts_with("bad +JDdump flag invalid")
    ));
}

#[test]
fn accepted_ignored_flags_are_reported() {
    let launch = parse(
        &[
            "erl", "+A", "8", "+K", "true", "+sbt", "u", "+Muas", "ageffcbf", "+JPcover", "false",
            "+fnu", "+ec", "+B", "i", "+L", "+v",
        ],
        &environment(),
        &cpus(),
    )
    .unwrap();
    // `+fnu` is implemented (erts_set_user_requested_filename_encoding), not ignored.
    assert_eq!(launch.emulator.filename_encoding.as_deref(), Some("u"));
    assert_eq!(launch.emulator.ignored.len(), 7);
    assert_eq!(launch.emulator.ignored[4].value.as_deref(), Some("i"));
    assert_eq!(launch.emulator.warnings().len(), 6);
    assert!(
        launch
            .emulator
            .warnings()
            .iter()
            .all(|warning| !warning.starts_with("+A ") && !warning.starts_with("+M"))
    );
}

/// erts_init_scheduler_bind_type_string: without an affinity API erts_bind_to_cpu is -ENOTSUP,
/// so every bind type but `u` is refused.
#[cfg(not(target_os = "linux"))]
#[test]
fn scheduler_bind_types_other_than_unbound_are_not_supported() {
    assert!(parse(&["erl", "+sbt", "u"], &environment(), &cpus()).is_ok());
    assert!(matches!(
        parse(&["erl", "+sbt", "db"], &environment(), &cpus()),
        Err(ArgsError::ErlDiagnostic(message))
            if message.starts_with("setting scheduler bind type 'db' failed: not supported\r\n")
    ));
}

#[test]
fn scheduler_flags_are_parsed_into_runtime_options() {
    let launch = parse(
        &[
            "erl",
            "+scl",
            "false",
            "+sub",
            "true",
            "+sbwt",
            "none",
            "+sbwtdcpu",
            "short",
            "+sbwtdio",
            "long",
            "+swt",
            "medium",
            "+swtdcpu",
            "high",
            "+swtdio",
            "low",
            "+sfwi",
            "0",
            "+spp",
            "true",
            "+sbt",
            "u",
            "+sss",
            "256",
            "+sssdcpu64",
            "+sssdio",
            "80",
        ],
        &environment(),
        &cpus(),
    )
    .unwrap();
    let options = launch.emulator.scheduler;
    assert_eq!(options.compact_load, Some(false));
    assert_eq!(options.utilization_balancing, Some(true));
    assert_eq!(
        options.busy_wait,
        [
            Some("none".into()),
            Some("short".into()),
            Some("long".into())
        ]
    );
    assert_eq!(
        options.wakeup,
        [
            Some("medium".into()),
            Some("high".into()),
            Some("low".into())
        ]
    );
    assert_eq!(options.forced_wakeup_interval, Some(0));
    assert_eq!(options.port_parallelism, Some(true));
    assert_eq!(options.bind_type.as_deref(), Some("u"));
    assert_eq!(options.stack_sizes, [Some(256), Some(64), Some(80)]);
}

#[test]
fn scheduler_stack_size_outside_erts_bounds_is_rejected() {
    // erl 29.1.1: "bad stack size for scheduler threads 10" followed by the usage text.
    for (flag, value, scheduler) in [
        ("+sss", "10", "scheduler"),
        ("+sssdcpu", "9000", "dirty CPU scheduler"),
        ("+sssdio", "x", "dirty IO scheduler"),
    ] {
        let error = parse(&["erl", flag, value], &environment(), &cpus()).unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains(&format!("bad stack size for {scheduler} threads {value}")),
            "{text}"
        );
    }
}

#[test]
fn alloc_a4_allocator_switches_pass_to_the_emulator_as_erlexec_splits_them() {
    let launch = parse(
        &[
            "erl", "+MDmmbcs", "64", "+MMsco", "maybe", "+Mea", "max", "+Mlpm", "all",
        ],
        &environment(),
        &cpus(),
    )
    .unwrap();
    // The values are checked by erl_alloc.c handle_args in the emulator, not by erlexec.
    assert_eq!(
        launch.emulator.alloc_argv,
        [
            "-MDmmbcs", "64", "-MMsco", "maybe", "-Mea", "max", "-Mlpm", "all"
        ]
    );
}

#[test]
fn alloc_enable_and_lpm_flags_keep_attached_and_separate_forms() {
    let env = environment();
    let launch = parse(
        &[
            "erl",
            "+Meamin",
            "+Mea",
            "max",
            "+MEefalse",
            "+MEe",
            "true",
            "+Mlpmno",
            "+Mlpm",
            "all",
            "+Muycs1024",
            "+Muycs",
            "512",
            "+Mummc10",
        ],
        &env,
        &cpus(),
    )
    .unwrap();
    assert_eq!(
        launch.emulator.alloc_argv,
        [
            "-Meamin",
            "-Mea",
            "max",
            "-MEefalse",
            "-MEe",
            "true",
            "-Mlpmno",
            "-Mlpm",
            "all",
            "-Muycs1024",
            "-Muycs",
            "512",
            "-Mummc10",
        ]
    );
}

#[test]
fn erlexec_root_override_and_optional_time_correction() {
    let mut env = environment();
    env.insert("ERL_ROOTDIR".into(), "/otp/override".into());
    let launch = parse(&["erl", "+c", "-flag", "value"], &env, &cpus()).unwrap();
    assert_eq!(launch.root_dir, "/otp/override");
    assert_eq!(
        launch.bin_dir,
        concat!("/otp/override/erts-", env!("ARINSAL_ERTS_VERSION"), "/bin")
    );
    assert_eq!(launch.emulator.time_correction, Some(false));
    assert_eq!(
        launch.init.get_argument("flag").unwrap()[0],
        &["value".to_owned()]
    );
}

#[test]
fn code_path_follows_init_grouping() {
    let launch = parse(
        &[
            "erl", "-pa", "a", "b", "-pz", "c", "-pa", "d", "-mode", "embedded", "-path", "only",
        ],
        &environment(),
        &cpus(),
    )
    .unwrap();
    let path = launch.init.code_path();
    assert_eq!(path.prepend, ["d", "a", "b"]);
    assert_eq!(path.append, ["c"]);
    assert_eq!(path.replace, Some(vec!["only".into()]));
    assert!(!path.interactive);
    assert_eq!(launch.mode.as_deref(), Some("embedded"));
}

#[test]
fn first_node_name_and_boot_script_win() {
    let launch = parse(
        &[
            "erl",
            "-sname",
            "first",
            "-sname",
            "second",
            "-boot",
            "start",
            "-boot",
            "start_sasl",
        ],
        &environment(),
        &cpus(),
    )
    .unwrap();
    assert_eq!(launch.sname.as_deref(), Some("first"));
    assert_eq!(launch.boot_script.as_deref(), Some("start"));
}

#[test]
fn dirty_cpu_zero_is_accepted_and_not_applied_as_a_warning() {
    let launch = parse(
        &[
            "erl", "+SDcpu", "0", "+sbwt", "none", "+MBas", "aobf", "+hms", "233", "+A", "0",
        ],
        &environment(),
        &cpus(),
    )
    .unwrap();
    assert_eq!(launch.emulator.dirty_cpu_schedulers.unwrap().total, 0);
    assert_eq!(launch.emulator.min_heap_size, Some(233));
    assert!(launch.emulator.warnings().is_empty());
    assert!(launch.init.get_argument("A").is_none());
}

#[test]
fn detached_adds_noshell_and_noinput() {
    let launch = parse(&["erl", "-detached"], &environment(), &cpus()).unwrap();
    assert!(launch.detached);
    assert!(launch.noshell);
    assert!(launch.init.get_argument("noinput").is_some());
}

#[test]
fn emulator_acceptance_matches_otp_for_representative_flags() {
    if Command::new("erl").arg("-version").output().is_err() {
        eprintln!(
            "skipping emulator_acceptance_matches_otp_for_representative_flags: erl is unavailable"
        );
        return;
    }
    // `+M` switches are checked by the emulator (erl_alloc.c handle_args), not by the
    // launcher: crates/erl_main/tests/flags.rs compares those diagnostics with erl.
    let cases: &[&[&str]] = &[
        &["+A", "1"],
        &["+K", "true"],
        &["+ec"],
        &["+Muas", "ageffcbf"],
        &["+JPcover", "false"],
        &["+fnu"],
        &["+B", "i"],
        &["+L"],
        &["+v"],
        &["+H"],
        &["+pc", "unicode"],
        &["+hms", "233"],
        &["+hmbs", "464"],
        &["+zdbbl", "1024"],
        &["+scl", "false", "+sub", "true"],
        &["+sbwt", "none", "+sbwtdcpu", "short", "+sbwtdio", "long"],
        &["+swt", "medium", "+swtdcpu", "high", "+swtdio", "low"],
        &["+sfwi", "0", "+spp", "true", "+sbt", "u"],
        &["+S", "4:4"],
        &["+Q", "100000"],
        &["+#", "1"],
        &["+JPunknown", "true"],
        &["+sunknown", "1"],
        &["+bad"],
        &["+P", "1"],
        &["+Q", "1"],
    ];
    for options in cases {
        let mut argv = vec!["erl"];
        argv.extend_from_slice(options);
        let parsed = parse(&argv, &environment(), &cpus());
        let actual = Command::new("erl")
            .args(["-noshell", "-eval", "halt()."])
            .args(*options)
            .env("ERL_AFLAGS", "")
            .env("ERL_FLAGS", "")
            .env("ERL_ZFLAGS", "")
            .env("ERL_CRASH_DUMP", "/dev/null")
            .output()
            .unwrap();
        assert_eq!(
            parsed.is_ok(),
            actual.status.success(),
            "{options:?}: {}",
            String::from_utf8_lossy(&actual.stderr)
        );
    }
}

#[test]
fn parses_jpperf_flags() {
    use arinsal_args::{
        BEAMASM_PERF_DISABLED, BEAMASM_PERF_DUMP, BEAMASM_PERF_ENABLED, BEAMASM_PERF_FP,
        BEAMASM_PERF_MAP,
    };
    let env = environment();

    let default = parse(&["erl"], &env, &cpus()).unwrap();
    assert_eq!(default.emulator.jit_perf_support, BEAMASM_PERF_DISABLED);

    let fp = parse(&["erl", "+JPperf", "fp"], &env, &cpus()).unwrap();
    assert_eq!(fp.emulator.jit_perf_support, BEAMASM_PERF_FP);

    let map_no_fp = parse(
        &["erl", "+JPperf", "map", "+JPperf", "no_fp"],
        &env,
        &cpus(),
    )
    .unwrap();
    assert_eq!(map_no_fp.emulator.jit_perf_support, BEAMASM_PERF_MAP);

    let dump = parse(&["erl", "+JPperf", "dump"], &env, &cpus()).unwrap();
    assert_eq!(dump.emulator.jit_perf_support, BEAMASM_PERF_DUMP);

    let on_off = parse(
        &["erl", "+JPperf", "true", "+JPperf", "false"],
        &env,
        &cpus(),
    )
    .unwrap();
    assert_eq!(on_off.emulator.jit_perf_support, BEAMASM_PERF_DISABLED);

    let enabled = parse(&["erl", "+JPperf", "true"], &env, &cpus()).unwrap();
    assert_eq!(enabled.emulator.jit_perf_support, BEAMASM_PERF_ENABLED);

    let bad = parse(&["erl", "+JPperf", "bogus"], &env, &cpus());
    assert!(matches!(bad, Err(ArgsError::ErlDiagnostic(ref m)) if m.contains("bad +JPperf")));

    let dir = parse(&["erl", "+JPperfdirectory", "/var/tmp"], &env, &cpus()).unwrap();
    assert_eq!(dir.emulator.jit_perf_directory.as_deref(), Some("/var/tmp"));
    assert!(dir.emulator.ignored.is_empty());

    assert!(!default.emulator.jit_single_map);
    let single_on = parse(&["erl", "+JMsingle", "true"], &env, &cpus()).unwrap();
    assert!(single_on.emulator.jit_single_map);
    let single_inline = parse(&["erl", "+JMsingletrue"], &env, &cpus()).unwrap();
    assert!(single_inline.emulator.jit_single_map);
    let single_off = parse(
        &["erl", "+JMsingle", "true", "+JMsingle", "false"],
        &env,
        &cpus(),
    )
    .unwrap();
    assert!(!single_off.emulator.jit_single_map);
    let bad_single = parse(&["erl", "+JMsingle", "bogus"], &env, &cpus());
    assert!(
        matches!(bad_single, Err(ArgsError::ErlDiagnostic(ref m)) if m.contains("bad +JMsingle"))
    );
    let bad_jm = parse(&["erl", "+JMfoo"], &env, &cpus());
    assert!(matches!(bad_jm, Err(ArgsError::ErlDiagnostic(ref m)) if m.contains("bad +JM")));
}

#[test]
fn scheduler_polling_flag_is_a_boolean() {
    let launch = parse(&["erl", "+IOs", "false"], &environment(), &cpus()).unwrap();
    assert_eq!(launch.emulator.scheduler_polling, Some(false));
    let launch = parse(&["erl", "+IOs", "true"], &environment(), &cpus()).unwrap();
    assert_eq!(launch.emulator.scheduler_polling, Some(true));
    let launch = parse(&["erl"], &environment(), &cpus()).unwrap();
    assert_eq!(launch.emulator.scheduler_polling, None);
    let error = parse(&["erl", "+IOs", "maybe"], &environment(), &cpus()).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("bad +IOs boolean argument: maybe")
    );
}

/// The counts `erts_pre_early_init_cpu_topology` gives `erl_start` on this machine.
fn cpus() -> arinsal_args::EarlyCpuCounts {
    let cpuinfo = arinsal_alloc::cpuinfo::ErtsCpuInfo::erts_cpu_info_create();
    arinsal_args::EarlyCpuCounts {
        ncpu: cpuinfo.erts_get_cpu_configured(),
        ncpuonln: cpuinfo.erts_get_cpu_online(),
        ncpuavail: cpuinfo.erts_get_cpu_available(),
        ncpuquota: cpuinfo.erts_get_cpu_quota(),
    }
}

/// erlexec starts `"$BINDIR/epmd" -daemon` for a distributed node unless `-start_epmd false`
/// or `-no_epmd` says not to; `-epmd` replaces the command and is not passed on.
#[test]
fn distributed_nodes_start_epmd_as_erlexec_does() {
    let default = concat!(
        "\"/otp/from-wrapper/erts-",
        env!("ARINSAL_ERTS_VERSION"),
        "/bin/epmd\" -daemon"
    );
    for (argv, expected) in [
        (&["erl"][..], None),
        (&["erl", "-sname", "a"], Some(default)),
        (&["erl", "-name", "a@example.org"], Some(default)),
        (&["erl", "-sname", "a", "-start_epmd", "false"], None),
        (
            &[
                "erl",
                "-start_epmd",
                "false",
                "-start_epmd",
                "true",
                "-sname",
                "a",
            ],
            Some(default),
        ),
        (
            &["erl", "-sname", "a", "-no_epmd", "-proto_dist", "my"],
            None,
        ),
        (
            &["erl", "-sname", "a", "-epmd", "my_epmd -daemon"],
            Some("my_epmd -daemon"),
        ),
        (&["erl", "-epmd", "my_epmd -daemon"], None),
    ] {
        let launch = parse(argv, &environment(), &cpus()).unwrap();
        assert_eq!(launch.epmd_daemon.as_deref(), expected, "{argv:?}");
    }
    let launch = parse(
        &["erl", "-sname", "a", "-start_epmd", "false", "-epmd", "x"],
        &environment(),
        &cpus(),
    )
    .unwrap();
    assert_eq!(
        launch
            .init
            .get_argument("start_epmd")
            .map(|values| values.concat()),
        Some(vec!["false".to_owned()])
    );
    assert_eq!(launch.init.get_argument("epmd"), None);
    for argv in [
        &["erl", "-no_epmd"][..],
        &["erl", "-sname", "a", "-no_epmd"],
    ] {
        assert_eq!(
            parse(argv, &environment(), &cpus())
                .unwrap_err()
                .exit_report(),
            (
                1,
                "erlexec: Missing -proto_dist option, expected when using -no_epmd.\n".to_owned()
            ),
            "{argv:?}"
        );
    }
    let launch = parse(
        &["erl", "-no_epmd", "-proto_dist", "my"],
        &environment(),
        &cpus(),
    )
    .unwrap();
    assert_eq!(
        launch
            .init
            .get_argument("proto_dist")
            .map(|values| values.concat()),
        Some(vec!["my".to_owned()])
    );
    let error = parse(&["erl", "-start_epmd", "maybe"], &environment(), &cpus()).unwrap_err();
    assert!(
        error
            .exit_report()
            .1
            .starts_with("Expected boolean argument for '-start_epmd'.\nUsage: erl "),
        "{error:?}"
    );
}
