//! The `arinsal` emulator binary.

#![forbid(unsafe_code)]

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .first()
        .is_some_and(|arg| arg == "--arinsal-detached-stage1")
    {
        args.remove(0);
        if let Err(error) = rustix::process::setsid() {
            eprintln!("arinsal: cannot detach session: {error}");
            std::process::exit(1);
        }
        let executable = std::env::current_exe().unwrap_or_else(|error| {
            eprintln!("arinsal: cannot locate executable for detached startup: {error}");
            std::process::exit(1);
        });
        let result = std::process::Command::new(executable)
            .arg("--arinsal-detached-child")
            .args(&args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if let Err(error) = result {
            eprintln!("arinsal: cannot start detached emulator: {error}");
        }
        std::process::exit(0);
    }
    let detached_child = args
        .first()
        .is_some_and(|arg| arg == "--arinsal-detached-child");
    if detached_child {
        args.remove(0);
    }
    arinsal_vm::install_crash_dump();
    arinsal_nif::ensure_exports();
    arinsal_vm::ensure_nif_exports();
    match args.first().map(String::as_str) {
        Some("--version") => println!(
            "arinsal {} (OTP {}, ERTS {})",
            env!("ARINSAL_VERSION"),
            env!("ARINSAL_OTP_VERSION"),
            env!("ARINSAL_ERTS_VERSION"),
        ),
        _ if args.first().is_some_and(|arg| arg == "erl") => erl_launch(&args[1..], detached_child),
        _ => erl_launch(&args, detached_child),
    }
}

/// Runs the epmd command as erlexec's `system()` call does and leaves epmd's own exit
/// status alone: `epmd -daemon` fails when an epmd already listens, which is fine.
// Port of erts/etc/common/erlexec.c:1328 (start_epmd_daemon), OTP-29.1.1.
fn start_epmd_daemon(command: &str) {
    if let Err(error) = std::process::Command::new("/bin/sh")
        .args(["-c", command])
        .status()
    {
        eprintln!(
            "Error spawning {command} (error {})",
            error.raw_os_error().unwrap_or(0)
        );
        std::process::exit(1);
    }
}

fn erl_launch(args: &[String], detached_child: bool) -> ! {
    use arinsal_args::{Env, parse};
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::path::PathBuf;

    struct LaunchEnv(BTreeMap<String, String>);
    impl Env for LaunchEnv {
        fn get(&self, name: &str) -> Option<String> {
            self.0.get(name).cloned()
        }
    }

    let mut environment: BTreeMap<String, String> = std::env::vars().collect();
    let mut argv = vec!["arinsal".to_owned()];
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--root" | "-root" => {
                let Some(root) = args.get(index + 1) else {
                    eprintln!("arinsal: {} needs a directory", args[index]);
                    std::process::exit(2);
                };
                environment.insert("ERL_ROOTDIR".into(), root.clone());
                index += 2;
            }
            _ => {
                argv.push(args[index].clone());
                index += 1;
            }
        }
    }
    let launch = match parse(&argv, &LaunchEnv(environment)) {
        Ok(launch) => launch,
        Err(error) => {
            let (status, text) = error.exit_report();
            drop(std::io::stderr().write_all(text.as_bytes()));
            std::process::exit(status);
        }
    };
    // Port of erts/etc/common/erlexec.c:1170-1191 (print_qouted_cmd_exit, print_args_exit,
    // verbose), OTP-29.1.1.
    if let Some(text) = &launch.print_and_exit {
        drop(std::io::stdout().write_all(text.as_bytes()));
        std::process::exit(0);
    }
    if launch.verbose && !detached_child {
        let emulator = format!("{}/beam.smp", launch.bin_dir);
        println!(
            "Executing: {emulator} {emulator} {}\n",
            launch.emu_argv[1..].join(" ")
        );
    }
    // Port of erts/etc/common/erlexec.c:1131 (start_epmd_daemon), OTP-29.1.1: before the
    // emulator starts or detaches, so a detached child does not start epmd again.
    if let Some(epmd) = launch.epmd_daemon.as_deref().filter(|_| !detached_child) {
        start_epmd_daemon(epmd);
    }
    if launch.detached && !detached_child {
        // Port of erts/etc/common/erlexec.c:start_emulator, OTP-29.1.1.
        // Re-exec first so setsid runs in a fresh, non-process-leader process.
        let executable = std::env::current_exe().unwrap_or_else(|error| {
            eprintln!("arinsal: cannot locate executable for detached startup: {error}");
            std::process::exit(1);
        });
        let mut command = std::process::Command::new(executable);
        command
            .arg("--arinsal-detached-stage1")
            .args(argv.iter().skip(1))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        if let Err(error) = command.spawn() {
            eprintln!("arinsal: cannot start detached emulator: {error}");
            std::process::exit(1);
        }
        std::process::exit(0);
    }
    // -sname/-name are delivered to init. Distribution is started later by
    // kernel's erl_distribution, which calls net_kernel:start_link/1
    // (lib/kernel/src/net_kernel.erl:2689). A missing listen/1 is
    // `Protocol 'inet_tcp': not supported`. A dead epmd is
    // `Protocol 'inet_tcp': register/listen error:` plus `no_reg_reply_from_epmd`
    // (net_kernel.erl:2702). Failing here would reject names erl accepts.
    // erlexec exports PATH, then applies `-env` assignments (erlexec.c:553-618).
    // erlexec exports PATH, BINDIR, ROOTDIR, then applies `-env` (erlexec.c:553-618, 1541).
    let mut seeded = vec![
        ("PATH".to_owned(), launch.path.clone()),
        ("BINDIR".to_owned(), launch.bin_dir.clone()),
        ("ROOTDIR".to_owned(), launch.root_dir.clone()),
    ];
    seeded.extend(launch.set_env.iter().map(|(k, v)| (k.clone(), v.clone())));
    // erl_main.c: `erl_start(argc, argv)` on the main thread, which ends in
    // `erts_sys_main_thread` and never returns; the node ends through `erts_exit`. erlexec
    // execs the emulator, whose argv[0] is its own path.
    let mut emu_argv = launch.emu_argv;
    emu_argv[0] = std::env::current_exe()
        .unwrap_or_else(|_| PathBuf::from("arinsal"))
        .display()
        .to_string();
    arinsal_vm::boot::erl_main(emu_argv, &seeded)
}
