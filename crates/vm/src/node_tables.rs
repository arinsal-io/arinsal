//! Runtime-wide node names, distribution entries, and node monitors.
//! Port of erts/emulator/beam/erl_node_tables.c, OTP-29.1.1.

pub(crate) mod raw;
pub(crate) mod references;

use crate::Pid;
use arinsal_alloc::ethread::ErtsMtx;
use arinsal_external::dist::{DFLAG_DIST_HOPEFULLY, DFLAG_PENDING_CONNECT, ErtsDistOutputQueue};
pub(crate) use arinsal_term::raw::node_table::DeOwned;
use arinsal_term::{Atom, DistEntryHead, HashEntry, HashFunctions, HashValue, Term};
use arinsal_thr_progress::erts_cache_aligned;
pub(crate) use raw::{DeReadLock, DeWriteLock, DistTables, erts_dist_table_info};
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};

pub(crate) const DFLAG_EXIT_PAYLOAD: u64 = 0x0040_0000;
pub(crate) const DFLAG_SEND_SENDER: u64 = 0x0008_0000;
pub(crate) const DFLAG_BIG_SEQTRACE_LABELS: u64 = 0x0010_0000;
pub(crate) const DFLAG_ALIAS: u64 = 0x8 << 32;
pub(crate) const DFLAG_ALTACT_SIG: u64 = 0x20 << 32;

pub(crate) use arinsal_term::ConnState;

/// The fields of a `DistEntry` that `dep->rwmtx` protects besides those external.c reads
/// ([`arinsal_term::DistEntryRw`], in the entry's head).
///
/// Port of erts/emulator/beam/erl_node_tables.h (`struct dist_entry_`, the fields after
/// `rwmtx`), OTP-29.1.1.
#[derive(Debug)]
pub(crate) struct NodeEntry {
    /// `dep->creation`: creation of the connected node.
    pub(crate) creation: u32,
    /// `dep->opts`: `ERTS_DIST_CTRL_OPT_*`, owned by the controller.
    pub(crate) opts: DeOwned<u32>,
    /// `dep->tmp_out_queue`: the out queue `dist_ctrl_get_data` took over, handed out
    /// buffer by buffer.
    pub(crate) tmp_out_queue: DeOwned<ErtsDistOutputQueue>,
    /// `dep->finalized_out_queue`: buffers `erts_dist_command` finalized while the port was
    /// busy, written first when it is not.
    pub(crate) finalized_out_queue: DeOwned<ErtsDistOutputQueue>,
    /// `dep->send`: `dist_port_commandv` or `dist_port_command` of a port controller.
    pub(crate) send: Option<crate::dist::DistSend>,
    /// `dep->sequences`: incomplete incoming signals for this connection.
    pub(crate) sequences: DeOwned<crate::dist::raw::DistSeqTree>,
    /// Publish this connection's nodedown before a replacement can publish nodeup.
    pub(crate) pending_nodedown: bool,
    pub(crate) suspended_nodeup: Option<crate::SuspendedProcess>,
}

pub(crate) use arinsal_term::ErtsDistCache;

/// `ERTS_DIST_CTRL_OPT_GET_SIZE` (erl_node_tables.h).
pub(crate) const ERTS_DIST_CTRL_OPT_GET_SIZE: u32 = 1 << 0;

/// `DFLAG_PUBLISHED` (dist.h).
pub(crate) const DFLAG_PUBLISHED: u64 = 0x01;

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
    /// `hash_bucket` (first, as erl_node_tables.h requires), `sysname`, `rwmtx`,
    /// `connection_id` and the fields under `rwmtx` that external.c reads through
    /// `ErtsDistExternal.dep`.
    head: DistEntryHead,
    /// `dep->dist_cmd`: the handle of the scheduled dist command task, read and reset
    /// without the entry lock.
    pub(crate) dist_cmd: crate::drv::port_task::ErtsPortTaskHandle,
    /// `dep->later_op`: intrusive node queued by `erts_schedule_delete_dist_entry` on
    /// `erts_schedule_thr_prgr_later_op`.
    later_op: crate::ErtsThrPrgrLaterOp,
    /// The other fields of `struct dist_entry_` that `head.rwmtx` protects.
    entry: DeOwned<NodeEntry>,
    /// `dep->qlock`: protects `qflgs`, `out_queue` and `suspended`; taken after `rwmtx`.
    qlock: ErtsMtx,
    out_queue: DeOwned<DistOutQueue>,
    /// `dep->qflgs`: `ERTS_DE_QFLG_*`, written under `qlock`.
    pub(crate) qflgs: AtomicU32,
    /// `dep->qsize`: bytes queued that count toward the busy limit (no `ignore_busy`
    /// buffers), written under `qlock`.
    pub(crate) qsize: AtomicI64,
    /// `dep->total_qsize`: all bytes queued, written under `qlock`.
    pub(crate) total_qsize: AtomicI64,
    /// `dep->notify`: the process controller asked for `dist_data` when data is queued.
    pub(crate) notify: AtomicBool,
    /// `dep->dist_cmd_scheduled`: a dist command task is scheduled or running.
    pub(crate) dist_cmd_scheduled: AtomicBool,
    /// `dep->cid`: the connection handler, a port or a pid, `NIL` when free. Written with both
    /// `rwmtx` and the write lock of `erts_dist_table_rwmtx` held, so either lock keeps it
    /// stable (erts_do_net_exits reads it under the table lock only).
    cid: AtomicU64,
    /// `dep->input_handler`: the process allowed to `dist_ctrl_put_data`, `NIL` when none.
    pub(crate) input_handler: AtomicU64,
    /// `dep->in`: signals received on the connection.
    pub(crate) in_: AtomicU64,
    /// `dep->out`: signals written on the connection.
    pub(crate) out: AtomicU64,
    /// `dep->next` / `dep->prev`: the links of the `erts_*_dist_entries` list the entry is
    /// on, written under the write lock of `erts_dist_table_rwmtx`.
    pub(crate) next: std::sync::atomic::AtomicPtr<DistEntry>,
    pub(crate) prev: std::sync::atomic::AtomicPtr<DistEntry>,
}

/// What `dep->qlock` protects besides `qflgs`.
// Port of erts/emulator/beam/erl_node_tables.h (struct dist_entry_: out_queue, suspended),
// OTP-29.1.1.
#[derive(Debug, Default)]
pub(crate) struct DistOutQueue {
    /// `dep->out_queue`: encoded signals waiting for the controller.
    pub(crate) out_queue: ErtsDistOutputQueue,
    /// `dep->suspended`: the senders suspended on the busy entry.
    pub(crate) suspended: crate::ErtsProcList,
}

/// `ERTS_DE_QFLG_BUSY`: the queue reached `erts_dist_buf_busy_limit`.
// Port of erts/emulator/beam/erl_node_tables.h (ERTS_DE_QFLG_*), OTP-29.1.1.
pub(crate) const ERTS_DE_QFLG_BUSY: u32 = 1 << 0;
/// `ERTS_DE_QFLG_EXIT`: the connection is going down; suspended senders are not resumed.
pub(crate) const ERTS_DE_QFLG_EXIT: u32 = 1 << 1;
/// `ERTS_DE_QFLGS_ALL`.
pub(crate) const ERTS_DE_QFLGS_ALL: u32 = ERTS_DE_QFLG_BUSY | ERTS_DE_QFLG_EXIT;

impl std::fmt::Debug for DistEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DistEntry")
            .field("sysname", &self.sysname)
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
        arinsal_term::global_atoms().hvalue(*sysname)
    }

    fn cmp(&self, sysname: &Atom, entry: &DistEntry) -> bool {
        entry.sysname == *sysname
    }

    fn alloc(&self, sysname: &Atom) -> *mut DistEntry {
        let connection_id = NEXT_CONN_SEED.fetch_add(1, Ordering::Relaxed) & CON_ID_MASK;
        raw::alloc_dist_entry(*sysname, connection_id, |head| DistEntry {
            head,
            dist_cmd: crate::drv::port_task::ErtsPortTaskHandle::new(),
            later_op: crate::ErtsThrPrgrLaterOp::new(),
            entry: DeOwned::new(fresh_entry()),
            qlock: ErtsMtx::new(),
            out_queue: DeOwned::default(),
            qflgs: AtomicU32::new(0),
            qsize: AtomicI64::new(0),
            total_qsize: AtomicI64::new(0),
            notify: AtomicBool::new(false),
            dist_cmd_scheduled: AtomicBool::new(false),
            cid: AtomicU64::new(Term::NIL.word()),
            input_handler: AtomicU64::new(Term::NIL.word()),
            in_: AtomicU64::new(0),
            out: AtomicU64::new(0),
            next: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            prev: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
        })
    }

    // Port of erl_node_tables.c (dist_table_free): `DistEntry *dep = (DistEntry *) dep_tmpl`.
    fn free(&self, dep: *mut DistEntry) {
        raw::free_dist_entry(dep);
    }
}

impl DistEntry {
    /// `dep == erts_this_dist_entry`.
    pub(crate) fn is_this_entry(&self) -> bool {
        self.head.is_this()
    }

    /// `dep->cid`, read under the entry lock or the dist table lock.
    pub(crate) fn cid(&self) -> Term {
        Term::from_immed_word(self.cid.load(Ordering::Relaxed))
            .expect("dep->cid is NIL, an internal pid or an internal port")
    }

    /// `dep->cid = cid` with the entry lock and the table write lock held.
    fn set_cid(&self, cid: Term) {
        debug_assert!(cid.is_immed());
        self.cid.store(cid.word(), Ordering::Relaxed);
    }
}

impl Deref for DistEntry {
    type Target = DistEntryHead;

    /// `dep->sysname` and the other `struct dist_entry_` fields below the VM.
    fn deref(&self) -> &DistEntryHead {
        &self.head
    }
}

/// A plain `DistEntry *`. Use while thread progress, the source term, or the controller
/// keeps the allocation live.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct DistEntryPtr(NonNull<DistEntry>);

impl DistEntryPtr {
    /// Wrap a potentially null entry address obtained under its erts lifetime protection.
    pub(crate) fn from_ptr(dep: *mut DistEntry) -> Option<Self> {
        NonNull::new(dep).map(Self)
    }

    /// The plain pointer to an entry the caller already has access to.
    pub(crate) fn from_entry(dep: &DistEntry) -> Self {
        Self(NonNull::from(dep))
    }

    /// The entry address for pointer comparisons and storage in runtime objects.
    pub(crate) fn as_ptr(self) -> *mut DistEntry {
        self.0.as_ptr()
    }

    /// Whether this is the current local node's entry.
    pub(crate) fn is_this(self) -> bool {
        self.as_ptr() == erts_this_dist_entry()
    }
}

impl Deref for DistEntryPtr {
    type Target = DistEntry;

    fn deref(&self) -> &Self::Target {
        raw::dist_entry_ref(&self.0)
    }
}

/// A counted `DistEntry *` reference, sharing `ErtsDistEntry2Bin(dep)->intern.refc`.
pub(crate) struct DistEntryRef(DistEntryPtr);

impl DistEntryRef {
    fn from_table(dep: &DistEntry, min: isize) -> Self {
        let refc = raw::de_refc_inc_read(dep);
        debug_assert!(refc >= min);
        if refc < 2 {
            raw::de_refc_inc(dep);
        }
        Self(DistEntryPtr::from_entry(dep))
    }

    /// Retain one reference from an already-live `DistEntry` borrow (e.g. a live dhandle).
    // Port of erts/emulator/beam/erl_node_tables.c:110 (erts_ref_dist_entry), OTP-29.1.1.
    pub(crate) fn from_live(dep: &DistEntry) -> Self {
        if raw::de_refc_inc_read(dep) == 1 {
            raw::de_refc_inc(dep);
        }
        Self(DistEntryPtr::from_entry(dep))
    }

    /// The `DistEntry *`, which the reference table walk matches entries by.
    pub(crate) fn as_ptr(&self) -> *mut DistEntry {
        self.0.as_ptr()
    }

    /// Whether this entry is the local node's `erts_this_dist_entry`.
    pub(crate) fn is_this(&self) -> bool {
        self.0.is_this()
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
        &self.0
    }
}

impl Drop for DistEntryRef {
    fn drop(&mut self) {
        raw::de_refc_dec(self);
    }
}

/// `dep->dflags` of a pending connection (erl_node_tables.c erts_set_dist_entry_pending).
pub(crate) const DFLAG_PENDING_DFLAGS: u64 =
    DFLAG_DIST_MANDATORY | DFLAG_DIST_HOPEFULLY | DFLAG_PENDING_CONNECT;
/// `DFLAG_SPAWN` in erts/emulator/beam/dist.h:64.
pub(crate) const DFLAG_SPAWN: u64 = 1 << 32;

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
    if size == 0 { 0 } else { 4 + 2 * size }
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
        return arinsal_maps::erts_empty_map();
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

/// `ERTS_NODE_TAB_DELAY_GC_INFINITY` (erl_node_tables.h): `ERTS_NODE_TAB_DELAY_GC_MAX + 1`.
pub(crate) const NODE_TAB_DELAY_GC_INFINITY: u64 = 100 * 1000 * 1000 + 1;
erts_cache_aligned! {
    static NEXT_CONN_SEED: AtomicU32 = AtomicU32::new(1);
}

/// Initializes `erts_dist_table`, which owns each allocation until `try_delete_dist_entry`.
// Port of erts/emulator/beam/erl_node_tables.c (erts_init_node_tables), OTP-29.1.1.
pub fn erts_init_node_tables() {
    raw::init_dist_table();
    arinsal_term::erts_init_node_table();
}

/// Initializes the global `monitor_nodes` subscription list.
// Port of erts/emulator/beam/dist.c (init_dist -> init_nodes_monitors), OTP-29.1.1.
pub(crate) fn init_dist() {
    raw::init_nodes_monitors();
    crate::dist::init_dist_trap_exports();
}

/// `erts_find_or_insert_dist_entry`: atom lookup, write-lock insertion on miss, then one ref.
// Port of erts/emulator/beam/erl_node_tables.c:352 (erts_find_or_insert_dist_entry), OTP-29.1.1.
pub(crate) fn find_or_insert_dist_entry(sysname: Atom) -> DistEntryRef {
    {
        let table = raw::dist_table_rlock();
        if let Some(dep) = table.hash.get(&sysname) {
            return DistEntryRef::from_table(dep, 1);
        }
    }
    let mut table = raw::dist_table_rwlock();
    // hash_put: dist_table_alloc links a new entry in at the head of
    // erts_not_connected_dist_entries, under the same write lock.
    let new = table.hash.get(&sysname).is_none();
    let dep = table.hash.put(&sysname);
    let dep = raw::with_dist_entry(dep, |dep| {
        if new {
            table.link(DeList::NotConnected, dep);
        }
        DistEntryRef::from_table(dep, 0)
    });
    drop(table);
    dep
}

/// `erts_find_dist_entry`: a borrowed entry for a thread that delays thread progress.
// Port of erts/emulator/beam/erl_node_tables.c (erts_find_dist_entry), OTP-29.1.1.
pub(crate) fn find_dist_entry(sysname: Atom) -> Option<DistEntryPtr> {
    find_dist_entry_unowned(sysname, false)
}

// Port of erts/emulator/beam/erl_node_tables.c (find_dist_entry, inc_refc = 0), OTP-29.1.1.
fn find_dist_entry_unowned(sysname: Atom, connected_only: bool) -> Option<DistEntryPtr> {
    let table = raw::dist_table_rlock();
    let dep = table.hash.get(&sysname)?;
    if connected_only && dep.cid() == Term::NIL {
        return None;
    }
    // A racing delete must wait for another thread-progress cycle after this lookup.
    raw::de_refc_inc_if_zero(dep);
    Some(DistEntryPtr::from_entry(dep))
}

/// `erts_channel_no_to_dist_entry`: this node's entry for channel 0, else the entry of the
/// node named by the atom with index `cno`.
// Port of erts/emulator/beam/erl_node_tables.c (erts_channel_no_to_dist_entry), OTP-29.1.1.
pub(crate) fn erts_channel_no_to_dist_entry(cno: u64) -> Option<DistEntryPtr> {
    if cno == u64::from(arinsal_term::ERST_INTERNAL_CHANNEL_NO) {
        return DistEntryPtr::from_ptr(erts_this_dist_entry());
    }
    let atoms = arinsal_term::global_atoms();
    // `atom_tab(cno) == NULL` never holds for a published index.
    if cno >= atoms.len() as u64 {
        return None;
    }
    find_dist_entry(Atom(cno as u32))
}

/// `erts_sysname_to_connected_dist_entry`: this node's entry for its own name, else the entry
/// of `sysname` when it has a connection (`dep->cid`).
// Port of erts/emulator/beam/erl_node_tables.c (erts_sysname_to_connected_dist_entry), OTP-29.1.1.
pub(crate) fn erts_sysname_to_connected_dist_entry(sysname: Atom) -> Option<DistEntryPtr> {
    let this = DistEntryPtr::from_ptr(erts_this_dist_entry())?;
    if this.sysname == sysname {
        return Some(this);
    }
    find_dist_entry_unowned(sysname, true)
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
pub(crate) fn dhandle_to_dist_entry(dhandle: Term) -> Option<(DistEntryPtr, u32)> {
    let (conn_id_term, ref_term) = arinsal_term::raw::Tuple2::try_from(dhandle).ok()?.pair();
    let conn_id = conn_id_term.as_small()? as u32;
    let dep = ref_term.with_magic_payload::<DistEntry, _>(DistEntryPtr::from_entry)?;
    Some((dep, conn_id))
}

/// `erts_dist_table_size()`: the bytes of `erts_dist_table`, its entries and their atom
/// caches (`erlang:memory/0`'s `dist_table`).
// Port of erts/emulator/beam/erl_node_tables.c (erts_dist_table_size) and hash.c
// (hash_table_sz), OTP-29.1.1.
pub(crate) fn erts_dist_table_size() -> u64 {
    let lock = !crate::erl_crash_dump::erts_is_crash_dumping();
    let table = raw::dist_table_read(lock);
    let dist_entries: isize = [
        DeList::Hidden,
        DeList::Visible,
        DeList::Pending,
        DeList::NotConnected,
    ]
    .into_iter()
    .map(|list| table.count(list))
    .sum();
    // hash_table_sz: the Hash header, the bucket array and the name "dist_table".
    let hash_table_sz = std::mem::size_of::<arinsal_term::Hash<DistTableFunctions>>()
        + table.hash.bucket_bytes()
        + "dist_table".len()
        + 1;
    (hash_table_sz
        + dist_entries.unsigned_abs() * std::mem::size_of::<DistEntry>()
        + crate::dist::erts_dist_cache_size()) as u64
}

/// Schedule deferred deletion of `dep` after a thread-progress cycle and `node_tab_delete_delay`.
// Port of erts/emulator/beam/erl_node_tables.c:429 (schedule_delete_dist_entry) and
// erl_node_tables.h:253 (erts_schedule_delete_dist_entry), OTP-29.1.1.
pub(crate) fn erts_schedule_delete_dist_entry(dep: *mut DistEntry) {
    let normal = crate::erl_process::sched_data_key::erts_get_scheduler_data(|esdp| {
        !esdp.sched_type.is_dirty()
    }) == Some(true);
    if normal {
        let lop = raw::with_dist_entry(dep, |entry| entry.later_op.as_list_node());
        crate::erts_schedule_thr_prgr_later_op(start_timer_delete_dist_entry, dep.cast(), lop);
    } else {
        // erl_node_tables.c:441-454: aux work cannot run on a dirty scheduler; jump to
        // scheduler 1, which is always online.
        raw::schedule_delete_dist_entry_on_scheduler_1(dep);
    }
}

/// Start `node_tab_delete_delay` after thread progress has completed.
// Port of erts/emulator/beam/erl_node_tables.c:459 (start_timer_delete_dist_entry), OTP-29.1.1.
pub(crate) fn start_timer_delete_dist_entry(vdep: *mut ()) {
    let delay = arinsal_term::node_tab_delete_delay();
    if delay == 0 {
        prepare_try_delete_dist_entry(vdep.cast());
    } else if delay > 0 {
        crate::erl_process::timer::erts_start_timer_callback(
            delay as u64,
            prepare_try_delete_dist_entry,
            vdep.cast(),
        );
    }
}

/// Fast-path refc recheck without `erts_dist_table_rwmtx` before attempting deletion.
// Port of erts/emulator/beam/erl_node_tables.c:473 (prepare_try_delete_dist_entry), OTP-29.1.1.
pub(crate) fn prepare_try_delete_dist_entry(vdep: *mut std::ffi::c_void) {
    let dep = vdep.cast::<DistEntry>();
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
        let guard = entry.rwlock();
        if guard.state != ConnState::Idle && raw::de_refc_read(entry) == 0 {
            let sysname = entry.sysname;
            let state = guard.state;
            if state != ConnState::Pending {
                panic!("Garbage collecting connected distribution entry");
            }
            crate::dist::erts_abort_pending_connection_rwunlock(entry, guard);
            report_gc_active_dist_entry(sysname, state);
        } else {
            drop(guard);
        }
    });

    let refc = {
        let mut table = raw::dist_table_rwlock();
        let refc = raw::with_dist_entry(dep, raw::de_refc_dec_read);
        if refc == -1 {
            // hash_erase: dist_table_free unlinks the entry, which is idle and so on
            // erts_not_connected_dist_entries.
            raw::with_dist_entry(dep, |entry| table.unlink(DeList::NotConnected, entry));
            table.hash.erase(dep);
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
    arinsal_arith::printf_term::erts_printf_t(&mut buf, Term::atom(sysname), -1);
    buf.extend_from_slice(b" in state: ");
    buf.extend_from_slice(state_str.as_bytes());
    let text = String::from_utf8_lossy(&buf);
    crate::utils::erts_send_error_to_logger_nogl(&text);
}

/// `erts_is_alive`: set by `setnode/2` and `set_node_not_alive` under the thread-progress block.
static IS_ALIVE: AtomicBool = AtomicBool::new(false);

erts_cache_aligned! {
    /// `no_nodes` (dist.c): the net_kernel plus every connected distribution controller; the node
    /// goes not-alive when it drops to zero.
    static NO_NODES: AtomicI64 = AtomicI64::new(0);
}

/// `nodedown` (dist.c): the reason and backing heap fragment `erts_do_net_exits` of `net_kernel`
/// leaves for `set_node_not_alive`, which reports it with the nodedown message of this node.
/// Written by net_kernel's exit before the last `dec_no_nodes`, read and reset by
/// `set_node_not_alive` under the thread-progress block, without a lock.
static NODEDOWN: arinsal_term::message::HeapFragmentTerm =
    arinsal_term::message::HeapFragmentTerm::nil();

/// Makes `sysname` the local node of the node table and publishes it as `erts_this_node`. The
/// caller holds the thread-progress block, so no thread reads the identity while it changes.
// Port of erts/emulator/beam/erl_node_tables.c:1042-1075 (erts_set_this_node), OTP-29.1.1.
pub(crate) fn set_this_node(sysname: Atom, creation: u32) {
    arinsal_term::set_this_node(sysname, creation);
    let dist_entry = find_or_insert_dist_entry(sysname);
    dist_entry.rwlock().rest.creation = creation;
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
    let ix = crate::erl_process::sched_data_key::erts_get_scheduler_id();
    debug_assert_ne!(ix, 0, "dec_no_nodes runs on a normal scheduler");
    // Port of erts/emulator/beam/dist.c:881 (dec_no_nodes), OTP-29.1.1.
    raw::schedule_set_node_not_alive(ix);
}

/// Remember the nodedown reason of this node (`nodedown.reason` / `nodedown.bp`).
// Port of erts/emulator/beam/dist.c:1007-1019 (erts_do_net_exits), OTP-29.1.1.
pub(crate) fn set_nodedown_reason(reason: Term) {
    NODEDOWN.set(reason);
}

/// `erts_this_node`: the local node name and creation, read without the table lock.
///
/// Port of erts/emulator/beam/erl_node_tables.c (erts_this_node), OTP-29.1.1: published by
/// [`set_this_node`] and only changed by `setnode/2`.
pub(crate) fn this_node() -> (&'static str, u32) {
    let (atom, creation) = arinsal_term::this_node();
    (arinsal_term::global_atoms().text(atom), creation)
}

/// `erts_is_alive`.
pub(crate) fn is_alive() -> bool {
    IS_ALIVE.load(Ordering::Acquire)
}

/// The entry held by a live boxed external PID, port or reference.
// Port of erts/emulator/beam/erl_node_container_utils.h (external_pid_dist_entry,
// external_port_dist_entry, external_ref_dist_entry), OTP-29.1.1.
pub(crate) fn external_dist_entry(term: Term) -> Option<DistEntryPtr> {
    arinsal_term::raw::external_dist_entry(term).map(|dep| DistEntryPtr(dep.cast()))
}

/// `erts_this_dist_entry`: the plain `DistEntry *` of this node. The global holds one
/// reference, which `erts_set_this_node` (setnode_2) takes and releases; readers take none
/// and use it until their thread passes thread progress.
// Port of erts/emulator/beam/erl_node_tables.c:52 (erts_this_dist_entry), OTP-29.1.1.
pub(crate) fn erts_this_dist_entry() -> *mut DistEntry {
    arinsal_term::erts_this_dist_entry().cast()
}

const CON_ID_MASK: u32 = 0x00ff_ffff;

fn fresh_entry() -> NodeEntry {
    NodeEntry {
        creation: 0,
        opts: DeOwned::new(0),
        tmp_out_queue: DeOwned::default(),
        finalized_out_queue: DeOwned::default(),
        send: None,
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
        let mut entry = dep.rwlock();
        if entry.state == ConnState::Idle {
            erts_set_dist_entry_pending(&dep, &mut entry);
        }
        dep.connection_id()
    };
    Some((dep, conn_id))
}

/// Which `erts_*_dist_entries` list of erl_node_tables.c an entry is on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DeList {
    /// `erts_hidden_dist_entries`.
    Hidden = 0,
    /// `erts_visible_dist_entries`.
    Visible = 1,
    /// `erts_pending_dist_entries`.
    Pending = 2,
    /// `erts_not_connected_dist_entries`, which includes `erts_this_dist_entry`.
    NotConnected = 3,
}

/// The list of a connected or exiting entry: visible when published.
fn connected_list(dflags: u64) -> DeList {
    if dflags & DFLAG_PUBLISHED != 0 {
        DeList::Visible
    } else {
        DeList::Hidden
    }
}

/// Move an idle entry to pending: a new connection id, the pending flags and a new `mld`.
/// The caller holds the entry lock.
// Port of erts/emulator/beam/erl_node_tables.c (erts_set_dist_entry_pending), OTP-29.1.1.
pub(crate) fn erts_set_dist_entry_pending(dep: &DistEntry, entry: &mut DeWriteLock<'_>) {
    let mld = crate::monitor_link::MonLnkDistPtr::new(dep.sysname.0);
    let mut table = raw::dist_table_rwlock();
    debug_assert!(!dep.is_this_entry());
    debug_assert_eq!(entry.state, ConnState::Idle);
    debug_assert_eq!(dep.cid(), Term::NIL);
    table.unlink(DeList::NotConnected, dep);
    entry.state = ConnState::Pending;
    entry.dflags = DFLAG_PENDING_DFLAGS;
    let connection_id = (dep.connection_id() + 1) & CON_ID_MASK;
    dep.set_connection_id(connection_id);
    debug_assert!(entry.mld.is_none());
    mld.set_connection_id(connection_id);
    entry.mld = Some(mld);
    table.link(DeList::Pending, dep);
}

/// Move a pending entry to connected with controller `cid` and the negotiated `flags`. The
/// caller holds the entry lock.
// Port of erts/emulator/beam/erl_node_tables.c (erts_set_dist_entry_connected), OTP-29.1.1.
pub(crate) fn erts_set_dist_entry_connected(
    dep: &DistEntry,
    entry: &mut DeWriteLock<'_>,
    cid: Term,
    flags: u64,
) {
    debug_assert!(entry.mld.is_some());
    let mut table = raw::dist_table_rwlock();
    debug_assert!(!dep.is_this_entry());
    debug_assert_eq!(dep.cid(), Term::NIL);
    debug_assert_eq!(entry.state, ConnState::Pending);
    debug_assert!(!entry.rest.pending_nodedown);
    table.unlink(DeList::Pending, dep);
    entry.state = ConnState::Connected;
    entry.dflags = flags & !DFLAG_PENDING_CONNECT;
    dep.set_cid(cid);
    dep.input_handler.store(cid.word(), Ordering::Relaxed);
    dep.in_.store(0, Ordering::Relaxed);
    dep.out.store(0, Ordering::Relaxed);
    table.link(connected_list(flags), dep);
}

/// Move a pending, connected or exiting entry back to idle. The caller holds the entry lock.
// Port of erts/emulator/beam/erl_node_tables.c (erts_set_dist_entry_not_connected),
// OTP-29.1.1.
pub(crate) fn erts_set_dist_entry_not_connected(dep: &DistEntry, entry: &mut DeWriteLock<'_>) {
    let mut table = raw::dist_table_rwlock();
    debug_assert!(!dep.is_this_entry());
    let list = if entry.state == ConnState::Pending {
        debug_assert_eq!(dep.cid(), Term::NIL);
        DeList::Pending
    } else {
        debug_assert_ne!(entry.state, ConnState::Idle);
        debug_assert!(dep.cid().is_port() || dep.cid().is_pid());
        connected_list(entry.dflags)
    };
    table.unlink(list, dep);
    entry.state = ConnState::Idle;
    entry.dflags = 0;
    *entry.rest.opts.get_mut() = 0;
    dep.set_cid(Term::NIL);
    table.link(DeList::NotConnected, dep);
}

/// `erts_rwmtx_rlock(&erts_dist_table_rwmtx)`: the dist table and its lists under the read
/// lock.
pub(crate) fn erts_dist_table_rlock() -> raw::DistTableRead {
    raw::dist_table_rlock()
}

/// The dist table and its lists, under the read lock only when `lock` (`int lock =
/// !ERTS_IS_CRASH_DUMPING`), or unlocked with thread progress blocked.
pub(crate) fn erts_dist_table_read(lock: bool) -> raw::DistTableRead {
    raw::dist_table_read(lock)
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
        crate::proc_queue_signal(
            None,
            from,
            pid,
            &mut Some(msg_node),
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
pub(crate) fn init_node_tab_delete_delay(dd_sec: i32) {
    let milliseconds = if dd_sec == crate::erl_init::ERTS_NODE_TAB_DELAY_GC_INFINITY {
        -1
    } else {
        i64::from(dd_sec) * 1000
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
        ConnState, DFLAG_PUBLISHED, DeList, DistEntry, DistEntryPtr, dhandle_to_dist_entry,
        erts_build_dhandle, erts_dist_table_rlock, erts_set_dist_entry_connected,
        erts_set_dist_entry_not_connected, find_dist_entry, is_node_name, new_connection,
        prepare_try_delete_dist_entry, set_this_node, test_node_tab_delayed_delete,
    };
    use crate::nif_test_support::{
        run_on_normal_scheduler, start_nif_test_scheduler, wait_for_thread_progress,
    };
    use arinsal_term::Atom;
    use similar_asserts::assert_eq;

    /// The booted test runtime (erl_init's `erts_init_node_tables`, then scheduler threads) with
    /// `node_tab_delayed_delete` set as `erts_debug:set_internal_state/2` sets it.
    fn setup(milliseconds: i64) {
        start_nif_test_scheduler();
        test_node_tab_delayed_delete(milliseconds);
    }

    /// `prepare_try_delete_dist_entry` runs on a normal scheduler, from a later op or timer.
    fn prepare_try_delete_on_scheduler(dep: *mut super::DistEntry) {
        let addr = dep.expose_provenance();
        run_on_normal_scheduler(move || {
            prepare_try_delete_dist_entry(std::ptr::with_exposed_provenance_mut(addr));
        });
    }

    fn atom(name: &str) -> Atom {
        arinsal_term::global_atoms().intern(name).unwrap()
    }

    fn entry(node: &str) -> DistEntryPtr {
        find_dist_entry(atom(node)).expect("test node has a distribution entry")
    }

    #[test]
    fn node_table_entries_share_the_atom_keyed_dist_entry() {
        setup(0);
        let sysname = atom("dist_entry_node_table@localhost");
        let first = arinsal_term::Node::new(sysname, 4);
        let second = arinsal_term::Node::new(sysname, 5);
        let entry = entry("dist_entry_node_table@localhost");
        assert_eq!(first.entry().dist_entry(), second.entry().dist_entry());
        assert_eq!(first.entry().dist_entry().cast(), entry.0);
    }

    #[test]
    fn external_and_local_dist_entry_lookups_borrow_their_owners() {
        setup(0);
        let local = atom("local_dist_entry@localhost");
        set_this_node(local, 4);
        let this = super::erts_channel_no_to_dist_entry(0).expect("local entry");
        let before = super::raw::de_refc_read(&this);
        assert!(this.is_this());
        assert_eq!(
            super::erts_sysname_to_connected_dist_entry(local),
            Some(this)
        );
        assert_eq!(super::raw::de_refc_read(&this), before);

        let remote = atom("external_dist_entry@localhost");
        let mut heap = arinsal_term::VecHeap::new();
        let pid = arinsal_term::TermBuilder::new(&mut heap).external_pid(
            arinsal_term::Node::new(remote, 5),
            1,
            0,
        );
        let entry = super::external_dist_entry(pid).expect("external pid entry");
        assert_eq!(super::raw::de_refc_read(&entry), 1);
        assert_eq!(
            super::erts_channel_no_to_dist_entry(u64::from(remote.0)),
            Some(entry)
        );
        assert_eq!(super::erts_sysname_to_connected_dist_entry(remote), None);
        assert_eq!(super::raw::de_refc_read(&entry), 1);
    }

    #[test]
    fn set_local_node_replaces_the_local_entry() {
        setup(0);
        let test_atom = atom("test@localhost");
        set_this_node(test_atom, 4);
        assert_eq!(super::this_node(), ("test@localhost", 4));
        assert_eq!(entry("test@localhost").rwlock().rest.creation, 4);
        set_this_node(arinsal_term::atoms::NONAME, 0);
        assert_eq!(super::this_node(), ("nonode@nohost", 0));
        wait_for_thread_progress();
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

    /// Whether `dep` is on `list` of the dist table.
    fn on_list(list: DeList, dep: &DistEntry) -> bool {
        let table = erts_dist_table_rlock();
        let mut found = false;
        let mut length = 0;
        table.walk(list, |entry| {
            length += 1;
            found |= std::ptr::eq(entry, dep);
        });
        assert_eq!(length, table.count(list));
        found
    }

    #[test]
    fn connection_states_move_the_entry_between_the_dist_table_lists() {
        setup(-1);
        set_this_node(atom("a@host"), 4);
        let sysname = atom("lists_peer@localhost");
        let idle = super::find_or_insert_dist_entry(sysname);
        assert!(on_list(DeList::NotConnected, &idle));
        let (dep, id) = new_connection(sysname).unwrap();
        assert!(on_list(DeList::Pending, &dep));
        assert!(!on_list(DeList::NotConnected, &dep));
        let cid = arinsal_term::Term::pid(77, 0).unwrap();
        {
            let mut entry = dep.rwlock();
            entry.rest.creation = 9;
            erts_set_dist_entry_connected(&dep, &mut entry, cid, DFLAG_PUBLISHED);
            assert_eq!(entry.state, ConnState::Connected);
            assert_eq!(entry.dflags, DFLAG_PUBLISHED);
        }
        assert_eq!(dep.cid(), cid);
        assert_eq!(dep.connection_id(), id);
        assert!(on_list(DeList::Visible, &dep));
        assert!(!on_list(DeList::Pending, &dep));
        let mld = {
            let mut entry = dep.rwlock();
            let mld = entry.mld.take().expect("connected entry owns mld");
            erts_set_dist_entry_not_connected(&dep, &mut entry);
            assert_eq!(entry.state, ConnState::Idle);
            assert_eq!(entry.dflags, 0);
            mld
        };
        run_on_normal_scheduler(move || {
            crate::erl_process::erts_get_scheduler_data(|esdp| {
                let later_ops = esdp.aux_work_data.later_cell();
                let before = arinsal_thr_progress::raw::aux_work_later_ref(later_ops).list_len();
                mld.mark_dead().release();
                assert_eq!(
                    arinsal_thr_progress::raw::aux_work_later_ref(later_ops).list_len(),
                    before + 1
                );
            })
            .expect("normal scheduler");
        });
        wait_for_thread_progress();
        assert_eq!(dep.cid(), arinsal_term::Term::NIL);
        assert!(on_list(DeList::NotConnected, &dep));
        assert!(!on_list(DeList::Visible, &dep));
    }

    #[test]
    fn new_connection_moves_idle_to_pending_and_reuses_id() {
        setup(-1);
        set_this_node(atom("a@host"), 4);
        let (dep1, id1) = new_connection(atom("b@host")).unwrap();
        {
            let dep = entry("b@host");
            assert_eq!(dep.as_ptr(), dep1.as_ptr());
            let entry = dep.rlock();
            assert_eq!(entry.state, ConnState::Pending);
            assert_eq!(dep.connection_id(), id1);
        }
        let (dep2, id2) = new_connection(atom("b@host")).unwrap();
        assert_eq!(id1, id2);
        assert_eq!(dep1.as_ptr(), dep2.as_ptr());
        assert!(new_connection(atom("a@host")).is_none());
    }

    #[test]
    fn new_connection_accepts_unqualified_node_atoms() {
        setup(-1);
        set_this_node(atom("a@host"), 4);
        let (dep, id) = new_connection(atom("gurka")).unwrap();
        let found = entry("gurka");
        assert_eq!(dep.as_ptr(), found.as_ptr());
        let entry = found.rwlock();
        assert_eq!(entry.state, ConnState::Pending);
        assert_eq!(found.connection_id(), id);
    }

    #[test]
    fn abort_pending_clears_pending() {
        setup(-1);
        set_this_node(atom("a@host"), 4);
        let (dep, id) = new_connection(atom("b@host")).unwrap();
        let (aborted, reds) = run_on_normal_scheduler(move || {
            crate::dist::abort_pending_connection_locally(&dep, id)
        });
        assert!(aborted);
        assert_eq!(reds, 0);
        let found = entry("b@host");
        let locked = found.rwlock();
        assert_eq!(locked.state, ConnState::Idle);
        assert!(locked.mld.is_none());
    }

    #[test]
    fn prepare_try_delete_revival_and_reschedule() {
        setup(-1);
        let peer = atom("revive_peer@host");
        let dep = super::find_or_insert_dist_entry(peer);
        let raw_dep = dep.as_ptr();
        // Drop with delay = -1: refc reaches 0, entry remains pending deletion.
        drop(dep);
        wait_for_thread_progress();
        assert_eq!(
            super::raw::with_dist_entry(raw_dep, super::raw::de_refc_read),
            0
        );

        // Revive the entry: refc bumps 0 -> 1 -> 2 (caller + pending delete).
        let revived = super::find_or_insert_dist_entry(peer);
        assert_eq!(revived.as_ptr(), raw_dep);
        assert_eq!(super::raw::de_refc_read(&revived), 2);

        // Simulated delayed callback sees refc == 2, decrements pending delete -> 1, keeps entry.
        prepare_try_delete_on_scheduler(raw_dep);
        assert_eq!(super::raw::de_refc_read(&revived), 1);

        // A borrowed lookup renews a pending delete without taking an owner count.
        drop(revived);
        wait_for_thread_progress();
        let raced = find_dist_entry(peer).expect("entry stays until erased");
        assert_eq!(raced.as_ptr(), raw_dep);
        assert_eq!(super::raw::de_refc_read(&raced), 1);
        assert_eq!(find_dist_entry(peer), Some(raced));
        assert_eq!(super::raw::de_refc_read(&raced), 1);

        // Switch delay to 0: prepare_try_delete_dist_entry decrements 1 -> 0 and reschedules,
        // which reaches try_delete_dist_entry (0 -> -1) and erases the entry.
        test_node_tab_delayed_delete(0);
        prepare_try_delete_on_scheduler(raw_dep);
        wait_for_thread_progress();
        assert!(find_dist_entry(peer).is_none());
    }

    /// A dist entry waiting for its `node_tab_delete_delay` is a callback timer of
    /// `prepare_try_delete_dist_entry`, which `setup_reference_table` finds through
    /// `erts_debug_callback_timer_foreach`.
    #[test]
    fn delayed_delete_dist_entry_is_found_by_the_callback_timer_walk() {
        setup(60_000);
        let peer = atom("timer_walk_peer@host");
        let dep = super::find_or_insert_dist_entry(peer);
        let raw_dep = dep.as_ptr().cast::<std::ffi::c_void>();
        // refc reaches 0: a later op starts the timer once thread progress passed.
        drop(dep);
        wait_for_thread_progress();
        let mut found = Vec::new();
        let mut other = Vec::new();
        crate::erl_process::erts_scheduler().with_thread_progress_blocked(|| {
            crate::erl_process::timer::erts_debug_callback_timer_foreach(
                prepare_try_delete_dist_entry,
                |_timeout_pos, arg| found.push(arg),
            );
            crate::erl_process::timer::erts_debug_callback_timer_foreach(
                arinsal_term::try_delete_node,
                |_timeout_pos, arg| other.push(arg),
            );
        });
        assert_eq!(found, [raw_dep]);
        assert_eq!(other, Vec::<*mut std::ffi::c_void>::new());
    }

    #[test]
    fn dhandle_magic_ref_resolves_dist_entry_and_retains_lifetime() {
        setup(0);
        set_this_node(atom("a@host"), 4);
        let peer = atom("dhandle_peer@host");
        let (dep, id) = new_connection(peer).unwrap();
        let expected_addr = dep.as_ptr() as usize;

        let mut heap = arinsal_term::VecHeap::new();
        let dhandle = erts_build_dhandle(&mut heap, &dep, id);
        drop(dep);

        // The dhandle's magic ref keeps the DistEntry alive even with delete_delay == 0.
        let (resolved, resolved_id) = dhandle_to_dist_entry(dhandle).unwrap();
        assert_eq!(resolved_id, id);
        assert_eq!(resolved.as_ptr() as usize, expected_addr);
        assert_eq!(find_dist_entry(peer), Some(resolved));
        assert_eq!(super::raw::de_refc_read(&resolved), 1);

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
        wait_for_thread_progress();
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
        assert_eq!(words, 4);
        let mut frag = arinsal_term::message::NodeFragment::new_message_buffer(words);
        let msg = up_visible.build(&mut frag.fragment_mut(), opts_empty_map);
        assert_eq!(arinsal_term::size_object(msg), words + 3);
        let tup = arinsal_term::raw::Tuple::try_from(msg).unwrap();
        assert_eq!(tup.arity(), 3);
        assert_eq!(tup.get(0), Some(nodeup));
        assert_eq!(tup.get(1), Some(node));
        let map = arinsal_maps::checked_map(tup.get(2).unwrap()).unwrap();
        assert_eq!(map.size(), 0);
        assert_eq!(map.term(), arinsal_maps::erts_empty_map());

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
