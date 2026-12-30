//! `erts_cpu_info_t`: logical processor counts, the process affinity set, the cgroup CPU quota
//! and the detected topology.
//!
//! Port of erts/lib_src/common/erl_misc_utils.c (erts_cpu_info_t, erts_cpu_info_create,
//! erts_cpu_info_update, erts_get_cpu_*, erts_is_cpu_available, erts_bind_to_cpu,
//! erts_unbind_from_cpu, read_topology, read_cpu_quota, get_cgroup_path), OTP-29.1.1.
//! `std::thread::available_parallelism` is not used because it folds the quota into the
//! affinity count, while erts keeps the four numbers apart. Each owner holds its own instance,
//! as erts does (erl_cpu_topology.c `static cpuinfo`, ethr_aux.c `ethr_cpu_info__`).

/// One row from `erts_cpu_topology_t`, in the order used by ERTS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CpuTopologyEntry {
    /// NUMA node id, or -1 when the operating system does not expose one.
    pub node: i32,
    /// Processor package id.
    pub processor: i32,
    /// NUMA node local to a package, or -1 when it is not needed.
    pub processor_node: i32,
    /// Core id within the package.
    pub core: i32,
    /// Hardware thread id within the core.
    pub thread: i32,
    /// Logical processor id used by the OS affinity API.
    pub logical: i32,
}

/// `struct erts_cpu_info_t_`.
// Port of erts/lib_src/common/erl_misc_utils.c (struct erts_cpu_info_t_), OTP-29.1.1.
#[derive(Clone, Debug)]
pub struct ErtsCpuInfo {
    configured: i32,
    online: i32,
    available: i32,
    quota: i32,
    /// `topology` / `topology_size`.
    topology: Vec<CpuTopologyEntry>,
    /// `cpuset`: the process affinity mask (ERTS_HAVE_MISC_UTIL_AFFINITY_MASK__).
    #[cfg(target_os = "linux")]
    cpuset: rustix::thread::CpuSet,
    /// `pid`: the thread whose mask is the process's. It is the main thread, never a scheduler;
    /// the calling thread may be a scheduler bound to one CPU.
    #[cfg(target_os = "linux")]
    pid: rustix::process::Pid,
}

/// `EINVAL` of the `erts_*_cpu` functions.
#[cfg(target_os = "linux")]
const EINVAL: i32 = 22;
/// `ENOTSUP`, the platform value erts returns negated when a count is unknown.
#[cfg(target_os = "linux")]
const ENOTSUP: i32 = 95;
#[cfg(not(target_os = "linux"))]
const ENOTSUP: i32 = 45;

impl ErtsCpuInfo {
    /// `erts_cpu_info_create()`: every count starts at -1 and is read without the topology.
    // Port of erts/lib_src/common/erl_misc_utils.c (erts_cpu_info_create), OTP-29.1.1.
    pub fn erts_cpu_info_create() -> Self {
        let mut cpuinfo = Self {
            configured: -1,
            online: -1,
            available: -1,
            quota: -1,
            topology: Vec::new(),
            #[cfg(target_os = "linux")]
            cpuset: rustix::thread::CpuSet::new(),
            #[cfg(target_os = "linux")]
            pid: rustix::process::getpid(),
        };
        cpuinfo.erts_cpu_info_update(true);
        cpuinfo
    }

    /// `erts_cpu_info_update(cpuinfo, skip_read_topology)`: re-reads the counts, the affinity
    /// set, the quota and (unless skipped) the topology; returns whether anything changed.
    // Port of erts/lib_src/common/erl_misc_utils.c (erts_cpu_info_update), OTP-29.1.1.
    pub fn erts_cpu_info_update(&mut self, skip_read_topology: bool) -> bool {
        let mut changed = false;
        let (configured, mut online) = configured_and_online();
        if online > configured {
            online = configured;
        }
        if self.configured != configured {
            changed = true;
        }
        if self.online != online {
            changed = true;
        }
        let mut available = 0;
        #[cfg(target_os = "linux")]
        if let Ok(cpuset) = rustix::thread::sched_getaffinity(Some(self.pid)) {
            if !changed && cpuset != self.cpuset {
                changed = true;
            }
            if !changed {
                available = self.available;
            } else {
                self.cpuset = cpuset;
                available = i32::try_from(cpuset.count()).unwrap_or(i32::MAX);
            }
        }
        if available > online || available == 0 {
            // Zero "shouldn't happen"; erts then uses the online count.
            available = online;
        }
        if self.available != available {
            changed = true;
        }
        let quota = i32::try_from(read_cpu_quota(online.max(0) as usize)).unwrap_or(i32::MAX);
        if self.quota != quota {
            changed = true;
        }
        self.configured = configured;
        self.online = online;
        self.available = available;
        self.quota = quota;
        let topology = if skip_read_topology {
            Vec::new()
        } else {
            read_topology(self)
        };
        if topology != self.topology {
            changed = true;
            self.topology = topology;
        }
        changed
    }

    /// `erts_get_cpu_configured`: the count, or `-ENOTSUP` when unknown.
    pub fn erts_get_cpu_configured(&self) -> i32 {
        if self.configured <= 0 {
            -ENOTSUP
        } else {
            self.configured
        }
    }

    /// `erts_get_cpu_online`.
    pub fn erts_get_cpu_online(&self) -> i32 {
        if self.online <= 0 {
            -ENOTSUP
        } else {
            self.online
        }
    }

    /// `erts_get_cpu_available`.
    pub fn erts_get_cpu_available(&self) -> i32 {
        if self.available <= 0 {
            -ENOTSUP
        } else {
            self.available
        }
    }

    /// `erts_get_cpu_quota`.
    pub fn erts_get_cpu_quota(&self) -> i32 {
        if self.quota <= 0 {
            -ENOTSUP
        } else {
            self.quota
        }
    }

    /// `erts_is_cpu_available(cpuinfo, id)`: `id` is in the affinity set. Without an affinity
    /// mask (macOS) erts answers 0.
    // Port of erts/lib_src/common/erl_misc_utils.c (erts_is_cpu_available), OTP-29.1.1.
    pub fn erts_is_cpu_available(&self, id: i32) -> bool {
        #[cfg(target_os = "linux")]
        {
            usize::try_from(id)
                .ok()
                .filter(|&id| id < rustix::thread::CpuSet::MAX_CPU)
                .is_some_and(|id| self.cpuset.is_set(id))
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = id;
            false
        }
    }

    /// `erts_get_cpu_topology(cpuinfo, ...)`: the topology read by the last update.
    pub fn erts_get_cpu_topology(&self) -> &[CpuTopologyEntry] {
        &self.topology
    }

    /// `erts_bind_to_cpu(cpuinfo, cpu)`: binds the calling thread to `cpu`. Returns 0 or a
    /// negated errno; a negative `cpu` probes support (`-EINVAL` when binding is supported).
    // Port of erts/lib_src/common/erl_misc_utils.c (erts_bind_to_cpu), OTP-29.1.1.
    pub fn erts_bind_to_cpu(&self, cpu: i32) -> i32 {
        #[cfg(target_os = "linux")]
        {
            if cpu < 0 || !self.erts_is_cpu_available(cpu) {
                return -EINVAL;
            }
            let mut bind_set = rustix::thread::CpuSet::new();
            bind_set.set(cpu as usize);
            set_thr_affinity(&bind_set)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = cpu;
            -ENOTSUP
        }
    }

    /// `erts_unbind_from_cpu(cpuinfo)`: gives the calling thread the process affinity set.
    // Port of erts/lib_src/common/erl_misc_utils.c (erts_unbind_from_cpu), OTP-29.1.1.
    pub fn erts_unbind_from_cpu(&self) -> i32 {
        #[cfg(target_os = "linux")]
        {
            set_thr_affinity(&self.cpuset)
        }
        #[cfg(not(target_os = "linux"))]
        {
            -ENOTSUP
        }
    }

    /// Beyond erts: [`Self::erts_unbind_from_cpu`] for a thread that is bound to a CPU, or
    /// inherited the binding of the thread that created it. It does not fail with `EINVAL`.
    ///
    /// The kernel refuses a set without a CPU of the thread's cpuset. The stored set becomes
    /// such a set when the cpuset moves to other CPUs, until the next `erts_cpu_info_update`.
    /// erts leaves the scheduler with the id of a CPU it is not bound to, and stops the node
    /// when the CPU groups map does not have that id. The stored set stays as it is, so that
    /// `erts_cpu_info_update` still reports the change and its caller rebuilds what depends on
    /// the set.
    pub fn unbind_bound_thr(&self) -> Unbind {
        let res = self.erts_unbind_from_cpu();
        #[cfg(target_os = "linux")]
        if res == -EINVAL
            && let Ok(process) = rustix::thread::sched_getaffinity(Some(self.pid))
        {
            return match release_thr(&self.cpuset, &process) {
                0 => Unbind::Released,
                res => Unbind::Failed(res),
            };
        }
        match res {
            0 => Unbind::Done,
            res => Unbind::Failed(res),
        }
    }
}

/// The result of [`ErtsCpuInfo::unbind_bound_thr`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unbind {
    /// The thread has the stored set.
    Done,
    /// The kernel refused the stored set. The thread has the CPUs of the process instead, and
    /// needs the stored set, or a CPU of it, when the process has got that set back.
    Released,
    /// The negated errno; the thread is as it was.
    Failed(i32),
}

/// `ERTS_MU_SET_THR_AFFINITY__`: `sched_setaffinity(0, ...)` on the calling thread.
#[cfg(target_os = "linux")]
fn set_thr_affinity(set: &rustix::thread::CpuSet) -> i32 {
    match rustix::thread::sched_setaffinity(None, set) {
        Ok(()) => 0,
        Err(errno) => -errno.raw_os_error(),
    }
}

/// Lets the calling thread run on the CPUs of `stored`, which the process had at the last update,
/// and of `process`, which it has now.
///
/// The kernel remembers the set a thread asked for and cuts it to the cpuset each time that
/// changes. With both sets the thread follows the process to either cpuset, and never gets a CPU
/// that was kept from the process (`taskset`). The kernel refuses them if the cpuset has moved
/// since `process` was read. It never refuses the set of all CPUs.
#[cfg(target_os = "linux")]
fn release_thr(stored: &rustix::thread::CpuSet, process: &rustix::thread::CpuSet) -> i32 {
    let mut both = *stored;
    let mut all = *stored;
    for cpu in 0..rustix::thread::CpuSet::MAX_CPU {
        if process.is_set(cpu) {
            both.set(cpu);
        }
        all.set(cpu);
    }
    match set_thr_affinity(&both) {
        res if res == -EINVAL => set_thr_affinity(&all),
        res => res,
    }
}

// Port of erts/lib_src/common/erl_misc_utils.c (read_topology), OTP-29.1.1.
#[cfg(not(target_os = "linux"))]
fn read_topology(_cpuinfo: &ErtsCpuInfo) -> Vec<CpuTopologyEntry> {
    Vec::new()
}

// Port of erts/lib_src/common/erl_misc_utils.c (read_topology), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn read_topology(cpuinfo: &ErtsCpuInfo) -> Vec<CpuTopologyEntry> {
    if cpuinfo.configured < 1 {
        return Vec::new();
    }
    let configured = cpuinfo.configured as usize;
    let online = cpuinfo.online.max(0) as usize;
    // got_nodes: the directory exists. One without `nodeN` entries gives no CPU, not the CPUs of
    // ERTS_SYS_CPU_PATH.
    let node_dir = std::fs::read_dir("/sys/devices/system/node").ok();
    let sources = match node_dir {
        Some(dir) => dir
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                Some((
                    name.strip_prefix("node")?.parse::<i32>().ok()?,
                    entry.path(),
                ))
            })
            .collect(),
        None => vec![(-1, std::path::PathBuf::from("/sys/devices/system/cpu"))],
    };
    let no_nodes = sources.iter().filter(|(node, _)| *node >= 0).count();
    let mut entries = Vec::new();
    for (node, source) in sources {
        let Ok(cpus) = std::fs::read_dir(source) else {
            return Vec::new();
        };
        for entry in cpus.filter_map(Result::ok) {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Some(logical) = name
                .strip_prefix("cpu")
                .filter(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|number| number.parse::<i32>().ok())
            else {
                continue;
            };
            let topology = entry.path().join("topology");
            let Some(processor) = read_i32(topology.join("physical_package_id")) else {
                continue;
            };
            let Some(core) = read_i32(topology.join("core_id")) else {
                continue;
            };
            entries.push(CpuTopologyEntry {
                node,
                processor,
                processor_node: -1,
                core,
                thread: 0,
                logical,
            });
            if entries.len() > configured {
                return Vec::new();
            }
        }
    }
    if entries.len() < online || entries.is_empty() {
        return Vec::new();
    }

    adjust_processor_nodes(&mut entries, no_nodes);
    entries.sort_by_key(topology_cpu_key);
    let mut prior: Option<CpuTopologyEntry> = None;
    let mut thread = 0;
    for entry in &mut entries {
        let same_core = prior.is_some_and(|last| {
            (last.node, last.processor, last.processor_node, last.core)
                == (
                    entry.node,
                    entry.processor,
                    entry.processor_node,
                    entry.core,
                )
        });
        thread = if same_core { thread + 1 } else { 0 };
        entry.thread = thread;
        prior = Some(*entry);
    }
    entries
}

/// Moves NUMA ids into `processor_node` when a package spans several NUMA nodes.
// Port of erts/lib_src/common/erl_misc_utils.c (adjust_processor_nodes), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn adjust_processor_nodes(entries: &mut [CpuTopologyEntry], no_nodes: usize) {
    if no_nodes <= 1 {
        return;
    }
    let mut package_nodes =
        std::collections::BTreeMap::<i32, std::collections::BTreeSet<i32>>::new();
    for entry in &*entries {
        package_nodes
            .entry(entry.processor)
            .or_default()
            .insert(entry.node);
    }
    for entry in entries {
        // The walk in C starts from package -1 on node -1, so an unknown package (-1) always
        // counts as spanning nodes.
        if entry.processor == -1 || package_nodes[&entry.processor].len() > 1 {
            entry.processor_node = entry.node;
            entry.node = -1;
        }
    }
}

#[cfg(target_os = "linux")]
fn read_i32(path: std::path::PathBuf) -> Option<i32> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// `cpu_cmp` in `erl_misc_utils.c`.
pub fn topology_cpu_key(entry: &CpuTopologyEntry) -> (i32, i32, i32, i32, i32, i32) {
    (
        entry.node,
        entry.processor,
        entry.processor_node,
        entry.core,
        entry.thread,
        entry.logical,
    )
}

/// Sort a defined topology using OTP's scheduler bind order.
// Port of erts/emulator/beam/erl_cpu_topology.c (cpu_bind_order_sort,
// make_cpudata_id_seq), OTP-29.1.1.
pub fn cpu_bind_ordered_entries(
    topology: &[CpuTopologyEntry],
    order: &str,
) -> Option<Vec<CpuTopologyEntry>> {
    let mut entries = topology.to_vec();
    let no_node = matches!(
        order,
        "default_bind"
            | "thread_no_node_processor_spread"
            | "no_node_processor_spread"
            | "no_node_thread_spread"
    );
    if !matches!(
        order,
        "default_bind"
            | "spread"
            | "processor_spread"
            | "thread_spread"
            | "thread_no_node_processor_spread"
            | "no_node_processor_spread"
            | "no_node_thread_spread"
            | "no_spread"
    ) {
        return None;
    }
    if entries.len() > 1 {
        make_topology_id_seq(&mut entries, no_node);
        entries.sort_by_key(|entry| match order {
            "spread" => (
                entry.thread,
                entry.core,
                entry.processor_node,
                entry.processor,
                entry.node,
                0,
            ),
            "processor_spread" => (
                entry.thread,
                entry.processor_node,
                entry.core,
                entry.node,
                entry.processor,
                0,
            ),
            "thread_spread" => (
                entry.thread,
                entry.node,
                entry.processor,
                entry.processor_node,
                entry.core,
                0,
            ),
            "default_bind" | "thread_no_node_processor_spread" => {
                (entry.thread, entry.node, entry.core, entry.processor, 0, 0)
            }
            "no_node_processor_spread" => {
                (entry.node, entry.thread, entry.core, entry.processor, 0, 0)
            }
            "no_node_thread_spread" => {
                (entry.node, entry.thread, entry.processor, entry.core, 0, 0)
            }
            _ => (
                entry.node,
                entry.processor,
                entry.processor_node,
                entry.core,
                entry.thread,
                0,
            ),
        });
    }
    Some(entries)
}

// Port of erts/emulator/beam/erl_cpu_topology.c (make_cpudata_id_seq), OTP-29.1.1.
fn make_topology_id_seq(entries: &mut [CpuTopologyEntry], no_node: bool) {
    let mut node = -1;
    let mut processor = -1;
    let mut processor_node = -1;
    let mut processor_node_node = -1;
    let mut core = -1;
    let mut thread = -1;
    let mut old_node = -1;
    let mut old_processor = -1;
    let mut old_processor_node = -1;
    let mut old_core = -1;
    let mut old_thread = -1;
    for entry in entries {
        if !no_node || entry.node >= 0 {
            if old_node == entry.node {
                entry.node = node;
            } else {
                old_node = entry.node;
                old_processor = -1;
                processor = -1;
                if !no_node {
                    old_processor_node = -1;
                    processor_node = -1;
                }
                old_core = -1;
                core = -1;
                old_thread = -1;
                thread = -1;
                if no_node || entry.node >= 0 {
                    node += 1;
                    entry.node = node;
                }
            }
        }
        if old_processor == entry.processor {
            entry.processor = processor;
        } else {
            old_processor = entry.processor;
            processor = processor.saturating_add(1);
            if !no_node {
                processor_node_node = -1;
                old_processor_node = -1;
                processor_node = -1;
            }
            old_core = -1;
            core = -1;
            old_thread = -1;
            thread = -1;
            entry.processor = processor;
        }
        if no_node && entry.processor_node < 0 {
            old_processor_node = -1;
        } else if old_processor_node == entry.processor_node {
            if no_node {
                entry.node = node;
                entry.processor_node = node;
            } else {
                if processor_node_node >= 0 {
                    entry.node = processor_node_node;
                }
                entry.processor_node = processor_node;
            }
        } else {
            old_processor_node = entry.processor_node;
            old_core = -1;
            core = -1;
            old_thread = -1;
            thread = -1;
            if no_node {
                node += 1;
                entry.node = node;
                entry.processor_node = node;
            } else {
                node += 1;
                processor_node += 1;
                processor_node_node = node;
                entry.node = node;
                entry.processor_node = processor_node;
            }
        }
        if !no_node && entry.processor_node < 0 {
            entry.processor_node = 0;
        }
        if old_core == entry.core {
            entry.core = core;
        } else {
            old_core = entry.core;
            old_thread = -1;
            thread = -1;
            core += 1;
            entry.core = core;
        }
        if old_thread == entry.thread {
            entry.thread = thread;
        } else {
            old_thread = entry.thread;
            thread += 1;
            entry.thread = thread;
        }
    }
}

/// Highest file descriptor count the poller supports.
// Port of erts/emulator/sys/common/erl_poll.c (erts_poll_init, max_fds), OTP-29.1.1:
// `sysconf(_SC_OPEN_MAX)` is the soft `RLIMIT_NOFILE`.
pub fn poll_max_fds() -> usize {
    use rustix::process::{Resource, getrlimit};
    // macOS 11+ can report "unlimited"; erts then assumes the kernel's per-process cap.
    getrlimit(Resource::Nofile)
        .current
        .and_then(|limit| usize::try_from(limit).ok())
        .unwrap_or(24_576)
}

/// `(_SC_NPROCESSORS_CONF, _SC_NPROCESSORS_ONLN)`, 0 for an unknown count.
// Port of erts/lib_src/common/erl_misc_utils.c (erts_cpu_info_update), OTP-29.1.1.
fn configured_and_online() -> (i32, i32) {
    let count = |name| (crate::raw::sysconf(name) as i32).max(0);
    (
        count(libc::_SC_NPROCESSORS_CONF),
        count(libc::_SC_NPROCESSORS_ONLN),
    )
}

#[cfg(not(target_os = "linux"))]
fn read_cpu_quota(_limit: usize) -> usize {
    0
}

#[cfg(target_os = "linux")]
fn read_cpu_quota(limit: usize) -> usize {
    let read = read_file;
    let (version, group) = match cgroup_path("cpu", &read) {
        Some(found) => found,
        None => return 0,
    };
    match version {
        CgroupVersion::V1 => {
            let field = |name: &str| {
                read(&format!("{group}/{name}"))
                    .split_whitespace()
                    .next()
                    .and_then(|v| v.parse::<i64>().ok())
            };
            match (field("cpu.cfs_quota_us"), field("cpu.cfs_period_us")) {
                (Some(quota), Some(period)) => calculate_cpu_quota(limit, quota, period),
                _ => 0,
            }
        }
        CgroupVersion::V2 => {
            let text = read(&format!("{group}/cpu.max"));
            let mut words = text.split_whitespace();
            match (words.next(), words.next()) {
                // "max <period>": no quota, the upper limit applies.
                (Some("max"), Some(period)) if period.parse::<i64>().is_ok() => limit,
                (Some(quota), Some(period)) => {
                    match (quota.parse::<i64>(), period.parse::<i64>()) {
                        (Ok(quota), Ok(period)) => calculate_cpu_quota(limit, quota, period),
                        _ => 0,
                    }
                }
                _ => 0,
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn calculate_cpu_quota(limit: usize, quota_us: i64, period_us: i64) -> usize {
    if period_us > 0 && quota_us > 0 {
        let quota = usize::try_from(quota_us / period_us).unwrap_or(0).max(1);
        if quota <= limit {
            return quota;
        }
    }
    limit
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum CgroupVersion {
    V1,
    V2,
}

/// The text of a `/proc` or cgroup file, empty when it cannot be read. C reads bytes: a mount
/// point anywhere in mountinfo may have a name that is not UTF-8.
// Port of erts/lib_src/common/erl_misc_utils.c (read_file), OTP-29.1.1.
#[cfg(target_os = "linux")]
fn read_file(path: &str) -> String {
    std::fs::read(path).map_or_else(
        |_| String::new(),
        |text| String::from_utf8_lossy(&text).into_owned(),
    )
}

/// Directory of the cgroup holding `controller` for this process.
// Port of erl_misc_utils.c (get_cgroup_child_path, get_cgroup_path).
#[cfg(target_os = "linux")]
fn cgroup_path(controller: &str, read: &dyn Fn(&str) -> String) -> Option<(CgroupVersion, String)> {
    let mount_info = read("/proc/self/mountinfo");
    if mount_info.is_empty() {
        return None;
    }
    // /proc/self/cgroup lines: "id:controllers:path"; an empty controller list is the v2 tree.
    let mut version = None;
    let mut child = String::new();
    for line in read("/proc/self/cgroup").lines() {
        let mut parts = line.splitn(3, ':');
        let (_, Some(controllers), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        if controllers.is_empty() {
            version = Some(CgroupVersion::V2);
            child = path.to_owned();
        } else if controllers.split(',').any(|c| c == controller) {
            version = Some(CgroupVersion::V1);
            child = path.to_owned();
            break;
        }
    }
    let version = version?;
    for line in mount_info.lines() {
        // [id] [parent] [maj:min] [root] [mount point] [opts...] - [fstype] [source] [flags]
        let Some((head, tail)) = line.split_once(" - ") else {
            continue;
        };
        let fields: Vec<&str> = head.split_whitespace().collect();
        let tail: Vec<&str> = tail.split_whitespace().collect();
        if fields.len() < 5 || tail.len() < 3 {
            continue;
        }
        let (root, mount) = (fields[3], fields[4]);
        match version {
            CgroupVersion::V2 if tail[0] == "cgroup2" => {
                let dir = format!("{mount}{child}");
                let controllers = read(&format!("{dir}/cgroup.controllers"));
                if controllers.split_whitespace().any(|c| c == controller) {
                    return Some((version, dir));
                }
            }
            CgroupVersion::V1
                if tail[0] == "cgroup" && tail[2].split(',').any(|c| c == controller) =>
            {
                let dir = if root == child {
                    mount.to_owned()
                } else {
                    format!("{mount}{child}")
                };
                return Some((version, dir));
            }
            _ => {}
        }
    }
    None
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    /// A bound thread whose stored set the kernel refuses gets the CPUs of the process. CPU 1023
    /// stands for a CPU outside the cpuset: the kernel refuses a set of it alone in the same way.
    #[cfg(target_os = "linux")]
    #[test]
    fn unbind_with_a_stale_set() {
        use rustix::thread::{CpuSet, sched_getaffinity, sched_setaffinity};
        let set = |cpus: &[usize]| {
            let mut set = CpuSet::new();
            for &cpu in cpus {
                set.set(cpu);
            }
            set
        };
        let refused = set(&[1023]);
        if sched_getaffinity(None).unwrap().is_set(1023) {
            eprintln!("the machine has CPU 1023; skipping");
            return;
        }
        let all: Vec<usize> = (0..CpuSet::MAX_CPU).collect();
        sched_setaffinity(None, &set(&all)).unwrap();
        let cpuset = sched_getaffinity(None).unwrap();
        let mut cpus = (0..CpuSet::MAX_CPU).filter(|&cpu| cpuset.is_set(cpu));
        let first = cpus.next().unwrap();
        let last = cpus.next_back().unwrap_or(first);
        let bind = || sched_setaffinity(None, &set(&[first])).unwrap();
        let now = || sched_getaffinity(None).unwrap();
        let mut cpuinfo = ErtsCpuInfo::erts_cpu_info_create();

        bind();
        cpuinfo.cpuset = set(&[last]);
        assert_eq!(cpuinfo.unbind_bound_thr(), Unbind::Done);
        assert!(now() == set(&[last]), "an accepted stored set is used");

        bind();
        cpuinfo.cpuset = refused;
        assert_eq!(cpuinfo.erts_unbind_from_cpu(), -EINVAL);
        assert!(now() == set(&[first]), "as in erts: still bound");
        assert_eq!(cpuinfo.unbind_bound_thr(), Unbind::Released);
        let process = sched_getaffinity(Some(cpuinfo.pid)).unwrap();
        assert!(now() == process, "the CPUs of the process");
        assert!(cpuinfo.cpuset == refused, "the stored set stays");

        bind();
        assert_eq!(release_thr(&refused, &set(&[last])), 0);
        assert!(now() == set(&[last]), "a process with fewer CPUs");
        assert_eq!(release_thr(&set(&[first]), &set(&[last])), 0);
        assert!(now() == set(&[first, last]), "the CPUs before and after");
        assert_eq!(release_thr(&refused, &refused), 0);
        assert!(now() == cpuset, "a cpuset that moved again");
    }

    /// The rows are what `erl` 29.1.1 answers for `{internal_cpu_topology, detected}` on such a
    /// `/sys`: package 0 on two nodes, package 1 on one, two CPUs without a package id.
    #[test]
    fn processor_nodes_of_packages_that_span_nodes() {
        let cpu = |(node, processor, processor_node, core, logical)| CpuTopologyEntry {
            node,
            processor,
            processor_node,
            core,
            thread: 0,
            logical,
        };
        let read = [
            (0, 0, -1, 0, 0),
            (1, 0, -1, 0, 1),
            (1, 1, -1, 2, 2),
            (1, 1, -1, 2, 3),
            (0, -1, -1, 3, 4),
            (0, -1, -1, 3, 5),
        ]
        .map(cpu);
        let mut two_nodes = read;
        adjust_processor_nodes(&mut two_nodes, 2);
        let expected = [
            (-1, 0, 0, 0, 0),
            (-1, 0, 1, 0, 1),
            (1, 1, -1, 2, 2),
            (1, 1, -1, 2, 3),
            (-1, -1, 0, 3, 4),
            (-1, -1, 0, 3, 5),
        ]
        .map(cpu);
        assert_eq!(two_nodes, expected);
        let mut one_node = read;
        adjust_processor_nodes(&mut one_node, 1);
        assert_eq!(one_node, read);
    }

    #[test]
    fn mountinfo_with_a_name_that_is_not_utf8_is_read() {
        let path = std::env::temp_dir().join(format!("arinsal_mountinfo_{}", std::process::id()));
        std::fs::write(
            &path,
            b"1 0 0:1 / /m\xff rw - tmpfs x rw\n2 0 0:2 / /cg rw - cgroup2 c rw\n",
        )
        .unwrap();
        let text = read_file(path.to_str().unwrap());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(text.lines().nth(1), Some("2 0 0:2 / /cg rw - cgroup2 c rw"));
    }
}
