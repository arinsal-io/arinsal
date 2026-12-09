//! driver_monitor_process, driver_get_monitored_process and driver_demonitor_process from a
//! driver thread, which holds only the port data lock (io.c DRV_MONITOR_LOOKUP_PORT_LOCK_PDL).

use arinsal_difftest::ScratchDir;
use arinsal_difftest::child::CommandExt as _;
use std::path::Path;
use std::process::Command;

const EVAL: &str = r#"
ok = erl_ddll:load_driver(".", "monitor_pdl_drv"),
Port = open_port({spawn_driver, "monitor_pdl_drv"}, []),
Watched = spawn(fun() -> true = port_command(Port, <<"go">>), receive stop -> ok end end),
Calls = receive {Port, R} -> R after 10000 -> timeout end,
Monitors = erlang:port_info(Port, monitors) =:= {monitors, [{process, Watched}]},
exit(Watched, kill),
Fired = receive {Port, F} -> F after 10000 -> timeout end,
Left = fun L() ->
           case erlang:port_info(Port, monitors) of
               {monitors, []} -> ok;
               _ -> erlang:yield(), L()
           end
       end,
ok = Left(),
true = port_close(Port),
io:format("MONITOR_PDL ~w~n", [{Calls, Monitors, Fired}]),
halt().
"#;

fn run(program: &Path, dir: &Path) -> String {
    let child = arinsal_difftest::child::timeout()
        .args(["60"])
        .arg(program)
        .args(["-noshell", "-eval", EVAL])
        .current_dir(dir)
        .output_polled()
        .expect("start driver monitor probe");
    let stdout = String::from_utf8_lossy(&child.stdout);
    stdout
        .lines()
        .find(|line| line.starts_with("MONITOR_PDL"))
        .map(str::to_owned)
        .unwrap_or_else(|| {
            panic!(
                "{program:?} {:?}: {stdout}{}",
                child.status,
                String::from_utf8_lossy(&child.stderr)
            )
        })
}

fn compile_driver(dir: &Path) {
    let otp = arinsal_difftest::child::timeout()
        .args([
            "60",
            "erl",
            "-noshell",
            "-eval",
            "io:put_chars(code:root_dir()), halt().",
        ])
        .output_polled()
        .expect("locate OTP headers");
    assert!(otp.status.success());
    let root = String::from_utf8(otp.stdout).unwrap();
    let compiled = Command::new("cc")
        .args([
            "-shared",
            "-fPIC",
            #[cfg(target_os = "macos")]
            "-undefined",
            #[cfg(target_os = "macos")]
            "dynamic_lookup",
            "-I",
        ])
        .arg(Path::new(&root).join("usr/include"))
        .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/ports/fixtures/monitor_pdl_drv.c"))
        .arg("-o")
        .arg(dir.join("monitor_pdl_drv.so"))
        .status_polled()
        .expect("compile driver monitor probe driver");
    assert!(compiled.success());
}

#[test]
fn driver_thread_monitor_calls_under_the_port_data_lock_match_otp() {
    let dir = ScratchDir::new("arinsal-monitor-pdl");
    compile_driver(&dir);
    let expected = run(Path::new("erl"), &dir);
    assert_eq!(expected, "MONITOR_PDL {{0,1,0,1,1,0},true,{1,1}}");
    let arinsal = crate::common::arinsal_binary().expect("Arinsal CLI built for the gate");
    similar_asserts::assert_eq!(expected, run(&arinsal, &dir));
}
