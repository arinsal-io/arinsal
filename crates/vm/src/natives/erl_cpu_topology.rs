//! CPU topology state and system operations.
//!
// Port of erts/emulator/beam/erl_cpu_topology.c.

use crate::VmError;
use crate::natives::bif::erts_bif_prep_error;
use arinsal_alloc::cpuinfo::CpuTopologyEntry;
use arinsal_term::raw::{Cons, Tuple, Tuple2};
use arinsal_term::{
    HeapAlloc, HeapReservation, ProcessHeapHandle, Term, TermBuilder, atoms, global_atoms,
};

#[path = "erl_cpu_topology/raw.rs"]
mod raw;
#[cfg(target_os = "linux")]
pub(crate) use raw::TopologyReadGuard;
pub(crate) use raw::{read_topology, write_topology};

pub(crate) use raw::topology_counts;

/// `ERTS_MAX_READER_GROUPS` (erl_cpu_topology.c).
const ERTS_MAX_READER_GROUPS: usize = 64;

/// What `erts_pre_early_init_cpu_topology` gives `early_init`: the created `cpuinfo`, which
/// `erts_early_init_cpu_topology` takes over, the group limits, and the logical processor
/// counts.
pub struct ErtsPreEarlyCpuTopology {
    /// `cpuinfo`, until `erts_early_init_cpu_topology` stores it in [`CpuTopologyData`].
    pub(crate) cpuinfo: arinsal_alloc::cpuinfo::ErtsCpuInfo,
    /// `*max_dcg_p`.
    pub max_decentralized_counter_groups: usize,
    /// `*max_rg_p`.
    pub max_reader_groups: usize,
    /// `*conf_p`, `*onln_p`, `*avail_p`, `*quota_p`.
    pub cpus: EarlyCpuCounts,
}

/// Creates `cpuinfo` and reads the logical processor counts, before the emulator arguments.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_pre_early_init_cpu_topology,
// get_logical_processors), OTP-29.1.1.
pub fn erts_pre_early_init_cpu_topology() -> ErtsPreEarlyCpuTopology {
    let cpuinfo = arinsal_alloc::cpuinfo::ErtsCpuInfo::erts_cpu_info_create();
    let cpus = get_logical_processors(&cpuinfo);
    ErtsPreEarlyCpuTopology {
        cpuinfo,
        max_decentralized_counter_groups: crate::db::flxctr::MAX_FLXCTR_GROUPS,
        max_reader_groups: ERTS_MAX_READER_GROUPS,
        cpus,
    }
}

// Port of erts/emulator/beam/erl_cpu_topology.c (get_logical_processors), OTP-29.1.1.
fn get_logical_processors(cpuinfo: &arinsal_alloc::cpuinfo::ErtsCpuInfo) -> EarlyCpuCounts {
    EarlyCpuCounts {
        ncpu: cpuinfo.erts_get_cpu_configured(),
        ncpuonln: cpuinfo.erts_get_cpu_online(),
        ncpuavail: cpuinfo.erts_get_cpu_available(),
        ncpuquota: cpuinfo.erts_get_cpu_quota(),
    }
}

/// `erts_get_logical_processors`: the counts under the read lock of `cpuinfo_rwmtx`.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_get_logical_processors), OTP-29.1.1.
pub(crate) fn erts_get_logical_processors() -> EarlyCpuCounts {
    get_logical_processors(&read_topology().cpuinfo)
}

/// The logical processor counts `erts_pre_early_init_cpu_topology` gives `early_init`
/// (`ncpu`, `ncpuonln`, `ncpuavail`, `ncpuquota`); each is `-ENOTSUP` when unknown.
// Port of erts/emulator/beam/erl_init.c (early_init: ncpu, ncpuonln, ncpuavail, ncpuquota),
// OTP-29.1.1.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EarlyCpuCounts {
    /// `ncpu`: configured logical processors.
    pub ncpu: i32,
    /// `ncpuonln`: online logical processors.
    pub ncpuonln: i32,
    /// `ncpuavail`: processors in the affinity set.
    pub ncpuavail: i32,
    /// `ncpuquota`: the cgroup CPU quota.
    pub ncpuquota: i32,
}

impl EarlyCpuCounts {
    /// `(no_schedulers, no_schedulers_online)` before any `-S`/`-SP`.
    // Port of erts/emulator/beam/erl_init.c:848-860 (early_init), OTP-29.1.1.
    pub fn no_schedulers(&self) -> (usize, usize) {
        let no_schedulers = if self.ncpu > 0 { self.ncpu } else { 1 };
        let no_schedulers_online = if self.ncpuavail > 0 {
            if self.ncpuquota > 0 {
                self.ncpuquota.min(self.ncpuavail)
            } else {
                self.ncpuavail
            }
        } else if self.ncpuonln > 0 {
            self.ncpuonln
        } else {
            no_schedulers
        };
        (no_schedulers as usize, no_schedulers_online as usize)
    }
}

/// `max_main_threads`, `reader_groups` and `decentralized_counter_groups`: the statics
/// `erts_early_init_cpu_topology` sets once.
// Port of erts/emulator/beam/erl_cpu_topology.c (max_main_threads, reader_groups,
// decentralized_counter_groups), OTP-29.1.1.
#[derive(Clone, Copy, Debug)]
pub(crate) struct EarlyTopologyCounts {
    pub(crate) max_main_threads: usize,
    pub(crate) reader_groups: usize,
    pub(crate) decentralized_counter_groups: usize,
}

/// `erts_cpu_groups_map_t.array`, with empty buckets marked by logical CPU -1.
// Port of erts/emulator/beam/erl_cpu_topology.c (cpu_group_insert, cpu_groups_lookup), OTP-29.1.1.
#[derive(Default)]
pub(crate) struct CpuGroupsMap {
    groups: usize,
    logical_processors: usize,
    array: Vec<(i32, i32)>,
}

impl CpuGroupsMap {
    fn new(groups: usize, rows: Vec<(i32, i32)>) -> Self {
        let logical_processors = rows.len();
        let size = 2 * logical_processors + 1;
        let mut array = vec![(-1, -1); size];
        for (logical, group) in rows {
            let mut ix = logical as usize % size;
            while array[ix].0 >= 0 {
                ix = (ix + 1) % size;
            }
            array[ix] = (logical, group);
        }
        Self {
            groups,
            logical_processors,
            array,
        }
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
}

// Port of erts/emulator/beam/erl_cpu_topology.c (get_cpu_groups_map), OTP-29.1.1.
fn get_cpu_groups_map(p: &mut crate::CP<'_>, map: &CpuGroupsMap, offset: i32) -> Term {
    if map.logical_processors == 0 {
        return Term::NIL;
    }
    let words = map.logical_processors * (2 + 3);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let mut block = HeapReservation::new(&mut heap, words);
    let mut builder = TermBuilder::new(&mut block);
    let mut res = Term::NIL;
    for &(logical, group) in map.array.iter().rev() {
        if logical >= 0 {
            let tuple = builder.tuple2(
                Term::make_small(i64::from(logical)),
                Term::make_small(i64::from(group + offset)),
            );
            res = builder.cons(tuple, res);
        }
    }
    debug_assert_eq!(block.cursor(), block.limit());
    res
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_get_decentralized_counter_groups_map,
// get_cpu_groups_map), OTP-29.1.1.
pub(super) fn decentralized_counter_groups_map(p: &mut crate::CP<'_>) -> Term {
    let data = read_topology();
    get_cpu_groups_map(p, &data.decentralized_counter_groups_map, 1)
}

// Port of erts/emulator/beam/erl_cpu_topology.c:1834 (erts_debug_reader_groups_map), OTP-29.1.1.
pub(crate) fn erts_debug_reader_groups_map(p: &mut crate::CP<'_>, groups: i64) -> Term {
    let map = {
        let data = read_topology();
        make_cpu_groups_map(
            groups as usize,
            data.user_cpudata.as_deref(),
            &data.system_cpudata,
            &data.cpuinfo,
            true,
        )
    };
    let Some(map) = map else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    get_cpu_groups_map(p, &map, 1)
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_get_reader_groups_map,
// get_cpu_groups_map), OTP-29.1.1.
pub(super) fn reader_groups_map(p: &mut crate::CP<'_>) -> Term {
    let data = read_topology();
    get_cpu_groups_map(p, &data.reader_groups_map, 1)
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
    /// `static erts_cpu_info_t *cpuinfo`.
    pub(crate) cpuinfo: arinsal_alloc::cpuinfo::ErtsCpuInfo,
    user_cpudata: Option<Vec<CpuTopologyEntry>>,
    system_cpudata: Vec<CpuTopologyEntry>,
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
    #[cfg(target_os = "linux")]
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

/// Updates `cpuinfo` (reading the topology unless `+sct`/`+srct` skip it), captures the
/// detected topology and startup bind order, and sets the main thread and group counts.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_early_init_cpu_topology,
// erts_init_scheduler_bind_type), OTP-29.1.1.
pub(crate) fn erts_early_init_cpu_topology(
    mut cpuinfo: arinsal_alloc::cpuinfo::ErtsCpuInfo,
    no_schedulers: usize,
    max_reader_groups: usize,
    max_decentralized_counter_groups: usize,
    skip_read_topology: bool,
) -> EarlyTopologyCounts {
    cpuinfo.erts_cpu_info_update(skip_read_topology);
    let mut system_cpudata = cpuinfo.erts_get_cpu_topology().to_vec();
    if system_cpudata.is_empty() || !verify_topology(&mut system_cpudata) {
        system_cpudata = Vec::new();
    }
    let configured = cpuinfo.erts_get_cpu_configured();
    let max_main_threads = match usize::try_from(configured) {
        Ok(configured) if configured <= no_schedulers => configured,
        _ => no_schedulers,
    };
    let mut decentralized_counter_groups = max_main_threads;
    if decentralized_counter_groups <= 1 || max_decentralized_counter_groups <= 1 {
        decentralized_counter_groups = 1;
    }
    decentralized_counter_groups =
        decentralized_counter_groups.min(max_decentralized_counter_groups);
    let mut reader_groups = max_main_threads;
    if reader_groups <= 1 || max_reader_groups <= 1 {
        reader_groups = 0;
    }
    reader_groups = reader_groups.min(max_reader_groups);
    let counts = EarlyTopologyCounts {
        max_main_threads,
        reader_groups,
        decentralized_counter_groups,
    };
    raw::init_topology_data(
        counts,
        CpuTopologyData {
            cpuinfo,
            user_cpudata: None,
            system_cpudata,
            cpu_bind_order: CpuBindOrder::None,
            scheduler2cpu_map: Vec::new(),
            reader_groups_map: CpuGroupsMap::default(),
            decentralized_counter_groups_map: CpuGroupsMap::default(),
        },
    );
    counts
}

/// `erts_init_scheduler_bind_type_string(how)` (`-sbt`, `-stbt`): the bind order after
/// `erts_early_init_cpu_topology`, or the error text erl_start reports.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_init_scheduler_bind_type_string),
// OTP-29.1.1.
pub(crate) fn erts_init_scheduler_bind_type_string(how: &str) -> Result<(), &'static str> {
    let order = match how {
        "u" => CpuBindOrder::None,
        "db" | "tnnps" => CpuBindOrder::ThreadNoNodeProcessorSpread,
        "s" => CpuBindOrder::Spread,
        "ps" => CpuBindOrder::ProcessorSpread,
        "ts" => CpuBindOrder::ThreadSpread,
        "nnps" => CpuBindOrder::NoNodeProcessorSpread,
        "nnts" => CpuBindOrder::NoNodeThreadSpread,
        "ns" => CpuBindOrder::NoSpread,
        _ => return Err("invalid type"),
    };
    // erts_bind_to_cpu(cpuinfo, -1) is -ENOTSUP without an affinity API (no
    // sched_setaffinity on Darwin): only `u` is accepted there.
    if !cfg!(target_os = "linux") && order != CpuBindOrder::None {
        return Err("not supported");
    }
    raw::with_early_topology_data(|data| {
        if order != CpuBindOrder::None
            && data.user_cpudata.is_none()
            && data.system_cpudata.is_empty()
        {
            return Err("no cpu topology available");
        }
        data.cpu_bind_order = order;
        Ok(())
    })
}

/// `erts_update_cpu_info`: re-reads `cpuinfo`; on a change replaces the detected topology,
/// rebuilds the CPU groups maps and rebinds the schedulers.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_update_cpu_info), OTP-29.1.1.
pub(crate) fn erts_update_cpu_info() -> bool {
    let mut data = write_topology();
    let changed = data.cpuinfo.erts_cpu_info_update(false);
    if !changed {
        return false;
    }
    let mut system_cpudata = data.cpuinfo.erts_get_cpu_topology().to_vec();
    if !system_cpudata.is_empty() && !verify_topology(&mut system_cpudata) {
        system_cpudata = Vec::new();
    }
    data.system_cpudata = system_cpudata;
    update_cpu_groups_maps(&mut data);
    let scheduler = crate::erl_process::erts_scheduler_if_started();
    if let Some(scheduler) = scheduler {
        let bindings = scheduler_bindings(&data, scheduler.worker_count());
        write_schedulers_bind_change(&mut data, &bindings);
    }
    drop(data);
    if let Some(scheduler) = scheduler {
        scheduler.erts_sched_notify_check_cpu_bind();
    }
    true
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
    let counts = topology_counts();
    data.reader_groups_map = make_cpu_groups_map(
        counts.reader_groups,
        data.user_cpudata.as_deref(),
        &data.system_cpudata,
        &data.cpuinfo,
        false,
    )
    .ok_or_else(|| VmError::Unsupported("invalid cpu topology".into()))?;
    data.decentralized_counter_groups_map = make_cpu_groups_map(
        counts.decentralized_counter_groups,
        data.user_cpudata.as_deref(),
        &data.system_cpudata,
        &data.cpuinfo,
        false,
    )
    .ok_or_else(|| VmError::Unsupported("invalid cpu topology".into()))?;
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

pub(super) fn scheduler_bind_type() -> &'static str {
    read_topology().cpu_bind_order.sort_name()
}

// Port of erts/emulator/beam/erl_cpu_topology.c:1481 (create_tmp_cpu_topology_copy), OTP-29.1.1.
pub(super) fn used_cpudata() -> Vec<CpuTopologyEntry> {
    let data = read_topology();
    data.user_cpudata
        .clone()
        .unwrap_or_else(|| data.system_cpudata.clone())
}

/// `erts_get_cpu_topology_term` for the `used`, `defined`, and `detected` selectors.
// Port of erts/emulator/beam/erl_bif_info.c (system_info_1) and
// erts/emulator/beam/erl_cpu_topology.c (erts_get_cpu_topology_term,
// get_cpu_topology_term), OTP-29.1.1.
pub(crate) fn system_info_topology_item(p: &mut crate::CP<'_>, selector: Term) -> Option<Term> {
    if selector
        .as_atom()
        .and_then(|atom| global_atoms().text(atom))
        == Some("cpu_topology")
    {
        return Some(get_used_cpu_topology_term(p));
    }
    let (name, kind) = Tuple2::try_from(selector).ok()?.pair();
    if name.as_atom().and_then(|atom| global_atoms().text(atom)) != Some("cpu_topology") {
        return None;
    }
    match kind.as_atom().and_then(|atom| global_atoms().text(atom)) {
        Some("detected") => Some(get_detected_cpu_topology_term(p)),
        Some("defined") => Some(get_defined_cpu_topology_term(p)),
        Some("used") => Some(get_used_cpu_topology_term(p)),
        _ => Some(erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG)),
    }
}

// Port of erts/emulator/beam/erl_cpu_topology.c (get_cpu_topology_term:
// ERTS_GET_USED_CPU_TOPOLOGY), OTP-29.1.1.
fn get_used_cpu_topology_term(p: &mut crate::CP<'_>) -> Term {
    let data = read_topology();
    get_used_cpu_topology_term_locked(p, &data)
}

fn get_used_cpu_topology_term_locked(p: &mut crate::CP<'_>, data: &CpuTopologyData) -> Term {
    topology_term(
        p,
        data.user_cpudata.as_deref().unwrap_or(&data.system_cpudata),
    )
}

// Port of erts/emulator/beam/erl_cpu_topology.c (get_cpu_topology_term:
// ERTS_GET_DEFINED_CPU_TOPOLOGY), OTP-29.1.1.
fn get_defined_cpu_topology_term(p: &mut crate::CP<'_>) -> Term {
    let data = read_topology();
    match data.user_cpudata.as_deref() {
        Some(entries) => topology_term(p, entries),
        None => Term::atom(atoms::UNDEFINED),
    }
}

// Port of erts/emulator/beam/erl_cpu_topology.c (get_cpu_topology_term:
// ERTS_GET_DETECTED_CPU_TOPOLOGY), OTP-29.1.1.
fn get_detected_cpu_topology_term(p: &mut crate::CP<'_>) -> Term {
    let data = read_topology();
    topology_term(p, &data.system_cpudata)
}

fn topology_level(entry: &CpuTopologyEntry, depth: usize) -> i32 {
    match depth {
        0 => entry.node,
        1 => entry.processor,
        2 => entry.processor_node,
        3 => entry.core,
        4 => entry.thread,
        _ => entry.logical,
    }
}

fn topology_tag_atom(depth: usize) -> Term {
    match depth {
        0 | 2 => crate::atom_cache::put("node"),
        1 => crate::atom_cache::put("processor"),
        3 => crate::atom_cache::put("core"),
        _ => crate::atom_cache::put("thread"),
    }
}

// Pass 1 of two-pass `bld_topology_term` + `erlang:cput_i2e/4` sizing.
fn topology_level_size(entries: &[CpuTopologyEntry], depth: usize, first: bool) -> usize {
    if entries.is_empty() {
        return 0;
    }
    if depth == 5 {
        return 3;
    }
    let value = topology_level(&entries[0], depth);
    let mut end = 1;
    while end < entries.len() && topology_level(&entries[end], depth) == value {
        end += 1;
    }
    let group = &entries[..end];
    let rest = &entries[end..];
    if first && rest.is_empty() && (value == -1 || (depth != 1 && depth != 2)) {
        return topology_level_size(group, depth + 1, true);
    }
    if depth == 0 && value == -1 {
        return topology_level_size(group, 1, true) + topology_level_size(rest, 0, false);
    }
    2 + 3 + topology_level_size(group, depth + 1, true) + topology_level_size(rest, depth, false)
}

// Pass 2 of two-pass `bld_topology_term` + `erlang:cput_i2e/4` writing into the single `HAlloc`.
fn build_topology_level<H: HeapAlloc + ?Sized>(
    builder: &mut TermBuilder<'_, H>,
    entries: &[CpuTopologyEntry],
    depth: usize,
    first: bool,
    list_tail: Term,
) -> Term {
    if entries.is_empty() {
        return list_tail;
    }
    if depth == 5 {
        return builder.tuple2(
            crate::atom_cache::put("logical"),
            Term::make_small(i64::from(entries[0].logical)),
        );
    }
    let value = topology_level(&entries[0], depth);
    let mut end = 1;
    while end < entries.len() && topology_level(&entries[end], depth) == value {
        end += 1;
    }
    let group = &entries[..end];
    let rest = &entries[end..];
    if first && rest.is_empty() && (value == -1 || (depth != 1 && depth != 2)) {
        return build_topology_level(builder, group, depth + 1, true, list_tail);
    }
    if depth == 0 && value == -1 {
        let tail = build_topology_level(builder, rest, 0, false, list_tail);
        return build_topology_level(builder, group, 1, true, tail);
    }
    let tail = build_topology_level(builder, rest, depth, false, list_tail);
    let child = build_topology_level(builder, group, depth + 1, true, Term::NIL);
    let item = builder.tuple2(topology_tag_atom(depth), child);
    builder.cons(item, tail)
}

// Port of erts/emulator/beam/erl_cpu_topology.c (get_cpu_topology_term, bld_topology_term)
// and erts/preloaded/src/erlang.erl (format_cpu_topology, cput_i2e), OTP-29.1.1.
fn topology_term(p: &mut crate::CP<'_>, entries: &[CpuTopologyEntry]) -> Term {
    if entries.is_empty() {
        return Term::atom(atoms::UNDEFINED);
    }
    let hsz = topology_level_size(entries, 0, true);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let mut block = HeapReservation::new(&mut heap, hsz);
    let mut builder = TermBuilder::new(&mut block);
    let res = build_topology_level(&mut builder, entries, 0, true, Term::NIL);
    debug_assert_eq!(block.cursor(), block.limit());
    res
}

/// `erts_set_cpu_topology`: replaces `user_cpudata` under `cpuinfo_rwmtx`.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_set_cpu_topology, verify_topology)
// and erts/preloaded/src/erlang.erl (set_cpu_topology, cput_e2i), OTP-29.1.1.
pub(crate) fn set_cpu_topology(p: &mut crate::CP<'_>, value: Term) -> Term {
    let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    let mut data = write_topology();
    let new = if value == Term::atom(atoms::UNDEFINED) {
        None
    } else {
        let Some(mut entries) = parse_cpu_topology_term(value) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        if !verify_topology(&mut entries) {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        }
        Some(entries)
    };
    let counts = topology_counts();
    let Some(reader_groups_map) = make_cpu_groups_map(
        counts.reader_groups,
        new.as_deref(),
        &data.system_cpudata,
        &data.cpuinfo,
        false,
    ) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    let Some(decentralized_counter_groups_map) = make_cpu_groups_map(
        counts.decentralized_counter_groups,
        new.as_deref(),
        &data.system_cpudata,
        &data.cpuinfo,
        false,
    ) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    let previous = get_used_cpu_topology_term_locked(p, &data);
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
pub(crate) fn bind_schedulers(p: &mut crate::CP<'_>, value: Term) -> Term {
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
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let order = CpuBindOrder::from_system_flag(name).expect("validated scheduler bind type");
        let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let mut data = write_topology();
        let old = data.cpu_bind_order;
        let Some(bindings) = scheduler_bindings_for_order(&data, order, scheduler.worker_count())
        else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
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
            erts_bif_prep_error(p, arinsal_term::exc::EXC_NOTSUP)
        }
    }
}

/// Rebuilds every CPU groups map from the current topology under the write lock.
// Port of erts/emulator/beam/erl_cpu_topology.c (update_cpu_groups_maps), OTP-29.1.1.
fn update_cpu_groups_maps(data: &mut CpuTopologyData) {
    let counts = topology_counts();
    if let Some(map) = make_cpu_groups_map(
        counts.reader_groups,
        data.user_cpudata.as_deref(),
        &data.system_cpudata,
        &data.cpuinfo,
        false,
    ) {
        data.reader_groups_map = map;
    }
    if let Some(map) = make_cpu_groups_map(
        counts.decentralized_counter_groups,
        data.user_cpudata.as_deref(),
        &data.system_cpudata,
        &data.cpuinfo,
        false,
    ) {
        data.decentralized_counter_groups_map = map;
    }
}

fn scheduler_bindings(data: &CpuTopologyData, workers: usize) -> Vec<Option<usize>> {
    scheduler_bindings_for_order(data, data.cpu_bind_order, workers)
        .expect("stored cpu_bind_order and topology produce a scheduler map")
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_avail_cput), OTP-29.1.1.
struct AvailableCpu {
    level: [i32; 6],
}

// Port of erts/emulator/beam/erl_cpu_topology.c:2083 (make_cpu_groups_map), OTP-29.1.1.
fn make_cpu_groups_map(
    groups: usize,
    user_cpudata: Option<&[CpuTopologyEntry]>,
    system_cpudata: &[CpuTopologyEntry],
    cpuinfo: &arinsal_alloc::cpuinfo::ErtsCpuInfo,
    test: bool,
) -> Option<CpuGroupsMap> {
    if groups == 0 {
        return Some(CpuGroupsMap::default());
    }
    let entries = user_cpudata.unwrap_or(system_cpudata);
    if entries.is_empty() {
        return Some(CpuGroupsMap::default());
    }
    let sorted = arinsal_alloc::cpuinfo::cpu_bind_ordered_entries(entries, "no_spread")
        .expect("no_spread is a CPU bind order");
    let rows = sorted
        .into_iter()
        .filter(|entry| test || cpuinfo.erts_is_cpu_available(entry.logical))
        .map(|entry| AvailableCpu {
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
    assign_cpu_groups(rows, groups).map(|rows| CpuGroupsMap::new(groups, rows))
}

// Port of erts/emulator/beam/erl_cpu_topology.c:1907-2237 (make_available_cpu_topology,
// make_cpu_groups_map, sub_levels, write_cpu_groups), OTP-29.1.1.
fn assign_cpu_groups(mut rows: Vec<AvailableCpu>, groups: usize) -> Option<Vec<(i32, i32)>> {
    if rows.is_empty() {
        return Some(Vec::new());
    }
    // Port of make_available_cpu_topology: count changes at each level.
    let mut counts = [-1_i32; 6];
    let mut previous = [-2_i32; 6];
    for row in &mut rows {
        let raw_levels = row.level;
        let mut changed_at = 5;
        for level in 0..5 {
            if previous[level] != raw_levels[level] {
                changed_at = level;
                break;
            }
        }
        for count in counts.iter_mut().skip(changed_at) {
            *count += 1;
        }
        row.level[..5].copy_from_slice(&counts[..5]);
        previous = raw_levels;
    }
    let mut no = counts;
    for count in &mut no {
        *count += 1;
    }

    let spread = (0..4)
        .find(|&level| no[level] as usize > groups)
        .unwrap_or(3);
    let mut assigned = vec![0_i32; rows.len()];
    if no[spread] as usize <= groups {
        let mut cg = -1;
        let mut last = -1;
        for (ix, row) in rows.iter().enumerate() {
            if last != row.level[spread] {
                cg += 1;
                last = row.level[spread];
            }
            assigned[ix] = cg;
        }
    } else {
        // (id, sub_levels, cpu_groups); `tl` is the level above the spread level, -1 for none.
        let tl = spread as isize - 1;
        let toplevels = if spread == 0 {
            1
        } else {
            no[spread - 1] as usize
        };
        let mut counts: Vec<(i32, usize, usize)> = Vec::with_capacity(toplevels);
        if toplevels == 1 {
            counts.push((0, no[spread] as usize, groups));
        } else {
            let tl = tl as usize;
            let mut cgs = groups;
            let cgs_per_tl = cgs / toplevels;
            let mut a = 0;
            for _ in 0..toplevels {
                let id = rows[a].level[tl];
                let mut last = -1;
                let mut sub = 0;
                loop {
                    if last != rows[a].level[spread] {
                        sub += 1;
                        last = rows[a].level[spread];
                    }
                    a += 1;
                    if !(a < rows.len() && id == rows[a].level[tl]) {
                        break;
                    }
                }
                counts.push((id, sub, 0));
            }
            counts.sort_by(|x, y| y.1.cmp(&x.1).then(x.0.cmp(&y.0)));
            for entry in &mut counts {
                if entry.1 < cgs_per_tl {
                    entry.2 = entry.1;
                    cgs -= entry.1;
                } else {
                    entry.2 = cgs_per_tl;
                    cgs -= cgs_per_tl;
                }
            }
            while cgs > 0 {
                let mut progressed = false;
                for entry in &mut counts {
                    if entry.1 == entry.2 {
                        break;
                    }
                    entry.2 += 1;
                    progressed = true;
                    cgs -= 1;
                    if cgs == 0 {
                        break;
                    }
                }
                // The C loop spins forever here; no group can be placed, so it is badarg.
                if !progressed {
                    return None;
                }
            }
            counts.sort_by_key(|entry| entry.0);
        }
        let mut a = 0;
        let mut cg = -1_i32;
        let mut ix = 0;
        while a < rows.len() {
            let (id, sub_levels, cpu_groups) = counts[ix];
            // The C code divides by zero when fewer groups than top levels were requested.
            let (Some(per_group), Some(xsl)) = (
                sub_levels.checked_div(cpu_groups),
                sub_levels.checked_rem(cpu_groups),
            ) else {
                return None;
            };
            let xsl_cg_lim = (cpu_groups - xsl) as i32 + cg + 1;
            let mut sls = 0;
            let mut last = -1;
            loop {
                if last != rows[a].level[spread] {
                    if sls == 0 {
                        sls = per_group;
                        cg += 1;
                        if cg >= xsl_cg_lim {
                            sls += 1;
                        }
                    }
                    last = rows[a].level[spread];
                    sls -= 1;
                }
                assigned[a] = cg;
                a += 1;
                if !(a < rows.len() && (tl < 0 || rows[a].level[tl as usize] == id)) {
                    break;
                }
            }
            ix += 1;
        }
    }
    Some(
        rows.into_iter()
            .zip(assigned)
            .map(|(row, group)| (row.level[5], group))
            .collect(),
    )
}

fn scheduler_bindings_for_order(
    data: &CpuTopologyData,
    order: CpuBindOrder,
    workers: usize,
) -> Option<Vec<Option<usize>>> {
    if order.is_unbound() {
        return Some(vec![None; workers]);
    }
    let entries = data.user_cpudata.as_deref().unwrap_or(&data.system_cpudata);
    let sorted = arinsal_alloc::cpuinfo::cpu_bind_ordered_entries(entries, order.sort_name())?;
    let cpus = sorted
        .into_iter()
        .filter(|entry| data.cpuinfo.erts_is_cpu_available(entry.logical))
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

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum CpuLevel {
    Root = 0,
    Node = 2,
    Processor = 3,
    ProcessorNode = 4,
    Core = 5,
    Thread = 6,
    Logical = 7,
}

// Port of erts/preloaded/src/erlang.erl (cput_e2i_clvl), OTP-29.1.1.
fn cput_e2i_clvl(term: Term, plvl: CpuLevel) -> Option<CpuLevel> {
    if let Ok(pair) = Tuple2::try_from(term) {
        let (tag, _) = pair.pair();
        if tag.as_atom().and_then(|atom| global_atoms().text(atom)) == Some("logical") {
            return Some(CpuLevel::Logical);
        }
        return None;
    }
    let cons = Cons::try_from(term).ok()?;
    let head_tuple = Tuple::try_from(cons.head()).ok()?;
    let tag = head_tuple
        .get(0)?
        .as_atom()
        .and_then(|atom| global_atoms().text(atom))?;
    match tag {
        "node" => match plvl {
            CpuLevel::Root => Some(CpuLevel::Node),
            CpuLevel::Processor => Some(CpuLevel::ProcessorNode),
            _ => None,
        },
        "processor" => match plvl {
            CpuLevel::Root => Some(CpuLevel::Node),
            CpuLevel::Node => Some(CpuLevel::Processor),
            _ => None,
        },
        "core" => Some(CpuLevel::Core),
        "thread" => Some(CpuLevel::Thread),
        _ => None,
    }
}

// Port of erts/preloaded/src/erlang.erl (cput_e2i/1 and cput_e2i/7), OTP-29.1.1.
fn parse_cpu_topology_term(term: Term) -> Option<Vec<CpuTopologyEntry>> {
    fn walk(
        term: Term,
        nid: i32,
        pid: i32,
        cpu: CpuTopologyEntry,
        plvl: CpuLevel,
        lvl: CpuLevel,
        out: &mut Vec<CpuTopologyEntry>,
    ) -> bool {
        if term == Term::NIL {
            return true;
        }
        if Cons::try_from(term).is_ok() {
            let mut cursor = term;
            let mut cur_nid = nid;
            let mut cur_pid = pid;
            let mut cur_cpu = cpu;
            while let Ok(cons) = Cons::try_from(cursor) {
                if !walk(cons.head(), cur_nid, cur_pid, cur_cpu, plvl, lvl, out) {
                    return false;
                }
                if let Some(&last) = out.last() {
                    cur_nid = last.node.max(last.processor_node);
                    cur_pid = last.processor;
                    cur_cpu = last;
                }
                cursor = cons.tail();
            }
            return cursor == Term::NIL;
        }
        let Ok(tuple) = Tuple::try_from(term) else {
            return false;
        };
        let (tag_term, child) = match tuple.arity() {
            2 => (tuple.get(0).unwrap(), tuple.get(1).unwrap()),
            3 if tuple.get(1) == Some(Term::NIL) => (tuple.get(0).unwrap(), tuple.get(2).unwrap()),
            _ => return false,
        };
        let Some(tag) = tag_term
            .as_atom()
            .and_then(|atom| global_atoms().text(atom))
        else {
            return false;
        };
        match tag {
            "node" if plvl == CpuLevel::Root && lvl == CpuLevel::Node => {
                let nid1 = nid + 1;
                let Some(next_lvl) = cput_e2i_clvl(child, CpuLevel::Node) else {
                    return false;
                };
                let next_cpu = CpuTopologyEntry {
                    node: nid1,
                    processor: -1,
                    processor_node: -1,
                    core: -1,
                    thread: -1,
                    logical: -1,
                };
                walk(child, nid1, pid, next_cpu, CpuLevel::Node, next_lvl, out)
            }
            "processor" if plvl == CpuLevel::Root && lvl == CpuLevel::Node => {
                let pid1 = pid + 1;
                let Some(next_lvl) = cput_e2i_clvl(child, CpuLevel::Processor) else {
                    return false;
                };
                let next_cpu = CpuTopologyEntry {
                    node: -1,
                    processor: pid1,
                    processor_node: -1,
                    core: -1,
                    thread: -1,
                    logical: -1,
                };
                walk(
                    child,
                    nid,
                    pid1,
                    next_cpu,
                    CpuLevel::Processor,
                    next_lvl,
                    out,
                )
            }
            "processor" if plvl < CpuLevel::Processor && lvl <= CpuLevel::Processor => {
                let pid1 = pid + 1;
                let Some(next_lvl) = cput_e2i_clvl(child, CpuLevel::Processor) else {
                    return false;
                };
                let next_cpu = CpuTopologyEntry {
                    processor: pid1,
                    processor_node: -1,
                    core: -1,
                    thread: -1,
                    ..cpu
                };
                walk(
                    child,
                    nid,
                    pid1,
                    next_cpu,
                    CpuLevel::Processor,
                    next_lvl,
                    out,
                )
            }
            "node" if plvl == CpuLevel::Processor && lvl == CpuLevel::ProcessorNode => {
                let nid1 = nid + 1;
                let Some(next_lvl) = cput_e2i_clvl(child, CpuLevel::ProcessorNode) else {
                    return false;
                };
                let next_cpu = CpuTopologyEntry {
                    processor_node: nid1,
                    ..cpu
                };
                walk(
                    child,
                    nid1,
                    pid,
                    next_cpu,
                    CpuLevel::ProcessorNode,
                    next_lvl,
                    out,
                )
            }
            "core" if plvl < CpuLevel::Core && lvl == CpuLevel::Core => {
                let Some(next_lvl) = cput_e2i_clvl(child, CpuLevel::Core) else {
                    return false;
                };
                let next_cpu = CpuTopologyEntry {
                    core: cpu.core + 1,
                    thread: -1,
                    ..cpu
                };
                walk(child, nid, pid, next_cpu, CpuLevel::Core, next_lvl, out)
            }
            "thread" if plvl < CpuLevel::Thread && lvl == CpuLevel::Thread => {
                let Some(next_lvl) = cput_e2i_clvl(child, CpuLevel::Thread) else {
                    return false;
                };
                let next_cpu = CpuTopologyEntry {
                    thread: cpu.thread + 1,
                    ..cpu
                };
                walk(child, nid, pid, next_cpu, CpuLevel::Thread, next_lvl, out)
            }
            "logical" if plvl < CpuLevel::Logical && lvl == CpuLevel::Logical => {
                let Some(id) = child.as_small() else {
                    return false;
                };
                if !(0..65_536).contains(&id) {
                    return false;
                }
                out.push(CpuTopologyEntry {
                    processor: if cpu.processor == -1 {
                        pid + 1
                    } else {
                        cpu.processor
                    },
                    core: if cpu.core == -1 { 0 } else { cpu.core },
                    thread: if cpu.thread == -1 { 0 } else { cpu.thread },
                    logical: id as i32,
                    ..cpu
                });
                true
            }
            _ => false,
        }
    }

    let clvl = cput_e2i_clvl(term, CpuLevel::Root)?;
    let empty = CpuTopologyEntry {
        node: -1,
        processor: -1,
        processor_node: -1,
        core: -1,
        thread: -1,
        logical: -1,
    };
    let mut entries = Vec::new();
    if !walk(term, -1, -1, empty, CpuLevel::Root, clvl, &mut entries) {
        return None;
    }
    Some(entries)
}

// Port of erts/emulator/beam/erl_cpu_topology.c (verify_topology, processor_order_cmp),
// OTP-29.1.1.
fn verify_topology(cpudata: &mut [CpuTopologyEntry]) -> bool {
    if cpudata.is_empty() {
        return false;
    }
    let mut logical: Vec<i32> = cpudata.iter().map(|entry| entry.logical).collect();
    logical.sort_unstable();
    if logical.windows(2).any(|pair| pair[0] == pair[1]) {
        return false;
    }
    cpudata.sort_by_key(|entry| {
        (
            entry.processor,
            entry.node,
            entry.processor_node,
            entry.core,
            entry.thread,
        )
    });
    for pair in cpudata.windows(2) {
        if pair[0].processor == pair[1].processor
            && pair[0].node == pair[1].node
            && pair[0].processor_node == pair[1].processor_node
            && pair[0].core == pair[1].core
            && pair[0].thread == pair[1].thread
        {
            return false;
        }
    }
    let mut node = cpudata[0].node;
    let mut processor = cpudata[0].processor;
    let no_nodes = cpudata[0].node < 0 && cpudata[0].processor_node < 0;
    for entry in &cpudata[1..] {
        if no_nodes {
            if entry.node >= 0 || entry.processor_node >= 0 {
                return false;
            }
        } else {
            if entry.processor == processor && entry.node != node {
                return false;
            }
            node = entry.node;
            processor = entry.processor;
            if node >= 0 && entry.processor_node >= 0 {
                return false;
            }
            if node < 0 && entry.processor_node < 0 {
                return false;
            }
        }
    }
    true
}
