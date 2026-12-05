//! Single-process BEAM interpreter for OTP 29 generic bytecode.

/// The Arinsal release version shown by `erlang:system_info(system_version)`: the
/// packaged version when `tools/release/package.sh` builds, else the crate version.
pub(crate) const ARINSAL_VERSION: &str = match option_env!("ARINSAL_RELEASE_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

mod atom_cache;
mod beam_catches;
mod beam_jit_common;
mod beam_jit_main;
mod beamasm_integration;
mod bif_traps;
mod big;
// c_boot: Launcher entry point for the preloaded OTP boot process.
mod beam_common;
mod beam_load;
mod beam_ranges;
mod bif_dispatch;
mod bif_table;
pub mod boot;
mod calls;
use crate::drv::check_io;
#[cfg(test)]
mod check_io_tests;
mod child_setup;
mod code_ix;
/// ETS tables and match specifications.
// Port of erts/emulator/beam/erl_db.c, erl_db_hash.c, erl_db_tree.c, erl_db_catree.c,
// erl_db_util.c and erl_flxctr.c, OTP-29.1.1.
pub mod db;
mod ddll;
mod debug_env;
#[cfg(feature = "difftest")]
mod difftest;
mod dirty;
mod dist;
#[doc(hidden)]
pub mod drv;
mod erl_arith;
mod erl_bits;
mod erl_fun;
mod erl_gc;
mod erl_init;
mod erl_map;
mod erl_nfunc_sched;
mod erl_osenv;
#[doc(hidden)]
pub mod erl_process;
pub(crate) use erl_process::*;
mod erl_rbtree;
use arinsal_erts_process::erl_poll;
mod erl_process_dump;
mod erl_trace;
mod exceptions;
mod export;
mod load;
#[cfg(test)]
extern crate self as arinsal_vm;
#[cfg(test)]
#[path = "../tests/common/fixture_code.rs"]
mod fixture_code;
mod module;
mod native_bridge;
#[doc(hidden)]
pub mod nif_test_support;
mod proc_create;
// ---- vm_funs ----
mod funs;
mod lists;
mod process;
mod raw;
mod register;
pub use process::{
    ERTS_MESSAGE_TERM_OFFSET, EntryProcess, PROCESS_DEF_ARG_REG5_OFFSET, PROCESS_FLAGS_OFFSET,
    PROCESS_MBUF_OFFSET, PROCESS_MBUF_SZ_OFFSET, PROCESS_SIGQ_CONT_OFFSET,
    PROCESS_SIGQ_FIRST_OFFSET, PROCESS_SIGQ_LAST_OFFSET, PROCESS_SIGQ_MQ_LEN_OFFSET,
    PROCESS_SIGQ_SAVE_OFFSET, PROCESS_STATE_OFFSET, ScheduledResult,
};
pub use trace::raw::SessionPointer as TraceSessionPointer;
pub use trace::raw::SessionRef as TraceSessionRef;
mod inet_drv;
mod inet_drv_raw;
// g_inet_udp
mod inet_udp;
pub(crate) mod node_tables;
mod port;
mod receive;
mod seq_trace;
mod signals;
mod spawn_drv;
mod suspend;
mod sys_signals;
mod trace;
mod trace_bp;
mod utils;
// ---- vm_maps_bits ----
mod native_helpers;
mod native_hooks;
mod native_records;
mod natives;
pub use bif_table::has_function as bif_table_has_function;
pub use native_bridge::install_crash_dump;

/// Retain the emulator's NIF C ABI exports for dynamic NIF symbol resolution.
pub fn ensure_nif_exports() {
    natives::erl_nif::retain_exports();
}
mod stacktrace;

use arinsal_beam::BeamFile;
use arinsal_beamasm::{ProcessHeader, SchedulerRegisters};
// vm_binparse2
use arinsal_loader::Module;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{GcStats, ProcessHeap, Term};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) use erl_gc::gc_stress_enabled;
pub use native_bridge::arinsal_native_raise;
pub use proc_create::Process;
#[cfg(feature = "instr-count")]
pub(crate) use proc_create::ProcessStats;
pub(crate) use process::{XREG_POISON, xreg_poison_enabled};

#[cfg(test)]
mod boot_loop1_shared_tests {
    use super::*;
    use arinsal_difftest::RefErl;
    use arinsal_term::TermBuilder;

    #[test]
    fn collection_roots_only_the_live_registers() {
        let _node = crate::boot::test_node();
        let mut process = Process::new(crate::boot::test_runtime());
        process.init_in_place();
        // `reg`, the register array the caller holds.
        let mut reg = [Term::NIL; 2];
        process.ensure_objv(2, &mut reg[..0]);
        let value = TermBuilder::new(&mut process.heap)
            .tuple(&[Term::NIL])
            .unwrap();
        reg[0] = value;
        reg[1] = value;
        let allocation_to_force_gc = process.heap.free_words() + 1;
        process.ensure_objv(allocation_to_force_gc, &mut reg[..1]);
        assert_ne!(reg[0], Term::NIL);
        // Port of erts/emulator/beam/erl_gc.c (setup_rootset), OTP-29.1.1: only the live prefix
        // is rewritten and the dead registers above it are left as they are, so the stale x1 must
        // be made live again before the next, wider collection.
        reg[1] = reg[0];
        let allocation_to_force_wider_gc = process.heap.free_words() + 1;
        process.ensure_objv(allocation_to_force_wider_gc, &mut reg);
    }

    #[test]
    fn loaded_module_is_in_the_active_module_table() {
        let Ok(reference) = RefErl::start() else {
            eprintln!("erl unavailable; skipping shared code publication test");
            return;
        };
        let beam = reference
            .compile_named(
                "boot_loop1_shared",
                "-module(boot_loop1_shared). -export([run/0]). run() -> ok.",
                &[],
            )
            .unwrap();
        let mut vm = crate::boot::test_node();
        let path =
            std::env::temp_dir().join(format!("boot_loop1_shared-{}.beam", std::process::id()));
        std::fs::write(&path, beam).unwrap();
        let loaded = vm.load_file(&path);
        std::fs::remove_file(path).unwrap();
        let id = loaded.unwrap();
        let ix = crate::code_ix::erts_active_code_ix();
        let entry = crate::module::erts_get_module("boot_loop1_shared", ix).unwrap();
        let code = entry.curr().unwrap().code();
        assert_eq!(code.module.name, "boot_loop1_shared");
        assert_eq!(code.native().code_header(), id);
    }
}

/// A VM limitation, Erlang exception, or module loading failure.
#[derive(Debug)]
pub enum VmError {
    /// The current BIF exhausted its scheduler slice and must resume later.
    Yield,
    /// Instruction or external service not implemented yet.
    Unsupported(String),
    /// `BIF_ERROR(p, freason)` of a BIF body's helper: the erts `freason` the body stores in
    /// `p->freason` before it returns THE_NON_VALUE (erl_db.c's local `freason__`). A reason
    /// that needs `p->fvalue` (an `EXF_HAS_EXT_INFO` cause, `BADMAP`, ...) wrote it on the
    /// process at the failing site.
    /// Port of erts/emulator/beam/bif.h (BIF_ERROR) and erl_db.c (DB_GET_TABLE: `freason__`,
    /// db_bif_fail), OTP-29.1.1.
    Freason(u64),
    /// Uncaught Erlang exception with a symbolic stack trace.
    Raised(Box<exceptions::Raised>),
    /// Invalid or missing module.
    Load(String),
    /// The BIF traps to an Erlang export: the caller makes this call and its result is the BIF's.
    /// Port of erts/emulator/beam/bif.h:316-326 (BIF_TRAP*: `c_p->i` is the export, the arguments
    /// are its X registers, freason TRAP), OTP-29.1.1.
    TrapExport(ExportTrap),
}

/// An Erlang export a BIF traps to, with the arguments it is called with.
#[derive(Debug)]
pub struct ExportTrap {
    /// The export entry selected by the BIF's `BIF_TRAP` call site.
    pub entry: &'static arinsal_term::ExportEntry,
    /// Arguments, X0 onwards.
    pub args: Vec<Term>,
    /// `erts_set_gc_state(c_p, 0)` before the trap: the continuation state holds process-heap
    /// terms, so the process is not collected while it is parked.
    pub(crate) gc_disabled: bool,
}

impl ExportTrap {
    /// Builds a BIF export trap from its initialized export.
    // Port of erts/emulator/beam/bif.h:316-326 (BIF_TRAP* names the Export*), OTP-29.1.1.
    pub(crate) fn new(entry: &'static arinsal_term::ExportEntry, args: Vec<Term>) -> Self {
        Self {
            entry,
            args,
            gc_disabled: false,
        }
    }
}
impl std::fmt::Display for VmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Yield => f.write_str("scheduler yield"),
            Self::Unsupported(s) => write!(f, "unsupported: {s}"),
            Self::Freason(freason) => write!(f, "BIF error (freason {freason:#x})"),
            Self::Raised(raised) => raised.fmt(f),
            Self::Load(s) => write!(f, "{s}"),
            Self::TrapExport(trap) => write!(
                f,
                "trap to {}:{}/{}",
                arinsal_term::global_atoms()
                    .text(trap.entry.module())
                    .unwrap_or("?"),
                arinsal_term::global_atoms()
                    .text(trap.entry.function())
                    .unwrap_or("?"),
                trap.entry.arity()
            ),
        }
    }
}
impl std::error::Error for VmError {}

/// Interpreter counters and collection time for a single evaluation.
#[derive(Debug, Default, Clone)]
pub struct Stats {
    /// Total executed opcodes, enabled with `instr-count`.
    pub instructions: u64,
    /// Executed opcodes by name, enabled with `instr-count`.
    pub opcodes: HashMap<&'static str, u64>,
    /// Generic decoded instructions by opcode, enabled with `instr-count`.
    pub generic_opcodes: HashMap<&'static str, u64>,
    /// Collection counters.
    pub gc: GcStats,
    /// Number of process heap words at completion.
    pub heap_words: usize,
}
/// Evaluation result retaining its process heap. The VM and any source argument
/// heaps must remain alive while reading a result that refers to their terms.
pub struct EvalResult {
    /// Returned Erlang term.
    pub term: Term,
    /// Execution counters for direct evaluations. Scheduled calls report only heap size here.
    pub stats: Stats,
    _process: Process,
}

/// Lazy module loader and single-process execution engine.
pub struct Vm {}

#[test]
fn cli_help_non_pollable_registration_fires_once() {
    use std::os::fd::AsRawFd;
    use std::sync::mpsc;
    use std::time::Duration;

    let _node = boot::test_node();
    let input = std::fs::File::open("/dev/null").unwrap();
    let (tx, rx) = mpsc::channel();
    let registration = check_io::register(
        input.as_raw_fd(),
        check_io::InterestSet {
            readable: true,
            writable: false,
        },
        move |_, ready| {
            let _ = tx.send(ready);
        },
    )
    .unwrap();
    assert!(rx.recv_timeout(Duration::from_secs(1)).unwrap().readable);
    check_io::deregister(registration);
    assert!(rx.try_recv().is_err());
}

/// Port of erts/emulator/beam/erl_init.c (erts_exit): the one place a node's OS process ends,
/// where the BeamAsm statistics are printed before `exit`.
pub fn erts_exit(status: i32) -> ! {
    #[cfg(target_arch = "aarch64")]
    beamasm_integration::print_stats();
    std::process::exit(status)
}

impl Vm {
    /// A process of this node's runtime, built as erl_create_process fills the struct
    /// before it is published in the process table.
    pub fn new_process(&self) -> Process {
        Process::new(erl_init::erts_runtime().expect("a node handle exists after erl_init"))
    }
}
