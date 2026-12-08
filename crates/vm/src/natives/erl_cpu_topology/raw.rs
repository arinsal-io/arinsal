//! Port of erts/emulator/beam/erl_cpu_topology.c, OTP-29.1.1.

use super::{CpuTopologyData, EarlyTopologyCounts};
use arinsal_alloc::ethread::{ErtsRwMtx, EthrRwMutexReadGuard, EthrRwMutexWriteGuard};
use std::cell::UnsafeCell;
use std::ops::{Deref, DerefMut};
use std::pin::Pin;
use std::sync::OnceLock;

static CPUINFO_RWMTX: OnceLock<ErtsRwMtx> = OnceLock::new();
static CPU_TOPOLOGY: OnceLock<TopologyData> = OnceLock::new();

/// The erl_cpu_topology.c statics: the counts `erts_early_init_cpu_topology` sets once and
/// never changes, and the data `cpuinfo_rwmtx` protects.
struct TopologyData(EarlyTopologyCounts, UnsafeCell<CpuTopologyData>);

// SAFETY: the data is published once at startup, and all later access holds CPUINFO_RWMTX.
unsafe impl Sync for TopologyData {}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_early_init_cpu_topology), OTP-29.1.1.
pub(super) fn init_topology_data(counts: EarlyTopologyCounts, data: CpuTopologyData) {
    assert!(
        CPU_TOPOLOGY
            .set(TopologyData(counts, UnsafeCell::new(data)))
            .is_ok()
    );
}

/// `max_main_threads`, `reader_groups`, `decentralized_counter_groups`.
pub(crate) fn topology_counts() -> EarlyTopologyCounts {
    CPU_TOPOLOGY
        .get()
        .expect("erts_early_init_cpu_topology has run")
        .0
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_init_cpu_topology), OTP-29.1.1.
pub(super) fn init_cpuinfo_rwmtx() {
    assert!(CPUINFO_RWMTX.set(ErtsRwMtx::new()).is_ok());
}

fn cpuinfo_rwmtx() -> Pin<&'static ErtsRwMtx> {
    let lock = CPUINFO_RWMTX.get().expect("erts_init_cpu_topology has run");
    // SAFETY: the initialized lock lives at the same address for the emulator lifetime.
    unsafe { Pin::new_unchecked(lock) }
}

pub(crate) struct TopologyReadGuard(EthrRwMutexReadGuard<'static>);

impl Deref for TopologyReadGuard {
    type Target = CpuTopologyData;

    fn deref(&self) -> &Self::Target {
        let Self(_held) = self;
        let data = CPU_TOPOLOGY
            .get()
            .expect("erts_early_init_cpu_topology has run");
        // SAFETY: a writer cannot access the data while this read guard is live.
        unsafe { &*data.1.get() }
    }
}

pub(crate) struct TopologyWriteGuard(EthrRwMutexWriteGuard<'static>);

impl Deref for TopologyWriteGuard {
    type Target = CpuTopologyData;

    fn deref(&self) -> &Self::Target {
        let Self(_held) = self;
        let data = CPU_TOPOLOGY
            .get()
            .expect("erts_early_init_cpu_topology has run");
        // SAFETY: this write guard excludes other readers and writers.
        unsafe { &*data.1.get() }
    }
}

impl DerefMut for TopologyWriteGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        let Self(_held) = self;
        let data = CPU_TOPOLOGY
            .get()
            .expect("erts_early_init_cpu_topology has run");
        // SAFETY: the exclusive guard borrow excludes any other references to the data.
        unsafe { &mut *data.1.get() }
    }
}

pub(crate) fn read_topology() -> TopologyReadGuard {
    TopologyReadGuard(cpuinfo_rwmtx().read())
}

pub(crate) fn write_topology() -> TopologyWriteGuard {
    TopologyWriteGuard(cpuinfo_rwmtx().write())
}
