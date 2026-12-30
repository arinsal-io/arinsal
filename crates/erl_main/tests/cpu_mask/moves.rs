//! A running node whose CPUs move, with topology, bind type, `update_cpu_info` and
//! `schedulers_online` changes in any order between the moves.
//!
//! When the cpuset has moved and nobody has called `update_cpu_info`, `erl` 29.1.1 cannot unbind
//! its schedulers. It keeps CPU ids they are not bound to, and stops the node when a new CPU
//! groups map lacks such an id. Arinsal must live. It agrees with `erl` until that point, and again
//! after an update that answers `changed`.
//!
//! The harness sends one operation at a time and waits for the state after it, so a node that
//! stops is seen at the operation that stopped it. Only a cpuset makes the kernel refuse a mask:
//! these cases run in a container of their own when Docker and the local test image exist. The
//! `taskset` variant runs everywhere.

use super::{granted, mask, masks};
use similar_asserts::assert_eq;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};

const IMAGE: &str = "arinsal-linux:otp29";

/// Reads an operation, performs it, lets every online scheduler pass its run queue check, and
/// answers `STEP|Answer|Online|Bindings|Masks of the scheduler threads|Mask of the main thread`.
const NODE: &str = r#"
Allowed = fun(Tid) ->
    {ok, Text} = file:read_file("/proc/self/task/" ++ Tid ++ "/status"),
    [Name | _] = binary:split(Text, <<"\n">>),
    [_, Rest] = binary:split(Text, <<"Cpus_allowed_list:\t">>),
    [List | _] = binary:split(Rest, <<"\n">>),
    {string:trim(lists:last(binary:split(Name, <<"\t">>))), List}
end,
Sync = fun() ->
    Parent = self(),
    Online = lists:seq(1, erlang:system_info(schedulers_online)),
    [spawn_opt(fun() -> erlang:yield(), Parent ! {synced, N} end, [{scheduler, N}])
     || N <- Online],
    [receive {synced, N} -> ok end || N <- Online]
end,
Do = fun(start) -> ok;
        (moved) -> ok;
        (update) -> erlang:system_info(update_cpu_info);
        ({eval, Text}) ->
            {ok, Tokens, _} = erl_scan:string(Text),
            {ok, Exprs} = erl_parse:parse_exprs(Tokens),
            {value, Value, _} = erl_eval:exprs(Exprs, [{'Allowed', Allowed}]),
            Value;
        ({Flag, Value}) -> try erlang:system_flag(Flag, Value) catch C:R -> {C, R} end
     end,
Loop = fun Loop() ->
    case io:read("") of
        {ok, Op} ->
            Result = Do(Op),
            Sync(),
            {ok, Tids} = file:list_dir("/proc/self/task"),
            Threads = maps:from_list([Allowed(T) || T <- Tids]),
            {_, Main} = Allowed(os:getpid()),
            Count = erlang:system_info(schedulers),
            Info = [{K, erlang:system_info(K)}
                    || K <- [scheduler_bind_type, logical_processors_available, cpu_topology,
                             {cpu_topology, detected}, {cpu_topology, defined},
                             reader_groups_map, decentralized_counter_groups_map]],
            io:format("STEP|~0tp|~w|~ts|~ts|~ts~n",
                      [{Result, Info}, erlang:system_info(schedulers_online),
                       lists:join(" ", [io_lib:format("~w", [B])
                                        || B <- tuple_to_list(erlang:system_info(scheduler_bindings))]),
                       lists:join(" ", [maps:get(iolist_to_binary(["erts_sched_", integer_to_list(N)]),
                                                 Threads) || N <- lists:seq(1, Count)]),
                       Main]),
            Loop();
        _ -> halt()
    end
end,
Loop().
"#;

/// The state a node reports after an operation.
#[derive(Clone, Debug, PartialEq)]
struct Step {
    answer: String,
    online: usize,
    bindings: Vec<String>,
    masks: Vec<String>,
    main: String,
}

#[derive(Clone, Debug)]
enum Op {
    /// The CPUs of the node become this list.
    Move(String),
    Update,
    /// `erlang:system_flag(Flag, Value)`.
    Flag(&'static str, String),
    /// Expressions the node evaluates, with `Allowed/1` of `NODE` bound.
    Eval(String),
}

/// How a node starts.
#[derive(Clone, Copy, Debug, Default)]
struct Start<'a> {
    /// The CPUs of the container, or of `taskset`.
    cpus: &'a str,
    /// Only these CPUs of the container, by `taskset` in it.
    within: Option<&'a str>,
    flags: &'a str,
    /// Options of `docker run`.
    docker: &'a [&'a str],
}

/// How the CPUs of a running node are changed.
#[derive(Clone, Copy, PartialEq)]
enum Mover {
    /// `docker update --cpuset-cpus`: as an orchestrator does it.
    Cpuset,
    /// `taskset -ap`.
    Taskset,
}

struct Node {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    mover: Mover,
    container: String,
}

impl Node {
    fn start(mover: Mover, emulator: &Command, start: Start) -> Self {
        let Start {
            cpus,
            within,
            flags,
            docker,
        } = start;
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!(
            "arinsal-cpu-mask-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let mut envs: Vec<(String, String)> = emulator
            .get_envs()
            .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v?.to_str()?.to_owned())))
            .collect();
        for (key, value) in [
            ("ERL_AFLAGS", ""),
            ("ERL_FLAGS", ""),
            ("ERL_ZFLAGS", ""),
            ("ERL_CRASH_DUMP", "/dev/null"),
            ("HOME", "/tmp"),
        ] {
            envs.push((key.into(), value.into()));
        }
        let program = std::path::Path::new(emulator.get_program());
        let mut command = match mover {
            Mover::Cpuset => {
                let root = arinsal_difftest::reference::otp_root().expect("OTP root");
                let bin = program.parent().expect("emulator directory");
                let mut command = Command::new("docker");
                command.args(["run", "-i", "--rm", "--pull", "never", "--network", "none"]);
                command.args(["--ulimit", "core=0", "--name", &name, "--cpuset-cpus", cpus]);
                command.arg("--user").arg(format!(
                    "{}:{}",
                    rustix::process::getuid().as_raw(),
                    rustix::process::getgid().as_raw()
                ));
                let mut mounts = vec![std::path::Path::new("/usr"), root.as_path()];
                if !bin.starts_with(&root) {
                    mounts.push(bin);
                }
                for path in mounts {
                    command
                        .arg("-v")
                        .arg(format!("{0}:{0}:ro", path.to_str().expect("UTF-8 path")));
                }
                for (key, value) in &envs {
                    command.arg("-e").arg(format!("{key}={value}"));
                }
                // Only for a hung node whose test was killed: a container is no child of the test.
                command.args(docker).args([IMAGE, "timeout", "3600"]);
                if let Some(within) = within {
                    command.args(["taskset", "-c", within]);
                }
                command
            }
            Mover::Taskset => {
                let mut command = Command::new("taskset");
                command.args(["-c", cpus, "prlimit", "--core=0"]);
                command.envs(envs);
                command
            }
        };
        let mut child = command
            .arg(program)
            .args(emulator.get_args())
            .args(flags.split_whitespace())
            .args(["-noshell", "-kernel", "logger_level", "critical"])
            .args(["-eval", NODE])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start node");
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().expect("piped output"));
        Self {
            child,
            input,
            output,
            mover,
            container: name,
        }
    }

    /// The state after `request`, or `None` when the node stopped.
    fn step(&mut self, request: &str) -> Option<Step> {
        let input = self.input.as_mut().expect("open input");
        writeln!(input, "{request}.").ok()?;
        let mut line = String::new();
        loop {
            line.clear();
            if self.output.read_line(&mut line).ok()? == 0 {
                return None;
            }
            let Some(step) = line.trim_end().strip_prefix("STEP|") else {
                continue;
            };
            let mut fields = step.rsplitn(5, '|');
            let mut field = || fields.next().expect("field").to_owned();
            let words = |text: String| text.split(' ').map(str::to_owned).collect();
            let main = field();
            let masks = words(field());
            let bindings = words(field());
            let online = field().parse().expect("schedulers online");
            return Some(Step {
                answer: field(),
                online,
                bindings,
                masks,
                main,
            });
        }
    }

    /// Gives the running node the CPUs `cpus`. The kernel has moved every thread on return.
    fn set_cpus(&self, cpus: &str) {
        let output = match self.mover {
            Mover::Cpuset => Command::new("docker")
                .args(["update", "--cpuset-cpus", cpus, &self.container])
                .output(),
            // `taskset` and `prlimit` have become the node.
            Mover::Taskset => Command::new("taskset")
                .args(["-apc", cpus, &self.child.id().to_string()])
                .output(),
        }
        .expect("change the CPUs of the node");
        assert!(output.status.success(), "{output:?}");
    }

    fn perform(&mut self, op: &Op) -> Option<Step> {
        match op {
            Op::Move(cpus) => {
                self.set_cpus(cpus);
                self.step("moved")
            }
            Op::Update => self.step("update"),
            Op::Flag(flag, value) => self.step(&format!("{{{flag}, {value}}}")),
            Op::Eval(text) => self.step(&format!("{{eval, {text:?}}}")),
        }
    }

    /// Closes the input, on which the node halts, and gives its exit status.
    fn finish(mut self) -> Option<i32> {
        drop(self.input.take());
        self.child.wait().expect("wait for node").code()
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        // The node halts at the end of its input; a container of a failed test is removed.
        drop(self.input.take());
        if std::thread::panicking() {
            if self.mover == Mover::Cpuset {
                drop(
                    Command::new("docker")
                        .args(["rm", "-f", &self.container])
                        .output(),
                );
            }
            drop(self.child.kill());
        }
        drop(self.child.wait());
    }
}

fn emulators() -> Option<(Command, Command)> {
    let erl = arinsal_difftest::reference::erl()?;
    let root = arinsal_difftest::reference::otp_root().expect("OTP root");
    let mut arinsal = Command::new(env!("CARGO_BIN_EXE_arinsal"));
    arinsal.env("ERL_ROOTDIR", root);
    Some((erl, arinsal))
}

fn docker_image() -> bool {
    Command::new("docker")
        .args(["image", "inspect", IMAGE])
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Whether `erl` names a CPU for a scheduler whose thread, by the kernel, is not bound to it,
/// where Arinsal says `unbound`. Everything else in the two states must be equal.
fn erl_keeps_an_untrue_id(ours: &Step, erl: &Step) -> bool {
    let mut found = false;
    for ix in 0..erl.bindings.len() {
        let (our, their) = (&ours.bindings[ix], &erl.bindings[ix]);
        if our != their {
            if our != "unbound" || *their == erl.masks[ix] {
                return false;
            }
            found = true;
        } else if ours.masks[ix] != erl.masks[ix] {
            return false;
        }
    }
    found && ours.answer == erl.answer && ours.online == erl.online && ours.main == erl.main
}

/// What holds after `op` whether `erl` lives or not. `known` is the mask of the process at the
/// last update.
fn assert_true_state(op: &Op, step: &Step, known: &str, context: &str) {
    if matches!(op, Op::Update) {
        let changed = step.answer.starts_with("{changed,");
        assert_eq!(
            changed,
            step.main != known,
            "the update reports a move {context}"
        );
    }
    for (ix, binding) in step.bindings.iter().enumerate().skip(step.online) {
        assert_eq!(
            binding,
            "unbound",
            "suspended scheduler {} {context}",
            ix + 1
        );
    }
    for ix in 0..step.online {
        let (binding, mask) = (&step.bindings[ix], &step.masks[ix]);
        match op {
            Op::Update if binding == "unbound" => {
                assert_eq!(mask, &step.main, "scheduler {} {context}", ix + 1);
            }
            Op::Update => assert_eq!(mask, binding, "scheduler {} {context}", ix + 1),
            Op::Flag("scheduler_bind_type", kind) if kind == "unbound" => {
                assert_eq!(binding, "unbound", "scheduler {} {context}", ix + 1);
            }
            _ => {}
        }
    }
}

/// Runs `ops` on both runtimes. Arinsal must live to the end. The states are equal until `erl`
/// stops or keeps an untrue CPU id, and again once an update has rebound the schedulers of `erl`.
/// Returns the operation at which `erl` stopped, and the states of Arinsal.
fn compare(mover: Mover, start: Start, ops: &[Op]) -> (Option<usize>, Vec<Step>) {
    let (erl, arinsal) = emulators().expect("checked by the caller");
    let mut erl = Some(Node::start(mover, &erl, start));
    let mut ours = Node::start(mover, &arinsal, start);
    let mut stopped = None;
    let mut apart = false;
    let first = ours.step("start").expect("the node starts");
    let theirs = erl.as_mut().unwrap().step("start").expect("erl starts");
    assert_eq!(first, theirs, "{start:?}");
    let mut known = first.main;
    let mut steps = Vec::new();
    for (ix, op) in ops.iter().enumerate() {
        let context = format!("{start:?}, after {:#?}", &ops[..=ix]);
        let Some(step) = ours.perform(op) else {
            panic!("the node stopped: {context}");
        };
        if mover == Mover::Cpuset {
            assert_true_state(op, &step, &known, &context);
        }
        if matches!(op, Op::Update) {
            known.clone_from(&step.main);
        }
        steps.push(step.clone());
        let Some(reference) = &mut erl else { continue };
        match reference.perform(op) {
            None => {
                stopped = Some(ix);
                erl = None;
            }
            Some(theirs) => {
                // The update does not reach the suspended schedulers of `erl`: they keep their ids.
                let kept = theirs.bindings[theirs.online..]
                    .iter()
                    .any(|id| id != "unbound");
                if matches!(op, Op::Update) && theirs.answer.starts_with("{changed,") && !kept {
                    apart = false;
                } else if mover == Mover::Cpuset && erl_keeps_an_untrue_id(&step, &theirs) {
                    apart = true;
                }
                if !apart {
                    assert_eq!(step, theirs, "{context}");
                }
            }
        }
    }
    assert_eq!(ours.finish(), Some(0), "{start:?}, {ops:#?}");
    (stopped, steps)
}

/// xorshift64: the same sequences in every run.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) as usize % limit
    }

    fn pick<'a, T>(&mut self, from: &'a [T]) -> &'a T {
        &from[self.below(from.len())]
    }
}

/// `[{processor, [{core, {logical, C}}, ...]}]`.
fn topology(cpus: &[usize]) -> String {
    let cores: Vec<String> = cpus
        .iter()
        .map(|cpu| format!("{{core, {{logical, {cpu}}}}}"))
        .collect();
    format!("[{{processor, [{}]}}]", cores.join(", "))
}

fn random_ops(random: &mut Random, granted: &[usize], count: usize) -> Vec<Op> {
    const TYPES: [&str; 9] = [
        "default_bind",
        "spread",
        "processor_spread",
        "thread_spread",
        "thread_no_node_processor_spread",
        "no_node_processor_spread",
        "no_node_thread_spread",
        "no_spread",
        "unbound",
    ];
    let half = granted.len() / 2;
    let mut lists = masks(granted);
    lists.extend(granted.iter().map(usize::to_string));
    (0..count)
        .map(|_| match random.below(9) {
            0..=2 => Op::Move(random.pick(&lists).clone()),
            3 => Op::Update,
            4 => Op::Flag("cpu_topology", "undefined".into()),
            5 => {
                let cpus: &[usize] = match random.below(4) {
                    0 => granted,
                    1 => &granted[..half],
                    2 => &granted[half..],
                    _ => &[1000, 1001],
                };
                Op::Flag("cpu_topology", topology(cpus))
            }
            6 | 7 => Op::Flag("scheduler_bind_type", (*random.pick(&TYPES)).into()),
            _ => Op::Flag("schedulers_online", (random.below(4) + 1).to_string()),
        })
        .collect()
}

/// Random orders from fixed seeds. Returns in how many of them `erl` stopped.
fn random_orders(mover: Mover, sequences: u64, length: usize) -> usize {
    let mut stopped = 0;
    let mut seed = 1;
    while seed <= sequences {
        let granted = granted();
        let mut random = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let flags = *random.pick(&[
            "+S 4:4 +sbt db",
            "+S 4:4 +sbt ts",
            "+S 4:2 +sbt ns",
            "+S 4:4",
        ]);
        let ops = random_ops(&mut random, &granted, length);
        // Every other container starts with the CPUs of the first half only.
        let within = mask(&granted[..granted.len().div_ceil(2)]);
        let start = Start {
            cpus: &mask(&granted),
            within: (mover == Mover::Cpuset && seed % 2 == 0).then_some(&within),
            flags,
            ..Start::default()
        };
        let run = || compare(mover, start, &ops);
        // A cpuset around the test process that changes meanwhile gives the two nodes different
        // CPUs; that is no comparison. A container has a cpuset of its own.
        let result = if mover == Mover::Cpuset {
            run()
        } else {
            match std::panic::catch_unwind(run) {
                _ if super::granted() != granted => continue,
                Ok(result) => result,
                Err(failure) => std::panic::resume_unwind(failure),
            }
        };
        stopped += usize::from(result.0.is_some());
        seed += 1;
    }
    stopped
}

/// Two schedulers bound to the first two of `cpus`.
fn bound_to(cpus: &str) -> Start<'_> {
    Start {
        cpus,
        flags: "+S 2:2 +sbt db",
        ..Start::default()
    }
}

/// The two halves of the granted CPUs, or `None` with the reason printed when a cpuset cannot be
/// moved here.
fn cpuset_halves() -> Option<(Vec<usize>, Vec<usize>)> {
    if emulators().is_none() || !docker_image() {
        eprintln!("erl or the Docker image {IMAGE} unavailable; skipping the moved cpuset");
        return None;
    }
    let mut old = granted();
    if old.len() < 4 {
        eprintln!("fewer than 4 CPUs; skipping the moved cpuset");
        return None;
    }
    let new = old.split_off(old.len() / 2);
    Some((old, new))
}

/// The cpuset of a node with bound schedulers moves, and `system_flag(cpu_topology, _)` comes
/// without `update_cpu_info`. `erl` stops with "Logical cpu id %d not found", or divides by zero
/// when the topology disappears. The schedulers must be unbound instead, and bound to the new
/// CPUs after the update.
#[test]
fn cpu_mask_topology_change_after_the_cpuset_moved() {
    let Some((old, new)) = cpuset_halves() else {
        return;
    };
    let (old, new) = (old.as_slice(), new.as_slice());
    let set = |value: String| Op::Flag("cpu_topology", value);
    let ops = [
        Op::Move(mask(new)),
        set(topology(&[old[1]])),
        Op::Update,
        set("undefined".into()),
        Op::Move(mask(old)),
        Op::Update,
    ];
    // The CPUs of the two schedulers, `None` for unbound.
    let bound = |step: &Step| -> Vec<Option<usize>> {
        step.bindings.iter().map(|id| id.parse().ok()).collect()
    };
    let all_on = |step: &Step, cpus: &[usize]| {
        bound(step)
            .iter()
            .all(|id| id.is_some_and(|cpu| cpus.contains(&cpu)))
    };
    let start = mask(old);
    let (stopped, steps) = compare(Mover::Cpuset, bound_to(&start), &ops);
    assert_eq!(stopped, Some(1), "erl stops at the change of the topology");
    assert_eq!(bound(&steps[1]), [None, None]);
    assert_eq!(bound(&steps[2]), [None, None], "no CPU of the topology");
    assert!(all_on(&steps[3], new), "{:?}", steps[3]);
    assert!(all_on(&steps[5], old), "{:?}", steps[5]);

    // Without /sys there is no detected topology, and `undefined` leaves none.
    let user = format!("+S 2:2 +sct L{},{}c0-1 +sbt db", old[0], old[1]);
    let no_sys = [
        "--tmpfs",
        "/sys/devices/system/cpu",
        "--tmpfs",
        "/sys/devices/system/node",
    ];
    let ops = [
        Op::Move(mask(new)),
        set("undefined".into()),
        Op::Update,
        set(topology(new)),
    ];
    let (stopped, steps) = compare(
        Mover::Cpuset,
        Start {
            cpus: &start,
            flags: &user,
            docker: &no_sys,
            ..Start::default()
        },
        &ops,
    );
    assert_eq!(stopped, Some(1), "erl divides by zero");
    assert_eq!(bound(&steps[2]), [None, None], "no topology");
    assert!(all_on(&steps[3], new), "{:?}", steps[3]);
}

/// The other two places that unbind after the cpuset moved. A scheduler that suspends loses its
/// CPU id, which `erl` keeps. A scheduler that has no CPU stays as it is, as in `erl`: the refused
/// mask does no harm, and its thread keeps the mask it had.
#[test]
fn cpu_mask_suspended_and_unbound_schedulers_after_the_cpuset_moved() {
    let Some((old, new)) = cpuset_halves() else {
        return;
    };
    let (old, new) = (old.as_slice(), new.as_slice());
    let start = mask(old);
    let online = |count: &str| Op::Flag("schedulers_online", count.into());
    let ops = [
        Op::Move(mask(new)),
        online("1"),
        Op::Flag("cpu_topology", topology(new)),
        online("2"),
        Op::Update,
    ];
    let (_, steps) = compare(Mover::Cpuset, bound_to(&start), &ops);
    assert_eq!(steps[1].bindings[1], "unbound", "the suspended scheduler");
    assert_eq!(steps[3].bindings, ["unbound", "unbound"]);
    assert!(!steps[4].bindings.contains(&"unbound".to_owned()));

    let unbound = || Op::Flag("scheduler_bind_type", "unbound".into());
    let ops = [
        unbound(),
        Op::Move(mask(new)),
        unbound(),
        Op::Move(mask(&[old, new].concat())),
    ];
    let (stopped, steps) = compare(
        Mover::Cpuset,
        Start {
            cpus: &start,
            flags: "+S 2:2",
            ..Start::default()
        },
        &ops,
    );
    assert_eq!(stopped, None);
    assert_ne!(
        steps[3].masks[0], steps[3].main,
        "the refused mask changed nothing"
    );
}

/// The cpuset moves away and comes back, and a scheduler was unbound in between. The update answers
/// `unchanged`, as in `erl`, and binds that scheduler again.
#[test]
fn cpu_mask_schedulers_are_bound_again_after_the_cpuset_came_back() {
    let Some((old, new)) = cpuset_halves() else {
        return;
    };
    let online = |count: &str| Op::Flag("schedulers_online", count.into());
    let ops = [
        Op::Move(mask(&new)),
        online("1"),
        online("2"),
        Op::Move(mask(&old)),
        Op::Update,
    ];
    let start = mask(&old);
    let (stopped, steps) = compare(Mover::Cpuset, bound_to(&start), &ops);
    assert_eq!(stopped, None);
    assert_eq!(steps[2].bindings[1], "unbound");
    assert!(steps[4].answer.starts_with("{unchanged,"), "{:?}", steps[4]);
    assert!(!steps[4].bindings.contains(&"unbound".to_owned()));
    assert_eq!(steps[4].masks, steps[4].bindings);
}

/// `taskset` kept some CPUs of the container from the node. The cpuset moves to CPUs without one of
/// the node's, the schedulers are unbound, and the cpuset comes back, then grows: no scheduler runs
/// on a CPU that was kept from the process.
#[test]
fn cpu_mask_unbound_schedulers_stay_off_excluded_cpus() {
    let Some((old, new)) = cpuset_halves() else {
        return;
    };
    let start = mask(&old);
    let within = mask(&old[..1]);
    let start = Start {
        within: Some(&within),
        ..bound_to(&start)
    };
    let ops = [
        Op::Move(mask(&new)),
        Op::Flag("scheduler_bind_type", "unbound".into()),
        Op::Move(mask(&old)),
        Op::Move(mask(&[old.as_slice(), new.as_slice()].concat())),
        Op::Update,
    ];
    let (stopped, steps) = compare(Mover::Cpuset, start, &ops);
    assert_eq!(stopped, None);
    for ix in [1, 2, 4] {
        let step = &steps[ix];
        assert_eq!(step.bindings, ["unbound", "unbound"]);
        assert_eq!(step.masks, [step.main.as_str(); 2], "after {:?}", ops[ix]);
    }
}

/// A directory that is removed with its files.
struct TempDir(std::path::PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

/// A bound scheduler creates a thread, which takes over the binding and must lose it, before the
/// cpuset moves and after. The second thread shows its set when the cpuset has come back: in `erl`
/// it is then bound to the CPU of its creator.
#[test]
fn cpu_mask_threads_of_a_bound_scheduler_are_unbound_after_the_cpuset_moved() {
    let Some((old, new)) = cpuset_halves() else {
        return;
    };
    let dir = TempDir(
        std::path::Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("cpu_mask_nif_{}", std::process::id())),
    );
    std::fs::create_dir_all(&dir.0).expect("create the directory of the NIF");
    let library = dir.0.join("thread_nif");
    let status = Command::new("cc")
        .args(["-shared", "-fPIC", "-I"])
        .arg(
            arinsal_difftest::reference::otp_root()
                .expect("OTP root")
                .join("usr/include"),
        )
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/cpu_mask/thread_nif.c"
        ))
        .arg("-o")
        .arg(library.with_extension("so"))
        .status()
        .expect("run cc");
    assert!(status.success(), "compile the NIF");

    let load = format!(
        r#"Form = fun(Text) ->
               {{ok, Tokens, _}} = erl_scan:string(Text),
               {{ok, Form}} = erl_parse:parse_form(Tokens),
               Form
           end,
           {{ok, Module, Code}} = compile:forms([Form(Text) || Text <- [
               "-module(cpu_mask_nif).", "-export([load/1, start/0]).", "-nifs([start/0]).",
               "load(Path) -> erlang:load_nif(Path, 0).",
               "start() -> erlang:nif_error(not_loaded)."]]),
           {{module, Module}} = code:load_binary(Module, "nofile", Code),
           ok = Module:load("{}")."#,
        library.display()
    );
    // `put` keeps the thread for `masks`; the new thread belongs to scheduler 1, which is bound.
    let thread = |name: &str| {
        Op::Eval(format!(
            "Self = self(),
             spawn_opt(fun() -> Self ! {{thread, cpu_mask_nif:start()}} end, [{{scheduler, 1}}]),
             receive {{thread, Tid}} -> put({name}, integer_to_list(Tid)), ok end."
        ))
    };
    let masks = "[iolist_to_binary(element(2, Allowed(get(Name)))) || Name <- [first, second]].";
    let volume = format!("{0}:{0}:ro", dir.0.display());
    let cpus = mask(&old);
    let start = Start {
        docker: &["-v", &volume],
        ..bound_to(&cpus)
    };
    let ops = [
        Op::Eval(load),
        thread("first"),
        Op::Move(mask(&new)),
        thread("second"),
        Op::Move(mask(&old)),
        Op::Eval(masks.into()),
    ];
    let (erl, arinsal) = emulators().expect("checked by cpuset_halves");
    for (name, emulator) in [("erl", erl), ("arinsal", arinsal)] {
        let mut node = Node::start(Mover::Cpuset, &emulator, start);
        node.step("start").expect("the node starts");
        let steps: Vec<Step> = ops
            .iter()
            .map(|op| {
                node.perform(op)
                    .unwrap_or_else(|| panic!("{name} stopped at {op:?}"))
            })
            .collect();
        for step in &steps[..4] {
            assert!(step.answer.starts_with("{ok,"), "{name}: {step:?}");
            assert!(step.bindings[0] != "unbound", "{name}: {step:?}");
        }
        let last = &steps[5];
        let both = format!(r#"{{[<<"{0}">>,<<"{0}">>],"#, last.main);
        let first = format!(r#"{{[<<"{}">>,"#, last.main);
        let expected = if name == "erl" { first } else { both };
        assert!(
            last.answer.starts_with(&expected),
            "{name}, process on {}: {}",
            last.main,
            last.answer
        );
        assert_eq!(node.finish(), Some(0), "{name}");
    }
}

/// Random orders of the operations while a cpuset moves.
#[test]
fn cpu_mask_random_orders_with_a_moving_cpuset() {
    if emulators().is_none() || !docker_image() {
        eprintln!("erl or the Docker image {IMAGE} unavailable; skipping random cpuset moves");
        return;
    }
    let stopped = random_orders(Mover::Cpuset, 12, 25);
    // With 4 CPUs or more the orders reach the fault of `erl`.
    assert!(stopped > 0 || granted().len() < 4, "no order stopped erl");
}

/// Random orders of the operations while `taskset` changes the mask of all threads.
#[test]
fn cpu_mask_random_orders_with_taskset() {
    if emulators().is_none() {
        eprintln!("erl unavailable; skipping random mask changes");
        return;
    }
    assert_eq!(random_orders(Mover::Taskset, 8, 25), 0, "erl stopped");
}
