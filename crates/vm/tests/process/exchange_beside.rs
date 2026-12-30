//! What must go on as usual while two schedulers exchange messages (`poll_spin.rs`;
//! fixtures/exchange_beside.erl, fixtures/exchange_random.erl), against `erl`. `+S 2:2`, so that one
//! of the two holds the scheduler pollset at each wait. Nothing here is measured: a wake-up that
//! gets lost ends as a node that hangs, which `eval_once` kills after its time limit.

use arinsal_difftest::child::CommandExt as _;
use arinsal_etf::OwnedTerm::{self, Atom, Tuple};
use similar_asserts::assert_eq;
use std::path::{Path, PathBuf};

const FLAGS: [&str; 2] = ["+S", "2:2"];

/// The compiled fixtures in a directory of the test.
pub(crate) struct Fixtures(pub(crate) PathBuf);

impl Fixtures {
    pub(crate) fn new(name: &str) -> Self {
        let vm = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let sources = vm.join("tests/fixtures");
        let dir = vm.join(format!("../../tmp/{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create fixture directory");
        let otp = arinsal_difftest::reference::otp_root().expect("erl reference installation");
        for (path, nif) in [
            ("exchange_beside", false),
            ("exchange_random", false),
            ("exchange_sleep", false),
            ("exchange_nif", true),
            ("nif_select/nif_select_probe", true),
        ] {
            let source = sources.join(path);
            let compiled = arinsal_difftest::child::timeout()
                .args(["60", "erlc", "-o"])
                .arg(&dir)
                .arg(source.with_extension("erl"))
                .status_polled()
                .expect("run erlc");
            assert!(compiled.success(), "compile {path}.erl");
            if nif {
                let compiled = arinsal_difftest::child::timeout()
                    .args(["60", "cc", "-shared", "-fPIC", "-I"])
                    .arg(otp.join("usr/include"))
                    .arg(source.with_extension("c"))
                    .arg("-o")
                    .arg(
                        dir.join(source.file_name().expect("name"))
                            .with_extension("so"),
                    )
                    .status_polled()
                    .expect("run the C compiler");
                assert!(compiled.success(), "compile {path}.c");
            }
        }
        Self(dir)
    }

    /// The builds of the runtime to test: the one of the test run, with its assertions, and the
    /// optimized one. Only the latter spins in the pollset (`poll_spin.rs`): unoptimized code
    /// takes longer than 4 us from one message to the next.
    fn builds() -> [(&'static str, PathBuf); 2] {
        let tested = crate::common::arinsal_binary().expect("build arinsal first");
        [("tested", tested), ("release", Self::release())]
    }

    /// `target/release/arinsal`.
    pub(crate) fn release() -> PathBuf {
        let release = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/arinsal");
        assert!(release.is_file(), "build target/release/arinsal first");
        release
    }

    /// Each call returns on Arinsal what it returns on `erl`, which is not a failure.
    fn same(&self, calls: &[&str]) {
        for call in calls {
            let expected = crate::common::eval_once(Path::new("erl"), &FLAGS, &self.0, call)
                .unwrap_or_else(|| panic!("erl failed or hung: {call}"));
            let failed = matches!(&expected, Tuple(t) if t.first() == Some(&Atom("failed".into())));
            assert!(!failed, "erl: {call}: {expected:?}");
            for (name, build) in Self::builds() {
                let actual = crate::common::eval_once(&build, &FLAGS, &self.0, call)
                    .unwrap_or_else(|| panic!("arinsal ({name}) failed or hung: {call}"));
                assert_eq!(actual, expected, "{name}: {call}");
            }
        }
    }

    /// The exit status of a node that ends itself with `expr` during an exchange, called by a
    /// third process (`started`) or by one of the two (`by_partner`).
    fn ended(&self, program: &Path, by: &str, expr: &str, dump: &Path) -> Option<i32> {
        let limit = (60 * arinsal_difftest::timeout_scale()).to_string();
        arinsal_difftest::child::timeout()
            .args(["-s", "KILL", &limit])
            .arg(program)
            .args(FLAGS)
            .args(["-noshell", "-noinput", "-pa"])
            .arg(&self.0)
            .args([
                "-eval",
                &format!("exchange_beside:{by}(fun() -> {expr} end)."),
            ])
            .env("ERL_CRASH_DUMP", dump)
            .output_polled()
            .expect("run a node")
            .status
            .code()
    }
}

impl Drop for Fixtures {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

#[test]
fn sockets_are_read_beside_an_exchange() {
    Fixtures::new("exchange-sockets").same(&[
        "exchange_beside:io(steady, 300)",
        "exchange_beside:io(burst, 300)",
    ]);
}

#[test]
fn enif_select_answers_beside_an_exchange() {
    Fixtures::new("exchange-select").same(&[
        "exchange_beside:nif_read(steady, 300)",
        "exchange_beside:nif_read(burst, 3000)",
        "exchange_beside:nif_write(steady, 20)",
        "exchange_beside:nif_write(burst, 20)",
    ]);
}

/// A look that found I/O is the last one of its wait (planted: the scheduler blocks in the
/// pollset after such a look, and the descriptor leaves the pollset of the schedulers).
#[test]
fn a_descriptor_that_a_look_reported_is_not_polled_again() {
    Fixtures::new("exchange-ready").same(&["exchange_beside:nif_ready(200)"]);
}

/// A wait that is spun for begins with a look at the pollset (planted: the spin looks only
/// where it yields, which an answer in time never lets it reach, and an event waits for
/// hundreds of round trips).
#[test]
fn schedulers_that_exchange_messages_look_at_the_pollset() {
    Fixtures::new("exchange-seen").same(&["exchange_beside:nif_seen(60)"]);
}

#[test]
fn a_port_program_answers_beside_an_exchange() {
    Fixtures::new("exchange-port").same(&[
        "exchange_beside:port(steady, 300)",
        "exchange_beside:port(burst, 300)",
    ]);
}

#[test]
fn timers_fire_beside_an_exchange() {
    Fixtures::new("exchange-timers").same(&[
        "exchange_beside:timers(steady, 50)",
        "exchange_beside:timers(burst, 150)",
        "exchange_beside:cancelled(steady, 50)",
        "exchange_beside:cancelled(burst, 50)",
    ]);
}

#[test]
fn signals_arrive_in_order_beside_an_exchange() {
    Fixtures::new("exchange-signals").same(&[
        "exchange_beside:signals(steady, 300)",
        "exchange_beside:signals(burst, 300)",
        "exchange_beside:dirty(steady, 100)",
        "exchange_beside:dirty(burst, 100)",
    ]);
}

/// Code loading and purging wait for all schedulers, and so does a block.
#[test]
fn nothing_that_waits_for_all_schedulers_stalls_beside_an_exchange() {
    Fixtures::new("exchange-stalls").same(&[
        "exchange_beside:code(20)",
        "exchange_beside:blocked(100)",
        "exchange_beside:online(50)",
    ]);
}

#[test]
fn processes_that_exchange_messages_are_moved_and_suspended() {
    Fixtures::new("exchange-moved").same(&[
        "exchange_beside:moved(200)",
        "exchange_beside:suspended(20)",
    ]);
}

#[test]
fn a_node_ends_during_an_exchange() {
    let fixtures = Fixtures::new("exchange-ends");
    let erl = ("erl", PathBuf::from("erl"));
    for (name, program) in [erl].into_iter().chain(Fixtures::builds()) {
        let program = program.as_path();
        for by in ["started", "by_partner"] {
            let dump = fixtures.0.join(format!("{name}.{by}.dump"));
            assert_eq!(
                fixtures.ended(program, by, "init:stop(7)", &dump),
                Some(7),
                "{name}, {by}: init:stop"
            );
            assert!(!dump.exists(), "{name}, {by}: init:stop wrote a crash dump");
            // The signal handler of the node writes the dump of the second one.
            let signal = "os:cmd(\"kill -USR1 \" ++ os:getpid()), receive after infinity -> ok end";
            for (expr, slogan) in [
                ("erlang:halt(\"beside\")", "beside"),
                (signal, "Received SIGUSR1"),
            ] {
                assert_eq!(
                    fixtures.ended(program, by, expr, &dump),
                    Some(1),
                    "{name}, {by}: {slogan}"
                );
                let written = std::fs::read(&dump).expect("crash dump");
                let written = String::from_utf8_lossy(&written);
                assert!(
                    written.contains(&format!("\nSlogan: {slogan}\n")),
                    "{name}, {by}: slogan {slogan}"
                );
                assert!(
                    written.contains("\n=scheduler:2\n"),
                    "{name}, {by}: the other scheduler"
                );
                assert!(
                    written.ends_with("=end\n"),
                    "{name}, {by}: the dump is cut off"
                );
                std::fs::remove_file(&dump).expect("remove the dump");
            }
        }
    }
}

/// Everything at once, planned from a seed: `erl`, Arinsal and the model of the fixture agree.
/// `exchange_random:long(Seed, Seconds)` is the same for a long run by hand.
#[test]
fn random_work_beside_exchanges_ends_as_planned() {
    let fixtures = Fixtures::new("exchange-random");
    let call = "[exchange_random:check(Seed, 60) || Seed <- lists:seq(1, 8)]";
    fixtures.same(&[call]);
    let OwnedTerm::List {
        elems: ref checks, ..
    } = crate::common::peer_eval_dir(&FLAGS, &fixtures.0, call)
    else {
        panic!("not a list");
    };
    let agrees = |check: &OwnedTerm| matches!(check, Tuple(t) if t[0] == Atom("true".into()));
    assert!(checks.iter().all(agrees), "against the model: {checks:?}");
}
