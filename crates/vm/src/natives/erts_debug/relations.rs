//! The links and monitors of a process, a port or a connection, as
//! `erts_debug:get_internal_state({link_list, _})` and `({monitor_list, _})` report them:
//! `erl_link` and `erl_monitor` tuples in the order of the walk.
//!
//! Port of erts/emulator/beam/erl_bif_info.c (make_link_list, make_monitor_list and the
//! `link_list` / `monitor_list` selectors), OTP-29.1.1.

use super::uint_words;
use crate::Process;
use crate::atom_cache;
use crate::monitor_link::{LinkRef, node_type};
use crate::proc_create::ProcessMonitorRef;
use arinsal_term::{HeapReservation, Term, TermBuilder, atoms};

/// `NC_HEAP_SIZE(term)`, 0 for an immediate.
fn nc_heap_size(term: Term) -> usize {
    if term.is_immed() {
        0
    } else {
        arinsal_term::size_object(term)
    }
}

/// `is_immed(term) ? term : STORE_NC(&hp, ohp, term)`.
fn store_nc(hp: &mut HeapReservation<'_, arinsal_term::ProcessHeap>, term: Term) -> Term {
    match nc_heap_size(term) {
        0 => term,
        size => arinsal_term::copy_struct(term, hp, size),
    }
}

/// The fields of one `erl_link`. `pid` stays in the link, whose lock is held until the list is built.
struct LnkElement {
    kind: Term,
    pid: Term,
    state: Term,
    id: u64,
}

// Port of erts/emulator/beam/erl_bif_info.c (make_one_lnk_element), OTP-29.1.1.
fn lnk_element(lnk: LinkRef<'_>) -> LnkElement {
    LnkElement {
        kind: match lnk.kind() {
            node_type::LINK_PROC => Term::atom(atoms::PROCESS),
            node_type::LINK_PORT => Term::atom(atoms::PORT),
            node_type::LINK_DIST_PROC => atom_cache::put("dist_process"),
            node_type::LINK_DIST_PORT => atom_cache::put("dist_port"),
            kind => unreachable!("unknown link type {kind}"),
        },
        pid: lnk.other(),
        state: atom_cache::put(if lnk.unlinking() != 0 {
            "unlinking"
        } else {
            "linked"
        }),
        id: lnk.address() as u64,
    }
}

// Port of erts/emulator/beam/erl_bif_info.c (make_link_list, calc_lnk_size), OTP-29.1.1.
fn make_link_list(p: &mut crate::CP<'_>, links: &[LnkElement]) -> Term {
    let sz = links
        .iter()
        .map(|lnk| uint_words(lnk.id) + nc_heap_size(lnk.pid) + 8)
        .sum();
    if sz == 0 {
        return Term::NIL;
    }
    let tag = atom_cache::put("erl_link");
    let mut hp = HeapReservation::new(p.heap_mut(), sz);
    let mut res = Term::NIL;
    for lnk in links {
        let id = TermBuilder::new(&mut hp).int_from_u64(lnk.id);
        let pid = store_nc(&mut hp, lnk.pid);
        let mut builder = TermBuilder::new(&mut hp);
        let tup = builder.tuple5(tag, lnk.kind, pid, lnk.state, id);
        res = builder.cons(tup, res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

/// The fields of one `erl_monitor`, read under the lock that is held until the list is built.
struct MonElement {
    kind: Term,
    dir: Term,
    reference: Term,
    entity: MonEntity,
    extra: Term,
}

enum MonEntity {
    Item(Term),
    Resource(arinsal_term::MagicBin),
}

/// `None` for an alias, which is not a monitor: `do_make_one_mon_element` aborts the emulator on
/// it ("Unknown monitor type").
// Port of erts/emulator/beam/erl_bif_info.c (do_make_one_mon_element), OTP-29.1.1.
fn mon_element(mon: ProcessMonitorRef<'_>) -> Option<MonElement> {
    let kind = mon.kind();
    let entity = if kind == node_type::MONITOR_RESOURCE && mon.is_target() {
        MonEntity::Resource(arinsal_nif::monitored_resource_ref(mon)?)
    } else {
        MonEntity::Item(mon.other())
    };
    let extra = match mon.port_name() {
        Some(name) => Term::atom(name),
        None if mon.is_target() => Term::NIL,
        None if kind == node_type::MONITOR_NODE => {
            Term::make_small(mon.node_monitor_count() as i64)
        }
        None if kind == node_type::MONITOR_NODES => {
            Term::make_small(mon.nodes_monitor_count() as i64)
        }
        None => Term::NIL,
    };
    Some(MonElement {
        kind: match kind {
            node_type::MONITOR_PROC => Term::atom(atoms::PROCESS),
            node_type::MONITOR_PORT => Term::atom(atoms::PORT),
            node_type::MONITOR_TIME_OFFSET => Term::atom(atoms::TIME_OFFSET),
            node_type::MONITOR_DIST_PROC => atom_cache::put("dist_process"),
            node_type::MONITOR_DIST_PORT => atom_cache::put("dist_port"),
            node_type::MONITOR_RESOURCE => atom_cache::put("resource"),
            node_type::MONITOR_NODE => atom_cache::put("node"),
            node_type::MONITOR_NODES => atom_cache::put("nodes"),
            node_type::MONITOR_SUSPEND => atom_cache::put("suspend"),
            _ => return None,
        },
        dir: atom_cache::put(if mon.is_target() { "target" } else { "origin" }),
        reference: mon.reference_term(),
        entity,
        extra,
    })
}

// Port of erts/emulator/beam/erl_bif_info.c (make_monitor_list, do_calc_mon_size), OTP-29.1.1.
fn make_monitor_list(p: &mut crate::CP<'_>, monitors: Vec<MonElement>) -> Term {
    const MAGIC_REF_WORDS: usize = 3;
    let sz = monitors
        .iter()
        .map(|mon| {
            let entity = match &mon.entity {
                MonEntity::Item(item) => nc_heap_size(*item),
                MonEntity::Resource(_) => MAGIC_REF_WORDS,
            };
            nc_heap_size(mon.reference) + entity + 9
        })
        .sum();
    if sz == 0 {
        return Term::NIL;
    }
    let tag = atom_cache::put("erl_monitor");
    let mut hp = HeapReservation::new(p.heap_mut(), sz);
    let mut res = Term::NIL;
    for mon in monitors {
        let reference = store_nc(&mut hp, mon.reference);
        let entity = match mon.entity {
            MonEntity::Item(item) => store_nc(&mut hp, item),
            MonEntity::Resource(owner) => TermBuilder::new(&mut hp).magic_ref(owner),
        };
        let mut builder = TermBuilder::new(&mut hp);
        let tup = builder.tuple(&[tag, mon.kind, mon.dir, reference, entity, mon.extra]);
        res = builder.cons(tup, res);
    }
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

/// Fetch and handle the signals of `p`; false when it is exiting.
fn handle_signals(p: &mut crate::CP<'_>) -> bool {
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
    !state.intersects(crate::psflg::EXITING)
}

/// `collect` on the process `pid` once its signals are handled, then `make` on the heap of the
/// caller. The main lock of `pid` is held until `make` returns: what was collected points into
/// its monitors and links. A running process holds the lock for its slice; erts_pid2proc waits.
// Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1, {link_list, Pid}
// and {monitor_list, Pid}), OTP-29.1.1.
fn of_process<T>(
    p: &mut crate::CP<'_>,
    pid: crate::Pid,
    collect: impl FnOnce(&Process) -> T,
    make: impl FnOnce(&mut crate::CP<'_>, T) -> Term,
) -> Term {
    if Some(pid) == p.process().self_pid() {
        if !handle_signals(p) {
            return p.erts_bif_exited();
        }
        let elements = collect(p.process());
        return make(p, elements);
    }
    let Some(remote) = crate::erts_pid2proc(
        Some(p.proc_ptr()),
        crate::ERTS_PROC_LOCK_MAIN,
        pid,
        crate::ERTS_PROC_LOCK_MAIN,
    ) else {
        return Term::atom(atoms::UNDEFINED);
    };
    let mut main = crate::MainLock::from_held(remote.native_abi());
    let mut target = crate::CP::new(&remote, &mut main);
    if !handle_signals(&mut target) {
        return Term::atom(atoms::UNDEFINED);
    }
    make(p, collect(target.process()))
}

/// `{link_list, Pid | Port | Node}`; `None` is badarg.
// Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1, "link_list"),
// OTP-29.1.1.
pub(super) fn link_list(p: &mut crate::CP<'_>, of: Term) -> Option<Term> {
    if let Some(pid) = crate::Pid::from_term(of) {
        let collect = |process: &Process| process.links().iter().map(lnk_element).collect();
        return Some(of_process(p, pid, collect, |p, links: Vec<_>| {
            make_link_list(p, &links)
        }));
    }
    let undefined = Term::atom(atoms::UNDEFINED);
    if of.is_port() {
        let list =
            crate::port::port_tab_id2port_sflgs(of, crate::drv::SFLGS_INVALID_LOOKUP, |prt| {
                prt.links().with(prt, |links| {
                    make_link_list(p, &links.iter().map(lnk_element).collect::<Vec<_>>())
                })
            });
        return Some(list.unwrap_or(undefined));
    }
    let Some(dep) = crate::node_tables::find_dist_entry(crate::dist::is_node_name_atom(of)?) else {
        return Some(undefined);
    };
    let entry = dep.rlock();
    let Some(mld) = entry.mld.as_deref().and_then(|mld| mld.locked()) else {
        return Some(Term::NIL);
    };
    let mut links = Vec::new();
    mld.links_foreach(|lnk| links.push(lnk_element(lnk)));
    Some(make_link_list(p, &links))
}

/// `{monitor_list, Pid | Node}`; `None` is badarg.
// Port of erts/emulator/beam/erl_bif_info.c (erts_debug_get_internal_state_1, "monitor_list"),
// OTP-29.1.1.
pub(super) fn monitor_list(p: &mut crate::CP<'_>, of: Term) -> Option<Term> {
    if let Some(pid) = crate::Pid::from_term(of) {
        let collect = |process: &Process| {
            let tree = process.monitors().iter();
            tree.chain(process.lt_monitors().iter())
                .filter_map(mon_element)
                .collect()
        };
        return Some(of_process(p, pid, collect, make_monitor_list));
    }
    let Some(dep) = crate::node_tables::find_dist_entry(crate::dist::is_node_name_atom(of)?) else {
        return Some(Term::atom(atoms::UNDEFINED));
    };
    let entry = dep.rlock();
    let Some(mld) = entry.mld.as_deref().and_then(|mld| mld.locked()) else {
        return Some(Term::NIL);
    };
    let mut monitors = Vec::new();
    mld.monitors_foreach(|mon| monitors.extend(mon_element(mon)));
    Some(make_monitor_list(p, monitors))
}
