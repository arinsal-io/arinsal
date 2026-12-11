//! The node table: one `ErlNode` per `(sysname, creation)`, shared by every external pid, port
//! and reference that names that node.
//!
//! Port of erts/emulator/beam/erl_node_tables.c (`erts_node_table`, `erts_node_table_rwmtx`,
//! `node_table_hash`, `node_table_cmp`, `node_table_alloc`, `node_table_free`,
//! `erts_find_node`, `erts_find_or_insert_node`, `try_delete_node`, `erts_schedule_delete_node`,
//! `erts_this_node`, `erts_set_this_node`, the node part of `erts_init_node_tables`) and
//! erl_node_tables.h (`ErlNode`, `erts_init_node_entry`, `erts_ref_node_entry`,
//! `erts_deref_node_entry`, `erts_node_refc`), OTP-29.1.1.
//!
//! An `ExternalThing` holds the address of its `ErlNode` in its node word and one counted
//! reference on it; the reference is released when the thing's off-heap list is swept.

use crate::raw::rwmtx_data::{RwMtxData, RwMtxReadGuard, RwMtxWriteGuard};
use arinsal_thr_progress::InitOnceStatic;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicIsize, AtomicPtr, AtomicU32, Ordering};

use arinsal_alloc::ethread::{ErtsRwMtx, EthrRwMutexOptions, EthrRwMutexType};

use arinsal_alloc::typed::ErtsAlcType;

use crate::index_table::{
    Hash, HashBucket, HashEntry, HashFunctions, HashValue, alloc_entry, free_entry,
};
use crate::monitor_link::MonLnkDistPtr;
use crate::raw::node_table::DeOwned;
use crate::{Atom, Term, atoms};

/// `ErlNode` (erl_node_tables.h).
#[repr(C)]
pub struct ErlNode {
    /// `hash_bucket`: first member, so the entry address is its bucket address.
    hash_bucket: HashBucket,
    /// `refc`: -1 while only the table holds the entry, as `erts_init_node_entry(enp, -1)`.
    refc: AtomicIsize,
    /// `sysname`: the tagged atom word (`Eterm`), which generated code for `node/0` loads at
    /// [`ERL_NODE_SYSNAME_OFFSET`] through `erts_this_node`.
    sysname: u64,
    /// `creation`.
    creation: u32,
    /// `DistEntry *dist_entry`: the counted reference owned by this node table entry.
    dist_entry: NonNull<DistEntryHead>,
}

impl HashEntry for ErlNode {}

impl ErlNode {
    /// `np->sysname`.
    pub fn sysname(&self) -> Atom {
        Term(self.sysname)
            .as_atom()
            .expect("ErlNode sysname is an atom")
    }

    /// `np->creation`.
    pub fn creation(&self) -> u32 {
        self.creation
    }

    /// `np->dist_entry`, referenced until `node_table_free`.
    pub fn dist_entry(&self) -> NonNull<DistEntryHead> {
        self.dist_entry
    }

    /// `erts_node_refc`.
    pub fn refc(&self) -> isize {
        self.refc.load(Ordering::Acquire)
    }

    /// `erts_ref_node_entry` (`erts_refc_inctest`): the new count, at least `min_val`.
    fn ref_entry(&self, min_val: isize) -> isize {
        let refc = self.refc.fetch_add(1, Ordering::AcqRel) + 1;
        debug_assert!(
            refc >= min_val,
            "erts_ref_node_entry: refc {refc} < {min_val}"
        );
        refc
    }
}

/// `ERST_INTERNAL_CHANNEL_NO` (erl_node_tables.h).
pub const ERST_INTERNAL_CHANNEL_NO: u32 = 0;

/// `ERTS_DE_STATE_*` (erl_node_tables.h): the connection lifecycle of a `DistEntry`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnState {
    Idle,
    Pending,
    Connected,
    Exiting,
}

/// `ERTS_ATOM_CACHE_SIZE` (external.h).
pub const ERTS_ATOM_CACHE_SIZE: usize = 2048;

/// The output half, `out_arr`, of a connection's atom cache (dist.h `ErtsAtomCache`), owned
/// by the controller.
#[derive(Clone, Debug)]
pub struct ErtsAtomCache {
    out_arr: Box<[Option<Atom>]>,
}

impl Default for ErtsAtomCache {
    fn default() -> Self {
        Self {
            out_arr: vec![None; ERTS_ATOM_CACHE_SIZE].into_boxed_slice(),
        }
    }
}

impl ErtsAtomCache {
    /// `out_arr[cix]`.
    pub fn out(&self, cix: usize) -> Option<Atom> {
        self.out_arr.get(cix).copied().flatten()
    }

    /// `out_arr[cix] = atom`.
    pub fn set_out(&mut self, cix: usize, atom: Atom) {
        self.out_arr[cix] = Some(atom);
    }
}

/// `dep->cache` (dist.h `struct cache`): both halves of a connection's atom cache.
#[derive(Debug)]
pub struct ErtsDistCache {
    /// `in_arr`: the atoms the peer cached, `THE_NON_VALUE` in an unused slot; owned by the
    /// input handler.
    pub in_arr: DeOwned<[Term; ERTS_ATOM_CACHE_SIZE]>,
    /// `out_arr`, owned by the controller.
    pub out_arr: DeOwned<ErtsAtomCache>,
}

impl Default for ErtsDistCache {
    /// `create_cache`: every `in_arr` slot `THE_NON_VALUE`, every `out_arr` slot unused.
    // Port of erts/emulator/beam/dist.c (create_cache), OTP-29.1.1.
    fn default() -> Self {
        Self {
            in_arr: DeOwned::new([Term::NON_VALUE; ERTS_ATOM_CACHE_SIZE]),
            out_arr: DeOwned::default(),
        }
    }
}

/// The fields of `struct dist_entry_` that `dep->rwmtx` protects and external.c reads
/// (`erts_prepare_dist_ext`).
// Port of erts/emulator/beam/erl_node_tables.h (struct dist_entry_: state, dflags, mld,
// cache), OTP-29.1.1.
#[derive(Debug)]
pub struct DistEntryRw {
    /// `dep->state`.
    pub state: ConnState,
    /// `dep->dflags`: 0 when idle, the pending flags while pending, the negotiated flags
    /// while connected.
    pub dflags: u64,
    /// `dep->mld`: the links and monitors of the current (pending or up) connection.
    pub mld: Option<MonLnkDistPtr>,
    /// `dep->cache`: the atom cache, created at setup when the connection uses
    /// `DFLAG_DIST_HDR_ATOM_CACHE`.
    pub cache: Option<Box<ErtsDistCache>>,
}

impl DistEntryRw {
    /// An idle entry's fields.
    const fn idle() -> Self {
        Self {
            state: ConnState::Idle,
            dflags: 0,
            mld: None,
            cache: None,
        }
    }

    /// `dep->cache ? &dep->cache->out_arr : NULL`, used by the controller under
    /// `erts_de_rlock`.
    pub fn with_out_cache<R>(&self, f: impl FnOnce(Option<&mut ErtsAtomCache>) -> R) -> R {
        match self.cache.as_deref() {
            Some(cache) => cache.out_arr.with(|out_arr| f(Some(out_arr))),
            None => f(None),
        }
    }

    /// `dep->cache ? dep->cache->in_arr : NULL`, used by the input handler under
    /// `erts_de_rlock`.
    pub fn with_in_cache<R>(
        &self,
        f: impl FnOnce(Option<&mut [Term; ERTS_ATOM_CACHE_SIZE]>) -> R,
    ) -> R {
        match self.cache.as_deref() {
            Some(cache) => cache.in_arr.with(|in_arr| f(Some(in_arr))),
            None => f(None),
        }
    }
}

/// The leading fields of `struct dist_entry_` (erl_node_tables.h): `hash_bucket`, first as the
/// hash table requires, `sysname`, `rwmtx`, `connection_id` and the fields `rwmtx` protects
/// that external.c reads. The runtime's `#[repr(C)] DistEntry` starts with it
/// ([`crate::raw::node_table::alloc_dist_entry`]), so a `&DistEntryHead` is the `DistEntry *`
/// external.c holds in `ErtsDistExternal.dep`.
#[repr(C)]
pub struct DistEntryHead {
    hash_bucket: HashBucket,
    /// `dep->sysname`: atom identity is the key of `erts_dist_table`.
    pub sysname: Atom,
    /// `dep->rwmtx`: a frequent-read `erts_rwmtx_t`.
    pub(crate) rwmtx: ErtsRwMtx,
    /// `dep->connection_id`, masked to 24 bits (`ERTS_DIST_CON_ID_MASK`). Written by
    /// `erts_set_dist_entry_pending` with `rwmtx` and the dist table write lock held, read
    /// under either (nodes/1 reads it under the table lock only).
    connection_id: AtomicU32,
    /// The fields `rwmtx` protects that external.c reads.
    pub(crate) rw: DeOwned<DistEntryRw>,
}

impl DistEntryHead {
    /// The head of a new idle entry for `sysname` with connection id `connection_id`, built
    /// only inside its entry by `alloc_dist_entry`.
    pub(crate) fn new(sysname: Atom, connection_id: u32) -> Self {
        Self {
            hash_bucket: HashBucket::new(),
            sysname,
            rwmtx: ErtsRwMtx::with_options(EthrRwMutexOptions {
                kind: EthrRwMutexType::FrequentRead,
                ..Default::default()
            }),
            connection_id: AtomicU32::new(connection_id),
            rw: DeOwned::new(DistEntryRw::idle()),
        }
    }

    /// `dep == erts_this_dist_entry`.
    pub fn is_this(&self) -> bool {
        std::ptr::eq(self, erts_this_dist_entry())
    }

    /// `dist_entry_channel_no(dep)`.
    // Port of erts/emulator/beam/erl_node_container_utils.h (dist_entry_channel_no),
    // OTP-29.1.1.
    pub fn channel_no(&self) -> u32 {
        if self.is_this() {
            ERST_INTERNAL_CHANNEL_NO
        } else {
            self.sysname.0
        }
    }

    /// `dep->connection_id`, read under the entry lock or the dist table lock.
    pub fn connection_id(&self) -> u32 {
        self.connection_id.load(Ordering::Relaxed)
    }

    /// `dep->connection_id = connection_id` with the entry lock and the table write lock held.
    pub fn set_connection_id(&self, connection_id: u32) {
        self.connection_id.store(connection_id, Ordering::Relaxed);
    }
}

/// Some large primes (erl_node_tables.c).
const PRIME0: HashValue = 268_438_039;

/// `HashFunctions` of `erts_node_table`.
struct NodeTableFunctions;

impl HashFunctions for NodeTableFunctions {
    type Entry = ErlNode;
    type Template<'a> = (Atom, u32);

    // Port of erl_node_tables.c (node_table_hash).
    fn hash(&self, &(sysname, creation): &(Atom, u32)) -> HashValue {
        let h = crate::global_atoms().hvalue(sysname).unwrap_or(0);
        h.wrapping_add(HashValue::from(creation))
            .wrapping_mul(PRIME0)
    }

    // Port of erl_node_tables.c (node_table_cmp).
    fn cmp(&self, &(sysname, creation): &(Atom, u32), obj: &ErlNode) -> bool {
        obj.sysname == Term::atom(sysname).tagged_word() && obj.creation == creation
    }

    // Port of erl_node_tables.c (node_table_alloc).
    fn alloc(&self, &(sysname, creation): &(Atom, u32)) -> *mut ErlNode {
        alloc_entry(ErtsAlcType::NODE_ENTRY, || ErlNode {
            hash_bucket: HashBucket::new(),
            refc: AtomicIsize::new(-1),
            sysname: Term::atom(sysname).tagged_word(),
            creation,
            dist_entry: crate::raw::find_or_insert_dist_entry(sysname),
        })
    }

    // Port of erl_node_tables.c (node_table_free): `ErlNode *erlnode = (ErlNode *) venp`.
    fn free(&self, erlnode: *mut ErlNode) {
        crate::raw::deref_dist_entry(crate::raw::node_entry(erlnode).dist_entry);
        free_entry(erlnode, ErtsAlcType::NODE_ENTRY);
    }
}

/// `offsetof(ErlNode, sysname)`.
pub const ERL_NODE_SYSNAME_OFFSET: usize = std::mem::offset_of!(ErlNode, sysname);

/// `node_tab_delete_delay` in milliseconds, negative for "never".
static NODE_TAB_DELETE_DELAY_MS: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(60 * 1000);

/// Set the delay from `erts_init_node_tables` (`dd_sec`), in milliseconds.
pub fn set_node_tab_delete_delay(milliseconds: i64) {
    NODE_TAB_DELETE_DELAY_MS.store(milliseconds, Ordering::Release);
}

/// The current `node_tab_delete_delay`.
pub fn node_tab_delete_delay() -> i64 {
    NODE_TAB_DELETE_DELAY_MS.load(Ordering::Acquire)
}

/// `erts_this_node`: the entry of the local node, holding one reference. Set by
/// `erts_init_node_tables` and replaced only by [`set_this_node`].
static ERTS_THIS_NODE: AtomicPtr<ErlNode> = AtomicPtr::new(std::ptr::null_mut());
/// `DistEntry *erts_this_dist_entry`, retaining the additional current-node reference.
static ERTS_THIS_DIST_ENTRY: AtomicPtr<DistEntryHead> = AtomicPtr::new(std::ptr::null_mut());

/// `erts_node_table` and `erts_node_table_rwmtx`, built by [`erts_init_node_table`].
static ERTS_NODE_TABLE: InitOnceStatic<RwMtxData<Hash>> = InitOnceStatic::new();

/// `erts_node_table` under `erts_node_table_rwmtx`, a frequent-read, long-lived rwmtx
/// (erl_node_tables.c erts_init_node_tables: `ERTS_RWMTX_TYPE_FREQUENT_READ`).
fn node_table() -> &'static RwMtxData<Hash> {
    ERTS_NODE_TABLE.get()
}

/// The node part of `erts_init_node_tables`: the table and `erts_this_node` for
/// `nonode@nohost` with creation 0, referenced once by `erts_this_node`. Runs after the dist
/// table exists, as `node_table_alloc` finds or inserts the dist entry.
// Port of erl_node_tables.c (erts_init_node_tables), OTP-29.1.1.
pub fn erts_init_node_table() {
    let mut table = Hash::init(ErtsAlcType::NODE_TABLE, "node_table", 11);
    let np = table.put(&NodeTableFunctions, &(atoms::NONAME, 0));
    // +1 for erts_this_node (`erts_init_node_entry(erts_this_node, 1)`).
    let entry = crate::raw::node_entry(np);
    entry.refc.store(1, Ordering::Release);
    let dist_entry = entry.dist_entry();
    crate::raw::ref_dist_entry(dist_entry);
    ERTS_THIS_DIST_ENTRY.store(dist_entry.as_ptr(), Ordering::Release);
    ERTS_THIS_NODE.store(np, Ordering::Release);
    ERTS_NODE_TABLE.init(RwMtxData::new(table));
}

/// `erts_node_table_info(to, to_arg)`: `hash_info` of `erts_node_table`, under the read lock
/// unless crash dumping.
// Port of erts/emulator/beam/erl_node_tables.c (erts_node_table_info), OTP-29.1.1.
pub fn erts_node_table_info(to: &mut impl std::io::Write) {
    let lock = !arinsal_thr_progress::erl_init::erts_is_crash_dumping();
    with_node_table(lock, |table| table.hash_info(to));
}

/// `if (lock) erts_rwmtx_rlock(&erts_node_table_rwmtx)`: `f` on the table, under the read lock
/// only when `lock` (erts passes `!ERTS_IS_CRASH_DUMPING`).
fn with_node_table<R>(lock: bool, f: impl FnOnce(&Hash) -> R) -> R {
    if lock {
        f(&read_table())
    } else {
        f(crate::raw::node_table::node_table_crash_dumping(
            node_table(),
        ))
    }
}

fn read_table() -> RwMtxReadGuard<'static, Hash> {
    node_table().read()
}

fn write_table() -> RwMtxWriteGuard<'static, Hash> {
    node_table().write()
}

/// Reference count of the existing entry for `(sysname, creation)`, without taking a node
/// reference. `setnode/2` may reuse a creation whose entry is pending deletion.
// Port of erts/emulator/beam/erl_node_tables.c (erts_find_node) and erl_node_tables.h
// (erts_node_refc), OTP-29.1.1.
pub fn find_node_refc(sysname: Atom, creation: u32) -> Option<isize> {
    read_table()
        .get(&NodeTableFunctions, &(sysname, creation))
        .map(ErlNode::refc)
}

/// One counted reference on a node table entry (`ErlNode *` plus one `erts_ref_node_entry`).
/// Cloning takes another reference, dropping one is `erts_deref_node_entry`.
/// `#[repr(transparent)]`: an `ExternalThing`'s `node` field may hold one in place.
#[repr(transparent)]
#[derive(Debug, PartialEq, Eq)]
pub struct Node(NonNull<ErlNode>);

impl Node {
    /// `erts_find_or_insert_node(sysname, creation, book)`: the entry for this node, with one
    /// reference taken for the caller.
    // Port of erl_node_tables.c (erts_find_or_insert_node), OTP-29.1.1.
    pub fn new(sysname: Atom, creation: u32) -> Self {
        let tmpl = (sysname, creation);
        {
            let table = read_table();
            if let Some(res) = table.get(&NodeTableFunctions, &tmpl) {
                if res.ref_entry(1) < 2 {
                    // Pending delete: the scheduled `try_delete_node` releases one count.
                    res.ref_entry(1);
                }
                return Self(NonNull::from(res));
            }
        }
        let mut table = write_table();
        let res = crate::raw::node_entry(table.put(&NodeTableFunctions, &tmpl));
        if res.ref_entry(0) < 2 {
            // New (refc was -1) or pending delete.
            res.ref_entry(1);
        }
        Self(NonNull::from(res))
    }

    /// The entry.
    pub fn entry(&self) -> &ErlNode {
        crate::raw::node_entry(self.0.as_ptr())
    }

    /// `np->sysname`.
    pub fn sysname(&self) -> Atom {
        self.entry().sysname()
    }

    /// `np->creation`.
    pub fn creation(&self) -> u32 {
        self.entry().creation
    }

    /// The `ErlNode *` an `ExternalThing` stores in its `node` field; the thing takes over this
    /// reference.
    pub(crate) fn into_raw(self) -> NonNull<ErlNode> {
        let np = self.0;
        std::mem::forget(self);
        np
    }

    /// Take over the reference an `ExternalThing`'s `node` (`ErlNode *`) holds; dropping it is
    /// `erts_deref_node_entry(np, ..)`.
    ///
    /// Contract: `np` is `etp->node` of an external thing whose off-heap list entry owns its
    /// reference, and that list entry gives the reference up.
    // Port of erts/emulator/beam/erl_message.c (erts_cleanup_offheap:
    // `erts_deref_node_entry(u.ext->node, ..)`), OTP-29.1.1.
    pub(crate) fn from_raw(np: &ErlNode) -> Self {
        Self(NonNull::from(np))
    }

    /// `erts_ref_node_entry(np, 2, ...)` for a copy of a live external thing: a new reference
    /// on the entry `np` (`etp->node`) the source thing already references.
    // Port of erts/emulator/beam/copy.c (copy_struct_x, `erts_ref_node_entry(etp->node, 2, ..)`),
    // OTP-29.1.1.
    pub(crate) fn ref_raw(np: &ErlNode) -> Self {
        np.ref_entry(2);
        Self(NonNull::from(np))
    }

    /// `erts_node_refc`.
    pub fn refc(&self) -> isize {
        self.entry().refc()
    }
}

impl Clone for Node {
    fn clone(&self) -> Self {
        self.entry().ref_entry(2);
        Self(self.0)
    }
}

impl Drop for Node {
    // Port of erl_node_tables.h (erts_deref_node_entry), OTP-29.1.1.
    fn drop(&mut self) {
        if self.entry().refc.fetch_sub(1, Ordering::AcqRel) - 1 == 0
            && self.0.as_ptr() != ERTS_THIS_NODE.load(Ordering::Acquire)
        {
            schedule_delete_node(self.0.as_ptr());
        }
    }
}

/// `erts_schedule_delete_node`.
///
// Port of erl_node_tables.c (erts_schedule_delete_node), OTP-29.1.1.
fn schedule_delete_node(enp: *mut ErlNode) {
    let delay = node_tab_delete_delay();
    // `(void *) enp`: the callback argument.
    let venp = enp as usize;
    if delay == 0 {
        try_delete_node(venp);
    } else if delay > 0 {
        crate::raw::start_timer_callback(delay as u64, try_delete_node, venp);
    }
}

/// `(enp->sysname, enp->creation)` of a node entry a delayed-delete timer holds.
// Port of erts/emulator/beam/erl_node_tables.c (insert_delayed_delete_node: `insert_node` by
// the entry's address), OTP-29.1.1.
pub fn node_entry_identity(enp: usize) -> (Atom, u32) {
    let np = crate::raw::node_entry(enp as *const ErlNode);
    (np.sysname(), np.creation)
}

/// `try_delete_node`: the callback of the delayed-delete timer `erts_schedule_delete_node`
/// starts, which `erts_debug_callback_timer_foreach` looks the timers up by.
// Port of erl_node_tables.c (try_delete_node), OTP-29.1.1.
pub fn try_delete_node(venp: usize) {
    // `ErlNode *enp = (ErlNode *) venp`.
    let enp = venp as *mut ErlNode;
    let refc = {
        let mut table = write_table();
        // Another thread may have looked the node up after refc became zero; it then took two
        // counts, one of which is this thread's to release.
        let entry = crate::raw::node_entry(enp);
        let refc = entry.refc.fetch_sub(1, Ordering::AcqRel) - 1;
        if refc == -1 {
            table.erase(&NodeTableFunctions, enp);
        }
        refc
    };
    if refc == 0 {
        schedule_delete_node(enp);
    }
}

/// The address of `erts_this_node`, which generated code loads to reach the local node entry.
/// Initialises the node tables first, so the word is never null once code can read it.
pub fn erts_this_node_addr() -> usize {
    std::ptr::from_ref(&ERTS_THIS_NODE) as usize
}

/// `erts_this_node`.
fn this_node_entry() -> &'static ErlNode {
    crate::raw::node_entry(ERTS_THIS_NODE.load(Ordering::Acquire))
}

/// `erts_this_node->sysname` and `erts_this_node->creation`.
pub fn this_node() -> (Atom, u32) {
    let np = this_node_entry();
    (np.sysname(), np.creation)
}

/// `erts_this_dist_entry`: the `dist_entry` of `erts_this_node`.
pub fn erts_this_dist_entry() -> *mut DistEntryHead {
    ERTS_THIS_DIST_ENTRY.load(Ordering::Acquire)
}

/// `erts_set_this_node`: the local node becomes the entry for `(sysname, creation)`. The only
/// writer of `erts_this_node`; callers hold the thread-progress block, so no thread is reading
/// the old entry when its reference is released.
// Port of erl_node_tables.c (erts_set_this_node), OTP-29.1.1.
pub fn set_this_node(sysname: Atom, creation: u32) {
    let old = ERTS_THIS_NODE.load(Ordering::Acquire);
    // `erts_refc_dectest(&erts_this_node->refc, 0) == 0` → `try_delete_node`.
    if crate::raw::node_entry(old)
        .refc
        .fetch_sub(1, Ordering::AcqRel)
        - 1
        == 0
    {
        try_delete_node(old as usize);
    }
    // `erts_deref_dist_entry(erts_this_dist_entry); erts_this_dist_entry = NULL`.
    let old_dist_entry = ERTS_THIS_DIST_ENTRY.swap(std::ptr::null_mut(), Ordering::AcqRel);
    crate::raw::deref_dist_entry(
        NonNull::new(old_dist_entry).expect("erts_this_dist_entry is set after init"),
    );
    ERTS_THIS_NODE.store(std::ptr::null_mut(), Ordering::Release);
    let np = Node::new(sysname, creation);
    let dist_entry = np.entry().dist_entry();
    crate::raw::ref_dist_entry(dist_entry);
    ERTS_THIS_DIST_ENTRY.store(dist_entry.as_ptr(), Ordering::Release);
    ERTS_THIS_NODE.store(np.into_raw().as_ptr(), Ordering::Release);
}

/// `(sysname, creation)` of every entry of `erts_node_table` (`hash_foreach`), read under its
/// lock unless crash dumping, as erl_node_tables.c erts_print_node_info reads it.
// Port of erts/emulator/beam/erl_node_tables.c (erts_print_node_info), OTP-29.1.1.
pub fn node_table_entries() -> Vec<(Atom, u32)> {
    let lock = !arinsal_thr_progress::erl_init::erts_is_crash_dumping();
    with_node_table(lock, |table| {
        let mut entries = Vec::new();
        table.foreach::<ErlNode>(|enp| entries.push((enp.sysname(), enp.creation)));
        entries
    })
}

/// `(sysname, creation, dist_entry)` of every entry of `erts_node_table`: the fields
/// `init_referred_node` and `insert_erl_node` read, under the table lock.
// Port of erts/emulator/beam/erl_node_tables.c (init_referred_node, insert_erl_node),
// OTP-29.1.1.
pub fn node_table_dist_entries() -> Vec<(Atom, u32, NonNull<DistEntryHead>)> {
    let lock = !arinsal_thr_progress::erl_init::erts_is_crash_dumping();
    with_node_table(lock, |table| {
        let mut entries = Vec::new();
        table.foreach::<ErlNode>(|enp| {
            entries.push((enp.sysname(), enp.creation, enp.dist_entry()))
        });
        entries
    })
}

/// `erts_node_table_size`-style count of entries (`node_entries`).
pub fn node_table_len() -> usize {
    let table = read_table();
    let mut n = 0;
    table.foreach::<ErlNode>(|_| n += 1);
    n
}
