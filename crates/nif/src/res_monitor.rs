//! Port of erts/emulator/beam/erl_nif.c (NIF resource process monitors), OTP-29.1.1.

use crate::ErlNifEnv;
use crate::raw::{deref, deref_mut};
use crate::resources::{self, Resource};
use arinsal_alloc::ethread::ErtsMtx;
use arinsal_drv::io::{ErlDrvMonitor, erts_driver_monitor_to_ref, erts_ref_to_driver_monitor};
use arinsal_term::monitor_link::{MonLnkTree, Monitor, MonitorInfo, MonitorRef, OriginMonitor};
use arinsal_term::raw::{ERTS_REF_THING_SIZE, erts_make_ref_in_buffer};
use arinsal_term::{MagicBin, Term, atoms};
use std::cell::UnsafeCell;
use std::ffi::{c_int, c_void};
use std::mem::MaybeUninit;

/// Opaque C monitor storage shared with the driver API.
// Port of erts/emulator/beam/erl_nif.h (ErlNifMonitor), OTP-29.1.1.
pub type ErlNifMonitor = ErlDrvMonitor;

/// Either of the two halves in the shared `ERTS_MON_TYPE_RESOURCE` allocation.
pub type ResourceMonitor = Monitor<MonitorInfo, OriginMonitor>;

/// `ErtsResourceMonitors`, inline after the resource's user data.
// Port of erts/emulator/beam/global.h (ErtsResourceMonitors), OTP-29.1.1.
pub(crate) struct ResourceMonitors {
    /// `lock`: protects `root` and `refc`.
    lock: ErtsMtx,
    state: UnsafeCell<MonitorState>,
    pub(crate) user_data_size: usize,
}

#[derive(Default)]
struct MonitorState {
    root: MonLnkTree<ResourceMonitor>,
    refc: usize,
}

// Port of erts/emulator/beam/erl_nif.c (rmon_*), OTP-29.1.1.
impl MonitorState {
    const DYING: usize = 1 << (usize::BITS - 1);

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
}

impl ResourceMonitors {
    pub(crate) fn new(user_data_size: usize) -> Self {
        Self {
            lock: ErtsMtx::new(),
            state: UnsafeCell::new(MonitorState::default()),
            user_data_size,
        }
    }

    /// Run `visit` between `erts_mtx_lock(&rm->lock)` and `erts_mtx_unlock(&rm->lock)`.
    fn locked<R>(&self, visit: impl FnOnce(&mut MonitorState) -> R) -> R {
        crate::raw::with_locked_monitors(&self.lock, &self.state, visit)
    }

    // Port of erts/emulator/beam/erl_nif.c (run_resource_dtor), OTP-29.1.1.
    pub(crate) fn detach_for_destruction(&self) -> (MonLnkTree<ResourceMonitor>, usize) {
        self.locked(|state| {
            let root = if state.is_dying() {
                MonLnkTree::default()
            } else {
                state.refc |= MonitorState::DYING;
                std::mem::take(&mut state.root)
            };
            (root, state.count())
        })
    }
}

fn monitors(resource: &Resource) -> &ResourceMonitors {
    crate::raw::resource_monitors(resource).expect("a resource with monitors")
}

/// Build the resource magic reference for the target of an installed resource monitor.
// Port of erts/emulator/beam/erl_nif.c (erts_bld_resource_ref), OTP-29.1.1.
pub fn monitored_resource_ref(
    target: MonitorRef<'_, MonitorInfo, OriginMonitor>,
) -> Option<MagicBin> {
    let bin = crate::raw::resource_monitor_binary(target.resource());
    bin.retain_unless_dead()
}

/// Complete a target's DOWN, removing the active origin before invoking `fn.down`.
// Port of erts/emulator/beam/erl_nif.c (erts_fire_nif_monitor), OTP-29.1.1.
pub fn erts_fire_nif_monitor(target: ResourceMonitor) {
    let bin = crate::raw::resource_monitor_binary(target.view().resource());
    let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
    let (active, free_me) = monitors(resource).locked(|state| {
        let remaining = state.decrement();
        if !state.is_dying() && target.down_origin().is_some() {
            let origin = state.root.remove_down_origin(&target);
            let counted = bin.retain_unless_dead();
            (Some((origin, counted)), false)
        } else {
            (None, state.is_dying() && remaining == 0)
        }
    });
    if let Some((origin, counted)) = active {
        if let Some(counted) = counted {
            let mut monitor = ErlNifMonitor::uninit();
            erts_ref_to_driver_monitor(origin.view().reference_term(), &mut monitor);
            resources::call_down(&counted, origin.view().other(), &mut monitor);
        }
        ResourceMonitor::release_both(origin, target);
    } else if free_me {
        crate::raw::finish_dead_monitor(&bin);
    }
}

/// Acknowledge a target removed by its origin's demonitor signal and release the pair.
// Port of erts/emulator/beam/erl_nif.c (erts_nif_demonitored), OTP-29.1.1.
pub fn erts_nif_demonitored(origin: ResourceMonitor, target: ResourceMonitor) {
    let bin = crate::raw::resource_monitor_binary(target.view().resource());
    let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
    let free_me = monitors(resource).locked(|state| state.decrement() == 0 && state.is_dying());
    if free_me {
        crate::raw::finish_dead_monitor(&bin);
    }
    ResourceMonitor::release_both(origin, target);
}

/// Destroy an undelivered pair while its allocating caller owns a binary reference.
// Port of erts/emulator/beam/erl_nif.c (enif_monitor_process failure), OTP-29.1.1.
fn resource_monitor_not_sent(target: ResourceMonitor) {
    let bin = crate::raw::resource_monitor_binary(target.view().resource());
    let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
    let origin = monitors(resource).locked(|state| {
        debug_assert!(!state.is_dying());
        let origin = state.root.remove_down_origin(&target);
        state.decrement();
        origin
    });
    ResourceMonitor::release_both(origin, target);
}

/// Allocate the monitor pair, link its origin into the resource, and return its target to send.
// Port of erts/emulator/beam/erl_nif.c (enif_monitor_process), OTP-29.1.1.
pub fn resource_monitor(bin: &MagicBin, target: Term, reference: Term) -> ResourceMonitor {
    let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
    let (origin, target) = crate::raw::create_resource_monitor(bin, reference, target);
    monitors(resource).locked(|state| {
        debug_assert!(!state.is_dying());
        state.root.insert(origin);
        state.refc += 1;
    });
    target
}

/// `enif_monitor_process`: 0 on success, 1 when the process is gone, -1 without `down`.
// Port of erts/emulator/beam/erl_nif.c (enif_monitor_process), OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_monitor_process(
    _: *mut ErlNifEnv,
    obj: *mut c_void,
    pid: *const Term,
    monitor: *mut ErlNifMonitor,
) -> c_int {
    crate::raw::with_resource(obj, |bin| {
        let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
        if crate::raw::resource_monitors(resource).is_none() {
            return -1;
        }
        let target = *deref(pid);
        if target == Term::atom(atoms::UNDEFINED) {
            return 1;
        }
        let mut buffer = [MaybeUninit::uninit(); ERTS_REF_THING_SIZE];
        let reference = erts_make_ref_in_buffer(&mut buffer);
        let target_half = resource_monitor(bin, target, reference);
        if let Err(target_half) = crate::raw::send_resource_monitor(target, target_half) {
            resource_monitor_not_sent(target_half);
            return 1;
        }
        if !monitor.is_null() {
            erts_ref_to_driver_monitor(reference, deref_mut(monitor));
        }
        0
    })
    .expect("a resource with a live C reference")
}

/// `enif_demonitor_process`: 0 when the monitor was removed, 1 when it was not found.
// Port of erts/emulator/beam/erl_nif.c (enif_demonitor_process), OTP-29.1.1.
#[inline(never)]
pub extern "C" fn enif_demonitor_process(
    _: *mut ErlNifEnv,
    obj: *mut c_void,
    monitor: *const ErlNifMonitor,
) -> c_int {
    crate::raw::with_resource(obj, |bin| {
        let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
        let mut buffer = [MaybeUninit::uninit(); ERTS_REF_THING_SIZE];
        let reference = erts_driver_monitor_to_ref(&mut buffer, deref(monitor));
        let origin = monitors(resource).locked(|state| {
            debug_assert!(!state.is_dying());
            state.root.remove(reference)
        });
        let Some(origin) = origin else {
            return 1;
        };
        crate::raw::send_resource_demonitor(origin);
        0
    })
    .expect("a resource with a live C reference")
}

/// The exported C symbols of this file's `enif_*` functions, which dynamically loaded NIF
/// libraries resolve by name. Static NIFs call the Rust items above directly.
// Port of erts/emulator/beam/erl_nif.h (the `enif_*` API of a NIF library), OTP-29.1.1.
mod dyn_export {
    use super::*;
    #[unsafe(no_mangle)]
    extern "C" fn enif_monitor_process(
        a0: *mut ErlNifEnv,
        a1: *mut c_void,
        a2: *const Term,
        a3: *mut ErlNifMonitor,
    ) -> c_int {
        super::enif_monitor_process(a0, a1, a2, a3)
    }
    #[unsafe(no_mangle)]
    extern "C" fn enif_demonitor_process(
        a0: *mut ErlNifEnv,
        a1: *mut c_void,
        a2: *const ErlNifMonitor,
    ) -> c_int {
        super::enif_demonitor_process(a0, a1, a2)
    }
}

/// `rsrc->type->module` and `rsrc->type->name` of the resource a target half monitors
/// (`mon->other.ptr`), as `print_process_info` prints them.
// Port of erts/emulator/beam/break.c (doit_print_monitor: ERTS_MON_TYPE_RESOURCE), OTP-29.1.1.
pub fn monitored_resource_type(target: MonitorRef<'_, MonitorInfo, OriginMonitor>) -> (Term, Term) {
    let bin = crate::raw::resource_monitor_binary(target.resource());
    let resource = bin.downcast_ref::<Resource>().expect("a resource binary");
    (resource.kind_module(), resource.kind_name())
}
