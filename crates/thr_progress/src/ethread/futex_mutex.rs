//! `ethr_mutex` and `ethr_cond` on one futex word each. Beyond erts, whose pthread builds use
//! the mutex of the C library (docs/runtime/mutexes.md): taking and releasing a free
//! mutex is one locked instruction in the caller's code.

use std::sync::atomic::AtomicU32;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};

use rustix::io::Errno;
use rustix::thread::futex;

const FREE: u32 = 0;
const HELD: u32 = 1;
/// Held, and a thread may sleep until it is released.
const AWAITED: u32 = 2;
/// Looks at a held mutex before the thread sleeps. Most critical sections are shorter than a
/// sleep and a wakeup.
const SPIN: u32 = 100;

/// Sleeps while `word` is `value`; may return earlier.
fn sleep_while(word: &AtomicU32, value: u32) {
    match futex::wait(word, futex::Flags::PRIVATE, value, None) {
        Ok(()) | Err(Errno::AGAIN | Errno::INTR) => {}
        Err(error) => panic!("futex wait: {error}"),
    }
}

/// Wakes up to `count` threads that sleep on `word`. Its memory may be gone (`Errno::FAULT`).
fn wake(word: &AtomicU32, count: u32) {
    match futex::wake(word, futex::Flags::PRIVATE, count) {
        Ok(_) | Err(Errno::FAULT) => {}
        Err(error) => panic!("futex wake: {error}"),
    }
}

/// The state of an `ethr_mutex`. It has the size and alignment of `pthread_mutex_t`, so what
/// contains one is laid out as in erts.
#[repr(C, align(8))]
pub struct MutexWord {
    word: AtomicU32,
    size: [u8; size_of::<libc::pthread_mutex_t>() - size_of::<AtomicU32>()],
}

impl MutexWord {
    pub(super) const fn new() -> Self {
        Self {
            word: AtomicU32::new(FREE),
            size: [0; _],
        }
    }

    #[inline(always)]
    pub(super) fn lock(&self) {
        if !self.try_lock() {
            self.lock_held();
        }
    }

    #[inline(always)]
    pub(super) fn try_lock(&self) -> bool {
        self.word
            .compare_exchange(FREE, HELD, Acquire, Relaxed)
            .is_ok()
    }

    /// The mutex may be freed by its next holder as soon as the word is `FREE`: the wakeup
    /// only names its address, and a wakeup of an address that is gone has no effect.
    #[inline(always)]
    pub(super) fn unlock(&self) {
        if self.word.swap(FREE, Release) == AWAITED {
            self.wake();
        }
    }

    /// `ethr_mutex_destroy`: `EBUSY` for a held mutex.
    pub(super) fn destroy(&self) -> i32 {
        if self.word.load(Relaxed) == FREE {
            0
        } else {
            libc::EBUSY
        }
    }

    #[cold]
    fn wake(&self) {
        wake(&self.word, 1);
    }

    fn spin(&self) -> u32 {
        for _ in 0..SPIN {
            let state = self.word.load(Relaxed);
            // Others sleep already: the holder is slow.
            if state != HELD {
                return state;
            }
            std::hint::spin_loop();
        }
        HELD
    }

    #[cold]
    fn lock_held(&self) {
        let mut state = self.spin();
        if state == FREE {
            match self.word.compare_exchange(FREE, HELD, Acquire, Relaxed) {
                Ok(_) => return,
                Err(now) => state = now,
            }
        }
        loop {
            // A thread that has slept cannot know whether others still do, so it takes the
            // mutex as an awaited one.
            if state != AWAITED && self.word.swap(AWAITED, Acquire) == FREE {
                return;
            }
            // Returns at once when the word has changed; an interrupted sleep looks again.
            sleep_while(&self.word, AWAITED);
            state = self.spin();
        }
    }
}

/// The state of an `ethr_cond`.
pub struct CondWord {
    /// Counts signals: a waiter sleeps only while it has not changed.
    signals: AtomicU32,
    waiters: AtomicU32,
}

impl CondWord {
    /// `ethr_cond_init`.
    pub const fn new() -> Self {
        Self {
            signals: AtomicU32::new(0),
            waiters: AtomicU32::new(0),
        }
    }

    /// `ethr_cond_wait`: the calling thread holds `mutex` before and after.
    pub(super) fn wait(&self, mutex: &MutexWord) {
        // Seen by whoever takes the mutex after this thread, so its signal wakes.
        self.waiters.fetch_add(1, SeqCst);
        let seen = self.signals.load(SeqCst);
        mutex.unlock();
        sleep_while(&self.signals, seen);
        self.waiters.fetch_sub(1, Release);
        mutex.lock();
    }

    /// Wakes one waiter (`ethr_cond_signal`) or all of them (`ethr_cond_broadcast`).
    pub fn signal(&self, all: bool) {
        self.signals.fetch_add(1, SeqCst);
        if self.waiters.load(SeqCst) != 0 {
            let count = if all { i32::MAX as u32 } else { 1 };
            wake(&self.signals, count);
        }
    }

    /// `ethr_cond_destroy`: waits until the threads that were woken have left.
    pub fn destroy(&self) {
        while self.waiters.load(Acquire) != 0 {
            self.signal(true);
            std::thread::yield_now();
        }
    }
}

impl Default for CondWord {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::time::Duration;

    /// A counter that only the holder of `mutex` touches.
    struct Shared {
        mutex: MutexWord,
        cond: CondWord,
        ready: AtomicU32,
        count: AtomicU32,
    }

    fn shared() -> Shared {
        Shared {
            mutex: MutexWord::new(),
            cond: CondWord::new(),
            ready: AtomicU32::new(0),
            count: AtomicU32::new(0),
        }
    }

    #[test]
    fn held_mutex_excludes_and_wakes_sleepers() {
        let s = &shared();
        s.mutex.lock();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    assert!(!s.mutex.try_lock());
                    s.ready.fetch_add(1, SeqCst);
                    for _ in 0..20_000 {
                        s.mutex.lock();
                        // Not an atomic addition: lost if two threads are inside.
                        s.count.store(s.count.load(Relaxed) + 1, Relaxed);
                        s.mutex.unlock();
                    }
                });
            }
            while s.ready.load(SeqCst) != 4 || s.mutex.word.load(Relaxed) != AWAITED {
                std::thread::yield_now();
            }
            assert_eq!(s.mutex.destroy(), libc::EBUSY);
            // Long enough for them to sleep.
            std::thread::sleep(Duration::from_millis(20));
            s.mutex.unlock();
        });
        assert_eq!(s.count.load(Relaxed), 80_000);
        assert_eq!(s.mutex.destroy(), 0);
    }

    #[test]
    fn signal_wakes_one_waiter_and_broadcast_the_rest() {
        let s = &shared();
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    s.mutex.lock();
                    s.ready.fetch_add(1, SeqCst);
                    let taken = Cell::new(false);
                    while !taken.get() {
                        s.cond.wait(&s.mutex);
                        let left = s.count.load(Relaxed);
                        taken.set(left != 0);
                        s.count.store(left.saturating_sub(1), Relaxed);
                    }
                    s.ready.fetch_sub(1, SeqCst);
                    s.mutex.unlock();
                });
            }
            let give = |count, left| {
                // The waiters give the mutex up only in `wait`.
                loop {
                    s.mutex.lock();
                    if s.ready.load(SeqCst) == left + count {
                        break;
                    }
                    s.mutex.unlock();
                    std::thread::yield_now();
                }
                s.count.store(count, Relaxed);
                s.mutex.unlock();
                s.cond.signal(count != 1);
                while s.ready.load(SeqCst) != left {
                    std::thread::yield_now();
                }
            };
            give(1, 2);
            give(2, 0);
        });
        s.cond.destroy();
        // Without a waiter a signal is forgotten.
        s.cond.signal(false);
        assert_eq!(s.cond.waiters.load(Relaxed), 0);
    }
}
