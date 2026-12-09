// Port of erts/emulator/beam/erl_node_tables.c (erts_get_node_and_dist_references,
// setup_reference_table, the insert_* walkers, reference_table_term), OTP-29.1.1.

//! `erts_debug:get_internal_state(node_and_dist_references)`: who holds each node table entry.

use std::collections::{HashMap, HashSet};

use arinsal_term::{Atom, HeapReservation, Term, TermBuilder, atoms, term_sequence};

use super::DeList;

/// `{ReferrerType, ID}` of a referrer.
enum Referrer {
    Process(Term),
    Port(Term),
    /// A BIF timer set to a registered name: `{process, Name}`.
    ProcessName(Atom),
    Dist(Atom),
    /// A table, by name when it is named, else by its tid.
    Ets(Result<Atom, crate::db::Tid>),
    System,
}

impl Referrer {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Process(a), Self::Process(b)) | (Self::Port(a), Self::Port(b)) => a == b,
            (Self::ProcessName(a), Self::ProcessName(b)) | (Self::Dist(a), Self::Dist(b)) => a == b,
            (Self::Ets(Ok(a)), Self::Ets(Ok(b))) => a == b,
            (Self::Ets(Err(a)), Self::Ets(Err(b))) => a.address() == b.address(),
            (Self::System, Self::System) => true,
            _ => false,
        }
    }

    fn duplicate(&self) -> Self {
        match self {
            Self::Process(id) => Self::Process(*id),
            Self::Port(id) => Self::Port(*id),
            Self::ProcessName(name) => Self::ProcessName(*name),
            Self::Dist(name) => Self::Dist(*name),
            Self::Ets(id) => Self::Ets(id.clone()),
            Self::System => Self::System,
        }
    }
}

/// The reference types, in the order `reference_table_term` conses them.
#[derive(Clone, Copy)]
enum RefType {
    Link,
    Monitor,
    Ets,
    Timer,
    System,
}

const REF_TYPES: [(RefType, &str); 5] = [
    (RefType::Link, "link"),
    (RefType::Monitor, "monitor"),
    (RefType::Ets, "ets"),
    (RefType::Timer, "timer"),
    (RefType::System, "system"),
];

/// `NodeReferrer`.
struct NodeReferrer {
    id: Referrer,
    counts: [u64; REF_TYPES.len()],
}

/// `ReferredNode`.
struct ReferredNode {
    sysname: Atom,
    creation: u32,
    referrers: Vec<NodeReferrer>,
}

/// `referred_nodes` and the monitor and link data already counted
/// (`ERTS_ML_FLG_DBG_VISITED`).
struct ReferenceTable {
    nodes: Vec<ReferredNode>,
    visited: HashSet<usize>,
}

impl ReferenceTable {
    // erl_node_tables.c (insert_node, insert_node_referrer).
    fn insert_node(&mut self, node: (Atom, u32), kind: RefType, id: &Referrer, count: u64) {
        let referred = self
            .nodes
            .iter_mut()
            .find(|referred| (referred.sysname, referred.creation) == node)
            .expect("Reference to non-existing node table entry found!");
        let index = referred
            .referrers
            .iter()
            .position(|referrer| referrer.id.same(id))
            .unwrap_or_else(|| {
                referred.referrers.push(NodeReferrer {
                    id: id.duplicate(),
                    counts: [0; REF_TYPES.len()],
                });
                referred.referrers.len() - 1
            });
        referred.referrers[index].counts[kind as usize] += count;
    }

    /// `insert_offheap` of the external things of one term.
    fn insert_term(&mut self, term: Term, kind: RefType, id: &Referrer) {
        for node in external_identities(term) {
            self.insert_node(node, kind, id, 1);
        }
    }

    // erl_node_tables.c (insert_monitor, insert_monitor_data).
    fn insert_monitor(
        &mut self,
        monitor: crate::proc_create::ProcessMonitorRef<'_>,
        id: &Referrer,
    ) {
        if !self.visited.insert(monitor.data_addr()) {
            return;
        }
        for term in monitor.offheap_terms() {
            self.insert_term(term, RefType::Monitor, id);
        }
    }

    // erl_node_tables.c (insert_link, insert_link_data).
    fn insert_link(&mut self, link: crate::monitor_link::LinkRef<'_>, id: &Referrer) {
        let Some(data) = link.external_data_addr() else {
            return;
        };
        if !self.visited.insert(data) {
            return;
        }
        if let Some(pid) = link.external_pid() {
            self.insert_term(pid, RefType::Link, id);
        }
    }
}

// Port of erts/emulator/beam/erl_node_tables.c (setup_reference_table), OTP-29.1.1.
fn setup_reference_table() -> ReferenceTable {
    let mut table = ReferenceTable {
        nodes: arinsal_term::node_table_entries()
            .into_iter()
            .map(|(sysname, creation)| ReferredNode {
                sysname,
                creation,
                referrers: Vec::new(),
            })
            .collect(),
        visited: HashSet::new(),
    };
    table.insert_node(
        arinsal_term::this_node(),
        RefType::System,
        &Referrer::System,
        1,
    );

    crate::erl_process::erts_debug_process_foreach(|process| {
        let id = Referrer::Process(process.pid().into());
        let table = std::cell::RefCell::new(&mut table);
        crate::proc_create::raw::erts_debug_proc_monitor_link_foreach(
            process,
            |monitor| table.borrow_mut().insert_monitor(monitor, &id),
            |link| table.borrow_mut().insert_link(link, &id),
        );
    });

    let blocked = arinsal_thr_progress::erts_thr_progress_is_blocking();
    crate::port::erts_port().for_each(|port| {
        if port.port_state() & crate::drv::SFLGS_DEAD != 0 {
            return;
        }
        let id = Referrer::Port(port.id());
        port.links.with_lc(blocked, |links| {
            links.iter().for_each(|link| table.insert_link(link, &id));
        });
        port.monitors.with_lc(blocked, |monitors| {
            monitors
                .iter()
                .for_each(|monitor| table.insert_monitor(monitor, &id));
        });
        port.lt_monitors.with_lc(blocked, |monitors| {
            monitors
                .iter()
                .for_each(|monitor| table.insert_monitor(monitor, &id));
        });
    });

    // insert_dist_links and insert_dist_monitors of every entry on the four lists.
    let dist_table = super::erts_dist_table_rlock();
    for list in [
        DeList::Visible,
        DeList::Hidden,
        DeList::Pending,
        DeList::NotConnected,
    ] {
        dist_table.walk(list, |dep| {
            let Some(mld) = dep.rlock().mld.clone() else {
                return;
            };
            let id = Referrer::Dist(dep.sysname);
            mld.links_foreach(|link| table.insert_link(link, &id));
            mld.monitors_foreach(|monitor| table.insert_monitor(monitor, &id));
            mld.with_pend_spawn_exit(|monitors: &mut crate::proc_create::MonitorTree| {
                monitors
                    .iter()
                    .for_each(|monitor| table.insert_monitor(monitor, &id));
            });
        });
    }
    drop(dist_table);

    let scheduler = crate::erl_process::erts_scheduler();
    // insert_ets_table.
    scheduler.erts_db_foreach_scheduler(|data| {
        data.ets_tables.foreach_table(|ets| {
            let mut counts = HashMap::new();
            ets.count_external_identities(&mut counts);
            let id = Referrer::Ets(ets.reference_owner());
            for (node, count) in counts {
                table.insert_node(node, RefType::Ets, &id, count as u64);
            }
        });
    });
    // insert_bif_timer.
    for (receiver, identities) in scheduler
        .erts_debug_bif_timer_foreach(|receiver, message| (receiver, external_identities(message)))
    {
        let id = match receiver {
            crate::erl_process::timer::TimerReceiverId::Process(pid) => Referrer::Process(pid),
            crate::erl_process::timer::TimerReceiverId::Name(name) => Referrer::ProcessName(name),
        };
        for node in identities {
            table.insert_node(node, RefType::Timer, &id, 1);
        }
    }
    table
}

// Port of erts/emulator/beam/erl_node_tables.c (erts_get_node_and_dist_references), called by
// erl_bif_info.c (node_and_dist_references), OTP-29.1.1.
pub(crate) fn erts_get_node_and_dist_references(p: &mut crate::CP<'_>) -> Term {
    let mut result = None;
    crate::erl_process::erts_scheduler().with_thread_progress_blocked(|| {
        let table = setup_reference_table();
        result = Some(reference_table_term(p, &table));
    });
    result.expect("thread progress block runs the reference walk")
}

fn uint_words(value: u64) -> usize {
    if value < (1 << 59) { 0 } else { 2 }
}

// Port of erts/emulator/beam/erl_node_tables.c (reference_table_term), OTP-29.1.1. The dist
// part holds the local entry only.
fn reference_table_term(p: &mut crate::CP<'_>, table: &ReferenceTable) -> Term {
    let refc = |node: &ReferredNode| {
        arinsal_term::find_node_refc(node.sysname, node.creation)
            .expect("a referred node is in the node table") as u64
    };
    // Pass 1: size the term. The dist part and the two outer tuples take 44 words.
    let mut sz = 44usize;
    for node in &table.nodes {
        sz += 3 + uint_words(u64::from(node.creation)) + 4 + uint_words(refc(node)) + 2;
        for referrer in &node.referrers {
            sz += 3 + 3 + 2;
            if matches!(referrer.id, Referrer::Ets(Err(_))) {
                sz += 3;
            }
            for &count in referrer.counts.iter().filter(|&&count| count != 0) {
                sz += 3 + 2 + uint_words(count);
            }
        }
    }

    // Pass 2: HAlloc once and write all tuples and cons cells.
    let local_node = Term::atom(atoms::NONAME);
    let system = Term::atom(atoms::SYSTEM);
    let undefined = Term::atom(atoms::UNDEFINED);
    let ets = Term::atom(atoms::ETS);
    let process = Term::atom(atoms::PROCESS);
    let port = crate::atom_cache::put("port");
    let dist = crate::atom_cache::put("dist");
    let names = REF_TYPES.map(|(_, name)| crate::atom_cache::put(name));
    let mut hp = HeapReservation::new(p.heap_mut(), sz);
    let mut builder = TermBuilder::new(&mut hp);

    let mut node_references = Term::NIL;
    for node in &table.nodes {
        let mut referrers = Term::NIL;
        for referrer in node.referrers.iter().rev() {
            let mut counts = Term::NIL;
            for (kind, _) in REF_TYPES {
                let count = referrer.counts[kind as usize];
                if count != 0 {
                    let count = builder.int_from_u64(count);
                    let pair = builder.tuple2(names[kind as usize], count);
                    counts = builder.cons(pair, counts);
                }
            }
            let id = match &referrer.id {
                Referrer::Process(id) => builder.tuple2(process, *id),
                Referrer::ProcessName(name) => builder.tuple2(process, Term::atom(*name)),
                Referrer::Port(id) => builder.tuple2(port, *id),
                Referrer::Dist(name) => builder.tuple2(dist, Term::atom(*name)),
                Referrer::Ets(Ok(name)) => builder.tuple2(ets, Term::atom(*name)),
                Referrer::Ets(Err(tid)) => {
                    let tid = tid.to_term(&mut hp);
                    builder = TermBuilder::new(&mut hp);
                    builder.tuple2(ets, tid)
                }
                Referrer::System => builder.tuple2(system, undefined),
            };
            let entry = builder.tuple2(id, counts);
            referrers = builder.cons(entry, referrers);
        }
        let creation = builder.int_from_u64(u64::from(node.creation));
        let node_id = builder.tuple2(Term::atom(node.sysname), creation);
        let count = builder.int_from_u64(refc(node));
        let entry = builder.tuple3(node_id, count, referrers);
        node_references = builder.cons(entry, node_references);
    }

    let system_reference = builder.tuple2(system, Term::make_small(1));
    let system_owner = builder.tuple2(system, undefined);
    let system_references = builder.cons(system_reference, Term::NIL);
    let system_entry = builder.tuple2(system_owner, system_references);
    let local_reference = builder.tuple2(local_node, Term::make_small(0));
    let node_owner = builder.tuple2(Term::atom(atoms::NODE), local_reference);
    let node_reference = builder.tuple2(Term::atom(atoms::NODE), Term::make_small(1));
    let node_owners = builder.cons(node_reference, Term::NIL);
    let node_entry = builder.tuple2(node_owner, node_owners);
    let dist_references = builder.cons(node_entry, Term::NIL);
    let dist_references = builder.cons(system_entry, dist_references);
    let dist_entry = builder.tuple3(local_node, Term::make_small(2), dist_references);
    let dist_entries = builder.cons(dist_entry, Term::NIL);
    let node_pair = builder.tuple2(crate::atom_cache::put("node_references"), node_references);
    let dist_pair = builder.tuple2(crate::atom_cache::put("dist_references"), dist_entries);
    let res = builder.tuple2(node_pair, dist_pair);
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

// Port of erts/emulator/beam/erl_node_tables.c (insert_offheap: the external headers of a
// term's off-heap list), OTP-29.1.1.
fn external_identities(term: Term) -> Vec<(Atom, u32)> {
    let mut found = Vec::new();
    let mut pending = vec![term];
    while let Some(term) = pending.pop() {
        match term.classify() {
            arinsal_term::TermKind::Pid
            | arinsal_term::TermKind::Port
            | arinsal_term::TermKind::Ref => match term.identity() {
                Some(arinsal_term::Identity::Pid { node, creation, .. })
                | Some(arinsal_term::Identity::Port { node, creation, .. })
                | Some(arinsal_term::Identity::Ref { node, creation, .. })
                    if node != atoms::NONAME =>
                {
                    found.push((node, creation));
                }
                _ => {}
            },
            arinsal_term::TermKind::Tuple
            | arinsal_term::TermKind::Record
            | arinsal_term::TermKind::List => {
                if let Some(elements) = term_sequence(term) {
                    pending.extend(elements);
                }
            }
            arinsal_term::TermKind::Map => {
                if let Some(pairs) = arinsal_term::record_map_pairs(term) {
                    pending.extend(pairs.into_iter().flat_map(|(key, value)| [key, value]));
                }
            }
            _ => {}
        }
    }
    found
}
