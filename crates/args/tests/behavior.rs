use arinsal_args::{ArgsError, Launch, parse};
use similar_asserts::assert_eq;
use std::collections::BTreeMap;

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

/// The emulator switches erlexec emits: `emu_argv` after the program, up to the first `--`.
fn switches(launch: &Launch) -> Vec<&str> {
    launch.emu_argv[1..]
        .iter()
        .map(String::as_str)
        .take_while(|arg| *arg != "--")
        .collect()
}

fn switches_of(argv: &[&str]) -> Vec<String> {
    let launch = parse(argv, &environment()).unwrap_or_else(|error| panic!("{argv:?}: {error}"));
    switches(&launch).into_iter().map(str::to_owned).collect()
}

/// erlexec passes a value glued to the switch as one argument and a separate one as the next;
/// erl_init.c's `get_arg` reads both (`erl +A0 +A 0 +a64 +Wi +R27 -emu_args_exit`).
#[test]
fn attached_values_pass_as_one_switch() {
    assert_eq!(
        switches_of(&["erl", "+A0", "+A", "0", "+a64", "+Wi", "+R27"]),
        ["-A0", "-A", "0", "-a64", "-Wi", "-R27"]
    );
}

#[test]
fn emulator_switches_and_launch_metadata() {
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
    let launch = parse(&argv, &environment()).unwrap();
    assert_eq!(
        switches(&launch),
        [
            "-A",
            "4",
            "-S",
            "4:3",
            "-SDcpu",
            "2:1",
            "-SDio",
            "3",
            "-P",
            "2000000",
            "-Q",
            "100000",
            "-t",
            "8192",
            "-T",
            "7",
            "-hms",
            "233",
            "-hmbs",
            "464",
            "-zdbbl",
            "1024",
            "-C",
            "multi_time_warp",
            "-c",
            "true",
        ]
    );
    // After the switches: `--`, then the boot arguments erl_start passes to init.
    assert_eq!(launch.emu_argv[27], "--");
    assert_eq!(launch.emu_argv[28..], launch.boot_args[..]);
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
    let launch = parse(&["erl", "-mark", "cli", "-extra", "one", "two"], &env).unwrap();
    let marks = launch.init.get_argument("mark").unwrap();
    assert_eq!(
        marks.iter().map(|v| v[0].as_str()).collect::<Vec<_>>(),
        ["a", "cli", "flags", "zflags"]
    );
    assert_eq!(launch.init.plain_args, ["aflag", "one", "two", "zed"]);
}

/// erlexec turns any other `+X` into the switch `-X` and leaves its checking to the emulator
/// (`erl +unknown +# 1 +Mfoo 1 +JPunknown true +P 1 +c -flag value -emu_args_exit`); only a
/// missing value is its own diagnostic.
#[test]
fn erlexec_passes_unknown_switches_to_the_emulator() {
    let env = environment();
    let launch = parse(
        &[
            "erl",
            "+unknown",
            "+#",
            "1",
            "+Mfoo",
            "1",
            "+JPunknown",
            "true",
            "+P",
            "1",
            "+c",
            "-flag",
            "value",
        ],
        &env,
    )
    .unwrap();
    assert_eq!(
        switches(&launch),
        [
            "-unknown",
            "-#",
            "-Mfoo",
            "-JPunknown",
            "true",
            "-P",
            "1",
            "-c"
        ]
    );
    assert_eq!(launch.init.plain_args, ["1", "1"]);
    assert!(matches!(
        parse(&["erl", "+S"], &env),
        Err(ArgsError::ErlDiagnostic(message)) if message.starts_with("Missing argument(s) for '+S'.")
    ));
}

#[test]
fn value_switches_take_the_next_argument() {
    assert_eq!(
        switches_of(&[
            "erl", "+A", "8", "+K", "true", "+sbt", "u", "+Muas", "ageffcbf", "+JPcover", "false",
            "+fnu", "+ec", "+B", "i", "+L", "+v",
        ]),
        [
            "-A", "8", "-K", "true", "-sbt", "u", "-Muas", "ageffcbf", "-JPcover", "false", "-fnu",
            "-ec", "-B", "i", "-L", "-v",
        ]
    );
}

#[test]
fn scheduler_switches_take_their_values() {
    assert_eq!(
        switches_of(&[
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
        ]),
        [
            "-scl",
            "false",
            "-sub",
            "true",
            "-sbwt",
            "none",
            "-sbwtdcpu",
            "short",
            "-sbwtdio",
            "long",
            "-swt",
            "medium",
            "-swtdcpu",
            "high",
            "-swtdio",
            "low",
            "-sfwi",
            "0",
            "-spp",
            "true",
            "-sbt",
            "u",
            "-sss",
            "256",
            "-sssdcpu64",
            "-sssdio",
            "80",
        ]
    );
}

#[test]
fn alloc_a4_allocator_switches_pass_to_the_emulator_as_erlexec_splits_them() {
    // The values are checked by erl_alloc.c handle_args in the emulator, not by erlexec.
    assert_eq!(
        switches_of(&[
            "erl", "+MDmmbcs", "64", "+MMsco", "maybe", "+Mea", "max", "+Mlpm", "all",
        ]),
        [
            "-MDmmbcs", "64", "-MMsco", "maybe", "-Mea", "max", "-Mlpm", "all"
        ]
    );
}

#[test]
fn alloc_enable_and_lpm_flags_keep_attached_and_separate_forms() {
    assert_eq!(
        switches_of(&[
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
        ]),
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
    let launch = parse(&["erl", "+c", "-flag", "value"], &env).unwrap();
    assert_eq!(launch.root_dir, "/otp/override");
    assert_eq!(
        launch.bin_dir,
        concat!("/otp/override/erts-", env!("ARINSAL_ERTS_VERSION"), "/bin")
    );
    // `+c` takes the next argument only when it is a boolean.
    assert_eq!(switches(&launch), ["-c"]);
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
    )
    .unwrap();
    assert_eq!(launch.sname.as_deref(), Some("first"));
    assert_eq!(launch.boot_script.as_deref(), Some("start"));
}

#[test]
fn emulator_switches_stay_out_of_init_arguments() {
    let launch = parse(
        &[
            "erl", "+SDcpu", "0", "+sbwt", "none", "+MBas", "aobf", "+hms", "233", "+A", "0",
        ],
        &environment(),
    )
    .unwrap();
    assert_eq!(
        switches(&launch),
        [
            "-SDcpu", "0", "-sbwt", "none", "-MBas", "aobf", "-hms", "233", "-A", "0"
        ]
    );
    assert!(launch.init.get_argument("A").is_none());
}

#[test]
fn detached_adds_noshell_and_noinput() {
    let launch = parse(&["erl", "-detached"], &environment()).unwrap();
    assert!(launch.detached);
    assert!(launch.noshell);
    assert!(launch.init.get_argument("noinput").is_some());
}

/// A configuration read from standard input leaves none for the shell, as in erlexec.
#[test]
fn configfd_of_standard_input_adds_noshell_and_noinput() {
    let launch = parse(&["erl", "-configfd", "0"], &environment()).unwrap();
    assert!(launch.noshell);
    assert!(launch.init.get_argument("noinput").is_some());
    assert_eq!(
        launch.init.get_argument("configfd"),
        Some(vec![&["0".to_owned()][..]])
    );

    let launch = parse(&["erl", "-configfd", "3"], &environment()).unwrap();
    assert!(!launch.noshell);
    assert!(launch.init.get_argument("noinput").is_none());

    let error = parse(&["erl", "-configfd"], &environment()).unwrap_err();
    assert!(
        error
            .exit_report()
            .1
            .starts_with("Missing argument(s) for '-configfd'."),
        "{error:?}"
    );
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
        let launch = parse(argv, &environment()).unwrap();
        assert_eq!(launch.epmd_daemon.as_deref(), expected, "{argv:?}");
    }
    let launch = parse(
        &["erl", "-sname", "a", "-start_epmd", "false", "-epmd", "x"],
        &environment(),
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
            parse(argv, &environment()).unwrap_err().exit_report(),
            (
                1,
                "erlexec: Missing -proto_dist option, expected when using -no_epmd.\n".to_owned()
            ),
            "{argv:?}"
        );
    }
    let launch = parse(&["erl", "-no_epmd", "-proto_dist", "my"], &environment()).unwrap();
    assert_eq!(
        launch
            .init
            .get_argument("proto_dist")
            .map(|values| values.concat()),
        Some(vec!["my".to_owned()])
    );
    let error = parse(&["erl", "-start_epmd", "maybe"], &environment()).unwrap_err();
    assert!(
        error
            .exit_report()
            .1
            .starts_with("Expected boolean argument for '-start_epmd'.\nUsage: erl "),
        "{error:?}"
    );
}
