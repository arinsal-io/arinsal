//! CPU counts, topology and scheduler binding of a node that may use only some CPUs, against
//! `erl`: the masks a container or `taskset` gives, and a mask that changes while the node runs.
//!
//! The masks are built from the CPUs the kernel grants at that moment, so the tests hold under
//! any affinity mask or cpuset of the test process. Both runtimes always get the same mask.
// Port of erts/emulator/beam/erl_cpu_topology.c and erts/lib_src/common/erl_misc_utils.c,
// OTP-29.1.1.
#![cfg(target_os = "linux")]

mod moves;

use similar_asserts::assert_eq;
use std::collections::BTreeMap;
use std::process::Command;

/// A logical id no machine has as an available CPU: a topology of such CPUs never meets the mask.
const ABSENT: &str = "+sct L1000-1001c0-1";

/// Binding state after every online scheduler has passed its run queue check: the bind type,
/// the reported bindings and the kernel's mask of each scheduler thread, the main thread and an
/// auxiliary thread. `fun Mask/1`, `Sync/0`, `State/0`, `Try/1` for the cases.
const PRELUDE: &str = r#"
erts_debug:set_internal_state(available_internal_state, true),
Try = fun(F) -> try F() catch C:R -> {C, R} end end,
Field = fun(File, Key) ->
    {ok, Text} = file:read_file(File),
    [Value] = [string:trim(V) || L <- binary:split(Text, <<"\n">>, [global]),
                                 [K, V] <- [binary:split(L, <<":">>)], K =:= Key],
    binary_to_list(Value)
end,
Masks = fun() ->
    Tasks = "/proc/self/task/",
    {ok, Tids} = file:list_dir(Tasks),
    lists:sort([{Name, Field(Tasks ++ T ++ "/status", <<"Cpus_allowed_list">>)}
                || T <- Tids,
                   Name <- [case T =:= os:getpid() of
                                true -> "main";
                                false -> Field(Tasks ++ T ++ "/status", <<"Name">>)
                            end],
                   lists:prefix("erts_sched_", Name) orelse Name =:= "main"
                       orelse Name =:= "erts_aux_1"])
end,
Sync = fun() ->
    Parent = self(),
    Online = lists:seq(1, erlang:system_info(schedulers_online)),
    [spawn_opt(fun() -> erlang:yield(), Parent ! {synced, N} end, [{scheduler, N}])
     || N <- Online],
    [receive {synced, N} -> ok end || N <- Online],
    ok
end,
State = fun() ->
    Sync(),
    {erlang:system_info(scheduler_bind_type), erlang:system_info(scheduler_bindings), Masks()}
end,
Counts = fun() ->
    [{K, erlang:system_info(K)}
     || K <- [logical_processors, logical_processors_online, logical_processors_available,
              cpu_quota, cpu_topology, {cpu_topology, detected}, {cpu_topology, defined},
              {cpu_topology, used}, reader_groups_map, decentralized_counter_groups_map]]
end,
Bind = fun(Type) ->
    {Type, Try(fun() -> erlang:system_flag(scheduler_bind_type, Type) end), State()}
end,
Types = [default_bind, spread, processor_spread, thread_spread, thread_no_node_processor_spread,
         no_node_processor_spread, no_node_thread_spread, no_spread, invalid, unbound],
"#;

/// `Cpus_allowed_list` of a child that asked for every CPU: what the cpuset grants now.
fn granted() -> Vec<usize> {
    let output = Command::new("taskset")
        .args(["-c", "0-1023", "cat", "/proc/self/status"])
        .output()
        .expect("run taskset");
    assert!(output.status.success(), "{output:?}");
    let status = String::from_utf8(output.stdout).unwrap();
    let list = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .expect("Cpus_allowed_list");
    list.trim()
        .split(',')
        .flat_map(|part| {
            let (from, to) = part.split_once('-').unwrap_or((part, part));
            from.parse::<usize>().unwrap()..=to.parse::<usize>().unwrap()
        })
        .collect()
}

fn mask(cpus: &[usize]) -> String {
    cpus.iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// The granted CPUs grouped by core.
fn cores(granted: &[usize]) -> Vec<Vec<usize>> {
    let mut cores = BTreeMap::<(String, String), Vec<usize>>::new();
    for &cpu in granted {
        let id = |file: &str| {
            std::fs::read_to_string(format!("/sys/devices/system/cpu/cpu{cpu}/topology/{file}"))
                .unwrap_or_default()
        };
        cores
            .entry((id("physical_package_id"), id("core_id")))
            .or_default()
            .push(cpu);
    }
    cores.into_values().collect()
}

/// Every granted CPU, each half, one CPU, one thread of each core, all threads of some cores,
/// and a mask with holes.
fn masks(granted: &[usize]) -> Vec<String> {
    let cores = cores(granted);
    let half = granted.len().div_ceil(2);
    let every_third: Vec<usize> = granted.iter().copied().step_by(3).collect();
    let mut masks: Vec<String> = [
        granted.to_vec(),
        granted[..half].to_vec(),
        granted[granted.len() - half..].to_vec(),
        vec![granted[granted.len() / 2]],
        cores.iter().map(|core| core[0]).collect(),
        cores.iter().take(2).flatten().copied().collect(),
        every_third,
    ]
    .iter()
    .map(|cpus| mask(cpus))
    .collect();
    masks.sort();
    masks.dedup();
    masks
}

fn run(mut emulator: Command, flags: &str, eval: &str) -> String {
    let output = emulator
        .args(flags.split_whitespace())
        // The deprecation warnings of the flags are not compared, a failed bind is an error.
        .args(["-noshell", "-kernel", "logger_level", "error", "-eval"])
        .arg(format!(
            "{PRELUDE} io:format(\"~tp~n\", [begin {eval} end]), halt()."
        ))
        .env("ERL_AFLAGS", "")
        .env("ERL_FLAGS", "")
        .env("ERL_ZFLAGS", "")
        .env("ERL_CRASH_DUMP", "/dev/null")
        .output()
        .expect("run emulator");
    format!(
        "{}\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// `emulator` started by `taskset -c mask`. Without a time limit of its own: the test process
/// and the node may be paused together, and nextest kills the process group of a hung test.
fn under(mask: &str, emulator: &Command) -> Command {
    let mut command = Command::new("taskset");
    command
        .args(["-c", mask])
        .arg(emulator.get_program())
        .args(emulator.get_args());
    for (name, value) in emulator.get_envs() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
}

/// Compares `eval` in both runtimes for each mask that `masks` derives from the granted CPUs;
/// `MASK2` in `eval` is replaced by the mask `masks` pairs with it.
///
/// A cpuset that changes between the two runs gives them different machines. Then the pair is no
/// comparison and runs again under the new cpuset.
fn same_as_erl(flags: &[&str], eval: &str, masks: impl Fn(&[usize]) -> Vec<(String, String)>) {
    let Some(erl) = arinsal_difftest::reference::erl() else {
        eprintln!("erl unavailable; skipping CPU mask differential");
        return;
    };
    let root = arinsal_difftest::reference::otp_root().expect("OTP root");
    let mut arinsal = Command::new(env!("CARGO_BIN_EXE_arinsal"));
    arinsal.env("ERL_ROOTDIR", root);
    for flags in flags {
        let mut ix = 0;
        loop {
            let before = granted();
            let cases = masks(&before);
            let Some((mask, mask2)) = cases.get(ix) else {
                break;
            };
            let eval = eval.replace("MASK2", mask2);
            let expected = run(under(mask, &erl), flags, &eval);
            let actual = run(under(mask, &arinsal), flags, &eval);
            if granted() != before {
                continue;
            }
            assert!(expected.starts_with("exit status: 0"), "{expected}");
            assert_eq!(actual, expected, "{flags} mask {mask} -> {mask2}");
            ix += 1;
        }
    }
}

fn each_mask(granted: &[usize]) -> Vec<(String, String)> {
    masks(granted)
        .into_iter()
        .map(|mask| (mask, String::new()))
        .collect()
}

/// Every pair of masks, the second being the one the running node changes to.
fn mask_changes(granted: &[usize]) -> Vec<(String, String)> {
    let masks = masks(granted);
    let next = masks.iter().cycle().skip(1);
    masks.iter().cloned().zip(next.cloned()).collect()
}

/// early_init: the scheduler counts come from the configured and the available CPUs.
#[test]
fn cpu_mask_counts_and_default_schedulers_match_erl() {
    let eval = "{erlang:system_info(schedulers), erlang:system_info(schedulers_online),
                 erlang:system_info(dirty_cpu_schedulers),
                 erlang:system_info(dirty_cpu_schedulers_online), Counts()}";
    same_as_erl(&[""], eval, each_mask);
}

/// erts_bind_schedulers over the detected topology: each order takes only CPUs of the mask, and
/// the schedulers past the last of them stay unbound.
#[test]
fn cpu_mask_every_bind_type_matches_erl() {
    let eval = "{Counts(), State(), [Bind(T) || T <- Types]}";
    same_as_erl(&["+S 6:6"], eval, each_mask);
}

/// erts_init_cpu_topology: `+sbt` over the detected topology and over a `+sct` one that lies in
/// the mask in part or not at all.
#[test]
fn cpu_mask_startup_flags_match_erl() {
    let absent = format!("+S 3:3 {ABSENT} +sbt db");
    let flags = [
        "+S 6:6 +sbt db",
        "+S 6:6 +sbt ns",
        "+S 4:4 +sct L0-3c0-3 +sbt ts",
        "+S 4:4 +sct L0-1023c0-1023 +sbt s",
        &absent,
    ];
    same_as_erl(&flags, "{Counts(), State()}", each_mask);
}

/// erts_bind_schedulers and erts_set_cpu_topology when no CPU of the user's topology is in the
/// mask: every order is accepted and leaves the schedulers unbound.
#[test]
fn cpu_mask_topology_outside_the_mask_matches_erl() {
    let eval =
        "Set = fun(T) -> {Try(fun() -> erlang:system_flag(cpu_topology, T) end), State()} end,
        Outside = [{processor, [{core, {logical, 1000}}, {core, {logical, 1001}}]}],
        [Set(Outside), [Bind(T) || T <- Types], Bind(spread), Set(undefined), Set(Outside),
         Counts(), Set(undefined), Bind(unbound)]";
    same_as_erl(&["+S 4:4", "+S 4:4 +sbt db"], eval, each_mask);
}

/// erts_set_cpu_topology refuses an empty internal list and keeps the user topology it had.
#[test]
fn cpu_mask_empty_user_topology_matches_erl() {
    let eval = "Set = fun(T) -> Try(fun() -> erlang:system_flag(internal_cpu_topology, T) end) end,
        Look = fun() ->
            {Counts(), [erts_debug:get_internal_state({fake_scheduler_bindings, T})
                        || T <- [spread, no_spread, unbound]],
             Bind(spread), Bind(unbound)}
        end,
        S1 = Set([]), A = Look(), Set([{cpu, -1, 0, -1, 0, 0, 1000}]), S2 = Set([]), B = Look(),
        Set(undefined), {S1, A, S2, B, Look()}";
    same_as_erl(&["+S 2:2"], eval, |granted| {
        vec![(mask(granted), String::new())]
    });
}

/// erts_update_cpu_info with an unchanged mask: a bound scheduler asks, and its own thread mask
/// of one CPU is not the mask of the process.
#[test]
fn cpu_mask_update_from_a_bound_scheduler_matches_erl() {
    let eval = "Before = State(),
        Self = self(),
        Update = [begin
                      spawn_opt(fun() -> Self ! {N, erlang:system_info(update_cpu_info)} end,
                                [{scheduler, N}]),
                      receive {N, R} -> R end
                  end || N <- [1, 2, 3]],
        {Before, Update, Counts(), State()}";
    same_as_erl(&["+S 3:3 +sbt db"], eval, each_mask);
}

/// erts_update_cpu_info after the mask of the process (`-p`) or of all its threads (`-ap`)
/// changed: nothing moves before the update; then the counts, the groups and the bindings
/// follow the new mask. One update sees the change, the next one does not.
#[test]
fn cpu_mask_change_while_running_matches_erl() {
    let eval = "Change = fun(Option) ->
            os:cmd(\"taskset \" ++ Option ++ \" MASK2 \" ++ os:getpid() ++ \" > /dev/null\")
        end,
        Update = fun() -> {erlang:system_info(update_cpu_info), Counts(), State()} end,
        Before = {Counts(), State()},
        A = Change(\"-pc\"), Held = Counts(), One = [Update(), Update()],
        B = Change(\"-apc\"), All = [Update(), Update()],
        {Before, A, Held, One, B, All, [Bind(T) || T <- Types], Update()}";
    let absent = format!("+S 4:4 {ABSENT} +sbt db");
    same_as_erl(&["+S 4:4 +sbt db", "+S 4:4", &absent], eval, mask_changes);
}
