//! CPU topology state and system operations.
//!
// Port of erts/emulator/beam/erl_cpu_topology.c.

use crate::natives::bif::erts_bif_prep_error;
use arinsal_alloc::cpuinfo::CpuTopologyEntry;
use arinsal_term::raw::{Cons, Tuple};
use arinsal_term::{HeapReservation, ProcessHeapHandle, Term, TermBuilder, atoms, global_atoms};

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
    // Port of erts/emulator/beam/erl_cpu_topology.c (cpu_groups_lookup), OTP-29.1.1.
    pub(crate) fn lookup(&self, no: usize, logical: i32) -> Option<usize> {
        if self.groups == 0 {
            return None;
        }
        if logical < 0 {
            return Some((no - 1) % self.groups);
        }
        // The map has every CPU a scheduler can be bound to here: a bind target is an available
        // CPU of the topology the map was made from, and a scheduler without one is unbound,
        // which cannot fail once a CPU was bound (`unbind_bound_thr`).
        let size = self.array.len();
        let found = (0..size)
            .map(|step| self.array[(logical as usize + step) % size])
            .find(|&(cpu, _)| cpu == logical);
        let Some((_, group)) = found else {
            arinsal_term::erts_exit(
                arinsal_term::ExitMode::Abort,
                &format!("Logical cpu id {logical} not found\n"),
            );
        };
        Some(group as usize)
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
    get_cpu_groups_map(p, &map, 1)
}

// Port of erts/emulator/beam/erl_cpu_topology.c (erts_get_reader_groups_map,
// get_cpu_groups_map), OTP-29.1.1.
pub(super) fn reader_groups_map(p: &mut crate::CP<'_>) -> Term {
    let data = read_topology();
    get_cpu_groups_map(p, &data.reader_groups_map, 1)
}

/// `ErtsCpuRelation` of `scheduler2cpu_map`: the CPU a scheduler should bind to and the one
/// it is bound to, with `-1` for unbound.
// Port of erts/emulator/beam/erl_cpu_topology.c (scheduler2cpu_map), OTP-29.1.1.
#[derive(Clone, Copy)]
pub(crate) struct ErtsCpuRelation {
    pub(crate) bind_id: i32,
    pub(crate) bound_id: i32,
}

impl Default for ErtsCpuRelation {
    fn default() -> Self {
        Self {
            bind_id: -1,
            bound_id: -1,
        }
    }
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
    /// Beyond erts: a scheduler was unbound while the kernel refused the affinity set of
    /// `cpuinfo` (`Unbind::Released`). The next `erts_update_cpu_info` lets the schedulers look
    /// at their binding even if the process has got that set back and nothing else changed.
    pub(crate) recheck_binding: bool,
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
    /// The `ERTS_IS_ATOM_STR` chain of `erts_bind_schedulers` over `how`.
    // Port of erts/emulator/beam/erl_cpu_topology.c:732-752 (erts_bind_schedulers), OTP-29.1.1.
    #[cfg(target_os = "linux")]
    fn from_system_flag(how: Term) -> Option<Self> {
        use arinsal_term::erts_is_atom_utf8_bytes as is_atom_str;
        if is_atom_str(b"default_bind", how) {
            // ERTS_CPU_BIND_DEFAULT_BIND.
            Some(Self::ThreadNoNodeProcessorSpread)
        } else if is_atom_str(b"spread", how) {
            Some(Self::Spread)
        } else if is_atom_str(b"processor_spread", how) {
            Some(Self::ProcessorSpread)
        } else if is_atom_str(b"thread_spread", how) {
            Some(Self::ThreadSpread)
        } else if is_atom_str(b"thread_no_node_processor_spread", how) {
            Some(Self::ThreadNoNodeProcessorSpread)
        } else if is_atom_str(b"no_node_processor_spread", how) {
            Some(Self::NoNodeProcessorSpread)
        } else if is_atom_str(b"no_node_thread_spread", how) {
            Some(Self::NoNodeThreadSpread)
        } else if is_atom_str(b"no_spread", how) {
            Some(Self::NoSpread)
        } else if is_atom_str(b"unbound", how) {
            Some(Self::None)
        } else {
            None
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
    if system_cpudata.is_empty() || verify_topology(&mut system_cpudata).is_err() {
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
            recheck_binding: false,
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
    let recheck = std::mem::take(&mut data.recheck_binding);
    if !changed {
        drop(data);
        if recheck {
            crate::erl_process::erts_scheduler().erts_sched_notify_check_cpu_bind();
        }
        return false;
    }
    let mut system_cpudata = data.cpuinfo.erts_get_cpu_topology().to_vec();
    if !system_cpudata.is_empty() && verify_topology(&mut system_cpudata).is_err() {
        system_cpudata = Vec::new();
    }
    data.system_cpudata = system_cpudata;
    update_cpu_groups_maps(&mut data);
    let cpudata = create_tmp_cpu_topology_copy(&data);
    write_schedulers_bind_change(&mut data, cpudata.as_deref().unwrap_or(&[]));
    drop(data);
    crate::erl_process::erts_scheduler().erts_sched_notify_check_cpu_bind();
    true
}

/// Applies the startup `+sbt` bind order to the scheduler threads, which the scheduler
/// start then binds on their first `erts_sched_check_cpu_bind`.
// Port of erts/emulator/beam/erl_cpu_topology.c:1725 (erts_init_cpu_topology: with a bind
// order other than NONE, `write_schedulers_bind_change` and
// `erts_sched_notify_check_cpu_bind`), OTP-29.1.1.
pub(crate) fn erts_init_cpu_topology(scheduler: &crate::Scheduler) {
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
    );
    data.decentralized_counter_groups_map = make_cpu_groups_map(
        counts.decentralized_counter_groups,
        data.user_cpudata.as_deref(),
        &data.system_cpudata,
        &data.cpuinfo,
        false,
    );
    if data.cpu_bind_order.is_unbound() {
        return;
    }
    let cpudata = create_tmp_cpu_topology_copy(&data);
    write_schedulers_bind_change(&mut data, cpudata.as_deref().unwrap_or(&[]));
    drop(data);
    scheduler.erts_sched_notify_check_cpu_bind();
}

/// Gives the schedulers, in order, the available CPUs of `cpudata` in `cpu_bind_order`; a
/// scheduler without a CPU left gets -1 (unbound), and that is every scheduler when the
/// affinity set and `cpudata` have no CPU in common. The caller holds `cpuinfo_rwmtx`.
// Port of erts/emulator/beam/erl_cpu_topology.c (write_schedulers_bind_change), OTP-29.1.1.
fn write_schedulers_bind_change(data: &mut CpuTopologyData, cpudata: &[CpuTopologyEntry]) {
    let CpuTopologyData {
        cpuinfo,
        cpu_bind_order,
        scheduler2cpu_map,
        ..
    } = data;
    // ERTS_CPU_BIND_NONE has no sort order: no CPU is handed out.
    let sorted =
        arinsal_alloc::cpuinfo::cpu_bind_ordered_entries(cpudata, cpu_bind_order.sort_name());
    let mut cpus = sorted
        .iter()
        .flatten()
        .map(|cpu| cpu.logical)
        .filter(|&logical| cpuinfo.erts_is_cpu_available(logical));
    for relation in scheduler2cpu_map {
        relation.bind_id = cpus.next().unwrap_or(-1);
    }
}

/// CPU assignments in scheduler order, read under `cpuinfo_rwmtx`.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_get_schedulers_binds), OTP-29.1.1.
pub(crate) fn erts_get_schedulers_binds(p: &mut crate::CP<'_>) -> Term {
    let unbound = Term::atom(global_atoms().intern("unbound").expect("unbound atom"));
    let schedulers = crate::erts_no_schedulers();
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let mut block = HeapReservation::new(&mut heap, schedulers + 1);
    let data = read_topology();
    TermBuilder::new(&mut block).tuple_from_fn(schedulers, |ix| {
        let relation = &data.scheduler2cpu_map[ix];
        if relation.bound_id >= 0 {
            Term::make_small(i64::from(relation.bound_id))
        } else {
            unbound
        }
    })
}

/// `erts_bound_schedulers_term`: the atom of the current `cpu_bind_order`.
// Port of erts/emulator/beam/erl_cpu_topology.c:662-711 (bound_schedulers_term,
// erts_bound_schedulers_term), OTP-29.1.1.
pub(super) fn erts_bound_schedulers_term() -> Term {
    crate::atom_cache::put(read_topology().cpu_bind_order.sort_name())
}

/// A copy of the used topology: the user's, else the detected one, `None` without either.
// Port of erts/emulator/beam/erl_cpu_topology.c:1481 (create_tmp_cpu_topology_copy), OTP-29.1.1.
fn create_tmp_cpu_topology_copy(data: &CpuTopologyData) -> Option<Vec<CpuTopologyEntry>> {
    data.user_cpudata
        .clone()
        .or_else(|| (!data.system_cpudata.is_empty()).then(|| data.system_cpudata.clone()))
}

/// `ErtsGetCpuTopology`: which of `user_cpudata` and `system_cpudata` a term is built from.
// Port of erts/emulator/beam/erl_cpu_topology.c (ERTS_GET_*_CPU_TOPOLOGY), OTP-29.1.1.
#[derive(Clone, Copy)]
enum ErtsGetCpuTopology {
    Used,
    Detected,
    Defined,
}

/// `bld_topology_term`: `[{cpu, Node, Processor, ProcessorNode, Core, Thread, Logical}]`,
/// `undefined` for an empty topology. erlang.erl's `format_cpu_topology/1` turns it into the
/// documented nested form.
// Port of erts/emulator/beam/erl_cpu_topology.c:1515 (bld_topology_term), OTP-29.1.1.
fn bld_topology_term(p: &mut crate::CP<'_>, cpudata: &[CpuTopologyEntry]) -> Term {
    if cpudata.is_empty() {
        return Term::atom(atoms::UNDEFINED);
    }
    let hsz = cpudata.len() * (8 + 2);
    let mut heap = ProcessHeapHandle(p.heap_mut());
    let mut block = HeapReservation::new(&mut heap, hsz);
    let mut builder = TermBuilder::new(&mut block);
    let am_cpu = crate::atom_cache::put("cpu");
    let mut res = Term::NIL;
    for cpu in cpudata.iter().rev() {
        let tuple = builder.tuple(&[
            am_cpu,
            Term::make_small(i64::from(cpu.node)),
            Term::make_small(i64::from(cpu.processor)),
            Term::make_small(i64::from(cpu.processor_node)),
            Term::make_small(i64::from(cpu.core)),
            Term::make_small(i64::from(cpu.thread)),
            Term::make_small(i64::from(cpu.logical)),
        ]);
        res = builder.cons(tuple, res);
    }
    debug_assert_eq!(block.cursor(), block.limit());
    res
}

/// `get_cpu_topology_term(c_p, type)`, with `cpuinfo_rwmtx` held by the caller.
// Port of erts/emulator/beam/erl_cpu_topology.c:1546 (get_cpu_topology_term), OTP-29.1.1.
fn get_cpu_topology_term(
    p: &mut crate::CP<'_>,
    data: &CpuTopologyData,
    type_: ErtsGetCpuTopology,
) -> Term {
    let cpudata = match type_ {
        ErtsGetCpuTopology::Used => data.user_cpudata.as_deref().unwrap_or(&data.system_cpudata),
        ErtsGetCpuTopology::Detected => &data.system_cpudata,
        ErtsGetCpuTopology::Defined => data.user_cpudata.as_deref().unwrap_or(&[]),
    };
    bld_topology_term(p, cpudata)
}

/// `erts_get_cpu_topology_term(c_p, which)`: the `used`, `detected` or `defined` topology in
/// the internal form, `THE_NON_VALUE` for any other `which`.
// Port of erts/emulator/beam/erl_cpu_topology.c:1619 (erts_get_cpu_topology_term), OTP-29.1.1.
pub(crate) fn erts_get_cpu_topology_term(p: &mut crate::CP<'_>, which: Term) -> Term {
    let type_ = match which.as_atom().map(|atom| global_atoms().text(atom)) {
        Some("used") => ErtsGetCpuTopology::Used,
        Some("detected") => ErtsGetCpuTopology::Detected,
        Some("defined") => ErtsGetCpuTopology::Defined,
        _ => return Term::NON_VALUE,
    };
    let data = read_topology();
    get_cpu_topology_term(p, &data, type_)
}

/// `erts_set_cpu_topology(c_p, term)`: `undefined` or a list of internal
/// `{cpu, Node, Processor, ProcessorNode, Core, Thread, Logical}` tuples (erlang.erl's
/// `set_cpu_topology/1` converts the documented form) replaces `user_cpudata` under
/// `cpuinfo_rwmtx`. Returns the previously used topology, or `THE_NON_VALUE` for a bad term.
// Port of erts/emulator/beam/erl_cpu_topology.c:1348 (erts_set_cpu_topology), OTP-29.1.1.
pub(crate) fn erts_set_cpu_topology(p: &mut crate::CP<'_>, term: Term) -> Term {
    let mut data = write_topology();
    let res = get_cpu_topology_term(p, &data, ErtsGetCpuTopology::Used);
    let cpudata = if term == Term::atom(atoms::UNDEFINED) {
        data.user_cpudata = None;
        data.system_cpudata.clone()
    } else {
        let Some(mut cpudata) = cpu_topology_from_internal_term(term) else {
            return Term::NON_VALUE;
        };
        if verify_topology(&mut cpudata).is_err() {
            return Term::NON_VALUE;
        }
        data.user_cpudata = Some(cpudata.clone());
        cpudata
    };
    update_cpu_groups_maps(&mut data);
    write_schedulers_bind_change(&mut data, &cpudata);
    drop(data);
    crate::erl_process::erts_scheduler().erts_sched_notify_check_cpu_bind();
    res
}

/// The list walk of `erts_set_cpu_topology`: each element a 7-tuple tagged `cpu` whose ids lie
/// in `-1..=ERTS_MAX_CPU_TOPOLOGY_ID`, the list proper and not empty (`is_not_list([])`).
// Port of erts/emulator/beam/erl_cpu_topology.c:1380-1446 (erts_set_cpu_topology), OTP-29.1.1.
fn cpu_topology_from_internal_term(term: Term) -> Option<Vec<CpuTopologyEntry>> {
    if !term.is_list() {
        return None;
    }
    let am_cpu = crate::atom_cache::put("cpu");
    let mut cpudata = Vec::with_capacity(100);
    let mut list = term;
    while let Ok(cell) = Cons::try_from(list) {
        let tp = Tuple::try_from(cell.head()).ok()?;
        if tp.arity() != 7 || tp.get(0)? != am_cpu {
            return None;
        }
        let id = |ix: usize| -> Option<i32> {
            let id = tp.get(ix)?.as_small()?;
            (-1..=ERTS_MAX_CPU_TOPOLOGY_ID)
                .contains(&id)
                .then_some(id as i32)
        };
        cpudata.push(CpuTopologyEntry {
            node: id(1)?,
            processor: id(2)?,
            processor_node: id(3)?,
            core: id(4)?,
            thread: id(5)?,
            logical: id(6)?,
        });
        list = cell.tail();
    }
    if list != Term::NIL {
        return None;
    }
    Some(cpudata)
}

/// `erts_bind_schedulers`: updates the protected bind order and scheduler CPU map.
// Port of erts/emulator/beam/erl_cpu_topology.c (erts_bind_schedulers), OTP-29.1.1.
pub(crate) fn bind_schedulers(p: &mut crate::CP<'_>, value: Term) -> Term {
    #[cfg(target_os = "linux")]
    {
        let Some(order) = CpuBindOrder::from_system_flag(value) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let mut data = write_topology();
        // Without any topology every order is refused, `unbound` too.
        let Some(cpudata) = create_tmp_cpu_topology_copy(&data) else {
            return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
        };
        let old = std::mem::replace(&mut data.cpu_bind_order, order);
        write_schedulers_bind_change(&mut data, &cpudata);
        drop(data);
        crate::erl_process::erts_scheduler().erts_sched_notify_check_cpu_bind();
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
    data.reader_groups_map = make_cpu_groups_map(
        counts.reader_groups,
        data.user_cpudata.as_deref(),
        &data.system_cpudata,
        &data.cpuinfo,
        false,
    );
    data.decentralized_counter_groups_map = make_cpu_groups_map(
        counts.decentralized_counter_groups,
        data.user_cpudata.as_deref(),
        &data.system_cpudata,
        &data.cpuinfo,
        false,
    );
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
) -> CpuGroupsMap {
    if groups == 0 {
        return CpuGroupsMap::default();
    }
    let entries = user_cpudata.unwrap_or(system_cpudata);
    if entries.is_empty() {
        // No topology: an empty map that still spreads unbound schedulers over `groups`.
        return CpuGroupsMap {
            groups,
            ..CpuGroupsMap::default()
        };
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
    CpuGroupsMap::new(groups, assign_cpu_groups(rows, groups))
}

// Port of erts/emulator/beam/erl_cpu_topology.c:1907-2237 (make_available_cpu_topology,
// make_cpu_groups_map, sub_levels, write_cpu_groups), OTP-29.1.1.
fn assign_cpu_groups(mut rows: Vec<AvailableCpu>, groups: usize) -> Vec<(i32, i32)> {
    if rows.is_empty() {
        return Vec::new();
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
                for entry in &mut counts {
                    if entry.1 == entry.2 {
                        break;
                    }
                    entry.2 += 1;
                    cgs -= 1;
                    if cgs == 0 {
                        break;
                    }
                }
            }
            counts.sort_by_key(|entry| entry.0);
        }
        let mut a = 0;
        let mut cg = -1_i32;
        let mut ix = 0;
        while a < rows.len() {
            let (id, sub_levels, cpu_groups) = counts[ix];
            // The preceding topology level has at most `groups` entries.
            let per_group = sub_levels / cpu_groups;
            let xsl = sub_levels % cpu_groups;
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
    rows.into_iter()
        .zip(assigned)
        .map(|(row, group)| (row.level[5], group))
        .collect()
}

// Port of erts/emulator/beam/erl_cpu_topology.c (verify_topology, processor_order_cmp),
// OTP-29.1.1.
fn verify_topology(cpudata: &mut [CpuTopologyEntry]) -> Result<(), ErtsInitCpuTopologyError> {
    use ErtsInitCpuTopologyError as E;
    if cpudata.is_empty() {
        return Ok(());
    }
    // Verify logical ids.
    let mut logical: Vec<i32> = cpudata.iter().map(|entry| entry.logical).collect();
    logical.sort_unstable();
    if logical.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(E::NotUniqueLids);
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
    // Verify unique entities.
    for pair in cpudata.windows(2) {
        if pair[0].processor == pair[1].processor
            && pair[0].node == pair[1].node
            && pair[0].processor_node == pair[1].processor_node
            && pair[0].core == pair[1].core
            && pair[0].thread == pair[1].thread
        {
            return Err(E::NotUniqueEntities);
        }
    }
    // Verify numa nodes.
    let mut node = cpudata[0].node;
    let mut processor = cpudata[0].processor;
    let no_nodes = cpudata[0].node < 0 && cpudata[0].processor_node < 0;
    for entry in &cpudata[1..] {
        if no_nodes {
            if entry.node >= 0 || entry.processor_node >= 0 {
                return Err(E::InvalidNodes);
            }
        } else {
            if entry.processor == processor && entry.node != node {
                return Err(E::InvalidNodes);
            }
            node = entry.node;
            processor = entry.processor;
            if node >= 0 && entry.processor_node >= 0 {
                return Err(E::InvalidNodes);
            }
            if node < 0 && entry.processor_node < 0 {
                return Err(E::InvalidNodes);
            }
        }
    }
    Ok(())
}

/// `ERTS_INIT_CPU_TOPOLOGY_*` (erl_cpu_topology.h): why a `-sct` topology or a topology to
/// verify is rejected.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ErtsInitCpuTopologyError {
    InvalidId,
    InvalidIdRange,
    InvalidHierarchy,
    InvalidIdType,
    InvalidNodes,
    MissingLid,
    NotUniqueLids,
    NotUniqueEntities,
    Missing,
}

impl ErtsInitCpuTopologyError {
    /// The text `erl_start` prints after `bad cpu topology '<arg>': `.
    // Port of erts/emulator/beam/erl_init.c:1996-2030 (erl_start, -sct), OTP-29.1.1.
    pub(crate) fn estr(self) -> &'static str {
        match self {
            Self::InvalidId => "invalid identifier",
            Self::InvalidIdRange => "invalid identifier range",
            Self::InvalidHierarchy => "invalid hierarchy",
            Self::InvalidIdType => "invalid identifier type",
            Self::InvalidNodes => "invalid nodes declaration",
            Self::MissingLid => "missing logical identifier",
            Self::NotUniqueLids => "not unique logical identifiers",
            Self::NotUniqueEntities => "not unique entities",
            Self::Missing => "missing cpu topology",
        }
    }
}

/// `ERTS_MAX_CPU_TOPOLOGY_ID`.
const ERTS_MAX_CPU_TOPOLOGY_ID: i64 = 0xffff;

/// `ErtsCpuTopIdSeq`: the ids of one level of a `-sct` entry.
type ErtsCpuTopIdSeq = Vec<i32>;

/// `ErtsCpuTopEntry`: one `:`-separated `-sct` entry.
#[derive(Default)]
struct ErtsCpuTopEntry {
    logical: ErtsCpuTopIdSeq,
    thread: ErtsCpuTopIdSeq,
    core: ErtsCpuTopIdSeq,
    processor_node: ErtsCpuTopIdSeq,
    processor: ErtsCpuTopIdSeq,
    node: ErtsCpuTopIdSeq,
}

/// `strtol(c, &c, 10)` after an `isdigit` check: the value, `None` past `long`, and the rest.
fn cput_strtol(c: &[u8]) -> (Option<i64>, &[u8]) {
    let digits = c.iter().take_while(|b| b.is_ascii_digit()).count();
    let value = std::str::from_utf8(&c[..digits])
        .ok()
        .and_then(|text| text.parse::<i64>().ok());
    (value, &c[digits..])
}

// Port of erts/emulator/beam/erl_cpu_topology.c:1002 (get_cput_value_or_range), OTP-29.1.1.
fn get_cput_value_or_range(
    v: &mut i32,
    vr: &mut i32,
    str: &mut &[u8],
) -> Result<(), ErtsInitCpuTopologyError> {
    use ErtsInitCpuTopologyError as E;
    let c = *str;
    if !c.first().is_some_and(u8::is_ascii_digit) {
        return Err(E::InvalidId);
    }
    let (l, mut c) = cput_strtol(c);
    let l = l.filter(|l| (0..=ERTS_MAX_CPU_TOPOLOGY_ID).contains(l));
    let Some(l) = l else {
        return Err(E::InvalidId);
    };
    *v = l as i32;
    if c.first() == Some(&b'-') {
        c = &c[1..];
        if !c.first().is_some_and(u8::is_ascii_digit) {
            return Err(E::InvalidIdRange);
        }
        let (l, rest) = cput_strtol(c);
        let Some(l) = l.filter(|l| (0..=ERTS_MAX_CPU_TOPOLOGY_ID).contains(l)) else {
            return Err(E::InvalidIdRange);
        };
        *vr = l as i32;
        c = rest;
    }
    *str = c;
    Ok(())
}

// Port of erts/emulator/beam/erl_cpu_topology.c:1027 (get_cput_id_seq), OTP-29.1.1.
fn get_cput_id_seq(
    idseq: &mut ErtsCpuTopIdSeq,
    str: &mut &[u8],
) -> Result<(), ErtsInitCpuTopologyError> {
    let mut c = *str;
    idseq.clear();
    loop {
        let mut val = 0;
        let mut val_range = -1;
        get_cput_value_or_range(&mut val, &mut val_range, &mut c)?;
        if val_range < 0 || val_range == val {
            idseq.push(val);
        } else if val_range > val {
            idseq.extend(val..=val_range);
        } else {
            idseq.extend((val_range..=val).rev());
        }
        if c.first() != Some(&b',') {
            break;
        }
        c = &c[1..];
    }
    *str = c;
    Ok(())
}

// Port of erts/emulator/beam/erl_cpu_topology.c:1076 (get_cput_entry), OTP-29.1.1.
fn get_cput_entry(
    cput: &mut ErtsCpuTopEntry,
    str: &mut &[u8],
) -> Result<(), ErtsInitCpuTopologyError> {
    use ErtsInitCpuTopologyError as E;
    // ERTS_TOPOLOGY_NODE .. ERTS_TOPOLOGY_LOGICAL, ERTS_TOPOLOGY_MAX_DEPTH.
    const NODE: i32 = 0;
    const PROCESSOR: i32 = 1;
    const PROCESSOR_NODE: i32 = 2;
    const CORE: i32 = 3;
    const THREAD: i32 = 4;
    const LOGICAL: i32 = 5;
    const MAX_DEPTH: i32 = 6;
    let mut c = *str;

    cput.logical.clear();
    cput.thread = vec![0];
    cput.core = vec![0];
    cput.processor_node = vec![-1];
    cput.processor = vec![0];
    cput.node = vec![-1];

    let mut h = MAX_DEPTH;
    while let Some(&ch) = c.first()
        && ch != b':'
    {
        c = &c[1..];
        let (idseqp, level) = match ch {
            b'L' => (&mut cput.logical, LOGICAL),
            b't' | b'T' => (&mut cput.thread, THREAD),
            b'c' | b'C' => (&mut cput.core, CORE),
            b'p' | b'P' => (&mut cput.processor, PROCESSOR),
            b'n' | b'N' => {
                // Before any `p` of this entry has been read and with one still to come, `n` is
                // a processor node; otherwise a NUMA node.
                let p_node = h > PROCESSOR
                    && c.iter()
                        .take_while(|b| **b != b':')
                        .any(|b| *b == b'p' || *b == b'P');
                if p_node {
                    (&mut cput.processor_node, PROCESSOR_NODE)
                } else {
                    (&mut cput.node, NODE)
                }
            }
            _ => return Err(E::InvalidIdType),
        };
        if h <= level {
            return Err(E::InvalidHierarchy);
        }
        h = level;
        get_cput_id_seq(idseqp, &mut c)?;
    }

    if cput.logical.is_empty() {
        return Err(E::MissingLid);
    }
    if c.first() == Some(&b':') {
        c = &c[1..];
    }
    let used = cput.logical.len();
    for idseq in [
        &cput.thread,
        &cput.core,
        &cput.processor_node,
        &cput.processor,
        &cput.node,
    ] {
        if idseq.len() != 1 && idseq.len() != used {
            return Err(E::InvalidIdRange);
        }
    }
    *str = c;
    Ok(())
}

/// `erts_init_cpu_topology_string(topology_str)` (`-sct`): parse the user CPU topology into
/// `user_cpudata`, after `erts_early_init_cpu_topology` and before `erts_init_cpu_topology`.
/// On error `user_cpudata` is left empty.
// Port of erts/emulator/beam/erl_cpu_topology.c:1251 (erts_init_cpu_topology_string),
// OTP-29.1.1.
pub(crate) fn erts_init_cpu_topology_string(
    topology_str: &str,
) -> Result<(), ErtsInitCpuTopologyError> {
    raw::with_early_topology_data(|data| {
        data.user_cpudata = None;
        let mut cput = ErtsCpuTopEntry::default();
        let mut user_cpudata = Vec::new();
        let mut c = topology_str.as_bytes();
        if c.is_empty() {
            return Err(ErtsInitCpuTopologyError::Missing);
        }
        loop {
            get_cput_entry(&mut cput, &mut c)?;
            let pick =
                |idseq: &ErtsCpuTopIdSeq, r: usize| idseq[if idseq.len() == 1 { 0 } else { r }];
            for (r, &logical) in cput.logical.iter().enumerate() {
                user_cpudata.push(CpuTopologyEntry {
                    logical,
                    thread: pick(&cput.thread, r),
                    core: pick(&cput.core, r),
                    processor_node: pick(&cput.processor_node, r),
                    processor: pick(&cput.processor, r),
                    node: pick(&cput.node, r),
                });
            }
            if c.is_empty() {
                break;
            }
        }
        verify_topology(&mut user_cpudata)?;
        data.user_cpudata = Some(user_cpudata);
        Ok(())
    })
}

/// `erts_fake_scheduler_bindings`: bind-order sort of the used topology, as a tuple of logical ids.
// Port of erts/emulator/beam/erl_cpu_topology.c:840 (erts_fake_scheduler_bindings), OTP-29.1.1.
pub(crate) fn erts_fake_scheduler_bindings(p: &mut crate::CP<'_>, how: &str) -> Term {
    if how == "unbound" {
        return Term::atom(arinsal_term::atoms::FALSE);
    }
    let cpudata = create_tmp_cpu_topology_copy(&read_topology());
    let entries = cpudata.as_deref().unwrap_or(&[]);
    let Some(sorted) = arinsal_alloc::cpuinfo::cpu_bind_ordered_entries(entries, how) else {
        return erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    };
    if cpudata.is_none() {
        return Term::atom(arinsal_term::atoms::FALSE);
    }
    let hsz = 1 + sorted.len();
    let mut hp = HeapReservation::new(p.heap_mut(), hsz);
    let mut block = TermBuilder::new(&mut hp).reserve_boxed_words(hsz, 0);
    block.write_header((sorted.len() as u64) << 6);
    for entry in &sorted {
        block.write_term(Term::make_small(i64::from(entry.logical)));
    }
    let res = block.finish();
    debug_assert_eq!(hp.cursor(), hp.limit());
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    /// make_cpu_groups_map leaves `groups` as it is without a topology, and cpu_groups_lookup
    /// spreads the unbound schedulers over them.
    #[test]
    fn schedulers_spread_over_cpu_groups_without_a_topology() {
        let cpuinfo = arinsal_alloc::cpuinfo::ErtsCpuInfo::erts_cpu_info_create();
        let map = make_cpu_groups_map(3, None, &[], &cpuinfo, false);
        let groups: Vec<_> = (1..=5).map(|no| map.lookup(no, -1)).collect();
        assert_eq!(groups, [0, 1, 2, 0, 1].map(Some));
        assert_eq!(
            make_cpu_groups_map(0, None, &[], &cpuinfo, false).lookup(1, -1),
            None
        );
    }
}
