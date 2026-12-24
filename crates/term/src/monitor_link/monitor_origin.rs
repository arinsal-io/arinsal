//! The origin-side state of a monitor: the kinds of origin entries and the external watcher of
//! a distributed monitor.
//!
//! Port of erts/emulator/beam/erl_monitor_link.c (monitor origin entries), OTP-29.1.1.

use super::MonLnkDistPtr;
use arinsal_term::Term;

/// The external watcher of an `ERTS_MON_TYPE_DIST_PROC` monitor of a local process, as
/// `ErtsMonitorDataExtended` keeps it: the watcher pid (`md.u.target.other.item`), the
/// reference as the remote node made it (`md.ref`, copied into the monitor's `heap`), and the
/// connection the origin half was inserted in (`dist`).
#[derive(Debug)]
pub struct DistOrigin {
    pub watcher: Term,
    pub reference: Term,
    pub dist: MonLnkDistPtr,
}

impl DistOrigin {
    pub fn new(watcher: Term, reference: Term, dist: MonLnkDistPtr) -> Self {
        Self {
            watcher,
            reference,
            dist,
        }
    }

    /// `md.ref`.
    pub fn reference(&self) -> Term {
        self.reference
    }
}

/// An origin-side entry in the per-process monitor tree.
// Port of erts/emulator/beam/erl_monitor_link.c (monitor tree origin entries), OTP-29.1.1.
#[derive(Clone, Debug)]
pub enum OriginMonitor {
    Process(OriginHalf),
    Distributed,
    /// `ERTS_MON_TYPE_PORT`: the port id (none when `name` is not registered) and the
    /// registered name the monitor was created with.
    Port {
        port_id: Option<Term>,
        name: Option<arinsal_term::Atom>,
    },
    /// `ERTS_MON_TYPE_DIST_PORT`: an external port of an old incarnation of this node.
    DistPort {
        object: Term,
    },
    Alias,
    /// `ERTS_MON_TYPE_RESOURCE`: its origin belongs to the resource monitor tree.
    Resource,
    /// `ERTS_MON_TYPE_TIME_OFFSET`: monitors `clock_service` for time offset changes.
    TimeOffset,
    /// `ERTS_MON_TYPE_PORT` with a port as the origin (`driver_monitor_process`): the process
    /// holds the target half.
    PortOrigin,
}

impl crate::monitor_link::MonitorDataPart for OriginMonitor {}

/// Origin state of a local process monitor; the target is the half's `other` and the shared
/// data is its [`MonitorInfo`].
#[derive(Clone, Debug)]
pub struct OriginHalf;
