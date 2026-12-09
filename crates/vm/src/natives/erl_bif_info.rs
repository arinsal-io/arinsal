//! The process inspection and system information BIFs of erl_bif_info.c.
//!
//! Port of erts/emulator/beam/erl_bif_info.c (is_process_alive_1, is_process_alive_trap,
//! system_info_1, statistics_1, process_info_1, erts_internal_is_process_alive_2, get_module_info_1/2,
//! erts_internal_is_system_process_1, erts_internal_process_display_2,
//! erts_internal_system_check_1, erts_debug_lcnt_*, error_logger_warning_map_0,
//! erts_debug_get_internal_state_1, erts_debug_set_internal_state_2,
//! process_info_2), OTP-29.1.1.
//! Each BIF is `bif_table[].f` with `(c_p, reg, I)`.

use crate::Pid;
use crate::natives::bif::{
    bif_badarg, bif_trap_export, erts_bif_prep_error, erts_bif_prep_trap_ret,
};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{HeapAlloc, HeapReservation, Term, TermBuilder, atoms, global_atoms};

/// Build the global `ERTS_GLOBAL_LIT_OS_TYPE` and `ERTS_GLOBAL_LIT_OS_VERSION` terms.
// Port of erts/emulator/beam/erl_bif_info.c:6418-6445 (`os_info_init`), OTP-29.1.1.
pub(crate) fn os_info_init() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let intern = |name: &str| global_atoms().intern(name).expect("OS info atom");
        let os_type = Term::atom(intern("unix"));
        let flavor = Term::atom(intern(&os_flavor()));

        let mut build = arinsal_term::global_literal_allocate(3);
        let tuple = TermBuilder::new(&mut build)
            .tuple(&[os_type, flavor])
            .expect("os_type literal");
        arinsal_term::set_global_os_type(build.register(tuple));

        let mut build = arinsal_term::global_literal_allocate(4);
        let version = os_version();
        let elements = version.map(|value| Term::small(value).expect("OS version small int"));
        let tuple = TermBuilder::new(&mut build)
            .tuple(&elements)
            .expect("os_version literal");
        arinsal_term::set_global_os_version(build.register(tuple));
    });
}

/// Lowercased `uname().sysname`, as `os_flavor` returns on Unix.
// Port of erts/emulator/sys/unix/sys.c:855-865 (`os_flavor`), OTP-29.1.1.
fn os_flavor() -> String {
    let uts = rustix::system::uname();
    uts.sysname().to_string_lossy().to_ascii_lowercase()
}

/// The first three dot-separated numeric fields of `uname().release`.
// Port of erts/emulator/sys/unix/sys.c:868-884 (`os_version`, `get_number`), OTP-29.1.1.
fn os_version() -> [i64; 3] {
    let uts = rustix::system::uname();
    let release = uts.release().to_string_lossy().into_owned();
    let mut rest = release.as_str();
    [
        os_version_number(&mut rest),
        os_version_number(&mut rest),
        os_version_number(&mut rest),
    ]
}

fn os_version_number(rest: &mut &str) -> i64 {
    if !rest.starts_with(|character: char| character.is_ascii_digit()) {
        return 0;
    }
    let end = rest.find('.').unwrap_or(rest.len());
    let component = &rest[..end];
    let digits = component
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(component.len());
    *rest = if end == rest.len() {
        ""
    } else {
        &rest[end + 1..]
    };
    component[..digits].parse::<i32>().unwrap_or(0) as i64
}

/// `erlang:statistics/1` uses the calling scheduler's data for scheduler statistics.
// Port of erts/emulator/beam/erl_bif_info.c:4160 (statistics_1), OTP-29.1.1.
pub(crate) extern "C" fn statistics_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [selector] = crate::bif_table::bif_args::<1>(reg);
    crate::erts_proc_sched_data(p, |p, esdp| {
        if selector == Term::atom(atoms::GARBAGE_COLLECTION) {
            // Port of erl_bif_info.c:4235-4239 (statistics_1), OTP-29.1.1.
            let reference = crate::erl_gc::erts_gc_info_request(p, esdp);
            let export = GATHER_GC_INFO_RESULT_TRAP
                .get()
                .copied()
                .expect("gather_gc_info_result export initialized by erl_init");
            erts_bif_prep_trap_ret(p, export, &[reference])
        } else if selector == Term::atom(atoms::IO) {
            // Port of erl_bif_info.c:4297-4299 (statistics_1), OTP-29.1.1.
            let reference = crate::port::io::erts_request_io_bytes(p, esdp);
            let export = GATHER_IO_BYTES_TRAP
                .get()
                .copied()
                .expect("gather_io_bytes export initialized by erl_init");
            let schedulers = Term::small(esdp.scheduler_count() as i64)
                .expect("erts_no_schedulers is a small integer");
            erts_bif_prep_trap_ret(p, export, &[reference, schedulers])
        } else {
            crate::natives::sys::statistics(p, Some(esdp), selector)
        }
    })
    .expect("statistics runs on a scheduler")
    .word()
}

/// Validate the 6-tuple argument shared by `erts_internal:gather_alloc_histograms/1` and
/// `erts_internal:gather_carrier_info/1` and invoke the allocator gather entry point.
// Port of erts/emulator/beam/erl_bif_info.c:5678-5717 (`gather_histograms_helper`), OTP-29.1.1.
fn gather_histograms_helper(
    c_p: *mut ProcessHeader,
    arg_tuple: Term,
    gather: fn(
        &'static str,
        usize,
        usize,
        u64,
        i64,
        crate::natives::sys::alloc_info::ErtsIRefStorage,
    ) -> i64,
    allow_zero_width: bool,
) -> u64 {
    // ERTS_ALC_A_MIN (sys_alloc) ..= ERTS_ALC_A_MAX (test_alloc).
    const ALL_ALLOCATORS: [&str; 12] = [
        "sys_alloc",
        "temp_alloc",
        "sl_alloc",
        "std_alloc",
        "ll_alloc",
        "eheap_alloc",
        "ets_alloc",
        "fix_alloc",
        "literal_alloc",
        "binary_alloc",
        "driver_alloc",
        "test_alloc",
    ];
    let Some((
        6,
        [
            alloc_term,
            aux_term,
            width_term,
            start_term,
            flags_term,
            reference,
        ],
    )) = crate::natives::raw::tuple_prefix::<6>(arg_tuple)
    else {
        return bif_badarg(c_p);
    };
    let Some(&allocator) = alloc_term
        .as_atom()
        .and_then(|atom| global_atoms().text(atom))
        .and_then(|name| ALL_ALLOCATORS.iter().find(|&&candidate| candidate == name))
    else {
        return bif_badarg(c_p);
    };
    let (Some(aux_id), Some(width), Some(start), Some(flags)) = (
        arinsal_arith::big::to_i64(aux_term),
        arinsal_arith::big::to_i64(width_term),
        arinsal_arith::big::to_i64(start_term),
        arinsal_arith::big::to_i64(flags_term),
    ) else {
        return bif_badarg(c_p);
    };
    let no_aux = i64::from(arinsal_erts_process::ssi::erts_no_aux_work_threads());
    let min_width = if allow_zero_width { 0 } else { 1 };
    if aux_id < 0 || aux_id >= no_aux || !(min_width..=32).contains(&width) || start < 1 {
        return bif_badarg(c_p);
    }
    let Some(iref) = crate::natives::sys::alloc_info::ErtsIRefStorage::save(reference) else {
        return bif_badarg(c_p);
    };
    let msg_count = gather(
        allocator,
        aux_id as usize,
        width as usize,
        start as u64,
        flags,
        iref,
    );
    Term::make_small(msg_count).word()
}

/// `erts_internal:gather_alloc_histograms/1` invokes the allocator histogram gather callback.
// Port of erts/emulator/beam/erl_bif_info.c:5719-5723, OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_gather_alloc_histograms_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [request] = crate::bif_table::bif_args::<1>(reg);
    gather_histograms_helper(
        c_p,
        request,
        crate::natives::erts_debug::erts_alcu_gather_alloc_histograms,
        false,
    )
}

/// `erts_internal:gather_carrier_info/1` invokes the carrier info gather callback.
// Port of erts/emulator/beam/erl_bif_info.c:5725-5728, OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_gather_carrier_info_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [request] = crate::bif_table::bif_args::<1>(reg);
    gather_histograms_helper(
        c_p,
        request,
        crate::natives::erts_debug::erts_alcu_gather_carrier_info,
        true,
    )
}

/// `is_process_alive_trap`: `erts_export_put(am_erts_internal, am_is_process_alive, 1)`, the
/// Erlang function that sends the `is alive` request through the target's signal queue and
/// waits for the answer.
// Port of erts/emulator/beam/erl_bif_info.c (erts_bif_info_init: is_process_alive_trap),
// OTP-29.1.1.
static IS_PROCESS_ALIVE_TRAP: std::sync::OnceLock<&'static arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();
static GATHER_SYSTEM_CHECK_RESULT_TRAP: std::sync::OnceLock<&'static arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();
static GATHER_GC_INFO_RESULT_TRAP: std::sync::OnceLock<&'static arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();
/// `gather_io_bytes_trap`: `erts_internal:gather_io_bytes/2`, which collects the replies of
/// `erts_request_io_bytes`.
// Port of erts/emulator/beam/erl_bif_info.c:78 (gather_io_bytes_trap), OTP-29.1.1.
static GATHER_IO_BYTES_TRAP: std::sync::OnceLock<&'static arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();
/// `get_internal_state_blocked`: `erts_internal:get_internal_state_blocked/1`, which blocks
/// multi-scheduling around `erts_debug:get_internal_state({Arg, blocked})`.
// Port of erts/emulator/beam/erl_bif_info.c:86 (get_internal_state_blocked), OTP-29.1.1.
static GET_INTERNAL_STATE_BLOCKED: std::sync::OnceLock<&'static arinsal_term::ExportEntry> =
    std::sync::OnceLock::new();

/// Initialize the exported continuations owned by `erts_bif_info_init`.
// Port of erts/emulator/beam/erl_bif_info.c:6462-6465, OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    // Port of erl_bif_info.c:6456-6457 (erts_bif_info_init), OTP-29.1.1.
    crate::bif_traps::init_export_ref(
        &GATHER_GC_INFO_RESULT_TRAP,
        "erlang",
        "gather_gc_info_result",
        1,
    );
    // Port of erl_bif_info.c:6458-6459 (erts_bif_info_init), OTP-29.1.1.
    crate::bif_traps::init_export_ref(&GATHER_IO_BYTES_TRAP, "erts_internal", "gather_io_bytes", 2);
    crate::bif_traps::init_export_ref(
        &IS_PROCESS_ALIVE_TRAP,
        "erts_internal",
        "is_process_alive",
        1,
    );
    crate::bif_traps::init_export_ref(
        &GATHER_SYSTEM_CHECK_RESULT_TRAP,
        "erts_internal",
        "gather_system_check_result",
        1,
    );
    // Port of erl_bif_info.c:6467-6469 (erts_bif_info_init), OTP-29.1.1.
    crate::bif_traps::init_export_ref(
        &GET_INTERNAL_STATE_BLOCKED,
        "erts_internal",
        "get_internal_state_blocked",
        1,
    );
}

/// The `get_internal_state_blocked` export that `erts_debug:get_internal_state/1` traps to.
pub(crate) fn get_internal_state_blocked_export() -> &'static arinsal_term::ExportEntry {
    GET_INTERNAL_STATE_BLOCKED
        .get()
        .copied()
        .expect("get_internal_state_blocked export initialized by erl_init")
}

fn is_process_alive_trap_export() -> &'static arinsal_term::ExportEntry {
    IS_PROCESS_ALIVE_TRAP
        .get()
        .copied()
        .expect("is_process_alive trap export initialized by erl_init")
}

/// `is_process_alive/1`.
// Port of erts/emulator/beam/erl_bif_info.c (is_process_alive_1), OTP-29.1.1.
pub(crate) extern "C" fn is_process_alive_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg] = crate::bif_table::bif_args::<1>(reg);
    if Pid::from_term(arg).is_some() {
        if arg.tagged_word() == p.heap().abi.self_pid {
            return crate::native_hooks::raw(Term::atom(atoms::TRUE));
        }
        // erts_proc_lookup_raw, then `rp->state`: an exiting process or one with signals in
        // its queue traps to `is_process_alive_trap`, which orders the answer after them.
        let found = crate::erts_proc_sched_data_ref(p.process(), |esdp| {
            esdp.is_quiet_word(arg.tagged_word())
        })
        .flatten();
        let result = match found {
            None => atoms::FALSE,
            Some(true) => atoms::TRUE,
            Some(false) => return alive_trap_return(p, arg),
        };
        // ERTS_PROC_HAS_INCOMING_SIGNALS(BIF_P): signals from the inspected process to us must
        // be handled before the answer.
        // Port of erts/emulator/beam/erl_bif_info.c:4096-4102
        // (`ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN`), OTP-29.1.1.
        let incoming = p
            .heap_mut()
            .abi
            .state
            .load(std::sync::atomic::Ordering::Acquire)
            & (crate::psflg::SIG_Q | crate::psflg::SIG_IN_Q)
            != 0;
        if incoming {
            return handle_alive_signals_return(p, arg, Term::atom(result));
        }
        return crate::native_hooks::raw(Term::atom(result));
    }
    // is_external_pid of this node's old incarnation: `am_false`.
    if is_this_node_external_pid(arg) {
        return crate::native_hooks::raw(Term::atom(atoms::FALSE));
    }
    bif_badarg(c_p)
}

/// `is_external_pid(term) && external_pid_dist_entry(term) == erts_this_dist_entry`:
/// a PID from an old incarnation of this node.
// Port of erts/emulator/beam/erl_bif_info.c:4106 (`is_process_alive_1`) and
// erl_bif_info.c:4941 (`erts_internal_is_system_process_1`), OTP-29.1.1.
#[cold]
#[inline(never)]
fn is_this_node_external_pid(term: Term) -> bool {
    !term.is_pid()
        && arinsal_term::raw::pid_node_name(term).is_some()
        && arinsal_term::raw::external_dist_entry_addr(term)
            == Some(arinsal_term::this_node_dist_entry_addr())
}

#[cold]
#[inline(never)]
// Port of erts/emulator/beam/erl_bif_info.c (is_process_alive_trap), OTP-29.1.1.
fn alive_trap_return(p: &mut crate::CP<'_>, pid: Term) -> u64 {
    bif_trap_export(p, is_process_alive_trap_export(), &[pid])
}

#[cold]
#[inline(never)]
// Port of erts/emulator/beam/erl_bif_info.c (ERTS_BIF_HANDLE_SIGNALS_FROM_RETURN), OTP-29.1.1.
fn handle_alive_signals_return(p: &mut crate::CP<'_>, pid: Term, result: Term) -> u64 {
    crate::natives::sys::handle_signals_from_return(p, pid, result).word()
}

/// `process_info/2`.
// Port of erts/emulator/beam/erl_bif_info.c (process_info_2 → process_info_bif), OTP-29.1.1.
pub(crate) extern "C" fn process_info_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [pid, item] = crate::bif_table::bif_args::<2>(reg);
    crate::natives::proc::process_info_call(p, pid, Some(item)).word()
}

/// `system_info/1`.
// Port of erts/emulator/beam/erl_bif_info.c (system_info_1), OTP-29.1.1.
pub(crate) extern "C" fn system_info_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [selector] = crate::bif_table::bif_args::<1>(reg);
    system_info_body(p, selector).word()
}

/// The body of `system_info_1`: every selector is answered here, including the allocator
/// requests that send aux work and the `{allocator, _}` / `{allocator_sizes, _}` traps.
// Port of erts/emulator/beam/erl_bif_info.c (system_info_1, info_1_tuple), OTP-29.1.1.
pub(crate) fn system_info_body(p: &mut crate::CP<'_>, selector: Term) -> Term {
    if let Some(item) = system_info_body_item(p, selector) {
        return item;
    }
    // erl_bif_info.c info_1_tuple: memory_internal, allocator and allocator_sizes.
    if let Some(item) = crate::natives::sys::alloc_info::system_info(p, selector) {
        return item;
    }
    let name = selector
        .as_atom()
        .and_then(|atom| global_atoms().text(atom));
    match name {
        // Port of erts/emulator/beam/erl_bif_info.c:2949-2954, OTP-29.1.1.
        Some("info" | "procs" | "loaded" | "dist") => {
            crate::natives::sys::system_info_dump(p, name.unwrap())
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2784-2786 (`erts_proc_sched_data(BIF_P)->no`).
        Some("scheduler_id") => {
            let scheduler_id = crate::erts_proc_sched_data(p, |_, esdp| esdp.no())
                .expect("a BIF runs on a scheduler (erts_proc_sched_data asserts esdp)");
            Term::small(scheduler_id as i64).expect("scheduler number is a small integer")
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2879 (allocated_areas), OTP-29.1.1.
        Some("allocated_areas") => crate::natives::sys::memory_areas(p),
        _ => erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG),
    }
}

/// Selectors answered by `system_info_1` from the process and runtime state.
// Port of erts/emulator/beam/erl_bif_info.c (system_info_1), OTP-29.1.1.
pub(crate) fn system_info_body_item(p: &mut crate::CP<'_>, selector: Term) -> Option<Term> {
    let name = selector
        .as_atom()
        .and_then(|atom| global_atoms().text(atom));
    if let Some(item) = name.and_then(|name| crate::natives::sys::system_info_process_item(p, name))
    {
        return Some(item);
    }
    if let Some(item) = crate::natives::sys::system_info_topology_item(p, selector) {
        return Some(item);
    }
    system_info_light_item(p, selector)
}

/// The selectors `system_info_1` answers from process-independent build and runtime state.
// Port of erts/emulator/beam/erl_bif_info.c (system_info_1), OTP-29.1.1.
pub(crate) fn system_info_light_item(p: &mut crate::CP<'_>, key: Term) -> Option<Term> {
    system_info_light_name(key).map(|name| system_info_result(p, name))
}

fn system_info_light_name(key: Term) -> Option<&'static str> {
    let name = key.as_atom().and_then(|atom| global_atoms().text(atom))?;
    matches!(
        name,
        "otp_release"
            | "version"
            | "system_version"
            | "wordsize"
            | "start_time"
            | "end_time"
            | "break_ignored"
            | "async_dist"
            | "eager_check_io"
            | "dynamic_trace"
            | "dynamic_trace_probes"
            | "c_compiler_used"
            | "delayed_node_table_gc"
            | "context_reductions"
            | "logical_processors"
            | "logical_processors_available"
            | "logical_processors_online"
            | "outstanding_system_requests_limit"
            | "process_limit"
            | "port_limit"
            | "ets_limit"
            | "machine"
            | "system_architecture"
            | "emu_flavor"
            | "build_type"
            | "emu_type"
            | "os_type"
            | "os_version"
            | "endian"
            | "heap_type"
            | "time_correction"
            | "message_queue_data"
            | "kernel_poll"
            | "time_offset"
            | "time_warp_mode"
            | "os_monotonic_time_source"
            | "os_system_time_source"
            | "smp_support"
            | "constant_pool_support"
            | "hipe_architecture"
            | "ets_realloc_moves"
            | "compat_rel"
            | "snifs"
    )
    .then_some(name)
}

/// JIT tag of `erts_system_version`: `NATIVE_ERLANG_STACK` prints `[jit:ns%s]`, ARM `[jit%s]`.
/// `%s` is `:fp` when `erts_frame_layout == ERTS_FRAME_LAYOUT_FP_RA`.
// Port of erts/emulator/beam/erl_bif_info.c:115-120 and :521, OTP-29.1.1.
fn system_version_jit_tag() -> &'static str {
    // x86-64 erts defines `NATIVE_ERLANG_STACK` and appends `:fp` under `ERTS_FRAME_LAYOUT_FP_RA`.
    // ARM erts does not define `NATIVE_ERLANG_STACK` (16-byte SP alignment).
    #[cfg(target_arch = "x86_64")]
    {
        match arinsal_beamasm::beam_asm::erts_frame_layout() {
            arinsal_beamasm::beam_asm::FrameLayout::FpRa => "jit:ns:fp",
            arinsal_beamasm::beam_asm::FrameLayout::Ra => "jit:ns",
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        "jit"
    }
}

/// `erts_print_system_version(to, arg, c_p)`: the `system_version` line, shared by
/// `erlang:system_info(system_version)` and the crash dump header.
// Port of erts/emulator/beam/erl_bif_info.c:492 (erts_print_system_version), OTP-29.1.1.
pub(crate) fn erts_print_system_version() -> String {
    let [
        [total, online, _],
        [dirty_cpu, dirty_online, _],
        [dirty_io, _, _],
    ] = crate::erts_schedulers_state();
    let async_threads = crate::drv::erts_async_max_threads();
    format!(
        "Erlang/OTP {} [erts-{}] [arinsal {}] [{}-bit] [smp:{total}:{online}] [ds:{dirty_cpu}:{dirty_online}:{dirty_io}] [async-threads:{async_threads}] [{jit}]\n",
        env!("ARINSAL_OTP_RELEASE"),
        env!("ARINSAL_ERTS_VERSION"),
        crate::ARINSAL_VERSION,
        std::mem::size_of::<usize>() * 8,
        jit = system_version_jit_tag()
    )
}

fn system_info_result(p: &mut crate::CP<'_>, key: &str) -> Term {
    if key == "system_version" {
        let version = erts_print_system_version();
        return string(&mut HeapReservation::new(p.heap_mut(), 0), &version);
    }
    // Port of HAllocX/erts_heap_alloc: BIF heap allocation moves to a heap fragment if the
    // young heap cannot fit the next object.
    let mut heap = HeapReservation::new(p.heap_mut(), 0);
    system_info_with_heap(&mut heap, key)
}

fn system_info_with_heap<H: HeapAlloc + ?Sized>(heap: &mut H, key: &str) -> Term {
    match key {
        "otp_release" => string(heap, env!("ARINSAL_OTP_RELEASE")),
        "version" => string(heap, env!("ARINSAL_ERTS_VERSION")),
        "wordsize" => integer(heap, std::mem::size_of::<usize>() as u64),
        // Port of erts/emulator/beam/erl_bif_info.c:2855-2858 (start_time, end_time) and
        // erl_time_sup.c (erts_get_monotonic_start_time, erts_get_monotonic_end_time), OTP-29.1.1.
        "start_time" => signed(heap, crate::erl_time_sup::erts_get_monotonic_start_time()),
        "end_time" => signed(heap, crate::erl_time_sup::erts_get_monotonic_end_time()),
        // Port of erts/emulator/beam/erl_bif_info.c (system_info_1: break_ignored reads
        // `ignore_break`, +Bi), OTP-29.1.1.
        "break_ignored" => atom(
            if crate::erl_init::IGNORE_BREAK.load(std::sync::atomic::Ordering::Relaxed) {
                "true"
            } else {
                "false"
            },
        ),
        // Port of erts/emulator/beam/erl_bif_info.c:2980 (system_info_1: async_dist reads
        // `erts_default_spo_flags & SPO_ASYNC_DIST`, +pad), OTP-29.1.1.
        "async_dist" => atom(
            if crate::erl_process::ERTS_DEFAULT_SPO_FLAGS.load(std::sync::atomic::Ordering::Relaxed)
                & crate::erl_process::SPO_ASYNC_DIST
                != 0
            {
                "true"
            } else {
                "false"
            },
        ),
        "dynamic_trace_probes" => atom("false"),
        "eager_check_io" => atom("true"),
        // No DTrace, SystemTap or LTTng support is compiled in.
        "dynamic_trace" => atom("none"),
        // Port of erts/emulator/beam/erl_bif_info.c:3426 (delayed_node_table_gc, +zdntgc),
        // OTP-29.1.1. This is the boot value used by the node table.
        "delayed_node_table_gc" => match crate::node_tables::delayed_node_table_gc() {
            crate::node_tables::NODE_TAB_DELAY_GC_INFINITY => atom("infinity"),
            seconds => integer(heap, seconds),
        },
        "c_compiler_used" => c_compiler_used(heap),
        "context_reductions" => integer(heap, 4000),
        // Port of erts/emulator/beam/erl_bif_info.c:3190-3216 (logical_processors*:
        // erts_get_logical_processors; `unknown` unless positive), OTP-29.1.1.
        "logical_processors" | "logical_processors_available" | "logical_processors_online" => {
            let cpus = crate::natives::erl_cpu_topology::erts_get_logical_processors();
            let no = match key {
                "logical_processors" => cpus.ncpu,
                "logical_processors_available" => cpus.ncpuavail,
                _ => cpus.ncpuonln,
            };
            if no > 0 {
                integer(heap, no as u64)
            } else {
                atom("unknown")
            }
        }
        // Port of erts/emulator/beam/erl_bif_info.c:2876 and
        // erts/emulator/beam/erl_init.c:1354, OTP-29.1.1.
        "outstanding_system_requests_limit" => integer(
            heap,
            crate::natives::code::erts_get_outstanding_system_requests_limit(),
        ),
        "thread_pool_size" => integer(heap, crate::drv::erts_async_max_threads() as u64),
        "process_limit" => integer(
            heap,
            u64::from(arinsal_term::ptab::process_table_layout().max()),
        ),
        "atom_limit" => integer(heap, global_atoms().limit() as u64),
        "port_limit" => integer(
            heap,
            u64::from(arinsal_term::ptab::port_table_layout().max()),
        ),
        "ets_limit" => integer(heap, 8192),
        "fullsweep_after" => tagged_integer(heap, "fullsweep_after", 65_535),
        "min_heap_size" => tagged_integer(
            heap,
            "min_heap_size",
            arinsal_term::erts_next_heap_size(233, 0) as i64,
        ),
        "min_bin_vheap_size" => tagged_integer(
            heap,
            "min_bin_vheap_size",
            arinsal_term::erts_next_heap_size(46_422, 0) as i64,
        ),
        "max_heap_size" => {
            let map_items = [
                (atom("size"), Term::small(0).unwrap()),
                (atom("kill"), atom("true")),
                (atom("error_logger"), atom("true")),
                (atom("include_shared_binaries"), atom("false")),
            ];
            arinsal_maps::from_list(&map_items, heap)
        }
        "atom_count" => integer(heap, global_atoms().len() as u64),
        "machine" => string(heap, "BEAM"),
        // Port of erts/emulator/beam/erl_bif_info.c:3019-3024 (system_architecture) and
        // erts/emulator/utils/make_version:74 (ERLANG_ARCHITECTURE), OTP-29.1.1.
        "system_architecture" => string(heap, env!("ARINSAL_SYSTEM_ARCHITECTURE")),
        // Port of erts/emulator/beam/erl_bif_info.c (system_info emu_flavor), OTP-29.1.1.
        "emu_flavor" => atom("jit"),
        "build_type" | "emu_type" => atom(env!("ARINSAL_BUILD_TYPE")),
        "os_type" => arinsal_term::global_os_type(),
        "endian" => atom(if cfg!(target_endian = "little") {
            "little"
        } else {
            "big"
        }),
        "heap_type" => atom("private"),
        "garbage_collection" => {
            let entries = [
                ("max_heap_size", 0),
                (
                    "min_bin_vheap_size",
                    arinsal_term::erts_next_heap_size(46_422, 0) as i64,
                ),
                (
                    "min_heap_size",
                    arinsal_term::erts_next_heap_size(233, 0) as i64,
                ),
                ("fullsweep_after", 65_535),
            ];
            let mut list = Term::NIL;
            for (name, value) in entries.into_iter().rev() {
                let pair = tuple(
                    heap,
                    &[atom(name), Term::small(value).expect("small integer")],
                );
                list = TermBuilder::new(heap).cons(pair, list);
            }
            list
        }
        "alloc_util_allocators" => atom_list(
            heap,
            &[
                "temp_alloc",
                "sl_alloc",
                "std_alloc",
                "ll_alloc",
                "eheap_alloc",
                "ets_alloc",
                "fix_alloc",
                "literal_alloc",
                "binary_alloc",
                "driver_alloc",
            ],
        ),
        "multi_scheduling" => atom("enabled"),
        // Port of erts/emulator/beam/erl_bif_info.c (system_info_1, am_message_queue_data), OTP-29.1.1.
        "message_queue_data" => atom(
            if crate::erl_process::ERTS_DEFAULT_SPO_FLAGS.load(std::sync::atomic::Ordering::Relaxed)
                & crate::erl_process::SPO_OFF_HEAP_MSGQ
                != 0
            {
                "off_heap"
            } else {
                "on_heap"
            },
        ),
        // Port of erts/emulator/beam/erl_bif_info.c and erl_time_sup.c
        // (erts_has_time_correction, erts_time_offset_state, erts_time_warp_mode,
        // erts_monotonic_time_source, erts_system_time_source), OTP-29.1.1.
        "time_correction" => atom(if crate::erl_time_sup::erts_has_time_correction() {
            "true"
        } else {
            "false"
        }),
        "kernel_poll" => atom(if env!("ARINSAL_KERNEL_POLL") == "true" {
            "true"
        } else {
            "false"
        }),
        "time_offset" => atom(crate::erl_time_sup::erts_time_offset_state().as_atom_str()),
        "time_warp_mode" => atom(crate::erl_time_sup::erts_time_warp_mode().as_atom_str()),
        "os_monotonic_time_source" => bld_monotonic_time_source(heap),
        "os_system_time_source" => bld_system_time_source(heap),
        "os_version" => arinsal_term::global_os_version(),
        // Port of erts/emulator/beam/erl_bif_info.c (smp_support, constant_pool_support,
        // hipe_architecture, ets_realloc_moves, compat_rel), OTP-29.1.1.
        "smp_support" | "constant_pool_support" => atom("true"),
        "hipe_architecture" => atom("undefined"),
        "ets_realloc_moves" => atom("false"),
        "compat_rel" => Term::small(29).expect("small"),
        "snifs" => {
            let mut list = Term::NIL;
            for bif in &crate::bif_table::BIF_TABLE {
                let module = bif.module.as_atom().expect("BIF module atom");
                if !arinsal_term::atoms::PREDEFINED[module.0 as usize].contains('.') {
                    let entry = tuple(
                        heap,
                        &[
                            bif.module,
                            bif.name,
                            Term::small(i64::from(bif.arity)).expect("small arity"),
                        ],
                    );
                    list = TermBuilder::new(heap).cons(entry, list);
                }
            }
            list
        }
        _ => unreachable!("system_info_light_item filters selectors"),
    }
}

fn c_compiler_used<H: HeapAlloc + ?Sized>(heap: &mut H) -> Term {
    let name = env!("ARINSAL_C_COMPILER");
    let version = env!("ARINSAL_C_COMPILER_VERSION");
    let version = if version == "undefined" {
        atom("undefined")
    } else if name == "msc" || name == "gnuc" && !version.contains(',') {
        integer(
            heap,
            version
                .parse()
                .expect("ARINSAL_C_COMPILER_VERSION is numeric"),
        )
    } else {
        let values = version
            .split(',')
            .map(|component| {
                integer(
                    heap,
                    component
                        .parse::<u64>()
                        .expect("ARINSAL_C_COMPILER_VERSION is numeric"),
                )
            })
            .collect::<Vec<_>>();
        tuple(heap, &values)
    };
    tuple(heap, &[atom(name), version])
}

fn atom(name: &str) -> Term {
    Term::atom(global_atoms().intern(name).expect("system_info atom"))
}

fn integer<H: HeapAlloc + ?Sized>(heap: &mut H, value: u64) -> Term {
    if let Ok(value) = i64::try_from(value)
        && let Some(term) = Term::small(value)
    {
        return term;
    }
    TermBuilder::new(heap).int_from_u64(value)
}

fn signed<H: HeapAlloc + ?Sized>(heap: &mut H, value: i64) -> Term {
    if let Some(term) = Term::small(value) {
        return term;
    }
    TermBuilder::new(heap).int_from_i64(value)
}

fn string<H: HeapAlloc + ?Sized>(heap: &mut H, value: &str) -> Term {
    let mut tail = Term::NIL;
    for ch in value.chars().rev() {
        let code = i64::from(ch as u32);
        tail = TermBuilder::new(heap).cons(
            Term::small(code).expect("a Unicode scalar value is a small integer"),
            tail,
        );
    }
    tail
}

/// `TUPLE_N`/`HAlloc(arity + 1)` of an element list whose arity is fixed by the caller.
fn tuple<H: HeapAlloc + ?Sized>(heap: &mut H, elements: &[Term]) -> Term {
    TermBuilder::new(heap)
        .tuple(elements)
        .expect("a system_info tuple is far below the tuple arity limit")
}

fn atom_list<H: HeapAlloc + ?Sized>(heap: &mut H, names: &[&str]) -> Term {
    let mut list = Term::NIL;
    for name in names.iter().rev() {
        list = TermBuilder::new(heap).cons(atom(name), list);
    }
    list
}

fn tagged_integer<H: HeapAlloc + ?Sized>(heap: &mut H, key: &str, value: i64) -> Term {
    tuple(
        heap,
        &[
            atom(key),
            Term::small(value).expect("heap size is a small integer"),
        ],
    )
}

// Port of erts/emulator/beam/erl_time_sup.c:2161-2219 (bld_monotonic_time_source,
// erts_monotonic_time_source), OTP-29.1.1.
fn bld_monotonic_time_source<H: HeapAlloc + ?Sized>(heap: &mut H) -> Term {
    let Some(src) = crate::erl_time_sup::erts_monotonic_time_source() else {
        return Term::NIL;
    };
    let resolution = integer(heap, src.resolution);
    let used_resolution = integer(heap, src.used_resolution);
    let time = signed(heap, src.time);
    let mut pairs = Vec::with_capacity(7);
    pairs.push(pair(heap, "function", atom(src.function)));
    if let Some(clock_id) = src.clock_id {
        pairs.push(pair(heap, "clock_id", atom(clock_id)));
    }
    pairs.push(pair(heap, "resolution", resolution));
    pairs.push(pair(heap, "used_resolution", used_resolution));
    pairs.push(pair(
        heap,
        "extended",
        atom(if src.extended { "yes" } else { "no" }),
    ));
    pairs.push(pair(
        heap,
        "parallel",
        atom(if src.parallel { "yes" } else { "no" }),
    ));
    pairs.push(pair(heap, "time", time));
    let mut list = Term::NIL;
    for entry in pairs.into_iter().rev() {
        list = TermBuilder::new(heap).cons(entry, list);
    }
    list
}

// Port of erts/emulator/beam/erl_time_sup.c:2222-2262 (bld_system_time_source,
// erts_system_time_source), OTP-29.1.1.
fn bld_system_time_source<H: HeapAlloc + ?Sized>(heap: &mut H) -> Term {
    let src = crate::erl_time_sup::erts_system_time_source();
    let resolution = integer(heap, src.resolution);
    let time = signed(heap, src.time);
    let mut pairs = Vec::with_capacity(5);
    pairs.push(pair(heap, "function", atom(src.function)));
    if let Some(clock_id) = src.clock_id {
        pairs.push(pair(heap, "clock_id", atom(clock_id)));
    }
    pairs.push(pair(heap, "resolution", resolution));
    pairs.push(pair(
        heap,
        "parallel",
        atom(if src.parallel { "yes" } else { "no" }),
    ));
    pairs.push(pair(heap, "time", time));
    let mut list = Term::NIL;
    for entry in pairs.into_iter().rev() {
        list = TermBuilder::new(heap).cons(entry, list);
    }
    list
}

fn pair<H: HeapAlloc + ?Sized>(heap: &mut H, key: &str, value: Term) -> Term {
    tuple(heap, &[atom(key), value])
}

/// `fun_info/2`: `{What, Value}` for one item of a fun.
// Port of erts/emulator/beam/erl_bif_info.c (fun_info_2), OTP-29.1.1.
pub(crate) extern "C" fn fun_info_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [fun, what] = crate::bif_table::bif_args::<2>(reg);
    if crate::natives::raw::is_not_any_fun(fun) {
        return crate::natives::bif::bif_badarg(c_p);
    }
    let funp = crate::natives::raw::fun_val(fun);
    let p = &mut crate::CP::bif_p(c_p);
    let local = crate::natives::raw::is_local_fun(funp);
    let (entry, mfa) = if local {
        let entry = crate::natives::raw::local_fun_entry(funp);
        let mfa = crate::erl_fun::erts_get_fun_mfa(entry, crate::code_ix::erts_active_code_ix());
        (Some(entry), mfa)
    } else {
        (
            None,
            Some(&crate::natives::raw::export_fun_entry(funp).info.mfa),
        )
    };
    const KEY_TYPE: Term = Term::atom(atoms::TYPE);
    const KEY_PID: Term = Term::atom(atoms::PID);
    const KEY_MODULE: Term = Term::atom(atoms::MODULE);
    const KEY_NEW_INDEX: Term = Term::atom(atoms::NEW_INDEX);
    const KEY_NEW_UNIQ: Term = Term::atom(atoms::NEW_UNIQ);
    const KEY_INDEX: Term = Term::atom(atoms::INDEX);
    const KEY_UNIQ: Term = Term::atom(atoms::UNIQ);
    const KEY_ENV: Term = Term::atom(atoms::ENV);
    const KEY_REFC: Term = Term::atom(atoms::REFC);
    const KEY_ARITY: Term = Term::atom(atoms::ARITY);
    const KEY_NAME: Term = Term::atom(atoms::NAME);
    let undefined = Term::atom(atoms::UNDEFINED);
    let value = match what {
        KEY_TYPE => Term::atom(if local { atoms::LOCAL } else { atoms::EXTERNAL }),
        KEY_PID if local => crate::erl_init::erts_init_process_id(),
        KEY_PID => undefined,
        // An unloaded local fun still retains its module in its fun entry.
        KEY_MODULE => match mfa {
            Some(mfa) => crate::native_hooks::from_raw(mfa.module),
            None => Term::atom(entry.expect("unloaded local fun entry").module),
        },
        KEY_NEW_INDEX => entry.map_or(undefined, |entry| Term::make_small(i64::from(entry.index))),
        KEY_NEW_UNIQ => entry.map_or(undefined, |entry| {
            TermBuilder::new(&mut arinsal_term::ProcessHeapHandle(p.heap_mut()))
                .new_binary_from_data(&entry.uniq)
        }),
        KEY_INDEX => entry.map_or(undefined, |entry| {
            Term::make_small(i64::from(entry.old_index))
        }),
        KEY_UNIQ => entry.map_or(undefined, |entry| {
            Term::make_small(i64::from(entry.old_uniq))
        }),
        KEY_ENV => {
            let num_free = if local {
                crate::natives::raw::fun_num_free(funp)
            } else {
                0
            };
            let mut hp = p.heap_mut().alloc_halloc(3 + 2 * num_free);
            let mut list = Term::NIL;
            for index in (0..num_free).rev() {
                list =
                    arinsal_term::cons_at(hp, crate::natives::raw::fun_env_at(funp, index), list);
                hp = hp.wrapping_add(2);
            }
            return arinsal_term::tuple2_at(hp, what, list).tagged_word();
        }
        KEY_REFC => {
            if local {
                Term::make_small(1)
            } else {
                undefined
            }
        }
        KEY_ARITY => Term::make_small(i64::from(crate::natives::raw::fun_arity_from(funp))),
        KEY_NAME => match mfa {
            Some(mfa) => crate::native_hooks::from_raw(mfa.function),
            None => Term::NIL,
        },
        _ => return crate::natives::bif::bif_badarg(c_p),
    };
    p.heap_mut().halloc_tuple2(what, value).tagged_word()
}

/// `fun_info_mfa/1`: `{Module, Function, Arity}` of a fun.
// Port of erts/emulator/beam/erl_bif_info.c (fun_info_mfa_1), OTP-29.1.1.
pub(crate) extern "C" fn fun_info_mfa_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let [fun] = crate::bif_table::bif_args::<1>(reg);
    if crate::natives::raw::is_not_any_fun(fun) {
        return crate::natives::bif::bif_badarg(c_p);
    }
    let funp = crate::natives::raw::fun_val(fun);
    let p = &mut crate::CP::bif_p(c_p);
    let hp = p.heap_mut().alloc_halloc(4);
    let (module, name) = if crate::natives::raw::is_local_fun(funp) {
        let entry = crate::natives::raw::local_fun_entry(funp);
        match crate::erl_fun::erts_get_fun_mfa(entry, crate::code_ix::erts_active_code_ix()) {
            // An unloaded fun reports its module and `[]` as its name.
            Some(mfa) => (
                crate::native_hooks::from_raw(mfa.module),
                crate::native_hooks::from_raw(mfa.function),
            ),
            None => (Term::atom(entry.module), Term::NIL),
        }
    } else {
        let mfa = &crate::natives::raw::export_fun_entry(funp).info.mfa;
        (
            crate::native_hooks::from_raw(mfa.module),
            crate::native_hooks::from_raw(mfa.function),
        )
    };
    let arity = Term::small(i64::from(crate::natives::raw::fun_arity_from(funp))).unwrap();
    crate::native_hooks::raw(arinsal_term::tuple3_at(hp, module, name, arity))
}

/// `process_info/1`: `process_info_bif` with `pi_1_keys_list`.
// Port of erts/emulator/beam/erl_bif_info.c:1560 (process_info_1), OTP-29.1.1.
pub(crate) extern "C" fn process_info_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [pid] = crate::bif_table::bif_args::<1>(reg);
    crate::natives::proc::process_info_call(p, pid, None).word()
}

/// `erts_internal:is_process_alive/2`.
// Port of erts/emulator/beam/erl_bif_info.c:4049 (erts_internal_is_process_alive_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_is_process_alive_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [pid, reference] = crate::bif_table::bif_args::<2>(reg);
    if Pid::from_term(pid).is_none() || reference.local_ref_numbers().is_none() {
        return crate::natives::bif::bif_badarg(c_p);
    }
    crate::erts_proc_sched_data(p, |p, esdp| {
        crate::signals::is_process_alive_2(p, esdp, pid, reference)
    })
    .expect("is_process_alive runs on a scheduler")
    .word()
}

/// `get_module_info/1`.
// Port of erts/emulator/beam/erl_bif_info.c:6010 (get_module_info_1), OTP-29.1.1.
pub(crate) extern "C" fn get_module_info_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<1>(reg);
    crate::natives::code::module_info(p, &args).word()
}

/// `get_module_info/2`.
// Port of erts/emulator/beam/erl_bif_info.c:6021 (get_module_info_2), OTP-29.1.1.
pub(crate) extern "C" fn get_module_info_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let args = crate::bif_table::bif_args::<2>(reg);
    crate::natives::code::module_info(p, &args).word()
}

/// `erts_internal:is_system_process/1`.
// Port of erts/emulator/beam/erl_bif_info.c:4932 (erts_internal_is_system_process_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_is_system_process_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [target] = crate::bif_table::bif_args::<1>(reg);
    if let Some(pid) = Pid::from_term(target) {
        let is_system = crate::erl_process::erts_scheduler_if_started()
            .and_then(|scheduler| scheduler.static_flags(pid))
            .is_some_and(|flags| flags & crate::proc_create::ERTS_STC_FLG_SYSTEM_PROC != 0);
        return crate::native_hooks::raw(Term::atom(if is_system {
            atoms::TRUE
        } else {
            atoms::FALSE
        }));
    }
    if is_this_node_external_pid(target) {
        return crate::native_hooks::raw(Term::atom(atoms::FALSE));
    }
    crate::natives::bif::bif_badarg(c_p)
}

/// `erts_internal:process_display/2`.
// Port of erts/emulator/beam/erl_bif_info.c:4133 (erts_internal_process_display_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_process_display_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let [target, display] = crate::bif_table::bif_args::<2>(reg);
    crate::natives::proc::process_display_call(c_p.cast(), target, display).word()
}

/// `erts_internal:system_check/1`.
// Port of erts/emulator/beam/erl_bif_info.c:4949 (erts_internal_system_check_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_internal_system_check_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [selector] = crate::bif_table::bif_args::<1>(reg);
    if selector != crate::atom_cache::put("schedulers") {
        return crate::natives::bif::bif_badarg(c_p);
    }
    erts_system_check_request(p).word()
}

/// `erts_system_check_request`: one reply from each scheduler, then trap to
/// `erts_internal:gather_system_check_result/1`.
// Port of erts/emulator/beam/erl_process.c:1459 (erts_system_check_request) and
// erl_bif_info.c:4952-4956 (`BIF_TRAP1(gather_system_check_res_trap, …)`), OTP-29.1.1.
fn erts_system_check_request(p: &mut crate::CP<'_>) -> Term {
    let reference = crate::natives::erl_bif_unique::erts_make_ref(p);
    crate::erts_proc_sched_data(p, |_, esdp| {
        system_check_raw::request_replies(esdp, reference);
    })
    .expect("system check runs on a scheduler");
    erts_bif_prep_trap_ret(
        p,
        GATHER_SYSTEM_CHECK_RESULT_TRAP
            .get()
            .copied()
            .expect("system check result trap initialized by erl_init"),
        &[reference],
    )
}

#[path = "erl_bif_info/system_check_raw.rs"]
mod system_check_raw;

/// `erts_debug:lcnt_clear/0` without `ERTS_ENABLE_LOCK_COUNT`.
// Port of erts/emulator/beam/erl_bif_info.c:6302 (erts_debug_lcnt_clear_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_lcnt_clear_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    crate::native_hooks::raw(Term::atom(atoms::ERROR))
}

/// `erts_debug:lcnt_collect/0` without `ERTS_ENABLE_LOCK_COUNT`.
// Port of erts/emulator/beam/erl_bif_info.c:6313 (erts_debug_lcnt_collect_0), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_lcnt_collect_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    crate::native_hooks::raw(Term::atom(atoms::ERROR))
}

/// `erts_debug:lcnt_control/1` without `ERTS_ENABLE_LOCK_COUNT`.
// Port of erts/emulator/beam/erl_bif_info.c:6348 (erts_debug_lcnt_control_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_lcnt_control_1(
    c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    crate::natives::bif::bif_badarg(c_p)
}

/// `erts_debug:lcnt_control/2` without `ERTS_ENABLE_LOCK_COUNT`.
// Port of erts/emulator/beam/erl_bif_info.c:6375 (erts_debug_lcnt_control_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_lcnt_control_2(
    c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    crate::natives::bif::bif_badarg(c_p)
}

/// `error_logger:warning_map/0`.
// Port of erts/emulator/beam/erl_bif_info.c:4327 (error_logger_warning_map_0), OTP-29.1.1.
pub(crate) extern "C" fn error_logger_warning_map_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut u64,
    _i: u64,
) -> u64 {
    crate::native_hooks::raw(crate::utils::erts_error_logger_warnings())
}

/// `erts_debug:get_internal_state/1`.
// Port of erts/emulator/beam/erl_bif_info.c:4339 (erts_debug_get_internal_state_1), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_get_internal_state_1(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [selector] = crate::bif_table::bif_args::<1>(reg);
    crate::erts_proc_sched_data(p, |p, esdp| {
        crate::natives::erts_debug::internal_state_get(p, esdp, selector)
    })
    .expect("get_internal_state runs on a scheduler")
    .word()
}

/// `erts_debug:set_internal_state/2`.
// Port of erts/emulator/beam/erl_bif_info.c:5036 (erts_debug_set_internal_state_2), OTP-29.1.1.
pub(crate) extern "C" fn erts_debug_set_internal_state_2(
    c_p: *mut ProcessHeader,
    reg: *mut u64,
    _i: u64,
) -> u64 {
    let p = &mut crate::CP::bif_p(c_p);
    let [selector, value] = crate::bif_table::bif_args::<2>(reg);
    crate::erts_proc_sched_data(p, |p, esdp| {
        crate::natives::erts_debug::internal_state_set(p, esdp, selector, value)
    })
    .expect("set_internal_state runs on a scheduler")
    .word()
}

#[cfg(test)]
mod os_version_tests {
    use super::os_version_number;
    use similar_asserts::assert_eq;

    #[test]
    fn os_version_number_uses_atoi_numeric_prefix() {
        let mut release = "12suffix.34.56";
        assert_eq!(os_version_number(&mut release), 12);
        assert_eq!(release, "34.56");
        assert_eq!(os_version_number(&mut release), 34);
        assert_eq!(os_version_number(&mut release), 56);
    }

    #[test]
    fn os_version_number_leaves_non_numeric_input_unconsumed() {
        let mut release = "suffix.34";
        assert_eq!(os_version_number(&mut release), 0);
        assert_eq!(release, "suffix.34");
    }

    #[test]
    fn is_this_node_external_pid_checks_dist_entry_and_type() {
        crate::boot::test_init_atoms();
        crate::node_tables::erts_init_node_tables();
        let mut heap = arinsal_term::VecHeap::new();
        let (this_atom, this_creation) = arinsal_term::this_node();
        let old_incarnation = arinsal_term::Node::new(this_atom, this_creation.wrapping_add(1));
        let old_pid = arinsal_term::TermBuilder::new(&mut heap).external_pid(old_incarnation, 1, 0);
        assert!(super::is_this_node_external_pid(old_pid));

        let other_atom = arinsal_term::global_atoms()
            .intern("other_node@localhost")
            .unwrap();
        let other_node = arinsal_term::Node::new(other_atom, 1);
        let other_pid = arinsal_term::TermBuilder::new(&mut heap).external_pid(other_node, 1, 0);
        assert!(!super::is_this_node_external_pid(other_pid));

        let old_port_node = arinsal_term::Node::new(this_atom, this_creation.wrapping_add(2));
        let old_port = arinsal_term::TermBuilder::new(&mut heap).external_port(old_port_node, 1);
        assert!(!super::is_this_node_external_pid(old_port));

        assert!(!super::is_this_node_external_pid(
            arinsal_term::Term::pid(1, 0).unwrap()
        ));
        assert!(!super::is_this_node_external_pid(arinsal_term::Term::atom(
            arinsal_term::atoms::FALSE
        )));
    }
}
