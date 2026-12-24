//! The links and monitors of a process, as `erts_debug:get_internal_state({link_list, Pid})` and
//! `({monitor_list, Pid})` report them: copied out under the main lock of the process after its
//! incoming signals were handled, then built as `erl_link` and `erl_monitor` tuples.
//!
//! Port of erts/emulator/beam/erl_bif_info.c (make_link_list, make_monitor_list,
//! do_make_one_mon_element and the `link_list` / `monitor_list` selectors), OTP-29.1.1.

use super::uint_words;
use crate::Process;
use arinsal_term::{HeapReservation, Term, TermBuilder, atoms};

/// Port of erts/emulator/beam/erl_bif_info.c:381-489 (`make_link_list`, `calc_lnk_size`,
/// `make_one_lnk_element`), OTP-29.1.1.
pub(super) fn internal_link_list_from(p: &mut crate::CP<'_>, links: &[(crate::Pid, bool)]) -> Term {
    let mut sz = 0usize;
    for &(pid, _) in links {
        if pid.to_term().is_some() {
            sz += 8 + uint_words(u64::from(pid.number()));
        }
    }
    if sz == 0 {
        return Term::NIL;
    }
    let tag = crate::atom_cache::put("erl_link");
    let process_atom = Term::atom(atoms::PROCESS);
    let linked = crate::atom_cache::put("linked");
    let unlinking_atom = crate::atom_cache::put("unlinking");
    let mut hp = HeapReservation::new(p.heap_mut(), sz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for &(pid, unlinking) in links.iter().rev() {
        let Some(pid_term) = pid.to_term() else {
            continue;
        };
        let id = builder.int_from_u64(u64::from(pid.number()));
        let state = if unlinking { unlinking_atom } else { linked };
        let tup = builder.tuple5(tag, process_atom, pid_term, state, id);
        res = builder.cons(tup, res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

/// The links and monitors of one process, copied out under its main lock.
pub(super) struct Relations {
    pub(super) links: Vec<(crate::Pid, bool)>,
    pub(super) monitors: Vec<(u64, crate::Pid, Term)>,
    pub(super) monitored_by: Vec<(u64, MonitorEntity, Term)>,
}

// Port of erts/emulator/beam/erl_bif_info.c (do_make_one_mon_element), OTP-29.1.1.
pub(super) enum MonitorEntity {
    Process(crate::Pid),
    Resource(arinsal_term::MagicBin),
}

impl Relations {
    fn of(process: &Process) -> Self {
        Self {
            links: process
                .links()
                .iter()
                .map(|node| {
                    (
                        crate::Pid::from_internal(node.other()),
                        node.unlinking() != 0,
                    )
                })
                .collect(),
            monitors: process
                .monitors()
                .iter()
                .filter_map(|monitor| {
                    let crate::proc_create::OriginMonitor::Process(_) = monitor.origin_state()?
                    else {
                        return None;
                    };
                    Some((
                        monitor.reference(),
                        crate::Pid::from_internal(monitor.other()),
                        monitor_extra(monitor.info()),
                    ))
                })
                .collect(),
            monitored_by: process
                .lt_monitors()
                .iter()
                .chain(
                    process
                        .monitors()
                        .iter()
                        .filter(|monitor| monitor.is_target()),
                )
                .filter_map(|monitor| {
                    let entity =
                        if monitor.kind() == crate::monitor_link::node_type::MONITOR_RESOURCE {
                            MonitorEntity::Resource(arinsal_nif::monitored_resource_ref(monitor)?)
                        } else {
                            MonitorEntity::Process(crate::Pid::from_internal(monitor.other()))
                        };
                    Some((monitor.reference(), entity, monitor_extra(monitor.info())))
                })
                .collect(),
        }
    }
}

/// The relations of another process after its incoming signals were handled by the caller.
///
/// Port of erts/emulator/beam/erl_bif_info.c:4626-4700 (`link_list`, `monitor_list`): erts takes
/// the target's main lock, fetches its signals and runs `erts_proc_sig_handle_incoming` on it
/// until all are handled or it is exiting, then reads the relations. A running target holds
/// the lock for its slice; erts_pid2proc waits for it.
pub(super) fn remote_relations(p: &mut crate::CP<'_>, pid: crate::Pid) -> Option<Relations> {
    let remote = crate::erts_pid2proc(
        Some(p.proc_ptr()),
        crate::ERTS_PROC_LOCK_MAIN,
        pid,
        crate::ERTS_PROC_LOCK_MAIN,
    )?;
    let mut main = crate::MainLock::from_held(remote.native_abi());
    let mut target = crate::CP::new(&remote, &mut main);
    // Handling pending signals may take the target into exit.
    let mut state = remote.proc_state().read_acqb();
    if !state.intersects(crate::psflg::EXITING) {
        crate::proc_create::raw::fetch_signals(&mut target);
        loop {
            let mut reds = crate::process::CONTEXT_REDS;
            let done = crate::proc_create::raw::handle_incoming(
                target.as_ptr(),
                &mut state,
                &mut reds,
                crate::process::CONTEXT_REDS,
                true,
            );
            if done || state.intersects(crate::psflg::EXITING) {
                break;
            }
        }
    }
    (!state.intersects(crate::psflg::EXITING)).then(|| Relations::of(target.process()))
}

/// Fetch and handle the current process's incoming signals before reading its link tree.
///
/// Port of erts/emulator/beam/erl_bif_info.c:4650-4668 (`link_list` and `monitor_list`),
/// OTP-29.1.1: the debug introspection path handles pending signals even for the caller itself.
pub(super) fn current_relations(p: &mut crate::CP<'_>) -> Option<Relations> {
    let mut state = p.heap().abi.state.read_acqb();
    if !state.intersects(crate::psflg::EXITING) {
        crate::proc_create::raw::fetch_signals(p);
        loop {
            let mut reds = crate::process::CONTEXT_REDS;
            let done = crate::proc_create::raw::handle_incoming(
                p.as_ptr(),
                &mut state,
                &mut reds,
                crate::process::CONTEXT_REDS,
                true,
            );
            if done || state.intersects(crate::psflg::EXITING) {
                break;
            }
        }
    }
    (!state.intersects(crate::psflg::EXITING)).then(|| Relations::of(p.process()))
}

/// Port of erts/emulator/beam/erl_bif_info.c:245-368 (`make_monitor_list`, `do_calc_mon_size`,
/// `do_make_one_mon_element`), OTP-29.1.1.
pub(super) fn internal_monitor_list_from(
    p: &mut crate::CP<'_>,
    origins: &[(u64, crate::Pid, Term)],
    targets: &[(u64, MonitorEntity, Term)],
) -> Term {
    // Pass 1 (do_calc_mon_size): 3 words for ordinary local ref + 9 words (TUPLE6 + CONS),
    // plus 3 words for resource magic ref.
    let mut sz = 0usize;
    for &(_, pid, _) in origins {
        if pid.to_term().is_some() {
            sz += 3 + 9;
        }
    }
    for (_, entity, _) in targets {
        match entity {
            MonitorEntity::Process(pid) => {
                if pid.to_term().is_some() {
                    sz += 3 + 9;
                }
            }
            MonitorEntity::Resource(_) => {
                sz += 3 + 3 + 9;
            }
        }
    }
    if sz == 0 {
        return Term::NIL;
    }

    // Pass 2 (make_monitor_list / do_make_one_mon_element): HAlloc once and cons tail-to-head.
    let tag = crate::atom_cache::put("erl_monitor");
    let process_atom = Term::atom(atoms::PROCESS);
    let resource_atom = crate::atom_cache::put("resource");
    let origin_atom = crate::atom_cache::put("origin");
    let target_atom = crate::atom_cache::put("target");
    let mut hp = HeapReservation::new(p.heap_mut(), sz);
    let mut builder = TermBuilder::new(&mut hp);
    let mut res = Term::NIL;
    for (id, entity, extra) in targets.iter().rev() {
        let (kind, term) = match entity {
            MonitorEntity::Process(pid) => {
                let Some(pid) = pid.to_term() else { continue };
                (process_atom, pid)
            }
            MonitorEntity::Resource(owner) => (resource_atom, builder.magic_ref(owner.clone())),
        };
        let reference = builder.local_ref(crate::unique::ordinary_ref_words(*id));
        let tup = builder.tuple(&[tag, kind, target_atom, reference, term, *extra]);
        res = builder.cons(tup, res);
    }
    for &(id, pid, extra) in origins.iter().rev() {
        let Some(pid) = pid.to_term() else {
            continue;
        };
        let reference = builder.local_ref(crate::unique::ordinary_ref_words(id));
        let tup = builder.tuple(&[tag, process_atom, origin_atom, reference, pid, extra]);
        res = builder.cons(tup, res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

fn monitor_extra(data: crate::proc_create::ProcessMonitorRef<'_>) -> Term {
    // Port of erts/emulator/beam/erl_bif_info.c:281-289 (do_make_one_mon_element), OTP-29.1.1.
    data.name().map_or(Term::NIL, crate::atom_cache::put)
}
