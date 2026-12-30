//! The globals that the runtime writes while a node runs lie on cache lines of their own, whatever
//! the linker puts beside them: erts keeps `erts_no_run_queues` and the like in a section of
//! their own (`ERTS_WRITE_UNLIKELY`, sys.h) and aligns the globals that are written most
//! (`erts_align_attribute`), here every written global is declared with `erts_cache_aligned!`.
//! The tests look at the addresses in the built binary: one at the globals known to be written,
//! the other at whatever changes in a node that works.

use arinsal_difftest::ScratchDir;
use arinsal_difftest::child::{ChildExt as _, CommandExt as _, ReapedChild};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead as _, BufReader};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// `ERTS_GLOBAL_LINE_SIZE` of `arinsal_thr_progress::cache_line`.
const LINE: u64 = 128;
const PAGE: u64 = 4096;

/// The globals that are written while a node runs, without the `arinsal_` of their crates.
const WRITTEN: &[&str] = &[
    "alloc::alloc_util::cpool::FIRSTFIT_CARRIER_POOLS",
    "alloc::ethread::raw::thread::XHNDL_RWMTX",
    "alloc::mmap::ERTS_DFLT_MMAPPER",
    "alloc::mmap::ERTS_LITERAL_MMAPPER",
    "alloc::raw::GLOBAL_ALLOCATOR_STATES",
    "drv::erl_drv_thread::raw::TSD_MTX",
    "drv::erl_errno_str::raw::ERRNO_RWMTX",
    "drv::io::raw::ERTS_DRIVER_LIST_LOCK",
    "erts_process::aux_work_tmo::AUX_WORK_TMO",
    "erts_process::msacc::raw::MSACC_MUTEX",
    "erts_process::raw::sys_time::VERIFIED_LAST_DELIVERED",
    "erts_process::sched_random::NOSCHED_RANDOM_STATE",
    "erts_process::unique::GLOBAL_REFERENCE",
    "erts_process::unique::RAW_UNIQUE_MONOTONIC_INTEGER",
    "erts_process::unique::raw::UNIQUE_DATA",
    "nif::raw::ON_HALT_MTX",
    "nif_socket::socket::DATA",
    "pterm::GLOBAL",
    "term::atom::ATOM_SPACE",
    "term::code_ix::the_active_code_index",
    "term::code_ix::the_staging_code_index",
    "term::erl_process_lock::ERTS_PIX_LOCKS",
    "term::global_literals::GLOBAL_LITERAL_CHUNK",
    "term::global_literals::GLOBAL_LITERAL_LOCK",
    "term::ptab::ERTS_PORT",
    "term::ptab::ERTS_PROC",
    "term::raw::atom_table::ATOM_TABLE_LOCK",
    "term::raw::atom_table::ERTS_ATOM_TABLE",
    "term::raw::literal_area::COPY_LITERAL_AREA",
    "term::raw::node_table::ERTS_NODE_TABLE",
    "term::raw::node_table::ERTS_NODE_TABLE_RWMTX",
    "term::record_table::RECORD_TABLES",
    "thr_progress::CURRENT",
    "thr_progress::DEMAND",
    "thr_progress::BLOCK_REQUESTS",
    "thr_progress::CODE_CHANGES",
    "thr_progress::ethread::FREE_TS_EV",
    "thr_progress::ethread::TS_EV_ALLOC_LOCK",
    "thr_progress::ethread::USED_EVENTS",
    "vm::beam_catches::BCCIX",
    "vm::beamasm_integration::tier2::state::ERTS_TIER2",
    "vm::code_ix::CODE_MOD_PERMISSION",
    "vm::code_ix::CODE_STAGE_PERMISSION",
    "vm::code_ix::raw::RANGES",
    "vm::db::ETS_MISC_MEM_SIZE",
    "vm::db::raw::named_table::META_NAME_TAB_LOCKS",
    "vm::dist::connect::NO_CACHES",
    "vm::drv::check_io::CHECK_IO",
    "vm::drv::port_task::OUTSTANDING_IO_TASKS",
    "vm::drv::sched_stat::SCHED_STAT",
    "vm::erl_fun::FUN_TABLES",
    "vm::erl_fun::TOTAL_ENTRIES_BYTES",
    "vm::erl_osenv::raw::SYSENV_GLOBAL_ENV",
    "vm::erl_osenv::raw::SYSENV_RWMTX",
    "vm::erl_process::balance::BALANCE_INFO",
    "vm::erl_process::balance::RUNQ_SUPERVISION_EVENT",
    "vm::erl_process::balance::RUNQ_SUPERVISOR_SLEEPING",
    "vm::erl_process::balance::WAIT_COUNTS",
    "vm::erl_process::erl_time_sup::raw::ERTS_GET_TIME_MTX",
    "vm::erl_process::erl_time_sup::raw::NOW_PREV",
    "vm::erl_process::erl_time_sup::raw::TIME_SUP",
    "vm::erl_process::erl_time_sup::raw::WALL_CLOCK_PREV",
    "vm::erl_process::raw::DIRTY_GC",
    "vm::erl_process::raw::SCHDLR_SSPND",
    "vm::erl_process::run_queue::raw::ERTS_MIGRATION_PATHS",
    "vm::erl_process::run_queue::raw::MPATHS",
    "vm::erl_process::sched_accounting::LAST_EXACT_REDUCTIONS",
    "vm::erl_process::sched_accounting::LAST_REDUCTIONS",
    "vm::erl_process::scheduler::DIRTY_COUNT",
    "vm::erl_process::scheduler::SYS_SCHEDULE",
    "vm::erl_trace::raw::SYS_TRACE",
    "vm::erl_trace::raw::queue::SYS_MESSAGE_QUEUE",
    "vm::export::TOTAL_ENTRIES_BYTES",
    "vm::export::raw::EXPORT_TABLES",
    "vm::load::ERTS_TOTAL_CODE_SIZE",
    "vm::module::ENTRIES_AT_START_STAGING",
    "vm::module::MODULE_TABLES",
    "vm::natives::bif::system_flag::SCHED_WALL_TIME",
    "vm::natives::code::literal_area::LATER_LITERAL_AREA_SWITCH",
    "vm::natives::code::purge::PURGER_LOP_DATA",
    "vm::natives::code::purge::PURGE_STATE",
    "vm::natives::code::staging::COMMITTER_STATE",
    "vm::natives::erl_alloc::alloc_atoms::INIT_ATOMS_MTX",
    "vm::natives::erl_bif_persistent::THR_PROG_OP",
    "vm::natives::erl_bif_persistent::UPDATE_TABLE_PERMISSION",
    "vm::natives::erl_bif_trace::ERTS_TRACE_SESSION_0",
    "vm::natives::erl_bif_trace::raw::FINISH_BP",
    "vm::natives::erl_bif_trace::raw::TRACE_INFO_STATE",
    "vm::natives::erl_cpu_topology::raw::CPUINFO_RWMTX",
    "vm::natives::erl_debugger::raw::DEBUGGER_RWMTX",
    "vm::natives::erl_time_sup::raw::RUNTIME_PREV",
    "vm::natives::erl_time_sup::raw::TIME_OFFSET_MONITORS",
    "vm::node_tables::NEXT_CONN_SEED",
    "vm::node_tables::NO_NODES",
    "vm::node_tables::raw::ERTS_DIST_TABLE",
    "vm::node_tables::raw::ERTS_DIST_TABLE_RWMTX",
    "vm::node_tables::raw::NODES_MONITORS",
    "vm::node_tables::raw::NODES_MONITORS_MTX",
    "vm::port::io::BYTES_IN",
    "vm::port::io::BYTES_OUT",
    "vm::register::raw::PROCESS_REG",
    "vm::register::raw::REGTAB_RWMTX",
    "vm::sys_unix::SYS_MISC_MEM_SZ",
    "vm::trace::raw::ERTS_TRACE_SESSION_LIST_LOCK",
    "vm::trace::raw::TRACER",
    "vm::trace_bp::ERTS_ACTIVE_BP_INDEX",
    "vm::trace_bp::raw::BREAKPOINT_FREE_LIST",
    "vm::trace_bp::raw::ERTS_DIRTY_BP_IX_MTX",
];

/// Globals that `shared_globals.erl` must be seen to write before its node is judged.
const SEEN: &[&str] = &[
    "nif_socket::socket::DATA",
    "pterm::GLOBAL",
    "erts_process::unique::RAW_UNIQUE_MONOTONIC_INTEGER",
    "term::code_ix::the_active_code_index",
    "term::ptab::ERTS_PORT",
    "term::ptab::ERTS_PROC",
    "thr_progress::CURRENT",
    "vm::erl_osenv::raw::SYSENV_GLOBAL_ENV",
    "vm::erl_process::balance::WAIT_COUNTS",
    "vm::erl_process::erl_time_sup::raw::NOW_PREV",
    "vm::erl_process::sched_accounting::LAST_REDUCTIONS",
    "vm::erl_process::scheduler::DIRTY_COUNT",
    "vm::erl_process::scheduler::SYS_SCHEDULE",
    "vm::module::MODULE_TABLES",
    "vm::register::raw::PROCESS_REG",
    "vm::trace_bp::ERTS_ACTIVE_BP_INDEX",
];
/// A global that changed in fewer looks was initialized at its first use.
const CHANGES: u32 = 3;

/// Globals of Rust's standard library that change while the node works and cannot be declared
/// with `erts_cache_aligned!`. `OS_FUNCTIONS` holds the table of functions that describe an
/// `errno`: each crate that makes a `std::io::Error` from an `errno` has a copy of the table and
/// stores its address there when another crate's copy is installed. erts reads `errno` and makes
/// no error value; until the I/O paths do the same, this word is written beside other globals.
const FOREIGN: &[&str] = &["core::io::error::os_functions::OS_FUNCTIONS"];

struct Global {
    address: u64,
    size: u64,
    /// The symbol is known in the binary only (a small letter in `nm`).
    local: bool,
    name: String,
}

impl Global {
    /// Nothing else can be in the lines of a global that starts and ends with a line.
    fn alone(&self) -> bool {
        self.address.is_multiple_of(LINE) && self.size.is_multiple_of(LINE)
    }
}

fn binary() -> PathBuf {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/arinsal");
    assert!(path.is_file(), "build target/release/arinsal first");
    path.canonicalize().unwrap()
}

/// The data symbols of the binary in the order of their addresses.
fn globals(binary: &Path) -> Vec<Global> {
    let nm = Command::new("nm")
        .args(["-C", "-S", "-n", "--defined-only"])
        .arg(binary)
        .output()
        .expect("run nm");
    assert!(
        nm.status.success(),
        "nm: {}",
        String::from_utf8_lossy(&nm.stderr)
    );
    let globals: Vec<_> = String::from_utf8(nm.stdout)
        .unwrap()
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(4, ' ');
            let address = u64::from_str_radix(fields.next()?, 16).ok()?;
            let size = u64::from_str_radix(fields.next()?, 16).ok()?;
            let kind = fields.next()?;
            let data = matches!(kind, "b" | "B" | "d" | "D");
            let name = fields.next()?.to_owned();
            data.then_some(Global {
                address,
                size,
                local: matches!(kind, "b" | "d"),
                name,
            })
        })
        .collect();
    assert!(
        !globals.is_empty(),
        "no data symbols in {}",
        binary.display()
    );
    globals
}

fn named<'a>(globals: &'a [Global], name: &str) -> &'a Global {
    let found: Vec<_> = globals
        .iter()
        .filter(|global| global.name.strip_prefix("arinsal_") == Some(name))
        .collect();
    assert!(found.len() == 1, "{} globals named {name}", found.len());
    found[0]
}

/// `global` and what else is in its lines.
fn describe(globals: &[Global], global: &Global) -> String {
    let start = global.address / LINE * LINE;
    let end = (global.address + global.size).next_multiple_of(LINE);
    let beside: Vec<_> = globals
        .iter()
        .filter(|other| other.address + other.size > start && other.address < end)
        .filter(|other| other.address != global.address)
        .map(|other| other.name.as_str())
        .collect();
    let Global {
        address,
        size,
        name,
        ..
    } = global;
    format!("{name} at {address:#x}, {size} bytes, beside {beside:?}")
}

#[test]
fn globals_that_schedulers_write_have_lines_of_their_own() {
    let globals = globals(&binary());
    let wrong: Vec<_> = WRITTEN
        .iter()
        .map(|name| named(&globals, name))
        .filter(|global| !global.alone())
        .map(|global| describe(&globals, global))
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// A global whose symbol leaves the link-time optimiser as external is reached through the GOT: one
/// more load before each access, in `phash2/1` for each atom. `#[used]` on the global does that, and
/// so does a definition that a lower crate declares `extern`: `READ` has the limit that the
/// scheduler reads before each port task and each slice.
#[test]
fn globals_of_the_schedulers_are_reached_without_the_got() {
    const READ: &[&str] = &["erts_process::erts_system_monitor_long_schedule"];
    let globals = globals(&binary());
    let external: Vec<_> = WRITTEN
        .iter()
        .chain(READ)
        .map(|name| named(&globals, name))
        .filter(|global| !global.local)
        .map(|global| global.name.as_str())
        .collect();
    assert!(external.is_empty(), "{external:#?}");
}

/// The memory of the data symbols in a running node.
struct Memory {
    file: File,
    base: u64,
    /// Runs of pages with symbols, by their addresses in the binary.
    runs: Vec<std::ops::Range<u64>>,
}

impl Memory {
    fn of(pid: u32, binary: &Path, globals: &[Global]) -> Self {
        let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
        let first = maps
            .lines()
            .find(|line| line.ends_with(binary.to_str().unwrap()))
            .expect("the binary is mapped");
        let base = u64::from_str_radix(first.split('-').next().unwrap(), 16).unwrap();
        let mut runs: Vec<std::ops::Range<u64>> = Vec::new();
        for global in globals {
            let start = global.address / PAGE * PAGE;
            let end = (global.address + global.size).next_multiple_of(PAGE);
            match runs.last_mut() {
                Some(run) if start <= run.end => run.end = run.end.max(end),
                _ => runs.push(start..end),
            }
        }
        let file = File::open(format!("/proc/{pid}/mem")).unwrap();
        Self { file, base, runs }
    }

    fn look(&self) -> Vec<Vec<u8>> {
        let read = |run: &std::ops::Range<u64>| {
            let mut bytes = vec![0; (run.end - run.start) as usize];
            self.file
                .read_exact_at(&mut bytes, self.base + run.start)
                .expect("read the globals of a living node");
            bytes
        };
        self.runs.iter().map(read).collect()
    }
}

/// The addresses of the bytes that differ between two looks at the memory from `start` on.
fn differences(start: u64, old: &[u8], new: &[u8]) -> Vec<u64> {
    let pages = old.chunks(PAGE as usize).zip(new.chunks(PAGE as usize));
    let changed = pages.zip((start..).step_by(PAGE as usize));
    changed
        .filter(|((old, new), _)| old != new)
        .flat_map(|((old, new), page)| {
            let bytes = old.iter().zip(new).zip(page..);
            bytes
                .filter(|((old, new), _)| old != new)
                .map(|(_, address)| address)
        })
        .collect()
}

/// Those of [`SEEN`] that did not change often enough yet.
fn unseen(globals: &[Global], changes: &BTreeMap<u64, (u32, &Global)>) -> Vec<&'static str> {
    let count = |global: &Global| changes.get(&global.address).map_or(0, |(count, _)| *count);
    let unseen = SEEN.iter().copied();
    unseen
        .filter(|name| count(named(globals, name)) < CHANGES)
        .collect()
}

/// Kills the node when the test ends, however it ends.
struct Node(ReapedChild);

impl Drop for Node {
    fn drop(&mut self) {
        drop(self.0.kill());
        drop(self.0.wait_polled());
    }
}

#[test]
fn no_global_changes_beside_another_while_schedulers_work() {
    let dir = ScratchDir::new("arinsal-shared-globals");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/shared_globals.erl");
    let erlc = Command::new("erlc")
        .arg("-o")
        .arg(&*dir)
        .arg(source)
        .output();
    assert!(erlc.expect("run erlc").status.success());
    let binary = binary();
    let globals = globals(&binary);
    let mut node = Node(
        Command::new(&binary)
            .args(["+S", "4:4", "-noshell", "-pa"])
            .arg(&*dir)
            .args(["-eval", "shared_globals:run()."])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn_reaped()
            .expect("start node"),
    );
    let mut lines = BufReader::new(node.0.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "ready");
    // The next line, or none when the node ends before it has done its work.
    let rest = std::thread::spawn(move || lines.next().map(Result::unwrap));

    let memory = Memory::of(node.0.id(), &binary, &globals);
    let mut changes: BTreeMap<u64, (u32, &Global)> = BTreeMap::new();
    let mut before = memory.look();
    // Until every kind of work was done and each of `SEEN` was seen to change. A look at a node
    // that ended fails, with the reason on its output.
    while !rest.is_finished() || !unseen(&globals, &changes).is_empty() {
        let now = memory.look();
        let mut changed: BTreeMap<u64, &Global> = BTreeMap::new();
        for (run, (old, new)) in memory.runs.iter().zip(before.iter().zip(&now)) {
            for address in differences(run.start, old, new) {
                let next = globals.partition_point(|global| global.address <= address);
                let global = &globals[next - 1];
                changed.insert(global.address, global);
            }
        }
        for (address, global) in changed {
            changes.entry(address).or_insert((0, global)).0 += 1;
        }
        before = now;
    }
    assert_eq!(rest.join().unwrap().as_deref(), Some("done"));
    let wrong: Vec<_> = changes
        .values()
        .filter(|(count, global)| *count >= CHANGES && !global.alone())
        .filter(|(_, global)| !FOREIGN.contains(&global.name.as_str()))
        .map(|(count, global)| format!("{count} changes of {}", describe(&globals, global)))
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}
