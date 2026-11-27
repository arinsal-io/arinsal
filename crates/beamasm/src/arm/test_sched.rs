//! Byte-test scheduler for the generated `process_main` (erts/emulator/beam/jit/arm/
//! process_main.cpp, emit_process_main), OTP-29.1.1, as `x86::test_sched` is for x86: native
//! code under test runs the way the VM runs it, in a scheduler thread's `process_main` with
//! the register file on that thread's stack. The fixture `erts_schedule` hands each job's
//! process to the loop and, when the loop schedules it out, reports the exit back: returned
//! when the process went through `beam_normal_exit`, yielded otherwise.
//!
//! The process is the job's own header: `c_p->def_arg_reg[5]` (REDS_IN) lies inside it, and
//! a test's trailing fields (`state`, a receive's save pointer) stay where its fragments
//! read them. A test function is entered like the first function of a new process, with a
//! return address that records the return and goes to `do_schedule` (the test's
//! `beam_normal_exit`, without the exit: fixtures look at the process afterwards).

use std::cell::RefCell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

use arinsal_a64::{buf::CodeBuffer, enc::Gpr, exec::CodeMemory};

use super::beam_asm_global::{BeamGlobalAssembler, ProcessMainRuntime};
use crate::{ExitReason, ProcessHeader, SchedulerRegisters};

/// `offsetof(Process, def_arg_reg[5])` of the byte-test process (its header).
pub const DEF_ARG_REG5_OFFSET: u32 =
    (core::mem::offset_of!(ProcessHeader, def_arg_reg) + 5 * 8) as u32;

/// One native entry: the process `header` enters `entry` with the register state of
/// `regs` (copied in and back out); the exit comes back on `done`.
struct Job {
    header: usize,
    regs: usize,
    entry: usize,
    done: SyncSender<ExitReason>,
}

struct Runner {
    jobs: Receiver<Job>,
    /// `esdp->registers` of this scheduler thread, filled by the `process_main` prologue.
    registers: *mut *mut SchedulerRegisters,
    current: Option<Job>,
}

thread_local! {
    static RUNNER: RefCell<Option<Runner>> = const { RefCell::new(None) };
}

/// The function the running job enters, read by [`entry_trampoline`] code.
static ENTRY: AtomicUsize = AtomicUsize::new(0);
/// The running job returned from its function (written by the trampoline's return stub).
static RETURNED: AtomicBool = AtomicBool::new(false);
/// `the_active_code_index` of the byte tests: the running job's `active_code_ix`. Generated
/// code reads it by symbol (`emit_leave_runtime` with `Update::CODE_INDEX`), as erts does.
#[allow(non_upper_case_globals)]
#[unsafe(no_mangle)]
static the_active_code_index: AtomicU32 = AtomicU32::new(0);
/// `erts_system_monitor_long_schedule`: never monitored.
static LONG_SCHEDULE: u64 = 0;

extern "C" fn copy_registers(_: *mut ProcessHeader, _: *mut u64) {}

extern "C" fn psd_get(_: *mut ProcessHeader, _: i32) -> *mut core::ffi::c_void {
    core::ptr::null_mut()
}

extern "C" fn check_monitor_long_schedule(_: *mut ProcessHeader, _: u64, _: usize) {
    unreachable!("byte tests do not monitor long_schedule")
}

extern "C" fn timestamp_millis() -> u64 {
    0
}

/// `handle_error` of the scheduler's own fragments: no catch.
extern "C" fn no_catch(
    _: *mut ProcessHeader,
    _: usize,
    _: *mut u64,
    _: *const arinsal_term::ErtsCodeMfa,
) -> usize {
    0
}

extern "C" fn receive_helper(
    _: *mut ProcessHeader,
    _: i32,
    _: i32,
    _: *mut u64,
    _: *mut i32,
) -> i32 {
    unreachable!("the scheduler's fragments loop no mailbox")
}

extern "C" fn decode_dist(
    _: *mut ProcessHeader,
    _: *mut crate::ErtsMessage,
) -> *mut crate::ErtsMessage {
    unreachable!("the scheduler's fragments loop no mailbox")
}

extern "C" fn wait(_: *mut ProcessHeader, _: usize) {
    unreachable!("the scheduler's fragments wait for nothing")
}

/// The scheduler entry points the global code of a byte test calls: every
/// `BeamGlobalAssembler` of a byte test schedules out through this scheduler.
pub fn process_main_runtime() -> ProcessMainRuntime {
    ProcessMainRuntime {
        schedule: erts_schedule as *const () as usize,
        copy_in_registers: copy_registers as *const () as usize,
        copy_out_registers: copy_registers as *const () as usize,
        psd_get: psd_get as *const () as usize,
        check_monitor_long_schedule: check_monitor_long_schedule as *const () as usize,
        timestamp_millis: timestamp_millis as *const () as usize,
        system_monitor_long_schedule: std::ptr::from_ref(&LONG_SCHEDULE) as usize,
        active_code_index: the_active_code_index.as_ptr() as usize,
    }
}

/// `c_p->i` of every job: enters [`ENTRY`] with the return stub in LR, as `i_apply_only` of
/// `beam_run_process` enters a new process's first function with `beam_normal_exit`. A byte
/// test states the float registers its function starts with (FREG0..7, d8-d15, which no
/// context switch saves), so the trampoline loads them from the job's `f_reg_array` and the
/// return stub stores them back. The return stub sets [`RETURNED`] and goes to `do_schedule`.
fn entry_trampoline(do_schedule: usize) -> usize {
    use arinsal_a64::enc::VecReg;
    let f_reg = |i: u8| super::beam_asm::F_REG_ARRAY_REF + 8 * u32::from(i);
    let mut code = CodeBuffer::new();
    let returned = code.new_label();
    code.emit(|e| {
        for i in 0..8 {
            e.ldr_d_uoff(VecReg(8 + i), Gpr::x(19), f_reg(i))?;
        }
        e.mov_const(Gpr::x(9), ENTRY.as_ptr() as u64)?;
        e.ldr_uoff(Gpr::x(9), Gpr::x(9), 0)
    })
    .unwrap();
    code.adr(Gpr::x(30), returned).unwrap();
    code.emit(|e| e.br(Gpr::x(9))).unwrap();
    code.bind(returned).unwrap();
    code.emit(|e| {
        for i in 0..8 {
            e.str_d_uoff(VecReg(8 + i), Gpr::x(19), f_reg(i))?;
        }
        e.mov_const(Gpr::x(9), RETURNED.as_ptr() as u64)?;
        e.mov_const(Gpr::x(10), 1)?;
        e.strb_uoff(Gpr::w(10), Gpr::x(9), 0)?;
        e.mov_const(Gpr::x(17), do_schedule as u64)?;
        e.br(Gpr::x(17))
    })
    .unwrap();
    let (words, table) = code.finish_with_labels().unwrap();
    let mut bytes = words
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect::<Vec<_>>();
    let mut memory = CodeMemory::new(bytes.len()).unwrap();
    let offset = memory.alloc(bytes.len()).unwrap();
    table.relocate(&mut bytes, memory.ptr_at(offset) as usize);
    memory.write_bytes(offset, &bytes).unwrap();
    let address = memory.ptr_at(offset) as usize;
    // erts never releases the global code.
    Box::leak(Box::new(memory));
    address
}

/// The fragments module code of a byte test calls (`BeamModuleAssembler::ga`): those of the
/// test scheduler's global code, for a test that builds no `BeamGlobalAssembler` of its own.
pub fn yield_entries() -> super::beam_asm_global::YieldEntries {
    scheduler().2
}

/// The process-wide global code with `process_main`, the entry trampoline, and the job
/// queue of its scheduler thread.
#[allow(clippy::type_complexity)]
fn scheduler() -> &'static (
    std::sync::Mutex<SyncSender<Job>>,
    usize,
    super::beam_asm_global::YieldEntries,
) {
    static SCHEDULER: OnceLock<(
        std::sync::Mutex<SyncSender<Job>>,
        usize,
        super::beam_asm_global::YieldEntries,
    )> = OnceLock::new();
    SCHEDULER.get_or_init(|| {
        let ga = BeamGlobalAssembler::new(
            super::beam_asm_global::ProcessOffsets {
                state: 0,
                sig_qs_save: 0,
                message_term: 0,
                def_arg_reg5: DEF_ARG_REG5_OFFSET,
            },
            0,
            no_catch as *const () as usize,
            0,
            receive_helper,
            decode_dist,
            wait,
            wait,
            Default::default(),
            process_main_runtime(),
        )
        .unwrap();
        let process_main = ga.get_process_main();
        let trampoline = entry_trampoline(ga.do_schedule());
        let entries = ga.yield_entries();
        // erts never releases the global code.
        Box::leak(Box::new(ga));
        let (tx, rx) = sync_channel::<Job>(0);
        std::thread::Builder::new()
            .name("test_process_main".into())
            .spawn(move || {
                let registers = Box::leak(Box::new(core::ptr::null_mut::<SchedulerRegisters>()));
                let registers: *mut *mut SchedulerRegisters = registers;
                RUNNER.with(|runner| {
                    *runner.borrow_mut() = Some(Runner {
                        jobs: rx,
                        registers,
                        current: None,
                    });
                });
                // SAFETY: `process_main` is the emitted `void process_main(ErtsSchedulerData
                // *)` taking `&esdp->registers`; it runs for the thread's life on this
                // thread's outermost frame, and the fixture `erts_schedule` below serves it.
                let process_main: extern "C" fn(*mut *mut SchedulerRegisters) -> ! =
                    unsafe { core::mem::transmute(process_main) };
                process_main(registers)
            })
            .unwrap();
        (std::sync::Mutex::new(tx), trampoline, entries)
    })
}

/// Runs native code at `entry` for the process `header` with the register state `regs`
/// (X and float registers, `tmp_mem`, `active_code_ix`), through the generated
/// `process_main`; returns the exit and leaves the register state in `regs`.
pub(crate) fn enter(
    header: &mut ProcessHeader,
    regs: &mut SchedulerRegisters,
    entry: usize,
) -> ExitReason {
    let (done, exit) = sync_channel(1);
    scheduler()
        .0
        .lock()
        .unwrap()
        .send(Job {
            header: std::ptr::from_mut(header) as usize,
            regs: std::ptr::from_mut(regs) as usize,
            entry,
            done,
        })
        .unwrap();
    exit.recv().unwrap()
}

fn copy_state(to: &mut SchedulerRegisters, from: &SchedulerRegisters) {
    to.x_reg_array = from.x_reg_array;
    to.f_reg_array = from.f_reg_array;
    to.tmp_mem = from.tmp_mem;
    to.extra_tmp = from.extra_tmp;
    to.entry_return = from.entry_return;
    to.active_code_ix = from.active_code_ix;
}

/// The register file of this scheduler thread and the register state of `job`.
fn job_parts<'a>(
    registers: *mut *mut SchedulerRegisters,
    job: &Job,
) -> (&'a mut SchedulerRegisters, &'a mut SchedulerRegisters) {
    // SAFETY: the prologue stored the stack address of the register file before the first
    // `erts_schedule`, and this thread is its only user; the job's sender blocks in `enter`
    // until `done`, so its registers outlive the job and are not touched meanwhile.
    unsafe {
        (
            &mut **registers,
            &mut *(job.regs as *mut SchedulerRegisters),
        )
    }
}

/// The fixture `erts_schedule(NULL, p, calls)`: schedules out `p` (the running job: its
/// registers go back to the job and its exit is reported), then waits for the next job and
/// returns its process.
extern "C" fn erts_schedule(
    _: *mut core::ffi::c_void,
    p: *mut ProcessHeader,
    calls: i32,
) -> *mut ProcessHeader {
    let trampoline = scheduler().1;
    RUNNER.with(|runner| {
        let mut runner = runner.borrow_mut();
        let runner = runner
            .as_mut()
            .expect("erts_schedule on the test scheduler");
        if !p.is_null() {
            let job = runner.current.take().expect("a job is running");
            assert_eq!(p as usize, job.header);
            let (file, regs) = job_parts(runner.registers, &job);
            copy_state(regs, file);
            // `FCALLS` when the process left: REDS_IN (`def_arg_reg[5]`) less the reductions
            // the slice used, for fixtures that look at what the code charged.
            // SAFETY: as in `job_parts`, the job's header is alive and only this thread
            // touches it.
            unsafe {
                (*p).fcalls = (*p).def_arg_reg[5].tagged_word() as i32 - calls;
            }
            let exit = if RETURNED.swap(false, Ordering::Relaxed) {
                ExitReason::Returned
            } else {
                ExitReason::Yield
            };
            job.done.send(exit).unwrap();
        }
        assert!(runner.current.is_none(), "{p:p} is scheduled out");
        let job = runner.jobs.recv().expect("test scheduler queue");
        let (file, regs) = job_parts(runner.registers, &job);
        copy_state(file, regs);
        the_active_code_index.store(regs.active_code_ix as u32, Ordering::Relaxed);
        ENTRY.store(job.entry, Ordering::Relaxed);
        let header = job.header as *mut ProcessHeader;
        // SAFETY: the job's sender blocks in `enter` until `done`, so its header is alive
        // and only this scheduler thread touches it.
        unsafe { (*header).i = trampoline as *const core::ffi::c_void };
        runner.current = Some(job);
        header
    })
}
