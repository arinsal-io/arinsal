//! Port of erts/emulator/beam/register.c and register.h, OTP-29.1.1.

use super::{ErtsProcess, Port, RegId};
use crate::drv::ports::raw::PortLockGuard;
use arinsal_alloc::ethread::{
    ErtsRwMtx, ErtsRwMtxStatic, EthrRwMutexLived, EthrRwMutexOptions, EthrRwMutexReadGuard,
    EthrRwMutexType, EthrRwMutexWriteGuard,
};
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::{Atom, Hash, HashBucket, HashEntry, HashFunctions, HashValue, Term};
use arinsal_thr_progress::InitOnceStatic;
use arinsal_thr_progress::erts_cache_aligned;
use std::cell::UnsafeCell;
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::Ordering;

// register.c: process_reg and regtab_rwmtx have independent static addresses.
erts_cache_aligned! {
    static PROCESS_REG: InitOnceStatic<RegisterHash> = InitOnceStatic::new();
}
erts_cache_aligned! {
    static REGTAB_RWMTX: ErtsRwMtxStatic = ErtsRwMtxStatic::new();
}

struct RegisterHash(UnsafeCell<Hash<RegHashFunctions>>);

// SAFETY: all registry access holds REGTAB_RWMTX.
unsafe impl Sync for RegisterHash {}

/// Initializes the registry's frequent-read lock and chained hash during `erl_init`.
// Port of erts/emulator/beam/register.c (init_register_table), OTP-29.1.1.
pub(crate) fn init_register_table() {
    REGTAB_RWMTX.init(EthrRwMutexOptions {
        kind: EthrRwMutexType::FrequentRead,
        lived: EthrRwMutexLived::Long,
        ..Default::default()
    });
    PROCESS_REG.init(RegisterHash(UnsafeCell::new(Hash::init(
        ErtsAlcType::REG_TABLE,
        "process_reg",
        10,
        RegHashFunctions,
    ))));
}

fn regtab_rwmtx() -> Pin<&'static ErtsRwMtx> {
    REGTAB_RWMTX.get()
}

fn process_reg() -> *mut Hash<RegHashFunctions> {
    PROCESS_REG.get().0.get()
}

/// `register_info(to, to_arg)`: `hash_info` of `process_reg`, under the read lock unless
/// crash dumping.
// Port of erts/emulator/beam/register.c (register_info), OTP-29.1.1.
pub(crate) fn register_info(to: &mut impl std::io::Write) {
    let lock = !crate::erl_crash_dump::erts_is_crash_dumping();
    let _guard = lock.then(|| regtab_rwmtx().read());
    // SAFETY: the read lock excludes writers; without it this is the crash-dumping thread and
    // every other thread is suspended, so the hash is not changed while it is printed.
    unsafe { &*process_reg() }.hash_info(to);
}

pub(super) struct RegReadLock(EthrRwMutexReadGuard<'static>);
pub(super) struct RegWriteLock(EthrRwMutexWriteGuard<'static>);

/// The process registered as `name`, with `need_locks` taken on it in process lock order
/// together with `c_p_locks` (`0` or MAIN) on `c_p`, which are released and retaken when the
/// registry lock or a target lock is contended. `None` when no process has the name, or it is
/// exiting and `flags` lacks `ERTS_P2P_FLG_ALLOW_OTHER_X`. With `ERTS_P2P_FLG_INC_REFC` the
/// caller owns one reference ([`crate::ProcPtr::adopt_pid2proc_refc`]); without it and without
/// locks the pointer is valid until this managed thread passes a thread progress point (an
/// exiting process is unregistered before the process table releases it through thread
/// progress).
// Port of erts/emulator/beam/register.c (erts_whereis_process, erts_whereis_name: the
// process arm), OTP-29.1.1.
pub(crate) fn erts_whereis_process(
    c_p: Option<crate::ProcPtr>,
    c_p_locks: crate::ErtsProcLocks,
    name: Atom,
    need_locks: crate::ErtsProcLocks,
    flags: u32,
) -> Option<crate::ProcPtr> {
    use crate::erl_process::process_lock::{
        ERTS_P2P_FLG_ALLOW_OTHER_X, ERTS_P2P_FLG_INC_REFC, ERTS_PROC_LOCK_MAIN, erts_proc_safelock,
    };
    let c_p_locks = if c_p.is_some() { c_p_locks } else { 0 };
    debug_assert_eq!(c_p_locks & !ERTS_PROC_LOCK_MAIN, 0);
    let mut current_c_p_locks = c_p_locks != 0;
    let table = reg_safe_read_lock(
        c_p.as_ref().map(crate::ProcPtr::process),
        &mut current_c_p_locks,
    );
    let proc = table
        .get(name)
        .and_then(|rp| crate::ProcPtr::from_ptr(rp.p))
        .and_then(|rp| {
            if need_locks != 0 {
                let have = if current_c_p_locks { c_p_locks } else { 0 };
                erts_proc_safelock(c_p, have, c_p_locks, rp, 0, need_locks);
                current_c_p_locks = c_p_locks != 0;
            }
            if flags & ERTS_P2P_FLG_ALLOW_OTHER_X != 0
                || !rp
                    .proc_state()
                    .read_acqb()
                    .intersects(crate::psflg::EXITING)
            {
                Some(rp)
            } else {
                if need_locks != 0 {
                    rp.erts_proc_unlock(need_locks);
                }
                None
            }
        });
    if let Some(proc) = proc.filter(|_| flags & ERTS_P2P_FLG_INC_REFC != 0) {
        proc.inc_refc().into_raw();
    }
    if let Some(c_p) = c_p.filter(|_| c_p_locks != 0 && !current_c_p_locks) {
        c_p.erts_proc_lock_main();
    }
    drop(table);
    proc
}

impl RegReadLock {
    fn hash(&self) -> &Hash<RegHashFunctions> {
        let Self(_held) = self;
        // SAFETY: a writer cannot access process_reg while this read guard is live.
        unsafe { &*process_reg() }
    }

    pub(super) fn get(&self, name: Atom) -> Option<&RegProc> {
        self.hash().get(&RegTemplate::key(name))
    }

    pub(super) fn count(&self) -> usize {
        self.hash().num_objects()
    }

    pub(super) fn foreach(&self, visit: impl FnMut(&RegProc)) {
        self.hash().foreach(visit);
    }
}

impl RegWriteLock {
    fn hash(&self) -> &Hash<RegHashFunctions> {
        let Self(_held) = self;
        // SAFETY: this guard excludes all other access to process_reg.
        unsafe { &*process_reg() }
    }

    fn hash_mut(&mut self) -> &mut Hash<RegHashFunctions> {
        let Self(_held) = self;
        // SAFETY: this guard excludes all other access to process_reg.
        unsafe { &mut *process_reg() }
    }

    pub(super) fn get(&self, name: Atom) -> Option<&RegProc> {
        self.hash().get(&RegTemplate::key(name))
    }

    pub(super) fn put(&mut self, template: &RegTemplate) -> &RegProc {
        let entry = self.hash_mut().put(template);
        // SAFETY: hash_put linked this entry and the write lock prevents its deletion.
        unsafe { &*entry }
    }

    pub(super) fn erase(&mut self, name: Atom) {
        let entry = self.get(name).expect("registered entry");
        let obj = ptr::from_ref(entry).cast_mut();
        self.hash_mut().erase(obj);
    }

    // Port of register.c (erts_unregister_name, port arm), OTP-29.1.1.
    pub(super) fn unregister_port(
        mut self,
        name: Atom,
        caller: Option<&ErtsProcess>,
        held_main: &mut bool,
        caller_port: Option<Port>,
        pending: Option<(Port, PortLockGuard<'_>)>,
    ) -> Result<(), Term> {
        let port_ptr = self.get(name).expect("registered port").pt;
        // SAFETY: the registry lock prevents deletion until the port lock is acquired.
        // The port lock then keeps the separate port allocation live through hash_erase.
        let port = &unsafe { Port::from_ptr(NonNull::new_unchecked(port_ptr.cast_mut())) };
        let lock = match pending {
            Some((locked, guard)) if locked == *port => Some(guard),
            other => {
                drop(other);
                if caller_port.is_some_and(|locked| locked == *port) {
                    None
                } else if let Some(guard) = port.lock().try_lock() {
                    Some(guard)
                } else {
                    if let Some(caller) = caller.filter(|_| *held_main) {
                        caller.erts_proc_unlock_main();
                        *held_main = false;
                    }
                    return Err(port.id());
                }
            }
        };
        port.reg().store(ptr::null_mut(), Ordering::Relaxed);
        if crate::trace::is_port_handle_traced_fl(port, crate::trace::PORTS) {
            if let Some(caller) = caller.filter(|_| *held_main) {
                caller.erts_proc_unlock_main();
                *held_main = false;
            }
            crate::trace::emit_port_event_scoped(
                port,
                crate::trace::PORTS,
                arinsal_term::atoms::UNREGISTER,
                &[Term::atom(name)],
            );
        }
        self.erase(name);
        drop(self);
        drop(lock);
        Ok(())
    }
}

// Port of erts/emulator/beam/register.c (reg_safe_read_lock), OTP-29.1.1.
pub(super) fn reg_safe_read_lock(
    caller: Option<&ErtsProcess>,
    held_main: &mut bool,
) -> RegReadLock {
    let lock = regtab_rwmtx();
    if let Some(caller) = caller.filter(|_| *held_main) {
        if let Some(guard) = lock.try_read() {
            return RegReadLock(guard);
        }
        caller.erts_proc_unlock_main();
        *held_main = false;
    }
    RegReadLock(lock.read())
}

// Port of erts/emulator/beam/register.c (reg_safe_write_lock), OTP-29.1.1.
pub(super) fn reg_safe_write_lock(
    caller: Option<&ErtsProcess>,
    held_main: &mut bool,
) -> RegWriteLock {
    let lock = regtab_rwmtx();
    if let Some(caller) = caller.filter(|_| *held_main) {
        if let Some(guard) = lock.try_write() {
            return RegWriteLock(guard);
        }
        caller.erts_proc_unlock_main();
        *held_main = false;
    }
    RegWriteLock(lock.write())
}

/// An allocated hash entry pointed to by the registered process or port.
// Port of erts/emulator/beam/register.h (RegProc), OTP-29.1.1.
#[repr(C)]
pub(crate) struct RegProc {
    bucket: HashBucket,
    p: *mut ErtsProcess,
    pt: *const crate::drv::PortStruct,
    name: Term,
}

impl HashEntry for RegProc {}

pub(super) struct RegTemplate {
    pub(super) name: Atom,
    pub(super) p: *mut ErtsProcess,
    pub(super) pt: *const crate::drv::PortStruct,
}

impl RegTemplate {
    fn key(name: Atom) -> Self {
        Self {
            name,
            p: ptr::null_mut(),
            pt: ptr::null(),
        }
    }
}

impl RegProc {
    pub(super) fn process(&self) -> Option<&ErtsProcess> {
        // SAFETY: a registered entry cannot outlive its process, which unregisters under
        // the registry lock before it is deleted from the process table.
        unsafe { self.p.as_ref() }
    }

    pub(super) fn port(&self) -> Option<Port> {
        // SAFETY: a registered entry cannot outlive its port, which unregisters under the
        // registry lock before it is deleted from the port table.
        NonNull::new(self.pt.cast_mut()).map(|pt| unsafe { Port::from_ptr(pt) })
    }

    pub(super) fn id(&self) -> RegId {
        match self.process() {
            Some(p) => RegId::Proc(p.pid()),
            None => RegId::Port(self.port().expect("registered port").id()),
        }
    }

    pub(super) fn name(&self) -> Atom {
        self.name.as_atom().expect("registered atom")
    }
}

/// Read `common.u.alive.reg->name` with the endpoint's lock held.
pub(crate) unsafe fn registered_atom(reg: *const RegProc) -> Option<Atom> {
    // SAFETY: only unregister clears and frees a published entry and it needs the endpoint lock.
    unsafe { reg.as_ref() }.map(RegProc::name)
}

/// Read `common.u.alive.reg->name` as the raw word, without requiring an atom.
///
/// `handle_reap_ports` reads it with the port lock held but before it rechecks the port state,
/// so a port that was killed after the slot was read has `u.release` in place of `u.alive`:
/// `reg` is then the later-op's `func` and the word read is whatever lies at that offset.
/// erts compares the word with `am_heart_port` and goes on to the state recheck; it never
/// assumes an atom here (erl_process.c handle_reap_ports).
// Port of erts/emulator/beam/erl_process.c (handle_reap_ports, `reg->name == am_heart_port`),
// OTP-29.1.1.
pub(crate) unsafe fn registered_name_word(reg: *const RegProc) -> Option<Term> {
    // SAFETY: `reg` is null, a registry entry, or the code address of the release op's `func`,
    // which is mapped for the life of the node; `name` is a plain word.
    (!reg.is_null()).then(|| unsafe { (&raw const (*reg).name).read() })
}

struct RegHashFunctions;

impl HashFunctions for RegHashFunctions {
    type Entry = RegProc;
    type Template<'a> = RegTemplate;

    fn hash(&self, template: &RegTemplate) -> HashValue {
        template.name.0.into()
    }

    fn cmp(&self, template: &RegTemplate, entry: &RegProc) -> bool {
        Term::atom(template.name) == entry.name
    }

    // Port of erts/emulator/beam/register.c (reg_alloc), OTP-29.1.1.
    fn alloc(&self, template: &RegTemplate) -> *mut RegProc {
        let size = size_of::<RegProc>();
        let entry = erts_alloc_fnf(ErtsAlcType::REG_PROC, size)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::REG_PROC, size))
            .cast::<RegProc>()
            .as_ptr();
        // SAFETY: the allocation is aligned and private until hash_put publishes it.
        unsafe {
            entry.write(RegProc {
                bucket: HashBucket::new(),
                p: template.p,
                pt: template.pt,
                name: Term::atom(template.name),
            })
        };
        entry
    }

    // Port of erts/emulator/beam/register.c (reg_free), OTP-29.1.1.
    fn free(&self, obj: *mut RegProc) {
        erts_free(
            ErtsAlcType::REG_PROC,
            NonNull::new(obj.cast::<u8>()).expect("registered entry"),
        );
    }
}
