//! Thread records and held-lock storage for the lock checker.
// Port of erts/emulator/beam/erl_lock_check.c, OTP-29.1.1.

use super::ErtsLcLock;
use arinsal_alloc::ethr::EthrSpinlock;
use arinsal_alloc::ethread::ethr_install_exit_handler;
use arinsal_thr_progress::InitOnceStatic;
use arinsal_thr_progress::ethread::{ErtsTsdKey, erts_tsd_get, erts_tsd_key_create, erts_tsd_set};
use std::cmp::Ordering;
use std::mem::size_of;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, Ordering::Relaxed};

struct LcLockedLock {
    next: *mut LcLockedLock,
    prev: *mut LcLockedLock,
    lock: ErtsLcLock,
}

#[repr(C)]
union LcFreeBlock {
    next: *mut LcFreeBlock,
    lock: std::mem::ManuallyDrop<LcLockedLock>,
}

const ERTS_LC_FB_CHUNK_SIZE: usize = 10;

struct LcAllocChunk {
    next: *mut LcAllocChunk,
    array: [LcFreeBlock; ERTS_LC_FB_CHUNK_SIZE],
}

struct LcLockedLockList {
    first: *mut LcLockedLock,
    last: *mut LcLockedLock,
}

struct LcThread {
    next: *mut LcThread,
    prev: *mut LcThread,
    locked: LcLockedLockList,
    free_blocks: *mut LcFreeBlock,
    chunks: *mut LcAllocChunk,
}

static LOCKS_KEY: InitOnceStatic<ErtsTsdKey> = InitOnceStatic::new();
static LC_THREADS: AtomicPtr<LcThread> = AtomicPtr::new(ptr::null_mut());
static LC_THREADS_LOCK: EthrSpinlock = EthrSpinlock::new();

/// Initialize the checker key during `erts_sys_pre_init`.
// Port of erts/emulator/beam/erl_lock_check.c:1452 (erts_lc_init), OTP-29.1.1.
pub(crate) fn erts_lc_init() {
    LOCKS_KEY.init(erts_tsd_key_create("erts_lock_check_key"));
}

/// Register cleanup after ethread initializes the exit handler list.
// Port of erts/emulator/beam/erl_lock_check.c:1488 (erts_lc_late_init), OTP-29.1.1.
pub(crate) fn erts_lc_late_init() {
    ethr_install_exit_handler(thread_exit_handler);
}

// Port of erts/emulator/beam/erl_lock_check.c:365 (create_thread_data), OTP-29.1.1.
fn create_thread_data() -> *mut LcThread {
    let thr = lc_malloc::<LcThread>();
    LC_THREADS_LOCK.lock();
    let next = LC_THREADS.load(Relaxed);
    // SAFETY: `thr` is a fresh allocation, and the spinlock protects the thread links.
    unsafe {
        thr.write(LcThread {
            next,
            prev: ptr::null_mut(),
            locked: LcLockedLockList {
                first: ptr::null_mut(),
                last: ptr::null_mut(),
            },
            free_blocks: ptr::null_mut(),
            chunks: ptr::null_mut(),
        });
        if !next.is_null() {
            (*next).prev = thr;
        }
    }
    LC_THREADS.store(thr, Relaxed);
    LC_THREADS_LOCK.unlock();
    erts_tsd_set(*LOCKS_KEY.get(), thr.cast());
    thr
}

// Port of erts/emulator/beam/erl_lock_check.c (lc_core_alloc, create_thread_data), OTP-29.1.1.
fn lc_malloc<T>() -> *mut T {
    // SAFETY: both checker allocation types have nonzero size and fit malloc's alignment.
    let ptr = unsafe { libc::malloc(size_of::<T>()) };
    if ptr.is_null() {
        std::process::abort();
    }
    ptr.cast()
}

// Port of erts/emulator/beam/erl_lock_check.c:431 (get_my_locked_locks), OTP-29.1.1.
fn get_my_locked_locks() -> *mut LcThread {
    erts_tsd_get(*LOCKS_KEY.get()).cast()
}

// Port of erts/emulator/beam/erl_lock_check.c:399,686 (destroy_thread_data, thread_exit_handler),
// OTP-29.1.1.
fn thread_exit_handler() {
    let thr = get_my_locked_locks();
    if thr.is_null() {
        return;
    }
    // SAFETY: this is the exiting thread's only record. The spinlock protects its links
    // until it has been removed from the global list.
    unsafe {
        assert!(
            (*thr).locked.first.is_null(),
            "thread exiting with locks held"
        );
        LC_THREADS_LOCK.lock();
        let prev = (*thr).prev;
        let next = (*thr).next;
        if prev.is_null() {
            LC_THREADS.store(next, Relaxed);
        } else {
            (*prev).next = next;
        }
        if !next.is_null() {
            (*next).prev = prev;
        }
        LC_THREADS_LOCK.unlock();
        let mut chunk = (*thr).chunks;
        while !chunk.is_null() {
            let next = (*chunk).next;
            libc::free(chunk.cast());
            chunk = next;
        }
        libc::free(thr.cast());
    }
}

// Port of erts/emulator/beam/erl_lock_check.c:326 (lc_core_alloc, lc_alloc), OTP-29.1.1.
fn lc_alloc(thr: *mut LcThread) -> *mut LcLockedLock {
    // SAFETY: the calling thread owns the free list and the new chunk has ten aligned slots.
    unsafe {
        if let Some(head) = NonNull::new((*thr).free_blocks) {
            (*thr).free_blocks = (*head.as_ptr()).next;
            return head.cast().as_ptr();
        }
        let chunk = lc_malloc::<LcAllocChunk>();
        (&raw mut (*chunk).next).write((*thr).chunks);
        (*thr).chunks = chunk;
        let blocks = (&raw mut (*chunk).array).cast::<LcFreeBlock>();
        for i in 1..ERTS_LC_FB_CHUNK_SIZE - 1 {
            blocks.add(i).write(LcFreeBlock {
                next: blocks.add(i + 1),
            });
        }
        blocks.add(ERTS_LC_FB_CHUNK_SIZE - 1).write(LcFreeBlock {
            next: (*thr).free_blocks,
        });
        (*thr).free_blocks = blocks.add(1);
        blocks.cast()
    }
}

/// Record a successful acquisition in the calling thread's held-lock list.
// Port of erts/emulator/beam/erl_lock_check.c:1132 (erts_lc_trylock_flg_x), OTP-29.1.1.
pub(crate) fn erts_lc_lock(lock: ErtsLcLock) {
    let mut thr = get_my_locked_locks();
    if thr.is_null() {
        thr = create_thread_data();
    }
    // SAFETY: only this thread can access `locked` and the lock allocation chunks.
    unsafe {
        let list = &mut (*thr).locked;
        let mut prev = list.last;
        while !prev.is_null() && (*prev).lock > lock {
            prev = (*prev).prev;
        }
        assert!(
            prev.is_null() || (*prev).lock != lock,
            "lock acquired twice"
        );
        let next = if prev.is_null() {
            list.first
        } else {
            (*prev).next
        };
        let record = lc_alloc(thr);
        record.write(LcLockedLock { next, prev, lock });
        if prev.is_null() {
            list.first = record;
        } else {
            (*prev).next = record;
        }
        if next.is_null() {
            list.last = record;
        } else {
            (*next).prev = record;
        }
    }
}

/// Remove a held record before releasing its underlying lock.
// Port of erts/emulator/beam/erl_lock_check.c:1309 (erts_lc_unlock_flg), OTP-29.1.1.
pub(crate) fn erts_lc_unlock(lock: ErtsLcLock, message: &str) {
    let thr = get_my_locked_locks();
    // SAFETY: only this thread accesses its held list or recycles its records.
    unsafe {
        if !thr.is_null() {
            let list = &mut (*thr).locked;
            let mut record = list.last;
            while !record.is_null() {
                let entry = &*record;
                if entry.lock == lock {
                    if entry.prev.is_null() {
                        list.first = entry.next;
                    } else {
                        (*entry.prev).next = entry.next;
                    }
                    if entry.next.is_null() {
                        list.last = entry.prev;
                    } else {
                        (*entry.next).prev = entry.prev;
                    }
                    let free = record.cast::<LcFreeBlock>();
                    free.write(LcFreeBlock {
                        next: (*thr).free_blocks,
                    });
                    (*thr).free_blocks = free;
                    return;
                }
                record = entry.prev;
            }
        }
    }
    panic!("{message}");
}

/// Check the calling thread's ownership of the supplied lock descriptors.
// Port of erts/emulator/beam/erl_lock_check.c:947 (erts_lc_have_locks), OTP-29.1.1.
pub(crate) fn erts_lc_have_locks<const N: usize>(locks: [ErtsLcLock; N]) -> [bool; N] {
    let thr = get_my_locked_locks();
    // SAFETY: a non-null thread record and its held list are owned by this thread.
    let Some(thr) = (unsafe { thr.as_ref() }) else {
        return [false; N];
    };
    let mut record = thr.locked.first;
    locks.map(|lock| find_lock(&mut record, lock))
}

// Port of erts/emulator/beam/erl_lock_check.c:858,897 (search_locked_list, find_lock), OTP-29.1.1.
fn find_lock(record: &mut *mut LcLockedLock, lock: ErtsLcLock) -> bool {
    // SAFETY: all entries remain on the calling thread's list throughout the search.
    unsafe {
        let Some(first) = record.as_ref() else {
            return false;
        };
        let direction = first.lock.cmp(&lock);
        if direction == Ordering::Equal {
            return true;
        }
        let mut current = first;
        loop {
            let next = if direction == Ordering::Less {
                current.next
            } else {
                current.prev
            };
            let Some(entry) = next.as_ref() else {
                return false;
            };
            let order = entry.lock.cmp(&lock);
            if order != direction {
                *record = next;
                return order == Ordering::Equal;
            }
            current = entry;
        }
    }
}
