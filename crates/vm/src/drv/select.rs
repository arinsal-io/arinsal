//! `driver_select`: the driver event state of a descriptor.
//!
//! Port of erts/emulator/sys/common/erl_check_io.c (driver_select :988, deselect :878,
//! drv_select_steal :1711, iready/oready :1874, erts_check_io task execution and
//! `erts_io_notify_port_task_executed`), OTP-29.1.1, for a kqueue poll set: updates are
//! applied synchronously (`wake_poller == 0`), so `stop_select` runs inside the
//! `driver_select` call that removes the last event. `enif_select` (erl_check_io.c:1236)
//! shares the state like `ErtsDrvEventState` does: an fd is either a driver or a NIF
//! selection, and the other kind steals it.
//!
//! The state lives in the `ErtsDrvEventState` array: check_io gives this module the slot
//! of a descriptor under its lock, and the poller hands readiness
//! back through [`poll_event`] while it holds the same lock, so there is no second table.

use std::ffi::{c_int, c_void};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::drv::check_io::with_sel;
use crate::drv::port_task::{ErtsPortTaskHandle, erts_port_task_abort};
use crate::drv::task::{call2, event_of};
use crate::drv::{Port, PortRef, REDS_INPUT, layout};
use arinsal_alloc::typed::{ErtsAlcType, FixAllocBox};
use arinsal_term::Term;

/// `ERL_DRV_READ`.
pub const READ: c_int = layout::ERL_DRV_READ as c_int;
/// `ERL_DRV_WRITE`.
pub const WRITE: c_int = layout::ERL_DRV_WRITE as c_int;
/// `ERL_DRV_USE`.
pub const USE: c_int = layout::ERL_DRV_USE as c_int;
/// `ERL_DRV_USE_NO_CALLBACK`.
pub(crate) const USE_NO_CALLBACK: c_int = layout::ERL_DRV_USE_NO_CALLBACK as c_int;

const DIRS: [c_int; 2] = [READ, WRITE];

/// `inport`/`outport` and `iniotask`/`outiotask` of one direction of an
/// `ErtsDrvSelectDataState`.
#[derive(Default)]
struct DrvDir {
    /// Port that selected this direction (`select->inport`/`outport`).
    owner: Option<PortRef>,
    /// `ErtsIoTask.task`; the fix-allocated `ErtsDrvSelectDataState` keeps it in place while a
    /// task is scheduled.
    task: ErtsPortTaskHandle,
}

/// `ErtsDrvSelectDataState` (erl_check_io.c): the driver side of a selection, allocated from
/// `ERTS_ALC_T_DRV_SEL_D_STATE` by `alloc_drv_select_data`.
#[derive(Default)]
struct ErtsDrvSelectDataState {
    dirs: [DrvDir; 2],
}

/// The armed and in-flight registration of one direction (`state->active_events`).
#[derive(Default)]
struct ArmedDir {
    /// Registration of the armed event or of its ready task.
    reg: Option<u64>,
    /// The poll set holds this direction (`reg` is set and no readiness was seen yet).
    polled: bool,
}

const DRV_SEL_D_STATE: u32 = ErtsAlcType::DRV_SEL_D_STATE.number();
const NIF_SEL_D_STATE: u32 = ErtsAlcType::NIF_SEL_D_STATE.number();

type DrvSelectData = FixAllocBox<ErtsDrvSelectDataState, DRV_SEL_D_STATE>;
type NifSelectData = FixAllocBox<NifSel, NIF_SEL_D_STATE>;

/// `alloc_drv_select_data`: `erts_alloc(ERTS_ALC_T_DRV_SEL_D_STATE, ...)`, freed by dropping the
/// box (`free_drv_select_data`).
// Port of erts/emulator/sys/common/erl_check_io.c (alloc_drv_select_data), OTP-29.1.1.
fn alloc_drv_select_data() -> DrvSelectData {
    FixAllocBox::new_with(ErtsDrvSelectDataState::default)
        .expect("fixed-size driver select data state")
}

/// `alloc_nif_select_data` with `state->driver.stop.resource = resource`: `erts_alloc(
/// ERTS_ALC_T_NIF_SEL_D_STATE, ...)`, freed by dropping the box (`free_nif_select_data`).
// Port of erts/emulator/sys/common/erl_check_io.c (alloc_nif_select_data), OTP-29.1.1.
fn alloc_nif_select_data(resource: ErtsResource) -> NifSelectData {
    FixAllocBox::new_with(|| NifSel {
        resource,
        events: Default::default(),
    })
    .expect("fixed-size NIF select data state")
}

/// `ErtsResource *` of `state->driver.stop.resource`: the data pointer of the resource that
/// selected the descriptor, kept with `enif_keep_resource` while the selection holds it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct ErtsResource(usize);

impl ErtsResource {
    /// `DATA_TO_RESOURCE(obj)`.
    pub(crate) fn from_data(obj: *mut c_void) -> Self {
        Self(obj as usize)
    }

    fn data(self) -> *mut c_void {
        self.0 as *mut c_void
    }

    /// `rt->module:rt->name`.
    fn type_name(self) -> String {
        arinsal_nif::resource_type_name(self.0)
    }

    fn keep(self) {
        arinsal_nif::enif_keep_resource(self.data());
    }

    pub(crate) fn release(self) {
        arinsal_nif::enif_release_resource(self.data());
    }

    /// `erts_resource_stop(resource, fd, is_direct_call)`.
    pub(crate) fn stop(self, fd: i32, direct: bool) {
        arinsal_nif::resource_stop_data(self.0, fd, direct);
    }
}

/// `erts_send_error_to_logger_nogl` for the NIF select paths.
fn nif_log_error(text: &str) {
    if crate::erl_init::erts_is_initialized() {
        crate::port::log_error_for(text);
    }
}

/// `struct erts_nif_select_event`: the recipient and the message prepared for one direction.
/// `pid == NIL` (`None`) is an empty event.
#[derive(Default)]
pub(crate) struct ErtsNifSelectEvent {
    pid: Option<crate::Pid>,
    mp: Option<crate::process::MessageNode>,
}

impl ErtsNifSelectEvent {
    pub(crate) fn is_not_nil(&self) -> bool {
        self.pid.is_some()
    }

    /// `clear_select_event`: discard the unsent message.
    fn clear(&mut self) {
        self.pid = None;
        self.mp = None;
    }
}

/// `prepare_select_msg`: build the message of `mode` for `recipient` in place in `e`.
// Port of erts/emulator/sys/common/erl_check_io.c (prepare_select_msg), OTP-29.1.1.
fn prepare_select_msg(
    e: &mut ErtsNifSelectEvent,
    fd: i32,
    mode: c_int,
    recipient: Term,
    resource: ErtsResource,
    msg: Term,
    event_atom: &str,
) {
    const CUSTOM_MSG: c_int = 1 << 4;
    e.clear();
    let custom = mode & CUSTOM_MSG != 0;
    let words = arinsal_term::size_object(msg) + if custom { 0 } else { 3 + 5 };
    let select_fd = (mode & READ != 0).then_some(fd);
    let mp = crate::process::Message::nif_select_node(select_fd, words, |heap| {
        if custom {
            return Some(arinsal_term::copy_term(msg, heap));
        }
        let resource = arinsal_nif::resource_term(resource.data(), heap)?;
        let reference = arinsal_term::copy_term(msg, heap);
        let atoms = arinsal_term::global_atoms();
        let tag = Term::atom(atoms.intern("select").ok()?);
        let event = Term::atom(atoms.intern(event_atom).ok()?);
        arinsal_term::TermBuilder::new(heap)
            .tuple(&[tag, resource, reference, event])
            .ok()
    })
    .expect("enif_select_x: the resource and the message fit the reserved fragment");
    // The caller checked that an `on` recipient is a pid.
    e.pid = crate::Pid::from_term(recipient);
    e.mp = Some(mp);
}

/// `send_select_msg`: queue a prepared event to its recipient; a signal the scheduler poll
/// set made is sent as a NIF select signal.
// Port of erts/emulator/sys/common/erl_check_io.c:835 (send_select_msg), OTP-29.1.1.
pub(crate) fn send_select_msg(e: ErtsNifSelectEvent) {
    let (Some(pid), Some(mp)) = (e.pid, e.mp) else {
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

/// `ErtsNifSelectDataState` with the selecting resource (`state->driver.stop.resource`) while
/// the type is `ERTS_EV_TYPE_NIF`: the events of READ (0) and WRITE (1).
struct NifSel {
    resource: ErtsResource,
    events: [ErtsNifSelectEvent; 2],
}

/// `ErtsDrvEventState` of type `ERTS_EV_TYPE_DRV_SEL` or `ERTS_EV_TYPE_NIF`.
#[derive(Default)]
pub struct FdSel {
    /// `state->driver.nif` while the type is `ERTS_EV_TYPE_NIF`. It lives in the descriptor's
    /// state allocation, which is made with the selection and freed by `check_fd_cleanup`.
    nif: Option<NifSelectData>,
    /// `state->driver.select` while the type is `ERTS_EV_TYPE_DRV_SEL`.
    drv: Option<DrvSelectData>,
    /// `state->driver.stop.resource` while the type is `ERTS_EV_TYPE_STOP_NIF`.
    stop_nif: Option<ErtsResource>,
    /// `state->events`: `READ | WRITE`.
    events: c_int,
    /// `ERTS_EV_FLAG_USED`: `ERL_DRV_USE` was given when the events were set.
    used: bool,
    armed: [ArmedDir; 2],
}

impl FdSel {
    /// `select->inport`/`outport` of direction `dir`.
    fn owner(&self, dir: usize) -> Option<&PortRef> {
        self.drv.as_ref()?.dirs[dir].owner.as_ref()
    }

    /// `select->iniotask`/`outiotask` of direction `dir`.
    fn task(&self, dir: usize) -> Option<&ErtsPortTaskHandle> {
        self.drv.as_ref().map(|drv| &drv.dirs[dir].task)
    }

    /// Whether the io task of direction `dir` is scheduled.
    fn task_is_scheduled(&self, dir: usize) -> bool {
        self.task(dir).is_some_and(ErtsPortTaskHandle::is_scheduled)
    }

    /// Set or clear the selecting port of `dir`; the first selection allocates the driver data
    /// (`alloc_drv_select_data`).
    fn set_owner(&mut self, dir: usize, owner: Option<PortRef>) {
        if owner.is_some() && self.drv.is_none() {
            self.drv = Some(alloc_drv_select_data());
        }
        if let Some(drv) = self.drv.as_mut() {
            drv.dirs[dir].owner = owner;
        }
    }
}

/// The selection state of one descriptor in the table: allocated by the first selection,
/// released when nothing is selected any more (`ERTS_EV_TYPE_NONE`).
pub type SelSlot = Option<Box<FdSel>>;

/// Whether check-I/O still owns a NIF selection after its last readiness event.
pub fn has_nif_selection(slot: &SelSlot) -> bool {
    slot.as_ref().is_some_and(|sel| sel.nif.is_some())
}

/// Whether the descriptor is in `ERTS_EV_TYPE_STOP_NIF`.
pub fn nif_stop_pending(slot: &SelSlot) -> bool {
    slot.as_ref().is_some_and(|sel| sel.stop_nif.is_some())
}

/// Finish `ERTS_EV_TYPE_STOP_NIF` after the fallback pollset reports its deletion.
// Port of erts/emulator/sys/common/erl_check_io.c (erts_check_io), OTP-29.1.1.
pub(crate) fn finish_nif_stop(slot: &mut SelSlot) -> Option<ErtsResource> {
    let resource = slot.as_mut()?.stop_nif.take()?;
    *slot = None;
    Some(resource)
}

/// The directions the poll set must hold for `slot` (`active_events`), as `(read, write)`.
pub fn wanted(slot: &SelSlot) -> (bool, bool) {
    slot.as_ref().map_or((false, false), |sel| {
        (sel.armed[0].polled, sel.armed[1].polled)
    })
}

/// Whether the polled directions belong to a driver (`driver_select`) rather than a NIF.
pub fn is_driver_selection(slot: &SelSlot) -> bool {
    slot.as_ref().is_some_and(|sel| sel.nif.is_none())
}

/// Polled directions of a driver selection and of a NIF selection, for `check_io_debug`.
pub fn selection_counts(slot: &SelSlot) -> (usize, usize) {
    let Some(sel) = slot else {
        return (0, 0);
    };
    let polled = sel.armed.iter().filter(|dir| dir.polled).count();
    if sel.nif.is_some() {
        (0, polled)
    } else {
        (polled, 0)
    }
}

/// The poller rejected the descriptor (`ERTS_POLL_EV_NVAL`): nothing is polled any more. The
/// result is the mask of directions that were.
pub fn rejected(slot: &mut SelSlot) -> c_int {
    let Some(sel) = slot else {
        return 0;
    };
    let mut mask = 0;
    for (dir, bit) in DIRS.iter().enumerate() {
        if std::mem::take(&mut sel.armed[dir].polled) {
            mask |= bit;
        }
    }
    mask
}

/// The poller reported `ERTS_POLL_EV_NVAL` alone for a selected descriptor: report it and
/// unmap the selection, without calling any callback.
///
/// Port of erts/emulator/sys/common/erl_check_io.c:2274 (bad_fd_in_pollset), OTP-29.1.1.
pub fn bad_fd_in_pollset(slot: &mut SelSlot, fd: i32) {
    let Some(state) = slot.as_deref() else {
        return;
    };
    let events = state.events & (READ | WRITE);
    let [inport, outport] = [state.owner(0), state.owner(1)];
    let port_text = |port: &Port| {
        let name = port.command_name();
        let name = if name.is_empty() { "<unknown>" } else { name };
        (
            format!("#Port<0.{}>", port.number()),
            port.driver.name().into_owned(),
            name.to_owned(),
        )
    };
    let text = if events != 0 {
        let (io_str, port) = if events == READ | WRITE {
            let same = matches!((inport, outport), (Some(a), Some(b)) if a.id() == b.id());
            ("input/output", if same { inport } else { None })
        } else if events & READ != 0 {
            ("input", inport)
        } else {
            ("output", outport)
        };
        let mut text = format!("Bad {io_str} fd in erts_poll()! fd={fd}, ");
        if let Some(nif) = &state.nif {
            text.push_str(&format!("resource={}\n", nif.resource.type_name()));
        } else if let Some(port) = port {
            let (id, driver, name) = port_text(port);
            text.push_str(&format!("port={id}, driver={driver}, name={name}\n"));
        } else {
            let part = |port: Option<&PortRef>| {
                port.map_or(
                    (
                        "undefined".to_owned(),
                        "<unknown>".to_owned(),
                        "<unknown>".to_owned(),
                    ),
                    |port| port_text(port),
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
    if state.nif.is_some() {
        nif_log_error(&text);
    } else if let Some(port) = inport.or(outport) {
        crate::port::io::log_error(port, &text);
    }
    // "unmap entry"
    deselect(&mut Table(slot), 0);
}

/// The slot with the fd lock held, as the erl_check_io.c functions see `ErtsDrvEventState`.
struct Table<'a>(&'a mut SelSlot);

impl Table<'_> {
    fn get(&self) -> Option<&FdSel> {
        self.0.as_deref()
    }

    fn get_mut(&mut self) -> Option<&mut FdSel> {
        self.0.as_deref_mut()
    }

    fn contains(&self) -> bool {
        self.0.is_some()
    }

    fn remove(&mut self) {
        *self.0 = None;
    }

    /// `new_drv_ev_state`: an entry of type NONE until something is selected.
    fn entry(&mut self) -> &mut FdSel {
        self.0.get_or_insert_with(Default::default)
    }
}

/// Run `f` on the slot of `fd` under its lock. The second result is the mask of directions the
/// poller rejected while the table brought the poll set in line.
fn locked<R>(fd: i32, f: impl FnOnce(&mut Table) -> R) -> (R, c_int) {
    with_sel(fd, false, |state, _| f(&mut Table(&mut state.sel)))
        .expect("the descriptor already has a table slot")
}

fn locked_input_task_executed<R>(fd: i32, f: impl FnOnce(&mut Table) -> R) -> (R, c_int) {
    with_sel(fd, true, |state, _| f(&mut Table(&mut state.sel)))
        .expect("the input task has a descriptor table slot")
}

/// `locked` for a driver selection: a rejected descriptor is reported ready at once
/// (`new_events & (ERR|NVAL)` in driver_select) and the driver finds the error.
fn locked_driver<R>(fd: i32, f: impl FnOnce(&mut Table) -> R) -> R {
    let (result, mask) = locked(fd, f);
    if mask != 0 {
        ready_now(fd, mask);
    }
    result
}

fn locked_driver_after_input_task<R>(fd: i32, f: impl FnOnce(&mut Table) -> R) -> R {
    let (result, mask) = locked_input_task_executed(fd, f);
    if mask != 0 {
        ready_now(fd, mask);
    }
    result
}

fn ready_now(fd: i32, mask: c_int) {
    let _ = with_sel(fd, false, |io_state, _| {
        let in_scheduler = io_state.in_scheduler();
        let table = &mut Table(&mut io_state.sel);
        for (dir, bit) in DIRS.iter().enumerate() {
            let Some(state) = table.get_mut() else {
                break;
            };
            if mask & bit != 0
                && state.nif.is_none()
                && !state.task_is_scheduled(dir)
                && let Some(owner) = state.owner(dir).cloned()
            {
                state.armed[dir].reg = Some(next_registration());
                state.armed[dir].polled = false;
                if !schedule_ready(&owner, fd, dir, state, in_scheduler) {
                    report_stale(&owner, *bit);
                    deselect(table, *bit);
                }
            }
        }
    })
    .expect("the descriptor already has a table slot");
}

// Port of erts/emulator/sys/common/erl_check_io.c:1874 (iready) and :1893 (oready),
// OTP-29.1.1: an input event is a scheduler event when the descriptor is in the scheduler
// pollset (`ERTS_EV_FLAG_IN_SCHEDULER`); an output event never is.
fn schedule_ready(port: &Port, fd: i32, dir: usize, state: &FdSel, in_scheduler: bool) -> bool {
    let reg = state.armed[dir]
        .reg
        .expect("selected direction has a registration");
    let task = state
        .task(dir)
        .expect("a driver selection has its select data");
    port.schedule_io(fd, dir, reg, dir == 0 && in_scheduler, task)
}

fn next_registration() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Arm direction `dir` if it is selected, not armed and not running
/// (`state->active_events |= ...` plus `erts_io_control`); the table updates the poll set when
/// the slot is released.
fn arm_dir(state: &mut FdSel, dir: usize) {
    let slot = &mut state.armed[dir];
    if state.events & DIRS[dir] == 0 || slot.reg.is_some() {
        return;
    }
    slot.reg = Some(next_registration());
    slot.polled = true;
}

fn disarm(state: &mut FdSel, dir: usize) {
    // erl_check_io.c (abort_tasks): abort through ErtsIoTask.task before clearing selection.
    let aborted = match state.task(dir) {
        Some(task) if task.is_scheduled() => erts_port_task_abort(None, task),
        _ => true,
    };
    if aborted {
        state.armed[dir].reg = None;
    }
    state.armed[dir].polled = false;
}

/// Port of erl_check_io.c:878 (deselect): drop `mode` (all when zero); an entry without
/// events leaves the table (`ERTS_EV_TYPE_NONE`).
fn deselect(table: &mut Table, mode: c_int) {
    let Some(state) = table.get_mut() else {
        return;
    };
    let mode = if mode == 0 { READ | WRITE } else { mode };
    for (dir, bit) in DIRS.iter().enumerate() {
        if mode & bit != 0 {
            disarm(state, dir);
            state.set_owner(dir, None);
            state.events &= !bit;
        }
    }
    if state.events == 0 {
        table.remove();
    }
}

/// Port of io.c:5463 (print_driver_name), without the port id: the port and driver names
/// with a trailing space.
fn name_part(port: &Port) -> String {
    let name = port.command_name();
    let driver = port.driver.name();
    if name.is_empty() || name == driver {
        format!("{driver} ")
    } else {
        format!("{driver} ({name}) ")
    }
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

/// Port of io.c:5421 (erts_stale_drv_select) for the report only.
fn report_stale(owner: &Port, mode: c_int) {
    let kind = match mode {
        m if m == READ | WRITE => "Input/Output",
        WRITE => "Output",
        READ => "Input",
        _ => "",
    };
    let name = owner.command_name();
    let name = if name.is_empty() { "<unknown>" } else { name };
    crate::port::io::log_error(
        owner,
        &format!(
            "#Port<0.{}>: {name}: {kind} driver gone away without deselecting!\n",
            owner.number()
        ),
    );
}

/// Port of erl_check_io.c:1530 (need2steal/chk_stale): `true` when a live port other
/// than the new selector holds `mode`; a dead owner is reported and deselected.
fn need_to_steal(table: &mut Table, mode: c_int) -> bool {
    let mut steal = false;
    for (dir, bit) in DIRS.iter().enumerate() {
        if mode & bit == 0 {
            continue;
        }
        let Some(owner) = table.get().and_then(|s| s.owner(dir).cloned()) else {
            continue;
        };
        if owner.live() {
            steal = true;
        } else {
            report_stale(&owner, *bit);
            deselect(table, *bit);
        }
    }
    steal
}

/// Port of erl_check_io.c:1711 (drv_select_steal) and :1616 (steal).
fn steal(table: &mut Table, fd: i32, port: &Port, mode: c_int, on: bool) {
    if !need_to_steal(table, mode) {
        return;
    }
    // Port of io.c:5476 (print_drv_select_op).
    let mut text = format!(
        "driver_select({:#x}, {fd},{}) by {}driver #Port<0.{}> stealing control of fd={fd} from ",
        port.handle() as usize,
        mode_text(mode, on),
        name_part(port),
        port.number()
    );
    let mut deselect_mode = 0;
    if let Some(state) = table.get() {
        for (dir, bit) in DIRS.iter().enumerate() {
            if mode & bit == 0 {
                continue;
            }
            if let Some(owner) = state.owner(dir) {
                if deselect_mode != 0 {
                    text.push_str("and ");
                }
                text.push_str(if dir == 0 {
                    "input driver "
                } else {
                    "output driver "
                });
                text.push_str(&format!("{}#Port<0.{}> ", name_part(owner), owner.number()));
                deselect_mode |= bit;
            }
        }
    }
    text.push('\n');
    if deselect_mode != 0 {
        deselect(table, deselect_mode);
    }
    crate::port::io::log_error(port, &text);
}

/// Port of erl_check_io.c:988 (driver_select). `fd` is the descriptor behind the
/// `ErlDrvEvent`.
pub(crate) fn driver_select(port: &Port, fd: i32, mode: c_int, on: bool) -> c_int {
    if fd < 0 {
        return -1;
    }
    type Outcome = (Option<bool>, Option<ErtsResource>, bool);
    let select = |table: &mut Table, _| -> Outcome {
        let mut mode = mode;
        if !on {
            if !table.contains() {
                // Fast track to stop_select for an fd that was never selected.
                return (Some(mode & USE_NO_CALLBACK == USE), None, false);
            }
            // erts does not clear the events for ERL_DRV_USE_NO_CALLBACK.
            if mode & USE_NO_CALLBACK == USE {
                mode |= READ | WRITE;
            }
        }
        // erl_check_io.c:1049: `ERTS_EV_TYPE_NIF` goes through `drv_select_steal`.
        let released = if let Some(state) = table.get_mut()
            && state.stop_nif.is_some()
        {
            // erl_check_io.c:steal_pending_stop_nif. The old NIF must not close a
            // descriptor the driver is selecting or stopping now.
            if on || mode & USE_NO_CALLBACK == USE {
                let stopped = state.stop_nif.take();
                crate::port::io::log_error(
                    port,
                    "driver_select called before stop was called for NIF resource\n",
                );
                stopped
            } else {
                crate::port::io::log_error(port, "driver_select ignored repeated call\n");
                return (Some(false), None, false);
            }
        } else if table.get().is_some_and(|s| s.nif.is_some()) {
            steal_from_nif(table, fd, port, mode, on)
        } else {
            None
        };
        // `new_drv_ev_state`: an entry of type NONE until something is selected.
        table.entry();
        for (dir, bit) in DIRS.iter().enumerate() {
            if mode & bit == 0 {
                continue;
            }
            let other = table.get().and_then(|s| s.owner(dir));
            if other.is_some_and(|owner| owner.id() != port.id()) {
                steal(table, fd, port, mode, on);
            }
        }
        let state = table.entry();
        let ctl = mode & (READ | WRITE);
        let mut stop_select = false;
        if on {
            let ctl = ctl & !state.events;
            state.events |= ctl;
            for (dir, bit) in DIRS.iter().enumerate() {
                if ctl & bit != 0 {
                    state.set_owner(dir, Some(port.arc()));
                    arm_dir(state, dir);
                }
            }
            if ctl != 0 && mode & USE != 0 {
                state.used = true;
            }
        } else {
            let ctl = ctl & state.events;
            state.events &= !ctl;
            for (dir, bit) in DIRS.iter().enumerate() {
                if ctl & bit != 0 {
                    disarm(state, dir);
                    state.set_owner(dir, None);
                }
            }
            // Keep a used entry; the fd will probably be selected again.
            if state.events == 0 && (mode & USE != 0 || !state.used) {
                table.remove();
                // The entry is gone; below `state` must not be used.
            }
            stop_select = mode & USE_NO_CALLBACK == USE;
        }
        // check_fd_cleanup: an entry that never got an event is not kept.
        if table
            .get()
            .is_some_and(|state| state.events == 0 && !state.used)
        {
            table.remove();
        }
        (None, released, stop_select)
    };
    let (outcome, rejected_mask) = match with_sel(fd, false, |state, lazy_delete| {
        select(&mut Table(&mut state.sel), lazy_delete)
    }) {
        Ok(result) => result,
        Err(error) => {
            // Port of erl_check_io.c (drv_select_large_fd_error), OTP-29.1.1.
            if fd > 0 {
                crate::port::io::log_error(
                    port,
                    &format!(
                        "driver_select({:#x}, {fd},{}) by {}driver #Port<0.{}> failed: {error}\n",
                        port.handle() as usize,
                        mode_text(mode, on),
                        name_part(port),
                        port.number()
                    ),
                );
            }
            return -1;
        }
    };
    let (early_stop, released, stop_select) = outcome;
    if let Some(stop) = early_stop {
        if stop {
            port.stop_select(fd);
        }
        return 0;
    }
    if rejected_mask != 0 {
        ready_now(fd, rejected_mask);
    }
    if let Some(resource) = released {
        resource.release();
    }
    if stop_select {
        port.stop_select(fd);
    }
    0
}

/// Port of erl_check_io.c:878 (deselect) for `ERTS_EV_TYPE_NIF` with mode 0: drop the
/// events and pending messages and hand back the resource the selection kept; the
/// caller releases it once the table is unlocked.
fn deselect_nif(table: &mut Table) -> Option<ErtsResource> {
    let state = table.get_mut()?;
    for dir in 0..2 {
        disarm(state, dir);
    }
    state.events = 0;
    let nif = state.nif.take();
    if !state.used {
        table.remove();
    }
    nif.map(|nif| nif.resource)
}

/// `steal` text for a `ERTS_EV_TYPE_NIF` victim (erl_check_io.c:1638).
fn nif_victim_text(state: &FdSel) -> String {
    let Some(nif) = &state.nif else {
        return "no one\n".into();
    };
    let mut text = format!("resource {}", nif.resource.type_name());
    let mut with = "with";
    for (event, label) in nif.events.iter().zip(["in-pid", "out-pid"]) {
        if let Some(pid) = event.pid {
            text.push_str(&format!(" {with} {label} {pid:?}"));
            with = "and";
        }
    }
    text.push('\n');
    text
}

/// Port of erl_check_io.c:1711 (drv_select_steal) when the victim is a NIF selection.
fn steal_from_nif(
    table: &mut Table,
    fd: i32,
    port: &Port,
    mode: c_int,
    on: bool,
) -> Option<ErtsResource> {
    let victim = nif_victim_text(table.get()?);
    let text = format!(
        "driver_select({:#x}, {fd},{}) by {}driver #Port<0.{}> stealing control of fd={fd} from {victim}",
        port.handle() as usize,
        mode_text(mode, on),
        name_part(port),
        port.number()
    );
    let released = deselect_nif(table);
    crate::port::io::log_error(port, &text);
    released
}

/// What the first pass of [`nif_select`] decided.
enum NifPass {
    /// STOP of a descriptor nobody selected: straight to the stop callback.
    Fast,
    Pending,
    Ran {
        on: bool,
        mode: c_int,
        stop_mode: bool,
        released: Option<ErtsResource>,
        ret: c_int,
        old_events: c_int,
        ctl: c_int,
    },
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
    const NOTSUP: c_int = 1 << 7;
    if fd < 0 {
        return i32::MIN | INVALID_EVENT;
    }
    // The kqueue poll set has no error event (ERTS_POLL_EV_ERR).
    if mode & STOP == 0 && mode & ERROR != 0 {
        return i32::MIN | NOTSUP;
    }
    // The events an `on` call replaced, put back when the poller rejects the new directions.
    let mut prev: [ErtsNifSelectEvent; 2] = Default::default();
    let result = with_sel(fd, false, |io_state, lazy_delete| {
        let table = &mut Table(&mut io_state.sel);
        let known = table.contains();
        let flags = mode;
        let (on, mode) = if mode & STOP != 0 {
            if !known {
                // Fast track to the stop callback.
                return NifPass::Fast;
            }
            (false, READ | WRITE | USE)
        } else {
            (mode & CANCEL == 0, mode)
        };
        let stop_mode = mode & USE != 0;
        // Stealing: another resource, or a driver holding one of the selected directions.
        let mut released = None;
        if let Some(state) = table.get_mut()
            && let Some(previous) = state.stop_nif
        {
            if on || (stop_mode && previous != resource) {
                released = state.stop_nif.take();
                table.remove();
                nif_log_error("enif_select called before stop was called for NIF resource\n");
                return NifPass::Ran {
                    on,
                    mode,
                    stop_mode: false,
                    released,
                    ret: STOP_SCHEDULED,
                    old_events: 0,
                    ctl: 0,
                };
            }
            nif_log_error("enif_select ignored repeated call\n");
            return NifPass::Pending;
        }
        if let Some(nif) = table.get().and_then(|s| s.nif.as_ref()) {
            if nif.resource != resource {
                // Port of erl_check_io.c:1722 (nif_select_steal).
                let text = format!(
                    "enif_select(_, {fd},{}, {}) stealing control of fd={fd} from {}",
                    nif_mode_text(mode),
                    resource.type_name(),
                    table.get().map(nif_victim_text).unwrap_or_default()
                );
                released = deselect_nif(table);
                nif_log_error(&text);
            }
        } else if table.contains() && need_to_steal(table, mode & (READ | WRITE)) {
            let mut text = format!(
                "enif_select(_, {fd},{}, {}) stealing control of fd={fd} from ",
                nif_mode_text(mode),
                resource.type_name()
            );
            let mut deselect_mode = 0;
            if let Some(state) = table.get() {
                for (dir, bit) in DIRS.iter().enumerate() {
                    if mode & bit == 0 {
                        continue;
                    }
                    if let Some(owner) = state.owner(dir) {
                        if deselect_mode != 0 {
                            text.push_str("and ");
                        }
                        text.push_str(if dir == 0 {
                            "input driver "
                        } else {
                            "output driver "
                        });
                        text.push_str(&format!("{}#Port<0.{}> ", name_part(owner), owner.number()));
                        deselect_mode |= bit;
                    }
                }
            }
            text.push('\n');
            if deselect_mode != 0 {
                deselect(table, deselect_mode);
            }
            nif_log_error(&text);
        }
        let already_nif = table.get().is_some_and(|state| state.nif.is_some());
        if released.is_some() {
            // Port of erl_check_io.c:902-929 (deselect of a stolen NIF), OTP-29.1.1.
            io_state.clear_nif_select();
            io_state.remove_scheduler_interest(fd);
        }
        let mut migrated = false;
        if !on {
            io_state.clear_nif_select();
        } else if already_nif && mode & READ != 0 {
            match io_state.nif_read_reselect(fd, recipient) {
                Ok(result) => migrated = result,
                Err(_) => {
                    return NifPass::Ran {
                        on,
                        mode,
                        stop_mode,
                        released,
                        ret: i32::MIN | FAILED,
                        old_events: 0,
                        ctl: 0,
                    };
                }
            }
        }
        let table = &mut Table(&mut io_state.sel);
        let state = table.entry();
        if migrated {
            state.events |= READ;
            arm_dir(state, 0);
        }
        let old_events = state.events;
        let mut ctl = mode & (READ | WRITE);
        let mut ret = 0;
        if on {
            ctl &= !old_events;
            state.events |= ctl;
            for (dir, bit) in DIRS.iter().enumerate() {
                if ctl & bit != 0 {
                    arm_dir(state, dir);
                }
            }
            // `alloc_nif_select_data` and `state->driver.stop.resource = resource`.
            if state.nif.is_none() {
                resource.keep();
                state.nif = Some(alloc_nif_select_data(resource));
            }
            let nif = state.nif.as_mut().expect("the selection has its NIF data");
            for (dir, name) in [(0, "ready_input"), (1, "ready_output")] {
                if mode & DIRS[dir] != 0 {
                    prev[dir] = std::mem::take(&mut nif.events[dir]);
                    prepare_select_msg(
                        &mut nif.events[dir],
                        fd,
                        flags,
                        recipient,
                        resource,
                        msg,
                        name,
                    );
                }
            }
        } else {
            ctl &= old_events;
            state.events &= !ctl;
            for (dir, bit) in DIRS.iter().enumerate() {
                if ctl & bit != 0 {
                    disarm(state, dir);
                }
            }
            if let Some(nif) = state.nif.as_mut() {
                for (dir, cancelled) in [(0, READ_CANCELLED), (1, WRITE_CANCELLED)] {
                    if mode & DIRS[dir] != 0 && nif.events[dir].is_not_nil() {
                        nif.events[dir].clear();
                        ret |= cancelled;
                    }
                }
            }
            if stop_mode {
                let had_nif = state.nif.take();
                state.used = false;
                if lazy_delete {
                    state.stop_nif = Some(had_nif.map_or_else(
                        || {
                            resource.keep();
                            resource
                        },
                        |nif| nif.resource,
                    ));
                    ret |= STOP_SCHEDULED;
                } else {
                    released = had_nif.map(|nif| nif.resource).or(released);
                    ret |= STOP_CALLED;
                }
            }
        }
        // check_fd_cleanup
        if table
            .get()
            .is_some_and(|s| s.events == 0 && s.nif.is_none() && s.stop_nif.is_none() && !s.used)
        {
            table.remove();
        }
        NifPass::Ran {
            on,
            mode,
            stop_mode,
            released,
            ret,
            old_events,
            ctl,
        }
    });
    let (pass, rejected_mask) = match result {
        Ok(result) => result,
        Err(error) => {
            // Port of erl_check_io.c (nif_select_large_fd_error), OTP-29.1.1.
            if fd > 0 {
                nif_log_error(&format!(
                    "enif_select(_, {fd},{}, {}) failed: {error}\n",
                    nif_mode_text(mode),
                    resource.type_name(),
                ));
            }
            return i32::MIN | INVALID_EVENT;
        }
    };
    let NifPass::Ran {
        on,
        mode,
        stop_mode,
        mut released,
        mut ret,
        old_events,
        ctl,
    } = pass
    else {
        return match pass {
            NifPass::Fast => {
                resource.stop(fd, true);
                STOP_CALLED
            }
            NifPass::Pending => STOP_SCHEDULED,
            NifPass::Ran { .. } => unreachable!(),
        };
    };
    let mut extra = None;
    if on && rejected_mask & ctl != 0 {
        // `new_events & ERTS_POLL_EV_NVAL`: the poller took none of the new directions.
        let (undone, _) = locked(fd, |table| {
            let mut undone = None;
            if let Some(state) = table.get_mut() {
                for (dir, bit) in DIRS.iter().enumerate() {
                    if rejected_mask & ctl & bit != 0 {
                        state.armed[dir].reg = None;
                    }
                }
                if old_events == 0 {
                    // A fresh selection is undone.
                    if let Some(nif) = state.nif.take() {
                        state.events = 0;
                        undone = Some(nif.resource);
                    }
                } else if let Some(nif) = state.nif.as_mut() {
                    for dir in 0..2 {
                        if mode & DIRS[dir] != 0 {
                            nif.events[dir] = std::mem::take(&mut prev[dir]);
                        }
                    }
                }
            }
            if table
                .get()
                .is_some_and(|s| s.events == 0 && s.nif.is_none() && !s.used)
            {
                table.remove();
            }
            undone
        });
        extra = undone;
        ret = i32::MIN | FAILED;
    }
    // The replaced events are discarded once the descriptor lock is released.
    drop(prev);
    if stop_mode && ret & STOP_CALLED != 0 {
        resource.stop(fd, true);
    }
    for resource in [released.take(), extra].into_iter().flatten() {
        resource.release();
    }
    ret
}

fn nif_mode_text(mode: c_int) -> String {
    format!(
        "{}{}{}",
        if mode & 1 != 0 { " READ" } else { "" },
        if mode & 2 != 0 { " WRITE" } else { "" },
        if mode & 4 != 0 {
            " STOP"
        } else if mode & 8 != 0 {
            " CANCEL"
        } else {
            ""
        }
    )
}

/// The poller saw `readable`/`writable`/`error` on `fd` (erl_check_io.c:2102, erts_check_io),
/// with the descriptor lock held. A NIF selection sends its message; a driver selection becomes
/// an input or output task of the owning port, or is reported stale. The result is the work to
/// do once the lock is released.
pub(crate) fn poll_event(
    slot: &mut SelSlot,
    fd: i32,
    readable: bool,
    writable: bool,
    error: bool,
    in_scheduler: bool,
) -> [ErtsNifSelectEvent; 2] {
    let mut messages: [ErtsNifSelectEvent; 2] = Default::default();
    for (dir, message) in messages.iter_mut().enumerate() {
        let Some(state) = slot.as_deref_mut() else {
            break;
        };
        let seen = if dir == 0 { readable } else { writable };
        if !state.armed[dir].polled || !(error || seen) {
            continue;
        }
        state.armed[dir].polled = false;
        if state.armed[dir].reg.is_none() {
            continue;
        }
        if let Some(nif) = state.nif.as_mut() {
            // erl_check_io.c:2121 (`ERTS_EV_TYPE_NIF` in erts_check_io): the selection is
            // one-shot; the prepared message goes to its recipient.
            state.armed[dir].reg = None;
            state.events &= !DIRS[dir];
            *message = std::mem::take(&mut nif.events[dir]);
            continue;
        }
        let Some(owner) = state.owner(dir).cloned() else {
            state.armed[dir].reg = None;
            continue;
        };
        if !schedule_ready(&owner, fd, dir, state, in_scheduler) {
            // erl_check_io.c:1884 (stale_drv_select): the port died with the fd selected.
            report_stale(&owner, DIRS[dir]);
            deselect(&mut Table(slot), DIRS[dir]);
        }
    }
    messages
}

/// Execute the input or output task of `port` for registration `reg`: run
/// `ready_input`/`ready_output`, then re-arm the event if it is still selected
/// (`erts_io_notify_port_task_executed`). Returns the task's reductions.
///
/// Port of erts/emulator/beam/erl_port_task.c:1776-1806 (ERTS_PORT_TASK_INPUT/OUTPUT),
/// OTP-29.1.1.
pub(crate) fn ready(port: &Port, fd: i32, dir: usize, reg: u64) -> i32 {
    port.run_io(dir, fd);
    let rearm = |table: &mut Table| {
        if let Some(state) = table.get_mut()
            && state.armed[dir].reg == Some(reg)
        {
            // erts_io_notify_port_task_executed(.., reset_port_task_handle).
            if let Some(task) = state.task(dir) {
                task.reset();
            }
            state.armed[dir].reg = None;
            arm_dir(state, dir);
        }
    };
    if dir == 0 {
        locked_driver_after_input_task(fd, rearm);
    } else {
        locked_driver(fd, rearm);
    }
    // ERTS_PORT_REDS_INPUT and ERTS_PORT_REDS_OUTPUT are equal (erl_port.h:365-366).
    REDS_INPUT
}

// Port of erts/emulator/beam/erl_port_task.c (begin_port_cleanup) and
// erts/emulator/sys/common/erl_check_io.c (erts_stale_drv_select), OTP-29.1.1.
pub(crate) fn stale_io_task(port: &Port, fd: i32, dir: usize, reg: u64) {
    locked_driver(fd, |table| {
        if let Some(state) = table.get_mut()
            && state.armed[dir].reg == Some(reg)
        {
            if let Some(task) = state.task(dir) {
                task.reset();
            }
            report_stale(port, DIRS[dir]);
            deselect(table, DIRS[dir]);
        }
    });
}

impl Port {
    /// Port of erl_port_task.c:1776 (ERTS_PORT_TASK_INPUT/OUTPUT) with the default
    /// callbacks of io.c:7517 (no_ready_input_callback/no_ready_output_callback).
    /// The port task executor already holds the port lock and claimed the task.
    fn run_io(&self, dir: usize, fd: i32) {
        if let Some(native) = &self.driver.native {
            let started = std::time::Instant::now();
            if dir == 0 {
                native.ready_input(self, fd);
            } else {
                native.ready_output(self, fd);
            }
            let op = if dir == 0 { "input" } else { "output" };
            crate::port::io::task_done(self, op, started.elapsed().as_nanos() as u64);
            return;
        }
        let callback = if dir == 0 {
            self.driver.callbacks.ready_input
        } else {
            self.driver.callbacks.ready_output
        };
        match callback {
            Some(callback) => {
                let started = std::time::Instant::now();
                call2(callback, self.data(), event_of(fd));
                let op = if dir == 0 { "input" } else { "output" };
                crate::port::io::task_done(self, op, started.elapsed().as_nanos() as u64);
            }
            None => {
                let (kind, callback, bit) = if dir == 0 {
                    ("Input", "ready_input()", READ)
                } else {
                    ("Output", "ready_output()", WRITE)
                };
                crate::port::io::log_error(
                    self,
                    &format!(
                        "#Port<0.{}>: {kind} driver '{}' {}does not implement the {callback} callback!\n",
                        self.number(),
                        self.driver.name(),
                        {
                            let name = self.command_name();
                            if name == self.driver.name() || name.is_empty() {
                                String::new()
                            } else {
                                format!("({name}) ")
                            }
                        },
                    ),
                );
                driver_select(self, fd, bit | USE_NO_CALLBACK, false);
            }
        }
    }

    /// Call `stop_select(event, NULL)` of the driver (io.c:7541 when it has none).
    pub(crate) fn stop_select(&self, fd: i32) {
        if let Some(native) = &self.driver.native {
            native.stop_select(fd);
            return;
        }
        match self.driver.callbacks.stop_select {
            Some(callback) => call2(callback, event_of(fd), std::ptr::null_mut()),
            None => crate::port::io::log_error(
                self,
                &format!(
                    "Driver does not implement stop_select callback (event={fd}, private=0x0)!\n"
                ),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FdSel, READ, disarm};
    use crate::drv::port_task::test_support::scheduled_io;

    #[test]
    fn deselect_cancels_a_queued_ready_callback() {
        crate::drv::start_test_allocators();
        let mut state = FdSel {
            events: READ,
            ..FdSel::default()
        };
        state.drv = Some(super::alloc_drv_select_data());
        state.armed[0].reg = Some(17);
        let task = scheduled_io(state.task(0).unwrap(), 17);

        assert!(state.task_is_scheduled(0));
        disarm(&mut state, 0);
        assert!(!state.task_is_scheduled(0));
        assert_eq!(state.armed[0].reg, None);
        drop(task);
    }

    #[test]
    fn deselect_keeps_an_executing_callback_serialized() {
        crate::drv::start_test_allocators();
        let mut state = FdSel {
            events: READ,
            ..FdSel::default()
        };
        state.drv = Some(super::alloc_drv_select_data());
        state.armed[0].reg = Some(17);
        let task = scheduled_io(state.task(0).unwrap(), 17);
        assert!(task.claim_for_execution());

        disarm(&mut state, 0);
        assert_eq!(state.armed[0].reg, Some(17));
        assert!(state.task_is_scheduled(0));
        state.task(0).unwrap().reset();
        drop(task);
    }
}
