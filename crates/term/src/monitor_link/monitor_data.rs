//! The monitor allocation shared by both halves of a monitor: `ErtsMonitorData` and its
//! heap, tagged, extended and suspend variants.
//!
//! Port of erts/emulator/beam/erl_monitor_link.h (`ErtsMonitorData*`), OTP-29.1.1.

use super::{MonLnkDistPtr, MonLnkNode, NodePtr, OriginMonitor};
use arinsal_term::Term;
use std::cell::UnsafeCell;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ptr::NonNull;
use std::sync::atomic::AtomicU32;

/// The ordinary or pid reference thing copied into `ErtsMonitorDataHeap.ref_heap`
/// (`ErtsORefThing` / `ErtsPRefThing`): a pid reference carries its creator in `num[3..5]`.
// Port of erts/emulator/beam/erl_term.h (ERTS_REF_THING_HEADER, ERTS_PID_REF_THING_HEADER,
// ERTS_ORDINARY_REF_MARKER, write_pid_ref_thing), OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct InlineReference {
    pub(super) header: u64,
    pub(super) marker: u32,
    pub(super) numbers: [u32; 3],
    /// `num[3]`, `num[4]` of a pid reference: the low and high halves of the creator pid.
    pub(super) pid: [u32; 2],
}

/// The common prefix of the monitor allocation, `ErtsMonitorData`.
// Port of erts/emulator/beam/erl_monitor_link.h (ErtsMonitorData), OTP-29.1.1.
#[repr(C)]
pub struct MonitorData<I: MonitorDataPart, O: MonitorDataPart, S = ()> {
    pub(super) origin: UnsafeCell<MonLnkNode>,
    pub(super) u: MonitorTarget,
    pub(super) reference: Term,
    pub(super) reference_count: AtomicU32,
    _types: PhantomData<MonitorTypes<I, O, S>>,
}

type MonitorTypes<I, O, S> = fn() -> (I, O, S);

#[repr(C)]
pub(super) union MonitorTarget {
    target: ManuallyDrop<UnsafeCell<MonLnkNode>>,
    ref_heap: InlineReference,
}

// Port of erts/emulator/beam/erl_monitor_link.h (ErtsMonitorDataHeap), OTP-29.1.1.
#[repr(C)]
pub struct MonitorDataHeap<I: MonitorDataPart, O: MonitorDataPart, S> {
    md: MonitorData<I, O, S>,
    pub(super) ref_heap: InlineReference,
}

// Port of erts/emulator/beam/erl_monitor_link.h (ErtsMonitorDataTagHeap), OTP-29.1.1.
#[repr(C)]
pub struct MonitorDataTagged<I: MonitorDataPart, O: MonitorDataPart, S> {
    md: MonitorData<I, O, S>,
    pub(super) tag: arinsal_term::message::HeapFragmentTerm,
    pub(super) ref_heap: InlineReference,
}

// Port of erts/emulator/beam/erl_monitor_link.h (ErtsMonitorDataExtended), OTP-29.1.1.
#[repr(C)]
pub struct MonitorDataExtended<I: MonitorDataPart, O: MonitorDataPart, S> {
    md: MonitorData<I, O, S>,
    pub(super) u: MonitorExtendedData,
    pub(super) uptr: UnsafeCell<MonitorExtendedPointer>,
    pub(super) dist: Option<MonLnkDistPtr>,
    pub(super) heap: [std::mem::MaybeUninit<u64>; 0],
}

#[repr(C)]
pub(super) union MonitorExtendedPointer {
    pub(super) off_heap: usize,
    pub(super) node_monitors: Option<NodePtr>,
}

#[repr(C)]
pub(super) union MonitorExtendedData {
    pub(super) name: ManuallyDrop<arinsal_term::message::HeapFragmentTerm>,
    pub(super) refc: ManuallyDrop<std::cell::Cell<usize>>,
}

// Port of erts/emulator/beam/erl_monitor_link.h (ErtsMonitorSuspend), OTP-29.1.1.
#[repr(C)]
pub struct MonitorSuspend<I: MonitorDataPart, O: MonitorDataPart, S> {
    pub(super) md: MonitorData<I, O, S>,
    pub(super) next: UnsafeCell<Option<NonNull<Self>>>,
    pub(super) state: std::sync::atomic::AtomicUsize,
}

const _: () = {
    type I = MonitorInfo;
    type O = OriginMonitor;
    assert!(std::mem::size_of::<MonitorData<I, O>>() == 112);
    assert!(std::mem::size_of::<MonitorDataHeap<I, O, ()>>() == arinsal_alloc::typed::MONITOR_SIZE);
    assert!(std::mem::size_of::<MonitorDataTagged<I, O, ()>>() == 152);
    assert!(std::mem::offset_of!(MonitorDataExtended<I, O, ()>, heap) == 136);
    assert!(std::mem::size_of::<MonitorSuspend<I, O, ()>>() == 128);
};

/// Types used by owners of an ERTS monitor half.
pub trait MonitorDataPart {}

impl<T: Copy> MonitorDataPart for T {}
/// The shared-data type of process monitors (`ErtsMonitorData` as processes, ports and
/// connections hold it); `erts_monitor_create` takes its fields as arguments.
#[derive(Debug, Default)]
pub struct MonitorInfo;

impl crate::monitor_link::MonitorDataPart for MonitorInfo {}
