// Port of erts/emulator/beam/erl_node_tables.c (erts_get_node_and_dist_references,
// setup_reference_table, the insert_* walkers, reference_table_term), OTP-29.1.1.

//! `erts_debug:get_internal_state(node_and_dist_references)`: who holds each node and dist table
//! entry.

use arinsal_term::{
    Atom, HeapReservation, OffHeapThing, Term, TermBuilder, atoms, erts_debug_foreach_off_heap,
    term_sequence,
};

use super::{DeList, DistEntry};

/// `{ReferrerType, ID}` of a referrer.
enum Referrer {
    /// `{process, Pid}`.
    Process(Term),
    /// `{port, PortId}`.
    Port(Term),
    /// A constant two-tuple id, shown as it is: `{system, undefined}`, `{system, ets}`,
    /// `{system, persistent_term}`, `{system, delayed_delete_timer}` and `{process, Name}` of a
    /// BIF timer set to a registered name.
    Tuple(Atom, Atom),
    /// `{dist, Id}` in the node table, `{node, {Id, Creation}}` in the dist table, the last
    /// case of `reference_table_term`: the sysname of a dist entry, or the immediate receiver
    /// of a queued system message that is no pid or port (`logger`, `undefined` or `[]`).
    Dist(Term),
    /// A table, by name when it is named, else by its tid.
    Ets(Result<Atom, crate::db::Tid>),
    /// `{match_spec, Id}` of a `BIN_REF`: the address of a match program binary, or the atom
    /// `match_spec` for the on_load match specifications of the trace sessions.
    MatchSpec(Term),
}

impl Referrer {
    /// `EQ(id, nrp->id)` of `insert_node_referrer` (`structural`), or `id == drp->id` of
    /// `insert_dist_referrer`: a tuple id is a copy there, so it never equals another.
    fn same(&self, other: &Self, structural: bool) -> bool {
        match (self, other) {
            (Self::Process(a), Self::Process(b)) | (Self::Port(a), Self::Port(b)) => a == b,
            (Self::Tuple(a1, a2), Self::Tuple(b1, b2)) => structural && a1 == b1 && a2 == b2,
            (Self::Dist(a), Self::Dist(b)) => a == b,
            (Self::Ets(Ok(a)), Self::Ets(Ok(b))) => a == b,
            (Self::Ets(Err(a)), Self::Ets(Err(b))) => a.address() == b.address(),
            (Self::MatchSpec(a), Self::MatchSpec(b)) => a == b,
            _ => false,
        }
    }

    /// The referrer `reference_table_term` shows for the immediate id `to` of `insert_sys_msg`:
    /// `{process, Pid}` (also for `error_logger`), `{port, Port}`, else its last case.
    fn of_receiver(to: Term) -> Self {
        if to.is_pid() || to == Term::atom(atoms::ERROR_LOGGER) {
            Self::Process(to)
        } else if to.is_port() {
            Self::Port(to)
        } else {
            Self::Dist(to)
        }
    }

    fn duplicate(&self) -> Self {
        match self {
            Self::Process(id) => Self::Process(*id),
            Self::Port(id) => Self::Port(*id),
            Self::Tuple(a, b) => Self::Tuple(*a, *b),
            Self::Dist(name) => Self::Dist(*name),
            Self::Ets(id) => Self::Ets(id.clone()),
            Self::MatchSpec(id) => Self::MatchSpec(*id),
        }
    }
}

/// One off-heap thing `insert_offheap` inserts, in chain order.
enum Inserted {
    Node((Atom, u32)),
    Dist(usize),
    /// A match program binary (its address) and the off-heap chains of its heaps.
    MatchProg(usize, Vec<usize>),
}

impl Inserted {
    /// The `switch (thing_subtag(u.hdr->thing_word))` of `insert_offheap`: `BIN_REF_SUBTAG`
    /// needs nothing; a magic reference counts its dist entry, the off-heap chains of its match
    /// program or the dist entry its send context holds; an external thing counts its node.
    // Port of erts/emulator/beam/erl_node_tables.c (insert_offheap), OTP-29.1.1.
    fn of(thing: OffHeapThing<'_>) -> Option<Self> {
        match thing {
            OffHeapThing::BinRef => None,
            OffHeapThing::Magic(magic) => {
                if let Some(dep) = magic.downcast_ref::<DistEntry>() {
                    return Some(Self::Dist(std::ptr::from_ref(dep) as usize));
                }
                let mut chains = Vec::new();
                if let Some(prog) =
                    crate::db::match_spec::erts_match_prog_foreach_offheap(magic, |first| {
                        chains.push(first)
                    })
                {
                    return Some(Self::MatchProg(prog, chains));
                }
                // `if (ctx->deref_dep) insert_dist_entry(ctx->dep, ...)`.
                magic
                    .downcast_ref::<crate::bif_traps::TrapContext<crate::dist::ErtsDSigSendContext>>()
                    .and_then(|ctx| ctx.dist_entry_addr())
                    .map(Self::Dist)
            }
            OffHeapThing::External { sysname, creation } => Some(Self::Node((sysname, creation))),
        }
    }
}

/// `HEAP_REF` .. `SEQUENCE_REF`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RefType {
    Heap,
    Link,
    Ets,
    Bin,
    Node,
    Ctrl,
    Monitor,
    Timer,
    System,
    Signal,
    Sequence,
}

/// The node reference types, in the order `reference_table_term` conses them.
const NODE_REF_TYPES: [(RefType, &str); 8] = [
    (RefType::Heap, "heap"),
    (RefType::Link, "link"),
    (RefType::Monitor, "monitor"),
    (RefType::Ets, "ets"),
    (RefType::Bin, "binary"),
    (RefType::Timer, "timer"),
    (RefType::System, "system"),
    (RefType::Signal, "signal"),
];

/// The dist reference types, in the order `reference_table_term` conses them.
const DIST_REF_TYPES: [(RefType, &str); 7] = [
    (RefType::Node, "node"),
    (RefType::Ctrl, "control"),
    (RefType::Heap, "heap"),
    (RefType::Ets, "ets"),
    (RefType::System, "system"),
    (RefType::Sequence, "sequence"),
    (RefType::Signal, "signal"),
];

fn slot(types: &[(RefType, &str)], kind: RefType) -> Option<usize> {
    types.iter().position(|&(ty, _)| ty == kind)
}

/// `NodeReferrer`.
struct NodeReferrer {
    id: Referrer,
    counts: [u64; NODE_REF_TYPES.len()],
}

/// `ReferredNode`.
struct ReferredNode {
    sysname: Atom,
    creation: u32,
    /// `node->dist_entry`, for `insert_erl_node`.
    dist_entry: usize,
    referrers: Vec<NodeReferrer>,
}

/// `DistReferrer`.
struct DistReferrer {
    id: Referrer,
    creation: u32,
    counts: [u64; DIST_REF_TYPES.len()],
}

/// `ReferredDist`.
struct ReferredDist {
    /// The `DistEntry` address, which `insert_dist_entry` searches by.
    dist: usize,
    sysname: Atom,
    refc: isize,
    referrers: Vec<DistReferrer>,
}

/// `referred_nodes` and `referred_dists`. The monitor and link data already counted carry
/// `ERTS_ML_FLG_DBG_VISITED` themselves.
struct ReferenceTable {
    nodes: Vec<ReferredNode>,
    dists: Vec<ReferredDist>,
    /// `inserted_bins`: the match program binaries whose off-heap chains are already in.
    inserted_bins: Vec<usize>,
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
            .position(|referrer| referrer.id.same(id, true))
            .unwrap_or_else(|| {
                referred.referrers.push(NodeReferrer {
                    id: id.duplicate(),
                    counts: [0; NODE_REF_TYPES.len()],
                });
                referred.referrers.len() - 1
            });
        let slot = slot(&NODE_REF_TYPES, kind).expect("a node reference type");
        referred.referrers[index].counts[slot] += count;
    }

    // erl_node_tables.c (insert_dist_entry, insert_dist_referrer).
    fn insert_dist_entry(&mut self, dist: usize, kind: RefType, id: &Referrer, creation: u32) {
        let referred = self
            .dists
            .iter_mut()
            .find(|referred| referred.dist == dist)
            .expect("Reference to non-existing distribution table entry found!");
        let index = referred
            .referrers
            .iter()
            .position(|referrer| {
                referrer.id.same(id, false)
                    && (kind == RefType::Ctrl || referrer.creation == creation)
            })
            .unwrap_or_else(|| {
                referred.referrers.push(DistReferrer {
                    id: id.duplicate(),
                    creation,
                    counts: [0; DIST_REF_TYPES.len()],
                });
                referred.referrers.len() - 1
            });
        let slot = slot(&DIST_REF_TYPES, kind).expect("a dist reference type");
        referred.referrers[index].counts[slot] += 1;
    }

    /// `insert_offheap` of the off-heap list starting at `first`.
    // erl_node_tables.c (insert_offheap).
    fn insert_offheap(&mut self, first: usize, kind: RefType, id: &Referrer) {
        let mut things = Vec::new();
        erts_debug_foreach_off_heap(first, |thing| things.extend(Inserted::of(thing)));
        self.insert_things(things, kind, id);
    }

    /// `insert_offheap(&oh, kind, id)` of a chain built in place rather than read from a heap.
    fn insert_offheap_things<'a>(
        &mut self,
        chain: impl IntoIterator<Item = OffHeapThing<'a>>,
        kind: RefType,
        id: &Referrer,
    ) {
        let things: Vec<Inserted> = chain.into_iter().filter_map(Inserted::of).collect();
        self.insert_things(things, kind, id);
    }

    fn insert_things(&mut self, things: Vec<Inserted>, kind: RefType, id: &Referrer) {
        for thing in things {
            match thing {
                Inserted::Node(node) => self.insert_node(node, kind, id, 1),
                Inserted::Dist(dist) => self.insert_dist_entry(dist, kind, id, 0),
                // `IsMatchProgBinary`: each binary once, its chains as `BIN_REF` with the
                // binary's address as the id.
                Inserted::MatchProg(prog, chains) => {
                    if self.inserted_bins.contains(&prog) {
                        continue;
                    }
                    let bin_id = Referrer::MatchSpec(
                        Term::small(prog as i64).unwrap_or(Term::atom(atoms::UNDEFINED)),
                    );
                    for first in chains {
                        self.insert_offheap(first, RefType::Bin, &bin_id);
                    }
                    self.inserted_bins.push(prog);
                }
            }
        }
    }

    /// `insert_offheap` of the external things of one term.
    fn insert_term(&mut self, term: Term, kind: RefType, id: &Referrer) {
        for node in external_identities(term) {
            self.insert_node(node, kind, id, 1);
        }
    }

    // erl_node_tables.c (insert_monitor_data).
    fn insert_monitor_data(
        &mut self,
        monitor: crate::proc_create::ProcessMonitorRef<'_>,
        kind: RefType,
        id: &Referrer,
    ) {
        use arinsal_term::monitor_link::{node_flag, node_type};
        let flags = monitor.origin_flags();
        if flags & (node_flag::DBG_VISITED | node_flag::EXTENDED) == node_flag::EXTENDED
            && monitor.kind() != node_type::MONITOR_NODE
        {
            for term in monitor.offheap_terms() {
                self.insert_term(term, kind, id);
            }
        }
        monitor.set_dbg_visited();
    }

    // erl_node_tables.c (insert_link_data).
    fn insert_link_data(
        &mut self,
        link: crate::monitor_link::LinkRef<'_>,
        kind: RefType,
        id: &Referrer,
    ) {
        use arinsal_term::monitor_link::node_flag;
        if link.flags() & (node_flag::DBG_VISITED | node_flag::EXTENDED) != node_flag::EXTENDED {
            link.set_dbg_visited(false);
        } else {
            if let Some(pid) = link.external_pid() {
                self.insert_term(pid, kind, id);
            }
            link.set_dbg_visited(true);
        }
    }

    // erl_node_tables.c (insert_message).
    fn insert_message(
        &mut self,
        msg: crate::process::MessageNodePtr,
        kind: RefType,
        proc: &Referrer,
    ) {
        use crate::erl_proc_sig_queue::handle::debug::SigVisitor;
        SignalVisitor {
            table: self,
            kind,
            id: proc,
        }
        .msg(msg);
    }

    // erl_node_tables.c (insert_process).
    fn insert_process(&mut self, process: &crate::Process) {
        let pid = Term::from(process.pid());
        let id = Referrer::Process(pid);
        // Insert heap and heap fragments buffers.
        for first in process.heap.debug_off_heap_lists() {
            self.insert_offheap(first, RefType::Heap, &id);
        }
        // Insert msg buffers.
        let mut msgs = Vec::new();
        crate::erl_proc_sig_queue::handle::debug::erts_debug_foreach_msg_frag(process, |msg| {
            msgs.push(msg)
        });
        for msg in msgs {
            self.insert_message(msg, RefType::Heap, &id);
        }
        // Insert signal queue.
        crate::erl_proc_sig_queue::handle::debug::erts_proc_sig_debug_foreach_sig(
            process,
            &mut SignalVisitor {
                table: self,
                kind: RefType::Signal,
                id: &id,
            },
        );
        // Insert monitors and links.
        let table = std::cell::RefCell::new(&mut *self);
        crate::proc_create::raw::erts_debug_proc_monitor_link_foreach(
            process,
            |monitor| {
                table
                    .borrow_mut()
                    .insert_monitor_data(monitor, RefType::Monitor, &id)
            },
            |link| {
                table
                    .borrow_mut()
                    .insert_link_data(link, RefType::Link, &id)
            },
        );
        // `dep = ERTS_PROC_GET_DIST_ENTRY(proc)`.
        let dep = crate::proc_create::raw::erts_psd_get_ptr(
            process.psd(),
            crate::proc_create::raw::ERTS_PSD_DIST_ENTRY,
        );
        if !dep.is_null() {
            self.insert_dist_entry(dep as usize, RefType::Ctrl, &id, 0);
        }
    }
}

/// The callbacks `insert_process` gives `erts_proc_sig_debug_foreach_sig`: `insert_sig_msg`,
/// `insert_sig_offheap`, `insert_sig_monitor`, `insert_sig_link` and `insert_sig_ext`, which
/// all count as `kind` for `id`.
struct SignalVisitor<'a> {
    table: &'a mut ReferenceTable,
    kind: RefType,
    id: &'a Referrer,
}

impl crate::erl_proc_sig_queue::handle::debug::SigVisitor for SignalVisitor<'_> {
    // erl_node_tables.c (insert_sig_msg).
    fn msg(&mut self, msg: crate::process::MessageNodePtr) {
        crate::erl_proc_sig_queue::handle::debug::debug_foreach_message_ref(msg, self);
    }

    // erl_node_tables.c (insert_sig_offheap).
    fn off_heap(&mut self, first: usize) {
        self.table.insert_offheap(first, self.kind, self.id);
    }

    fn fake_off_heap(&mut self, term: Term) {
        self.table.insert_term(term, self.kind, self.id);
    }

    // erl_node_tables.c (insert_sig_monitor).
    fn monitor(&mut self, monitor: crate::proc_create::ProcessMonitorRef<'_>) {
        self.table.insert_monitor_data(monitor, self.kind, self.id);
    }

    // erl_node_tables.c (insert_sig_link).
    fn link(&mut self, link: crate::monitor_link::LinkRef<'_>) {
        self.table.insert_link_data(link, self.kind, self.id);
    }

    // erl_node_tables.c (insert_sig_ext).
    fn ext(&mut self, dep: usize) {
        self.table.insert_dist_entry(dep, self.kind, self.id, 0);
    }
}

// Port of erts/emulator/beam/erl_node_tables.c (setup_reference_table), OTP-29.1.1.
fn setup_reference_table() -> ReferenceTable {
    let mut table = ReferenceTable {
        nodes: arinsal_term::node_table_dist_entries()
            .into_iter()
            .map(|(sysname, creation, dist_entry)| ReferredNode {
                sysname,
                creation,
                dist_entry,
                referrers: Vec::new(),
            })
            .collect(),
        dists: Vec::new(),
        inserted_bins: Vec::new(),
    };
    // init_referred_dist, over the four lists of `erts_dist_table`.
    let dist_table = super::erts_dist_table_rlock();
    let lists = [
        DeList::Visible,
        DeList::Hidden,
        DeList::Pending,
        DeList::NotConnected,
    ];
    for list in lists {
        dist_table.walk(list, |dep| {
            table.dists.push(ReferredDist {
                dist: std::ptr::from_ref(dep) as usize,
                sysname: dep.sysname,
                refc: super::raw::de_refc_read(dep),
                referrers: Vec::new(),
            });
        });
    }

    // Go through the whole system, and build a table of all references to ErlNode and DistEntry
    // structures.
    let delayed_delete_timer = Referrer::Tuple(atoms::SYSTEM, local_atom("delayed_delete_timer"));
    crate::erl_process::timer::erts_debug_callback_timer_foreach(
        arinsal_term::try_delete_node,
        |_timeout_pos, enp| {
            // insert_delayed_delete_node.
            table.insert_node(
                arinsal_term::node_entry_identity(enp),
                RefType::System,
                &delayed_delete_timer,
                1,
            );
        },
    );
    crate::erl_process::timer::erts_debug_callback_timer_foreach(
        super::prepare_try_delete_dist_entry,
        |_timeout_pos, dep| {
            // insert_delayed_delete_dist_entry.
            table.insert_dist_entry(dep, RefType::System, &delayed_delete_timer, 0);
        },
    );
    let thr_prgr_delete_timer =
        Referrer::Tuple(atoms::SYSTEM, local_atom("thread_progress_delete_timer"));
    crate::erl_process::erts_debug_later_op_foreach(
        super::start_timer_delete_dist_entry,
        |_later, dep| {
            // insert_thr_prgr_delete_dist_entry.
            table.insert_dist_entry(
                dep.expose_provenance(),
                RefType::System,
                &thr_prgr_delete_timer,
                0,
            );
        },
    );

    let system = Referrer::Tuple(atoms::SYSTEM, atoms::UNDEFINED);
    let (_, this_creation) = arinsal_term::this_node();
    table.insert_node(arinsal_term::this_node(), RefType::System, &system, 1);
    table.insert_dist_entry(
        arinsal_term::this_node_dist_entry_addr(),
        RefType::System,
        &system,
        this_creation,
    );

    // Insert all processes, then the exiting ones that are only in run queues.
    crate::erl_process::erts_debug_process_foreach(|process| table.insert_process(process));

    // insert_sys_msg: the messages the system message dispatcher has not delivered yet.
    crate::erl_trace::erts_debug_foreach_sys_msg_in_q(|_from, to, _msg, bp| {
        if let Some(bp) = bp {
            table.insert_offheap(
                bp.off_heap_first(),
                RefType::Heap,
                &Referrer::of_receiver(to),
            );
        }
    });

    // Insert all ports.
    let blocked = arinsal_thr_progress::erts_thr_progress_is_blocking();
    crate::port::erts_port().for_each(|port| {
        if port.port_state() & crate::drv::SFLGS_DEAD != 0 {
            return;
        }
        let id = Referrer::Port(port.id());
        port.links().with_lc(blocked, |links| {
            links
                .iter()
                .for_each(|link| table.insert_link_data(link, RefType::Link, &id));
        });
        port.monitors().with_lc(blocked, |monitors| {
            monitors
                .iter()
                .for_each(|monitor| table.insert_monitor_data(monitor, RefType::Monitor, &id));
        });
        port.lt_monitors().with_lc(blocked, |monitors| {
            monitors
                .iter()
                .for_each(|monitor| table.insert_monitor_data(monitor, RefType::Monitor, &id));
        });
        // Insert port data.
        let first = port.f_data().off_heap_first();
        if first != 0 {
            table.insert_offheap(first, RefType::Heap, &id);
        }
        // Insert controller.
        let dep = port.prtsd_get(crate::drv::PRTSD_DIST_ENTRY);
        if dep != 0 {
            table.insert_dist_entry(dep, RefType::Ctrl, &id, 0);
        }
    });

    // Insert on_load tracing match specs: each one as a `BIN_REF_SUBTAG` thing, which
    // insert_offheap skips ("No need to").
    crate::trace::walk_sessions(|session| {
        let specs = session.on_load.with(|on_load| {
            [&on_load.match_spec, &on_load.meta_match_spec]
                .into_iter()
                .filter(|spec| spec.is_some())
                .count()
        });
        table.insert_offheap_things(
            (0..specs).map(|_| OffHeapThing::BinRef),
            RefType::Bin,
            &Referrer::MatchSpec(crate::atom_cache::put("match_spec")),
        );
        true
    });

    // insert_dist_links, insert_dist_monitors and insert_dist_suspended_procs of every entry on
    // the four lists.
    for list in lists {
        dist_table.walk(list, |dep| {
            let id = Referrer::Dist(Term::atom(dep.sysname));
            if let Some(mld) = dep.rlock().mld {
                mld.links_foreach(|link| table.insert_link_data(link, RefType::Link, &id));
                mld.monitors_foreach(|monitor| {
                    table.insert_monitor_data(monitor, RefType::Monitor, &id)
                });
                mld.with_pend_spawn_exit(|monitors: &mut crate::proc_create::MonitorTree| {
                    monitors.iter().for_each(|monitor| {
                        table.insert_monitor_data(monitor, RefType::Monitor, &id)
                    });
                });
            }
            // insert_dist_sequences.
            dep.rlock().rest.sequences.with(|sequences| {
                sequences.erts_debug_dist_seq_tree_foreach(|first, edep| {
                    table.insert_offheap(first, RefType::Sequence, &id);
                    if let Some(edep) = edep {
                        table.insert_dist_entry(edep, RefType::Sequence, &id, 0);
                    }
                })
            });
            for curr in dep.out_queue_blocked().suspended.iter() {
                if let crate::erl_process::proc_list::ErtsProcListU::P(p) = &curr.u {
                    table.insert_process(&p.ptr());
                }
            }
        });
    }
    drop(dist_table);

    let scheduler = crate::erl_process::erts_scheduler();
    // insert_ets_table.
    scheduler.erts_db_foreach_scheduler(|data| {
        data.ets_tables.foreach_table(|ets| {
            let mut counts = std::collections::HashMap::new();
            let mut dists = std::collections::HashMap::new();
            ets.count_external_identities(&mut counts, &mut dists);
            let id = Referrer::Ets(ets.reference_owner());
            for (node, count) in counts {
                table.insert_node(node, RefType::Ets, &id, count as u64);
            }
            for (dist, count) in dists {
                for _ in 0..count {
                    table.insert_dist_entry(dist, RefType::Ets, &id, 0);
                }
            }
        });
    });
    // insert_ets_offheap_thr_prgr.
    let ets_system = Referrer::Tuple(atoms::SYSTEM, atoms::ETS);
    crate::db::erts_db_foreach_thr_prgr_offheap(|first| {
        table.insert_offheap(first, RefType::Ets, &ets_system);
    });
    // insert_bif_timer.
    for (receiver, identities) in scheduler
        .erts_debug_bif_timer_foreach(|receiver, message| (receiver, external_identities(message)))
    {
        let id = match receiver {
            crate::erl_process::timer::TimerReceiverId::Process(pid) => Referrer::Process(pid),
            crate::erl_process::timer::TimerReceiverId::Name(name) => {
                Referrer::Tuple(atoms::PROCESS, name)
            }
        };
        for node in identities {
            table.insert_node(node, RefType::Timer, &id, 1);
        }
    }

    // Insert persistent term storage: insert_persistent_term.
    let persistent_term = Referrer::Tuple(atoms::SYSTEM, local_atom("persistent_term"));
    crate::natives::erl_bif_persistent::erts_debug_foreach_persistent_term_off_heap(|first| {
        table.insert_offheap(first, RefType::System, &persistent_term);
    });

    // Insert node table (references to dist): insert_erl_node.
    let nodes = table
        .nodes
        .iter()
        .map(|node| (node.dist_entry, node.sysname, node.creation))
        .collect::<Vec<_>>();
    for (dist, sysname, creation) in nodes {
        table.insert_dist_entry(
            dist,
            RefType::Node,
            &Referrer::Dist(Term::atom(sysname)),
            creation,
        );
    }
    table
}

/// The `INIT_AM` atoms of `erts_get_node_and_dist_references`.
// Port of erts/emulator/beam/erl_node_tables.c (AM_delayed_delete_timer,
// AM_thread_progress_delete_timer, AM_persistent_term), OTP-29.1.1.
fn local_atom(name: &str) -> Atom {
    crate::atom_cache::put(name)
        .as_atom()
        .expect("an atom_cache term is an atom")
}

/// `clear_visited_monitor` and `clear_visited_link` as the callbacks of
/// `erts_proc_sig_debug_foreach_sig`; the message, off-heap and external callbacks are no-ops.
struct ClearVisitor;

impl crate::erl_proc_sig_queue::handle::debug::SigVisitor for ClearVisitor {
    fn monitor(&mut self, monitor: crate::proc_create::ProcessMonitorRef<'_>) {
        monitor.clear_dbg_visited();
    }

    fn link(&mut self, link: crate::monitor_link::LinkRef<'_>) {
        link.clear_dbg_visited();
    }
}

// Port of erts/emulator/beam/erl_node_tables.c (clear_process), OTP-29.1.1.
fn clear_process(process: &crate::Process) {
    crate::erl_proc_sig_queue::handle::debug::erts_proc_sig_debug_foreach_sig(
        process,
        &mut ClearVisitor,
    );
    // Clear monitors and links...
    crate::proc_create::raw::erts_debug_proc_monitor_link_foreach(
        process,
        |monitor| monitor.clear_dbg_visited(),
        |link| link.clear_dbg_visited(),
    );
}

// Port of erts/emulator/beam/erl_node_tables.c (clear_system), OTP-29.1.1.
fn clear_system() {
    crate::erl_process::erts_debug_process_foreach(clear_process);

    let blocked = arinsal_thr_progress::erts_thr_progress_is_blocking();
    crate::port::erts_port().for_each(|port| {
        if port.port_state() & crate::drv::SFLGS_DEAD != 0 {
            return;
        }
        port.links().with_lc(blocked, |links| {
            links.iter().for_each(|link| link.clear_dbg_visited());
        });
        port.monitors().with_lc(blocked, |monitors| {
            monitors
                .iter()
                .for_each(|monitor| monitor.clear_dbg_visited());
        });
        port.lt_monitors().with_lc(blocked, |monitors| {
            monitors
                .iter()
                .for_each(|monitor| monitor.clear_dbg_visited());
        });
    });

    // clear_visited_dist_links, clear_visited_dist_monitors and clear_dist_suspended_procs.
    let dist_table = super::erts_dist_table_rlock();
    for list in [
        DeList::Visible,
        DeList::Hidden,
        DeList::Pending,
        DeList::NotConnected,
    ] {
        dist_table.walk(list, |dep| {
            if let Some(mld) = dep.rlock().mld {
                mld.links_foreach(|link| link.clear_dbg_visited());
                mld.monitors_foreach(|monitor: crate::proc_create::ProcessMonitorRef<'_>| {
                    monitor.clear_dbg_visited()
                });
            }
            for curr in dep.out_queue_blocked().suspended.iter() {
                if let crate::erl_process::proc_list::ErtsProcListU::P(p) = &curr.u {
                    clear_process(&p.ptr());
                }
            }
        });
    }
}

// Port of erts/emulator/beam/erl_node_tables.c (erts_get_node_and_dist_references), called by
// erl_bif_info.c (node_and_dist_references), OTP-29.1.1.
pub(crate) fn erts_get_node_and_dist_references(p: &mut crate::CP<'_>) -> Term {
    let mut result = None;
    crate::erl_process::erts_scheduler().with_thread_progress_blocked(|| {
        let table = setup_reference_table();
        result = Some(reference_table_term(p, &table));
        clear_system();
    });
    result.expect("thread progress block runs the reference walk")
}

fn uint_words(value: u64) -> usize {
    if value < (1 << 59) { 0 } else { 2 }
}

/// The words `{Type, Id}` of one referrer takes, besides the counts.
fn referrer_id_words(id: &Referrer, creation: u32, dist: bool) -> usize {
    match id {
        // `{node, {Sysname, Creation}}`.
        Referrer::Dist(_) | Referrer::MatchSpec(_) if dist => {
            3 + 3 + uint_words(u64::from(creation))
        }
        // A tid made on the result heap.
        Referrer::Ets(Err(_)) => 3 + 3,
        _ => 3,
    }
}

fn count_words(counts: &[u64]) -> usize {
    counts
        .iter()
        .filter(|&&count| count != 0)
        .map(|&count| 3 + 2 + uint_words(count))
        .sum()
}

// Port of erts/emulator/beam/erl_node_tables.c (reference_table_term), OTP-29.1.1.
fn reference_table_term(p: &mut crate::CP<'_>, table: &ReferenceTable) -> Term {
    let refc = |node: &ReferredNode| {
        arinsal_term::find_node_refc(node.sysname, node.creation)
            .expect("a referred node is in the node table") as u64
    };
    // Pass 1: size the term (`erts_bld_*` with `szp`).
    let mut sz = 3 + 3 + 3;
    for node in &table.nodes {
        sz += 3 + uint_words(u64::from(node.creation)) + 4 + uint_words(refc(node)) + 2;
        for referrer in &node.referrers {
            sz += referrer_id_words(&referrer.id, 0, false) + 3 + 2 + count_words(&referrer.counts);
        }
    }
    for dist in &table.dists {
        sz += 4 + uint_words(dist.refc as u64) + 2;
        for referrer in &dist.referrers {
            sz += referrer_id_words(&referrer.id, referrer.creation, true)
                + 3
                + 2
                + count_words(&referrer.counts);
        }
    }

    // Pass 2: HAlloc once and write all tuples and cons cells.
    let ets = Term::atom(atoms::ETS);
    let process = Term::atom(atoms::PROCESS);
    let port = crate::atom_cache::put("port");
    let dist = crate::atom_cache::put("dist");
    let match_spec = crate::atom_cache::put("match_spec");
    let dist_node = Term::atom(atoms::NODE);
    let node_names = NODE_REF_TYPES.map(|(_, name)| crate::atom_cache::put(name));
    let dist_names = DIST_REF_TYPES.map(|(_, name)| crate::atom_cache::put(name));
    let mut hp = HeapReservation::new(p.heap_mut(), sz);
    let mut builder = TermBuilder::new(&mut hp);

    let mut node_references = Term::NIL;
    for node in &table.nodes {
        let mut referrers = Term::NIL;
        for referrer in node.referrers.iter().rev() {
            let mut counts = Term::NIL;
            for (index, &count) in referrer.counts.iter().enumerate() {
                if count != 0 {
                    let count = builder.int_from_u64(count);
                    let pair = builder.tuple2(node_names[index], count);
                    counts = builder.cons(pair, counts);
                }
            }
            let id = match &referrer.id {
                Referrer::Process(id) => builder.tuple2(process, *id),
                Referrer::Port(id) => builder.tuple2(port, *id),
                Referrer::Tuple(a, b) => builder.tuple2(Term::atom(*a), Term::atom(*b)),
                Referrer::Dist(id) => builder.tuple2(dist, *id),
                Referrer::MatchSpec(id) => builder.tuple2(match_spec, *id),
                Referrer::Ets(Ok(name)) => builder.tuple2(ets, Term::atom(*name)),
                Referrer::Ets(Err(tid)) => {
                    let tid = tid.to_term(&mut hp);
                    builder = TermBuilder::new(&mut hp);
                    builder.tuple2(ets, tid)
                }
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

    let mut dist_references = Term::NIL;
    for referred in &table.dists {
        let mut referrers = Term::NIL;
        for referrer in referred.referrers.iter().rev() {
            let mut counts = Term::NIL;
            for (index, &count) in referrer.counts.iter().enumerate() {
                if count != 0 {
                    let count = builder.int_from_u64(count);
                    let pair = builder.tuple2(dist_names[index], count);
                    counts = builder.cons(pair, counts);
                }
            }
            let id = match &referrer.id {
                Referrer::Process(id) => builder.tuple2(process, *id),
                Referrer::Port(id) => builder.tuple2(port, *id),
                Referrer::Tuple(a, b) => builder.tuple2(Term::atom(*a), Term::atom(*b)),
                Referrer::Dist(id) | Referrer::MatchSpec(id) => {
                    let creation = builder.int_from_u64(u64::from(referrer.creation));
                    let node_id = builder.tuple2(*id, creation);
                    builder.tuple2(dist_node, node_id)
                }
                Referrer::Ets(Ok(name)) => builder.tuple2(ets, Term::atom(*name)),
                Referrer::Ets(Err(tid)) => {
                    let tid = tid.to_term(&mut hp);
                    builder = TermBuilder::new(&mut hp);
                    builder.tuple2(ets, tid)
                }
            };
            let entry = builder.tuple2(id, counts);
            referrers = builder.cons(entry, referrers);
        }
        let count = builder.int_from_u64(referred.refc as u64);
        let entry = builder.tuple3(Term::atom(referred.sysname), count, referrers);
        dist_references = builder.cons(entry, dist_references);
    }

    let node_pair = builder.tuple2(crate::atom_cache::put("node_references"), node_references);
    let dist_pair = builder.tuple2(crate::atom_cache::put("dist_references"), dist_references);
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
