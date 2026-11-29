//! Frequent-read reader/writer lock.
//!
//! Port of `ethr_rwmutex` with `ETHR_RWMUTEX_TYPE_FREQUENT_READ`
//! (`erts/lib_src/common/ethr_mutex.c:2200` `rwmutex_freqread_rlock`,
//! `erts/emulator/beam/erl_threads.h:349`), OTP-29.1.1.
//!
//! Each scheduler has its own cache-line reader indicator (`tse->rgix`). A reader
//! increments only that line, then checks the writer flag. A writer sets the flag
//! and waits until every indicator is zero. Uncontended readers do not share a
//! counter cache line.

use std::cell::Cell;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard};

/// Reader indicator slots a lock allocates. erts sizes its array from the scheduler count, so
/// the used length is `reader_groups_array_size`; this bounds it at 64 groups.
const READER_SLOTS: usize = 64;
/// `reader_groups_array_size` (ethr_mutex.c:145, 168-170). Set once at late init, before any
/// lock is used; a writer scans this many indicators and readers index modulo it.
static READER_GROUPS_ARRAY_SIZE: AtomicUsize = AtomicUsize::new(READER_SLOTS);

/// Late init of the reader groups from the scheduler count, as `ethr_mutex_lib_late_init`
/// (ethr_mutex.c:151-170) sets `reader_groups_array_size`: `1` for at most one group, else one
/// more than the group count.
pub fn set_reader_groups(no_reader_groups: usize) {
    let size = if no_reader_groups <= 1 {
        1
    } else {
        no_reader_groups + 1
    };
    READER_GROUPS_ARRAY_SIZE.store(size.min(READER_SLOTS), Ordering::Release);
}

/// `reader_groups_array_size`: how many reader indicators a frequent-read lock keeps.
pub fn reader_group_slots() -> usize {
    reader_groups_array_size()
}

/// The reader group of the calling thread: its scheduler id, or a slot assigned to the thread
/// when it is not a scheduler.
pub fn current_reader_group() -> usize {
    reader_index()
}

fn reader_groups_array_size() -> usize {
    READER_GROUPS_ARRAY_SIZE.load(Ordering::Acquire)
}

thread_local! {
    static READER_GROUP: Cell<Option<usize>> = const { Cell::new(None) };
    static FALLBACK_SLOT: Cell<usize> = const { Cell::new(usize::MAX) };
}

static NEXT_FALLBACK: AtomicUsize = AtomicUsize::new(0);

/// Publish this thread's reader group. Schedulers pass their zero-based id,
/// which is `tse->rgix` for `ETHR_RWMUTEX_TYPE_FREQUENT_READ`.
pub fn set_reader_group(id: usize) {
    READER_GROUP.with(|slot| slot.set(Some(id)));
}

/// Whether the calling thread is a normal scheduler, which publishes its reader group:
/// erts' `ETHR_TS_EV_MAIN_THR` thread status (`ethr_set_main_thr_status`).
pub fn is_scheduler_thread() -> bool {
    READER_GROUP.with(|group| group.get().is_some())
}

fn reader_index() -> usize {
    READER_GROUP.with(|group| {
        if let Some(id) = group.get() {
            return id % reader_groups_array_size();
        }
        FALLBACK_SLOT.with(|slot| {
            if slot.get() == usize::MAX {
                slot.set(
                    NEXT_FALLBACK.fetch_add(1, Ordering::Relaxed) % reader_groups_array_size(),
                );
            }
            slot.get()
        })
    })
}

#[repr(C, align(64))]
struct ReaderSlot {
    readers: AtomicI32,
}

/// `erts_rwmtx` created with `ERTS_RWMTX_TYPE_FREQUENT_READ`.
pub struct FrequentReadRwLock<T> {
    writing: AtomicBool,
    /// Threads blocked on `cv`: the `ETHR_RWMTX_WAIT_FLGS__` bits of `mtxb.flgs`. An unlock
    /// takes the gate and wakes only when this is nonzero, as `ethr_rwmutex_rwunlock` calls
    /// `rwmutex_unlock_wake` only when the cmpxchg finds wait flags.
    waiters: AtomicU32,
    readers: Box<[ReaderSlot]>,
    gate: Mutex<()>,
    cv: Condvar,
    data: std::cell::UnsafeCell<T>,
}

// SAFETY: a read guard shares `&T` only while `writing` is false and this
// thread's reader slot is nonzero. The write guard is the only `&mut T`, and
// it is issued only after every reader slot is zero. The gate mutex orders
// those hand-offs. `T: Send + Sync` matches `std::sync::RwLock`.
unsafe impl<T: Send + Sync> Sync for FrequentReadRwLock<T> {}

impl<T> FrequentReadRwLock<T> {
    /// Create a lock in the unlocked state.
    pub fn new(value: T) -> Self {
        let readers = (0..READER_SLOTS)
            .map(|_| ReaderSlot {
                readers: AtomicI32::new(0),
            })
            .collect();
        Self {
            writing: AtomicBool::new(false),
            waiters: AtomicU32::new(0),
            readers,
            gate: Mutex::new(()),
            cv: Condvar::new(),
            data: std::cell::UnsafeCell::new(value),
        }
    }

    /// Access the value exclusively borrowed through the lock itself.
    pub fn get_mut(&mut self) -> &mut T {
        self.data.get_mut()
    }

    /// Shared lock. Port of `rwmutex_freqread_rlock`: increment this group's indicator, then
    /// check the writer flag; on a writer, restore the indicator
    /// (`rwmutex_freqread_restore_failed_tryrlock`) and wait (`rwmutex_freqread_rlock_wait`).
    pub fn read(&self) -> FrequentReadGuard<'_, T> {
        let index = reader_index();
        loop {
            self.readers[index].readers.fetch_add(1, Ordering::SeqCst);
            if !self.writing.load(Ordering::SeqCst) {
                return FrequentReadGuard { lock: self, index };
            }
            self.dec_reader(index);
            let mut gate = self.gate();
            self.waiters.fetch_add(1, Ordering::SeqCst);
            while self.writing.load(Ordering::SeqCst) {
                gate = self.cv.wait(gate).expect("frequent-read rwmutex");
            }
            self.waiters.fetch_sub(1, Ordering::SeqCst);
            drop(gate);
        }
    }

    /// Exclusive lock. Port of `ethr_rwmutex_rwlock` (`ETHR_RWMUTEX_TYPE_FREQUENT_READ`): one
    /// cmpxchg sets the writer flag; only a held lock or remaining readers enter
    /// `rwmutex_freqread_rwlock_wait`.
    pub fn write(&self) -> FrequentWriteGuard<'_, T> {
        if self
            .writing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            let mut gate = self.gate();
            self.waiters.fetch_add(1, Ordering::SeqCst);
            while self
                .writing
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                gate = self.cv.wait(gate).expect("frequent-read rwmutex");
            }
            self.waiters.fetch_sub(1, Ordering::SeqCst);
        }
        if !self.readers_are_zero() {
            let mut gate = self.gate();
            self.waiters.fetch_add(1, Ordering::SeqCst);
            while !self.readers_are_zero() {
                gate = self.cv.wait(gate).expect("frequent-read rwmutex");
            }
            self.waiters.fetch_sub(1, Ordering::SeqCst);
        }
        FrequentWriteGuard { lock: self }
    }

    fn gate(&self) -> MutexGuard<'_, ()> {
        self.gate
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn readers_are_zero(&self) -> bool {
        self.readers[..reader_groups_array_size()]
            .iter()
            .all(|slot| slot.readers.load(Ordering::SeqCst) == 0)
    }

    /// `rwmutex_freqread_rdrs_dec_read` + the wake check of `ethr_rwmutex_runlock`: the last
    /// reader of a group wakes a writer only when one waits.
    fn dec_reader(&self, index: usize) {
        let left = self.readers[index].readers.fetch_sub(1, Ordering::SeqCst) - 1;
        if left == 0 && self.writing.load(Ordering::SeqCst) {
            self.unlock_wake();
        }
    }

    fn unlock_read(&self, index: usize) {
        self.dec_reader(index);
    }

    /// `ethr_rwmutex_rwunlock`: clear the writer flag; wake only when waiters are recorded.
    fn unlock_write(&self) {
        self.writing.store(false, Ordering::SeqCst);
        self.unlock_wake();
    }

    /// `rwmutex_unlock_wake`, entered only when the wait flags are set. The waiter counts
    /// itself under `gate` before re-checking the state, and both sides are SeqCst, so either
    /// the waiter sees the new state or this sees the waiter and notifies under `gate`.
    fn unlock_wake(&self) {
        if self.waiters.load(Ordering::SeqCst) != 0 {
            let _gate = self.gate();
            self.cv.notify_all();
        }
    }
}

/// Shared guard for [`FrequentReadRwLock`].
pub struct FrequentReadGuard<'a, T> {
    lock: &'a FrequentReadRwLock<T>,
    index: usize,
}

impl<T> Deref for FrequentReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: this thread holds a nonzero reader indicator and observed
        // `writing == false` after the increment, so no write guard exists.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> Drop for FrequentReadGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.unlock_read(self.index);
    }
}

/// Exclusive guard for [`FrequentReadRwLock`].
pub struct FrequentWriteGuard<'a, T> {
    lock: &'a FrequentReadRwLock<T>,
}

impl<T> Deref for FrequentWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: `writing` is set and every reader indicator was zero when
        // this guard was created; new readers wait on the flag.
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for FrequentWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: same exclusion as `deref`; this guard is the unique writer.
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for FrequentWriteGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.unlock_write();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Pair {
        a: u64,
        b: u64,
    }

    #[test]
    fn readers_observe_only_complete_writes() {
        let lock = FrequentReadRwLock::new(Pair { a: 0, b: 0 });
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..2_000 {
                        let guard = lock.read();
                        assert_eq!(guard.a, guard.b);
                    }
                });
            }
            scope.spawn(|| {
                for i in 0..2_000 {
                    let mut guard = lock.write();
                    guard.a = i;
                    guard.b = i;
                }
            });
        });
    }

    #[test]
    fn blocked_writer_and_reader_are_woken() {
        let lock = FrequentReadRwLock::new(Pair { a: 0, b: 0 });
        let reader = lock.read();
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                let mut guard = lock.write();
                guard.a = 1;
                guard.b = 1;
            });
            while lock.waiters.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            // The last reader leaving with a writer counted in `waiters` wakes it.
            drop(reader);
            writer.join().expect("writer");
        });
        let guard = lock.write();
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| lock.read().a);
            while lock.waiters.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            drop(guard);
            assert_eq!(reader.join().expect("reader"), 1);
        });
        assert_eq!(lock.waiters.load(Ordering::SeqCst), 0);
    }
}
