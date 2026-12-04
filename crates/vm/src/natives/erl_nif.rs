//! `erlang:load_nif/2` and dynamic `.so` bindings.
//!
//! Port of erts/emulator/beam/erl_nif.c, OTP-29.1.1.
//!
//! Dirty NIFs and dirty `enif_schedule_nif` continuations move the calling process
//! to the dirty scheduler pools (see [`DirtyNifJob`]).

mod api;
mod raw;

pub(crate) use api::retain_exports;

use crate::code_ix::erts_active_code_ix;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering, fence};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use arinsal_beamasm::ProcessHeader;
use arinsal_sched::{MsaccState, Pid, Scheduler, SchedulerType, erts_msacc_push_and_set_state};
use arinsal_term::ProcessHeapHandle;
use arinsal_term::{Term, TermBuilder, TermKind, VecHeap, from_owned};

use crate::module::ModuleInstance;
use crate::process::Message;
use crate::{Process, VmError};

const TRACER_FUNCTIONS: &[(&str, u8)] = &[
    ("trace", 5),
    ("enabled", 3),
    ("trace_send", 5),
    ("trace_receive", 5),
    ("trace_call", 5),
    ("trace_running_procs", 5),
    ("trace_running_ports", 5),
    ("trace_garbage_collection", 5),
    ("trace_procs", 5),
    ("trace_ports", 5),
    ("enabled_send", 3),
    ("enabled_receive", 3),
    ("enabled_call", 3),
    ("enabled_running_procs", 3),
    ("enabled_running_ports", 3),
    ("enabled_garbage_collection", 3),
    ("enabled_procs", 3),
    ("enabled_ports", 3),
];

type TracerCallbacks = HashMap<(String, u8), NifBinding>;
type TracerNifCache = HashMap<String, TracerCallbacks>;

static TRACER_CALLBACKS: OnceLock<Mutex<TracerNifCache>> = OnceLock::new();

fn tracer_callbacks() -> &'static Mutex<TracerNifCache> {
    TRACER_CALLBACKS.get_or_init(Default::default)
}

/// Drops cached callback pointers: on NIF unload (erl_nif.c:5345) and on every code index
/// commit (code_ix.c:169).
// Port of erts/emulator/beam/erl_trace.c:3553-3596 (erts_tracer_nif_clear), OTP-29.1.1.
pub(crate) fn invalidate_tracer_callbacks() {
    tracer_callbacks()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .clear();
}

fn tracer_callback(module_name: &str, function: &str, arity: u8) -> Option<NifBinding> {
    let key = module_name.to_owned();
    {
        let cache = tracer_callbacks()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(callbacks) = cache.get(&key) {
            return callbacks.get(&(function.to_owned(), arity)).cloned();
        }
    }

    // Port of erts/emulator/beam/erl_trace.c:3017-3060 (load_tracer_nif), OTP-29.1.1: the
    // callbacks are the `ErlNifFunc`s of the library loaded into the module's current instance
    // (`erts_nif_get_funcs(instance->nif)`), matched by name and arity.
    let mut callbacks = HashMap::new();
    let current = crate::module::erts_get_module(module_name, erts_active_code_ix())
        .and_then(crate::module::Module::curr);
    if let Some(lib) = current.and_then(ModuleInstance::nif) {
        for (name, arity, fptr, _) in lib.library.functions() {
            if !TRACER_FUNCTIONS
                .iter()
                .any(|&(wanted, wanted_arity)| name == wanted && arity == u32::from(wanted_arity))
            {
                continue;
            }
            let Ok(arity) = u8::try_from(arity) else {
                continue;
            };
            callbacks.insert(
                (name.clone(), arity),
                NifBinding {
                    lib: Arc::clone(&lib),
                    arity: u32::from(arity),
                    fptr,
                },
            );
        }
    }
    if !callbacks.contains_key(&("trace".to_owned(), 5))
        || !callbacks.contains_key(&("enabled".to_owned(), 3))
    {
        return None;
    }
    let selected = callbacks.get(&(function.to_owned(), arity)).cloned();
    tracer_callbacks()
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(key, callbacks);
    selected
}

/// A NIF library bound to one module instance by `load_nif`.
// Port of erts/emulator/beam/erl_nif.c:93-124 (struct erl_module_nif), OTP-29.1.1. The `Arc`
// count plays `refc`: the code patched with the library's [`NifBinding`]s and the module
// instance refer to the struct. `dynlib_refc` counts the module
// instance and every ongoing dirty call or scheduled continuation; when it reaches zero the
// library is closed (`unload` runs), whatever still refers to the struct.
#[repr(C)]
pub(crate) struct ModuleNif {
    library: arinsal_nif::ErtsModuleNif,
    dynlib_refc: std::sync::atomic::AtomicUsize,
    /// `ERTS_MOD_NIF_FLG_LOADING` until every function is published: callers then wait for
    /// the publication, as `call_nif_early` does.
    publishing: std::sync::atomic::AtomicBool,
    /// The schedulers that run the aux work closing the library.
    scheduler: Weak<Scheduler<Process>>,
    /// `finish` under `load_mtx`: the stubs of a load whose finishers have not all run.
    finish: Mutex<Option<ErtsNifFinish>>,
    /// `lib->barrier` of erl_nif.c: the later-op node of each load-nif code barrier.
    barrier: crate::code_ix::ErtsCodeBarrier,
}
const _: () = assert!(std::mem::offset_of!(ModuleNif, library) == 0);

impl ModuleNif {
    fn function(&self, index: usize) -> Option<&arinsal_nif::NifFunction> {
        self.library.function(index)
    }

    /// Drop one `dynlib_refc` reference; the last one closes the library.
    // Port of erts/emulator/beam/erl_nif.c:3362-3368 (nfunc_cleanup_nif_mod) and 5369-5370
    // (erts_unload_nif), OTP-29.1.1.
    fn dynlib_deref(self: &Arc<Self>) {
        if self
            .dynlib_refc
            .fetch_sub(1, std::sync::atomic::Ordering::AcqRel)
            == 1
        {
            close_dynlib(Arc::clone(self));
        }
    }
}

/// The `dynlib_refc` of a library as seen by its resource types.
struct ModuleRefs(Arc<ModuleNif>);

impl arinsal_nif::LibraryRefs for ModuleRefs {
    fn dynlib_inc(&self) {
        self.0
            .dynlib_refc
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
    }

    fn dynlib_dec(&self) {
        self.0.dynlib_deref();
    }
}

/// Close a library whose last `dynlib_refc` reference is gone: the unload callbacks run as aux
/// work of the calling normal scheduler, or of the first one when called elsewhere.
// Port of erts/emulator/beam/erl_nif.c:2542-2557 (close_dynlib) and 2559-2618
// (close_dynlib_aux, really_close_dynlib), OTP-29.1.1. Arinsal does not seize the code
// modification permission for it.
fn close_dynlib(lib: Arc<ModuleNif>) {
    raw::uninstall_on_halt_callback(&lib);
    let Some(scheduler) = lib.scheduler.upgrade() else {
        lib.library.close();
        return;
    };
    let sched_ix = arinsal_erts_process::current_normal_scheduler().map_or(0, |ix| ix + 1);
    scheduler.erts_schedule_misc_aux_work(sched_ix, move || lib.library.close());
}

/// `erts_nif_call_tab` with `erts_nif_call_tab_lock`: the stub of every function of a library
/// being loaded, keyed by its `code_info_ptr`. `erts_call_nif_early` reads it until the
/// `call_nif` code is in place.
// Port of erts/emulator/beam/erl_nif.c:4654-4700 (erts_nif_call_tab, nif_call_hash,
// nif_call_cmp, nif_call_table_init), OTP-29.1.1.
static ERTS_NIF_CALL_TAB: std::sync::LazyLock<std::sync::RwLock<HashMap<usize, usize>>> =
    std::sync::LazyLock::new(|| std::sync::RwLock::new(HashMap::with_capacity(100)));

/// One function of a library being loaded: the `ErtsCodeInfo` it replaces and the
/// `call_nif` code `beamasm_emit_call_nif` built for it.
// Port of erts/emulator/beam/erl_nif.c:4628-4641 (ErtsNifBeamStub), OTP-29.1.1.
#[repr(C)]
pub(crate) struct ErtsNifBeamStub {
    code_info_ptr: usize,
    /// `info` (the `ErtsCodeInfo`) followed by `code.call_nif`.
    info: [u8; FUNC_INFO_BYTES + NIF_STUB_CODE_BYTES],
}

use arinsal_beamasm::common::beam_asm_h::{FUNC_INFO_BYTES, NIF_STUB_CODE_BYTES};

impl ErtsNifBeamStub {
    /// `&bs->code` of the stub at `stub`: the phony `I` that `call_nif_shared` reads the
    /// `call_nif` operands from.
    fn code_at(stub: usize) -> usize {
        stub + std::mem::offset_of!(ErtsNifBeamStub, info) + FUNC_INFO_BYTES
    }
}

/// The stubs of a library being loaded and the code they patch (`lib->finish` with
/// `lib->mi_copy`).
// Port of erts/emulator/beam/erl_nif.c:4643-4646 (ErtsNifFinish), OTP-29.1.1.
pub(crate) struct ErtsNifFinish {
    version: Arc<crate::beamasm_integration::CompiledVersion>,
    #[allow(clippy::vec_box)] // erts_call_nif_early hands out addresses into the stubs.
    beam_stubv: Vec<Box<ErtsNifBeamStub>>,
}

/// A tracer callback's direct `ErlNifFunc` and its module lifetime.
// Port of erts/emulator/beam/erl_trace.c:3017-3060 (load_tracer_nif), OTP-29.1.1.
#[derive(Clone)]
pub(crate) struct NifBinding {
    lib: Arc<ModuleNif>,
    arity: u32,
    fptr: arinsal_nif::NifFn,
}

impl NifBinding {
    /// Invoke the callback synchronously with the process's heap.
    // Port of erts/emulator/beam/erl_nif.c:5417-5473 (erts_nif_call_function, p != NULL), OTP-29.1.1.
    fn call(
        &self,
        c_p: *mut Process,
        args: &[Term],
        tracee: *const std::ffi::c_void,
    ) -> Option<Term> {
        let lib = &self.lib;
        // Port of erts/emulator/beam/erl_nif.c:5109-5122 (erts_call_nif_early), OTP-29.1.1: a
        // function reached while its library is being published waits until every function of
        // the library is.
        if lib.publishing.load(std::sync::atomic::Ordering::Acquire) {
            drop(
                ERTS_NIF_CALL_TAB
                    .read()
                    .unwrap_or_else(|poison| poison.into_inner()),
            );
        }
        if args.len() != self.arity as usize {
            return None;
        }
        let mut argv = [Term::NIL; 5];
        argv[..args.len()].copy_from_slice(args);
        let current = CurrentNif {
            proc: c_p,
            reg: argv.as_mut_ptr(),
            reg_len: args.len(),
        };
        let saved = crate::natives::raw::save_nif_heap(c_p);
        let mut env = raw::erts_pre_nif(c_p, lib, tracee);
        let value = with_current_nif(current, || {
            lib.library
                .call(&mut env, self.fptr, (current.reg, args.len()))
        });
        erts_post_nif(&mut env);
        let exception = env.exception_thrown();
        crate::natives::raw::restore_nif_heap(c_p, saved);
        (!exception && !value.is_non_value()).then_some(value)
    }

    /// Run a tracer callback with no process: `env->proc` is the phony one, so
    /// `enif_self` fails, `enif_send` has no sender and nothing is built on a process heap.
    // Port of erts/emulator/beam/erl_nif.c:5469-5482 (erts_nif_call_function, `p == NULL`),
    // OTP-29.1.1.
    fn call_noproc(&self, args: &[Term], tracee: *const std::ffi::c_void) -> Option<Term> {
        if args.len() != self.arity as usize {
            return None;
        }
        let current = CurrentNif {
            proc: std::ptr::null_mut(),
            reg: std::ptr::null_mut(),
            reg_len: 0,
        };
        let value = with_current_nif(current, || {
            self.lib
                .library
                .call_noproc((self.fptr, args.as_ptr(), args.len()), tracee)
        });
        (!value.is_non_value()).then_some(value)
    }
}

/// `esdp->current_nif` with `esdp->registers`: the NIF call running on this thread, which
/// `enif_schedule_nif` and the scheduling wrappers find through `execution_state`.
#[derive(Clone, Copy)]
pub(crate) struct CurrentNif {
    /// `env->proc`: the executing process, the dirty shadow, or null for a phony process.
    proc: *mut Process,
    /// `esdp->registers->x_reg_array`.
    reg: *mut Term,
    reg_len: usize,
}

// Port of erts/emulator/beam/erl_nif.c:180-203 (execution_state), OTP-29.1.1.
fn execution_state(env: *const arinsal_nif::ErlNifEnv) -> *mut Process {
    real_process(raw::env_process(env))
}

fn real_process(proc: *mut Process) -> *mut Process {
    crate::raw::dirty_shadow::shadow_process_link(proc).map_or(proc, |next| next.as_ptr())
}
/// `erts_get_scheduler_data()->current_nif`; `None` off a scheduler thread.
pub(super) fn current_nif() -> Option<CurrentNif> {
    arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
        arinsal_sched::erts_sched_registers(esdp).current_nif.get()
    })
    .flatten()
}

/// Read the state of the process executing the current NIF, following a dirty shadow's
/// `next` link to its real process as `enif_is_current_process_alive` does in erts.
// Port of erts/emulator/beam/erl_nif.c (enif_is_current_process_alive), OTP-29.1.1.
pub(crate) fn current_process_exiting() -> bool {
    current_nif().is_some_and(|current| {
        let c_p = real_process(current.proc);
        !c_p.is_null() && crate::raw::dirty_shadow::process_is_exiting(c_p)
    })
}

/// Run `call` with `current` as `esdp->current_nif`, restoring the previous value after it
/// (erts_pre_nif / erts_post_nif, erl_nif.c).
fn with_current_nif<R>(current: CurrentNif, call: impl FnOnce() -> R) -> R {
    let saved = arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
        arinsal_sched::erts_sched_registers(esdp)
            .current_nif
            .replace(Some(current))
    });
    let result = call();
    if let Some(saved) = saved {
        arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
            arinsal_sched::erts_sched_registers(esdp)
                .current_nif
                .set(saved);
        });
    }
    result
}

/// The NIF part of `beam_jit_call_nif`: `fp` of library `nif_mod` with the arguments in `reg`.
/// An exception or a TRAP (`enif_schedule_nif`) returns `THE_NON_VALUE` with `c_p->freason`
/// set.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:623-677 (beam_jit_call_nif: erts_pre_nif
// with `NifMod`, `(*fp)(&env, arity, reg)`, `exception_thrown` -> THE_NON_VALUE,
// erts_post_nif), OTP-29.1.1.
pub(crate) fn beam_jit_call_nif(
    c_p: *mut Process,
    (fp, nif_mod): (usize, usize),
    reg: *mut Term,
    arity: usize,
) -> Term {
    let Some(fptr) = crate::natives::raw::nif_fptr(fp) else {
        if let Some(exc) = crate::raw::beam_common_ffi::exception_fields(c_p.cast()) {
            exc.freason = arinsal_term::exc::EXC_BADARG;
        }
        return Term::NON_VALUE;
    };
    let lib = crate::natives::raw::nif_mod(nif_mod);
    let current = CurrentNif {
        proc: c_p,
        reg,
        reg_len: arinsal_beamasm::ERTS_X_REGS_ALLOCATED,
    };
    let mut env = raw::erts_pre_nif(c_p, &lib, std::ptr::null());
    // ERTS_UNREQ_PROC_MAIN_LOCK affects only the lock checker (beam_common.h:103).
    // MAIN stays held as the NIF calls back into runtime operations.
    let result = with_current_nif(current, || lib.library.call(&mut env, fptr, (reg, arity)));
    erts_post_nif(&mut env);
    debug_assert!(!env.exiting);
    if env.exception_thrown() {
        return Term::NON_VALUE;
    }
    result
}

// Port of erts/emulator/beam/erl_nif.c:350-355 (erts_post_nif), OTP-29.1.1.
fn erts_post_nif(env: &mut arinsal_nif::ErlNifEnv) {
    env.flush_env();
    env.free_tmp_objs();
    let c_p = raw::env_process(env);
    env.exiting = crate::raw::dirty_shadow::process_is_exiting(c_p);
}

/// Unload the NIF library bound to the old module instance.
// Port of erts/emulator/beam/beam_bif_load.c:2254-2258 (purge complete) and
// erts/emulator/beam/erl_nif.c:5334-5373 (erts_unload_nif), OTP-29.1.1: purging a code
// instance drops its `dynlib_refc` reference; the library closes once no dirty call or
// scheduled continuation of it is left.
pub(crate) fn unload_nif(lib: Arc<ModuleNif>) {
    invalidate_tracer_callbacks();
    release_beam_stubs(&lib);
    lib.library.unload_resource_types();
    lib.dynlib_deref();
}

/// Name and arity of the module instance's NIFs, in the order of its library entry.
// Port of erts/emulator/beam/erl_nif.c:5406-5411 (erts_nif_get_funcs), OTP-29.1.1.
pub(crate) fn instance_nif_functions(instance: &ModuleInstance) -> Option<Vec<(String, u32)>> {
    let lib = instance.nif()?;
    Some(
        lib.library
            .functions()
            .into_iter()
            .map(|(name, arity, _, _)| (name, arity))
            .collect(),
    )
}

static SOCKET_REACTOR: OnceLock<Arc<NifSelectReactor>> = OnceLock::new();

// Port of erts/emulator/beam/erl_nif.c:77-79,130 (halt_tse and halt flags), OTP-29.1.1.
const ERTS_NIF_HALT_INFO_FLAG_BLOCK: u32 = 1 << 0;
const ERTS_NIF_HALT_INFO_FLAG_HALTING: u32 = 1 << 1;
const ERTS_NIF_HALT_INFO_FLAG_WAITING: u32 = 1 << 2;
static HALT_TSE: AtomicPtr<arinsal_thr_progress::ThreadEvent> =
    AtomicPtr::new(std::ptr::null_mut());

/// Port of erts/emulator/beam/erl_nif.c:5566-5595 (`erts_nif_notify_halt`), OTP-29.1.1.
pub(crate) fn erts_nif_notify_halt<'a>(dirty_schedulers: impl Iterator<Item = &'a AtomicU32>) {
    arinsal_nif::erts_nif_execute_on_halt();
    for info in dirty_schedulers {
        info.fetch_or(ERTS_NIF_HALT_INFO_FLAG_HALTING, Ordering::Relaxed);
    }
}

// Port of erts/emulator/beam/erl_nif.c:5602-5623 (wait_dirty_call_blocking_halt), OTP-29.1.1.
fn wait_dirty_call_blocking_halt(info: &AtomicU32, event: &arinsal_thr_progress::ThreadEvent) {
    let flags = info.load(Ordering::Acquire);
    debug_assert_ne!(flags & ERTS_NIF_HALT_INFO_FLAG_HALTING, 0);
    if flags & ERTS_NIF_HALT_INFO_FLAG_BLOCK == 0 {
        return;
    }
    let flags = info.fetch_or(ERTS_NIF_HALT_INFO_FLAG_WAITING, Ordering::SeqCst);
    if flags & ERTS_NIF_HALT_INFO_FLAG_BLOCK == 0 {
        return;
    }
    loop {
        event.reset();
        if info.load(Ordering::Acquire) & ERTS_NIF_HALT_INFO_FLAG_BLOCK == 0 {
            return;
        }
        loop {
            let result = {
                let _msacc = erts_msacc_push_and_set_state(MsaccState::Sleep);
                arinsal_thr_progress::raw::erts_tse_wait(event)
            };
            if result != libc::EINTR {
                break;
            }
        }
    }
}

/// Port of erts/emulator/beam/erl_nif.c:5626-5644 (`erts_nif_wait_calls`), OTP-29.1.1.
pub(crate) fn erts_nif_wait_calls<'a>(dirty_schedulers: impl Iterator<Item = &'a AtomicU32>) {
    let event = arinsal_thr_progress::raw::erts_tse_fetch();
    HALT_TSE.store(std::ptr::from_ref(event).cast_mut(), Ordering::Relaxed);
    for info in dirty_schedulers {
        wait_dirty_call_blocking_halt(info, event);
    }
}

fn runtime() -> Option<&'static crate::process::Runtime> {
    crate::erl_init::erts_runtime()
}

fn scheduler() -> Option<&'static Arc<Scheduler<Process>>> {
    runtime()?.scheduler().ok()
}

/// `esdp->current_process` on the calling scheduler thread.
// Port of erts/emulator/beam/erl_process.h (`erts_get_scheduler_data`), OTP-29.1.1.
fn current_scheduler_pid() -> Option<Pid> {
    arinsal_sched::erts_get_scheduler_data::<Process, _>(|esdp| {
        arinsal_sched::erts_get_current_process(esdp, |process| process.pid())
    })
    .flatten()
}

/// Initialize the one runtime's socket NIF reactor alongside the check-io poller.
pub(crate) fn init_socket_reactor() {
    let reactor = SOCKET_REACTOR.get_or_init(|| Arc::new(NifSelectReactor));
    arinsal_nif_socket::set_reactor(Some(reactor.clone()));
}

fn owned_local_pid(term: &arinsal_etf::OwnedTerm) -> Option<Pid> {
    let arinsal_etf::OwnedTerm::Pid {
        node, id, serial, ..
    } = term
    else {
        return None;
    };
    (node == "nonode@nohost").then(|| Pid::new(*id, *serial))
}

struct NifSelectReactor;

impl arinsal_nif_socket::Reactor for NifSelectReactor {
    fn self_pid(&self) -> Option<arinsal_etf::OwnedTerm> {
        let pid = current_scheduler_pid()?;
        arinsal_term::to_owned(pid.to_term()?).ok()
    }

    fn register_read(
        &self,
        fd: i32,
        pid: &arinsal_etf::OwnedTerm,
        handle: &arinsal_etf::OwnedTerm,
        reference: &arinsal_etf::OwnedTerm,
    ) -> i32 {
        api::socket_select(fd, api::SELECT_READ, handle, Some((pid, reference)))
    }

    fn register_write(
        &self,
        fd: i32,
        pid: &arinsal_etf::OwnedTerm,
        handle: &arinsal_etf::OwnedTerm,
        reference: &arinsal_etf::OwnedTerm,
    ) -> i32 {
        api::socket_select(fd, api::SELECT_WRITE, handle, Some((pid, reference)))
    }

    fn cancel(
        &self,
        fd: i32,
        read: bool,
        handle: &arinsal_etf::OwnedTerm,
        _reference: &arinsal_etf::OwnedTerm,
    ) -> i32 {
        use api::{SELECT_CANCEL, SELECT_READ, SELECT_WRITE, socket_select};
        socket_select(
            fd,
            SELECT_CANCEL | if read { SELECT_READ } else { SELECT_WRITE },
            handle,
            None,
        )
    }

    fn stop(&self, fd: i32, handle: &arinsal_etf::OwnedTerm) -> i32 {
        api::socket_select(fd, api::SELECT_STOP, handle, None)
    }

    fn monitor(
        &self,
        pid: &arinsal_etf::OwnedTerm,
        monitor: arinsal_nif::ResourceMonitor,
    ) -> Result<(), arinsal_nif::ResourceMonitor> {
        let (Some(scheduler), Some(target)) = (scheduler(), owned_local_pid(pid)) else {
            return Err(monitor);
        };
        send_resource_monitor(scheduler, target, monitor)
    }

    fn demonitor(&self, origin: arinsal_nif::ResourceMonitor) {
        erts_proc_sig_send_demonitor(origin);
    }

    fn send(&self, pid: &arinsal_etf::OwnedTerm, message: &arinsal_etf::OwnedTerm) -> bool {
        let arinsal_etf::OwnedTerm::Pid {
            node, id, serial, ..
        } = pid
        else {
            return false;
        };
        if node != "nonode@nohost" {
            return false;
        }
        let pid = Pid::new(*id, *serial);
        let Some(scheduler) = scheduler() else {
            return false;
        };
        if !scheduler.lookup(pid) {
            return false;
        }
        let mut heap = VecHeap::new();
        let Ok(term) = from_owned(message, &mut heap) else {
            return false;
        };
        let Ok(envelope) = Message::copy_from(term) else {
            return false;
        };
        let sender = current_scheduler_pid()
            .and_then(Pid::to_term)
            .unwrap_or(Term::atom(arinsal_term::atoms::UNDEFINED));
        scheduler.send(sender, pid, envelope).is_ok()
    }
}

fn alloc(error: impl std::fmt::Debug) -> VmError {
    VmError::Unsupported(format!("nif term: {error:?}"))
}

fn error_reason(c_p: *mut Process, reason: &str, message: &str) -> Result<Term, VmError> {
    let mut heap = ProcessHeapHandle(crate::natives::raw::load_nif_heap(c_p));
    let mut builder = TermBuilder::new(&mut heap);
    let mut list = Term::NIL;
    for ch in message.chars().rev() {
        let small = Term::small(ch as i64).ok_or_else(|| alloc(ch))?;
        list = builder.cons(small, list);
    }
    let inner = builder
        .tuple(&[crate::atom_cache::put(reason), list])
        .map_err(alloc)?;
    builder
        .tuple(&[Term::atom(arinsal_term::atoms::ERROR), inner])
        .map_err(alloc)
}

fn cons_pair(term: Term) -> Option<(Term, Term)> {
    if term.classify() != TermKind::List {
        return None;
    }
    // SAFETY: the caller keeps this process heap stable for the BIF call.
    unsafe { term.cons_ref() }
}

fn filename_bytes(term: Term) -> Option<Vec<u8>> {
    if term == Term::NIL {
        return Some(Vec::new());
    }
    // SAFETY: a binary view is copied before the heap can move.
    if let Some(bytes) = unsafe { term.binary_ref() } {
        return Some(bytes.bytes().to_vec());
    }
    if term.classify() != TermKind::List {
        return None;
    }
    let mut points = Vec::new();
    let mut tail = term;
    while let Some((head, next)) = cons_pair(tail) {
        let point = head.as_small()?;
        let point = u32::try_from(point).ok()?;
        points.push(char::from_u32(point)?);
        tail = next;
    }
    if tail != Term::NIL {
        return None;
    }
    let mut bytes = Vec::new();
    for ch in points {
        let mut buf = [0_u8; 4];
        bytes.extend(ch.encode_utf8(&mut buf).as_bytes());
    }
    Some(bytes)
}

/// The functions `module` declares as NIF stubs: those whose code starts with `nif_start`, or
/// `None` when the module has no `nif_start` at all, in which case any function may become a NIF.
// Port of erts/emulator/beam/erl_nif.c:4700-4704 (check_is_nifable: `!are_nifs ||
// are_nifs[func_ix]`) with `are_nifs` from erts/emulator/beam/jit/asm_load.c:651-661 (allocated
// at the first `nif_start`, NULL without one), OTP-29.1.1. The loaded module is the source, not
// a beam file on a path, so a module loaded from a binary works.
fn declared_nifs(module: &arinsal_loader::Module) -> Option<HashSet<(String, u8)>> {
    module.nif_stubs.as_ref().map(|stubs| {
        stubs
            .iter()
            .map(|(name, arity)| ((*name).to_owned(), *arity))
            .collect()
    })
}

/// `nfunc_cleanup_nif_mod`: drop the wrapper's `dynlib_refc` reference to its library.
// Port of erts/emulator/beam/erl_nif.c:3360-3375 (nfunc_cleanup_nif_mod,
// erts_nfunc_cleanup_nif_mod), OTP-29.1.1.
pub(crate) fn erts_nfunc_cleanup_nif_mod(ep: &mut crate::erl_nfunc_sched::ErtsNativeFunc) {
    let lib = crate::natives::raw::nif_mod_from_raw(std::mem::take(&mut ep.m));
    lib.dynlib_deref();
}

/// Port of erts/emulator/beam/erl_nif.c:3377-3383 (nfunc_restore), OTP-29.1.1.
fn nfunc_restore(c_p: *mut Process, ep: *mut crate::erl_nfunc_sched::ErtsNativeFunc) {
    let ep = crate::erl_nfunc_sched::nfunc_at(ep);
    crate::natives::raw::nfunc_restore_current(c_p, ep);
    erts_nfunc_cleanup_nif_mod(ep);
}

/// The wrapper `c_p->current` is the trampoline MFA of:
/// `ErtsContainerStruct(proc->current, ErtsNativeFunc, trampoline.info.mfa)`.
fn current_nfunc(c_p: *mut Process) -> *mut crate::erl_nfunc_sched::ErtsNativeFunc {
    let mfa_offset =
        std::mem::offset_of!(crate::erl_nfunc_sched::ErtsNativeFunc, trampoline.info.mfa);
    (crate::natives::raw::nfunc_current(c_p) as usize - mfa_offset) as *mut _
}

/// `execution_state(env, &c_p, NULL)` on a normal scheduler: the process of the running NIF.
fn current_proc(env: *const arinsal_nif::ErlNifEnv) -> Option<std::ptr::NonNull<Process>> {
    std::ptr::NonNull::new(execution_state(env))
}

/// `erts_atomic32_read_bset_nob(&proc->state, DIRTY_CPU_PROC | DIRTY_IO_PROC, flag)` on the
/// state word of the process running on this normal scheduler.
pub(crate) fn bset_running_dirty_psflg(c_p: &mut Process, flag: u32) {
    crate::natives::raw::bset_proc_dirty_psflg(std::ptr::from_mut(c_p), flag);
}

/// Schedule `direct_fp` (called by `call_nif` through the wrapper's trampoline, with
/// `indirect_fp` as the function it calls) as the process's next call.
// Port of erts/emulator/beam/erl_nif.c:367-404 (schedule), OTP-29.1.1.
fn schedule(
    env: *mut arinsal_nif::ErlNifEnv,
    direct_fp: usize,
    indirect_fp: usize,
    module: Option<Term>,
    func_name: Term,
    argv: (*const Term, usize),
    dirty_flag: Option<u32>,
) -> Term {
    let Some(current) = current_nif() else {
        return Term::NON_VALUE;
    };
    let instr = arinsal_term::OP_CALL_NIF_WWW;
    let c_p = raw::env_process(env);
    if c_p.is_null() {
        return Term::NON_VALUE;
    }
    match crate::raw::dirty_shadow::shadow_process_link(c_p) {
        None => schedule_locked(
            (env, current),
            c_p,
            instr,
            direct_fp,
            indirect_fp,
            module,
            func_name,
            argv,
            dirty_flag,
        ),
        Some(next) => crate::raw::dirty_shadow::with_main_lock(next, |c_p| {
            schedule_locked(
                (env, current),
                c_p,
                instr,
                direct_fp,
                indirect_fp,
                module,
                func_name,
                argv,
                dirty_flag,
            )
        }),
    }
}

/// Schedule the wrapper while `c_p`'s MAIN lock is held, as `erl_nif.c:schedule` requires.
// Port of erts/emulator/beam/erl_nif.c:367-404 (schedule), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn schedule_locked(
    (env, current): (*mut arinsal_nif::ErlNifEnv, CurrentNif),
    c_p: *mut Process,
    instr: usize,
    direct_fp: usize,
    indirect_fp: usize,
    module: Option<Term>,
    func_name: Term,
    argv: (*const Term, usize),
    dirty_flag: Option<u32>,
) -> Term {
    // erts_inspect_frame(c_p->stop, &caller): the continuation on top of the stack.
    let caller = crate::natives::raw::nfunc_caller(c_p);
    let mfa = crate::natives::raw::nfunc_current(c_p);
    let arity = crate::natives::raw::code_mfa(mfa as usize).arity;
    let nep =
        crate::erl_nfunc_sched::erts_get_proc_nfunc(crate::natives::raw::nfunc_psd(c_p), arity)
            .as_ptr();
    if let Some(flag) = dirty_flag {
        crate::natives::raw::bset_proc_dirty_psflg(c_p, flag);
    }
    let proc = raw::env_process(env);
    if proc == c_p {
        crate::natives::raw::erts_vbump_all_reds(c_p);
    }
    let saved = crate::erl_nfunc_sched::nfunc_argv(nep);
    let used_proc = crate::natives::raw::used_proc(proc);
    crate::erl_nfunc_sched::erts_nfunc_schedule(
        crate::erl_nfunc_sched::nfunc_at(nep),
        Some((
            saved,
            crate::natives::raw::code_mfa(mfa as usize),
            caller,
            mfa,
        )),
        used_proc,
        (current.reg, current.reg_len),
        (instr, direct_fp, indirect_fp),
        (
            module.unwrap_or_else(|| {
                crate::native_hooks::from_raw(crate::natives::raw::code_mfa(mfa as usize).module)
            }),
            func_name,
        ),
        argv,
    );
    let ep = crate::erl_nfunc_sched::nfunc_at(nep);
    if ep.m == 0 {
        // First time this call is scheduled: erts_refc_inc(&env->mod_nif->dynlib_refc, 2).
        let lib = crate::natives::raw::nif_mod(raw::env_module_nif(env));
        lib.dynlib_refc
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        ep.m = Arc::into_raw(lib) as usize;
    }
    Term::NON_VALUE
}

/// NIF execution wrapper used by `enif_schedule_nif` for regular NIFs: it calls the actual
/// NIF, restores the original NIF MFA once it is done, and returns the NIF result.
// Port of erts/emulator/beam/erl_nif.c:3485-3537 (execute_nif), OTP-29.1.1.
extern "C" fn execute_nif(
    env: *mut arinsal_nif::ErlNifEnv,
    argc: std::ffi::c_int,
    argv: *const Term,
) -> Term {
    let Some(proc) = current_proc(env) else {
        return Term::NON_VALUE;
    };
    let proc = proc.as_ptr();
    let ep = current_nfunc(proc);
    let fp = crate::erl_nfunc_sched::nfunc_at(ep).func;
    let result = crate::natives::raw::call_nif_fn(fp, env, argc, argv);
    let freason = crate::raw::beam_common_ffi::exception_fields(proc.cast())
        .expect("the running NIF has exception fields")
        .freason;
    if !result.is_non_value() || freason != arinsal_term::exc::TRAP {
        // Done (not rescheduled).
        if arinsal_nif::enif_has_pending_exception(env, std::ptr::null_mut()) == 0 {
            nfunc_restore(proc, ep);
        } else {
            erts_nfunc_cleanup_nif_mod(crate::erl_nfunc_sched::nfunc_at(ep));
            // Restore the original info for the error and clear the wrapper in handle_error().
            crate::raw::beam_common_ffi::exception_fields(proc.cast())
                .expect("the running NIF has exception fields")
                .freason |= arinsal_term::exc::EXF_RESTORE_NFUNC;
        }
    }
    result
}

/// Finalize a dirty NIF call on the normal scheduler the process returned to.
// Port of erts/emulator/beam/erl_nif.c:3385-3407 (dirty_nif_finalizer), OTP-29.1.1.
extern "C" fn dirty_nif_finalizer(
    env: *mut arinsal_nif::ErlNifEnv,
    _argc: std::ffi::c_int,
    argv: *const Term,
) -> Term {
    let Some(proc) = current_proc(env) else {
        return Term::NON_VALUE;
    };
    let proc = proc.as_ptr();
    let result = crate::natives::raw::nif_argv(argv, 1)[0];
    let ep = crate::erl_nfunc_sched::get_nfunc_trap_wrapper(crate::natives::raw::nfunc_psd(proc))
        .expect("dirty_nif_finalizer with a wrapper")
        .as_ptr();
    nfunc_restore(proc, ep);
    result
}

/// Finalize a dirty NIF call that raised an exception.
// Port of erts/emulator/beam/erl_nif.c:3409-3433 (dirty_nif_exception), OTP-29.1.1.
extern "C" fn dirty_nif_exception(
    env: *mut arinsal_nif::ErlNifEnv,
    _argc: std::ffi::c_int,
    argv: *const Term,
) -> Term {
    let Some(proc) = current_proc(env) else {
        return Term::NON_VALUE;
    };
    let proc = proc.as_ptr();
    let exception = crate::natives::raw::nif_argv(argv, 1)[0];
    let ep = crate::erl_nfunc_sched::get_nfunc_trap_wrapper(crate::natives::raw::nfunc_psd(proc))
        .expect("dirty_nif_exception with a wrapper");
    erts_nfunc_cleanup_nif_mod(ep.get_mut());
    let ret = arinsal_nif::enif_raise_exception(env, exception);
    // Restore the original info for the error and clear the wrapper in handle_error().
    crate::raw::beam_common_ffi::exception_fields(proc.cast())
        .expect("the running NIF has exception fields")
        .freason |= arinsal_term::exc::EXF_RESTORE_NFUNC;
    ret
}

/// Schedules the dirty NIF of the function the process was called through on a dirty
/// scheduler: the `call_nif` code of a dirty NIF calls these as its normal function.
// Port of erts/emulator/beam/erl_nif.c:3435-3483 (static_schedule_dirty_nif,
// static_schedule_dirty_io_nif, static_schedule_dirty_cpu_nif), OTP-29.1.1: `current` points
// into code laid out like an `ErtsNativeFunc`, whose `func` is the dirty NIF.
fn static_schedule_dirty_nif(
    env: *mut arinsal_nif::ErlNifEnv,
    dirty_psflg: u32,
    argc: std::ffi::c_int,
    argv: *const Term,
) -> Term {
    let Some(proc) = current_proc(env) else {
        return Term::NON_VALUE;
    };
    let current = crate::natives::raw::nfunc_current(proc.as_ptr()) as usize;
    let mfa = crate::natives::raw::code_mfa(current);
    let fp = crate::erl_nfunc_sched::container_func(current);
    schedule(
        env,
        fp,
        0,
        Some(crate::native_hooks::from_raw(mfa.module)),
        crate::native_hooks::from_raw(mfa.function),
        (argv, argc.max(0) as usize),
        Some(dirty_psflg),
    )
}

extern "C" fn static_schedule_dirty_io_nif(
    env: *mut arinsal_nif::ErlNifEnv,
    argc: std::ffi::c_int,
    argv: *const Term,
) -> Term {
    static_schedule_dirty_nif(env, arinsal_sched::psflg::DIRTY_IO_PROC, argc, argv)
}

extern "C" fn static_schedule_dirty_cpu_nif(
    env: *mut arinsal_nif::ErlNifEnv,
    argc: std::ffi::c_int,
    argv: *const Term,
) -> Term {
    static_schedule_dirty_nif(env, arinsal_sched::psflg::DIRTY_CPU_PROC, argc, argv)
}

/// `MAX_ARG` (erl_vm.h).
const MAX_ARG: std::ffi::c_int = 255;

/// Port of erts/emulator/beam/erl_nif.c:3539-3583 (enif_schedule_nif), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_schedule_nif(
    env: *mut arinsal_nif::ErlNifEnv,
    fun_name: *const std::ffi::c_char,
    flags: std::ffi::c_int,
    fp: Option<arinsal_nif::NifFn>,
    argc: std::ffi::c_int,
    argv: *const Term,
) -> Term {
    if !(0..=MAX_ARG).contains(&argc) {
        return arinsal_nif::enif_make_badarg(env);
    }
    let fun_name_atom = arinsal_nif::enif_make_atom(env, fun_name);
    if arinsal_nif::enif_is_exception(env, fun_name_atom) != 0 {
        return fun_name_atom;
    }
    if current_nif().is_none() {
        // `scheduler == 0`: not called from a NIF of a process.
        return arinsal_nif::enif_make_badarg(env);
    }
    let fp = fp.map_or(0, |fp| fp as usize);
    let dirty_bits =
        arinsal_nif::ERL_NIF_DIRTY_JOB_IO_BOUND | arinsal_nif::ERL_NIF_DIRTY_JOB_CPU_BOUND;
    let flags = flags as u32;
    if flags == 0 {
        schedule(
            env,
            execute_nif as *const () as usize,
            fp,
            None,
            fun_name_atom,
            (argv, argc as usize),
            None,
        )
    } else if flags & !dirty_bits == 0 {
        let flag = if flags == arinsal_nif::ERL_NIF_DIRTY_JOB_CPU_BOUND {
            arinsal_sched::psflg::DIRTY_CPU_PROC
        } else {
            arinsal_sched::psflg::DIRTY_IO_PROC
        };
        schedule(
            env,
            fp,
            0,
            None,
            fun_name_atom,
            (argv, argc as usize),
            Some(flag),
        )
    } else {
        arinsal_nif::enif_make_badarg(env)
    }
}

/// A dirty NIF call taken by a dirty scheduler: the wrapper's `dfunc` with the argument
/// registers, run without the process.
// Port of erts/emulator/beam/erl_nif.c:425-520 (erts_call_dirty_nif), OTP-29.1.1.
pub(crate) struct DirtyNifJob {
    lib: Arc<ModuleNif>,
    dirty_nif: arinsal_nif::NifFn,
    arity: usize,
}

impl DirtyNifJob {
    /// The job for the call at `c_p->i` (a wrapper trampoline) with arguments `args`.
    pub(crate) fn new(i: usize) -> Self {
        let nep = crate::erl_nfunc_sched::i_beam_op_to_nfunc(i);
        let ep = crate::erl_nfunc_sched::nfunc_at(nep);
        let arity = ep.trampoline.info.mfa.arity;
        let lib = crate::natives::raw::nif_mod(ep.m);
        Self {
            lib,
            dirty_nif: crate::natives::raw::nif_fptr(ep.trampoline.dfunc)
                .expect("a dirty NIF trampoline has a native function"),
            arity,
        }
    }

    /// Prepare the shadow environment and publish it before releasing MAIN.
    // Port of erts/emulator/beam/erl_nif.c:451-468 (erts_call_dirty_nif), OTP-29.1.1.
    pub(crate) fn prepare(
        self,
        c_p: &mut crate::process::CP<'_>,
        esdp: &crate::process::SchedulerData,
    ) -> arinsal_sched::DirtyJob<Process> {
        use arinsal_sched::psflg;
        let mut env = raw::erts_pre_nif(c_p.as_ptr(), &self.lib, std::ptr::null());
        let shadow = Box::into_raw(crate::erl_nfunc_sched::erts_make_dirty_shadow_proc(
            esdp, c_p,
        ));
        crate::raw::dirty_shadow::bind_dirty_nif(
            shadow,
            &mut env,
            crate::proc_create::raw::code_i(c_p),
        );
        c_p.state().fetch_and(
            !(psflg::DIRTY_CPU_PROC | psflg::DIRTY_IO_PROC),
            Ordering::SeqCst,
        );
        let current = crate::process::erts_dirty_sched_x_reg_array(|reg| CurrentNif {
            proc: shadow,
            reg: reg.as_mut_ptr(),
            reg_len: reg.len(),
        });
        assert!(esdp.current_nif.replace(Some(current)).is_none());
        Box::new(move |esdp| {
            let result = erts_call_dirty_nif(
                esdp,
                &self.lib.library,
                &mut env,
                self.dirty_nif,
                (current.reg, self.arity),
            );
            Box::new(crate::dirty::DirtyDone::Nif(result, env, shadow))
        })
    }
}

// Port of erts/emulator/beam/erl_nif.c:400-406 (eternal_sleep), OTP-29.1.1.
#[inline(never)]
fn eternal_sleep() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(1000));
    }
}

// Port of erts/emulator/beam/erl_nif.c:409-419 (handle_halting_unblocked_halt), OTP-29.1.1.
#[inline(never)]
fn handle_halting_unblocked_halt(flags: u32) -> ! {
    if flags & ERTS_NIF_HALT_INFO_FLAG_WAITING != 0 {
        fence(Ordering::SeqCst);
        raw::signal_halt_tse(&HALT_TSE);
    }
    eternal_sleep()
}

// Port of erts/emulator/beam/erl_nif.c:468-497 (erts_call_dirty_nif, with MAIN unlocked),
// OTP-29.1.1.
fn erts_call_dirty_nif(
    esdp: &crate::process::ErtsSchedulerData,
    library: &arinsal_nif::ErtsModuleNif,
    env: &mut arinsal_nif::ErlNifEnv,
    fptr: arinsal_nif::NifFn,
    args: (*const Term, usize),
) -> Term {
    if !library.delays_halt() {
        return library.call(env, fptr, args);
    }
    let info = &esdp.dirty_nif_halt_info;
    if let Err(flags) = info.compare_exchange(
        0,
        ERTS_NIF_HALT_INFO_FLAG_BLOCK,
        Ordering::Relaxed,
        Ordering::Relaxed,
    ) {
        debug_assert_eq!(
            flags & !ERTS_NIF_HALT_INFO_FLAG_WAITING,
            ERTS_NIF_HALT_INFO_FLAG_HALTING
        );
        eternal_sleep();
    }
    let result = library.call(env, fptr, args);
    let flags = info.fetch_and(!ERTS_NIF_HALT_INFO_FLAG_BLOCK, Ordering::Release);
    if flags & ERTS_NIF_HALT_INFO_FLAG_HALTING != 0 {
        debug_assert_eq!(
            flags & !ERTS_NIF_HALT_INFO_FLAG_WAITING,
            ERTS_NIF_HALT_INFO_FLAG_BLOCK | ERTS_NIF_HALT_INFO_FLAG_HALTING
        );
        handle_halting_unblocked_halt(flags);
    }
    debug_assert_eq!(flags, ERTS_NIF_HALT_INFO_FLAG_BLOCK);
    result
}

/// Clear the scheduler's NIF environment after reacquiring the real process's MAIN.
// Port of erts/emulator/beam/erl_nif.c:499-505 (erts_call_dirty_nif), OTP-29.1.1.
pub(crate) fn clear_dirty_nif(
    esdp: &crate::process::SchedulerData,
    c_p: &crate::process::CP<'_>,
    shadow: *mut Process,
) {
    let current = esdp.current_nif.take().expect("a dirty NIF is running");
    debug_assert_eq!(current.proc, shadow);
    debug_assert_eq!(real_process(current.proc), c_p.as_ptr());
}

/// The part of `erts_call_dirty_nif` after the call, with the process locked again:
/// schedule `dirty_nif_finalizer` or `dirty_nif_exception`, or take the call the NIF
/// rescheduled, into `c_p->i`, `c_p->arity` and the argument registers.
// Port of erts/emulator/beam/erl_nif.c:499-549 (erts_call_dirty_nif), OTP-29.1.1.
pub(crate) fn erts_call_dirty_nif_finish(
    c_p: &mut crate::process::CP<'_>,
    shadow: *mut Process,
    env: &mut arinsal_nif::ErlNifEnv,
    result: Term,
    reg: &mut [Term],
) {
    let atom = |name: &str| {
        Term::atom(
            arinsal_term::global_atoms()
                .intern(name)
                .expect("dirty NIF atom"),
        )
    };
    let freason = env.process_heap().abi.exc.freason;
    if !env.exception_thrown() && result.is_non_value() && freason != arinsal_term::exc::TRAP {
        arinsal_nif::enif_raise_exception(env, atom("badreturn"));
    }
    let shadow = &mut crate::natives::raw::shadow_heap(shadow).abi;
    let (fp, name, value) = if env.exception_thrown() {
        (
            dirty_nif_exception as *const () as usize,
            "dirty_nif_exception",
            crate::native_hooks::from_raw(shadow.exc.fvalue),
        )
    } else if !result.is_non_value() {
        (
            dirty_nif_finalizer as *const () as usize,
            "dirty_nif_finalizer",
            result,
        )
    } else {
        crate::raw::dirty_shadow::dirty_continuation(c_p, shadow.i, shadow.arity);
        return;
    };
    let psd = crate::proc_create::raw::psd(c_p);
    let nep = crate::erl_nfunc_sched::nfunc_trap_wrapper(psd)
        .expect("the running NIF has a native trampoline")
        .as_ptr();
    crate::erl_nfunc_sched::erts_nfunc_schedule(
        crate::erl_nfunc_sched::nfunc_at(nep),
        None,
        crate::erl_nfunc_sched::UsedProc {
            i: &mut shadow.i,
            arity: &mut shadow.arity,
            // `env.proc` is the shadow process: its TRAP stays there; only `i` and `arity`
            // move to `c_p`.
            freason: &mut shadow.exc.freason,
        },
        (reg.as_mut_ptr(), reg.len()),
        (arinsal_term::OP_CALL_NIF_WWW, fp, 0),
        (atom("erts_internal"), atom(name)),
        (&value as *const Term, 1),
    );
    crate::raw::dirty_shadow::dirty_continuation(c_p, shadow.i, shadow.arity);
}
/// Invoke one patched tracer NIF synchronously: on `c_p`'s environment when the traced
/// process itself reports the event, with no process (null) for `enabled` callbacks and
/// for events reported about a process, which may be running a dirty NIF.
// Port of erts/emulator/beam/erl_trace.c:3181-3250 (send_to_tracer_nif_raw) and
// :3270-3290 (call_enabled_tracer: `erts_nif_call_function(NULL, NULL, ...)`), OTP-29.1.1.
pub(crate) fn invoke_tracer(
    c_p: Option<std::ptr::NonNull<Process>>,
    tracee: Option<&crate::erl_process::Process<Process>>,
    module: &str,
    function: &str,
    specialized: Option<&str>,
    args: &[Term],
) -> Option<Term> {
    let tracee = tracee.map_or(std::ptr::null(), |p| std::ptr::from_ref(p).cast());
    let arity = u8::try_from(args.len()).ok()?;
    let native = specialized
        .and_then(|specialized| tracer_callback(module, specialized, arity))
        .or_else(|| tracer_callback(module, function, arity))?;
    match c_p {
        Some(c_p) => native.call(c_p.as_ptr(), args, tracee),
        None => native.call_noproc(args, tracee),
    }
}

pub(crate) fn has_tracer_nifs(module_name: &str) -> bool {
    tracer_callback(module_name, "enabled", 3).is_some()
        && tracer_callback(module_name, "trace", 5).is_some()
}

fn nif_open_error(
    process: *mut Process,
    path: &[u8],
    error: arinsal_nif::NifError,
) -> Result<Term, VmError> {
    let message = match error {
        arinsal_nif::NifError::Link(detail) => {
            let text = if detail
                .as_bytes()
                .windows(path.len())
                .any(|window| window == path)
            {
                format!("Failed to load NIF library: '{detail}'")
            } else {
                format!(
                    "Failed to load NIF library {}: '{detail}'",
                    String::from_utf8_lossy(path)
                )
            };
            return error_reason(process, "load_failed", &text);
        }
        arinsal_nif::NifError::MissingInit(detail) => {
            format!("Failed to find library init function: '{detail}'")
        }
        arinsal_nif::NifError::BadLibrary(detail) => detail,
        arinsal_nif::NifError::LoadRejected(code) => {
            return error_reason(
                process,
                "load",
                &format!("Library load-call unsuccessful ({code})."),
            );
        }
        arinsal_nif::NifError::UpgradeUnsupported => {
            return error_reason(
                process,
                "upgrade",
                "Upgrade not supported by this NIF library.",
            );
        }
        arinsal_nif::NifError::UpgradeRejected(code) => {
            return error_reason(
                process,
                "upgrade",
                &format!("Library upgrade-call unsuccessful ({code})."),
            );
        }
    };
    error_reason(process, "bad_lib", &message)
}

// Port of erts/emulator/beam/erl_nif.c:4840-4899 (erts_load_nif: resolve the stubs
// through this_mi->code_hdr->functions), OTP-29.1.1.
fn validate_image(
    module: &arinsal_loader::Module,
    version: &crate::beamasm_integration::CompiledVersion,
    caller: &str,
    image: &arinsal_nif::NifImage,
) -> Result<Vec<usize>, String> {
    let declared = declared_nifs(module);
    let mut seen = HashSet::new();
    let mut code_infos = Vec::with_capacity(image.functions().len());
    for function in image.functions() {
        let atom = arinsal_term::global_atoms().get(&function.name);
        let (Some(atom), Ok(arity)) = (atom, u8::try_from(function.arity)) else {
            return Err(format!(
                "Function not found {caller}:{}/{}",
                function.name, function.arity
            ));
        };
        let index = get_func_ix(version.code_header(), atom, arity).ok_or_else(|| {
            format!(
                "Function not found {caller}:{}/{}",
                function.name, function.arity
            )
        })?;
        let ci = version
            .function(index)
            .expect("resolved NIF function index");
        if declared
            .as_ref()
            .is_some_and(|declared| !declared.contains(&(function.name.clone(), arity)))
        {
            return Err(format!(
                "Function not declared as nif {caller}:{}/{}",
                function.name, function.arity
            ));
        }
        if !matches!(function.flags, 0..=2) {
            return Err(format!(
                "Illegal flags field value {} for NIF {caller}:{}/{}",
                function.flags, function.name, function.arity
            ));
        }
        if !seen.insert(ci) {
            return Err(format!(
                "Duplicate NIF entry for {caller}:{}/{}",
                function.name, function.arity
            ));
        }
        code_infos.push(ci);
    }
    Ok(code_infos)
}

// Port of erts/emulator/beam/erl_nif.c:4840-4942 (erts_load_nif, beamasm_emit_call_nif and
// erts_nif_call_tab), OTP-29.1.1.
fn prepare_stubs(
    version: Arc<crate::beamasm_integration::CompiledVersion>,
    lib: &Arc<ModuleNif>,
    code_infos: &[usize],
) -> Result<(), VmError> {
    let mut beam_stubv = Vec::with_capacity(code_infos.len());
    for (index, &ci) in code_infos.iter().enumerate() {
        let function = lib.function(index).expect("validated NIF entry");
        beam_stubv.push(beam_stub(ci, lib, function)?);
    }
    let mut tab = ERTS_NIF_CALL_TAB
        .write()
        .unwrap_or_else(|poison| poison.into_inner());
    if beam_stubv
        .iter()
        .any(|stub| tab.contains_key(&stub.code_info_ptr))
    {
        return Err(VmError::Unsupported("duplicate NIF stub".into()));
    }
    for stub in &beam_stubv {
        let address = std::ptr::from_ref::<ErtsNifBeamStub>(stub) as usize;
        tab.insert(stub.code_info_ptr, address);
    }
    *lib.finish
        .lock()
        .unwrap_or_else(|poison| poison.into_inner()) = Some(ErtsNifFinish {
        version,
        beam_stubv,
    });
    Ok(())
}

// Port of erts/emulator/beam/erl_nif.c:4993-5011 (erts_load_nif, patch_call_nif_early
// and the code barrier to load_nif_1st_finisher), OTP-29.1.1.
fn publish_nif(instance: &ModuleInstance, lib: &Arc<ModuleNif>) {
    raw::install_on_halt_callback(lib);
    let publication = ERTS_NIF_CALL_TAB
        .write()
        .unwrap_or_else(|poison| poison.into_inner());
    instance.bind_nif(Arc::clone(lib));
    raw::commit_resource_types(lib);
    if let Some(finish) = &*lib
        .finish
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
    {
        for stub in &finish.beam_stubv {
            finish.version.erts_asm_bp_set_flag(
                stub.code_info_ptr,
                arinsal_beamasm::common::beam_asm_h::ERTS_ASM_BP_FLAG_CALL_NIF_EARLY,
            );
        }
    }
    lib.publishing
        .store(false, std::sync::atomic::Ordering::Release);
    drop(publication);
    erts_schedule_code_barrier(lib, load_nif_1st_finisher, 0);
}

/// Finds `function/arity` in `hdr->functions`, as `load_nif` does before using `functions[ix]`.
// Port of erts/emulator/beam/erl_nif.c:4437-4452 (get_func_ix), OTP-29.1.1.
pub(crate) fn get_func_ix(
    code_hdr: usize,
    function: arinsal_term::Atom,
    arity: u8,
) -> Option<usize> {
    let function = Term::atom(function).tagged_word();
    let functions = crate::code_ix::raw::code_header_functions(code_hdr);
    functions[..functions.len() - 1].iter().position(|&ci| {
        let mfa = crate::natives::raw::code_info(ci).mfa;
        mfa.function == function && mfa.arity == usize::from(arity)
    })
}

/// The stub of `function`, whose native code begins at the `ErtsCodeInfo` `ci`.
// Port of erts/emulator/beam/erl_nif.c:4890-4938 (`stub->info = *ci` and
// beamasm_emit_call_nif with static_schedule_dirty_{io,cpu}_nif for a dirty NIF), OTP-29.1.1.
fn call_nif_fptrs(function: &arinsal_nif::NifFunction) -> (usize, usize) {
    match function.flags {
        0 => (function.fptr as usize, 0),
        arinsal_nif::ERL_NIF_DIRTY_JOB_IO_BOUND => (
            static_schedule_dirty_io_nif as *const () as usize,
            function.fptr as usize,
        ),
        _ => (
            static_schedule_dirty_cpu_nif as *const () as usize,
            function.fptr as usize,
        ),
    }
}

fn beam_stub(
    ci: usize,
    lib: &Arc<ModuleNif>,
    function: &arinsal_nif::NifFunction,
) -> Result<Box<ErtsNifBeamStub>, VmError> {
    let (normal_fptr, dirty_fptr) = call_nif_fptrs(function);
    let mut stub = Box::new(ErtsNifBeamStub {
        code_info_ptr: ci,
        info: [0; FUNC_INFO_BYTES + NIF_STUB_CODE_BYTES],
    });
    crate::beam_jit_main::beamasm_emit_call_nif(
        crate::natives::raw::code_info(ci),
        (normal_fptr, Arc::as_ptr(lib) as usize, dirty_fptr),
        &mut stub.info,
    )?;
    Ok(stub)
}

/// Runs `later_function` once every scheduler passed a code barrier: no process still executes
/// code patched before it, and every scheduler sees the code written before it.
// Port of erts/emulator/beam/code_ix.c:558-575 (erts_schedule_code_barrier, scheduled as a
// thread progress later op), OTP-29.1.1. Without schedulers (`Vm::eval`) nothing else runs
// code, so the function runs at once.
fn erts_schedule_code_barrier(lib: &Arc<ModuleNif>, later_function: fn(*mut ()), size: usize) {
    // `erts_load_nif` holds a `refc` reference for the pending finisher; an `Arc` owns the
    // same lifetime while the code barrier carries its raw data pointer.
    let later_data = Arc::into_raw(Arc::clone(lib)) as *mut ();
    match lib.scheduler.upgrade() {
        Some(_) if size == 0 => {
            crate::code_ix::erts_schedule_code_barrier(&lib.barrier, later_function, later_data)
        }
        Some(_) => crate::code_ix::erts_schedule_code_barrier_cleanup(
            &lib.barrier,
            later_function,
            later_data,
            size,
        ),
        None => later_function(later_data),
    }
}

/// Copies the `call_nif` code of every stub over the body of its function, behind the
/// breakpoint trampoline.
// Port of erts/emulator/beam/erl_nif.c:5124-5203 (load_nif_1st_finisher), OTP-29.1.1.
fn load_nif_1st_finisher(data: *mut ()) {
    let lib = crate::natives::raw::nif_mod_from_code_barrier(data);
    let fin = lib
        .finish
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if let Some(fin) = &*fin {
        for stub in &fin.beam_stubv {
            fin.version.copy_call_nif(
                stub.code_info_ptr,
                &stub.info[FUNC_INFO_BYTES..],
                arinsal_beamasm::common::beam_asm_h::BEAM_ASM_FUNC_PROLOGUE_SIZE,
            );
        }
    }
    let unloaded = fin.is_none();
    drop(fin);
    // Unloaded: the Arc of the later op is the reference erts drops with deref_nifmod.
    if !unloaded {
        // The `call_nif` code is visible before the breakpoints are disabled.
        erts_schedule_code_barrier(&lib, load_nif_2nd_finisher, 0);
    }
}

/// Clears the `call_nif_early` breakpoint flag of every function.
// Port of erts/emulator/beam/erl_nif.c:5205-5275 (load_nif_2nd_finisher), OTP-29.1.1.
fn load_nif_2nd_finisher(data: *mut ()) {
    let lib = crate::natives::raw::nif_mod_from_code_barrier(data);
    let fin = lib
        .finish
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    if let Some(fin) = &*fin {
        for stub in &fin.beam_stubv {
            fin.version.erts_asm_bp_unset_flag(
                stub.code_info_ptr,
                arinsal_beamasm::common::beam_asm_h::ERTS_ASM_BP_FLAG_CALL_NIF_EARLY,
            );
        }
    }
    let nstubs = fin.as_ref().map_or(0, |fin| fin.beam_stubv.len());
    let unloaded = fin.is_none();
    drop(fin);
    if !unloaded {
        // Port of erts/emulator/beam/erl_nif.c:5261-5269 (`erts_schedule_code_barrier_cleanup`
        // of `sizeof_ErtsNifFinish`), OTP-29.1.1.
        let bytes =
            std::mem::size_of::<ErtsNifFinish>() + nstubs * std::mem::size_of::<ErtsNifBeamStub>();
        erts_schedule_code_barrier(&lib, load_nif_3rd_finisher, bytes);
    }
}

// Port of erts/emulator/beam/erl_nif.c:5277-5283 (load_nif_3rd_finisher), OTP-29.1.1.
fn load_nif_3rd_finisher(data: *mut ()) {
    let lib = crate::natives::raw::nif_mod_from_code_barrier(data);
    release_beam_stubs(&lib);
}

/// Erases the stubs of `lib` from the call table and frees them.
// Port of erts/emulator/beam/erl_nif.c:5285-5312 (release_beam_stubs, erase_hashed_stubs),
// OTP-29.1.1.
fn release_beam_stubs(lib: &ModuleNif) {
    let fin = lib
        .finish
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take();
    if let Some(fin) = fin {
        let mut tab = ERTS_NIF_CALL_TAB
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        for stub in &fin.beam_stubv {
            tab.remove(&stub.code_info_ptr);
        }
    }
}

/// The `call_nif` code of the stub of the function whose `ErtsCodeInfo` is `ci`, for a call
/// that reached the function while its library is being loaded.
// Port of erts/emulator/beam/erl_nif.c:5109-5122 (erts_call_nif_early), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn erts_call_nif_early(
    _c_p: *mut arinsal_beamasm::ProcessHeader,
    ci: *const arinsal_beamasm::common::beam_asm_h::ErtsCodeInfo,
) -> usize {
    let tab = ERTS_NIF_CALL_TAB
        .read()
        .unwrap_or_else(|poison| poison.into_inner());
    let stub = tab.get(&(ci as usize)).copied();
    drop(tab);
    // erts ASSERTs the stub; the call table holds it until load_nif_3rd_finisher, which runs
    // after the code barrier that follows the removal of the call_nif_early breakpoint.
    stub.map_or(0, ErtsNifBeamStub::code_at)
}

/// `ErtsStaticNif`: a NIF library linked into the executable.
// Port of erts/emulator/beam/erl_nif.c:5311-5331 (static_nifs_init, is_static_nif_module) and
// the `erts_static_nif_tab` the build generates (erts/emulator/utils/make_driver_tab),
// OTP-29.1.1. erts calls every `nif_init` once at boot and keeps entry and module atom in the
// table; the Rust entries are static data, so `nif_init` is called at lookup.
struct ErtsStaticNif {
    nif_init: fn() -> &'static arinsal_nif::ErlNifEntry,
    taint: bool,
}

/// `erts_static_nif_tab`.
static ERTS_STATIC_NIF_TAB: [ErtsStaticNif; 8] = [
    ErtsStaticNif {
        nif_init: arinsal_nif_file::prim_file_nif_init,
        taint: false,
    },
    ErtsStaticNif {
        nif_init: arinsal_nif_buffer::prim_buffer_nif_init,
        taint: false,
    },
    ErtsStaticNif {
        nif_init: arinsal_nif_zlib::zlib_nif_init,
        taint: false,
    },
    ErtsStaticNif {
        nif_init: arinsal_nif_tty::prim_tty_nif_init,
        taint: false,
    },
    ErtsStaticNif {
        nif_init: arinsal_nif_socket::prim_socket_nif_init,
        taint: false,
    },
    ErtsStaticNif {
        nif_init: arinsal_nif_socket::prim_net_nif_init,
        taint: false,
    },
    ErtsStaticNif {
        nif_init: arinsal_nif_zlib::zstd_nif_init,
        taint: false,
    },
    ErtsStaticNif {
        nif_init: arinsal_nif_tracer::erl_tracer_nif_init,
        taint: false,
    },
];

/// The static library of `module`, if it has one.
// Port of erts/emulator/beam/erl_nif.c:5324-5331 (is_static_nif_module), OTP-29.1.1.
fn is_static_nif_module(module: &str) -> Option<&'static ErtsStaticNif> {
    ERTS_STATIC_NIF_TAB
        .iter()
        .find(|sne| (sne.nif_init)().name().to_bytes() == module.as_bytes())
}

fn load_dynamic(
    process: *mut Process,
    instances: (&ModuleInstance, Option<&ModuleInstance>),
    caller: &str,
    path: &[u8],
    info: Term,
) -> Result<Term, VmError> {
    let file = Path::new(OsStr::from_bytes(path));
    let image = match arinsal_nif::open_nif(file, caller) {
        Ok(image) => image,
        Err(error) => return nif_open_error(process, path, error),
    };
    load_image(process, instances, caller, path, image, info)
}

/// Binds the library `image` to the calling module instance.
// Port of erts/emulator/beam/erl_nif.c:4800-5031 (erts_load_nif after the library entry is
// known, the same for a static and a dynamic library), OTP-29.1.1.
fn load_image(
    process: *mut Process,
    (instance, previous): (&ModuleInstance, Option<&ModuleInstance>),
    caller: &str,
    path: &[u8],
    image: arinsal_nif::NifImage,
    info: Term,
) -> Result<Term, VmError> {
    let code = instance.code();
    let version = Arc::clone(code.native());
    let code_infos = match validate_image(&code.module, &version, caller, &image) {
        Ok(code_infos) => code_infos,
        Err(message) => return error_reason(process, "bad_lib", &message),
    };
    let scheduler = crate::natives::raw::load_nif_runtime(process)
        .scheduler()
        .ok()
        .map_or_else(Weak::new, Arc::downgrade);
    // The library resolves `enif_schedule_nif` from this binary's dynamic symbols.
    std::hint::black_box(enif_schedule_nif as *const () as usize);
    let lib = Arc::new(ModuleNif {
        library: image.create_lib(),
        dynlib_refc: std::sync::atomic::AtomicUsize::new(1),
        publishing: std::sync::atomic::AtomicBool::new(true),
        scheduler,
        finish: Mutex::new(None),
        barrier: crate::code_ix::ErtsCodeBarrier::new(),
    });
    prepare_stubs(version, &lib, &code_infos)?;
    let previous = previous.and_then(ModuleInstance::nif);
    if let Err(error) = raw::load_callbacks(process, &lib, previous.as_deref(), info) {
        lib.library.rollback_resource_types();
        release_beam_stubs(&lib);
        return nif_open_error(process, path, error);
    }
    publish_nif(instance, &lib);
    Ok(Term::atom(arinsal_term::atoms::OK))
}

/// Loads the NIF library `filename` for the module whose code `i` is in.
// Port of erts/emulator/beam/erl_nif.c:4708-5040 (erts_load_nif), OTP-29.1.1.
pub(crate) fn erts_load_nif(
    process: *mut Process,
    i: usize,
    path: Term,
    info: Term,
) -> Result<Term, VmError> {
    retain_exports();
    // Port of erts/emulator/beam/erl_nif.c:4736 (erts_load_nif filename), OTP-29.1.1.
    // A filename that cannot be encoded is `badarg` before the static-module shortcut.
    let Some(mut bytes) = filename_bytes(path) else {
        return Ok(Term::NON_VALUE);
    };
    bytes.extend(b".so");
    // The caller's code (and its native version) may have been loaded by another scheduler.
    // Port of erts/emulator/beam/erl_nif.c:4744-4772 (erts_load_nif), OTP-29.1.1: the library
    // binds to the module whose code called load_nif (`erts_find_function_from_pc`); a pending
    // on_load instance takes it, and a call from old code is refused.
    let pc = i;
    let function = crate::beam_ranges::erts_find_function_from_pc(pc)
        .ok_or_else(|| VmError::Unsupported("load_nif without a call site".into()))?;
    let function_module = crate::native_bridge::mfa_names(function).0;
    let ix = erts_active_code_ix();
    let entry = crate::module::erts_get_module(function_module, ix)
        .ok_or_else(|| VmError::Unsupported("load_nif caller".into()))?;
    let caller = function_module.to_owned();
    let old = entry.old();
    if old.is_some_and(|old| old.code().native().contains_code(pc)) {
        return error_reason(
            process,
            "old_code",
            &format!("Calling load_nif from old module '{caller}' not allowed"),
        );
    }
    // Port of erts/emulator/beam/erl_nif.c:4758-4772 (erts_load_nif), OTP-29.1.1: `prev_mi` is
    // the old code, or for a pending on_load instance the current code when there is one.
    let (instance, previous) = if let Some(pending) = entry.on_load() {
        (pending, entry.curr().or(old))
    } else {
        (
            entry.curr().expect("load_nif caller is in current code"),
            old,
        )
    };
    if caller == "erlang" {
        return error_reason(
            process,
            "bad_lib",
            "load_nif/2 must be explicitly called from the NIF module. It cannot be called through apply/3.",
        );
    }
    if instance.nif().is_some() {
        return error_reason(
            process,
            "reload",
            "NIF library already loaded (reload disallowed since OTP 20).",
        );
    }
    // Port of erts/emulator/beam/erl_nif.c:4751-4757 (erts_load_nif: `entry = sne->entry;
    // is_static = 1`), OTP-29.1.1: a static library skips only the dlopen.
    if let Some(sne) = is_static_nif_module(&caller) {
        let image = match arinsal_nif::static_nif_image((sne.nif_init)(), &caller) {
            Ok(image) => image,
            Err(error) => return nif_open_error(process, &bytes, error),
        };
        let term = load_image(process, (instance, previous), &caller, &bytes, image, info)?;
        if term == Term::atom(arinsal_term::atoms::OK) && sne.taint {
            crate::ddll::add_taint(&caller);
        }
        return Ok(term);
    }
    let loaded = load_dynamic(process, (instance, previous), &caller, &bytes, info)?;
    if loaded != Term::atom(arinsal_term::atoms::OK) {
        return Ok(loaded);
    }
    crate::ddll::add_taint(&caller);
    Ok(loaded)
}

// Port of erts/emulator/beam/erl_nif.c:3933-3986 (enif_monitor_process: erts_monitor_create and
// erts_proc_sig_send_monitor): the target half goes into the monitored process's monitor tree.
#[unsafe(no_mangle)]
pub(crate) extern "Rust" fn erts_proc_sig_send_monitor(
    target: Term,
    monitor: arinsal_nif::ResourceMonitor,
) -> Result<(), arinsal_nif::ResourceMonitor> {
    let (Some(scheduler), Some(pid)) = (scheduler(), Pid::from_term(target)) else {
        return Err(monitor);
    };
    send_resource_monitor(scheduler, pid, monitor)
}

// Port of erts/emulator/beam/erl_proc_sig_queue.c (erts_proc_sig_send_monitor), OTP-29.1.1.
fn send_resource_monitor(
    scheduler: &Scheduler<Process>,
    pid: Pid,
    monitor: arinsal_nif::ResourceMonitor,
) -> Result<(), arinsal_nif::ResourceMonitor> {
    // The target half is the signal node, sent with a NULL sender and `am_system`.
    scheduler
        .signal_null_sender(
            Term::atom(arinsal_term::atoms::SYSTEM),
            pid,
            arinsal_sched::Signal::Monitor { half: monitor },
        )
        .map_err(|error| {
            crate::proc_create::ProcessMonitorData::take_signal_half(error.into_node())
        })
}

// erl_nif.c: erts_proc_sig_send_demonitor for a resource monitor.
#[unsafe(no_mangle)]
pub(crate) extern "Rust" fn erts_proc_sig_send_demonitor(origin: arinsal_nif::ResourceMonitor) {
    let (Some(scheduler), Some(pid)) = (scheduler(), Pid::from_term(origin.view().other())) else {
        return;
    };
    let _ = scheduler.signal_null_sender(
        Term::atom(arinsal_term::atoms::SYSTEM),
        pid,
        arinsal_sched::Signal::DemonitorOrigin(origin),
    );
}

// Port of erts/emulator/beam/erl_nif.c:3586 (enif_thread_type / is_scheduler), OTP-29.1.1.
// No scheduler data is `ERL_NIF_THR_UNDEFINED` (0). A dirty job publishes its type on the
// thread even when that thread also has a normal scheduler id; the type wins, as `esdp->type` does.
pub(super) fn thread_type() -> std::ffi::c_int {
    match arinsal_sched::current_scheduler_type() {
        SchedulerType::DirtyCpu => return 2,
        SchedulerType::DirtyIo => return 3,
        SchedulerType::Normal => {}
    }
    if arinsal_erts_process::current_normal_scheduler().is_some() {
        1
    } else {
        0
    }
}

pub(super) fn is_process_alive(target: Term) -> bool {
    let Some(target) = Pid::from_term(target) else {
        return false;
    };
    let Some(runtime) = runtime() else {
        return false;
    };
    runtime
        .scheduler_if_started()
        .is_some_and(|scheduler| scheduler.lookup(target))
        && !crate::signals::has_begun_exit(runtime, target)
}

// Port of erts/emulator/beam/erl_nif.c:815-840, 860-1093
// (`erts_create_message_from_nif_env`, `enif_send`), OTP-29.1.1.
//
// `execution_state(env, &c_p, &scheduler)` resolves the caller: `c_p == NULL` for a `NULL`
// or process-independent env (an `enif_alloc_env` env has `proc->common.id == ERTS_INVALID_PID`),
// so `from = c_p ? c_p->common.id : am_undefined`. The receiver is looked up against the
// process table (`erts_proc_lookup` on a normal scheduler, `erts_pid2proc_opt` elsewhere),
// not against the caller's scheduler. Arinsal resolves it in the one runtime's process table.
pub(super) fn send_message(
    c_p: *mut Process,
    proc: *mut Process,
    caller: Option<Term>,
    target: Term,
    message: Term,
    env: *mut arinsal_nif::ErlNifEnv,
    msg_env: *mut arinsal_nif::ErlNifEnv,
) -> bool {
    let Some(pid) = Pid::from_term(target) else {
        return false;
    };
    let sender = caller.unwrap_or(Term::atom(arinsal_term::atoms::UNDEFINED));
    let Some(runtime) = runtime() else {
        return false;
    };
    let Ok(scheduler) = runtime.scheduler() else {
        return false;
    };
    let deliverable = scheduler.lookup(pid);
    if !deliverable {
        return false;
    }
    let Ok(message) = prepare_send_message(c_p, pid, message, msg_env) else {
        return false;
    };
    if crate::native_hooks::process_from_header(c_p.cast())
        .is_some_and(|sender| crate::trace::is_c_p_traced_fl(sender, crate::trace::SEND))
    {
        // Port of erts/emulator/beam/erl_nif.c:998-1008 (enif_send), OTP-29.1.1.
        arinsal_nif::flush_env(env);
        if proc != c_p {
            crate::raw::dirty_shadow::flush_shadow_heap(c_p, proc);
        }
        crate::trace::trace_send(c_p, target, message.message_words().term);
        if proc != c_p {
            crate::raw::dirty_shadow::cache_shadow_heap(c_p, proc);
        }
        arinsal_nif::cache_env(env);
    }
    scheduler.send(sender, pid, message).is_ok()
}

/// Charge the message copy against the process that entered `enif_send`.
pub(super) fn charge_send_copy(c_p: *mut Process, words: usize) {
    if words > 64 {
        crate::natives::raw::enif_send_bump_reds(c_p, words);
    }
}

/// Build the message and its token before either delivery branch of `enif_send`.
// Port of erts/emulator/beam/erl_nif.c:904-996 (enif_send), OTP-29.1.1.
pub(super) fn prepare_send_message(
    c_p: *mut Process,
    target: Pid,
    term: Term,
    msg_env: *mut arinsal_nif::ErlNifEnv,
) -> Result<crate::process::MessageNode, VmError> {
    let undefined = Term::atom(arinsal_term::atoms::UNDEFINED);
    let (mut message, token) = if msg_env.is_null() {
        (Message::copy_from(term)?, undefined)
    } else {
        let token = if c_p.is_null() {
            undefined
        } else {
            let token = crate::seq_trace::on_send(c_p, target.into(), term);
            arinsal_nif::enif_make_copy(msg_env, token)
        };
        (
            Message::from_nif_env(term, arinsal_nif::take_message_heap(msg_env)),
            token,
        )
    };
    message.message_words_mut().set_token(token);
    Ok(message)
}

// Port of erts/emulator/beam/erl_nif.c:1149 (call_whereis): the process or port a name
// is registered for; `enif_get_local_pid`/`enif_get_local_port` check the type.
fn call_whereis(env: *mut arinsal_nif::ErlNifEnv, name: Term) -> Option<crate::register::RegId> {
    let name = name.as_atom()?;
    let runtime = runtime()?;
    let proc = raw::env_process(env);
    if let Some(real) = crate::raw::dirty_shadow::shadow_process_link(proc) {
        return (!real.is_exiting())
            .then(|| runtime.reg.whereis(name))
            .flatten();
    }
    if proc.is_null() {
        return runtime.reg.whereis(name);
    }
    arinsal_nif::flush_env(env);
    let c_p = crate::proc_create::raw::bif_process_fields(proc.cast());
    let result = super::register::whereis_from_process(runtime, c_p, name);
    arinsal_nif::cache_env(env);
    result
}

// Port of erts/emulator/beam/erl_nif.c:2340 (enif_is_port_alive).
pub(super) fn port_alive(port: Term) -> bool {
    let Some(runtime) = runtime() else {
        return false;
    };
    port.is_port() && crate::port::runtime_port_live(runtime, port)
}

// Port of erts/emulator/beam/erl_nif.c:1097 (enif_port_command).
pub(super) fn port_command(from: Option<Term>, port: Term, data: Term) -> bool {
    let Some(runtime) = runtime() else {
        return false;
    };
    let Some(from) = from.and_then(Pid::from_term) else {
        return false;
    };
    crate::port::nif_port_command(runtime, port, from, data)
}

/// `erlang:load_nif/2` rejects calls through apply; the instruction path is `i_load_nif`.
// Port of erts/emulator/beam/erl_nif.c (load_nif_2), OTP-29.1.1.
pub(crate) extern "C" fn load_nif_2(c_p: *mut ProcessHeader, _reg: *mut u64, i: u64) -> u64 {
    if c_p.is_null() {
        return 0;
    }
    crate::natives::bif::bif_ret(c_p, i, load_nif_bif_error(c_p.cast()))
}

fn load_nif_bif_error(process: *mut Process) -> Result<Term, VmError> {
    error_reason(
        process,
        "bad_lib",
        "load_nif/2 must be explicitly called from the NIF module. It cannot be called through apply/3.",
    )
}
