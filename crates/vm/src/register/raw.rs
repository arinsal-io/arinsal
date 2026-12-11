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
use std::cell::UnsafeCell;
use std::pin::Pin;
use std::ptr::{self, NonNull};
use std::sync::atomic::Ordering;

// register.c: process_reg and regtab_rwmtx have independent static addresses.
static PROCESS_REG: InitOnceStatic<RegisterHash> = InitOnceStatic::new();
static REGTAB_RWMTX: ErtsRwMtxStatic = ErtsRwMtxStatic::new();

struct RegisterHash(UnsafeCell<Hash>);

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
    ))));
}

fn regtab_rwmtx() -> Pin<&'static ErtsRwMtx> {
    REGTAB_RWMTX.get()
}

fn process_reg() -> *mut Hash {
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

/// Look up a live registered process for a caller needing no process locks or reference.
// Port of erts/emulator/beam/register.c (erts_whereis_process, erts_whereis_name), OTP-29.1.1.
pub(crate) fn erts_whereis_process<R>(
    name: Atom,
    use_process: impl FnOnce(&crate::ProcRef) -> R,
) -> Option<R> {
    let _delay = arinsal_thr_progress::erts_thr_progress_unmanaged_delay();
    let table = reg_safe_read_lock(None, &mut false);
    let entry = table.get(name)?;
    let process = entry.process()?;
    if process
        .proc_state()
        .read_acqb()
        .intersects(crate::psflg::EXITING)
    {
        return None;
    }
    let process = entry.p.cast_mut().cast();
    drop(table);
    // SAFETY: exit removes the registry entry before the process table releases its reference
    // through thread progress. The current thread has not passed that progress point.
    Some(unsafe { crate::ProcRef::with_borrowed(process, use_process) })
}

impl RegReadLock {
    fn hash(&self) -> &Hash {
        let Self(_held) = self;
        // SAFETY: a writer cannot access process_reg while this read guard is live.
        unsafe { &*process_reg() }
    }

    pub(super) fn get(&self, name: Atom) -> Option<&RegProc> {
        self.hash().get(&RegHashFunctions, &RegTemplate::key(name))
    }

    pub(super) fn count(&self) -> usize {
        self.hash().num_objects()
    }

    pub(super) fn foreach(&self, visit: impl FnMut(&RegProc)) {
        self.hash().foreach(visit);
    }
}

impl RegWriteLock {
    fn hash(&self) -> &Hash {
        let Self(_held) = self;
        // SAFETY: this guard excludes all other access to process_reg.
        unsafe { &*process_reg() }
    }

    fn hash_mut(&mut self) -> &mut Hash {
        let Self(_held) = self;
        // SAFETY: this guard excludes all other access to process_reg.
        unsafe { &mut *process_reg() }
    }

    pub(super) fn get(&self, name: Atom) -> Option<&RegProc> {
        self.hash().get(&RegHashFunctions, &RegTemplate::key(name))
    }

    pub(super) fn put(&mut self, template: &RegTemplate) -> &RegProc {
        let entry = self.hash_mut().put(&RegHashFunctions, template) as *const RegProc;
        // SAFETY: hash_put linked this entry and the write lock prevents its deletion.
        unsafe { &*entry }
    }

    pub(super) fn erase(&mut self, name: Atom) {
        let entry = self.get(name).expect("registered entry");
        let address = ptr::from_ref(entry) as usize;
        self.hash_mut().erase(&RegHashFunctions, address);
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
    p: *const ErtsProcess,
    pt: *const crate::drv::PortStruct,
    name: Term,
}

impl HashEntry for RegProc {}

pub(super) struct RegTemplate {
    pub(super) name: Atom,
    pub(super) p: *const ErtsProcess,
    pub(super) pt: *const crate::drv::PortStruct,
}

impl RegTemplate {
    fn key(name: Atom) -> Self {
        Self {
            name,
            p: ptr::null(),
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
    fn free(&self, address: usize) {
        erts_free(
            ErtsAlcType::REG_PROC,
            NonNull::new(address as *mut u8).expect("registered entry"),
        );
    }
}
