// Port of erts/emulator/beam/erl_port_task.c (ErtsPortTask, ErtsPortTaskHandle,
// ErtsPortTaskHandleList, port_task_alloc, port_task_free, schedule_port_task_free,
// set_handle, set_tmp_handle, reset_handle, handle2task, reset_port_task_handle,
// schedule_port_task_handle_list_free), OTP-29.1.1.
//
// The raw-memory side of port tasks: a task is one `erts_alloc(ERTS_ALC_T_PORT_TASK)` block
// linked through `u.alive.next` into exactly one task queue; a handle is an atomic pointer to
// the task. The queue that pops a task frees it with a thread-progress later op, so a thread
// that read the pointer from a handle under a thread-progress delay may still dereference it.

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_thr_progress::ErtsThrPrgrLaterOp;
use std::alloc::Layout;
use std::cell::{Cell, UnsafeCell};
use std::mem::MaybeUninit;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering};

use super::{STATE_SCHEDULED, SigCallback, SigOp};
use crate::drv::{CommandVector, Port};
use crate::port::drv_sig::{ProcSigData, ProcSigPayload};

/// `ErtsPortTaskType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(super) enum ErtsPortTaskType {
    /// `ERTS_PORT_TASK_INPUT`.
    Input = 0,
    /// `ERTS_PORT_TASK_OUTPUT`.
    Output = 1,
    /// `ERTS_PORT_TASK_TIMEOUT`.
    Timeout,
    /// `ERTS_PORT_TASK_DIST_CMD`.
    DistCmd,
    /// `ERTS_PORT_TASK_PROC_SIG`.
    ProcSig,
}

/// `ErtsPortTaskTypeData`.
pub(super) enum ErtsPortTaskTypeData {
    /// Timeout and dist command tasks carry no data.
    None,
    /// `td.io`: the event and whether a scheduler pollset reported it (`is_scheduler_event`).
    Io { fd: i32, is_scheduler_event: bool },
    /// `td.psig`: the callback and its `ErtsProc2PortSigData`.
    Psig {
        callback: SigCallback,
        data: ProcSigData,
    },
}

/// The vector placed after an outputv task by `erts_port_task_alloc_p2p_sig_data_extra`.
#[derive(Default)]
pub(crate) struct ScheduledOutputv(Option<NonNull<Cell<CommandVector>>>);

impl ScheduledOutputv {
    /// Move the vector into the driver call, or release it when the operation aborts.
    pub(crate) fn take(&self) -> CommandVector {
        let pieces = self.0.expect("outputv task has a vector");
        // SAFETY: this points to the initialized tail of the live task. The atomic task
        // state admits a single consumer, which owns the vector until the callback returns.
        unsafe { pieces.as_ref() }.take()
    }
}

impl Drop for ScheduledOutputv {
    fn drop(&mut self) {
        if let Some(pieces) = self.0 {
            // SAFETY: the task still owns its initialized tail, and thread progress has
            // excluded callback users (or the task was never submitted).
            unsafe { pieces.as_ptr().drop_in_place() };
        }
    }
}

/// `ErtsPortTask`. `u.alive` and `u.release` are separate fields here; the release node is
/// only written once the task left every queue.
pub(super) struct ErtsPortTask {
    state: AtomicU32,
    ty: ErtsPortTaskType,
    /// `u.alive.next`: the next task in the queue this task is in, under the scheduler lock.
    next: AtomicPtr<ErtsPortTask>,
    /// `u.alive.handle`: the handle `set_handle` published, null for a temporary handle.
    handle: AtomicPtr<ErtsPortTaskHandle>,
    /// `u.alive.flags`: `ERTS_PT_FLG_*`.
    flags: u32,
    /// `u.alive.td`: metadata can be read by queue owners; only the state winner runs the
    /// callback and consumes its payload.
    td: ErtsPortTaskTypeData,
    /// `u.release`.
    release: UnsafeCell<MaybeUninit<ErtsThrPrgrLaterOp>>,
}

/// A pointer to a live `ErtsPortTask`: a task stays live while it is in a queue, and after
/// it left the queues until thread progress has run its free later op.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct TaskPtr(NonNull<ErtsPortTask>);

// SAFETY: tasks move between scheduler threads in queues guarded by the port scheduler lock;
// shared fields are atomics and `td` is touched only by the thread that won the state.
unsafe impl Send for TaskPtr {}

impl std::ops::Deref for TaskPtr {
    type Target = ErtsPortTask;

    fn deref(&self) -> &ErtsPortTask {
        // SAFETY: a TaskPtr is created by port_task_alloc and used only while the task is in
        // a queue, owned by the thread that took it out, or read under a thread-progress
        // delay; it is freed only by port_task_free or the thread-progress later op.
        unsafe { self.0.as_ref() }
    }
}

impl ErtsPortTask {
    pub(super) fn ty(&self) -> ErtsPortTaskType {
        self.ty
    }

    pub(super) fn flags(&self) -> u32 {
        self.flags
    }

    pub(super) fn state(&self) -> u32 {
        self.state.load(Ordering::Acquire)
    }

    /// `erts_atomic32_cmpxchg_nob(&ptp->state, to, ERTS_PT_STATE_SCHEDULED)`.
    pub(super) fn claim(&self, to: u32) -> bool {
        self.state
            .compare_exchange(STATE_SCHEDULED, to, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(super) fn set_state(&self, state: u32) {
        self.state.store(state, Ordering::Release);
    }

    pub(super) fn next(&self) -> Option<TaskPtr> {
        NonNull::new(self.next.load(Ordering::Relaxed)).map(TaskPtr)
    }

    pub(super) fn set_next(&self, next: Option<TaskPtr>) {
        self.next.store(
            next.map_or(ptr::null_mut(), |t| t.0.as_ptr()),
            Ordering::Relaxed,
        );
    }

    /// `task_caller`: the sender of a process to port signal, `ERTS_INVALID_PID` otherwise.
    pub(super) fn caller(&self) -> u64 {
        match &self.td {
            ErtsPortTaskTypeData::Psig { data, .. } => data.caller,
            _ => super::INVALID_CALLER,
        }
    }

    /// `erts_proc2port_sig_command_data_size`.
    pub(super) fn size(&self) -> usize {
        match &self.td {
            ErtsPortTaskTypeData::Psig { data, .. } => data.command_data_size(),
            _ => 0,
        }
    }

    /// `td.io.event`.
    pub(super) fn io_fd(&self) -> i32 {
        match &self.td {
            ErtsPortTaskTypeData::Io { fd, .. } => *fd,
            _ => unreachable!("I/O data of a non-I/O port task"),
        }
    }

    /// `td.io.is_scheduler_event`.
    pub(super) fn is_scheduler_event(&self) -> bool {
        match &self.td {
            ErtsPortTaskTypeData::Io {
                is_scheduler_event, ..
            } => *is_scheduler_event,
            _ => unreachable!("I/O data of a non-I/O port task"),
        }
    }

    /// Invoke `td.psig.callback` with its inline data, owned by the task's state winner.
    pub(super) fn invoke_signal(&self, port: Option<&Port>, state: u32, op: SigOp) -> i32 {
        let ErtsPortTaskTypeData::Psig { callback, data } = &self.td else {
            unreachable!("process signal callback of a non-signal port task");
        };
        callback(port, state, op, data)
    }
}

/// `port_task_alloc()` with the fields `erts_port_task_schedule` / `p2p_sig_data_init` set.
// Port of erts/emulator/beam/erl_port_task.c (port_task_alloc, erts_port_task_schedule,
// p2p_sig_data_init), OTP-29.1.1.
pub(super) fn port_task_alloc(
    ty: ErtsPortTaskType,
    flags: u32,
    td: ErtsPortTaskTypeData,
) -> TaskPtr {
    alloc_task(ty, flags, td, None)
}

// Port of erts/emulator/beam/erl_port_task.c (erts_port_task_alloc_p2p_sig_data,
// erts_port_task_alloc_p2p_sig_data_extra and p2p_sig_data_init), OTP-29.1.1.
pub(super) fn port_task_alloc_p2p_sig_data(
    data: ProcSigData,
    callback: SigCallback,
    flags: u32,
    pieces: Option<CommandVector>,
) -> TaskPtr {
    alloc_task(
        ErtsPortTaskType::ProcSig,
        flags,
        ErtsPortTaskTypeData::Psig { callback, data },
        pieces,
    )
}

fn alloc_task(
    ty: ErtsPortTaskType,
    flags: u32,
    mut td: ErtsPortTaskTypeData,
    pieces: Option<CommandVector>,
) -> TaskPtr {
    let layout = Layout::new::<ErtsPortTask>();
    let (layout, extra_offset) = if pieces.is_some() {
        layout.extend(Layout::new::<Cell<CommandVector>>()).unwrap()
    } else {
        (layout, 0)
    };
    let bytes = layout.size();
    let block = erts_alloc_fnf(ErtsAlcType::PORT_TASK, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PORT_TASK, bytes))
        .cast::<ErtsPortTask>();
    // SAFETY: this unpublished block holds an aligned ErtsPortTask and, when pieces are
    // supplied, an aligned Cell<CommandVector> at extra_offset. The payload owns its drop.
    unsafe {
        if let Some(pieces) = pieces {
            let ErtsPortTaskTypeData::Psig {
                data:
                    ProcSigData {
                        payload: ProcSigPayload::Outputv { vector, .. },
                        ..
                    },
                ..
            } = &mut td
            else {
                unreachable!("only an outputv task has a vector");
            };
            let extra = block
                .cast::<u8>()
                .add(extra_offset)
                .cast::<Cell<CommandVector>>();
            extra.write(Cell::new(pieces));
            *vector = ScheduledOutputv(Some(extra));
        }
        block.as_ptr().write(ErtsPortTask {
            state: AtomicU32::new(STATE_SCHEDULED),
            ty,
            next: AtomicPtr::new(ptr::null_mut()),
            handle: AtomicPtr::new(ptr::null_mut()),
            flags,
            td,
            release: UnsafeCell::new(MaybeUninit::uninit()),
        });
    }
    TaskPtr(block)
}

/// `port_task_free(ptp)`: the task was never published or every queue and handle released it.
pub(super) fn port_task_free(task: TaskPtr) {
    // SAFETY: the caller owns the last reference to the block allocated by port_task_alloc.
    unsafe { ptr::drop_in_place(task.0.as_ptr()) };
    erts_free(ErtsAlcType::PORT_TASK, task.0.cast());
}

/// `schedule_port_task_free(ptp)`: free the task after thread progress, so handle readers that
/// delay thread progress may still read it.
pub(super) fn schedule_port_task_free(task: TaskPtr) {
    let lop = task.release.get().cast::<ErtsThrPrgrLaterOp>();
    // SAFETY: the task left every queue and its owner gave it up; `u.release` is unused until
    // now and lives in the task block until call_port_task_free.
    unsafe { lop.write(ErtsThrPrgrLaterOp::new()) };
    crate::drv::misc_aux_work::erts_schedule_thr_prgr_later_cleanup_op_from_thread(
        call_port_task_free,
        task.0.as_ptr().cast(),
        lop,
        size_of::<ErtsPortTask>(),
    );
}

fn call_port_task_free(task: *mut ()) {
    // SAFETY: the later op owns the task scheduled for freeing by schedule_port_task_free.
    port_task_free(TaskPtr(unsafe { NonNull::new_unchecked(task.cast()) }));
}

/// `ErtsPortTaskHandle`: an atomic pointer to the scheduled task, null when none is.
#[derive(Default)]
pub struct ErtsPortTaskHandle(AtomicPtr<ErtsPortTask>);

// SAFETY: the handle is a single atomic word; the task it names is only dereferenced under the
// rules of TaskPtr.
unsafe impl Send for ErtsPortTaskHandle {}
// SAFETY: as above.
unsafe impl Sync for ErtsPortTaskHandle {}

impl ErtsPortTaskHandle {
    /// `erts_port_task_handle_init`.
    pub const fn new() -> Self {
        Self(AtomicPtr::new(ptr::null_mut()))
    }

    /// `erts_port_task_is_scheduled`.
    pub fn is_scheduled(&self) -> bool {
        !self.0.load(Ordering::Acquire).is_null()
    }

    /// `handle2task`: the caller delays thread progress while it uses the task.
    pub(super) fn handle2task(&self) -> Option<TaskPtr> {
        NonNull::new(self.0.load(Ordering::Acquire)).map(TaskPtr)
    }

    /// `reset_port_task_handle`.
    pub(crate) fn reset(&self) {
        self.0.store(ptr::null_mut(), Ordering::Release);
    }

    fn publish(&self, task: TaskPtr) {
        self.0.store(task.0.as_ptr(), Ordering::Release);
    }
}

impl std::fmt::Debug for ErtsPortTaskHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ErtsPortTaskHandle")
            .field("scheduled", &self.is_scheduled())
            .finish()
    }
}

/// `set_handle(ptp, pthp)`: the holder of `pthp` keeps it in place until the task resets it
/// or the task is aborted.
pub(super) fn set_handle(task: TaskPtr, pthp: Option<&ErtsPortTaskHandle>) {
    task.handle.store(
        pthp.map_or(ptr::null_mut(), |h| ptr::from_ref(h).cast_mut()),
        Ordering::Relaxed,
    );
    if let Some(pthp) = pthp {
        pthp.publish(task);
    }
}

/// `set_tmp_handle(ptp, pthp)`: the task does not know the handle; the caller aborts the task
/// or detaches the handle before thread progress.
pub(super) fn set_tmp_handle(task: TaskPtr, pthp: Option<&ErtsPortTaskHandle>) {
    task.handle.store(ptr::null_mut(), Ordering::Relaxed);
    if let Some(pthp) = pthp {
        pthp.publish(task);
    }
}

/// `reset_executed_io_task_handle(prt, ptp)`.
// Port of erts/emulator/beam/erl_port_task.c:589 (reset_executed_io_task_handle), OTP-29.1.1.
pub(super) fn reset_executed_io_task_handle(port: &Port, task: TaskPtr) {
    let pthp = task.handle.load(Ordering::Relaxed);
    // SAFETY: the select state keeps the ErtsPortTaskHandle in place while the task is
    // scheduled (`check_fd_cleanup` waits for `!is_iotask_active`), and only the owner of the
    // task's state resets it.
    if let Some(pthp) = unsafe { pthp.as_ref() } {
        debug_assert!(pthp.handle2task() == Some(task));
        if task.is_scheduler_event() {
            if port.check_fd_cleanup_flag() {
                crate::drv::select::io_task_executed(task.io_fd(), task.ty() as usize, pthp);
                port.clear_check_fd_cleanup();
            } else {
                // Scheduler pollset keeps the fd active; skip fd_mtx + check_io unless
                // driver_select deselected during the ready_input callback.
                pthp.reset();
            }
        } else {
            crate::drv::select::io_task_executed(task.io_fd(), task.ty() as usize, pthp);
        }
    }
}

/// `reset_handle(ptp)`.
pub(super) fn reset_handle(task: TaskPtr) {
    let pthp = task.handle.load(Ordering::Relaxed);
    // SAFETY: the holder of a handle given to set_handle keeps it in place while the task is
    // scheduled (erts: the handle lives in the port, the dist entry or the select state), and
    // only the owner of the task's state resets it.
    if let Some(pthp) = unsafe { pthp.as_ref() } {
        debug_assert!(pthp.handle2task() == Some(task));
        pthp.reset();
    }
}

/// `ErtsPortTaskHandleList`: the handle of one nosuspend task, linked on
/// `taskq.local.busy.nosuspend` under the scheduler lock.
pub(super) struct ErtsPortTaskHandleList {
    handle: ErtsPortTaskHandle,
    /// `u.next`.
    next: AtomicPtr<ErtsPortTaskHandleList>,
    /// `u.release`.
    release: UnsafeCell<MaybeUninit<ErtsThrPrgrLaterOp>>,
}

/// A pointer to a live `ErtsPortTaskHandleList`, owned by the nosuspend list or by the thread
/// that unlinked it until it frees it.
#[derive(Clone, Copy)]
pub(super) struct HandleListPtr(NonNull<ErtsPortTaskHandleList>);

// SAFETY: the element is reached only through the nosuspend list under the scheduler lock or
// by the single thread that unlinked it.
unsafe impl Send for HandleListPtr {}

impl std::ops::Deref for HandleListPtr {
    type Target = ErtsPortTaskHandleList;

    fn deref(&self) -> &ErtsPortTaskHandleList {
        // SAFETY: allocated by handle_list_alloc and live until handle_list_free or its later
        // op; see HandleListPtr.
        unsafe { self.0.as_ref() }
    }
}

impl ErtsPortTaskHandleList {
    pub(super) fn handle(&self) -> &ErtsPortTaskHandle {
        &self.handle
    }

    pub(super) fn next(&self) -> Option<HandleListPtr> {
        NonNull::new(self.next.load(Ordering::Relaxed)).map(HandleListPtr)
    }

    pub(super) fn set_next(&self, next: Option<HandleListPtr>) {
        self.next.store(
            next.map_or(ptr::null_mut(), |n| n.0.as_ptr()),
            Ordering::Relaxed,
        );
    }
}

/// `erts_alloc(ERTS_ALC_T_PT_HNDL_LIST, sizeof(ErtsPortTaskHandleList))`.
pub(super) fn handle_list_alloc() -> HandleListPtr {
    let bytes = size_of::<ErtsPortTaskHandleList>();
    let block = erts_alloc_fnf(ErtsAlcType::PT_HNDL_LIST, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::PT_HNDL_LIST, bytes))
        .cast::<ErtsPortTaskHandleList>();
    // SAFETY: the new block is aligned for and covers one element, and is unpublished.
    unsafe {
        block.as_ptr().write(ErtsPortTaskHandleList {
            handle: ErtsPortTaskHandle::new(),
            next: AtomicPtr::new(ptr::null_mut()),
            release: UnsafeCell::new(MaybeUninit::uninit()),
        });
    }
    HandleListPtr(block)
}

/// `erts_free(ERTS_ALC_T_PT_HNDL_LIST, pthlp)` of an element no task points to.
pub(super) fn handle_list_free(pthlp: HandleListPtr) {
    erts_free(ErtsAlcType::PT_HNDL_LIST, pthlp.0.cast());
}

/// `schedule_port_task_handle_list_free`: a task may still reset this handle until thread
/// progress.
pub(super) fn schedule_port_task_handle_list_free(pthlp: HandleListPtr) {
    let lop = pthlp.release.get().cast::<ErtsThrPrgrLaterOp>();
    // SAFETY: the element left the nosuspend list; `u.release` lives in the element block.
    unsafe { lop.write(ErtsThrPrgrLaterOp::new()) };
    crate::drv::misc_aux_work::erts_schedule_thr_prgr_later_cleanup_op_from_thread(
        free_port_task_handle_list,
        pthlp.0.as_ptr().cast(),
        lop,
        size_of::<ErtsPortTaskHandleList>(),
    );
}

fn free_port_task_handle_list(pthlp: *mut ()) {
    // SAFETY: the later op owns the element scheduled by schedule_port_task_handle_list_free.
    handle_list_free(HandleListPtr(unsafe {
        NonNull::new_unchecked(pthlp.cast())
    }));
}
