//! How often a node wakes up that keeps much memory and does little, counted from outside and
//! compared with OTP 29.1.1 (docs/runtime/resident-memory.md).

use crate::common;
use arinsal_difftest::ScratchDir;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};

const MODULE: &str = "idle_wakeups";

/// A process keeps two of three binaries of 9 KB, so that a hole lies between any two pairs, and
/// nothing runs for six seconds: the pages of the holes go back. Then another process makes and
/// drops a binary ten times a second. A line marks the end of each part. The node ends with its
/// input.
const SOURCE: &str = r#"-module(idle_wakeups).
-export([run/2]).

run(Binaries, Ticks) ->
    Self = self(),
    Part = binary:copy(<<0>>, 1000),
    spawn_link(fun() ->
        Kept = keep([binary:copy(Part, 9) || _ <- lists:seq(1, Binaries)], 0),
        erlang:garbage_collect(),
        Self ! holes,
        receive stop -> Kept end
    end),
    receive holes -> ok end,
    mark(os:getpid()),
    timer:sleep(6000),
    mark("rest"),
    tick(Ticks, Part),
    mark("ticks"),
    _ = io:get_line(""),
    halt().

mark(Text) -> io:format("mark ~s~n", [Text]).

keep([_ | T], 2) -> keep(T, 0);
keep([B | T], I) -> [B | keep(T, I + 1)];
keep([], _) -> [].

tick(0, _) -> ok;
tick(N, Part) ->
    receive after 100 -> ok end,
    _ = binary:copy(Part, 20),
    erlang:garbage_collect(),
    tick(N - 1, Part).
"#;

struct Node(Child);

impl Drop for Node {
    fn drop(&mut self) {
        // The end of its input stops the node; `erl` may be a script around it.
        drop(self.0.stdin.take());
        self.0.wait().expect("the node ends");
    }
}

/// How often the threads of `pid` have gone to sleep.
fn sleeps(pid: &str) -> u64 {
    std::fs::read_dir(format!("/proc/{pid}/task"))
        .expect("threads of the node")
        .map(|task| {
            let status = task.expect("thread").path().join("status");
            let status = std::fs::read_to_string(status).expect("status of a thread");
            status
                .lines()
                .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
                .expect("context switches")
                .trim()
                .parse::<u64>()
                .expect("a number")
        })
        .sum()
}

/// The wake-ups of `program` while the pages of the holes go back, and during the ticks.
fn wakeups(program: &Path, dir: &Path, binaries: usize, ticks: usize) -> [u64; 2] {
    let mut node = Node(
        Command::new(program)
            .args(["+S", "1:1", "+MBlmbcs", "512", "-noshell", "-pa"])
            .arg(dir)
            .args(["-eval", &format!("{MODULE}:run({binaries}, {ticks})")])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start a node"),
    );
    let mut marks = BufReader::new(node.0.stdout.take().expect("output"))
        .lines()
        .map(|line| line.expect("a line"))
        .filter_map(|line| line.strip_prefix("mark ").map(str::to_owned));
    let pid = marks.next().expect("the holes are made");
    let holes = sleeps(&pid);
    marks.next().expect("the end of the rest");
    let rest = sleeps(&pid);
    marks.next().expect("the end of the ticks");
    [rest - holes, sleeps(&pid) - rest]
}

/// While a node does small work, a look at its free blocks takes one step, whatever memory the
/// node keeps: only the carriers that the work used are visited. When each look
/// walked over all carriers, the same run made 175 wake-ups, against 70 in OTP.
#[test]
fn small_work_beside_a_large_rest_causes_no_more_wakeups_than_in_otp() {
    const BINARIES: usize = 30_000;
    const TICKS: usize = 60;
    let Some(beam) = common::erl_beam(MODULE, SOURCE) else {
        eprintln!("skipped: erlc is not available");
        return;
    };
    let dir = ScratchDir::new("idle-wakeups");
    std::fs::write(dir.path().join(format!("{MODULE}.beam")), beam).expect("write beam");
    let cli = common::arinsal_binary()
        .expect("arinsal CLI not built; run `cargo build -p arinsal_erl_main`");
    let [_, otp] = wakeups(Path::new("erl"), dir.path(), BINARIES, TICKS);
    let [rest, own] = wakeups(&cli, dir.path(), BINARIES, TICKS);
    eprintln!("wake-ups while pages go back {rest}; during the ticks {own}, OTP {otp}");
    // A step gives back 70 holes at least. As many wake-ups again for the first look, which only
    // marks them, and for what comes once a second.
    let steps = BINARIES as u64 / 3 / 70;
    assert!(rest <= 2 * steps, "{rest} wake-ups for {steps} steps");
    // Ten ticks a second, and at most five wake-ups more than in OTP.
    assert!(
        own <= otp + TICKS as u64 / 2,
        "{own} wake-ups during {TICKS} ticks, {otp} in OTP"
    );
}
