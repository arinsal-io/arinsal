//! `driver_select` and `enif_select`: the descriptor event state of `erl_check_io`.
//!
//! Port of erts/emulator/sys/common/erl_check_io.c (driver_select :988, enif_select_x :1236,
//! deselect :878, drv_select_steal :1711, iready/oready :1874, erts_check_io task execution
//! and `erts_io_notify_port_task_executed` :546), OTP-29.1.1.
//!
//! The `ErtsDrvEventState` fields live inline in `FdState` (`SelSlot = FdSel`), with no
//! per-selection `Box` allocation. Only `ErtsDrvSelectDataState` (`ERTS_ALC_T_DRV_SEL_D_STATE`)
//! and `ErtsNifSelectDataState` (`ERTS_ALC_T_NIF_SEL_D_STATE`) are fix-allocated on demand and
//! freed by `check_fd_cleanup` after `fd_mtx(fd)` is released.

use std::ffi::{c_int, c_void};
use std::num::NonZeroUsize;

use crate::drv::check_io::{self, ERTS_EV_FLAG_NIF_SELECT, FdState};
use crate::drv::io::DriverPtr;
use crate::drv::port_task::{
    ErtsPortTaskHandle, erts_port_task_abort, erts_port_task_inc_outstanding_io_tasks,
};
use crate::drv::task::{call2, event_of};
use crate::drv::{Driver, Port, SFLGS_DEAD, layout};
use arinsal_alloc::typed::{ErtsAlcType, FixAllocBox};
use arinsal_erts_process::MsaccState;
use arinsal_erts_process::erl_poll::{
    ERTS_POLL_EV_ERR, ERTS_POLL_EV_IN, ERTS_POLL_EV_NVAL, ERTS_POLL_EV_OUT, ErtsPollOp,
};
use arinsal_erts_process::msacc::erts_msacc_push_and_set_state;
use arinsal_term::{Atom, Term, atoms};

/// `ERL_DRV_READ`.
pub const READ: c_int = layout::ERL_DRV_READ as c_int;
/// `ERL_DRV_WRITE`.
pub const WRITE: c_int = layout::ERL_DRV_WRITE as c_int;
/// `ERL_DRV_USE`.
pub const USE: c_int = layout::ERL_DRV_USE as c_int;
/// `ERL_DRV_USE_NO_CALLBACK`.
pub(crate) const USE_NO_CALLBACK: c_int = layout::ERL_DRV_USE_NO_CALLBACK as c_int;

const DIRS: [c_int; 2] = [READ, WRITE];
const DIR_EVS: [u32; 2] = [ERTS_POLL_EV_IN, ERTS_POLL_EV_OUT];

/// `EventStateType` (erl_check_io.c:76-82).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
enum EventStateType {
    #[default]
    None = 0,
    DrvSel = 1,
    StopUse = 2,
    Nif = 3,
    StopNif = 4,
}

/// `state->driver.stop` (`erl_check_io.c:178-181`): driver pointer for `StopUse`,
/// resource pointer for `Nif` / `StopNif`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum StopTarget {
    #[default]
    None,
    Resource(ErtsResource),
    Driver(DriverPtr),
}

/// `ErtsIoTask`: the port task handle of one direction of a driver selection and its
/// descriptor. `erts_io_notify_port_task_executed` finds the io task from the handle the
/// executed port task points at (`ErtsContainerStruct(pthp, ErtsIoTask, task)`), so `task` is
/// the first field.
// Port of erts/emulator/sys/common/erl_check_io.h (ErtsIoTask), OTP-29.1.1.
#[repr(C)]
pub(crate) struct ErtsIoTask {
    /// The fix-allocated `ErtsDrvSelectDataState` keeps it in place while a task is scheduled.
    pub(crate) task: ErtsPortTaskHandle,
    pub(crate) fd: i32,
}

const _: () = assert!(std::mem::offset_of!(ErtsIoTask, task) == 0);

impl ErtsIoTask {
    /// `init_iotask(io_task, fd)`.
    // Port of erts/emulator/sys/common/erl_check_io.c (init_iotask), OTP-29.1.1.
    fn new(fd: i32) -> Self {
        Self {
            task: ErtsPortTaskHandle::new(),
            fd,
        }
    }
}

/// `ErtsDrvSelectDataState` (erl_check_io.h): the driver side of a selection, allocated from
/// `ERTS_ALC_T_DRV_SEL_D_STATE` by `alloc_drv_select_data`. Direction 0 is `inport` /
/// `iniotask`, direction 1 `outport` / `outiotask`.
// Port of erts/emulator/sys/common/erl_check_io.h (ErtsDrvSelectDataState), OTP-29.1.1.
#[repr(C)]
struct ErtsDrvSelectDataState {
    /// `inport`, `outport`: the port id that selected each direction, `NIL` if none.
    ports: [Term; 2],
    /// `iniotask`, `outiotask`.
    iotasks: [ErtsIoTask; 2],
}

const DRV_SEL_D_STATE: u32 = ErtsAlcType::DRV_SEL_D_STATE.number();
const NIF_SEL_D_STATE: u32 = ErtsAlcType::NIF_SEL_D_STATE.number();

type DrvSelectData = FixAllocBox<ErtsDrvSelectDataState, DRV_SEL_D_STATE>;
type NifSelectData = FixAllocBox<NifSel, NIF_SEL_D_STATE>;

// erl_alloc.c erts_alloc_init: fix_type_sizes[DRV_SEL_D_STATE, NIF_SEL_D_STATE] =
// sizeof(ErtsDrvSelectDataState), sizeof(ErtsNifSelectDataState).
const _: () = {
    assert!(size_of::<ErtsDrvSelectDataState>() == arinsal_alloc::typed::DRV_SEL_D_STATE_SIZE);
    assert!(size_of::<NifSel>() == arinsal_alloc::typed::NIF_SEL_D_STATE_SIZE);
};

/// Deferred fix-allocator frees returned by `check_fd_cleanup` and dropped after
/// `erts_mtx_unlock(fd_mtx(fd))` (erl_check_io.c:644, 1217, 1536).
#[derive(Default)]
pub(crate) struct CleanupData {
    _select: Option<DrvSelectData>,
    _nif: Option<NifSelectData>,
}

/// `alloc_drv_select_data`: `erts_alloc(ERTS_ALC_T_DRV_SEL_D_STATE, ...)`, freed by dropping the
/// box (`free_drv_select_data`).
// Port of erts/emulator/sys/common/erl_check_io.c (alloc_drv_select_data), OTP-29.1.1.
fn alloc_drv_select_data(fd: i32) -> DrvSelectData {
    FixAllocBox::new_with(|| ErtsDrvSelectDataState {
        ports: [Term::NIL; 2],
        iotasks: [ErtsIoTask::new(fd), ErtsIoTask::new(fd)],
    })
    .expect("fixed-size driver select data state")
}

/// `alloc_nif_select_data`: `erts_alloc(ERTS_ALC_T_NIF_SEL_D_STATE, ...)`, freed by dropping the
/// box (`free_nif_select_data`).
// Port of erts/emulator/sys/common/erl_check_io.c (alloc_nif_select_data), OTP-29.1.1.
fn alloc_nif_select_data() -> NifSelectData {
    FixAllocBox::new_with(NifSel::default).expect("fixed-size NIF select data state")
}

/// `ErtsResource *` of `state->driver.stop.resource`: the non-null data pointer of the resource
/// that selected the descriptor, kept with `enif_keep_resource` while the selection holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ErtsResource(NonZeroUsize);

impl ErtsResource {
    /// `DATA_TO_RESOURCE(obj)`.
    pub(crate) fn from_data(obj: *mut c_void) -> Option<Self> {
        NonZeroUsize::new(obj as usize).map(Self)
    }

    fn data(self) -> *mut c_void {
        self.0.get() as *mut c_void
    }

    /// `rt->module` and `rt->name`, printed with `%T`.
    fn type_atoms(self) -> (String, String) {
        let (module, name) =
            arinsal_nif::resource_type_atoms(self.0.get()).expect("a selected resource is live");
        let text = |t| String::from_utf8_lossy(&crate::erl_printf::printf_t(t, -1)).into_owned();
        (text(module), text(name))
    }

    fn keep(self) {
        arinsal_nif::enif_keep_resource(self.data());
    }

    pub(crate) fn release(self) {
        arinsal_nif::enif_release_resource(self.data());
    }

    /// `erts_resource_stop(resource, fd, is_direct_call)`.
    pub(crate) fn stop(self, fd: i32, direct: bool) {
        arinsal_nif::resource_stop_data(self.0.get(), fd, direct);
    }
}

/// `struct erts_nif_select_event`: the recipient and the message prepared for one direction.
/// `pid == NIL` is an empty event (`{NIL}` in erl_check_io.c); `mp` is set whenever `pid` is.
// Port of erts/emulator/sys/common/erl_check_io.h (struct erts_nif_select_event), OTP-29.1.1.
pub(crate) struct ErtsNifSelectEvent {
    pid: Term,
    mp: Option<crate::process::MessageNode>,
}

impl Default for ErtsNifSelectEvent {
    fn default() -> Self {
        Self {
            pid: Term::NIL,
            mp: None,
        }
    }
}

impl ErtsNifSelectEvent {
    /// `is_not_nil(e->pid)`.
    pub(crate) fn is_not_nil(&self) -> bool {
        self.pid != Term::NIL
    }

    /// `clear_select_event`: discard the unsent message.
    fn clear(&mut self) {
        self.pid = Term::NIL;
        self.mp = None;
    }
}

/// `prepare_select_msg`: build the message of `mode` for `recipient` in place in `e`.
// Port of erts/emulator/sys/common/erl_check_io.c:699 (prepare_select_msg), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn prepare_select_msg(
    e: &mut ErtsNifSelectEvent,
    fd: i32,
    is_read: bool,
    mode: c_int,
    recipient: Term,
    resource: ErtsResource,
    msg: Term,
    msg_env: *mut arinsal_nif::ErlNifEnv,
    event_atom: Atom,
) {
    const CUSTOM_MSG: c_int = 1 << 4;
    e.clear();
    let custom = mode & CUSTOM_MSG != 0;
    let select_fd = is_read.then_some(fd);
    let mp = if custom && !msg_env.is_null() {
        // Port of erl_check_io.c:718 (`erts_create_message_from_nif_env(msg_env, hsz)`).
        let heap_frag = arinsal_nif::take_message_heap(msg_env);
        crate::process::Message::nif_select_node_from_env(select_fd, msg, heap_frag)
    } else {
        let words = arinsal_term::size_object(msg) + if custom { 0 } else { 3 + 5 };
        crate::process::Message::nif_select_node(select_fd, words, |heap| {
            if custom {
                return Some(arinsal_term::copy_term(msg, heap));
            }
            let resource = arinsal_nif::resource_term(resource.data(), heap)?;
            let reference = arinsal_term::copy_term(msg, heap);
            arinsal_term::TermBuilder::new(heap)
                .tuple(&[
                    Term::atom(atoms::SELECT),
                    resource,
                    reference,
                    Term::atom(event_atom),
                ])
                .ok()
        })
        .expect("enif_select_x: the resource and the message fit the reserved fragment")
    };
    // The caller checked that an `on` recipient is a pid.
    e.pid = recipient;
    e.mp = Some(mp);
}

/// `send_select_msg`: queue a prepared event to its recipient; a signal the scheduler poll
/// set made is sent as a NIF select signal.
// Port of erts/emulator/sys/common/erl_check_io.c:835 (send_select_msg), OTP-29.1.1.
pub(crate) fn send_select_msg(e: ErtsNifSelectEvent) {
    let (Some(pid), Some(mp)) = (crate::Pid::from_term(e.pid), e.mp) else {
        return;
    };
    let scheduler = crate::erl_process::erts_scheduler_if_started()
        .expect("readiness delivery follows scheduler initialization");
    // `ERL_MESSAGE_TERM(e->mp) == THE_NON_VALUE`, word 2 of the node, tells a select
    // signal from a message.
    if !mp.is_message() {
        if let Err(undelivered) = crate::erl_process::erts_proc_sig_send_nif_select(pid, mp) {
            let (_, fd) = crate::process::nif_select_signal_data(&undelivered);
            crate::check_io::erts_io_clear_nif_select(fd);
            drop(undelivered);
        }
    } else {
        let _ = scheduler.send_node(pid, mp);
    }
}

/// `ErtsNifSelectDataState`: the events of READ (0), WRITE (1), and ERROR (2).
#[derive(Default)]
struct NifSel {
    events: [ErtsNifSelectEvent; 3],
}

/// Inline `ErtsDrvEventState` selection fields inside `FdState`.
// Port of erts/emulator/sys/common/erl_check_io.c:170-204 (ErtsDrvEventState), OTP-29.1.1.
#[derive(Default)]
pub struct FdSel {
    /// `state->type`.
    ty: EventStateType,
    /// `state->driver.select` while the type is `ERTS_EV_TYPE_DRV_SEL` (or until an executing
    /// I/O task finishes and resets its handle).
    drv: Option<DrvSelectData>,
    /// `state->driver.nif` while the type is `ERTS_EV_TYPE_NIF`.
    nif: Option<NifSelectData>,
    /// `state->driver.stop` (`resource` for `Nif`/`StopNif`, `drv_ptr` for `StopUse`).
    stop: StopTarget,
    /// `state->events`: `ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT | ERTS_POLL_EV_ERR`.
    events: u32,
    /// `state->active_events`: poll events currently active in the pollset.
    active_events: u32,
}

/// Inline selection state of one descriptor in the table (`ErtsDrvEventState`).
pub type SelSlot = FdSel;

impl FdSel {
    /// `IS_FD_UNKNOWN(state)` (`state->type == ERTS_EV_TYPE_NONE`).
    #[inline]
    pub(crate) fn is_unknown(&self) -> bool {
        self.ty == EventStateType::None
    }

    #[inline]
    pub(crate) fn active_events(&self) -> u32 {
        self.active_events
    }

    #[inline]
    pub(crate) fn set_active_events(&mut self, events: u32) {
        self.active_events = events;
    }

    #[inline]
    pub(crate) fn clear_active_events(&mut self, mask: u32) {
        self.active_events &= !mask;
    }

    #[inline]
    pub(crate) fn clear_active_read(&mut self) {
        self.active_events &= !ERTS_POLL_EV_IN;
    }

    fn stop_resource(&self) -> Option<ErtsResource> {
        match self.stop {
            StopTarget::Resource(res) => Some(res),
            _ => None,
        }
    }

    fn take_stop_resource(&mut self) -> Option<ErtsResource> {
        match std::mem::take(&mut self.stop) {
            StopTarget::Resource(res) => Some(res),
            other => {
                self.stop = other;
                None
            }
        }
    }

    fn stop_driver(&self) -> Option<DriverPtr> {
        match self.stop {
            StopTarget::Driver(drv) => Some(drv),
            _ => None,
        }
    }

    fn take_stop_driver(&mut self) -> Option<DriverPtr> {
        match std::mem::take(&mut self.stop) {
            StopTarget::Driver(drv) => Some(drv),
            other => {
                self.stop = other;
                None
            }
        }
    }

    /// `select->inport`/`outport` of direction `dir`.
    fn owner(&self, dir: usize) -> Option<Term> {
        let id = self.drv.as_ref()?.ports[dir];
        (id != Term::NIL).then_some(id)
    }

    /// `select->iniotask`/`outiotask` of direction `dir`.
    fn task(&self, dir: usize) -> Option<&ErtsPortTaskHandle> {
        self.drv.as_ref().map(|drv| &drv.iotasks[dir].task)
    }

    /// Whether the io task of direction `dir` is scheduled (`is_iotask_active`).
    fn task_is_scheduled(&self, dir: usize) -> bool {
        self.task(dir).is_some_and(ErtsPortTaskHandle::is_scheduled)
    }

    /// Set or clear the selecting port id of `dir` (`select->inport`/`outport`); a selection
    /// allocated the driver data first (`alloc_drv_select_data`).
    fn set_owner(&mut self, dir: usize, owner: Term) {
        if let Some(drv) = self.drv.as_mut() {
            drv.ports[dir] = owner;
        }
    }

    /// Port of erts/emulator/sys/common/erl_check_io.c:952 (check_fd_cleanup), OTP-29.1.1.
    /// Detaches any unused `ErtsDrvSelectDataState` / `ErtsNifSelectDataState` so the caller
    /// frees them after releasing `fd_mtx(fd)`. Returns `(cleanup, is_empty)`.
    pub(crate) fn check_fd_cleanup(&mut self) -> (CleanupData, bool) {
        let select = if self.drv.is_some()
            && self.ty != EventStateType::DrvSel
            && !self.task_is_scheduled(0)
            && !self.task_is_scheduled(1)
        {
            self.drv.take()
        } else {
            None
        };
        let nif = if self.nif.is_some() && self.ty != EventStateType::Nif {
            self.nif.take()
        } else {
            None
        };
        let empty = self.ty == EventStateType::None && self.drv.is_none() && self.nif.is_none();
        if empty {
            self.events = 0;
            self.active_events = 0;
        }
        (
            CleanupData {
                _select: select,
                _nif: nif,
            },
            empty,
        )
    }
}

/// Whether `state->events` currently requests read readiness (`state->events & ERTS_POLL_EV_IN`).
#[inline]
pub fn wants_read_event(slot: &SelSlot) -> bool {
    slot.events & ERTS_POLL_EV_IN != 0
}

/// A driver selection with an input or output io task scheduled (`erts_check_io_info`'s
/// `active_fds` test).
// Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io_info), OTP-29.1.1.
pub fn drv_select_iotask_active(slot: &SelSlot) -> bool {
    slot.ty == EventStateType::DrvSel && (slot.task_is_scheduled(0) || slot.task_is_scheduled(1))
}

/// Polled directions of a driver selection and of a NIF selection, for `check_io_debug`.
pub fn selection_counts(slot: &SelSlot) -> (usize, usize) {
    if slot.ty == EventStateType::None {
        return (0, 0);
    }
    let polled = usize::from(slot.active_events & ERTS_POLL_EV_IN != 0)
        + usize::from(slot.active_events & ERTS_POLL_EV_OUT != 0)
        + usize::from(slot.active_events & ERTS_POLL_EV_ERR != 0);
    if slot.ty == EventStateType::Nif {
        (0, polled)
    } else {
        (polled, 0)
    }
}

/// The poller reported `ERTS_POLL_EV_NVAL` alone for a selected descriptor: report it and
/// unmap the selection, without calling any callback.
///
/// Port of erts/emulator/sys/common/erl_check_io.c:2274 (bad_fd_in_pollset), OTP-29.1.1.
fn bad_fd_in_pollset(state: &mut FdState, fd: i32) -> (Option<ErtsResource>, CleanupData) {
    if state.sel.is_unknown() {
        return (None, CleanupData::default());
    }
    let events = state.sel.events & (ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT | ERTS_POLL_EV_ERR);
    let [inport, outport] = [state.sel.owner(0), state.sel.owner(1)];
    let port_text = |id: Term| {
        crate::port::erts_port()
            .lookup_raw(id, |port| {
                let name = String::from_utf8_lossy(port.command_name());
                let name = if name.is_empty() { "<unknown>" } else { &name };
                (
                    format!("#Port<0.{}>", port.number()),
                    port.driver.name().into_owned(),
                    name.to_owned(),
                )
            })
            .unwrap_or_else(|| {
                (
                    format!("#Port<0.{}>", crate::port::internal_port_data(id)),
                    "<unknown>".to_owned(),
                    "<unknown>".to_owned(),
                )
            })
    };
    let text = if events != 0 {
        let (io_str, port) = if events & (ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT)
            == ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT
        {
            let same = inport.is_some() && inport == outport;
            ("input/output", if same { inport } else { None })
        } else if events & ERTS_POLL_EV_IN != 0 {
            ("input", inport)
        } else if events & ERTS_POLL_EV_OUT != 0 {
            ("output", outport)
        } else {
            ("error", None)
        };
        let mut text = format!("Bad {io_str} fd in erts_poll()! fd={fd}, ");
        if state.sel.ty == EventStateType::Nif
            && let Some(resource) = state.sel.stop_resource()
        {
            // Port of erts/emulator/sys/common/erl_check_io.c:2328 (print_nif_fd).
            let (module, name) = resource.type_atoms();
            text.push_str(&format!("resource={{{module},{name}}}\n"));
        } else if let Some(id) = port {
            let (pid_str, driver, name) = port_text(id);
            text.push_str(&format!("port={pid_str}, driver={driver}, name={name}\n"));
        } else {
            let part = |id: Option<Term>| {
                id.map_or(
                    (
                        "undefined".to_owned(),
                        "<unknown>".to_owned(),
                        "<unknown>".to_owned(),
                    ),
                    port_text,
                )
            };
            let ((i, di, ni), (o, d_o, no)) = (part(inport), part(outport));
            text.push_str(&format!(
                "ports={i}/{o}, drivers={di}/{d_o}, names={ni}/{no}\n"
            ));
        }
        text
    } else {
        format!("Bad fd in erts_poll()! fd={fd}\n")
    };
    crate::utils::erts_send_error_to_logger_nogl(&text);
    // "unmap entry" (erl_check_io.c:2365: `deselect(state, 0)`).
    let released = deselect(state, fd, 0);
    let cleanup = state.check_fd_cleanup();
    (released, cleanup)
}

// Port of erts/emulator/sys/common/erl_check_io.c:1874 (iready) and :1893 (oready),
// OTP-29.1.1: an input event is a scheduler event when the descriptor is in the scheduler
// pollset (`ERTS_EV_FLAG_IN_SCHEDULER`); an output event never is.
fn schedule_ready(id: Term, fd: i32, dir: usize, state: &FdSel, in_scheduler: bool) -> bool {
    let Some(task) = state.task(dir) else {
        return false;
    };
    if task.is_scheduled() {
        return true;
    }
    crate::port::erts_port()
        .lookup_port(id, SFLGS_DEAD, |port| {
            port.schedule_io(fd, dir, dir == 0 && in_scheduler, task)
        })
        .unwrap_or(false)
}

/// Port of erl_check_io.c:653 (abort_task): abort a scheduled driver I/O task.
fn abort_dir_task(state: &FdSel, dir: usize) {
    if let Some(task) = state.task(dir)
        && task.is_scheduled()
    {
        let _ = erts_port_task_abort(None, task);
    }
}

/// Port of erl_check_io.c:878 (deselect): drop `mode` (all when zero); an entry without
/// events transitions to `ERTS_EV_TYPE_NONE` after `erts_io_control(DEL, 0)`. Returns any
/// NIF resource whose reference must be released after unlocking `fd_mtx(fd)`.
fn deselect(state: &mut FdState, fd: i32, mode: c_int) -> Option<ErtsResource> {
    if state.sel.ty == EventStateType::DrvSel {
        let abort_mode = if mode == 0 { READ | WRITE } else { mode };
        for (dir, bit) in DIRS.iter().enumerate() {
            if abort_mode & bit != 0 {
                abort_dir_task(&state.sel, dir);
            }
        }
    }

    let rm_events = if mode == 0 {
        state.sel.events | state.sel.active_events
    } else {
        debug_assert_eq!(state.sel.ty, EventStateType::DrvSel);
        let mut rm = 0u32;
        if mode & READ != 0 {
            state.sel.set_owner(0, Term::NIL);
            rm |= ERTS_POLL_EV_IN;
        }
        if mode & WRITE != 0 {
            state.sel.set_owner(1, Term::NIL);
            rm |= ERTS_POLL_EV_OUT;
        }
        rm
    };

    state.sel.events &= !rm_events;
    state.sel.active_events &= !rm_events;

    if state.sel.events == 0 {
        let _ = check_io::erts_io_control(fd, state, ErtsPollOp::Del, 0);
        let released = match state.sel.ty {
            EventStateType::Nif => {
                state.clear_nif_select();
                if let Some(nif) = state.sel.nif.as_mut() {
                    for event in &mut nif.events {
                        event.clear();
                    }
                }
                state.sel.take_stop_resource()
            }
            EventStateType::DrvSel => {
                state.sel.set_owner(0, Term::NIL);
                state.sel.set_owner(1, Term::NIL);
                None
            }
            EventStateType::None => None,
            EventStateType::StopUse | EventStateType::StopNif => {
                debug_assert!(false, "deselect called on pending stop state");
                None
            }
        };
        state.sel.ty = EventStateType::None;
        state.flags = 0;
        state.count = 0;
        state.last_select_pid = Term::NIL;
        released
    } else {
        let active = state.sel.active_events;
        let new_events = check_io::erts_io_control(fd, state, ErtsPollOp::Mod, active);
        if new_events & ERTS_POLL_EV_NVAL != 0 {
            let in_sched = state.in_scheduler();
            if active & ERTS_POLL_EV_IN != 0
                && let Some(owner) = state.sel.owner(0)
            {
                let _ = schedule_ready(owner, fd, 0, &state.sel, in_sched);
            }
            if active & ERTS_POLL_EV_OUT != 0
                && let Some(owner) = state.sel.owner(1)
            {
                let _ = schedule_ready(owner, fd, 1, &state.sel, in_sched);
            }
            state.sel.active_events = 0;
        }
        None
    }
}

/// Port of io.c:5463 (print_driver_name), without the port id: the port and driver names
/// with a trailing space.
fn name_part(port: &Port) -> String {
    let name = String::from_utf8_lossy(port.command_name());
    let driver = port.driver.name();
    if name.is_empty() || name == driver {
        format!("{driver} ")
    } else {
        format!("{driver} ({name}) ")
    }
}

fn name_part_by_id(id: Term) -> (String, u64) {
    crate::port::erts_port()
        .lookup_raw(id, |port| (name_part(port), port.number()))
        .unwrap_or_else(|| ("<unknown> ".to_owned(), crate::port::internal_port_data(id)))
}

fn mode_text(mode: c_int, on: bool) -> String {
    format!(
        "{}{}{}{}, {}",
        if mode & READ != 0 {
            " ERL_DRV_READ"
        } else {
            ""
        },
        if mode & WRITE != 0 {
            " ERL_DRV_WRITE"
        } else {
            ""
        },
        if mode & USE != 0 { " ERL_DRV_USE" } else { "" },
        if mode & (USE_NO_CALLBACK & !USE) != 0 {
            "_NO_CALLBACK"
        } else {
            ""
        },
        c_int::from(on)
    )
}

fn drv_select_op_prefix(port: &Port, fd: i32, mode: c_int, on: bool) -> String {
    format!(
        "driver_select({:#x}, {fd},{}) by {}driver #Port<0.{}> ",
        port.handle() as usize,
        mode_text(mode, on),
        name_part(port),
        port.number()
    )
}

fn nif_select_op_prefix(fd: i32, mode: c_int, resource: ErtsResource) -> String {
    let (module, name) = resource.type_atoms();
    format!(
        "enif_select(_, {fd},{}, {module}:{name}) ",
        nif_mode_text(mode)
    )
}

/// Port of io.c:5421 (erts_stale_drv_select) for the report only.
fn report_stale_port(owner: &Port, mode: c_int) {
    let kind = match mode {
        m if m == READ | WRITE => "Input/Output",
        WRITE => "Output",
        READ => "Input",
        _ => "",
    };
    let name = String::from_utf8_lossy(owner.command_name());
    let name = if name.is_empty() { "<unknown>" } else { &name };
    crate::utils::erts_send_error_to_logger_nogl(&format!(
        "#Port<0.{}>: {name}: {kind} driver gone away without deselecting!\n",
        owner.number()
    ));
}

fn report_stale_id(id: Term, mode: c_int) {
    let logged = crate::port::erts_port()
        .lookup_raw(id, |owner| report_stale_port(owner, mode))
        .is_some();
    if !logged {
        let kind = match mode {
            m if m == READ | WRITE => "Input/Output",
            WRITE => "Output",
            READ => "Input",
            _ => "",
        };
        crate::utils::erts_send_error_to_logger_nogl(&format!(
            "#Port<0.{}>: <unknown>: {kind} driver gone away without deselecting!\n",
            crate::port::internal_port_data(id)
        ));
    }
}

/// Port of erl_check_io.c:1556 (need2steal/chk_stale): `true` when a live port other
/// than the new selector holds `mode`; a dead owner is reported and deselected.
fn need_to_steal(state: &mut FdState, fd: i32, mode: c_int) -> bool {
    let mut steal = false;
    for (dir, bit) in DIRS.iter().enumerate() {
        if mode & bit == 0 {
            continue;
        }
        let Some(owner) = state.sel.owner(dir) else {
            continue;
        };
        if crate::port::is_live(owner) {
            steal = true;
        } else {
            report_stale_id(owner, *bit);
            let _ = deselect(state, fd, *bit);
        }
    }
    steal
}

/// Port of erl_check_io.c:1711 (drv_select_steal) and :1606 (steal) for a driver victim.
#[cold]
#[inline(never)]
fn steal_drv(state: &mut FdState, fd: i32, port: &Port, mode: c_int, on: bool) {
    if !need_to_steal(state, fd, mode) {
        return;
    }
    let mut text = format!(
        "{}stealing control of fd={fd} from ",
        drv_select_op_prefix(port, fd, mode, on)
    );
    let mut deselect_mode = 0;
    for (dir, bit) in DIRS.iter().enumerate() {
        if mode & bit == 0 {
            continue;
        }
        if let Some(owner) = state.sel.owner(dir) {
            if deselect_mode != 0 {
                text.push_str("and ");
            }
            text.push_str(if dir == 0 {
                "input driver "
            } else {
                "output driver "
            });
            let (part, number) = name_part_by_id(owner);
            text.push_str(&format!("{part}#Port<0.{number}> "));
            deselect_mode |= bit;
        }
    }
    text.push('\n');
    if deselect_mode != 0 {
        let _ = deselect(state, fd, deselect_mode);
    }
    crate::utils::erts_send_error_to_logger_nogl(&text);
}

/// `steal` text for an `ERTS_EV_TYPE_NIF` victim (erl_check_io.c:1638).
fn nif_victim_text(state: &FdSel) -> String {
    let Some(resource) = state.stop_resource() else {
        return "no one\n".into();
    };
    let (module, name) = resource.type_atoms();
    let mut text = format!("resource {module}:{name}");
    let mut with = "with";
    if let Some(nif) = &state.nif {
        for (event, label) in nif.events.iter().zip(["in-pid", "out-pid", "err-pid"]) {
            if let Some(pid) = crate::Pid::from_term(event.pid) {
                text.push_str(&format!(" {with} {label} {pid:?}"));
                with = "and";
            }
        }
    }
    text.push('\n');
    text
}

/// Port of erl_check_io.c:1711 (drv_select_steal) when the victim is a NIF selection.
#[cold]
#[inline(never)]
fn steal_from_nif(
    state: &mut FdState,
    fd: i32,
    port: &Port,
    mode: c_int,
    on: bool,
) -> Option<ErtsResource> {
    let victim = nif_victim_text(&state.sel);
    let text = format!(
        "{}stealing control of fd={fd} from {victim}",
        drv_select_op_prefix(port, fd, mode, on)
    );
    let released = deselect(state, fd, 0);
    crate::utils::erts_send_error_to_logger_nogl(&text);
    released
}

/// Port of erl_check_io.c:1722 (nif_select_steal) when the victim is another NIF selection.
#[cold]
#[inline(never)]
fn steal_nif_from_nif(
    state: &mut FdState,
    fd: i32,
    mode: c_int,
    resource: ErtsResource,
) -> Option<ErtsResource> {
    let text = format!(
        "{}stealing control of fd={fd} from {}",
        nif_select_op_prefix(fd, mode, resource),
        nif_victim_text(&state.sel)
    );
    let released = deselect(state, fd, 0);
    crate::utils::erts_send_error_to_logger_nogl(&text);
    released
}

/// Port of erl_check_io.c:1722 (nif_select_steal) when the victim is a driver selection.
#[cold]
#[inline(never)]
fn steal_drv_for_nif(state: &mut FdState, fd: i32, mode: c_int, resource: ErtsResource) {
    // A descriptor cannot hold both driver and NIF selections; steal all driver directions.
    let steal_mode = READ | WRITE;
    if !need_to_steal(state, fd, steal_mode) {
        return;
    }
    let mut text = format!(
        "{}stealing control of fd={fd} from ",
        nif_select_op_prefix(fd, mode, resource)
    );
    let mut deselect_mode = 0;
    for (dir, bit) in DIRS.iter().enumerate() {
        if let Some(owner) = state.sel.owner(dir) {
            if deselect_mode != 0 {
                text.push_str("and ");
            }
            text.push_str(if dir == 0 {
                "input driver "
            } else {
                "output driver "
            });
            let (part, number) = name_part_by_id(owner);
            text.push_str(&format!("{part}#Port<0.{number}> "));
            deselect_mode |= bit;
        }
    }
    text.push('\n');
    if deselect_mode != 0 {
        let _ = deselect(state, fd, deselect_mode);
    }
    crate::utils::erts_send_error_to_logger_nogl(&text);
}

/// Port of erl_check_io.c:1766 (steal_pending_stop_use). Returns any cancelled driver
/// pointer whose DDLL reference must be released after unlocking `fd_mtx(fd)`.
#[cold]
#[inline(never)]
fn steal_pending_stop_use(
    state: &mut FdState,
    port: Option<&Port>,
    mode: c_int,
    on: bool,
    op_prefix: &str,
) -> Option<DriverPtr> {
    debug_assert_eq!(state.sel.ty, EventStateType::StopUse);
    let mut cancel = false;
    if on {
        cancel = true;
    } else if (mode & USE_NO_CALLBACK) == USE {
        let same_driver = port.is_some_and(|p| state.sel.stop_driver() == Some(p.drv_ptr()));
        if !same_driver {
            cancel = true;
        }
    }
    if cancel {
        let drv = state.sel.take_stop_driver();
        let drv_name = drv.map_or("<unknown>".to_owned(), |d| d.name().into_owned());
        crate::utils::erts_send_error_to_logger_nogl(&format!(
            "{op_prefix}called before stop_select was called for driver '{drv_name}'\n"
        ));
        state.sel.ty = EventStateType::None;
        state.flags = 0;
        state.count = 0;
        state.last_select_pid = Term::NIL;
        drv
    } else {
        crate::utils::erts_send_error_to_logger_nogl(&format!(
            "{op_prefix}ignored repeated call\n"
        ));
        None
    }
}

/// Port of erl_check_io.c:1807 (steal_pending_stop_nif). Returns any cancelled NIF resource
/// whose reference must be released after unlocking `fd_mtx(fd)`.
#[cold]
#[inline(never)]
fn steal_pending_stop_nif(
    state: &mut FdState,
    resource: Option<ErtsResource>,
    mode: c_int,
    on: bool,
    op_prefix: &str,
) -> Option<ErtsResource> {
    debug_assert_eq!(state.sel.ty, EventStateType::StopNif);
    let previous = state.sel.stop_resource();
    debug_assert!(previous.is_some());
    let cancel = on || ((mode & USE_NO_CALLBACK) == USE && resource != previous);
    if cancel {
        let stopped = state.sel.take_stop_resource();
        let (module, name) = previous
            .expect("a stop selection holds its resource")
            .type_atoms();
        crate::utils::erts_send_error_to_logger_nogl(&format!(
            "{op_prefix}called before stop was called for NIF resource {module}:{name}
"
        ));
        state.sel.ty = EventStateType::None;
        state.flags = 0;
        state.count = 0;
        state.last_select_pid = Term::NIL;
        stopped
    } else {
        crate::utils::erts_send_error_to_logger_nogl(&format!(
            "{op_prefix}ignored repeated call\n"
        ));
        None
    }
}

/// Port of erl_check_io.c:988 (driver_select). `fd` is the descriptor behind the
/// `ErlDrvEvent`.
pub(crate) fn driver_select(port: &Port, fd: i32, mut mode: c_int, on: bool) -> c_int {
    if fd < 0 {
        return -1;
    }
    // Port of erts/emulator/sys/common/erl_check_io.c:1007 (`driver_select`), OTP-29.1.1.
    let _msacc = erts_msacc_push_and_set_state(MsaccState::CheckIo);
    let Some(lock_res) = check_io::lock_fd(fd) else {
        // Standalone driver test without initialized check-I/O runtime.
        if !on && (mode & USE_NO_CALLBACK) == USE {
            port.stop_select(fd);
        }
        return 0;
    };
    let mut io_state = match lock_res {
        Ok(guard) => guard,
        Err(error) => {
            // Port of erl_check_io.c (drv_select_large_fd_error), OTP-29.1.1.
            if fd > 0 {
                crate::utils::erts_send_error_to_logger_nogl(&format!(
                    "{}failed: {error}\n",
                    drv_select_op_prefix(port, fd, mode, on)
                ));
            }
            return -1;
        }
    };

    if !on {
        if io_state.sel.is_unknown() {
            // Fast track to stop_select for an fd that was never selected (erl_check_io.c:1032).
            drop(io_state);
            if (mode & USE_NO_CALLBACK) == USE {
                port.stop_select(fd);
            }
            return 0;
        }
        // erts does not clear the events for ERL_DRV_USE_NO_CALLBACK (erl_check_io.c:1047).
        if (mode & USE_NO_CALLBACK) == USE {
            mode |= READ | WRITE;
        }
    }

    let mut released_res: Option<ErtsResource> = None;
    let mut deref_drv: Option<DriverPtr> = None;
    match io_state.sel.ty {
        EventStateType::Nif => {
            released_res = steal_from_nif(&mut io_state, fd, port, mode, on);
        }
        EventStateType::StopUse => {
            deref_drv = steal_pending_stop_use(
                &mut io_state,
                Some(port),
                mode,
                on,
                &drv_select_op_prefix(port, fd, mode, on),
            );
            if io_state.sel.ty == EventStateType::StopUse {
                let cleanup = io_state.check_fd_cleanup();
                drop(io_state);
                if let Some(drv) = deref_drv {
                    ddll_dereference_driver(drv);
                }
                drop(cleanup);
                return 0;
            }
            debug_assert_eq!(io_state.sel.ty, EventStateType::None);
        }
        EventStateType::StopNif => {
            released_res = steal_pending_stop_nif(
                &mut io_state,
                None,
                mode,
                on,
                &drv_select_op_prefix(port, fd, mode, on),
            );
            if io_state.sel.ty == EventStateType::StopNif {
                let cleanup = io_state.check_fd_cleanup();
                drop(io_state);
                drop(cleanup);
                return 0;
            }
            debug_assert_eq!(io_state.sel.ty, EventStateType::None);
        }
        EventStateType::DrvSel | EventStateType::None => {}
    }

    let mut ctl_events: u32 = 0;
    let id = port.id();
    if mode & READ != 0 {
        if io_state.sel.ty == EventStateType::DrvSel
            && io_state.sel.owner(0).is_some_and(|owner| owner != id)
        {
            steal_drv(&mut io_state, fd, port, mode, on);
        }
        ctl_events = ERTS_POLL_EV_IN;
    }
    if mode & WRITE != 0 {
        if io_state.sel.ty == EventStateType::DrvSel
            && io_state.sel.owner(1).is_some_and(|owner| owner != id)
        {
            steal_drv(&mut io_state, fd, port, mode, on);
        }
        ctl_events |= ERTS_POLL_EV_OUT;
    }

    debug_assert!(
        io_state.sel.ty == EventStateType::DrvSel
            || (io_state.sel.ty == EventStateType::None && io_state.sel.events == 0)
    );

    let old_events = io_state.sel.events;
    let is_scheduler = io_state.in_scheduler();
    let mut ctl_op = ErtsPollOp::Mod;
    let mut new_events: u32;

    if on {
        ctl_events &= !old_events;
        io_state.sel.events |= ctl_events;
        if ctl_events & ERTS_POLL_EV_IN != 0 && !io_state.sel.task_is_scheduled(0) {
            io_state.sel.active_events |= ERTS_POLL_EV_IN;
        }
        if ctl_events & ERTS_POLL_EV_OUT != 0 && !io_state.sel.task_is_scheduled(1) {
            io_state.sel.active_events |= ERTS_POLL_EV_OUT;
        }
        if old_events == 0 && !io_state.is_used() {
            ctl_op = ErtsPollOp::Add;
        }
        new_events = io_state.sel.active_events;
    } else {
        ctl_events &= old_events;
        io_state.sel.events &= !ctl_events;
        io_state.sel.active_events &= !ctl_events;
        new_events = io_state.sel.active_events;

        if io_state.sel.events == 0 && (!io_state.is_used() || mode & USE != 0) {
            ctl_op = ErtsPollOp::Del;
        }
    }

    let mut wake_poller = false;
    if ctl_events != 0 || ctl_op == ErtsPollOp::Del {
        new_events = check_io::erts_io_control_wakeup(
            fd,
            &mut io_state,
            ctl_op,
            new_events,
            &mut wake_poller,
        );
        debug_assert!(
            io_state.sel.ty == EventStateType::DrvSel || io_state.sel.ty == EventStateType::None
        );
    }

    let mut stop_select_drv: Option<DriverPtr> = None;
    if on {
        if ctl_events != 0 {
            if io_state.sel.drv.is_none() {
                io_state.sel.drv = Some(alloc_drv_select_data(fd));
            }
            if io_state.sel.ty == EventStateType::None {
                io_state.sel.ty = EventStateType::DrvSel;
            }
            debug_assert_eq!(io_state.sel.ty, EventStateType::DrvSel);
            let in_sched = io_state.in_scheduler();
            if ctl_events & ERTS_POLL_EV_IN != 0 {
                io_state.sel.set_owner(0, id);
                if new_events & (ERTS_POLL_EV_ERR | ERTS_POLL_EV_NVAL) != 0
                    && !schedule_ready(id, fd, 0, &io_state.sel, in_sched)
                {
                    report_stale_port(port, READ);
                    let _ = deselect(&mut io_state, fd, READ);
                }
            }
            if ctl_events & ERTS_POLL_EV_OUT != 0 {
                io_state.sel.set_owner(1, id);
                if new_events & (ERTS_POLL_EV_ERR | ERTS_POLL_EV_NVAL) != 0
                    && !schedule_ready(id, fd, 1, &io_state.sel, in_sched)
                {
                    report_stale_port(port, WRITE);
                    let _ = deselect(&mut io_state, fd, WRITE);
                }
            }
            if mode & USE != 0 {
                io_state.set_used();
            }
        }
    } else {
        if io_state.sel.ty == EventStateType::DrvSel {
            if ctl_events & ERTS_POLL_EV_IN != 0 {
                abort_dir_task(&io_state.sel, 0);
                io_state.sel.set_owner(0, Term::NIL);
                debug_assert!(!io_state.is_in_scheduler());
            }
            if ctl_events & ERTS_POLL_EV_OUT != 0 {
                abort_dir_task(&io_state.sel, 1);
                io_state.sel.set_owner(1, Term::NIL);
            }
            if io_state.sel.events == 0 && ((mode & USE != 0) || !io_state.is_used()) {
                io_state.sel.ty = EventStateType::None;
                if is_scheduler {
                    // erl_check_io.c:1172-1173
                    port.set_check_fd_cleanup();
                }
                io_state.flags &= ERTS_EV_FLAG_NIF_SELECT;
            }
        }
        if (mode & USE_NO_CALLBACK) == USE {
            let drv_ptr = port.drv_ptr();
            debug_assert_eq!(io_state.sel.events, 0);
            if !wake_poller {
                // Safe to close fd now (kernel poll or not in pollset), erl_check_io.c:1182-1185.
                stop_select_drv = Some(drv_ptr);
            } else {
                // Not safe to close fd, postpone stop_select callback (erl_check_io.c:1192-1198).
                io_state.sel.ty = EventStateType::StopUse;
                io_state.sel.stop = StopTarget::Driver(drv_ptr);
                crate::ddll::reference_referenced(&drv_ptr);
            }
        }
    }

    let cleanup = io_state.check_fd_cleanup();
    drop(io_state);
    if let Some(resource) = released_res {
        resource.release();
    }
    if let Some(drv) = deref_drv {
        ddll_dereference_driver(drv);
    }
    if let Some(drv) = stop_select_drv {
        call_driver_stop_select(&drv, fd);
    }
    drop(cleanup);
    0
}

/// Port of erl_check_io.c:1236 (enif_select_x). `mode` holds `ErlNifSelectFlags`; an `on`
/// selection prepares the message of each selected direction for `recipient` in place in the
/// descriptor state, under its lock. Failures carry `INT_MIN`, like erts.
pub(crate) fn nif_select(
    resource: ErtsResource,
    fd: i32,
    mode: c_int,
    recipient: Term,
    msg: Term,
    msg_env: *mut arinsal_nif::ErlNifEnv,
) -> c_int {
    const STOP: c_int = 1 << 2;
    const CANCEL: c_int = 1 << 3;
    const ERROR: c_int = 1 << 5;
    const STOP_CALLED: c_int = 1;
    const STOP_SCHEDULED: c_int = 1 << 1;
    const INVALID_EVENT: c_int = 1 << 2;
    const FAILED: c_int = 1 << 3;
    const READ_CANCELLED: c_int = 1 << 4;
    const WRITE_CANCELLED: c_int = 1 << 5;
    const ERROR_CANCELLED: c_int = 1 << 6;
    #[cfg(not(target_os = "linux"))]
    const NOTSUP: c_int = 1 << 7;

    if fd < 0 {
        return i32::MIN | INVALID_EVENT;
    }

    let Some(lock_res) = check_io::lock_fd(fd) else {
        if mode & STOP != 0 {
            resource.stop(fd, true);
            return STOP_CALLED;
        }
        #[cfg(not(target_os = "linux"))]
        if mode & ERROR != 0 {
            return i32::MIN | NOTSUP;
        }
        return i32::MIN | FAILED;
    };
    let mut io_state = match lock_res {
        Ok(guard) => guard,
        Err(error) => {
            // Port of erl_check_io.c (nif_select_large_fd_error), OTP-29.1.1.
            if fd > 0 {
                crate::utils::erts_send_error_to_logger_nogl(&format!(
                    "{}failed: {error}\n",
                    nif_select_op_prefix(fd, mode, resource),
                ));
            }
            return i32::MIN | INVALID_EVENT;
        }
    };

    let flags = mode;
    let mut ctl_op = ErtsPollOp::Mod;
    let (on, mode, mut ctl_events) = if mode & STOP != 0 {
        if io_state.sel.is_unknown() {
            // Fast track to stop callback (erl_check_io.c:1280-1285).
            drop(io_state);
            resource.stop(fd, true);
            return STOP_CALLED;
        }
        // Port of erl_check_io.c:1286-1289: STOP clears all poll events (IN | OUT | ERR).
        ctl_op = ErtsPollOp::Del;
        (
            false,
            READ | WRITE | USE,
            ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT | ERTS_POLL_EV_ERR,
        )
    } else {
        let on = mode & CANCEL == 0;
        let mut ctl = 0u32;
        if mode & READ != 0 {
            ctl |= ERTS_POLL_EV_IN;
        }
        if mode & WRITE != 0 {
            ctl |= ERTS_POLL_EV_OUT;
        }
        if mode & ERROR != 0 {
            // Port of erl_check_io.c:1300-1307: supported on epoll/poll builds, NOTSUP on kqueue.
            #[cfg(target_os = "linux")]
            {
                ctl |= ERTS_POLL_EV_ERR;
            }
            #[cfg(not(target_os = "linux"))]
            {
                drop(io_state);
                return i32::MIN | NOTSUP;
            }
        }
        (on, mode, ctl)
    };

    // Stealing: another resource, a driver holding the descriptor, or a pending stop.
    let mut released_res: Option<ErtsResource> = None;
    let mut deref_drv: Option<DriverPtr> = None;
    match io_state.sel.ty {
        EventStateType::Nif => {
            if io_state.sel.stop_resource() != Some(resource) {
                released_res = steal_nif_from_nif(&mut io_state, fd, mode, resource);
            }
        }
        EventStateType::DrvSel => {
            steal_drv_for_nif(&mut io_state, fd, mode, resource);
        }
        EventStateType::StopUse => {
            deref_drv = steal_pending_stop_use(
                &mut io_state,
                None,
                mode,
                on,
                &nif_select_op_prefix(fd, mode, resource),
            );
            if io_state.sel.ty == EventStateType::StopUse {
                let cleanup = io_state.check_fd_cleanup();
                drop(io_state);
                drop(cleanup);
                return 0;
            }
            debug_assert_eq!(io_state.sel.ty, EventStateType::None);
        }
        EventStateType::StopNif => {
            released_res = steal_pending_stop_nif(
                &mut io_state,
                Some(resource),
                mode,
                on,
                &nif_select_op_prefix(fd, mode, resource),
            );
            let cleanup = io_state.check_fd_cleanup();
            drop(io_state);
            if let Some(res) = released_res {
                res.release();
            }
            drop(cleanup);
            return STOP_SCHEDULED;
        }
        EventStateType::None => {}
    }

    debug_assert!(
        io_state.sel.ty == EventStateType::Nif
            || (io_state.sel.ty == EventStateType::None && io_state.sel.events == 0)
    );

    let mut old_events = io_state.sel.events;
    let mut new_events: u32 = 0;

    if on {
        if io_state.sel.ty == EventStateType::None {
            ctl_op = ErtsPollOp::Add;
        } else if ctl_events & ERTS_POLL_EV_IN != 0
            && let Some(ev) = io_state.nif_read_reselect(fd, recipient)
        {
            new_events = ev;
            io_state.sel.events |= ERTS_POLL_EV_IN;
            io_state.sel.active_events |= ERTS_POLL_EV_IN;
            old_events = io_state.sel.events;
        }
        ctl_events &= !old_events;
        io_state.sel.events |= ctl_events;
        io_state.sel.active_events |= ctl_events;
        if ctl_events & ERTS_POLL_EV_ERR != 0 {
            // Port of erl_check_io.c:1396-1397.
            io_state.set_want_error();
        }
    } else {
        ctl_events &= old_events;
        io_state.sel.events &= !ctl_events;
        io_state.sel.active_events &= !ctl_events;
        if ctl_op == ErtsPollOp::Del && io_state.is_in_scheduler() {
            debug_assert!(
                (io_state.sel.active_events & ERTS_POLL_EV_IN != 0)
                    || (ctl_events & ERTS_POLL_EV_IN != 0)
            );
            io_state.sel.active_events &= !ERTS_POLL_EV_IN;
        }
        io_state.clear_nif_select();
    }

    // Port of erl_check_io.c:1412-1420: apply pollset control before preparing messages.
    let mut wake_poller = false;
    if ctl_events != 0 || ctl_op == ErtsPollOp::Del {
        let active = io_state.sel.active_events;
        new_events =
            check_io::erts_io_control_wakeup(fd, &mut io_state, ctl_op, active, &mut wake_poller);
        debug_assert!(
            new_events == io_state.sel.active_events || (new_events & ERTS_POLL_EV_NVAL != 0)
        );
    }

    let mut prev: [ErtsNifSelectEvent; 3] = Default::default();
    if new_events & ERTS_POLL_EV_NVAL != 0 {
        if io_state.sel.ty == EventStateType::Nif && old_events == 0 {
            io_state.sel.ty = EventStateType::None;
            io_state.flags = 0;
            io_state.count = 0;
            io_state.last_select_pid = Term::NIL;
            io_state.sel.events = 0;
            io_state.sel.active_events = 0;
            if let Some(nif) = io_state.sel.nif.as_mut() {
                prev = std::mem::take(&mut nif.events);
            }
            if let Some(kept) = io_state.sel.take_stop_resource() {
                debug_assert!(released_res.is_none());
                released_res = Some(kept);
            }
        } else if io_state.sel.ty == EventStateType::None {
            io_state.sel.events = 0;
            io_state.sel.active_events = 0;
            io_state.flags = 0;
        }
        let cleanup = io_state.check_fd_cleanup();
        drop(io_state);
        drop(prev);
        if let Some(res) = released_res {
            res.release();
        }
        if let Some(drv) = deref_drv {
            ddll_dereference_driver(drv);
        }
        drop(cleanup);
        return i32::MIN | FAILED;
    }

    debug_assert!(
        io_state.sel.ty == EventStateType::Nif || io_state.sel.ty == EventStateType::None
    );

    enum CallStop {
        None,
        CallOnly,
        CallAndRelease,
    }
    let mut call_stop = CallStop::None;
    let mut ret = 0;

    if on {
        if io_state.sel.nif.is_none() {
            io_state.sel.nif = Some(alloc_nif_select_data());
        }
        if io_state.sel.ty == EventStateType::None {
            io_state.sel.ty = EventStateType::Nif;
            io_state.sel.stop = StopTarget::Resource(resource);
            resource.keep();
        }
        debug_assert_eq!(io_state.sel.ty, EventStateType::Nif);
        debug_assert_eq!(io_state.sel.stop_resource(), Some(resource));
        let nif = io_state
            .sel
            .nif
            .as_mut()
            .expect("the selection has its NIF data");
        // Port of erl_check_io.c:1450-1463: consume `msg_env` on the first prepared direction,
        // then copy `msg` for any additional directions in the same call.
        let mut msg_env = msg_env;
        if mode & READ != 0 {
            prev[0] = std::mem::take(&mut nif.events[0]);
            prepare_select_msg(
                &mut nif.events[0],
                fd,
                true,
                flags,
                recipient,
                resource,
                msg,
                msg_env,
                atoms::READY_INPUT,
            );
            msg_env = std::ptr::null_mut();
        }
        if mode & WRITE != 0 {
            prev[1] = std::mem::take(&mut nif.events[1]);
            prepare_select_msg(
                &mut nif.events[1],
                fd,
                false,
                flags,
                recipient,
                resource,
                msg,
                msg_env,
                atoms::READY_OUTPUT,
            );
            msg_env = std::ptr::null_mut();
        }
        if mode & ERROR != 0 {
            prev[2] = std::mem::take(&mut nif.events[2]);
            prepare_select_msg(
                &mut nif.events[2],
                fd,
                false,
                flags,
                recipient,
                resource,
                msg,
                msg_env,
                atoms::READY_ERROR,
            );
        }
    } else {
        if io_state.sel.ty == EventStateType::Nif
            && let Some(nif) = io_state.sel.nif.as_mut()
        {
            for (dir, bit, cancelled) in [
                (0, READ, READ_CANCELLED),
                (1, WRITE, WRITE_CANCELLED),
                (2, ERROR, ERROR_CANCELLED),
            ] {
                if mode & bit != 0 && nif.events[dir].is_not_nil() {
                    prev[dir] = std::mem::take(&mut nif.events[dir]);
                    ret |= cancelled;
                }
            }
        }
        if mode & STOP != 0 {
            debug_assert_eq!(io_state.sel.events, 0);
            if !wake_poller {
                // Safe to close fd now (kernel poll or not in pollset), erl_check_io.c:1487-1503.
                if io_state.sel.ty == EventStateType::Nif {
                    debug_assert_eq!(io_state.sel.stop_resource(), Some(resource));
                    call_stop = CallStop::CallAndRelease;
                    io_state.sel.stop = StopTarget::None;
                } else {
                    debug_assert!(io_state.sel.stop == StopTarget::None);
                    call_stop = CallStop::CallOnly;
                }
                io_state.sel.ty = EventStateType::None;
                ret |= STOP_CALLED;
            } else {
                // Not safe to close fd, postpone stop callback (erl_check_io.c:1505-1513).
                if io_state.sel.ty == EventStateType::None {
                    debug_assert!(io_state.sel.stop == StopTarget::None);
                    io_state.sel.stop = StopTarget::Resource(resource);
                    resource.keep();
                }
                io_state.sel.ty = EventStateType::StopNif;
                ret |= STOP_SCHEDULED;
            }
            io_state.count = 0;
            io_state.last_select_pid = Term::NIL;
            io_state.clear_want_error();
        }
    }

    let cleanup = io_state.check_fd_cleanup();
    drop(io_state);
    // Drop replaced/cancelled messages and fix-allocated state outside `fd_mtx(fd)`.
    drop(prev);
    match call_stop {
        CallStop::None => {}
        CallStop::CallOnly => {
            resource.stop(fd, true);
        }
        CallStop::CallAndRelease => {
            resource.stop(fd, true);
            resource.release();
        }
    }
    if let Some(res) = released_res {
        res.release();
    }
    if let Some(drv) = deref_drv {
        ddll_dereference_driver(drv);
    }
    drop(cleanup);
    ret
}

fn nif_mode_text(mode: c_int) -> String {
    format!(
        "{}{}{}{}",
        if mode & 1 != 0 { " READ" } else { "" },
        if mode & 2 != 0 { " WRITE" } else { "" },
        if mode & (1 << 5) != 0 { " ERROR" } else { "" },
        if mode & 4 != 0 {
            " STOP"
        } else if mode & 8 != 0 {
            " CANCEL"
        } else {
            ""
        }
    )
}

/// Deferred post-unlock actions returned by [`dispatch_check_event`].
// Port of erts/emulator/sys/common/erl_check_io.c:2168-2248 (erts_check_io), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct CheckEventOutcome {
    messages: [ErtsNifSelectEvent; 3],
    stop_drv: Option<DriverPtr>,
    stop_nif: Option<ErtsResource>,
    released_nif: Option<ErtsResource>,
    cleanup: CleanupData,
}

impl CheckEventOutcome {
    /// Execute post-unlock deliveries, stop callbacks, resource/driver releases and frees.
    pub(crate) fn finish(self, fd: i32) {
        for message in self.messages {
            send_select_msg(message);
        }
        if let Some(drv) = self.stop_drv {
            call_driver_stop_select(&drv, fd);
            ddll_dereference_driver(drv);
        }
        if let Some(resource) = self.stop_nif {
            resource.stop(fd, false);
            resource.release();
        }
        if let Some(resource) = self.released_nif {
            resource.release();
        }
        drop(self.cleanup);
    }
}

/// Dispatch ready `revents` on `fd` with `fd_mtx(fd)` held (`erl_check_io.c:2096-2228`).
pub(crate) fn dispatch_check_event(
    state: &mut FdState,
    fd: i32,
    revents: &mut u32,
    from_scheduler: bool,
    from_fallback: bool,
) -> CheckEventOutcome {
    let mut outcome = CheckEventOutcome::default();
    match state.sel.ty {
        EventStateType::DrvSel => {
            if *revents & (ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT) != 0 {
                let in_scheduler = state.in_scheduler();
                if *revents & ERTS_POLL_EV_OUT != 0
                    && let Some(owner) = state.sel.owner(1)
                    && !schedule_ready(owner, fd, 1, &state.sel, in_scheduler)
                {
                    report_stale_id(owner, WRITE);
                    let _ = deselect(state, fd, WRITE);
                }
                *revents &= state.sel.events;
                if *revents & ERTS_POLL_EV_IN != 0
                    && let Some(owner) = state.sel.owner(0)
                    && !schedule_ready(owner, fd, 0, &state.sel, in_scheduler)
                {
                    report_stale_id(owner, READ);
                    let _ = deselect(state, fd, READ);
                }
            } else if *revents & ERTS_POLL_EV_NVAL != 0 {
                let (released, cleanup) = bad_fd_in_pollset(state, fd);
                outcome.released_nif = released;
                outcome.cleanup = cleanup;
            }
        }
        EventStateType::Nif => {
            if *revents & (ERTS_POLL_EV_IN | ERTS_POLL_EV_OUT | ERTS_POLL_EV_ERR) != 0 {
                if let Some(nif) = state.sel.nif.as_mut() {
                    for (dir, bit) in [
                        (1, ERTS_POLL_EV_OUT),
                        (0, ERTS_POLL_EV_IN),
                        (2, ERTS_POLL_EV_ERR),
                    ] {
                        if *revents & bit != 0 && nif.events[dir].is_not_nil() {
                            outcome.messages[dir] = std::mem::take(&mut nif.events[dir]);
                        }
                    }
                }
                state.sel.events &= !*revents;
            } else if *revents & ERTS_POLL_EV_NVAL != 0 {
                let (released, cleanup) = bad_fd_in_pollset(state, fd);
                outcome.released_nif = released;
                outcome.cleanup = cleanup;
            }
            if check_io::erts_sched_poll_enabled() && outcome.messages[0].is_not_nil() {
                state.flags |= ERTS_EV_FLAG_NIF_SELECT;
                erts_port_task_inc_outstanding_io_tasks();
            }
        }
        EventStateType::StopNif => {
            if !from_scheduler {
                debug_assert!(from_fallback);
                outcome.stop_nif = state.sel.take_stop_resource();
                state.sel.ty = EventStateType::None;
                state.clear_fallback_if_unwatched();
                state.clear_nif_select();
                outcome.cleanup = state.check_fd_cleanup();
            }
        }
        EventStateType::StopUse => {
            if !from_scheduler {
                debug_assert!(from_fallback);
                outcome.stop_drv = state.sel.take_stop_driver();
                state.sel.ty = EventStateType::None;
                state.clear_fallback_if_unwatched();
                state.clear_nif_select();
                outcome.cleanup = state.check_fd_cleanup();
            }
        }
        EventStateType::None => {
            state.clear_fallback_if_unwatched();
            state.clear_nif_select();
            outcome.cleanup = state.check_fd_cleanup();
        }
    }
    outcome
}

/// Port of erts/emulator/sys/common/erl_check_io.c:546 (`erts_io_notify_port_task_executed`),
/// OTP-29.1.1: reset the executed I/O task handle under `fd_mtx(fd)`, re-arm the direction if
/// still selected, migrate frequent read descriptors to the scheduler pollset, and free any
/// detached select data outside the lock.
pub(crate) fn io_task_executed(dir: usize, itp: &ErtsIoTask) {
    let pthp = &itp.task;
    let fd = itp.fd;
    let _msacc = erts_msacc_push_and_set_state(MsaccState::CheckIo);
    let Some(Ok(mut io_state)) = check_io::lock_fd(fd) else {
        pthp.reset();
        return;
    };
    pthp.reset();
    let mut active_events = io_state.sel.active_events;
    let mut new_events: u32 = 0;

    if io_state.sel.ty == EventStateType::DrvSel {
        let ev = DIR_EVS[dir];
        if active_events & ev == 0 && io_state.sel.events & ev != 0 {
            active_events |= ev;
            if dir == 0 {
                debug_assert!(!io_state.in_scheduler());
                if let Some(migrated) = io_state.maybe_migrate_driver_input(fd) {
                    new_events = migrated;
                    io_state.sel.active_events = active_events;
                } else {
                    new_events = active_events;
                }
            } else {
                new_events = active_events;
            }
        }

        if io_state.sel.active_events != active_events {
            debug_assert_ne!(new_events, 0);
            io_state.sel.active_events = active_events;
            new_events = check_io::erts_io_control(fd, &mut io_state, ErtsPollOp::Mod, new_events);
        }

        // We were unable to re-insert the fd into the pollset, signal the callback (erl_check_io.c:622-636).
        if new_events & ERTS_POLL_EV_NVAL != 0 {
            let active = io_state.sel.active_events;
            let in_sched = io_state.in_scheduler();
            for (d, e) in DIR_EVS.iter().enumerate() {
                if active & e != 0
                    && let Some(owner) = io_state.sel.owner(d)
                    && !schedule_ready(owner, fd, d, &io_state.sel, in_sched)
                {
                    report_stale_id(owner, DIRS[d]);
                    let _ = deselect(&mut io_state, fd, DIRS[d]);
                }
            }
            io_state.sel.active_events = 0;
            active_events = 0;
            let _ = check_io::erts_io_control(fd, &mut io_state, ErtsPollOp::Del, 0);
        }
    }
    let cleanup = if active_events == 0 {
        io_state.check_fd_cleanup()
    } else {
        CleanupData::default()
    };
    drop(io_state);
    drop(cleanup);
}

// Port of erts/emulator/beam/erl_port_task.c:2036 (begin_port_cleanup) and
// erts/emulator/sys/common/erl_check_io.c (erts_stale_drv_select), OTP-29.1.1.
pub(crate) fn stale_io_task(port: &Port, fd: i32, dir: usize) {
    let Some(Ok(mut io_state)) = check_io::lock_fd(fd) else {
        return;
    };
    let bit = DIRS[dir];
    if io_state.sel.ty == EventStateType::DrvSel && io_state.sel.owner(dir) == Some(port.id()) {
        report_stale_port(port, bit);
        let _ = deselect(&mut io_state, fd, bit);
    }
    let cleanup = io_state.check_fd_cleanup();
    drop(io_state);
    drop(cleanup);
}

/// Invoke `drv_ptr->stop_select(fd, NULL)` (io.c:7541 when the driver has no callback).
pub(crate) fn call_driver_stop_select(driver: &Driver, fd: i32) {
    match driver.callbacks.stop_select {
        Some(callback) => call2(callback, event_of(fd), std::ptr::null_mut()),
        None => crate::utils::erts_send_error_to_logger_nogl(&format!(
            "Driver does not implement stop_select callback (event={fd}, private=0x0)!\n"
        )),
    }
}

/// `erts_ddll_dereference_driver(drv_ptr->handle)` after `stop_select` or `steal_pending_stop_use`.
fn ddll_dereference_driver(driver: DriverPtr) {
    if let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() {
        crate::ddll::dereference_referenced(scheduler, &driver);
    }
}

impl Port {
    /// Port of erl_port_task.c:1776 (ERTS_PORT_TASK_INPUT/OUTPUT) with the default
    /// callbacks of io.c:7517 (no_ready_input_callback/no_ready_output_callback).
    /// The port task executor already holds the port lock and claimed the task.
    pub(crate) fn run_io(&self, dir: usize, fd: i32) {
        let callback = if dir == 0 {
            self.driver.callbacks.ready_input
        } else {
            self.driver.callbacks.ready_output
        };
        match callback {
            Some(callback) => {
                call2(callback, self.data(), event_of(fd));
            }
            None => {
                let (kind, callback, bit) = if dir == 0 {
                    ("Input", "ready_input()", READ)
                } else {
                    ("Output", "ready_output()", WRITE)
                };
                crate::utils::erts_send_error_to_logger_nogl(&format!(
                    "#Port<0.{}>: {kind} driver '{}' {}does not implement the {callback} callback!\n",
                    self.number(),
                    self.driver.name(),
                    {
                        let name = String::from_utf8_lossy(self.command_name());
                        if name == self.driver.name() || name.is_empty() {
                            String::new()
                        } else {
                            format!("({name}) ")
                        }
                    },
                ));
                driver_select(self, fd, bit | USE_NO_CALLBACK, false);
            }
        }
    }

    /// Call `stop_select(event, NULL)` of the driver (io.c:7541 when it has none).
    pub(crate) fn stop_select(&self, fd: i32) {
        call_driver_stop_select(self.driver(), fd);
    }
}

#[cfg(test)]
mod tests {
    use super::{EventStateType, FdSel, FdState, READ, deselect};
    use crate::drv::port_task::test_support::scheduled_io;
    use arinsal_erts_process::erl_poll::ERTS_POLL_EV_IN;

    #[test]
    fn deselect_cancels_a_queued_ready_callback() {
        // erl_start ran erts_init_check_io on the booted runtime.
        crate::nif_test_support::start_nif_test_scheduler();
        let mut state = FdState::default();
        state.sel = FdSel {
            ty: EventStateType::DrvSel,
            events: ERTS_POLL_EV_IN,
            active_events: 0,
            ..FdSel::default()
        };
        state.sel.drv = Some(super::alloc_drv_select_data(999));
        let task = scheduled_io(state.sel.task(0).unwrap());

        assert!(state.sel.task_is_scheduled(0));
        let _ = deselect(&mut state, 999, READ);
        assert!(!state.sel.task_is_scheduled(0));
        assert!(state.sel.is_unknown());
        let cleanup = state.check_fd_cleanup();
        assert!(state.sel.drv.is_none());
        drop(cleanup);
        drop(task);
    }

    #[test]
    fn deselect_keeps_an_executing_callback_serialized() {
        // erl_start ran erts_init_check_io on the booted runtime.
        crate::nif_test_support::start_nif_test_scheduler();
        let mut state = FdState::default();
        state.sel = FdSel {
            ty: EventStateType::DrvSel,
            events: ERTS_POLL_EV_IN,
            active_events: 0,
            ..FdSel::default()
        };
        state.sel.drv = Some(super::alloc_drv_select_data(999));
        let task = scheduled_io(state.sel.task(0).unwrap());
        assert!(task.claim_for_execution());

        let _ = deselect(&mut state, 999, READ);
        assert!(state.sel.task_is_scheduled(0));
        // check_fd_cleanup must keep ErtsDrvSelectDataState alive while the task executes.
        let cleanup = state.check_fd_cleanup();
        assert!(state.sel.drv.is_some());
        drop(cleanup);

        // Once the executing task resets its handle, check_fd_cleanup frees it.
        state.sel.task(0).unwrap().reset();
        let cleanup = state.check_fd_cleanup();
        assert!(state.sel.drv.is_none());
        drop(cleanup);
        drop(task);
    }

    #[test]
    fn fd_sel_size_fits_64_byte_fd_state() {
        assert_eq!(std::mem::size_of::<FdSel>(), 48);
    }
}
