//! Process monitors held by NIF resources (`enif_monitor_process`).
//!
//! Port of erts/emulator/beam/erl_nif.c:3040-3200 (enif_monitor_process,
//! enif_demonitor_process, erts_fire_nif_monitor), OTP-29.1.1. The origin half of a monitor
//! lives in the resource (`ErtsResourceMonitors`); the target half, [`ResourceMonitor`], is
//! inserted into the monitored process's monitor tree by a monitor signal
//! (`ERTS_MON_TYPE_RESOURCE`) and fired by the process exit handling. A monitor does not own
//! the resource: when the last reference to the resource goes away its monitors are removed
//! (demonitor signals) before the destructor runs.
use crate::ErlNifEnv;
use crate::resources::{self, Resource};
use arinsal_term::raw::magic_bin::MagicMonitor;
use arinsal_term::{MagicBin, Term};
use std::ffi::{c_int, c_void};
use std::sync::Mutex;

/// Target half of a resource monitor (the `ERTS_MON_TYPE_RESOURCE` entry in the monitored
/// process's monitor tree).
pub struct ResourceMonitor {
    /// The resource binary; its monitor count keeps the payload alive, and the weak count
    /// keeps the header allocated.
    bin: MagicMonitor,
    id: u64,
}

/// `ErtsResourceMonitors`: the origin halves of the process monitors a resource holds.
// Port of erts/emulator/beam/global.h (ErtsResourceMonitors), OTP-29.1.1.
pub struct ResourceMonitors {
    /// `lock` with `root`, `refc` and the dying flag it protects.
    lock: Mutex<MonitorState>,
    pub(crate) user_data_size: usize,
}

/// The state behind `ErtsResourceMonitors.lock`.
#[derive(Default)]
struct MonitorState {
    /// `root`: target pid and monitor reference of each active monitor.
    root: Vec<(Term, u64)>,
    /// Target count with the dying flag in the high bit.
    refc: usize,
}

// Port of erts/emulator/beam/erl_nif.c (rmon_*), OTP-29.1.1.
impl MonitorState {
    const DYING: usize = 1 << (usize::BITS - 1);

    fn set_dying(&mut self) {
        self.refc |= Self::DYING;
    }

    fn is_dying(&self) -> bool {
        self.refc & Self::DYING != 0
    }

    fn count(&self) -> usize {
        self.refc & !Self::DYING
    }

    fn decrement(&mut self) -> usize {
        assert_ne!(self.count(), 0);
        self.refc -= 1;
        self.count()
    }

    fn remove(&mut self, id: u64) -> Option<Term> {
        let index = self.root.iter().position(|(_, held)| *held == id)?;
        Some(self.root.remove(index).0)
    }
}

impl ResourceMonitors {
    /// `erts_mtx_init` + `root = NULL`, `refc = 0` in `enif_alloc_resource`.
    pub(crate) fn new(user_data_size: usize) -> Self {
        Self {
            lock: Mutex::new(MonitorState::default()),
            user_data_size,
        }
    }

    /// Insert the origin half of a new monitor and take its monitor count, before the
    /// monitor signal is sent (`enif_monitor_process`).
    pub(crate) fn add(&self, target: Term, id: u64) {
        let mut state = self.lock.lock().unwrap();
        assert!(!state.is_dying());
        state.root.push((target, id));
        state.refc += 1;
    }

    /// Remove an active origin half for `enif_demonitor_process`.
    pub fn remove(&self, id: u64) -> Option<Term> {
        let mut state = self.lock.lock().unwrap();
        state.remove(id)
    }

    /// Detach the origin tree and snapshot the target count before sending any signals.
    // Port of erts/emulator/beam/erl_nif.c (run_resource_dtor), OTP-29.1.1.
    pub(crate) fn detach_for_destruction(&self) -> (Vec<(Term, u64)>, usize) {
        let mut state = self.lock.lock().unwrap();
        let root = if state.is_dying() {
            Vec::new()
        } else {
            state.set_dying();
            std::mem::take(&mut state.root)
        };
        (root, state.count())
    }
}

fn handle(id: u64) -> [u8; 32] {
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&id.to_ne_bytes());
    bytes
}

impl ResourceMonitor {
    /// The monitor reference.
    pub fn id(&self) -> u64 {
        self.id
    }

    fn monitors(&self) -> &ResourceMonitors {
        let resource = self
            .bin
            .downcast_ref::<Resource>()
            .expect("a resource monitor holds a resource binary");
        crate::raw::resource_monitors(resource).expect("a resource with monitors")
    }

    /// The monitoring resource as a magic reference, for `process_info(_, monitored_by)`.
    pub fn resource_ref(&self) -> Option<MagicBin> {
        let state = self.monitors().lock.lock().unwrap();
        if state.is_dying() {
            return None;
        }
        self.bin.retain_unless_dead()
    }

    /// Consume the exiting process's target half and run `down` if the resource is live.
    // Port of erts/emulator/beam/erl_nif.c (erts_fire_nif_monitor), OTP-29.1.1.
    pub fn fire(self, pid: Term) {
        let (counted, free_me) = {
            let mut state = self.monitors().lock.lock().unwrap();
            let remaining = state.decrement();
            let dying = state.is_dying();
            if !dying && state.remove(self.id).is_some() {
                (self.bin.retain_unless_dead(), false)
            } else {
                (None, dying && remaining == 0)
            }
        };
        if free_me {
            crate::raw::finish_dead_monitor(&self.bin);
        } else if let Some(counted) = counted {
            resources::call_down(&counted, pid, &handle(self.id));
        }
    }

    /// Consume a removed target half after processing its demonitor signal.
    // Port of erts/emulator/beam/erl_nif.c (erts_nif_demonitored), OTP-29.1.1.
    pub fn demonitored(self) {
        let free_me = {
            let mut state = self.monitors().lock.lock().unwrap();
            state.decrement() == 0 && state.is_dying()
        };
        if free_me {
            crate::raw::finish_dead_monitor(&self.bin);
        }
    }

    /// Undo an undelivered monitor while the sender holds a live binary count.
    // Port of erts/emulator/beam/erl_nif.c (enif_monitor_process), OTP-29.1.1.
    pub fn not_sent(self) {
        let mut state = self.monitors().lock.lock().unwrap();
        assert!(!state.is_dying());
        assert!(state.remove(self.id).is_some());
        state.decrement();
    }
}

/// Create the target half for a counted `enif_alloc_resource` binary.
pub fn resource_monitor(bin: &MagicBin, target: Term, id: u64) -> ResourceMonitor {
    ResourceMonitor {
        bin: crate::raw::monitor_ref(bin, target, id),
        id,
    }
}

/// Remove the origin half of a resource monitor before sending its demonitor signal.
pub fn remove_resource_monitor(bin: &MagicBin, id: u64) -> Option<Term> {
    crate::raw::resource_monitors(bin.downcast_ref::<Resource>()?)?.remove(id)
}

/// `enif_monitor_process`: 0 on success, 1 when the process is not alive, -1 when the
/// resource type has no `down` callback.
// Port of erts/emulator/beam/erl_nif.c (enif_monitor_process), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_monitor_process(
    _: *mut ErlNifEnv,
    obj: *mut c_void,
    pid: *const Term,
    monitor: *mut [u8; 32],
) -> c_int {
    let Some(target) = crate::raw::resource_monitor_pid(pid) else {
        return -1;
    };
    if target.as_pid().is_none() {
        return -1;
    }
    crate::raw::with_resource(obj, |bin| {
        let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
        if crate::raw::resource_monitors(resource).is_none() {
            return -1;
        }
        let id = arinsal_erts_process::unique::next_ref_id();
        let target_half = resource_monitor(bin, target, id);
        if let Err(target_half) = crate::raw::send_resource_monitor(target, target_half) {
            target_half.not_sent();
            return 1;
        }
        if !monitor.is_null() {
            // The NIF passes a writable monitor buffer when it is non-NULL.
            *crate::raw::deref_mut(monitor) = handle(id);
        }
        0
    })
    .unwrap_or(-1)
}

/// `enif_demonitor_process`: 0 when the monitor was removed, 1 when it was not found.
// Port of erts/emulator/beam/erl_nif.c (enif_demonitor_process), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn enif_demonitor_process(
    _: *mut ErlNifEnv,
    obj: *mut c_void,
    monitor: *const [u8; 32],
) -> c_int {
    let Some(bytes) = crate::raw::resource_monitor_id(monitor) else {
        return -1;
    };
    crate::raw::with_resource(obj, |bin| {
        let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
        let Some(rm) = crate::raw::resource_monitors(resource) else {
            return 1;
        };
        let id = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
        let Some(target) = rm.remove(id) else {
            return 1;
        };
        send_demonitor(target, id);
        0
    })
    .unwrap_or(1)
}

/// `erts_proc_sig_send_demonitor` for the target half `id` in process `target`.
pub(crate) fn send_demonitor(target: Term, id: u64) {
    crate::raw::send_resource_demonitor(target, id);
}
