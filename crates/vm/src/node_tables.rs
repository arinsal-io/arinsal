//! Runtime-wide node names, distribution entries, and node monitors.
//! Port of erts/emulator/beam/erl_node_tables.c, OTP-29.1.1.

pub(crate) mod raw;

use arinsal_etf::{AtomCache, OwnedTerm};
use arinsal_external::EncodeError;
use arinsal_external::dist::{
    DFLAG_DIST_HOPEFULLY, DFLAG_PENDING_CONNECT, DsigEncode, DsigEncodeResult, ErtsAtomCache,
    ErtsAtomCacheMap, ErtsDistOutputBuf,
};
use arinsal_sched::Pid;
use arinsal_term::{HashBucket, HashEntry, HashFunctions, HashValue, Term};
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};

pub(crate) const DFLAG_FRAGMENTS: u64 = 0x0080_0000;
pub(crate) const DFLAG_EXIT_PAYLOAD: u64 = 0x0040_0000;
pub(crate) const DFLAG_SEND_SENDER: u64 = 0x0008_0000;
pub(crate) const DFLAG_BIG_SEQTRACE_LABELS: u64 = 0x0010_0000;
pub(crate) const DFLAG_ALIAS: u64 = 0x8 << 32;
pub(crate) const DFLAG_ALTACT_SIG: u64 = 0x20 << 32;

/// Connection lifecycle for one [`NodeEntry`].
///
/// Port of erts/emulator/beam/erl_node_tables.h (`ERTS_DE_STATE_*`), OTP-29.1.1.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ConnState {
    Idle,
    Pending,
    Connected,
    Exiting,
}

/// One node-table entry, including whether it currently has a connection.
#[derive(Debug)]
pub(crate) struct NodeEntry {
    pub(crate) name: String,
    pub(crate) creation: u32,
    /// Current connection id (masked to 24 bits, matching `ERTS_DIST_CON_ID_MASK`).
    pub(crate) connection_id: u32,
    /// Stable id used as the magic-ref half of a distribution handle.
    pub(crate) entry_ref: u64,
    pub(crate) state: ConnState,
    pub(crate) visible: bool,
    pub(crate) connected: bool,
    pub(crate) dist: Option<DistState>,
    /// Signals queued while the connection is still pending (auto-connect), encoded with
    /// `DFLAG_PENDING_CONNECT` (`dep->out_queue` of a pending entry): `HOPEFUL_DATA` buffers
    /// that `erts_encode_ext_dist_header_finalize` transcodes when they are output.
    pub(crate) pending_out: VecDeque<ErtsDistOutputBuf>,
    /// `dep->mld`: the links and monitors of the current (pending or up) connection.
    pub(crate) mld: Option<std::sync::Arc<crate::monitor_link::MonLnkDist>>,
    /// `dep->sequences`: incomplete incoming signals for this connection.
    pub(crate) sequences: crate::dist::raw::DistSeqTree,
    /// Publish this connection's nodedown before a replacement can publish nodeup.
    pub(crate) pending_nodedown: bool,
    pub(crate) suspended_nodeup: Option<arinsal_sched::SuspendedProcess<crate::Process>>,
}

impl NodeEntry {
    /// Take a connection id and create the link/monitor lists for an idle entry.
    // Port of erts/emulator/beam/erl_node_tables.c (erts_set_dist_entry_pending), OTP-29.1.1.
    pub(crate) fn set_pending(&mut self) {
        debug_assert_eq!(self.state, ConnState::Idle);
        self.connection_id = (self.connection_id + 1) & CON_ID_MASK;
        self.state = ConnState::Pending;
        self.connected = false;
        self.dist = None;
        self.mld = Some(new_mld(&self.name, self.connection_id));
    }

    /// `erts_set_dist_entry_not_connected` after the connection's lists have been detached.
    // Port of erts/emulator/beam/erl_node_tables.c (erts_set_dist_entry_not_connected),
    // OTP-29.1.1.
    pub(crate) fn set_not_connected(&mut self) {
        self.connected = false;
        self.state = ConnState::Idle;
        self.dist = None;
    }
}

/// One element of the dist table: a (potential) connection to a node, keyed by name.
///
/// Port of erts/emulator/beam/erl_node_tables.h (`struct dist_entry_`), OTP-29.1.1. The
/// `Arc` strong count is `dep->refc`: the table, the controlling port
/// (`ERTS_PRTSD_DIST_ENTRY`) and in-flight senders each hold a reference, and the table only
/// erases an entry nobody else references (`try_delete_dist_entry`). `rwmtx` protects the
/// connection state; the table lock protects membership only. Lock order: table, then entry;
/// code holding an entry lock never takes the table lock.
#[derive(Debug)]
#[repr(C)]
pub(crate) struct DistEntry {
    /// First field, as required by `hash_bucket` in erl_node_tables.h.
    hash_bucket: HashBucket,
    /// `dep->refc`, excluding the table's ownership of the allocation.
    refc: AtomicIsize,
    /// `dep->sysname`: atom identity is the key of `erts_dist_table`.
    pub(crate) sysname: arinsal_term::Atom,
    /// `dep->dist_cmd`: the handle of the scheduled dist command task, read and reset
    /// without the entry lock.
    pub(crate) dist_cmd: crate::drv::port_task::ErtsPortTaskHandle,
    /// `dep->rwmtx`: state, connection id, `mld`, the controller's queues and caches.
    rwmtx: parking_lot::Mutex<NodeEntry>,
}

impl HashEntry for DistEntry {}

/// `HashFunctions` for erts `dist_table`, keyed by the node atom's stored hash value.
struct DistTableFunctions;

impl HashFunctions for DistTableFunctions {
    type Entry = DistEntry;
    type Template<'a> = arinsal_term::Atom;

    fn hash(&self, sysname: &arinsal_term::Atom) -> HashValue {
        arinsal_term::global_atoms().hvalue(*sysname).unwrap_or(0)
    }

    fn cmp(&self, sysname: &arinsal_term::Atom, entry: &DistEntry) -> bool {
        entry.sysname == *sysname
    }

    fn alloc(&self, sysname: &arinsal_term::Atom) -> *mut DistEntry {
        let name = dist_entry_name(*sysname);
        raw::alloc_dist_entry(DistEntry {
            hash_bucket: HashBucket::new(),
            refc: AtomicIsize::new(-1),
            sysname: *sysname,
            dist_cmd: crate::drv::port_task::ErtsPortTaskHandle::new(),
            rwmtx: parking_lot::Mutex::new(fresh_entry(name)),
        })
    }

    fn free(&self, addr: usize) {
        raw::free_dist_entry(addr as *mut DistEntry);
    }
}

impl DistEntry {
    /// `erts_de_rwlock(dep)`.
    pub(crate) fn lock(&self) -> parking_lot::MutexGuard<'_, NodeEntry> {
        self.rwmtx.lock()
    }
}

impl AsRef<DistEntry> for DistEntry {
    fn as_ref(&self) -> &DistEntry {
        self
    }
}

/// A counted `DistEntry *` reference, separate from the hash table's owning allocation.
pub(crate) struct DistEntryRef(usize);

impl DistEntryRef {
    fn from_table(dep: &DistEntry, min: isize) -> Self {
        let refc = dep.refc.fetch_add(1, Ordering::AcqRel) + 1;
        debug_assert!(refc >= min);
        if refc < 2 {
            dep.refc.fetch_add(1, Ordering::AcqRel);
        }
        Self(dep as *const DistEntry as usize)
    }

    fn address(&self) -> *mut DistEntry {
        self.0 as *mut DistEntry
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }

    /// Whether this entry is the local node's `erts_this_dist_entry`.
    pub(crate) fn is_this(&self) -> bool {
        self.0 == arinsal_term::this_node_dist_entry_addr()
    }
}

impl Clone for DistEntryRef {
    fn clone(&self) -> Self {
        let entry = raw::dist_entry_ref(self);
        let refc = entry.refc.fetch_add(1, Ordering::AcqRel) + 1;
        debug_assert!(refc >= 2);
        Self(self.0)
    }
}

impl std::fmt::Debug for DistEntryRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("DistEntryRef").field(&self.sysname).finish()
    }
}

impl Deref for DistEntryRef {
    type Target = DistEntry;

    fn deref(&self) -> &Self::Target {
        raw::dist_entry_ref(self)
    }
}

impl Drop for DistEntryRef {
    fn drop(&mut self) {
        let entry = raw::dist_entry_ref(self);
        if entry.refc.fetch_sub(1, Ordering::AcqRel) - 1 == 0 {
            schedule_delete_dist_entry(self.address());
        }
    }
}

/// Controller-owned state for one active distribution connection.
#[derive(Debug)]
pub(crate) struct DistState {
    pub(crate) handle: u64,
    /// Real inet TCP port acting as DistCtrlr, when using the port-controller path.
    pub(crate) port_id: Option<Term>,
    pub(crate) owner: Pid,
    pub(crate) input_handler: Pid,
    pub(crate) output: VecDeque<ErtsDistOutputBuf>,
    /// `dep->finalized_out_queue`: buffers `erts_dist_command` finalized while the port was
    /// busy, written first when it is not.
    pub(crate) finalized_out_queue: VecDeque<ErtsDistOutputBuf>,
    /// `dep->dist_cmd_scheduled`: a dist command task is scheduled or running.
    pub(crate) flushing_output: bool,
    pub(crate) incoming_cache: AtomCache,
    pub(crate) outgoing_cache: ErtsAtomCache,
    /// The atom cache map reused by every signal encoded for this connection; erts keeps it
    /// per scheduler (`erts_get_atom_cache_map`).
    pub(crate) acmp: ErtsAtomCacheMap,
    pub(crate) get_size: bool,
    pub(crate) notify: bool,
    pub(crate) read: u64,
    pub(crate) written: u64,
    pub(crate) pending_bytes: u64,
    pub(crate) busy_limit: u64,
    pub(crate) busy: bool,
    /// `dep->suspended`: the senders suspended on the busy entry.
    pub(crate) suspended: arinsal_sched::ErtsProcList<crate::Process>,
    pub(crate) flags: u64,
}

impl DistState {
    pub(crate) fn new(handle: u64, owner: Pid, flags: u64) -> Self {
        Self {
            handle,
            port_id: None,
            owner,
            input_handler: owner,
            output: VecDeque::new(),
            finalized_out_queue: VecDeque::new(),
            flushing_output: false,
            incoming_cache: AtomCache::new(),
            outgoing_cache: ErtsAtomCache::default(),
            acmp: ErtsAtomCacheMap::default(),
            get_size: false,
            notify: false,
            read: 0,
            written: 0,
            pending_bytes: 0,
            busy_limit: 1024 * 1024,
            busy: false,
            suspended: Default::default(),
            flags,
        }
    }
}

/// Run a `no_trap` encode to `ERTS_DSIG_SEND_PHASE_SEND`.
pub(crate) fn encode_no_trap(
    enc: &mut DsigEncode,
    acmp: Option<&ErtsAtomCacheMap>,
) -> Result<Vec<ErtsDistOutputBuf>, EncodeError> {
    let mut reds = i64::MAX / 2;
    match enc.step(acmp, &mut reds, true)? {
        DsigEncodeResult::Send => Ok(enc.take_obufs()),
        DsigEncodeResult::TooLarge => Err(EncodeError::SystemLimit),
        DsigEncodeResult::Continue => unreachable!("a no_trap encode runs to the end"),
    }
}

/// `dep->dflags` of an entry without a set-up connection: the flags erts gives a pending
/// connection (erl_node_tables.c erts_set_dist_entry_pending), which is what an idle entry
/// gets when a send auto-connects it (dist.c erts_dsig_prepare).
pub(crate) const DFLAG_PENDING_DFLAGS: u64 =
    DFLAG_DIST_MANDATORY | DFLAG_DIST_HOPEFULLY | DFLAG_PENDING_CONNECT;
/// `DFLAG_SPAWN` in erts/emulator/beam/dist.h:64.
pub(crate) const DFLAG_SPAWN: u64 = 1 << 32;

impl NodeEntry {
    /// `dep->dflags`: the set-up connection's flags, else those of a pending connection.
    pub(crate) fn dflags(&self) -> u64 {
        self.dist
            .as_ref()
            .filter(|state| state.handle != 0)
            .map_or(DFLAG_PENDING_DFLAGS, |state| state.flags)
    }
}

/// Encode a signal toward a pending connection (dist.c erts_dsig_send with
/// `DFLAG_PENDING_CONNECT`): one output buffer with the hopeful header. `from` is
/// `ctx->from`.
pub(crate) fn encode_pending(
    control: Term,
    message: Option<Term>,
    from: u64,
) -> Result<ErtsDistOutputBuf, EncodeError> {
    let mut enc = DsigEncode::new(control, message, DFLAG_PENDING_DFLAGS, from);
    let mut obufs = encode_no_trap(&mut enc, None)?;
    debug_assert_eq!(obufs.len(), 1);
    Ok(obufs.pop().expect("a pending signal is one buffer"))
}

#[derive(Clone, Debug)]
pub(crate) struct NodeMonitor {
    pub(crate) pid: Pid,
    pub(crate) node: String,
    pub(crate) references: usize,
}

// Port of erts/emulator/beam/dist.c:6698 (ERTS_NODES_MON_OPT_*), OTP-29.1.1.
const NODES_MON_VISIBLE: i64 = 1 << 0;
const NODES_MON_HIDDEN: i64 = 1 << 1;
const NODES_MON_DOWN_REASON: i64 = 1 << 2;
const NODES_MON_INFO_MAP: i64 = 1 << 3;
const NODES_MON_CONN_ID: i64 = 1 << 4;

// Port of erts/emulator/beam/dist.c:6722 (init_nodes_monitors), OTP-29.1.1.
static NODES_MONITORS: std::sync::LazyLock<Mutex<crate::proc_create::TargetMonitorList>> =
    std::sync::LazyLock::new(|| Mutex::new(crate::proc_create::TargetMonitorList::default()));

#[derive(Clone, Debug)]
pub(crate) struct NodesMonitorEvent {
    pub(crate) pid: Pid,
    pub(crate) key: Term,
    pub(crate) message: OwnedTerm,
}

/// Install or remove an origin monitor keyed by the node monitor options word.
// Port of erts/emulator/beam/dist.c:6732 (erts_monitor_nodes), OTP-29.1.1.
pub(crate) fn erts_monitor_nodes(
    process: &mut crate::Process,
    on: Term,
    options: Term,
) -> Result<Term, crate::VmError> {
    use arinsal_term::atoms;
    let badarg = crate::natives::sys::badarg;
    let enabled = match on.as_atom() {
        Some(atoms::TRUE) => true,
        Some(atoms::FALSE) => false,
        _ => return Err(badarg()),
    };
    let mut opts = 0;
    if options != Term::NIL {
        opts = NODES_MON_INFO_MAP;
        let mut count = 0;
        for (name, value) in [
            ("list", NODES_MON_INFO_MAP),
            ("connection_id", NODES_MON_CONN_ID),
            ("node_type", NODES_MON_VISIBLE | NODES_MON_HIDDEN),
            ("nodedown_reason", NODES_MON_DOWN_REASON),
        ] {
            let Some(option) =
                arinsal_maps::get(options, crate::atom_cache::put(name)).map_err(|_| badarg())?
            else {
                continue;
            };
            count += 1;
            match (name, option.as_atom()) {
                ("list", Some(atoms::TRUE)) => opts &= !value,
                ("node_type", Some(atom)) => {
                    if atom == crate::atom_cache::put("visible").as_atom().expect("atom") {
                        opts |= NODES_MON_VISIBLE;
                    } else if atom == crate::atom_cache::put("hidden").as_atom().expect("atom") {
                        opts |= NODES_MON_HIDDEN;
                    } else if atom == crate::atom_cache::put("all").as_atom().expect("atom") {
                        opts |= value;
                    } else {
                        return Err(badarg());
                    }
                }
                ("connection_id" | "nodedown_reason", Some(atoms::TRUE)) => opts |= value,
                ("connection_id" | "nodedown_reason", Some(atoms::FALSE)) => {}
                _ => return Err(badarg()),
            }
        }
        if arinsal_maps::size(options).map_err(|_| badarg())? != count {
            return Err(badarg());
        }
    }
    let key = Term::make_small(opts);
    let old = if enabled {
        let pid = process.self_pid().expect("node monitor owner");
        let (mut origin, target) = process
            .monitors
            .nodes_monitor_lookup_create(pid.into(), key);
        if let Some(target) = target {
            NODES_MONITORS.lock().unwrap().insert(target);
        }
        origin.increment_nodes_monitor()
    } else if let Some(origin) = process.monitors.remove(key) {
        let old = origin.view().nodes_monitor_count();
        erts_monitor_nodes_delete(origin);
        old
    } else {
        0
    };
    let mut heap = arinsal_term::ProcessHeapHandle(&mut process.heap);
    Ok(arinsal_term::TermBuilder::new(&mut heap).int_from_u64(old as u64))
}

/// Remove the target half of an origin node monitor and release both halves.
// Port of erts/emulator/beam/dist.c (erts_monitor_nodes_delete), OTP-29.1.1.
pub(crate) fn erts_monitor_nodes_delete(origin: crate::proc_create::ProcessMonitor) {
    let target = NODES_MONITORS
        .lock()
        .unwrap()
        .remove_target_of(&origin)
        .expect("node monitor target on the global list");
    crate::proc_create::ProcessMonitor::release_both(origin, target);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NodeKind {
    This,
    Visible,
    Hidden,
    Known,
}

#[derive(Debug)]
pub(crate) struct NodeTables {
    pub(crate) distribution_buffer_busy_limit: u64,
    pub(crate) monitors: Vec<NodeMonitor>,
}

pub(crate) struct NodeTablesGuard(MutexGuard<'static, NodeTables>);

impl Deref for NodeTablesGuard {
    type Target = NodeTables;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for NodeTablesGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Default for NodeTables {
    fn default() -> Self {
        Self {
            distribution_buffer_busy_limit: 1024 * 1024,
            monitors: Vec::new(),
        }
    }
}

static TABLES: OnceLock<Mutex<NodeTables>> = OnceLock::new();
static NEXT_ENTRY_REF: AtomicU64 = AtomicU64::new(1);
/// `erts_dist_table` under `erts_dist_table_rwmtx`; it owns each allocation until `try_delete_dist_entry`.
static DIST_TABLE: OnceLock<RwLock<arinsal_term::Hash>> = OnceLock::new();
/// `ERTS_NODE_TAB_DELAY_GC_INFINITY` (erl_node_tables.h): `ERTS_NODE_TAB_DELAY_GC_MAX + 1`.
pub(crate) const NODE_TAB_DELAY_GC_INFINITY: u64 = 100 * 1000 * 1000 + 1;
static NEXT_CONN_SEED: AtomicU32 = AtomicU32::new(1);

fn dist_table() -> &'static RwLock<arinsal_term::Hash> {
    DIST_TABLE.get_or_init(|| {
        RwLock::new(arinsal_term::Hash::init(
            arinsal_alloc::typed::ErtsAlcType::DIST_TABLE,
            11,
        ))
    })
}

fn intern_node_atom(sysname: &str) -> Option<arinsal_term::Atom> {
    arinsal_term::global_atoms().intern(sysname).ok()
}

fn dist_entry_name(sysname: arinsal_term::Atom) -> String {
    arinsal_term::global_atoms()
        .text(sysname)
        .expect("dist_table keys are atoms in the global atom table")
        .to_owned()
}

pub(crate) fn dist_entry_name_text(sysname: arinsal_term::Atom) -> String {
    dist_entry_name(sysname)
}

/// `erts_find_or_insert_dist_entry`: atom lookup, write-lock insertion on miss, then one ref.
// Port of erts/emulator/beam/erl_node_tables.c (erts_find_or_insert_dist_entry), OTP-29.1.1.
pub(crate) fn find_or_insert_dist_entry_atom(sysname: arinsal_term::Atom) -> DistEntryRef {
    {
        let table = dist_table()
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(dep) = table.get(&DistTableFunctions, &sysname) {
            return DistEntryRef::from_table(dep, 1);
        }
    }
    let mut table = dist_table()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let addr = table.put(&DistTableFunctions, &sysname);
    let dep = table
        .get(&DistTableFunctions, &sysname)
        .expect("hash_put published a dist entry");
    debug_assert_eq!(addr, std::ptr::from_ref(dep) as usize);
    DistEntryRef::from_table(dep, 0)
}

/// `erts_find_dist_entry`: atom lookup with one owned reference for the Rust caller.
pub(crate) fn find_dist_entry_atom(sysname: arinsal_term::Atom) -> Option<DistEntryRef> {
    let table = dist_table()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    table
        .get(&DistTableFunctions, &sysname)
        .map(|dep| DistEntryRef::from_table(dep, 1))
}

fn dist_table_entries() -> Vec<(arinsal_term::Atom, DistEntryRef)> {
    let table = dist_table()
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut entries = Vec::new();
    table.foreach::<DistEntry>(|dep| {
        entries.push((dep.sysname, DistEntryRef::from_table(dep, 1)));
    });
    entries
}

/// `erts_schedule_delete_dist_entry` / `start_timer_delete_dist_entry`.
fn schedule_delete_dist_entry(dep: *mut DistEntry) {
    let delay = arinsal_term::node_tab_delete_delay();
    if delay == 0 {
        prepare_try_delete_dist_entry(dep);
    } else if delay > 0 {
        crate::natives::erl_hl_timer::raw::start_timer_callback(
            delay as u64,
            try_delete_dist_entry_callback,
            dep as usize,
        );
    }
}

fn try_delete_dist_entry_callback(dep: usize) {
    prepare_try_delete_dist_entry(dep as *mut DistEntry);
}

/// `prepare_try_delete_dist_entry`: recheck before taking the table lock.
fn prepare_try_delete_dist_entry(dep: *mut DistEntry) {
    let refc = raw::with_dist_entry(dep, |entry| entry.refc.load(Ordering::Acquire));
    if refc == 0 {
        try_delete_dist_entry(dep);
    } else if raw::with_dist_entry(dep, |entry| entry.refc.fetch_sub(1, Ordering::AcqRel) - 1) == 0
    {
        schedule_delete_dist_entry(dep);
    }
}

/// `try_delete_dist_entry`: remove only after the pending timer reference is the last one.
fn try_delete_dist_entry(dep: *mut DistEntry) {
    let sysname = raw::with_dist_entry(dep, |entry| {
        let mut state = entry.lock();
        if state.state != ConnState::Idle && entry.refc.load(Ordering::Acquire) == 0 {
            debug_assert_eq!(state.state, ConnState::Pending);
            state.state = ConnState::Idle;
            state.connected = false;
            state.mld = None;
            state.dist = None;
            state.pending_out.clear();
        }
        entry.sysname
    });
    let mut table = dist_table()
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(current) = table.get(&DistTableFunctions, &sysname) else {
        return;
    };
    if !std::ptr::eq(current as *const DistEntry, dep as *const DistEntry) {
        return;
    }
    let refc = raw::with_dist_entry(dep, |entry| entry.refc.fetch_sub(1, Ordering::AcqRel) - 1);
    if refc == -1 {
        table.erase(&DistTableFunctions, dep as usize);
    }
    drop(table);
    if refc == 0 {
        schedule_delete_dist_entry(dep);
    }
}

/// `erts_is_alive`: set by `setnode/2` and `set_node_not_alive` under the thread-progress block.
static IS_ALIVE: AtomicBool = AtomicBool::new(false);

/// `no_nodes` (dist.c): the net_kernel plus every connected distribution controller; the node
/// goes not-alive when it drops to zero.
static NO_NODES: AtomicI64 = AtomicI64::new(0);

/// `nodedown.reason` (dist.c): the reason `erts_do_net_exits` of `net_kernel` leaves for
/// `set_node_not_alive`, which reports it with the nodedown message of this node.
static NODEDOWN_REASON: Mutex<Option<String>> = Mutex::new(None);

/// Makes `name` the local node of the node table and publishes it as `erts_this_node`. The
/// caller holds the thread-progress block, so no thread reads the identity while it changes.
// Port of erts/emulator/beam/erl_node_tables.c:1042-1075 (erts_set_this_node), OTP-29.1.1.
pub(crate) fn set_this_node(name: String, creation: u32) -> bool {
    lock().set_local_node(name, creation)
}

/// `erts_is_alive = value`.
pub(crate) fn set_alive(value: bool) {
    IS_ALIVE.store(value, Ordering::Release);
}

/// Port of erts/emulator/beam/dist.c:887 (inc_no_nodes), OTP-29.1.1.
pub(crate) fn inc_no_nodes() {
    NO_NODES.fetch_add(1, Ordering::AcqRel);
}

/// Port of erts/emulator/beam/dist.c:875 (dec_no_nodes), OTP-29.1.1: the last one schedules
/// `set_node_not_alive` on the calling scheduler.
pub(crate) fn dec_no_nodes(runtime: &crate::process::Runtime) {
    if NO_NODES.fetch_sub(1, Ordering::AcqRel) != 1 {
        return;
    }
    let Ok(scheduler) = runtime.scheduler() else {
        return;
    };
    let ix = scheduler.current_run_queue() + 1;
    let scheduler = Arc::clone(scheduler);
    scheduler.erts_schedule_misc_aux_work(ix, {
        let scheduler = Arc::clone(&scheduler);
        move || set_node_not_alive(&scheduler)
    });
}

/// Remember the nodedown reason of this node (`nodedown.reason`).
pub(crate) fn set_nodedown_reason(reason: &str) {
    *NODEDOWN_REASON
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(reason.to_owned());
}

/// Port of erts/emulator/beam/dist.c:854 (set_node_not_alive), OTP-29.1.1: the node goes back
/// to `nonode@nohost` under the thread-progress block and its nodes monitors get nodedown.
fn set_node_not_alive(scheduler: &arinsal_sched::Scheduler<crate::Process>) {
    let nodename = this_node().0.to_owned();
    scheduler.with_thread_progress_blocked(|| {
        debug_assert_eq!(NO_NODES.load(Ordering::Acquire), 0);
        set_this_node("nonode@nohost".into(), 0);
        set_alive(false);
        let reason = NODEDOWN_REASON
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let events = NodeTables::nodes_monitor_events(
            "nodedown",
            &nodename,
            u32::MAX,
            true,
            reason.as_deref().map(OwnedTerm::atom),
        );
        let _ = crate::dist::send_nodes_monitor_events(scheduler, events);
    });
}

pub(crate) fn lock() -> NodeTablesGuard {
    NodeTablesGuard(
        TABLES
            .get_or_init(|| Mutex::new(NodeTables::default()))
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    )
}

/// `erts_this_node`: the local node name and creation, read without the table lock.
///
/// Port of erts/emulator/beam/erl_node_tables.c (erts_this_node), OTP-29.1.1: published by
/// [`set_this_node`] and only changed by `setnode/2`.
pub(crate) fn this_node() -> (&'static str, u32) {
    let (atom, creation) = arinsal_term::this_node();
    (
        arinsal_term::global_atoms()
            .text(atom)
            .unwrap_or("nonode@nohost"),
        creation,
    )
}

/// `erts_is_alive`.
pub(crate) fn is_alive() -> bool {
    IS_ALIVE.load(Ordering::Acquire)
}

/// `find_dist_entry`: a reference to the entry for `sysname`, holding the table lock only for
/// the lookup.
// Port of erts/emulator/beam/erl_node_tables.c (erts_find_dist_entry), OTP-29.1.1.
pub(crate) fn find_dist_entry(sysname: &str) -> Option<DistEntryRef> {
    find_dist_entry_atom(arinsal_term::global_atoms().get(sysname)?)
}

/// `external_dist_entry(term)`, while the boxed term still holds its node reference.
// Port of erts/emulator/beam/erl_term.h (external_dist_entry), OTP-29.1.1.
pub(crate) fn external_dist_entry(term: Term) -> Option<DistEntryRef> {
    raw::dist_entry_ref_from_addr(arinsal_term::raw::external_dist_entry_addr(term)?)
}

/// Atom-keyed snapshot of `erts_dist_table`; every returned entry owns one reference.
pub(crate) fn dist_entries() -> Vec<(arinsal_term::Atom, DistEntryRef)> {
    dist_table_entries()
}

/// `erts_prtsd_get(prt, ERTS_PRTSD_DIST_ENTRY)` of `port_id`; callers check
/// `dep->cid == prt->common.id` under the entry lock.
// Port of erts/emulator/beam/dist.c:3999 (erts_dist_command), OTP-29.1.1.
/// `erts_this_dist_entry`: the dist entry of this node, set by `erts_set_this_node`
/// (setnode_2); net_kernel holds it as its `ERTS_PSD_DIST_ENTRY` while the node is alive.
// Port of erts/emulator/beam/erl_node_tables.c (erts_this_dist_entry), OTP-29.1.1.
pub(crate) fn erts_this_dist_entry() -> Option<DistEntryRef> {
    crate::node_tables::raw::dist_entry_ref_from_addr(arinsal_term::this_node_dist_entry_addr())
}

pub(crate) fn port_dist_entry(
    runtime: &crate::process::Runtime,
    port_id: Term,
) -> Option<DistEntryRef> {
    runtime
        .ports
        .lookup_raw(port_id, |port| port.dist_entry())
        .flatten()
}

/// `dep->cid == port`: `port_id` is the controller of the entry's current connection.
pub(crate) fn dep_controls_port(dep: &DistEntry, port_id: Term) -> bool {
    dep.lock()
        .dist
        .as_ref()
        .is_some_and(|state| state.port_id == Some(port_id))
}

const CON_ID_MASK: u32 = 0x00ff_ffff;

/// Port of erts/emulator/beam/erl_node_tables.c (erts_set_dist_entry_pending: the new
/// connection's `ErtsMonLnkDist`), OTP-29.1.1.
pub(crate) fn new_mld(
    node: &str,
    connection_id: u32,
) -> std::sync::Arc<crate::monitor_link::MonLnkDist> {
    let sysname = arinsal_term::global_atoms()
        .intern(node)
        .map_or(0, |atom| atom.0);
    std::sync::Arc::new(crate::monitor_link::MonLnkDist::with_connection(
        sysname,
        connection_id,
    ))
}

fn fresh_entry(name: String) -> NodeEntry {
    NodeEntry {
        name,
        creation: 0,
        connection_id: NEXT_CONN_SEED.fetch_add(1, Ordering::Relaxed) & CON_ID_MASK,
        entry_ref: NEXT_ENTRY_REF.fetch_add(1, Ordering::Relaxed),
        state: ConnState::Idle,
        visible: true,
        connected: false,
        dist: None,
        pending_out: VecDeque::new(),
        mld: None,
        sequences: Default::default(),
        pending_nodedown: false,
        suspended_nodeup: None,
    }
}

impl NodeTables {
    pub(crate) fn set_distribution_buffer_busy_limit(&mut self, limit: u64) {
        if !is_alive() {
            self.distribution_buffer_busy_limit = limit.max(1);
        }
    }

    /// The entry whose current connection has distribution handle `handle` (the
    /// `DistEntry` pointer of an erts dhandle).
    pub(crate) fn dep_by_handle(&self, handle: u64) -> Option<DistEntryRef> {
        dist_entries().into_iter().find_map(|(_, dep)| {
            let matches = dep
                .lock()
                .dist
                .as_ref()
                .is_some_and(|state| state.handle == handle);
            matches.then_some(dep)
        })
    }

    /// The entry a distribution handle `{ConnId, Ref}` names, while that connection is up
    /// (erts `erts_dhandle_to_dist_entry` plus its connection id check).
    pub(crate) fn dep_by_dhandle(&self, conn_id: u32, entry_ref: u64) -> Option<DistEntryRef> {
        dist_entries().into_iter().find_map(|(_, dep)| {
            let entry = dep.lock();
            let matches = entry.entry_ref == entry_ref
                && entry.connection_id == conn_id
                && entry.dist.is_some();
            drop(entry);
            matches.then_some(dep)
        })
    }

    /// `erts_find_or_insert_dist_entry`.
    // Port of erts/emulator/beam/erl_node_tables.c (erts_find_or_insert_dist_entry), OTP-29.1.1.
    pub(crate) fn find_or_insert(&mut self, sysname: &str) -> Option<DistEntryRef> {
        Some(find_or_insert_dist_entry_atom(intern_node_atom(sysname)?))
    }

    /// Return whether a pid's distribution entry advertises Unicode I/O.
    ///
    /// Port of erts/emulator/beam/dist.c:6670 (net_kernel_dflag_unicode_io_1), OTP-29.1.1.
    pub(crate) fn pid_unicode_io(&self, node: &str) -> bool {
        if node == this_node().0 {
            return true;
        }
        find_dist_entry(node).is_some_and(|dep| {
            dep.lock()
                .dist
                .as_ref()
                .is_some_and(|dist| dist.flags & DFLAG_UNICODE_IO != 0)
        })
    }

    /// Port of erts/emulator/beam/dist.c:4978 (setnode_2), OTP-29.1.1.
    pub(crate) fn set_local_node(&mut self, name: String, creation: u32) -> bool {
        if !is_node_name(&name) {
            return false;
        }
        let Ok(sysname) = arinsal_term::global_atoms().intern(&name) else {
            return false;
        };
        // `node_table_alloc` obtains the canonical dist entry while `erts_set_this_node`
        // publishes the matching `(sysname, creation)` node entry.
        arinsal_term::set_this_node(sysname, creation);
        let dist_entry = find_or_insert_dist_entry_atom(sysname);
        let mut dep = dist_entry.lock();
        dep.name = name;
        dep.creation = creation;
        true
    }

    /// Port of erts/emulator/beam/dist.c:5588 (erts_internal_new_connection_1), OTP-29.1.1.
    ///
    /// Returns `(connection_id, entry_ref)` for the distribution handle.
    pub(crate) fn new_connection(&mut self, node: &str) -> Option<(u32, u64)> {
        if node == this_node().0 {
            return None;
        }
        let dep = self.find_or_insert(node)?;
        let mut entry = dep.lock();
        if entry.state == ConnState::Idle {
            entry.set_pending();
        }
        Some((entry.connection_id, entry.entry_ref))
    }

    /// Port of erts/emulator/beam/dist.c:5693 (erts_internal_abort_pending_connection_2), OTP-29.1.1.
    ///
    /// Returns `Ok(true)` when the abort applied to a non-connected entry (OTP
    /// returns `true` when `was_connected` is false).
    pub(crate) fn abort_pending(
        &mut self,
        node: &str,
        conn_id: u32,
        entry_ref: u64,
    ) -> Option<bool> {
        if node == this_node().0 {
            return None;
        }
        let dep = find_dist_entry(node)?;
        let mut entry = dep.lock();
        if entry.entry_ref != entry_ref {
            return None;
        }
        if entry.connection_id != conn_id {
            return Some(true);
        }
        let was_connected = entry.state == ConnState::Connected;
        if entry.state == ConnState::Pending {
            entry.state = ConnState::Idle;
            entry.connected = false;
            entry.dist = None;
            entry.mld = None;
            entry.pending_out.clear();
        }
        Some(!was_connected)
    }

    /// Port of erts/emulator/beam/erl_node_tables.c:733 (set connected dist entry), OTP-29.1.1.
    #[cfg(test)]
    pub(crate) fn connect(
        &mut self,
        name: String,
        creation: u32,
        connection_id: u32,
        visible: bool,
    ) {
        let mld = Some(new_mld(&name, connection_id));
        let Some(dep) = self.find_or_insert(&name) else {
            return;
        };
        let mut entry = dep.lock();
        // Port of erl_node_tables.c (erts_set_dist_entry_connected), OTP-29.1.1: the entry is
        // updated in place; references to it stay valid.
        entry.creation = creation;
        entry.connection_id = connection_id;
        entry.state = ConnState::Connected;
        entry.visible = visible;
        entry.connected = true;
        entry.dist = None;
        entry.pending_out.clear();
        entry.mld = mld;
    }

    /// Record a monitor and return true when an immediate down event is due.
    pub(crate) fn monitor(&mut self, pid: Pid, node: String, enabled: bool) -> bool {
        if node == this_node().0 {
            return false;
        }
        if !enabled {
            if let Some(index) = self
                .monitors
                .iter()
                .position(|monitor| monitor.pid == pid && monitor.node == node)
            {
                if self.monitors[index].references > 1 {
                    self.monitors[index].references -= 1;
                } else {
                    self.monitors.remove(index);
                }
            }
            return false;
        }
        if let Some(monitor) = self
            .monitors
            .iter_mut()
            .find(|monitor| monitor.pid == pid && monitor.node == node)
        {
            monitor.references += 1;
        } else {
            self.monitors.push(NodeMonitor {
                pid,
                node: node.clone(),
                references: 1,
            });
        }
        // Port of erts/emulator/beam/dist.c (monitor_node), OTP-29.1.1.
        // A monitor observing an idle or pending entry reports nodedown without changing it.
        self.find_or_insert(&node)
            .is_none_or(|dep| !dep.lock().connected)
    }

    /// Forget all node monitor registrations owned by a terminating process.
    pub(crate) fn forget_node_monitors(&mut self, pid: Pid) {
        self.monitors.retain(|monitor| monitor.pid != pid);
    }

    /// Build nodeup/nodedown notifications for subscriptions matching this connection.
    /// Port of erts/emulator/beam/dist.c:7040-7090 (`send_nodes_mon_msgs`), OTP-29.1.1.
    pub(crate) fn nodes_monitor_events(
        what: &str,
        node: &str,
        connection_id: u32,
        visible: bool,
        reason: Option<OwnedTerm>,
    ) -> Vec<NodesMonitorEvent> {
        let node_type = if visible { "visible" } else { "hidden" };
        let node_term = OwnedTerm::Atom(node.to_owned());
        let monitors = NODES_MONITORS
            .lock()
            .unwrap()
            .iter()
            .map(|monitor| {
                let pid = Pid::from_internal(monitor.other());
                let key = monitor.nodes_monitor_key();
                (pid, key)
            })
            .collect::<Vec<_>>();
        monitors
            .into_iter()
            .filter_map(|(pid, key)| {
                let opts = key.as_small().expect("node monitor options");
                let node_types = opts & (NODES_MON_VISIBLE | NODES_MON_HIDDEN);
                if visible {
                    if node_types != 0 && node_types & NODES_MON_VISIBLE == 0 {
                        return None;
                    }
                } else if node_types & NODES_MON_HIDDEN == 0 {
                    return None;
                }
                let event = if opts == 0 {
                    OwnedTerm::Tuple(vec![OwnedTerm::atom(what), node_term.clone()])
                } else {
                    let mut info = Vec::new();
                    if node_types != 0 {
                        info.push((OwnedTerm::atom("node_type"), OwnedTerm::atom(node_type)));
                    }
                    if what == "nodedown" && opts & NODES_MON_DOWN_REASON != 0 {
                        info.push((
                            OwnedTerm::atom("nodedown_reason"),
                            reason
                                .clone()
                                .unwrap_or_else(|| OwnedTerm::atom("connection_closed")),
                        ));
                    }
                    let info = if opts & NODES_MON_INFO_MAP != 0 {
                        if opts & NODES_MON_CONN_ID != 0 {
                            info.push((
                                OwnedTerm::atom("connection_id"),
                                if connection_id == u32::MAX {
                                    OwnedTerm::atom("undefined")
                                } else {
                                    OwnedTerm::Int(i64::from(connection_id))
                                },
                            ));
                        }
                        OwnedTerm::Map(info)
                    } else {
                        if opts & NODES_MON_CONN_ID != 0 {
                            info.push((
                                OwnedTerm::atom("connection_id"),
                                if connection_id == u32::MAX {
                                    OwnedTerm::atom("undefined")
                                } else {
                                    OwnedTerm::Int(i64::from(connection_id))
                                },
                            ));
                        }
                        OwnedTerm::List {
                            elems: info
                                .into_iter()
                                .rev()
                                .map(|(key, value)| OwnedTerm::Tuple(vec![key, value]))
                                .collect(),
                            tail: Box::new(OwnedTerm::Nil),
                        }
                    };
                    OwnedTerm::Tuple(vec![OwnedTerm::atom(what), node_term.clone(), info])
                };
                Some(NodesMonitorEvent {
                    pid,
                    key,
                    message: event,
                })
            })
            .collect()
    }

    /// Remove a connection and return its subscribed monitors for nodedown delivery.
    /// Take `dep->mld` before the connection state goes (dist.c erts_do_net_exits).
    pub(crate) fn take_mld(
        &mut self,
        node: &str,
    ) -> Option<std::sync::Arc<crate::monitor_link::MonLnkDist>> {
        find_dist_entry(node)?.lock().mld.take()
    }

    /// Per-node monitors detached by the connection exit.
    pub(crate) fn node_watchers(&self, node: &str) -> Vec<NodeMonitor> {
        self.monitors
            .iter()
            .filter(|monitor| monitor.node == node)
            .cloned()
            .collect()
    }
}

pub(crate) fn is_node_name(name: &str) -> bool {
    let Some((short, host)) = name.split_once('@') else {
        return false;
    };
    !short.is_empty() && !host.is_empty() && !host.contains('@')
}

/// Distribution capability record returned by `erts_internal:get_dflags/0`.
///
/// Values match OTP-29.1.1 `DFLAG_DIST_*` on this platform (verified against `erl`).
pub(crate) const DFLAG_DIST_DEFAULT: u64 = 468_283_523_004;
pub(crate) const DFLAG_DIST_MANDATORY: u64 = 17_230_663_572;
pub(crate) const DFLAG_DIST_ADDABLE: u64 = 468_283_523_004;
pub(crate) const DFLAG_DIST_REJECTABLE: u64 = 8_396_866;
pub(crate) const DFLAG_DIST_STRICT_ORDER: u64 = 8_192;
pub(crate) const DFLAG_UNICODE_IO: u64 = 0x1000;

static TEST_REMOVE_DFLAGS: AtomicU64 = AtomicU64::new(0);

/// Set or read the distribution flags masked by the internal-state test BIF.
/// Port of erts/emulator/beam/dist.c:185 and erl_bif_info.c:5378, OTP-29.1.1.
pub(crate) fn test_remove_dflags(value: Option<u64>) -> u64 {
    if let Some(value) = value {
        TEST_REMOVE_DFLAGS.store(value, Ordering::Release);
    }
    TEST_REMOVE_DFLAGS.load(Ordering::Acquire)
}

/// Apply `+zdntgc` at boot.
// Port of erts/emulator/beam/erl_node_tables.c (erts_init_node_tables), OTP-29.1.1.
pub(crate) fn init_node_tab_delete_delay(flag: Option<arinsal_args::DelayedNodeTableGc>) {
    use arinsal_args::DelayedNodeTableGc;
    let milliseconds = match flag {
        None => 60 * 1000,
        Some(DelayedNodeTableGc::Infinity) => -1,
        Some(DelayedNodeTableGc::Seconds(secs)) => i64::from(secs) * 1000,
    };
    arinsal_term::set_node_tab_delete_delay(milliseconds);
}

/// The delay in seconds that `system_info(delayed_node_table_gc)` reports, rounded up;
/// `NODE_TAB_DELAY_GC_INFINITY` for "never".
// Port of erts/emulator/beam/erl_node_tables.c (erts_delayed_node_table_gc), OTP-29.1.1.
pub(crate) fn delayed_node_table_gc() -> u64 {
    match arinsal_term::node_tab_delete_delay() {
        delay if delay < 0 => NODE_TAB_DELAY_GC_INFINITY,
        0 => 0,
        delay => ((delay - 1) / 1000 + 1) as u64,
    }
}

/// Set the delayed node table deletion interval used by the internal-state test BIF.
/// Port of erts/emulator/beam/erl_node_tables.c:2571-2579, OTP-29.1.1.
pub(crate) fn test_node_tab_delayed_delete(milliseconds: i64) {
    arinsal_term::set_node_tab_delete_delay(if milliseconds < 0 { -1 } else { milliseconds });
}

#[cfg(test)]
mod tests {
    use super::{
        ConnState, DistEntryRef, NodeTables, find_dist_entry, test_node_tab_delayed_delete,
    };
    use similar_asserts::assert_eq;

    fn setup(milliseconds: i64) {
        arinsal_difftest::start_test_allocators();
        test_node_tab_delayed_delete(milliseconds);
    }

    fn entry(node: &str) -> DistEntryRef {
        find_dist_entry(node).expect("test node has a distribution entry")
    }

    #[test]
    fn node_table_entries_share_the_atom_keyed_dist_entry() {
        setup(0);
        let sysname = arinsal_term::global_atoms()
            .intern("dist_entry_node_table@localhost")
            .unwrap();
        let first = arinsal_term::Node::new(sysname, 4);
        let second = arinsal_term::Node::new(sysname, 5);
        let entry = entry("dist_entry_node_table@localhost");
        assert_eq!(
            first.entry().dist_entry_addr(),
            second.entry().dist_entry_addr()
        );
        assert_eq!(first.entry().dist_entry_addr(), entry.address() as usize);
    }

    #[test]
    fn set_local_node_replaces_the_local_entry() {
        setup(0);
        let mut tables = NodeTables::default();
        assert!(tables.set_local_node("test@localhost".into(), 4));
        assert_eq!(super::this_node(), ("test@localhost", 4));
        assert_eq!(entry("test@localhost").lock().creation, 4);
        assert!(tables.set_local_node("nonode@nohost".into(), 0));
        assert_eq!(super::this_node(), ("nonode@nohost", 0));
        assert!(find_dist_entry("test@localhost").is_none());
    }

    #[test]
    fn set_local_node_rejects_invalid_names() {
        setup(-1);
        let mut tables = NodeTables::default();
        assert!(!tables.set_local_node("missing-host".into(), 4));
    }

    #[test]
    fn monitor_node_creates_known_entry_and_reports_watchers() {
        setup(-1);
        let mut tables = NodeTables::default();
        assert!(tables.set_local_node("test@localhost".into(), 4));
        let pid = arinsal_sched::Pid::new(1, 0);
        assert!(tables.monitor(pid, "unknown@host".into(), true));
        assert_eq!(entry("unknown@host").lock().state, ConnState::Idle);
        let watchers = tables.node_watchers("unknown@host");
        assert_eq!(watchers.len(), 1);
        assert_eq!(watchers[0].pid, pid);
        assert_eq!(watchers[0].node, "unknown@host");
    }

    #[test]
    fn connected_node_is_reported_with_connection_metadata() {
        setup(-1);
        let mut tables = NodeTables::default();
        tables.connect("peer@localhost".into(), 9, 12, true);
        let dep = entry("peer@localhost");
        let entry = dep.lock();
        assert!(entry.connected);
        assert!(entry.visible);
        assert_eq!(entry.creation, 9);
        assert_eq!(entry.connection_id, 12);
        assert_eq!(entry.state, ConnState::Connected);
    }

    #[test]
    fn new_connection_moves_idle_to_pending_and_reuses_id() {
        setup(-1);
        let mut tables = NodeTables::default();
        assert!(tables.set_local_node("a@host".into(), 4));
        let (id1, ref1) = tables.new_connection("b@host").unwrap();
        {
            let dep = entry("b@host");
            let entry = dep.lock();
            assert_eq!(entry.state, ConnState::Pending);
            assert_eq!(entry.connection_id, id1);
            assert_eq!(entry.entry_ref, ref1);
        }
        let (id2, ref2) = tables.new_connection("b@host").unwrap();
        assert_eq!(id1, id2);
        assert_eq!(ref1, ref2);
    }

    #[test]
    fn new_connection_accepts_unqualified_node_atoms() {
        setup(-1);
        let mut tables = NodeTables::default();
        assert!(tables.set_local_node("a@host".into(), 4));
        let (id, entry_ref) = tables.new_connection("gurka").unwrap();
        let dep = entry("gurka");
        let entry = dep.lock();
        assert_eq!(entry.state, ConnState::Pending);
        assert_eq!(entry.connection_id, id);
        assert_eq!(entry.entry_ref, entry_ref);
    }

    #[test]
    fn abort_pending_clears_pending_and_rejects_local() {
        setup(-1);
        let mut tables = NodeTables::default();
        assert!(tables.set_local_node("a@host".into(), 4));
        let (id, eref) = tables.new_connection("b@host").unwrap();
        assert_eq!(tables.abort_pending("b@host", id, eref), Some(true));
        assert_eq!(entry("b@host").lock().state, ConnState::Idle);
        assert!(tables.abort_pending("a@host", id, eref).is_none());
    }
}
