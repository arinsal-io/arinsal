//! CPU topology state and system operations.
//!
// Port of erts/emulator/beam/erl_cpu_topology.c.

use crate::natives::bif::erts_bif_prep_error;
use crate::{Process, VmError};
use arinsal_term::{Term, global_atoms};
use std::collections::HashSet;

#[path = "erl_cpu_topology/raw.rs"]
mod raw;
#[cfg(target_os = "linux")]
pub(crate) use raw::TopologyReadGuard;
pub(crate) use raw::{read_topology, write_topology};

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_early_init_cpu_topology), OTP-29.1.1.
pub(crate) fn max_main_threads(no_schedulers: usize) -> usize {
    let configured = arinsal_alloc::cpuinfo::cpu_info().configured;
    if configured == 0 {
        no_schedulers
    } else {
        configured.min(no_schedulers)
    }
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_pre_early_init_cpu_topology and
// erts_early_init_cpu_topology), OTP-29.1.1.
pub(crate) fn reader_groups(no_schedulers: usize) -> usize {
    const ERTS_MAX_READER_GROUPS: usize = 64;
    let limit = arinsal_args::active_emulator_flags()
        .reader_groups_limit
        .unwrap_or(ERTS_MAX_READER_GROUPS);
    let groups = max_main_threads(no_schedulers).min(limit);
    if groups <= 1 { 0 } else { groups }
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_early_init_cpu_topology), OTP-29.1.1.
pub(crate) fn decentralized_counter_groups(no_schedulers: usize) -> usize {
    let limit = arinsal_args::active_emulator_flags()
        .decentralized_counter_groups_limit
        .unwrap_or(crate::db::flxctr::MAX_FLXCTR_GROUPS);
    max_main_threads(no_schedulers).max(1).min(limit)
}

/// `erts_cpu_groups_map_t.array`, with empty buckets marked by logical CPU -1.
// Port of erts/emulator/beam/erl_cpu_topology.c (cpu_group_insert, cpu_groups_lookup), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct CpuGroupsMap {
    groups: usize,
    array: Vec<(i32, i32)>,
}

impl CpuGroupsMap {
    fn new(groups: usize, rows: Vec<(i32, i32)>) -> Self {
        let size = 2 * rows.len() + 1;
        let mut array = vec![(-1, -1); size];
        for (logical, group) in rows {
            let mut ix = logical as usize % size;
            while array[ix].0 >= 0 {
                ix = (ix + 1) % size;
            }
            array[ix] = (logical, group);
        }
        Self { groups, array }
    }

    /// Resolve a scheduler's group from its logical CPU or its unbound scheduler number.
    pub(crate) fn lookup(&self, no: usize, logical: Option<usize>) -> Option<usize> {
        if self.groups == 0 {
            return None;
        }
        let Some(logical) = logical else {
            return Some((no - 1) % self.groups);
        };
        let size = self.array.len();
        let start = logical % size;
        let mut ix = start;
        loop {
            let (cpu, group) = self.array[ix];
            if cpu == logical as i32 {
                return Some(group as usize);
            }
            ix = (ix + 1) % size;
            assert_ne!(
                ix, start,
                "logical CPU {logical} not found in CPU groups map"
            );
        }
    }

    /// The nonempty buckets in the order returned by `get_cpu_groups_map`.
    pub(crate) fn pairs(&self) -> Vec<(i32, i32)> {
        self.array
            .iter()
            .copied()
            .filter(|(cpu, _)| *cpu >= 0)
            .collect()
    }
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_get_decentralized_counter_groups_map,
// get_cpu_groups_map), OTP-29.1.1.
pub(super) fn decentralized_counter_groups_map(process: &mut Process) -> Term {
    let pairs = read_topology().decentralized_counter_groups_map.pairs();
    super::sys::cpu_groups_term(process, pairs)
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_get_reader_groups_map,
// get_cpu_groups_map), OTP-29.1.1.
pub(super) fn reader_groups_map(process: &mut Process) -> Term {
    let pairs = read_topology().reader_groups_map.pairs();
    super::sys::cpu_groups_term(process, pairs)
}

/// `ErtsCpuRelation` of `scheduler2cpu_map`: the CPU a scheduler should bind to and the one
/// it is bound to, `None` for unbound (`-1`).
// Port of erts/emulator/beam/erl_cpu_topology.c (scheduler2cpu_map), OTP-29.1.1.
#[derive(Clone, Copy, Default)]
pub(crate) struct ErtsCpuRelation {
    pub(crate) bind_id: Option<usize>,
    pub(crate) bound_id: Option<usize>,
}

/// The static state of erl_cpu_topology.c that `cpuinfo_rwmtx` protects.
pub(crate) struct CpuTopologyData {
    user_cpudata: Option<arinsal_etf::OwnedTerm>,
    system_cpudata: Vec<arinsal_alloc::cpuinfo::CpuTopologyEntry>,
    cpu_bind_order: CpuBindOrder,
    /// `scheduler2cpu_map`, indexed by scheduler number - 1.
    pub(crate) scheduler2cpu_map: Vec<ErtsCpuRelation>,
    /// `reader_groups_map`.
    pub(crate) reader_groups_map: CpuGroupsMap,
    /// `decentralized_counter_groups_map`.
    pub(crate) decentralized_counter_groups_map: CpuGroupsMap,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CpuBindOrder {
    Spread,
    ProcessorSpread,
    ThreadSpread,
    ThreadNoNodeProcessorSpread,
    NoNodeProcessorSpread,
    NoNodeThreadSpread,
    NoSpread,
    None,
}

impl CpuBindOrder {
    fn from_config(value: &str) -> Option<Self> {
        match value {
            "u" => Some(Self::None),
            "db" | "default_bind" | "tnnps" | "thread_no_node_processor_spread" => {
                Some(Self::ThreadNoNodeProcessorSpread)
            }
            "s" | "spread" => Some(Self::Spread),
            "ps" | "processor_spread" => Some(Self::ProcessorSpread),
            "ts" | "thread_spread" => Some(Self::ThreadSpread),
            "nnps" | "no_node_processor_spread" => Some(Self::NoNodeProcessorSpread),
            "nnts" | "no_node_thread_spread" => Some(Self::NoNodeThreadSpread),
            "ns" | "no_spread" => Some(Self::NoSpread),
            _ => None,
        }
    }

    #[cfg(target_os = "linux")]
    fn from_system_flag(value: &str) -> Option<Self> {
        match value {
            "unbound" => Some(Self::None),
            _ => Self::from_config(value),
        }
    }

    fn is_unbound(self) -> bool {
        self == Self::None
    }

    fn sort_name(self) -> &'static str {
        match self {
            Self::Spread => "spread",
            Self::ProcessorSpread => "processor_spread",
            Self::ThreadSpread => "thread_spread",
            Self::ThreadNoNodeProcessorSpread => "thread_no_node_processor_spread",
            Self::NoNodeProcessorSpread => "no_node_processor_spread",
            Self::NoNodeThreadSpread => "no_node_thread_spread",
            Self::NoSpread => "no_spread",
            Self::None => "unbound",
        }
    }
}

/// Captures the detected topology and startup bind order before creating the scheduler data.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_early_init_cpu_topology,
// erts_init_scheduler_bind_type), OTP-29.1.1.
pub(crate) fn erts_early_init_cpu_topology() {
    let bind_order = arinsal_args::active_scheduler_options()
        .0
        .bind_type
        .as_deref()
        .and_then(CpuBindOrder::from_config)
        .unwrap_or(CpuBindOrder::None);
    raw::init_topology_data(CpuTopologyData {
        user_cpudata: None,
        system_cpudata: arinsal_alloc::cpuinfo::cpu_topology().to_vec(),
        cpu_bind_order: bind_order,
        scheduler2cpu_map: Vec::new(),
        reader_groups_map: CpuGroupsMap::default(),
        decentralized_counter_groups_map: CpuGroupsMap::default(),
    });
}

/// Applies the startup `+sbt` bind order to the scheduler threads, which the scheduler
/// start then binds on their first `erts_sched_check_cpu_bind`.
// Port of erts/emulator/beam/erl_cpu_topology.c:1725 (erts_init_cpu_topology: with a bind
// order other than NONE, `write_schedulers_bind_change` and
// `erts_sched_notify_check_cpu_bind`), OTP-29.1.1.
pub(crate) fn erts_init_cpu_topology(scheduler: &crate::Scheduler) -> Result<(), VmError> {
    raw::init_cpuinfo_rwmtx();
    let mut data = write_topology();
    data.scheduler2cpu_map = vec![ErtsCpuRelation::default(); scheduler.worker_count()];
    data.reader_groups_map = make_cpu_groups_map(
        reader_groups(scheduler.worker_count()),
        data.user_cpudata.as_ref(),
        &data.system_cpudata,
    )
    .map_err(|_| VmError::Unsupported("invalid cpu topology".into()))?;
    data.decentralized_counter_groups_map = make_cpu_groups_map(
        crate::db::flxctr::decentralized_counter_groups(),
        data.user_cpudata.as_ref(),
        &data.system_cpudata,
    )
    .map_err(|_| VmError::Unsupported("invalid cpu topology".into()))?;
    if data.cpu_bind_order.is_unbound() {
        return Ok(());
    }
    let Some(bindings) =
        scheduler_bindings_for_order(&data, data.cpu_bind_order, scheduler.worker_count())
    else {
        return Ok(());
    };
    write_schedulers_bind_change(&mut data, &bindings);
    drop(data);
    scheduler.erts_sched_notify_check_cpu_bind();
    Ok(())
}

/// Stores each scheduler's new bind target under the write lock of `cpuinfo_rwmtx`.
// Port of erts/emulator/beam/erl_cpu_topology.c (write_schedulers_bind_change), OTP-29.1.1.
fn write_schedulers_bind_change(data: &mut CpuTopologyData, bindings: &[Option<usize>]) {
    debug_assert_eq!(bindings.len(), data.scheduler2cpu_map.len());
    for (relation, &bind_id) in data.scheduler2cpu_map.iter_mut().zip(bindings) {
        relation.bind_id = bind_id;
    }
}

pub(super) fn user_cpudata() -> Option<arinsal_etf::OwnedTerm> {
    read_topology().user_cpudata.clone()
}

#[cfg(not(target_os = "linux"))]
pub(super) fn system_cpudata() -> Vec<arinsal_alloc::cpuinfo::CpuTopologyEntry> {
    read_topology().system_cpudata.clone()
}

pub(super) fn scheduler_bind_type() -> &'static str {
    read_topology().cpu_bind_order.sort_name()
}

#[cfg(target_os = "linux")]
pub(super) fn used_cpudata() -> Vec<arinsal_alloc::cpuinfo::CpuTopologyEntry> {
    let data = read_topology();
    data.user_cpudata
        .as_ref()
        .map(topology_bind_entries)
        .unwrap_or_else(|| data.system_cpudata.clone())
}

/// `erts_get_cpu_topology_term` for the `used`, `defined`, and `detected` selectors.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_get_cpu_topology_term,
// get_cpu_topology_term), OTP-29.1.1.
pub(crate) fn system_info_topology_item(process: &mut Process, selector: Term) -> Option<Term> {
    if selector
        .as_atom()
        .and_then(|atom| global_atoms().text(atom))
        == Some("cpu_topology")
    {
        return Some(get_used_cpu_topology_term(process));
    }
    let owned = arinsal_term::to_owned(selector).ok()?;
    let arinsal_etf::OwnedTerm::Tuple(parts) = &owned else {
        return None;
    };
    let [
        arinsal_etf::OwnedTerm::Atom(name),
        arinsal_etf::OwnedTerm::Atom(kind),
    ] = parts.as_slice()
    else {
        return None;
    };
    match (name.as_str(), kind.as_str()) {
        ("cpu_topology", "detected") => Some(get_detected_cpu_topology_term(process)),
        ("cpu_topology", "defined") => Some(get_defined_cpu_topology_term(process)),
        ("cpu_topology", "used") => Some(get_used_cpu_topology_term(process)),
        ("cpu_topology", _) => Some(erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG)),
        _ => None,
    }
}

fn get_used_cpu_topology_term(process: &mut Process) -> Term {
    let data = read_topology();
    get_used_cpu_topology_term_locked(process, &data)
}

fn get_used_cpu_topology_term_locked(process: &mut Process, data: &CpuTopologyData) -> Term {
    match &data.user_cpudata {
        Some(topology) => arinsal_term::from_owned(
            topology,
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .unwrap_or_else(|_| erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG)),
        None => topology_term(process, &data.system_cpudata),
    }
}

fn get_defined_cpu_topology_term(process: &mut Process) -> Term {
    let data = read_topology();
    match &data.user_cpudata {
        Some(topology) => arinsal_term::from_owned(
            topology,
            &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
        )
        .unwrap_or_else(|_| erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG)),
        None => Term::atom(arinsal_term::atoms::UNDEFINED),
    }
}

fn get_detected_cpu_topology_term(process: &mut Process) -> Term {
    let data = read_topology();
    topology_term(process, &data.system_cpudata)
}

// Port of erts/emulator/beam/erl_cpu_topology.c (bld_topology_term), OTP-29.1.1.
fn topology_term(
    process: &mut Process,
    entries: &[arinsal_alloc::cpuinfo::CpuTopologyEntry],
) -> Term {
    use arinsal_etf::OwnedTerm as O;
    if entries.is_empty() {
        return Term::atom(arinsal_term::atoms::UNDEFINED);
    }
    fn level(entry: &arinsal_alloc::cpuinfo::CpuTopologyEntry, depth: usize) -> i32 {
        match depth {
            0 => entry.node,
            1 => entry.processor,
            2 => entry.processor_node,
            3 => entry.core,
            4 => entry.thread,
            _ => entry.logical,
        }
    }
    fn format(
        entries: &[arinsal_alloc::cpuinfo::CpuTopologyEntry],
        depth: usize,
        first: bool,
    ) -> Vec<O> {
        if entries.is_empty() {
            return Vec::new();
        }
        if depth == 5 {
            return vec![O::Tuple(vec![
                O::Atom("logical".to_owned()),
                O::Int(i64::from(entries[0].logical)),
            ])];
        }
        let mut output = Vec::new();
        let mut start = 0;
        while start < entries.len() {
            let value = level(&entries[start], depth);
            let mut end = start + 1;
            while end < entries.len() && level(&entries[end], depth) == value {
                end += 1;
            }
            let group = &entries[start..end];
            if start == 0 && end == entries.len() && value == -1 {
                return format(group, depth + 1, true);
            }
            if start == 0 && end == entries.len() && first && depth != 1 && depth != 2 {
                return format(group, depth + 1, true);
            }
            let children = format(group, depth + 1, true);
            let tag = match depth {
                0 | 2 => "node",
                1 => "processor",
                3 => "core",
                _ => "thread",
            };
            if depth == 0 && value == -1 {
                output.extend(children);
            } else {
                let children = match children.as_slice() {
                    [only] => only.clone(),
                    _ => O::List {
                        elems: children,
                        tail: Box::new(O::Nil),
                    },
                };
                output.push(O::Tuple(vec![O::Atom(tag.to_owned()), children]));
            }
            start = end;
        }
        output
    }
    let owned = O::List {
        elems: format(entries, 0, true),
        tail: Box::new(O::Nil),
    };
    arinsal_term::from_owned(
        &owned,
        &mut arinsal_term::ProcessHeapHandle(&mut process.heap),
    )
    .unwrap_or_else(|_| erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG))
}

/// `erts_set_cpu_topology`: replaces `user_cpudata` under `cpuinfo_rwmtx`.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_set_cpu_topology), OTP-29.1.1.
pub(crate) fn set_cpu_topology(process: &mut Process, value: Term) -> Term {
    let Ok(scheduler) = process.runtime().scheduler() else {
        return erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG);
    };
    let mut data = write_topology();
    let previous = get_used_cpu_topology_term_locked(process, &data);
    if previous.is_non_value() {
        return previous;
    }
    let new = if value == Term::atom(arinsal_term::atoms::UNDEFINED) {
        None
    } else {
        let Ok(owned) = arinsal_term::to_owned(value) else {
            return erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG);
        };
        if !valid_cpu_topology(&owned) {
            return erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG);
        }
        Some(canonical_cpu_topology(owned))
    };
    let Ok(reader_groups_map) = make_cpu_groups_map(
        reader_groups(scheduler.worker_count()),
        new.as_ref(),
        &data.system_cpudata,
    ) else {
        return erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG);
    };
    let Ok(decentralized_counter_groups_map) = make_cpu_groups_map(
        crate::db::flxctr::decentralized_counter_groups(),
        new.as_ref(),
        &data.system_cpudata,
    ) else {
        return erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG);
    };
    data.user_cpudata = new;
    data.reader_groups_map = reader_groups_map;
    data.decentralized_counter_groups_map = decentralized_counter_groups_map;
    let bindings = scheduler_bindings(&data, scheduler.worker_count());
    write_schedulers_bind_change(&mut data, &bindings);
    drop(data);
    scheduler.erts_sched_notify_check_cpu_bind();
    previous
}

/// `erts_bind_schedulers`: updates the protected bind order and scheduler CPU map.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_bind_schedulers), OTP-29.1.1.
pub(crate) fn bind_schedulers(process: &mut Process, value: Term) -> Term {
    #[cfg(target_os = "linux")]
    {
        const NAMES: &[&str] = &[
            "default_bind",
            "spread",
            "processor_spread",
            "thread_spread",
            "thread_no_node_processor_spread",
            "no_node_processor_spread",
            "no_node_thread_spread",
            "no_spread",
            "unbound",
        ];
        let Some(name) = super::sys::atom_name(value).filter(|name| NAMES.contains(name)) else {
            return erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG);
        };
        let order = CpuBindOrder::from_system_flag(name).expect("validated scheduler bind type");
        let runtime = process.runtime();
        let Ok(scheduler) = runtime.scheduler() else {
            return erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG);
        };
        let mut data = write_topology();
        let old = data.cpu_bind_order;
        let Some(bindings) = scheduler_bindings_for_order(&data, order, scheduler.worker_count())
        else {
            return erts_bif_prep_error(process, arinsal_term::exc::EXC_BADARG);
        };
        write_schedulers_bind_change(&mut data, &bindings);
        data.cpu_bind_order = order;
        drop(data);
        scheduler.erts_sched_notify_check_cpu_bind();
        crate::atom_cache::put(old.sort_name())
    }
    #[cfg(not(target_os = "linux"))]
    {
        if value == crate::atom_cache::put("unbound") {
            crate::atom_cache::put("unbound")
        } else {
            erts_bif_prep_error(process, arinsal_term::exc::EXC_NOTSUP)
        }
    }
}

fn scheduler_bindings(data: &CpuTopologyData, workers: usize) -> Vec<Option<usize>> {
    scheduler_bindings_for_order(data, data.cpu_bind_order, workers)
        .expect("stored cpu_bind_order and topology produce a scheduler map")
}

// Port of erts/emulator/beam/erl_cpu_topology.c (make_cpu_groups_map), OTP-29.1.1.
fn make_cpu_groups_map(
    groups: usize,
    user_cpudata: Option<&arinsal_etf::OwnedTerm>,
    system_cpudata: &[arinsal_alloc::cpuinfo::CpuTopologyEntry],
) -> Result<CpuGroupsMap, u64> {
    if groups == 0 {
        return Ok(CpuGroupsMap::default());
    }
    let entries = user_cpudata.map(topology_bind_entries);
    let sorted = arinsal_alloc::cpuinfo::cpu_bind_ordered_entries(
        entries.as_deref().unwrap_or(system_cpudata),
        "no_spread",
    )
    .expect("no_spread is a CPU bind order");
    let rows = sorted
        .into_iter()
        .filter(|entry| {
            #[cfg(target_os = "linux")]
            {
                arinsal_alloc::cpuinfo::available_cpu_ids().contains(&(entry.logical as usize))
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = entry;
                true
            }
        })
        .map(|entry| super::sys::AvailableCpu {
            level: [
                entry.node,
                entry.processor,
                entry.processor_node,
                entry.core,
                entry.thread,
                entry.logical,
            ],
        })
        .collect();
    super::sys::assign_cpu_groups(rows, groups).map(|rows| CpuGroupsMap::new(groups, rows))
}

fn scheduler_bindings_for_order(
    data: &CpuTopologyData,
    order: CpuBindOrder,
    workers: usize,
) -> Option<Vec<Option<usize>>> {
    if order.is_unbound() {
        return Some(vec![None; workers]);
    }
    let entries = data
        .user_cpudata
        .as_ref()
        .map(topology_bind_entries)
        .unwrap_or_else(|| data.system_cpudata.clone());
    let sorted = arinsal_alloc::cpuinfo::cpu_bind_ordered_entries(&entries, order.sort_name())?;
    let available = arinsal_alloc::cpuinfo::available_cpu_ids();
    let cpus = sorted
        .into_iter()
        .filter(|entry| {
            usize::try_from(entry.logical)
                .ok()
                .is_some_and(|cpu| available.contains(&cpu))
        })
        .map(|entry| Some(entry.logical as usize))
        .collect::<Vec<_>>();
    if cpus.is_empty() {
        return None;
    }
    Some(
        (0..workers)
            .map(|index| cpus.get(index).copied().flatten())
            .collect(),
    )
}

fn topology_bind_entries(
    topology: &arinsal_etf::OwnedTerm,
) -> Vec<arinsal_alloc::cpuinfo::CpuTopologyEntry> {
    use arinsal_alloc::cpuinfo::CpuTopologyEntry;
    use arinsal_etf::OwnedTerm as O;

    fn children(term: &O) -> Vec<&O> {
        match term {
            O::List { elems, tail } if matches!(tail.as_ref(), O::Nil) => elems.iter().collect(),
            term => vec![term],
        }
    }

    fn append(
        siblings: &[&O],
        parent: &str,
        inherited: CpuTopologyEntry,
        entries: &mut Vec<CpuTopologyEntry>,
    ) {
        for (index, term) in siblings.iter().enumerate() {
            let O::Tuple(fields) = term else { continue };
            let (Some(O::Atom(tag)), Some(child)) = (fields.first(), fields.last()) else {
                continue;
            };
            let mut entry = inherited;
            let Ok(id) = i32::try_from(index) else {
                continue;
            };
            match tag.as_str() {
                "node" if parent == "processor" => entry.processor_node = id,
                "node" => entry.node = id,
                "processor" => entry.processor = id,
                "core" => entry.core = id,
                "thread" => entry.thread = id,
                "logical" => {
                    let O::Int(logical) = child else { continue };
                    let Ok(logical) = i32::try_from(*logical) else {
                        continue;
                    };
                    entry.logical = logical;
                    entries.push(entry);
                    continue;
                }
                _ => continue,
            }
            append(&children(child), tag, entry, entries);
        }
    }

    let O::List { elems, tail } = topology else {
        return Vec::new();
    };
    if !matches!(tail.as_ref(), O::Nil) {
        return Vec::new();
    }
    let mut entries = Vec::new();
    let empty = CpuTopologyEntry {
        node: -1,
        processor: -1,
        processor_node: -1,
        core: -1,
        thread: -1,
        logical: -1,
    };
    append(
        &elems.iter().collect::<Vec<_>>(),
        "root",
        empty,
        &mut entries,
    );
    entries
}

fn canonical_cpu_topology(topology: arinsal_etf::OwnedTerm) -> arinsal_etf::OwnedTerm {
    use arinsal_etf::OwnedTerm as O;

    fn node(term: &O) -> O {
        let O::Tuple(fields) = term else {
            return term.clone();
        };
        let (tag, child) = match fields.as_slice() {
            [O::Atom(tag), child] => (tag.as_str(), child),
            [O::Atom(tag), O::Nil, child] => (tag.as_str(), child),
            _ => return term.clone(),
        };
        let children = match child {
            O::List { elems, tail } if matches!(tail.as_ref(), O::Nil) => O::List {
                elems: elems.iter().map(node).collect(),
                tail: Box::new(O::Nil),
            },
            child => node(child),
        };
        let children = match &children {
            O::Tuple(fields) if matches!(fields.first(), Some(O::Atom(name)) if name == "core" || name == "thread") => {
                fields.get(1).cloned().unwrap_or(O::Nil)
            }
            O::List { elems, tail } if elems.len() == 1 && matches!(tail.as_ref(), O::Nil) => {
                match &elems[0] {
                    O::Tuple(fields) if matches!(fields.first(), Some(O::Atom(name)) if name == "core" || name == "thread") => {
                        fields.get(1).cloned().unwrap_or(O::Nil)
                    }
                    _ => O::List {
                        elems: elems.clone(),
                        tail: tail.clone(),
                    },
                }
            }
            _ => children,
        };
        O::Tuple(vec![O::Atom(tag.into()), children])
    }

    match &topology {
        O::List { elems, tail } => O::List {
            elems: elems.iter().map(node).collect(),
            tail: tail.clone(),
        },
        _ => topology,
    }
}

fn valid_cpu_topology(topology: &arinsal_etf::OwnedTerm) -> bool {
    use arinsal_etf::OwnedTerm;

    let OwnedTerm::List { elems, tail } = topology else {
        return false;
    };
    if !matches!(tail.as_ref(), OwnedTerm::Nil) || elems.is_empty() {
        return false;
    }
    fn visit(node: &OwnedTerm, parent: &str, logical_ids: &mut HashSet<i64>) -> bool {
        let OwnedTerm::Tuple(fields) = node else {
            return false;
        };
        let (tag, child) = match fields.as_slice() {
            [OwnedTerm::Atom(tag), child] => (tag.as_str(), child),
            [OwnedTerm::Atom(tag), OwnedTerm::Nil, child] => (tag.as_str(), child),
            _ => return false,
        };
        let allowed = matches!(
            (parent, tag),
            ("root", "node" | "processor" | "core" | "thread")
                | ("node", "processor" | "core" | "thread" | "logical")
                | ("processor", "node" | "core" | "thread" | "logical")
                | ("core", "thread" | "logical")
                | ("thread", "logical")
        );
        if !allowed {
            return false;
        }
        if tag == "logical" {
            let OwnedTerm::Int(id) = child else {
                return false;
            };
            return (0..65_536).contains(id) && logical_ids.insert(*id);
        }
        let mut children = Vec::new();
        match child {
            OwnedTerm::List { elems, tail } if matches!(tail.as_ref(), OwnedTerm::Nil) => {
                children.extend(elems);
            }
            _ => children.push(child),
        }
        let sibling_tag = children.first().and_then(|child| match child {
            OwnedTerm::Tuple(fields) => fields.first().and_then(|tag| match tag {
                OwnedTerm::Atom(tag) => Some(tag.as_str()),
                _ => None,
            }),
            _ => None,
        });
        !children.is_empty()
            && sibling_tag.is_some()
            && children.into_iter().all(|child| {
                let same_tag = match &child {
                    OwnedTerm::Tuple(fields) => matches!(fields.first(), Some(OwnedTerm::Atom(child_tag)) if Some(child_tag.as_str()) == sibling_tag),
                    _ => false,
                };
                same_tag && visit(child, tag, logical_ids)
            })
    }
    let mut logical_ids = HashSet::new();
    elems
        .iter()
        .all(|node| visit(node, "root", &mut logical_ids))
        && !logical_ids.is_empty()
}
