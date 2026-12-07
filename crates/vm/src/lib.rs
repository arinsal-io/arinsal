//! Single-process BEAM interpreter for OTP 29 generic bytecode.

/// The Arinsal release version shown by `erlang:system_info(system_version)`: the
/// packaged version when `tools/release/package.sh` builds, else `<OTP version>-dev`
/// (set by build.rs).
pub(crate) const ARINSAL_VERSION: &str = env!("ARINSAL_VERSION");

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
pub use code_ix::erts_code_ix_init;
pub use export::init_export_table;
pub use native_bridge::install_crash_dump;
pub use node_tables::erts_init_node_tables;

/// Retain the emulator's NIF C ABI exports for dynamic NIF symbol resolution.
pub fn ensure_nif_exports() {
    natives::erl_nif::retain_exports();
}
mod stacktrace;

use arinsal_beam::BeamFile;
use arinsal_beamasm::{ProcessHeader, SchedulerRegisters};
// vm_binparse2
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{ProcessHeap, Term};
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) use erl_gc::gc_stress_enabled;
pub use erl_process::EmptyProcess;
pub use native_bridge::arinsal_native_raise;
pub use proc_create::Process;
pub(crate) use process::{XREG_POISON, xreg_poison_enabled};

#[cfg(test)]
mod boot_loop1_shared_tests {
    use super::*;
    use arinsal_difftest::RefErl;
    use arinsal_term::TermBuilder;

    #[test]
    fn collection_roots_only_the_live_registers() {
        let _node = crate::boot::test_node();
        let mut process = crate::boot::test_empty_process();
        // `reg`, the register array the caller holds.
        let mut reg = [Term::NIL; 2];
        process.c_p().ensure_objv(2, &mut reg[..0]);
        let value = TermBuilder::new(&mut process.heap)
            .tuple(&[Term::NIL])
            .unwrap();
        reg[0] = value;
        reg[1] = value;
        let allocation_to_force_gc = process.heap.free_words() + 1;
        process
            .c_p()
            .ensure_objv(allocation_to_force_gc, &mut reg[..1]);
        assert_ne!(reg[0], Term::NIL);
        // Port of erts/emulator/beam/erl_gc.c (setup_rootset), OTP-29.1.1: only the live prefix
        // is rewritten and the dead registers above it are left as they are, so the stale x1 must
        // be made live again before the next, wider collection.
        reg[1] = reg[0];
        let allocation_to_force_wider_gc = process.heap.free_words() + 1;
        process
            .c_p()
            .ensure_objv(allocation_to_force_wider_gc, &mut reg);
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
        let mut heap = arinsal_term::VecHeap::new();
        let code =
            arinsal_term::from_owned(&arinsal_etf::OwnedTerm::Binary(beam), &mut heap).unwrap();
        let name = crate::atom_cache::put("boot_loop1_shared");
        // erlang.erl:load_module/2 invokes erts_internal:prepare_loading/2 and erlang:finish_loading/1.
        let loaded = vm
            .eval_scheduled("erlang", "load_module", &[name, code], 1)
            .unwrap();
        assert_eq!(loaded.text(), "{module,boot_loop1_shared}");
        let ix = crate::code_ix::erts_active_code_ix();
        let entry = crate::module::erts_get_module("boot_loop1_shared", ix).unwrap();
        let code = entry.curr().unwrap().code();
        assert_eq!(
            arinsal_term::global_atoms().text(entry.module),
            Some("boot_loop1_shared")
        );
        assert_ne!(code.native().code_header(), 0);
    }
}

/// A VM limitation, Erlang exception, or module loading failure.
#[derive(Debug)]
pub enum VmError {
    /// Instruction or external service not implemented yet.
    Unsupported(String),
    /// Uncaught Erlang exception with a symbolic stack trace.
    Raised(Box<exceptions::Raised>),
    /// Invalid or missing module.
    Load(String),
}

impl std::fmt::Display for VmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(s) => write!(f, "unsupported: {s}"),
            Self::Raised(raised) => raised.fmt(f),
            Self::Load(s) => write!(f, "{s}"),
        }
    }
}
impl std::error::Error for VmError {}

/// Evaluation result retaining its process heap. The VM and any source argument
/// heaps must remain alive while reading a result that refers to their terms.
pub struct EvalResult {
    /// Returned Erlang term.
    pub term: Term,
    _process: EmptyProcess,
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
    /// A process of this node's runtime that no process table entry holds, set up in place
    /// by `erts_init_empty_process` (erl_init.c's `parent` process).
    pub fn new_process(&self) -> EmptyProcess {
        crate::EmptyProcess::new()
    }
}
