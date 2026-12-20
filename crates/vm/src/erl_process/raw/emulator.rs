//! Definitions of the erts functions that the crates below the VM declare in
//! `arinsal_erts_process::raw::emulator` and `arinsal_nif::raw`: they read the one
//! `ErtsSchedulerData` (erl_process.h), which is defined here. The link binds the declarations
//! to these symbols, as beam.smp links erl_alloc_util.c and erl_nif.c with erl_process.c.
// Port of erts/emulator/beam/erl_process.h (erts_get_scheduler_id, erts_sched_local_random),
// erl_process.c (erts_alloc_notify_delayed_dealloc, erts_alloc_ensure_handle_delayed_dealloc_call,
// setup_aux_work_timer), erl_bif_unique.c (erts_make_ref_in_array, unique_integer_bif),
// erl_alloc_util.c (set_alloc_tag) and erl_time_sup.c (erts_get_monotonic_time,
// erts_napi_*, get_now, erts_get_now_cpu), OTP-29.1.1.

use crate::erl_process::{erl_time_sup, sched_data_key};
use arinsal_erts_process::SchedulerType;
use std::sync::atomic::Ordering;

#[unsafe(no_mangle)]
extern "Rust" fn erts_get_scheduler_id() -> usize {
    sched_data_key::erts_get_scheduler_id()
}
const _: arinsal_erts_process::raw::emulator::ErtsGetSchedulerIdFn = erts_get_scheduler_id;

// Port of erts/emulator/beam/erl_process.c (erts_no_schedulers), OTP-29.1.1.
#[unsafe(no_mangle)]
extern "Rust" fn erts_no_schedulers() -> usize {
    crate::erl_process::erts_no_schedulers()
}
const _: arinsal_nif::ErtsNoSchedulersFn = erts_no_schedulers;

#[unsafe(no_mangle)]
extern "Rust" fn erts_current_scheduler_type() -> SchedulerType {
    sched_data_key::current_scheduler_type()
}
const _: arinsal_erts_process::raw::emulator::ErtsCurrentSchedulerTypeFn =
    erts_current_scheduler_type;

#[unsafe(no_mangle)]
extern "Rust" fn erts_sched_local_random(additional_seed: u64) -> u32 {
    sched_data_key::erts_sched_local_random(additional_seed)
}
const _: arinsal_erts_process::raw::emulator::ErtsSchedLocalRandomFn = erts_sched_local_random;

#[unsafe(no_mangle)]
extern "Rust" fn erts_make_ref_in_array(ref_n: &mut [u32; 3]) {
    sched_data_key::erts_make_ref_in_array(ref_n);
}
const _: arinsal_erts_process::raw::emulator::ErtsMakeRefInArrayFn = erts_make_ref_in_array;

#[unsafe(no_mangle)]
extern "Rust" fn erts_unique_integer(positive: bool) -> i128 {
    sched_data_key::erts_unique_integer(positive)
}
const _: arinsal_erts_process::raw::emulator::ErtsUniqueIntegerFn = erts_unique_integer;

#[unsafe(no_mangle)]
extern "Rust" fn erts_alloc_notify_delayed_dealloc(ix: usize) {
    sched_data_key::erts_alloc_notify_delayed_dealloc(ix);
}
const _: arinsal_erts_process::raw::emulator::ErtsAllocNotifyDelayedDeallocFn =
    erts_alloc_notify_delayed_dealloc;

#[unsafe(no_mangle)]
extern "Rust" fn erts_alloc_ensure_handle_delayed_dealloc_call(ix: usize) {
    sched_data_key::erts_alloc_ensure_handle_delayed_dealloc_call(ix);
}
const _: arinsal_erts_process::raw::emulator::ErtsAllocEnsureHandleDelayedDeallocCallFn =
    erts_alloc_ensure_handle_delayed_dealloc_call;

// erts_set_aux_work_timeout: `setup_aux_work_timer(erts_get_scheduler_data())`.
#[unsafe(no_mangle)]
extern "Rust" fn erts_setup_aux_work_timer() {
    sched_data_key::with_scheduler_data(crate::erl_process::setup_aux_work_timer);
}
const _: arinsal_erts_process::raw::emulator::ErtsSetupAuxWorkTimerFn = erts_setup_aux_work_timer;

#[unsafe(no_mangle)]
extern "Rust" fn erts_get_monotonic_time_null() -> i64 {
    erl_time_sup::erts_get_monotonic_time_opt(None)
}
const _: arinsal_erts_process::raw::emulator::ErtsGetMonotonicTimeNullFn =
    erts_get_monotonic_time_null;

#[unsafe(no_mangle)]
extern "Rust" fn erts_napi_convert_time_unit(val: i64, from: i32, to: i32) -> i64 {
    erl_time_sup::erts_napi_convert_time_unit(val, from, to)
}
const _: arinsal_nif::ErtsNapiConvertTimeUnitFn = erts_napi_convert_time_unit;

#[unsafe(no_mangle)]
extern "Rust" fn erts_napi_monotonic_time(time_unit: i32) -> i64 {
    erl_time_sup::erts_napi_monotonic_time(time_unit)
}
const _: arinsal_nif::ErtsNapiMonotonicTimeFn = erts_napi_monotonic_time;

#[unsafe(no_mangle)]
extern "Rust" fn erts_napi_time_offset(time_unit: i32) -> i64 {
    erl_time_sup::erts_napi_time_offset(time_unit)
}
const _: arinsal_nif::ErtsNapiTimeOffsetFn = erts_napi_time_offset;

#[unsafe(no_mangle)]
extern "Rust" fn erts_get_now_micros() -> i64 {
    erl_time_sup::get_now_micros()
}
const _: arinsal_nif::ErtsGetNowMicrosFn = erts_get_now_micros;

#[unsafe(no_mangle)]
extern "Rust" fn erts_get_now_cpu() -> (i64, i64, i64) {
    erl_time_sup::erts_get_now_cpu()
}
const _: arinsal_nif::ErtsGetNowCpuFn = erts_get_now_cpu;

/// The scheduler part of `set_alloc_tag`: `(id_atom_index, term)`.
///
/// Attribution priority matches `erl_alloc_util.c:817-848` (`set_alloc_tag`):
/// 1. Default `(default_id, 0)` (`am_system`, `THE_NON_VALUE`).
/// 2. If `esdp->current_nif` is set and its module is loaded, `id = mod->module`.
/// 3. If `esdp->current_port` is set (takes precedence over `current_process` during immediate
///    driver calls), `id = p->drv_ptr->name_atom` and `term = p->common.id`.
/// 4. Else if `esdp->current_process` is set, `term = make_cp(p->i)` when `code_atags` else
///    `p->common.id`.
// Port of erts/emulator/beam/erl_alloc_util.c:817-848 (`set_alloc_tag`), OTP-29.1.1.
#[unsafe(no_mangle)]
extern "Rust" fn erts_current_alloc_origin(code_atags: bool, default_id: u32) -> (u32, u64) {
    let mut id = default_id;
    let mut term = 0u64;
    sched_data_key::erts_get_scheduler_data(|esdp| {
        // SAFETY: each non-null `current_nif` / `current_port` / `current_process` pointer is set
        // on this scheduler thread only while the pointed-to `ErlNifEnv`/`ErtsModuleNif`,
        // `Port`/`erts_driver_t`, or `Process` is live, and cleared before it can be freed or
        // moved. A loaded library points to a published module table entry, whose atom is
        // immutable across code-index changes.
        unsafe {
            let current_nif = esdp.current_nif.get();
            if !current_nif.is_null() {
                let lib = &*arinsal_nif::ErlNifEnv::module(current_nif);
                let module = lib.erts_nif_get_module().cast::<crate::module::Module>();
                if let Some(module) = module.as_ref() {
                    id = module.module.0;
                }
            }
            let current_port = esdp.current_port.get();
            if !current_port.is_null() {
                id = (*current_port).driver.name_atom().0;
                term = (*current_port).common.id.load(Ordering::Relaxed);
            } else {
                let current_process = esdp.current_process.get();
                if !current_process.is_null() {
                    // `p->i` / `p->common.id` read in place: the slice running the process
                    // may hold it borrowed mutably further up this thread's stack.
                    term = if code_atags {
                        crate::beam_ranges::erts_tier2_code_pc(
                            (&raw const (*current_process).heap.abi.i).read().addr(),
                        ) as u64
                    } else {
                        (*current_process)
                            .heap
                            .abi
                            .common
                            .id
                            .load(std::sync::atomic::Ordering::Relaxed)
                    };
                }
            }
        }
    });
    (id, term)
}
const _: arinsal_erts_process::raw::emulator::ErtsCurrentAllocOriginFn = erts_current_alloc_origin;

#[cfg(test)]
mod tests {
    use super::erts_current_alloc_origin;
    use std::ptr;
    use std::sync::atomic::Ordering;

    const AM_SYSTEM: u32 = 7;

    // erl_alloc_util.c:817-848 (set_alloc_tag) on a scheduler thread: NIF module, then port
    // over process, then `make_cp(p->i)` with code tags.
    #[test]
    fn set_alloc_tag_origin_priority_matches_erts() {
        let _scheduler = crate::boot::test_scheduler_unstarted(1);
        let esdp = crate::sched_data_key::erts_scheduler_ix(0);

        let fake_pid: u64 = (1u64 << 4) | 3;
        let fake_cp: u64 = 0x1000_0000;
        let mut process = crate::EmptyProcess::new();
        *process.heap.abi.common.id.get_mut() = fake_pid;
        process.heap.abi.i = arinsal_term::ErtsCodePtr::from_addr(fake_cp as usize);
        let current_process = std::ptr::from_mut::<crate::Process>(&mut process);
        let fake_port_id: u64 = (2u64 << 4) | 7;
        let driver = crate::drv::io::fd_driver();
        // create_port's block for a port-locked driver without a busy port queue.
        let size = crate::drv::ports::raw::PORT_SIZE
            + crate::drv::ports::raw::PORT_MTX_SIZE
            + b"fd\0".len();
        let block = crate::drv::ports::raw::PortBlock::alloc_fnf(size).expect("port allocation");
        let port = crate::drv::ports::raw::NewPort::init(
            block,
            0,
            None,
            b"fd",
            driver,
            crate::Pid::from_pixdata(1),
        );
        let port_ptr = port.as_ptr();
        // SAFETY: the test owns this unpublished port and there are no scheduler threads.
        unsafe { (*port_ptr).common.id.store(fake_port_id, Ordering::Relaxed) };
        let atom = arinsal_term::global_atoms().intern("zlib").unwrap();
        let module = crate::module::erts_put_module(atom);
        let image =
            arinsal_nif::static_nif_image(arinsal_nif_zlib::zlib_nif_init(), "zlib").unwrap();
        let lib = image.create_lib(ptr::from_ref(module).cast());
        // SAFETY: this test owns the unpublished process, module reference and NIF environment.
        let mut env = unsafe {
            arinsal_nif::ErlNifEnv::from_process(
                current_process.cast(),
                &raw const lib,
                ptr::null(),
            )
        };

        // A thread without scheduler data: `am_system`, THE_NON_VALUE.
        assert_eq!(erts_current_alloc_origin(false, AM_SYSTEM), (AM_SYSTEM, 0));

        crate::sched_data_key::set_sched_data(esdp);
        assert_eq!(erts_current_alloc_origin(false, AM_SYSTEM), (AM_SYSTEM, 0));
        esdp.current_process.set(current_process);
        assert_eq!(
            erts_current_alloc_origin(false, AM_SYSTEM),
            (AM_SYSTEM, fake_pid)
        );
        esdp.current_nif.set(&raw mut env);
        assert_eq!(
            erts_current_alloc_origin(false, AM_SYSTEM),
            (atom.0, fake_pid)
        );
        esdp.current_port.set(port_ptr.cast_const());
        assert_eq!(
            erts_current_alloc_origin(false, AM_SYSTEM),
            (driver.name_atom().0, fake_port_id)
        );
        esdp.current_port.set(std::ptr::null());
        port.free_unpublished();
        lib.clear_module();
        assert_eq!(
            erts_current_alloc_origin(false, AM_SYSTEM),
            (AM_SYSTEM, fake_pid)
        );
        esdp.current_nif.set(std::ptr::null());
        assert_eq!(
            erts_current_alloc_origin(true, AM_SYSTEM),
            (AM_SYSTEM, fake_cp)
        );
        esdp.current_process.set(std::ptr::null_mut());
    }
}
