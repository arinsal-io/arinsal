//! Process and port name registry.
//!
//! Port of erts/emulator/beam/register.c and the chained hash it uses
//! (erts/emulator/beam/hash.c, hash.h), OTP-29.1.1. One table, keyed by atom
//! index (`REG_HASH` = `atom_val`), guarded by `regtab_rwmtx`
//! (`ERTS_RWMTX_TYPE_FREQUENT_READ`). `whereis`, `register`, `unregister`,
//! `registered` and send-to-name are one lookup.

use arinsal_sched::Pid;
use arinsal_term::{Atom, Term, global_atoms};
use std::cell::Cell;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

mod raw;
use raw::RegProcOwner;
pub(crate) use raw::{RegReadGuard, RegWriteGuard, RegisterTable};

/// `p->common.u.alive.reg == NULL`. Atom indices stay below the table limit.
pub(crate) const NO_REG_ATOM: u32 = u32::MAX;

/// Initial `hash_init` size (`PREG_HASH_SIZE`).
const PREG_HASH_SIZE: u32 = 10;
/// `ERTS_SIZEOF_TERM * 8` on a 64-bit build (`MAX_SHIFT`).
const MAX_SHIFT: u32 = 64;
/// 2^64 / golden ratio, from hash.h `hash_get_slot`.
const FIB64: u64 = 11_400_714_819_323_198_485;

/// What a name resolves to. A `RegProc` has exactly one of `p` and `pt`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RegId {
    Proc(Pid),
    Port(Term),
}

pub(crate) struct RegProc {
    next: Cell<Option<u32>>,
    /// `HashBucket.hvalue`. For this table it is `atom_val(name)`.
    hvalue: u64,
    pub(crate) name: Atom,
    pub(crate) kind: Kind,
}

pub(crate) enum Kind {
    Proc(crate::ProcPtr<crate::Process>),
    Port { id: Term, word: Arc<AtomicU32> },
}

/// `struct hash process_reg` specialized to `RegProc`.
pub(crate) struct ProcessReg {
    shift: u32,
    max_shift: u32,
    shrink_threshold: i32,
    grow_threshold: i32,
    nobjs: i32,
    buckets: Vec<Option<u32>>,
    entries: Vec<Option<RegProcOwner>>,
    free: Vec<u32>,
}

impl RegisterTable {
    /// `erts_whereis_name_to_id`: one fetch, no liveness sweep.
    pub(crate) fn whereis(&self, name: Atom) -> Option<RegId> {
        self.read().fetch(name)
    }

    pub(crate) fn whereis_proc(&self, name: Atom) -> Option<Pid> {
        match self.whereis(name) {
            Some(RegId::Proc(pid)) => Some(pid),
            _ => None,
        }
    }

    /// Resolve a name that is already interned. A missing atom is not registered.
    pub(crate) fn whereis_proc_str(&self, name: &str) -> Option<Pid> {
        self.whereis_proc(global_atoms().get(name)?)
    }
}

impl ProcessReg {
    // Port of erts/emulator/beam/hash.c:121 (hash_init), OTP-29.1.1.
    fn new() -> Self {
        let mut pow = 1u32;
        while (1u32 << pow) < PREG_HASH_SIZE {
            pow += 1;
        }
        let shift = MAX_SHIFT - pow;
        let mut table = Self {
            shift,
            max_shift: shift,
            shrink_threshold: -1,
            grow_threshold: 0,
            nobjs: 0,
            buckets: Vec::new(),
            entries: Vec::new(),
            free: Vec::new(),
        };
        table.buckets = vec![None; table.slots()];
        table.set_thresholds();
        table
    }

    fn slots(&self) -> usize {
        1usize << (MAX_SHIFT - self.shift)
    }

    // Port of erts/emulator/beam/hash.c:108 (set_thresholds), OTP-29.1.1.
    fn set_thresholds(&mut self) {
        let slots = self.slots() as i32;
        self.grow_threshold = (8 * slots) / 5;
        if self.shift < self.max_shift {
            self.shrink_threshold = slots / 5;
        } else {
            self.shrink_threshold = -1;
        }
    }

    // Port of erts/emulator/beam/hash.h:108 (hash_get_slot), OTP-29.1.1.
    fn slot(&self, mut hv: u64) -> usize {
        hv ^= hv >> self.shift;
        ((FIB64.wrapping_mul(hv)) >> self.shift) as usize
    }

    // Port of erts/emulator/beam/hash.h:133 (hash_fetch) / hash.c:227 (hash_get).
    pub(crate) fn fetch(&self, name: Atom) -> Option<RegId> {
        Some(self.find(name)?.kind.id())
    }

    pub(crate) fn find(&self, name: Atom) -> Option<&RegProc> {
        let index = self.fetch_index(name)?;
        Some(self.entry(index))
    }

    fn entry(&self, index: u32) -> &RegProc {
        self.entries[index as usize]
            .as_deref()
            .expect("linked entry")
    }

    pub(crate) fn contains(&self, name: Atom) -> bool {
        self.fetch_index(name).is_some()
    }

    fn fetch_index(&self, name: Atom) -> Option<u32> {
        let hval = u64::from(name.0);
        let mut link = self.buckets[self.slot(hval)];
        while let Some(index) = link {
            let entry = self.entry(index);
            if entry.hvalue == hval && entry.name == name {
                return Some(index);
            }
            link = entry.next.get();
        }
        None
    }

    /// `hash_put`. False when `name` is already in the table (the old object is kept).
    // Port of erts/emulator/beam/hash.c:235 (hash_put), OTP-29.1.1.
    pub(crate) fn insert_proc(
        &mut self,
        name: Atom,
        process: &crate::erl_process::Process<crate::Process>,
    ) -> Option<NonNull<RegProc>> {
        self.insert(name, Kind::Proc(crate::ProcPtr::of(process)))
    }

    pub(crate) fn insert_port(&mut self, name: Atom, id: Term, word: Arc<AtomicU32>) -> bool {
        self.insert(name, Kind::Port { id, word }).is_some()
    }

    fn insert(&mut self, name: Atom, kind: Kind) -> Option<NonNull<RegProc>> {
        let hval = u64::from(name.0);
        if self.fetch_index(name).is_some() {
            return None;
        }
        let index = if let Some(index) = self.free.pop() {
            index
        } else {
            let index = u32::try_from(self.entries.len()).expect("register table index");
            self.entries.push(None);
            index
        };
        let bucket = self.slot(hval);
        let entry = RegProcOwner::new(RegProc {
            next: Cell::new(self.buckets[bucket]),
            hvalue: hval,
            name,
            kind,
        });
        let registered = entry.pointer();
        self.entries[index as usize] = Some(entry);
        self.buckets[bucket] = Some(index);
        self.nobjs += 1;
        if self.nobjs > self.grow_threshold {
            self.rehash(true);
        }
        Some(registered)
    }

    /// `hash_erase`. Clears the port's `reg` word before the object is dropped.
    // Port of erts/emulator/beam/hash.c:262 (hash_erase), OTP-29.1.1.
    pub(crate) fn erase(&mut self, name: Atom) -> bool {
        let hval = u64::from(name.0);
        let bucket = self.slot(hval);
        let mut prev: Option<u32> = None;
        let mut link = self.buckets[bucket];
        while let Some(index) = link {
            let entry = self.entry(index);
            if entry.hvalue == hval && entry.name == name {
                let next = entry.next.get();
                if let Some(prev) = prev {
                    self.entry(prev).next.set(next);
                } else {
                    self.buckets[bucket] = next;
                }
                let entry = self.entries[index as usize].take().expect("linked entry");
                if let Kind::Port { word, .. } = &entry.kind {
                    word.store(NO_REG_ATOM, Ordering::Release);
                }
                drop(entry);
                self.free.push(index);
                self.nobjs -= 1;
                if self.nobjs < self.shrink_threshold {
                    self.rehash(false);
                }
                return true;
            }
            prev = Some(index);
            link = entry.next.get();
        }
        false
    }

    /// `registered/0`. Each name is consed onto the front, so the list is the
    /// reverse of the bucket walk.
    // Port of erts/emulator/beam/register.c:567 (registered_foreach), OTP-29.1.1.
    #[cfg(test)]
    pub(crate) fn registered_atoms(&self) -> Vec<Atom> {
        let mut names = Vec::with_capacity(self.registered_count());
        self.for_each_registered_atom(|name| names.push(name));
        names.reverse();
        names
    }

    pub(crate) fn registered_count(&self) -> usize {
        self.nobjs.max(0) as usize
    }

    pub(crate) fn for_each_registered_atom(&self, mut visit: impl FnMut(Atom)) {
        for head in &self.buckets {
            let mut link = *head;
            while let Some(index) = link {
                let entry = self.entry(index);
                visit(entry.name);
                link = entry.next.get();
            }
        }
    }

    // Port of erts/emulator/beam/hash.c:187 (rehash), OTP-29.1.1.
    fn rehash(&mut self, grow: bool) {
        if grow {
            self.shift -= 1;
        } else if self.shift == self.max_shift {
            return;
        } else {
            self.shift += 1;
        }
        let n = self.slots();
        let old = std::mem::take(&mut self.buckets);
        self.buckets = vec![None; n];
        for head in old.into_iter().flatten() {
            let mut link = Some(head);
            while let Some(index) = link {
                let entry = self.entry(index);
                let next = entry.next.get();
                let bucket = self.slot(entry.hvalue);
                entry.next.set(self.buckets[bucket]);
                self.buckets[bucket] = Some(index);
                link = next;
            }
        }
        self.set_thresholds();
    }
}

impl Kind {
    fn id(&self) -> RegId {
        match self {
            Kind::Proc(process) => RegId::Proc(process.pid()),
            Kind::Port { id, .. } => RegId::Port(*id),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn hash_put_get_erase_grow_and_shrink() {
        arinsal_difftest::start_test_allocators();
        let mut table = ProcessReg::new();
        let mut names = Vec::new();
        for index in 0..40 {
            let atom = global_atoms()
                .intern(&format!("reg_hash_{index}"))
                .expect("atom");
            let id = Term::port(index + 1).unwrap();
            assert!(table.insert_port(atom, id, Arc::new(AtomicU32::new(atom.0))));
            let duplicate = Term::port(index + 100).unwrap();
            assert!(!table.insert_port(atom, duplicate, Arc::new(AtomicU32::new(atom.0))));
            names.push(atom);
        }
        for (index, atom) in names.iter().copied().enumerate() {
            assert_eq!(
                table.fetch(atom),
                Some(RegId::Port(Term::port(index as u64 + 1).unwrap()))
            );
        }
        assert_eq!(table.registered_atoms().len(), names.len());
        for atom in names.iter().take(30) {
            assert!(table.erase(*atom));
            assert!(table.fetch(*atom).is_none());
        }
        assert_eq!(table.registered_atoms().len(), 10);
        for atom in names.iter().take(30) {
            let id = Term::port(7).unwrap();
            assert!(table.insert_port(*atom, id, Arc::new(AtomicU32::new(atom.0))));
            assert_eq!(table.fetch(*atom), Some(RegId::Port(id)));
        }
    }
}
