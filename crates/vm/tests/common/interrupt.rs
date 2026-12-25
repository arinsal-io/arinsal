//! Threads that stand still at random places.
//!
//! What a missing wait for thread progress or for a counter breaks needs one thread stopped
//! between two instructions while others do a great deal of work. Left to the kernel that is
//! rare: a thread loses its core every few milliseconds, and the places in question are a few
//! nanoseconds long. Here a signal stops one of the threads under test many times a millisecond,
//! and its handler sleeps.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// No runtime uses it, and its default is to be ignored.
const SIGNAL: libc::c_int = libc::SIGURG;

static THREADS: Mutex<Vec<libc::pthread_t>> = Mutex::new(Vec::new());
static STOPS: AtomicUsize = AtomicUsize::new(0);
/// Stops that are over.
static OVER: AtomicUsize = AtomicUsize::new(0);

extern "C" fn stand_still(_: libc::c_int) {
    let stop = STOPS.fetch_add(1, Ordering::Relaxed);
    let time = libc::timespec {
        tv_sec: 0,
        // Mostly short, now and then longer than a few rounds of thread progress take.
        tv_nsec: if stop.is_multiple_of(16) {
            3_000_000
        } else {
            50_000
        },
    };
    // SAFETY: nanosleep may be called from a signal handler. It sets errno only when another
    // signal ends the sleep, and this one, the only one sent here, is blocked meanwhile.
    unsafe { libc::nanosleep(&raw const time, std::ptr::null_mut()) };
    OVER.fetch_add(1, Ordering::Relaxed);
}

/// While it lives the thread that made it is stopped at random.
pub struct Interrupted(libc::pthread_t);

impl Interrupted {
    pub fn here() -> Self {
        // SAFETY: names the calling thread.
        let thread = unsafe { libc::pthread_self() };
        THREADS.lock().unwrap().push(thread);
        Self(thread)
    }
}

impl Drop for Interrupted {
    fn drop(&mut self) {
        let mut threads = THREADS.lock().unwrap();
        let at = threads.iter().position(|&thread| thread == self.0);
        threads.swap_remove(at.unwrap());
    }
}

/// Runs `test` with one thread at a time out of those that made an [`Interrupted`] stopped, and
/// about `every` between the end of a stop and the next one: however long a signal takes to
/// arrive, the threads get on. Returns its result and the number of stops.
pub fn with_interruptions<R>(every: Duration, test: impl FnOnce() -> R) -> (R, usize) {
    // SAFETY: the handler makes one system call that is allowed in it.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = stand_still as extern "C" fn(libc::c_int) as usize;
        action.sa_flags = libc::SA_RESTART;
        assert_eq!(
            libc::sigaction(SIGNAL, &raw const action, std::ptr::null_mut()),
            0
        );
    }
    let done = &AtomicBool::new(false);
    let before = STOPS.load(Ordering::Relaxed);
    let result = std::thread::scope(|scope| {
        /// Ends the thread that sends signals, also when the test panics.
        struct Done<'a>(&'a AtomicBool);
        impl Drop for Done<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        scope.spawn(move || {
            let mut state = 0x9e37_79b9_7f4a_7c15_u64;
            while !done.load(Ordering::Relaxed) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                let over = OVER.load(Ordering::Relaxed);
                let sent = {
                    let threads = THREADS.lock().unwrap();
                    if !threads.is_empty() {
                        let thread = threads[(state >> 20) as usize % threads.len()];
                        // SAFETY: the thread leaves the list, which is locked, before it ends.
                        unsafe { libc::pthread_kill(thread, SIGNAL) };
                    }
                    !threads.is_empty()
                };
                // A thread that ends meanwhile may take its signal along.
                let start = Instant::now();
                while sent
                    && OVER.load(Ordering::Relaxed) == over
                    && start.elapsed() < Duration::from_millis(50)
                {
                    std::thread::sleep(Duration::from_micros(20));
                }
                let part = (state >> 40) % 256;
                std::thread::sleep(every.mul_f64(0.5 + part as f64 / 256.0));
            }
        });
        let _done = Done(done);
        test()
    });
    (result, STOPS.load(Ordering::Relaxed) - before)
}
