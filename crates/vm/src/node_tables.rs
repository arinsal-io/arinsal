//! Runtime-wide node names, distribution entries, and node monitors.
//! Port of erts/emulator/beam/erl_node_tables.c, OTP-29.1.1.

pub(crate) mod raw;

use crate::Pid;
use arinsal_etf::AtomCache;
use arinsal_external::EncodeError;
use arinsal_external::dist::{
    DFLAG_DIST_HOPEFULLY, DFLAG_PENDING_CONNECT, DsigEncode, DsigEncodeResult, ErtsAtomCache,
    ErtsAtomCacheMap, ErtsDistOutputBuf,
};
use arinsal_term::{Atom, HashBucket, HashEntry, HashFunctions, HashValue, Term};
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};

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
    pub(crate) suspended_nodeup: Option<crate::SuspendedProcess>,
}

impl NodeEntry {
    /// Take a connection id and create the link/monitor lists for an idle entry.
    // Port of erts/emulator/beam/erl_node_tables.c (erts_set_dist_entry_pending), OTP-29.1.1.
    pub(crate) fn set_pending(&mut self, sysname: Atom) {
        debug_assert_eq!(self.state, ConnState::Idle);
        self.connection_id = (self.connection_id + 1) & CON_ID_MASK;
        self.state = ConnState::Pending;
        self.connected = false;
        self.dist = None;
        self.mld = Some(new_mld(sysname, self.connection_id));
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

/// One element of the dist table: a (potential) connection to a node, keyed by atom.
///
/// Port of erts/emulator/beam/erl_node_tables.h (`struct dist_entry_`), OTP-29.1.1. Each entry
/// lives inline in its `ERTS_ALC_T_DIST_ENTRY` magic binary (`ErtsDistEntry2Bin(dep)`), whose
/// `intern.refc` counts `DistEntryRef`s, `ErlNode`s, controlling ports/processes, and live
/// dhandle magic refs. `erts_dist_entry_destructor` defers removal via
/// `erts_schedule_delete_dist_entry` (`erts_schedule_thr_prgr_later_op` ->
/// `start_timer_delete_dist_entry` -> `prepare_try_delete_dist_entry` -> `try_delete_dist_entry`)
/// until `try_delete_dist_entry` unlinks the entry at `refc == -1`. `rwmtx` protects connection
/// state; `erts_dist_table_rwmtx` protects membership only. Lock order: entry, then table.
#[repr(C)]
pub(crate) struct DistEntry {
    /// First field, as required by `hash_bucket` in erl_node_tables.h.
    hash_bucket: HashBucket,
    /// `dep->sysname`: atom identity is the key of `erts_dist_table`.
    pub(crate) sysname: Atom,
    /// `dep->dist_cmd`: the handle of the scheduled dist command task, read and reset
    /// without the entry lock.
    pub(crate) dist_cmd: crate::drv::port_task::ErtsPortTaskHandle,
    /// `dep->later_op`: intrusive node queued by `erts_schedule_delete_dist_entry` on
    /// `erts_schedule_thr_prgr_later_op`.
    later_op: crate::ErtsThrPrgrLaterOp,
    /// `dep->rwmtx`: state, connection id, `mld`, the controller's queues and caches.
    rwmtx: parking_lot::Mutex<NodeEntry>,
}

impl std::fmt::Debug for DistEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DistEntry")
            .field("sysname", &self.sysname)
            .field("rwmtx", &self.rwmtx)
            .finish_non_exhaustive()
    }
}

impl HashEntry for DistEntry {}

/// `HashFunctions` for erts `dist_table`, keyed by the node atom's stored hash value.
struct DistTableFunctions;

impl HashFunctions for DistTableFunctions {
    type Entry = DistEntry;
    type Template<'a> = Atom;

    fn hash(&self, sysname: &Atom) -> HashValue {
        arinsal_term::global_atoms().hvalue(*sysname).unwrap_or(0)
    }

    fn cmp(&self, sysname: &Atom, entry: &DistEntry) -> bool {
        entry.sysname == *sysname
    }

    fn alloc(&self, sysname: &Atom) -> *mut DistEntry {
        let name = dist_entry_name(*sysname);
        raw::alloc_dist_entry(DistEntry {
            hash_bucket: HashBucket::new(),
            sysname: *sysname,
            dist_cmd: crate::drv::port_task::ErtsPortTaskHandle::new(),
            later_op: crate::ErtsThrPrgrLaterOp::new(),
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

/// A counted `DistEntry *` reference, sharing `ErtsDistEntry2Bin(dep)->intern.refc`.
pub(crate) struct DistEntryRef(usize);

impl DistEntryRef {
    fn from_table(dep: &DistEntry, min: isize) -> Self {
        let refc = raw::de_refc_inc_read(dep);
        debug_assert!(refc >= min);
        if refc < 2 {
            raw::de_refc_inc(dep);
        }
        Self(dep as *const DistEntry as usize)
    }

    /// Retain one reference from an already-live `DistEntry` borrow (e.g. a live dhandle).
    // Port of erts/emulator/beam/erl_node_tables.c:110 (erts_ref_dist_entry), OTP-29.1.1.
    fn from_live(dep: &DistEntry) -> Self {
        if raw::de_refc_inc_read(dep) == 1 {
            raw::de_refc_inc(dep);
        }
        Self(dep as *const DistEntry as usize)
    }

    #[cfg(test)]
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
        Self::from_live(raw::dist_entry_ref(self))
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
        raw::de_refc_dec(raw::dist_entry_ref(self));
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
    pub(crate) suspended: crate::ErtsProcList,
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

// Port of erts/emulator/beam/dist.c:6698 (ERTS_NODES_MON_OPT_*), OTP-29.1.1.
const NODES_MON_VISIBLE: i64 = 1 << 0;
const NODES_MON_HIDDEN: i64 = 1 << 1;
const NODES_MON_DOWN_REASON: i64 = 1 << 2;
const NODES_MON_INFO_MAP: i64 = 1 << 3;
const NODES_MON_CONN_ID: i64 = 1 << 4;

/// Heap words required for a flatmap with `size` entries (`0..=32`).
// Port of erts/emulator/beam/erl_map.c:673 (erts_map_from_ks_and_vs), OTP-29.1.1.
#[inline]
pub(crate) const fn info_map_words(size: usize) -> usize {
    if size == 0 { 3 } else { 4 + 2 * size }
}

/// Build a small flatmap directly in `info_map_words(pairs.len())` reserved heap words
/// (`0 <= pairs.len() <= 32`, unique keys).
// Port of erts/emulator/beam/erl_map.c:673 (erts_map_from_ks_and_vs), OTP-29.1.1.
pub(crate) fn bld_info_map<H: arinsal_term::HeapAlloc + ?Sized>(
    builder: &mut arinsal_term::TermBuilder<'_, H>,
    pairs: &mut [(Term, Term)],
) -> Term {
    // Port of erts/emulator/beam/erl_map.h:185 (MAP_HEADER_FLATMAP), OTP-29.1.1.
    const MAP_HEADER_FLATMAP: u64 = 0x12c;
    let n = pairs.len();
    debug_assert!(n <= 32);
    if n == 0 {
        let mut block = builder.reserve_boxed_words(3, 0);
        block.write_header(MAP_HEADER_FLATMAP);
        block.write_header(0);
        block.write_term(arinsal_term::global_empty_tuple());
        return block.finish();
    }
    pairs.sort_by(|a, b| arinsal_term::flat_key_cmp(a.0, b.0).cmp(&0));
    debug_assert!(
        pairs
            .windows(2)
            .all(|w| arinsal_term::flat_key_cmp(w[0].0, w[1].0) < 0)
    );
    let mut block = builder.reserve_boxed_words(4 + 2 * n, 0);
    block.write_header((n as u64) << 6);
    for &(key, _) in pairs.iter() {
        block.write_term(key);
    }
    let key_tuple = block.term_at(0);
    block.write_header(MAP_HEADER_FLATMAP);
    block.write_header(n as u64);
    block.write_term(key_tuple);
    for &(_, value) in pairs.iter() {
        block.write_term(value);
    }
    block.finish_at(n + 1)
}

/// Install or remove an origin monitor keyed by the node monitor options word.
// Port of erts/emulator/beam/dist.c:6732 (erts_monitor_nodes), OTP-29.1.1.
pub(crate) fn erts_monitor_nodes(p: &mut crate::CP<'_>, on: Term, options: Term) -> Term {
    use crate::natives::bif::erts_bif_prep_error;
    use arinsal_term::atoms;
    let badarg = |p: &mut crate::CP<'_>| erts_bif_prep_error(p, arinsal_term::exc::EXC_BADARG);
    let enabled = match on.as_atom() {
        Some(atoms::TRUE) => true,
        Some(atoms::FALSE) => false,
        _ => return badarg(p),
    };
    let mut opts = 0;
    if options != Term::NIL {
        let Ok(map) = arinsal_maps::checked_map(options) else {
            return badarg(p);
        };
        opts = NODES_MON_INFO_MAP;
        let mut no_opts = 0;
        if let Some(option) = map.get(Term::atom(atoms::LIST)) {
            if option != Term::atom(atoms::TRUE) {
                return badarg(p);
            }
            opts &= !NODES_MON_INFO_MAP;
            no_opts += 1;
        }
        if let Some(option) = map.get(Term::atom(atoms::CONNECTION_ID)) {
            match option.as_atom() {
                Some(atoms::TRUE) => opts |= NODES_MON_CONN_ID,
                Some(atoms::FALSE) => {}
                _ => return badarg(p),
            }
            no_opts += 1;
        }
        if let Some(option) = map.get(Term::atom(atoms::NODE_TYPE)) {
            match option.as_atom() {
                Some(atoms::VISIBLE) => opts |= NODES_MON_VISIBLE,
                Some(atoms::HIDDEN) => opts |= NODES_MON_HIDDEN,
                Some(atoms::ALL) => opts |= NODES_MON_VISIBLE | NODES_MON_HIDDEN,
                _ => return badarg(p),
            }
            no_opts += 1;
        }
        if let Some(option) = map.get(Term::atom(atoms::NODEDOWN_REASON)) {
            match option.as_atom() {
                Some(atoms::TRUE) => opts |= NODES_MON_DOWN_REASON,
                Some(atoms::FALSE) => {}
                _ => return badarg(p),
            }
            no_opts += 1;
        }
        if no_opts != map.size() {
            return badarg(p);
        }
    }
    let key = Term::make_small(opts);
    let old = if enabled {
        let pid = p.process().self_pid().expect("node monitor owner");
        let (mut origin, target) = p
            .monitors_mut()
            .nodes_monitor_lookup_create(pid.into(), key);
        if let Some(target) = target {
            raw::lock_nodes_monitors().insert(target);
        }
        origin.increment_nodes_monitor()
    } else if let Some(origin) = p.monitors_mut().remove(key) {
        let old = origin.view().nodes_monitor_count();
        erts_monitor_nodes_delete(origin);
        old
    } else {
        0
    };
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    arinsal_term::TermBuilder::new(&mut heap).int_from_u64(old as u64)
}

/// Remove the target half of an origin node monitor and release both halves.
// Port of erts/emulator/beam/dist.c (erts_monitor_nodes_delete), OTP-29.1.1.
pub(crate) fn erts_monitor_nodes_delete(origin: crate::proc_create::ProcessMonitor) {
    let target = raw::lock_nodes_monitors()
        .remove_target_of(&origin)
        .expect("node monitor target on the global list");
    crate::proc_create::ProcessMonitor::release_both(origin, target);
}

pub(crate) use raw::erts_processes_monitoring_nodes;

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
        }
    }
}

static TABLES: OnceLock<Mutex<NodeTables>> = OnceLock::new();
/// `ERTS_NODE_TAB_DELAY_GC_INFINITY` (erl_node_tables.h): `ERTS_NODE_TAB_DELAY_GC_MAX + 1`.
pub(crate) const NODE_TAB_DELAY_GC_INFINITY: u64 = 100 * 1000 * 1000 + 1;
static NEXT_CONN_SEED: AtomicU32 = AtomicU32::new(1);

/// Initializes `erts_dist_table`, which owns each allocation until `try_delete_dist_entry`.
// Port of erts/emulator/beam/erl_node_tables.c (erts_init_node_tables), OTP-29.1.1.
pub fn erts_init_node_tables() {
    raw::init_dist_table();
}

/// Initializes the global `monitor_nodes` subscription list.
// Port of erts/emulator/beam/dist.c (init_dist -> init_nodes_monitors), OTP-29.1.1.
pub(crate) fn init_dist() {
    raw::init_nodes_monitors();
}

fn dist_entry_name(sysname: Atom) -> String {
    arinsal_term::global_atoms()
        .text(sysname)
        .expect("dist_table keys are atoms in the global atom table")
        .to_owned()
}

/// `erts_find_or_insert_dist_entry`: atom lookup, write-lock insertion on miss, then one ref.
// Port of erts/emulator/beam/erl_node_tables.c:352 (erts_find_or_insert_dist_entry), OTP-29.1.1.
pub(crate) fn find_or_insert_dist_entry(sysname: Atom) -> DistEntryRef {
    {
        let table = raw::dist_table_rlock();
        if let Some(dep) = table.get(&DistTableFunctions, &sysname) {
            return DistEntryRef::from_table(dep, 1);
        }
    }
    let mut table = raw::dist_table_rwlock();
    let addr = table.put(&DistTableFunctions, &sysname);
    let dep = table
        .get(&DistTableFunctions, &sysname)
        .expect("hash_put published a dist entry");
    debug_assert_eq!(addr, std::ptr::from_ref(dep) as usize);
    DistEntryRef::from_table(dep, 0)
}

/// `erts_find_dist_entry`: atom lookup with one owned reference for the Rust caller.
// Port of erts/emulator/beam/erl_node_tables.c:373 (erts_find_dist_entry), OTP-29.1.1.
pub(crate) fn find_dist_entry(sysname: Atom) -> Option<DistEntryRef> {
    let table = raw::dist_table_rlock();
    table
        .get(&DistTableFunctions, &sysname)
        .map(|dep| DistEntryRef::from_table(dep, 1))
}

/// `ERTS_DHANDLE_SIZE` (`erl_node_tables.h`): 2-tuple (3 words) + `ErtsMRefThing` (3 words).
pub(crate) const ERTS_DHANDLE_SIZE: usize = 3 + 3;

/// `erts_build_dhandle`: `{ConnId, MagicRef}` pointing to `ErtsDistEntry2Bin(dep)`.
// Port of erts/emulator/beam/erl_node_tables.c:401 (erts_build_dhandle), OTP-29.1.1.
pub(crate) fn erts_build_dhandle<H: arinsal_term::HeapAlloc + ?Sized>(
    heap: &mut H,
    dep: &DistEntry,
    conn_id: u32,
) -> Term {
    let mbin = raw::retain_dist_entry_magic_bin(dep);
    let mut builder = arinsal_term::TermBuilder::new(heap);
    let mref = builder.magic_ref(mbin);
    builder.tuple2(
        Term::small(i64::from(conn_id)).expect("a connection id is a small"),
        mref,
    )
}

/// `erts_make_dhandle`: allocate `ERTS_DHANDLE_SIZE` words on `p` and build `{ConnId, MagicRef}`.
// Port of erts/emulator/beam/erl_node_tables.c:419 (erts_make_dhandle), OTP-29.1.1.
pub(crate) fn erts_make_dhandle(p: &mut crate::CP<'_>, dep: &DistEntry, conn_id: u32) -> Term {
    let mut hp = arinsal_term::HeapReservation::new(p.heap_mut(), ERTS_DHANDLE_SIZE);
    erts_build_dhandle(&mut hp, dep, conn_id)
}

/// `erts_dhandle_to_dist_entry`: resolve `{ConnId, MagicRef}` via `ERTS_MAGIC_BIN_*`.
// Port of erts/emulator/beam/erl_node_tables.c:382 (erts_dhandle_to_dist_entry), OTP-29.1.1.
pub(crate) fn dhandle_to_dist_entry(dhandle: Term) -> Option<(DistEntryRef, u32)> {
    let (conn_id_term, ref_term) = arinsal_term::raw::Tuple2::try_from(dhandle).ok()?.pair();
    let conn_id = conn_id_term.as_small()? as u32;
    let dep = ref_term.with_magic_payload::<DistEntry, DistEntryRef>(DistEntryRef::from_live)?;
    Some((dep, conn_id))
}

fn dist_table_entries() -> Vec<(Atom, DistEntryRef)> {
    let table = raw::dist_table_rlock();
    let mut entries = Vec::new();
    table.foreach::<DistEntry>(|dep| {
        entries.push((dep.sysname, DistEntryRef::from_table(dep, 1)));
    });
    entries
}

/// Schedule deferred deletion of `dep` after a thread-progress cycle and `node_tab_delete_delay`.
// Port of erts/emulator/beam/erl_node_tables.c:429 (schedule_delete_dist_entry) and
// erl_node_tables.h:253 (erts_schedule_delete_dist_entry), OTP-29.1.1.
pub(crate) fn erts_schedule_delete_dist_entry(dep: *mut DistEntry) {
    if crate::erl_process::erts_scheduler_if_started().is_some() {
        let normal = crate::erl_process::sched_data_key::erts_get_scheduler_data(|esdp| {
            !esdp.sched_type.is_dirty()
        }) == Some(true);
        if normal {
            let lop = raw::with_dist_entry(dep, |entry| entry.later_op.as_list_node());
            crate::erts_schedule_thr_prgr_later_op(start_timer_delete_dist_entry, dep.cast(), lop);
        } else {
            // erl_node_tables.c:441-454: aux work cannot run on a dirty scheduler; jump to
            // scheduler 1, which is always online.
            let addr = dep.expose_provenance();
            crate::erl_process::misc_aux_work::schedule_owned(1, move || {
                erts_schedule_delete_dist_entry(std::ptr::with_exposed_provenance_mut(addr));
            });
        }
    } else {
        // Unit tests without a booted scheduler runtime have no other managed threads or
        // aux-work queues, so thread progress is already satisfied.
        start_timer_delete_dist_entry(dep.cast());
    }
}

/// Start `node_tab_delete_delay` after thread progress has completed.
// Port of erts/emulator/beam/erl_node_tables.c:459 (start_timer_delete_dist_entry), OTP-29.1.1.
fn start_timer_delete_dist_entry(vdep: *mut ()) {
    let delay = arinsal_term::node_tab_delete_delay();
    if delay == 0 {
        prepare_try_delete_dist_entry(vdep.cast());
    } else if delay > 0 {
        crate::natives::erl_hl_timer::raw::start_timer_callback(
            delay as u64,
            prepare_try_delete_dist_entry_callback,
            vdep as usize,
        );
    }
}

fn prepare_try_delete_dist_entry_callback(dep: usize) {
    prepare_try_delete_dist_entry(dep as *mut DistEntry);
}

/// Fast-path refc recheck without `erts_dist_table_rwmtx` before attempting deletion.
// Port of erts/emulator/beam/erl_node_tables.c:473 (prepare_try_delete_dist_entry), OTP-29.1.1.
fn prepare_try_delete_dist_entry(dep: *mut DistEntry) {
    let refc = raw::with_dist_entry(dep, raw::de_refc_read);
    if refc == 0 {
        try_delete_dist_entry(dep);
    } else if raw::with_dist_entry(dep, raw::de_refc_dec_read) == 0 {
        erts_schedule_delete_dist_entry(dep);
    }
}

/// Abort any abandoned pending connection, log it, then erase `dep` if `refc` reaches `-1`.
// Port of erts/emulator/beam/erl_node_tables.c:496 (try_delete_dist_entry), OTP-29.1.1.
fn try_delete_dist_entry(dep: *mut DistEntry) {
    raw::with_dist_entry(dep, |entry| {
        let guard = entry.lock();
        if guard.state != ConnState::Idle && raw::de_refc_read(entry) == 0 {
            let sysname = entry.sysname;
            let state = guard.state;
            if state != ConnState::Pending {
                panic!("Garbage collecting connected distribution entry");
            }
            crate::dist::erts_abort_pending_connection_rwunlock(guard);
            report_gc_active_dist_entry(sysname, state);
        } else {
            drop(guard);
        }
    });

    let refc = {
        let mut table = raw::dist_table_rwlock();
        let refc = raw::with_dist_entry(dep, raw::de_refc_dec_read);
        if refc == -1 {
            table.erase(&DistTableFunctions, dep as usize);
        }
        refc
    };

    if refc == 0 {
        erts_schedule_delete_dist_entry(dep);
    }
}

/// Report garbage collection of a non-idle distribution entry to the error logger.
// Port of erts/emulator/beam/erl_node_tables.c:539 (report_gc_active_dist_entry), OTP-29.1.1.
fn report_gc_active_dist_entry(sysname: Atom, state: ConnState) {
    let state_str = match state {
        ConnState::Connected => "connected",
        ConnState::Pending => "pending connect",
        ConnState::Exiting => "exiting",
        ConnState::Idle => "idle",
    };
    let mut buf = b"Garbage collecting distribution entry for node ".to_vec();
    arinsal_term::printf_term::erts_printf_t(&mut buf, Term::atom(sysname), -1);
    buf.extend_from_slice(b" in state: ");
    buf.extend_from_slice(state_str.as_bytes());
    let text = String::from_utf8_lossy(&buf);
    crate::utils::send_error_to_logger_nogl(None, &text);
}

/// `erts_is_alive`: set by `setnode/2` and `set_node_not_alive` under the thread-progress block.
static IS_ALIVE: AtomicBool = AtomicBool::new(false);

/// `no_nodes` (dist.c): the net_kernel plus every connected distribution controller; the node
/// goes not-alive when it drops to zero.
static NO_NODES: AtomicI64 = AtomicI64::new(0);

/// `nodedown` (dist.c): the reason and backing heap fragment `erts_do_net_exits` of `net_kernel`
/// leaves for `set_node_not_alive`, which reports it with the nodedown message of this node.
static NODEDOWN: Mutex<Option<arinsal_term::message::HeapFragmentTerm>> = Mutex::new(None);

/// Makes `sysname` the local node of the node table and publishes it as `erts_this_node`. The
/// caller holds the thread-progress block, so no thread reads the identity while it changes.
// Port of erts/emulator/beam/erl_node_tables.c:1042-1075 (erts_set_this_node), OTP-29.1.1.
pub(crate) fn set_this_node(sysname: Atom, creation: u32) {
    arinsal_term::set_this_node(sysname, creation);
    let dist_entry = find_or_insert_dist_entry(sysname);
    dist_entry.lock().creation = creation;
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
pub(crate) fn dec_no_nodes() {
    if NO_NODES.fetch_sub(1, Ordering::AcqRel) != 1 {
        return;
    }
    let Some(scheduler) = crate::erl_process::erts_scheduler_if_started() else {
        return;
    };
    let ix = scheduler.current_run_queue() + 1;
    scheduler.erts_schedule_misc_aux_work(ix, move || set_node_not_alive(scheduler));
}

/// Remember the nodedown reason of this node (`nodedown.reason` / `nodedown.bp`).
// Port of erts/emulator/beam/dist.c:1007-1019 (erts_do_net_exits), OTP-29.1.1.
pub(crate) fn set_nodedown_reason(reason: Term) {
    *NODEDOWN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(arinsal_term::message::HeapFragmentTerm::new(reason));
}

/// Port of erts/emulator/beam/dist.c:854 (set_node_not_alive), OTP-29.1.1: the node goes back
/// to `nonode@nohost` under the thread-progress block and its nodes monitors get nodedown.
fn set_node_not_alive(scheduler: &crate::Scheduler) {
    let nodename = Term::atom(arinsal_term::this_node().0);
    let mut saved = None;
    scheduler.with_thread_progress_blocked(|| {
        debug_assert_eq!(NO_NODES.load(Ordering::Acquire), 0);
        set_this_node(arinsal_term::atoms::NONAME, 0);
        set_alive(false);
        saved = NODEDOWN
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let reason = saved.as_ref().map_or(
            Term::atom(arinsal_term::atoms::CONNECTION_CLOSED),
            arinsal_term::message::HeapFragmentTerm::term,
        );
        send_nodes_mon_msgs(
            Term::atom(arinsal_term::atoms::NODEDOWN),
            nodename,
            u32::MAX,
            Term::atom(arinsal_term::atoms::VISIBLE),
            reason,
        );
    });
    // Port of dist.c:870-871: free `nodedown.bp` after unblocking thread progress.
    drop(saved);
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

/// `external_dist_entry(term)`, while the boxed term still holds its node reference.
// Port of erts/emulator/beam/erl_term.h (external_dist_entry), OTP-29.1.1.
pub(crate) fn external_dist_entry(term: Term) -> Option<DistEntryRef> {
    raw::dist_entry_ref_from_addr(arinsal_term::raw::external_dist_entry_addr(term)?)
}

/// Atom-keyed snapshot of `erts_dist_table`; every returned entry owns one reference.
pub(crate) fn dist_entries() -> Vec<(Atom, DistEntryRef)> {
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

pub(crate) fn port_dist_entry(port_id: Term) -> Option<DistEntryRef> {
    crate::port::erts_port()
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
    sysname: Atom,
    connection_id: u32,
) -> std::sync::Arc<crate::monitor_link::MonLnkDist> {
    std::sync::Arc::new(crate::monitor_link::MonLnkDist::with_connection(
        sysname.0,
        connection_id,
    ))
}

fn fresh_entry(name: String) -> NodeEntry {
    NodeEntry {
        name,
        creation: 0,
        connection_id: NEXT_CONN_SEED.fetch_add(1, Ordering::Relaxed) & CON_ID_MASK,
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

/// Find or insert `sysname`'s distribution entry and transition `Idle` -> `Pending`.
///
/// Returns `None` when `sysname` is `erts_this_dist_entry`.
// Port of erts/emulator/beam/dist.c:5588 (erts_internal_new_connection_1), OTP-29.1.1.
pub(crate) fn new_connection(sysname: Atom) -> Option<(DistEntryRef, u32)> {
    let dep = find_or_insert_dist_entry(sysname);
    if dep.is_this() {
        return None;
    }
    let conn_id = {
        let mut entry = dep.lock();
        if entry.state == ConnState::Idle {
            entry.set_pending(sysname);
        }
        entry.connection_id
    };
    Some((dep, conn_id))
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

    /// Port of erts/emulator/beam/erl_node_tables.c:733 (set connected dist entry), OTP-29.1.1.
    #[cfg(test)]
    pub(crate) fn connect(
        &mut self,
        sysname: Atom,
        creation: u32,
        connection_id: u32,
        visible: bool,
    ) {
        let mld = Some(new_mld(sysname, connection_id));
        let dep = find_or_insert_dist_entry(sysname);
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
}

/// Parameters of one `nodeup`/`nodedown` notification shared across all matching subscribers.
// Port of erts/emulator/beam/dist.c:6908 (send_nodes_mon_msgs), OTP-29.1.1.
#[derive(Clone, Copy)]
struct NodesMonMsg {
    what: Term,
    node: Term,
    cid: Term,
    node_type: Term,
    reason: Term,
    reason_size: usize,
}

impl NodesMonMsg {
    /// Exact heap word count for one subscriber's `opts`, or `None` when filtered out.
    // Port of erts/emulator/beam/dist.c:6960-7080 (send_nodes_mon_msgs), OTP-29.1.1.
    fn words(&self, opts: i64) -> Option<usize> {
        use arinsal_term::atoms;
        let node_types = opts & (NODES_MON_VISIBLE | NODES_MON_HIDDEN);
        if opts == 0 {
            if self.node_type != Term::atom(atoms::VISIBLE) {
                return None;
            }
            return Some(3);
        }
        if self.node_type == Term::atom(atoms::HIDDEN) {
            if opts & NODES_MON_HIDDEN == 0 {
                return None;
            }
        } else {
            debug_assert_eq!(self.node_type, Term::atom(atoms::VISIBLE));
            if node_types != 0 && opts & NODES_MON_VISIBLE == 0 {
                return None;
            }
        }
        let include_conn_id = opts & NODES_MON_CONN_ID != 0;
        let include_node_type = node_types != 0;
        let include_down_reason =
            self.what == Term::atom(atoms::NODEDOWN) && (opts & NODES_MON_DOWN_REASON != 0);
        let reason_words = if include_down_reason {
            self.reason_size
        } else {
            0
        };
        let info_words = if opts & NODES_MON_INFO_MAP != 0 {
            let map_size = usize::from(include_conn_id)
                + usize::from(include_node_type)
                + usize::from(include_down_reason);
            info_map_words(map_size)
        } else {
            let items = usize::from(include_node_type)
                + usize::from(include_down_reason)
                + usize::from(include_conn_id);
            items * 5
        };
        Some(4 + info_words + reason_words)
    }

    /// Build the notification directly into `dst` within the word budget returned by [`Self::words`].
    // Port of erts/emulator/beam/dist.c:6994-7080 (send_nodes_mon_msgs), OTP-29.1.1.
    fn build<H: arinsal_term::HeapAlloc + ?Sized>(&self, dst: &mut H, opts: i64) -> Term {
        use arinsal_term::atoms;
        if opts == 0 {
            let mut builder = arinsal_term::TermBuilder::new(dst);
            return builder.tuple2(self.what, self.node);
        }
        let include_conn_id = opts & NODES_MON_CONN_ID != 0;
        let include_node_type = opts & (NODES_MON_VISIBLE | NODES_MON_HIDDEN) != 0;
        let include_down_reason =
            self.what == Term::atom(atoms::NODEDOWN) && (opts & NODES_MON_DOWN_REASON != 0);
        let reason_copy = if include_down_reason {
            arinsal_term::copy_struct(self.reason, dst, self.reason_size)
        } else {
            Term::NIL
        };
        let mut builder = arinsal_term::TermBuilder::new(dst);
        let info = if opts & NODES_MON_INFO_MAP != 0 {
            let mut pairs = [(Term::NIL, Term::NIL); 3];
            let mut len = 0;
            if include_conn_id {
                pairs[len] = (Term::atom(atoms::CONNECTION_ID), self.cid);
                len += 1;
            }
            if include_node_type {
                pairs[len] = (Term::atom(atoms::NODE_TYPE), self.node_type);
                len += 1;
            }
            if include_down_reason {
                pairs[len] = (Term::atom(atoms::NODEDOWN_REASON), reason_copy);
                len += 1;
            }
            bld_info_map(&mut builder, &mut pairs[..len])
        } else {
            // Order matches dist.c:7041-7075: node_type, then nodedown_reason, then connection_id.
            let mut info = Term::NIL;
            if include_node_type {
                let tup = builder.tuple2(Term::atom(atoms::NODE_TYPE), self.node_type);
                info = builder.cons(tup, info);
            }
            if include_down_reason {
                let tup = builder.tuple2(Term::atom(atoms::NODEDOWN_REASON), reason_copy);
                info = builder.cons(tup, info);
            }
            if include_conn_id {
                let tup = builder.tuple2(Term::atom(atoms::CONNECTION_ID), self.cid);
                info = builder.cons(tup, info);
            }
            info
        };
        builder.tuple3(self.what, self.node, info)
    }
}

/// Send nodeup/nodedown notifications for subscriptions matching this connection.
///
/// Sizes each message in one pass, allocates its combined `OP_PERSISTENT_MON_MSG` signal and
/// inline heap fragment (`erts_alloc_message`), builds directly into that fragment, and queues
/// it via `proc_queue_signal` (`erts_proc_sig_send_monitor_nodes_msg`).
// Port of erts/emulator/beam/dist.c:6908-7098 (send_nodes_mon_msgs) and
// erts/emulator/beam/erl_proc_sig_queue.c:2487 (erts_proc_sig_send_monitor_nodes_msg), OTP-29.1.1.
pub(crate) fn send_nodes_mon_msgs(
    what: Term,
    node: Term,
    connection_id: u32,
    node_type: Term,
    reason: Term,
) {
    use arinsal_term::atoms;
    debug_assert!(what.is_immed());
    debug_assert!(node.is_immed());
    debug_assert!(node_type.is_immed());

    let reason_size = if reason.is_immed() {
        0
    } else {
        arinsal_term::size_object(reason)
    };
    let monitors = {
        let guard = raw::lock_nodes_monitors();
        let mut snapshot = Vec::new();
        for monitor in guard.iter() {
            snapshot.push((
                Pid::from_internal(monitor.other()),
                monitor.nodes_monitor_key(),
            ));
        }
        snapshot
    };
    if monitors.is_empty() {
        return;
    }
    let cid = if connection_id == u32::MAX {
        Term::atom(atoms::UNDEFINED)
    } else {
        Term::make_small(i64::from(connection_id))
    };
    let spec = NodesMonMsg {
        what,
        node,
        cid,
        node_type,
        reason,
        reason_size,
    };
    let from = Term::atom(atoms::SYSTEM);
    for (pid, key) in monitors {
        let opts = key.as_small().expect("node monitor options");
        let Some(words) = spec.words(opts) else {
            continue;
        };
        let signal = crate::Signal::PersistentMonitorMessage {
            kind: crate::monitor_link::node_type::MONITOR_NODES,
            key,
            message: Term::NIL,
        };
        let mut msg_node = crate::plain_event_node_with_fragment(signal, words);
        // erl_proc_sig_queue.c (erts_proc_sig_send_monitor_nodes_msg):
        // `ERL_MESSAGE_FROM(mp) = am_system`.
        msg_node.set_from(from);
        let message = {
            let mut frag = msg_node
                .heap_fragment()
                .expect("node monitor message fragment");
            spec.build(&mut frag, opts)
        };
        msg_node.payload = crate::Signal::PersistentMonitorMessage {
            kind: crate::monitor_link::node_type::MONITOR_NODES,
            key,
            message,
        };
        let _ = crate::proc_queue_signal(
            None,
            from,
            pid,
            msg_node,
            true,
            arinsal_term::message::sigtag::OP_PERSISTENT_MON_MSG,
        );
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
        ConnState, DistEntryRef, NodeTables, dhandle_to_dist_entry, erts_build_dhandle,
        find_dist_entry, is_node_name, new_connection, prepare_try_delete_dist_entry,
        set_this_node, test_node_tab_delayed_delete,
    };
    use arinsal_term::Atom;
    use similar_asserts::assert_eq;

    fn setup(milliseconds: i64) {
        crate::boot::test_init_atoms();
        super::erts_init_node_tables();
        test_node_tab_delayed_delete(milliseconds);
    }

    fn atom(name: &str) -> Atom {
        arinsal_term::global_atoms().intern(name).unwrap()
    }

    fn entry(node: &str) -> DistEntryRef {
        find_dist_entry(atom(node)).expect("test node has a distribution entry")
    }

    #[test]
    fn node_table_entries_share_the_atom_keyed_dist_entry() {
        setup(0);
        let sysname = atom("dist_entry_node_table@localhost");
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
        let test_atom = atom("test@localhost");
        set_this_node(test_atom, 4);
        assert_eq!(super::this_node(), ("test@localhost", 4));
        assert_eq!(entry("test@localhost").lock().creation, 4);
        set_this_node(arinsal_term::atoms::NONAME, 0);
        assert_eq!(super::this_node(), ("nonode@nohost", 0));
        assert!(find_dist_entry(test_atom).is_none());
    }

    #[test]
    fn node_name_validation_rejects_invalid_names() {
        assert!(!is_node_name("missing-host"));
        assert!(!is_node_name("@host"));
        assert!(!is_node_name("name@"));
        assert!(!is_node_name("a@b@c"));
        assert!(is_node_name("a@host"));
    }

    #[test]
    fn connected_node_is_reported_with_connection_metadata() {
        setup(-1);
        let mut tables = NodeTables::default();
        tables.connect(atom("peer@localhost"), 9, 12, true);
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
        set_this_node(atom("a@host"), 4);
        let (dep1, id1) = new_connection(atom("b@host")).unwrap();
        {
            let dep = entry("b@host");
            assert!(dep.ptr_eq(&dep1));
            let entry = dep.lock();
            assert_eq!(entry.state, ConnState::Pending);
            assert_eq!(entry.connection_id, id1);
        }
        let (dep2, id2) = new_connection(atom("b@host")).unwrap();
        assert_eq!(id1, id2);
        assert!(dep1.ptr_eq(&dep2));
        assert!(new_connection(atom("a@host")).is_none());
    }

    #[test]
    fn new_connection_accepts_unqualified_node_atoms() {
        setup(-1);
        set_this_node(atom("a@host"), 4);
        let (dep, id) = new_connection(atom("gurka")).unwrap();
        let found = entry("gurka");
        assert!(dep.ptr_eq(&found));
        let entry = found.lock();
        assert_eq!(entry.state, ConnState::Pending);
        assert_eq!(entry.connection_id, id);
    }

    #[test]
    fn abort_pending_clears_pending() {
        setup(-1);
        set_this_node(atom("a@host"), 4);
        let (dep, id) = new_connection(atom("b@host")).unwrap();
        let (aborted, reds) = crate::dist::abort_pending_connection_locally(&dep, id);
        assert!(aborted);
        assert_eq!(reds, 0);
        let found = entry("b@host");
        let locked = found.lock();
        assert_eq!(locked.state, ConnState::Idle);
        assert!(locked.mld.is_none());
    }

    #[test]
    fn prepare_try_delete_revival_and_reschedule() {
        setup(-1);
        let peer = atom("revive_peer@host");
        let dep = super::find_or_insert_dist_entry(peer);
        let raw_dep = dep.address();
        // Drop with delay = -1: refc reaches 0, entry remains pending deletion.
        drop(dep);
        assert_eq!(
            super::raw::with_dist_entry(raw_dep, super::raw::de_refc_read),
            0
        );

        // Revive the entry: refc bumps 0 -> 1 -> 2 (caller + pending delete).
        let revived = find_dist_entry(peer).expect("pending entry still in table");
        assert_eq!(revived.address(), raw_dep);
        assert_eq!(super::raw::de_refc_read(&revived), 2);

        // Simulated delayed callback sees refc == 2, decrements pending delete -> 1, keeps entry.
        prepare_try_delete_dist_entry(raw_dep);
        assert_eq!(super::raw::de_refc_read(&revived), 1);

        // Drop revived ref with delay = -1 -> refc back to 0, then revive & drop before callback:
        // refc is 1 (pending delete still owns its extra count).
        drop(revived);
        let raced = find_dist_entry(peer).expect("entry stays until erased");
        assert_eq!(super::raw::de_refc_read(&raced), 2);
        drop(raced);
        assert_eq!(
            super::raw::with_dist_entry(raw_dep, super::raw::de_refc_read),
            1
        );

        // Switch delay to 0: prepare_try_delete_dist_entry decrements 1 -> 0 and reschedules,
        // which reaches try_delete_dist_entry (0 -> -1) and erases the entry.
        test_node_tab_delayed_delete(0);
        prepare_try_delete_dist_entry(raw_dep);
        assert!(find_dist_entry(peer).is_none());
    }

    #[test]
    fn dhandle_magic_ref_resolves_dist_entry_and_retains_lifetime() {
        setup(0);
        set_this_node(atom("a@host"), 4);
        let peer = atom("dhandle_peer@host");
        let (dep, id) = new_connection(peer).unwrap();
        let expected_addr = dep.address() as usize;

        let mut heap = arinsal_term::VecHeap::new();
        let dhandle = erts_build_dhandle(&mut heap, &dep, id);
        drop(dep);

        // The dhandle's magic ref keeps the DistEntry alive even with delete_delay == 0.
        let (resolved, resolved_id) = dhandle_to_dist_entry(dhandle).unwrap();
        assert_eq!(resolved_id, id);
        assert_eq!(resolved.address() as usize, expected_addr);
        assert!(find_dist_entry(peer).unwrap().ptr_eq(&resolved));
        drop(resolved);

        // Reject ordinary local refs and magic refs with a different destructor.
        let ord_ref = arinsal_term::Term::local_ref(&mut heap, [1, 2, 3]);
        let bad_ord = arinsal_term::TermBuilder::new(&mut heap)
            .tuple2(arinsal_term::Term::make_small(1), ord_ref);
        assert!(dhandle_to_dist_entry(bad_ord).is_none());

        struct OtherPayload;
        arinsal_term::magic_payload!(OtherPayload => destroy_other_dhandle_test_payload);
        let other_bin = arinsal_term::MagicBin::new(OtherPayload);
        let other_mref = arinsal_term::TermBuilder::new(&mut heap).magic_ref(other_bin);
        let bad_magic = arinsal_term::TermBuilder::new(&mut heap)
            .tuple2(arinsal_term::Term::make_small(1), other_mref);
        assert!(dhandle_to_dist_entry(bad_magic).is_none());

        // Dropping the heap releases the dhandle magic ref -> pending delete erases entry.
        drop(heap);
        assert!(find_dist_entry(peer).is_none());
    }

    #[test]
    fn saved_reason_and_nodes_mon_msg_exact_sizing_and_layout() {
        use super::{
            NODES_MON_CONN_ID, NODES_MON_DOWN_REASON, NODES_MON_HIDDEN, NODES_MON_INFO_MAP,
            NODES_MON_VISIBLE, NodesMonMsg,
        };
        use arinsal_term::{Term, TermBuilder, atoms, message::HeapFragmentTerm};

        setup(-1);
        let node = Term::atom(arinsal_term::global_atoms().intern("peer@host").unwrap());
        let nodeup = Term::atom(atoms::NODEUP);
        let nodedown = Term::atom(atoms::NODEDOWN);
        let visible = Term::atom(atoms::VISIBLE);
        let hidden = Term::atom(atoms::HIDDEN);

        // Compound boxed reason survives dropping its source heap.
        let saved = {
            let mut src = arinsal_term::VecHeap::new();
            let mut b = TermBuilder::new(&mut src);
            let list = b.cons(Term::make_small(1), Term::NIL);
            let inner = b.tuple2(Term::atom(atoms::NORMAL), list);
            HeapFragmentTerm::new(inner)
        };
        let reason_size = arinsal_term::size_object(saved.term());
        assert!(reason_size > 0);

        // 1. opts == 0: filters hidden, builds 2-tuple {nodeup, Node} for visible.
        let up_hidden = NodesMonMsg {
            what: nodeup,
            node,
            cid: Term::atom(atoms::UNDEFINED),
            node_type: hidden,
            reason: Term::NIL,
            reason_size: 0,
        };
        let up_visible = NodesMonMsg {
            node_type: visible,
            ..up_hidden
        };
        assert_eq!(up_hidden.words(0), None);
        let words = up_visible.words(0).unwrap();
        assert_eq!(words, 3);
        let mut frag = arinsal_term::message::NodeFragment::new_message_buffer(words);
        let msg = up_visible.build(&mut frag.fragment_mut(), 0);
        assert_eq!(arinsal_term::size_object(msg), words);
        let tup = arinsal_term::raw::Tuple2::try_from(msg).unwrap().pair();
        assert_eq!(tup, (nodeup, node));

        // 2. Empty info map on nodeup (#{}).
        let opts_empty_map = NODES_MON_INFO_MAP | NODES_MON_DOWN_REASON;
        let words = up_visible.words(opts_empty_map).unwrap();
        let mut frag = arinsal_term::message::NodeFragment::new_message_buffer(words);
        let msg = up_visible.build(&mut frag.fragment_mut(), opts_empty_map);
        assert_eq!(arinsal_term::size_object(msg), words);
        let tup = arinsal_term::raw::Tuple::try_from(msg).unwrap();
        assert_eq!(tup.arity(), 3);
        assert_eq!(tup.get(0), Some(nodeup));
        assert_eq!(tup.get(1), Some(node));
        let map = arinsal_maps::checked_map(tup.get(2).unwrap()).unwrap();
        assert_eq!(map.size(), 0);

        // 3. Full info map on nodedown with compound reason + numeric connection_id.
        let opts_full_map = NODES_MON_INFO_MAP
            | NODES_MON_VISIBLE
            | NODES_MON_HIDDEN
            | NODES_MON_DOWN_REASON
            | NODES_MON_CONN_ID;
        let cid = Term::make_small(42);
        let down_hidden = NodesMonMsg {
            what: nodedown,
            node,
            cid,
            node_type: hidden,
            reason: saved.term(),
            reason_size,
        };
        let words = down_hidden.words(opts_full_map).unwrap();
        let mut frag = arinsal_term::message::NodeFragment::new_message_buffer(words);
        let msg = down_hidden.build(&mut frag.fragment_mut(), opts_full_map);
        assert_eq!(arinsal_term::size_object(msg), words);
        let tup = arinsal_term::raw::Tuple::try_from(msg).unwrap();
        let map = arinsal_maps::checked_map(tup.get(2).unwrap()).unwrap();
        assert_eq!(map.size(), 3);
        assert_eq!(map.get(Term::atom(atoms::CONNECTION_ID)), Some(cid));
        assert_eq!(map.get(Term::atom(atoms::NODE_TYPE)), Some(hidden));
        assert!(arinsal_term::exact_eq(
            map.get(Term::atom(atoms::NODEDOWN_REASON)).unwrap(),
            saved.term()
        ));

        // 4. Full info list on nodedown: order matches dist.c:7041-7075
        //    [{connection_id, undefined}, {nodedown_reason, Reason}, {node_type, visible}].
        let opts_full_list = NODES_MON_VISIBLE | NODES_MON_DOWN_REASON | NODES_MON_CONN_ID;
        assert_eq!(down_hidden.words(opts_full_list), None);
        let down_visible = NodesMonMsg {
            cid: Term::atom(atoms::UNDEFINED),
            node_type: visible,
            ..down_hidden
        };
        let words = down_visible.words(opts_full_list).unwrap();
        let mut frag = arinsal_term::message::NodeFragment::new_message_buffer(words);
        let msg = down_visible.build(&mut frag.fragment_mut(), opts_full_list);
        assert_eq!(arinsal_term::size_object(msg), words);
        let tup = arinsal_term::raw::Tuple::try_from(msg).unwrap();
        let mut list = tup.get(2).unwrap();
        let mut items = Vec::new();
        while let Some(cell) = arinsal_term::raw::Cons::list_val(list) {
            items.push(
                arinsal_term::raw::Tuple2::try_from(cell.head())
                    .unwrap()
                    .pair(),
            );
            list = cell.tail();
        }
        assert_eq!(list, Term::NIL);
        assert_eq!(items.len(), 3);
        assert_eq!(
            items[0],
            (
                Term::atom(atoms::CONNECTION_ID),
                Term::atom(atoms::UNDEFINED)
            )
        );
        assert_eq!(items[1].0, Term::atom(atoms::NODEDOWN_REASON));
        assert!(arinsal_term::exact_eq(items[1].1, saved.term()));
        assert_eq!(items[2], (Term::atom(atoms::NODE_TYPE), visible));
    }
}
