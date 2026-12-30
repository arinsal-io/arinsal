//! What the shipped sources use here in place of `std::sync::atomic`, `thread_local!`, futex
//! calls and yields. While the threads of an order run, every atomic is one of loom; before that
//! (the setup, on one thread) a plain value.
//!
//! All threads of a walk are coroutines of one OS thread, so the state below needs no lock.

use std::alloc::Layout;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::c_void;
use std::io::{Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32 as StdU32, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    /// No order is walked: atomics are plain values.
    Outside,
    /// The start of an order: only its first thread exists.
    Setup,
    Threads,
}

/// One atomic of the order that is walked. The shipped types keep its index.
struct Slot {
    plain: Cell<u64>,
    make: fn(u64) -> LoomAtomic,
    loom: OnceCell<LoomAtomic>,
    /// The thread of the last releasing write. Its order goes on through relaxed swaps.
    released_by: Cell<Option<usize>>,
    /// Threads that loaded it since the last write, the last one at the end.
    loaded_by: RefCell<Vec<usize>>,
    /// One for each thread, of which only the order of the writes counts.
    turns: OnceCell<[loom::sync::atomic::AtomicU8; THREADS]>,
}

/// Threads of a test, the first one included.
const THREADS: usize = 3;

/// loom looks for the other order of a write and the last load before it. Where the writer has
/// loaded the atomic itself since (a load and a `compare_exchange`), that is its own load, and no
/// order would be walked in which the write comes before the loads of other threads. So each load
/// is also a write to the thread's `turns`, and such a writer writes there, too. Relaxed stores
/// order nothing in memory.
impl Slot {
    fn turns(&self) -> &[loom::sync::atomic::AtomicU8; THREADS] {
        self.turns
            .get_or_init(|| std::array::from_fn(|_| loom::sync::atomic::AtomicU8::new(0)))
    }
    fn before_load(&self) {
        let me = me();
        self.turns()[me].store(0, Ordering::Relaxed);
        let mut loaded_by = self.loaded_by.borrow_mut();
        loaded_by.retain(|thread| *thread != me);
        loaded_by.push(me);
    }
    fn before_write(&self) {
        let mut met = vec![me()];
        // Others may load it while this thread writes to a turn.
        while let Some(thread) = self.hidden_load(&met) {
            self.turns()[thread].store(0, Ordering::Relaxed);
            met.push(thread);
        }
    }
    /// A thread whose load is not the last one, and is not in `met`.
    fn hidden_load(&self, met: &[usize]) -> Option<usize> {
        let loaded_by = self.loaded_by.borrow();
        let (_, hidden) = loaded_by.split_last()?;
        hidden.iter().copied().find(|thread| !met.contains(thread))
    }

    fn written(&self, order: Ordering) {
        self.loaded_by.borrow_mut().clear();
        if order != Ordering::Relaxed {
            self.released_by.set(Some(me()));
        }
    }
}

struct Waiter {
    word: usize,
    thread: loom::thread::Thread,
    ticket: u64,
}

type Local = (*mut u8, unsafe fn(*mut u8));

struct Walk {
    mode: Cell<Mode>,
    /// The number of the order. An atomic that was last used in another one starts anew, so
    /// statics have their first value in each.
    order: Cell<u32>,
    // Boxed: a thread uses its slot while another one adds to the vector.
    #[expect(clippy::vec_box)]
    slots: RefCell<Vec<Box<Slot>>>,
    setup_thread: Cell<usize>,
    locals: RefCell<BTreeMap<(usize, usize), Local>>,
    waiters: RefCell<Vec<Waiter>>,
    /// Threads with a store that replaced a value released by another one, until their next full
    /// barrier.
    replaced: RefCell<BTreeSet<usize>>,
    /// Threads with a read-modify-write that acquired and released, until the barrier of their next
    /// load that acquires, or their next full barrier.
    swapped: RefCell<BTreeSet<usize>>,
    tickets: Cell<u64>,
    bucket: Cell<Option<&'static loom::sync::atomic::AtomicU32>>,
    /// See [`holds`]: which of two full barriers comes first is walked, too.
    walks_barriers: Cell<bool>,
    blocks: RefCell<Vec<(*mut u8, Layout)>>,
    planted: Cell<Option<usize>>,
    note: Cell<bool>,
    last_thread: Cell<usize>,
    steps: RefCell<Vec<String>>,
    /// Nothing is ordered but what the language model orders. By hand (`ORDERS_LANGUAGE=1`).
    language: Cell<bool>,
    /// What runs in the setup when its thread would sleep.
    meanwhile: RefCell<VecDeque<Box<dyn FnOnce()>>>,
}

thread_local! {
    static WALK: Walk = const {
        Walk {
            mode: Cell::new(Mode::Outside),
            order: Cell::new(0),
            slots: RefCell::new(Vec::new()),
            setup_thread: Cell::new(0),
            locals: RefCell::new(BTreeMap::new()),
            waiters: RefCell::new(Vec::new()),
            replaced: RefCell::new(BTreeSet::new()),
            swapped: RefCell::new(BTreeSet::new()),
            tickets: Cell::new(0),
            bucket: Cell::new(None),
            walks_barriers: Cell::new(false),
            blocks: RefCell::new(Vec::new()),
            planted: Cell::new(None),
            note: Cell::new(false),
            last_thread: Cell::new(0),
            steps: RefCell::new(Vec::new()),
            language: Cell::new(false),
            meanwhile: RefCell::new(VecDeque::new()),
        }
    };
}

loom::thread_local! {
    static ME: Cell<usize> = Cell::new(0);
}

fn mode() -> Mode {
    WALK.with(|walk| walk.mode.get())
}

/// Notes what the calling thread did, for the report of a failed order.
#[track_caller]
fn step(slot: u32, what: std::fmt::Arguments<'_>, result: &dyn std::fmt::Debug) {
    if WALK.with(|walk| walk.note.get()) {
        let at = std::panic::Location::caller();
        let file = at
            .file()
            .rsplit_once("/out/")
            .map_or(at.file(), |(_, file)| file);
        let step = format!(
            "thread {} {file}:{} #{slot} {what} -> {result:?}",
            me(),
            at.line()
        );
        WALK.with(|walk| walk.steps.borrow_mut().push(step));
    }
}

/// The number of the order that is walked.
pub fn order() -> u32 {
    WALK.with(|walk| walk.order.get())
}

/// Whether the walk runs with fault `nr` of faults.rs planted.
pub fn planted(nr: usize) -> bool {
    WALK.with(|walk| walk.planted.get() == Some(nr))
}

/// The number the test gave to the calling thread.
pub fn me() -> usize {
    let me = match mode() {
        Mode::Threads => ME.with(Cell::get),
        _ => WALK.with(|walk| walk.setup_thread.get()),
    };
    WALK.with(|walk| walk.last_thread.set(me));
    me
}

/// In the setup: runs `f` as thread `id` of the test, with its thread-locals.
pub fn as_thread<R>(id: usize, f: impl FnOnce() -> R) -> R {
    assert_eq!(mode(), Mode::Setup);
    let before = WALK.with(|walk| walk.setup_thread.replace(id));
    let result = f();
    WALK.with(|walk| walk.setup_thread.set(before));
    result
}

/// In the setup: `f` runs when its thread would sleep, and has to wake it.
pub fn meanwhile(f: impl FnOnce() + 'static) {
    WALK.with(|walk| walk.meanwhile.borrow_mut().push_back(Box::new(f)));
}

/// Ends the setup. What it did happened before every thread; an atomic it used exists from here
/// on, so that no thread is taken for its creator.
pub fn start() {
    WALK.with(|walk| {
        assert_eq!(walk.mode.replace(Mode::Threads), Mode::Setup);
        walk.bucket.set(Some(Box::leak(Box::new(
            loom::sync::atomic::AtomicU32::new(0),
        ))));
        for slot in walk.slots.borrow().iter() {
            slot.loom.get_or_init(|| (slot.make)(slot.plain.get()));
            slot.turns();
        }
        ME.with(|me| me.set(walk.setup_thread.get()));
    });
}

/// Starts thread `id` of the test.
pub fn spawn(id: usize, f: impl FnOnce() + 'static) -> loom::thread::JoinHandle<()> {
    assert_eq!(mode(), Mode::Threads);
    loom::thread::spawn(move || {
        ME.with(|me| me.set(id));
        f();
    })
}

/// Another thread should run: what a spin does.
pub fn yield_now() {
    if mode() == Mode::Threads {
        loom::thread::yield_now();
    }
}

fn end_of_order() {
    WALK.with(|walk| {
        walk.mode.set(Mode::Outside);
        walk.setup_thread.set(0);
        walk.slots.borrow_mut().clear();
        walk.waiters.borrow_mut().clear();
        walk.replaced.borrow_mut().clear();
        walk.swapped.borrow_mut().clear();
        walk.meanwhile.borrow_mut().clear();
        if let Some(bucket) = walk.bucket.take() {
            // SAFETY: leaked in `start`; no thread of the order is left.
            drop(unsafe { Box::from_raw(std::ptr::from_ref(bucket).cast_mut()) });
        }
        for (value, drop_value) in std::mem::take(&mut *walk.locals.borrow_mut()).into_values() {
            // SAFETY: boxed in `LocalKey::with`, dropped by the function made for its type.
            unsafe { drop_value(value) };
        }
        for (block, layout) in walk.blocks.borrow_mut().drain(..) {
            // SAFETY: allocated with this layout in `alloc_block`.
            unsafe { std::alloc::dealloc(block, layout) };
        }
    });
}

/// How far a walk goes: the times in one order that a thread is stopped although it could go on;
/// `None`: every order.
pub type Limit = Option<usize>;

/// loom's words for two uses of a [`Memory`], one of them a write, that nothing orders.
pub const CONCURRENT: &str = "Concurrent read and write accesses";

/// loom's words for an order that does not end: a thread waits awake for what never comes.
pub const ENDLESS: &str = "exceeded maximum number of branches";

/// loom's word for an order in which every thread that has not ended sleeps.
pub const DEADLOCK: &str = "deadlock";

/// What a walk found.
pub struct Walked {
    pub orders: usize,
    pub took: Duration,
    /// The message of the panic that ended it.
    pub failure: Option<String>,
}

/// Runs `test` in every order of its threads within `limit`, with fault `fault` planted.
pub fn walk(limit: Limit, fault: Option<&str>, test: impl Fn() + Send + Sync + 'static) -> Walked {
    let planted = fault.map(|name| {
        crate::faults::FAULTS
            .iter()
            .position(|fault| fault.name == name)
            .unwrap_or_else(|| panic!("no fault {name:?} in faults.rs"))
    });
    walk_as(limit, planted, false, &Arc::new(test))
}

/// [`walk`], with `barriers` also in both orders of each two full barriers.
fn walk_as(
    limit: Limit,
    planted: Option<usize>,
    barriers: bool,
    test: &Arc<impl Fn() + Send + Sync + 'static>,
) -> Walked {
    let how = How {
        limit,
        planted,
        barriers,
        note: false,
    };
    let (walked, _) = walk_in_child(how, test);
    println!(
        "{} orders in {:.2?}, {}{}: {}",
        walked.orders,
        walked.took,
        planted.map_or("as shipped", |nr| crate::faults::FAULTS[nr].name),
        if barriers { ", orders of barriers" } else { "" },
        walked.failure.as_deref().unwrap_or("nothing found")
    );
    if walked.failure.is_some() && (planted.is_none() || std::env::var_os("ORDERS_STEPS").is_some())
    {
        // The same walk again up to that order, now with its steps.
        println!("{}", walk_in_child(How { note: true, ..how }, test).1);
    }
    walked
}

#[derive(Clone, Copy)]
struct How {
    limit: Limit,
    planted: Option<usize>,
    barriers: bool,
    /// Notes the steps of an order.
    note: bool,
}

/// The walk has a process of its own. The first panic ends it there: unwinding would run the
/// destructors of all threads of the order at once, outside of it. The shipped statics are its
/// own, too, so tests may run side by side.
fn walk_in_child(how: How, test: &Arc<impl Fn() + Send + Sync + 'static>) -> (Walked, String) {
    let started = Instant::now();
    let (mut report, write) = std::io::pipe().expect("a pipe");
    // SAFETY: the child uses only the calling thread, and leaves by `_exit`.
    let child = unsafe { libc::fork() };
    assert!(child >= 0, "fork: {}", std::io::Error::last_os_error());
    if child == 0 {
        drop(report);
        orders(how, Arc::clone(test), write);
    }
    drop(write);
    let mut text = String::new();
    report.read_to_string(&mut text).expect("a report");
    let mut status = 0;
    // SAFETY: the child is this function's own.
    assert_eq!(unsafe { libc::waitpid(child, &raw mut status, 0) }, child);
    let mut parts = text.splitn(3, SEPARATOR);
    let orders = parts
        .next()
        .and_then(|orders| orders.parse().ok())
        .unwrap_or(0);
    let failure = match parts.next() {
        Some("") => None,
        Some(failure) => Some(failure.to_owned()),
        None => Some(format!("the walk died, wait status {status}")),
    };
    let walked = Walked {
        orders,
        took: started.elapsed(),
        failure,
    };
    (walked, parts.next().unwrap_or_default().to_owned())
}

const SEPARATOR: char = '\u{1e}';

fn orders(
    how: How,
    test: Arc<impl Fn() + Send + Sync + 'static>,
    mut report: std::io::PipeWriter,
) -> ! {
    static ORDERS: StdU32 = StdU32::new(0);
    let panics = report.try_clone().expect("a pipe");
    std::panic::set_hook(Box::new(move |panic| {
        let text = panic.payload_as_str().unwrap_or("a panic without text");
        let at = panic
            .location()
            .map(ToString::to_string)
            .unwrap_or_default();
        let orders = ORDERS.load(std::sync::atomic::Ordering::Relaxed);
        let thread = WALK.with(|walk| walk.last_thread.get());
        let steps = WALK.with(|walk| walk.steps.take()).join("\n");
        // A report that fails to arrive is one of a walk that died.
        drop(write!(
            &panics,
            "{orders}{SEPARATOR}thread {thread}: {} ({at}){SEPARATOR}{steps}",
            text.trim()
        ));
        // SAFETY: ends this child only.
        unsafe { libc::_exit(1) }
    }));
    WALK.with(|walk| {
        walk.planted.set(how.planted);
        walk.note.set(how.note);
        walk.walks_barriers.set(how.barriers);
        walk.language
            .set(std::env::var_os("ORDERS_LANGUAGE").is_some());
    });
    let mut builder = loom::model::Builder::new();
    // By hand: the same tests with more orders (a number) or with every order ("all").
    builder.preemption_bound = match std::env::var("ORDERS_PREEMPTIONS") {
        Ok(more) if more == "all" => None,
        Ok(more) => Some(
            more.parse()
                .expect("ORDERS_PREEMPTIONS: a number or \"all\""),
        ),
        Err(_) => how.limit,
    };
    builder.max_branches = 20_000;
    builder.check(move || {
        let order = ORDERS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        WALK.with(|walk| {
            walk.order.set(order);
            walk.steps.borrow_mut().clear();
            walk.mode.set(Mode::Setup);
        });
        test();
        end_of_order();
    });
    let orders = ORDERS.load(std::sync::atomic::Ordering::Relaxed);
    drop(write!(report, "{orders}{SEPARATOR}{SEPARATOR}"));
    // SAFETY: ends this child only.
    unsafe { libc::_exit(0) }
}

/// A walk of threads that meet has hundreds of orders at least. The number changes with every atomic
/// operation that the shipped code gains or loses, so nothing closer is asked for.
const THREADS_MEET: usize = 100;

/// The shipped code holds in every order.
///
/// loom takes full barriers in the order in which they come, and each sees all that was done before
/// the last one. It does not look for the other order of two of them, and what one thread sees by
/// luck of that order may be a value that nothing else orders. So a second walk has a write to one
/// atomic in front of each barrier. That makes many more orders: its limit is a low one.
pub fn holds(limit: Limit, test: impl Fn() + Send + Sync + 'static) {
    let test = Arc::new(test);
    let walked = walk_as(limit, None, false, &test);
    let barriers = walk_as(Some(2), None, true, &test);
    for walked in [&walked, &barriers] {
        if let Some(failure) = &walked.failure {
            panic!("order {}: {failure}", walked.orders);
        }
    }
    assert!(
        walked.orders >= THREADS_MEET,
        "only {} orders: do the threads still meet?",
        walked.orders
    );
}

/// The walk finds `fault`, by a failure whose text has `expected` in it.
pub fn finds(limit: Limit, fault: &str, expected: &str, test: impl Fn() + Send + Sync + 'static) {
    let walked = walk(limit, Some(fault), test);
    let failure = walked
        .failure
        .unwrap_or_else(|| panic!("{fault}: not found in {} orders", walked.orders));
    assert!(failure.contains(expected), "{fault}: found as {failure:?}");
}

/// A block that lives until the end of the order.
pub fn alloc_block(size: usize) -> *mut c_void {
    let layout = Layout::from_size_align(size.max(1), 128).unwrap();
    // SAFETY: the size is not zero.
    let block = unsafe { std::alloc::alloc_zeroed(layout) };
    WALK.with(|walk| walk.blocks.borrow_mut().push((block, layout)));
    block.cast()
}

/// `malloc`.
pub unsafe fn malloc(size: usize) -> *mut c_void {
    alloc_block(size)
}

/// `pthread_setspecific` of a key that is only there for its destructor.
pub unsafe fn pthread_setspecific(_key: libc::pthread_key_t, _value: *const c_void) -> i32 {
    0
}

/// `std::thread::LocalKey`: one value for each thread of an order.
pub struct LocalKey<T: 'static> {
    pub init: fn() -> T,
}

impl<T: 'static> LocalKey<T> {
    pub fn with<R>(&'static self, f: impl FnOnce(&T) -> R) -> R {
        unsafe fn drop_value<T>(value: *mut u8) {
            // SAFETY: `value` is the box made below.
            drop(unsafe { Box::from_raw(value.cast::<T>()) });
        }
        let key = (std::ptr::from_ref(self).addr(), me());
        let value = WALK.with(|walk| {
            walk.locals
                .borrow_mut()
                .entry(key)
                .or_insert_with(|| {
                    (
                        Box::into_raw(Box::new((self.init)())).cast(),
                        drop_value::<T>,
                    )
                })
                .0
        });
        // SAFETY: made above for this key and type; it lives until the end of the order.
        f(unsafe { &*value.cast::<T>() })
    }
}

impl<T: Copy> LocalKey<Cell<T>> {
    pub fn get(&'static self) -> T {
        self.with(Cell::get)
    }
    pub fn set(&'static self, value: T) {
        self.with(|cell| cell.set(value));
    }
}

#[macro_export]
macro_rules! model_thread_local {
    ($($(#[$attribute:meta])* $visibility:vis static $name:ident: $type:ty = const { $value:expr };)*) => {$(
        $(#[$attribute])*
        $visibility static $name: $crate::model::LocalKey<$type> =
            $crate::model::LocalKey { init: || $value };
    )*};
}

/// `rustix::thread::futex`.
pub mod futex {
    use super::{Mode, WALK, Waiter, atomic, mode};
    use std::sync::atomic::Ordering;

    /// `rustix::io::Errno`.
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub struct Errno(i32);
    impl Errno {
        pub const AGAIN: Self = Self(libc::EAGAIN);
        pub const INTR: Self = Self(libc::EINTR);
        pub const FAULT: Self = Self(libc::EFAULT);
        pub const TIMEDOUT: Self = Self(libc::ETIMEDOUT);
        pub fn raw_os_error(self) -> i32 {
            self.0
        }
    }
    impl std::fmt::Display for Errno {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "errno {}", self.0)
        }
    }
    impl From<Errno> for std::io::Error {
        fn from(error: Errno) -> Self {
            Self::from_raw_os_error(error.0)
        }
    }

    pub struct Flags;
    impl Flags {
        pub const PRIVATE: Self = Self;
    }
    #[expect(dead_code, reason = "a timeout is given and never reached")]
    pub struct Timespec {
        pub tv_sec: i64,
        pub tv_nsec: i64,
    }

    /// The lock of the kernel's hash bucket: a wait and a wake of one word have an order.
    fn bucket() {
        let bucket = WALK.with(|walk| walk.bucket.get()).expect("a walk runs");
        bucket.fetch_add(1, Ordering::Relaxed);
    }

    /// `FUTEX_WAIT`. No time passes in a walk, so a timeout is never reached.
    pub fn wait(
        word: &atomic::AtomicU32,
        _: Flags,
        value: u32,
        _: Option<&Timespec>,
    ) -> Result<(), Errno> {
        if mode() != Mode::Threads {
            let other = WALK.with(|walk| walk.meanwhile.borrow_mut().pop_front());
            other.expect("nobody left to wake the setup of a test")();
            return Ok(());
        }
        bucket();
        // The kernel's read is of the last value. Nothing runs between it and the enqueueing.
        if word.fetch_or(0, Ordering::Relaxed) != value {
            return Err(Errno::AGAIN);
        }
        let ticket = WALK.with(|walk| {
            let ticket = walk.tickets.get();
            walk.tickets.set(ticket + 1);
            walk.waiters.borrow_mut().push(Waiter {
                word: std::ptr::from_ref(word).addr(),
                thread: loom::thread::current(),
                ticket,
            });
            ticket
        });
        while WALK.with(|walk| walk.waiters.borrow().iter().any(|w| w.ticket == ticket)) {
            loom::thread::park();
        }
        Ok(())
    }

    /// `FUTEX_WAKE`.
    ///
    /// The waiter goes on with all that the waker did before, more than a kernel promises: a walk
    /// says nothing about code that would need that.
    pub fn wake(word: &atomic::AtomicU32, _: Flags, count: u32) -> Result<usize, Errno> {
        if mode() != Mode::Threads {
            return Ok(0);
        }
        bucket();
        let mut woken = 0;
        while woken < count as usize {
            let waiter = WALK.with(|walk| {
                let mut waiters = walk.waiters.borrow_mut();
                let first = waiters
                    .iter()
                    .position(|w| w.word == std::ptr::from_ref(word).addr())?;
                Some(waiters.remove(first))
            });
            let Some(waiter) = waiter else { break };
            waiter.thread.unpark();
            woken += 1;
        }
        Ok(woken)
    }
}

/// The text of a barrier that a walk cannot judge.
pub const LOAD_BARRIER: &str =
    "a load barrier after a store that another thread's release precedes";

/// A walk has each store as a swap. A full barrier behind it is then what it is on a processor. A
/// barrier for loads would do as much here, but there it leaves the store behind later loads
/// (tools/litmus/event_reset-load_fence_only), so the walk ends.
#[track_caller]
fn full_barrier_or(order: Ordering) {
    let replaced = WALK.with(|walk| walk.replaced.borrow().contains(&me()));
    if replaced && order == Ordering::SeqCst {
        WALK.with(|walk| walk.replaced.borrow_mut().remove(&me()));
    } else if replaced && order != Ordering::Release {
        panic!("{LOAD_BARRIER}");
    }
}

/// `fence(SeqCst)`, of the source or of a processor.
#[track_caller]
fn full_barrier() {
    full_barrier_or(Ordering::SeqCst);
    let me = me();
    WALK.with(|walk| {
        walk.swapped.borrow_mut().remove(&me);
        if walk.walks_barriers.get() {
            // The atomic of the futex calls: they are no part of what this looks for.
            let bucket = walk.bucket.get();
            bucket.expect("a walk runs").store(0, Ordering::Relaxed);
        }
    });
    loom::sync::atomic::fence(Ordering::SeqCst);
}

/// Before a load that acquires, also that of a read-modify-write; and before the atomic is asked for
/// its earlier loads ([`Slot::before_write`]). A read-modify-write that acquired and released comes
/// before such a load on every supported processor; in the language it does not
/// (tools/litmus/scheduler_poke*, c11_scheduler_poke-*). A relaxed load after it gets nothing: it may
/// overtake it where the processor has no atomic instructions of ARMv8.1
/// (scheduler_poke_llsc-relaxed_load).
#[track_caller]
fn before_acquire(order: Ordering) {
    if acquires(order) && WALK.with(|walk| walk.swapped.borrow().contains(&me())) {
        full_barrier();
    }
}

fn acquires(order: Ordering) -> bool {
    matches!(
        order,
        Ordering::Acquire | Ordering::AcqRel | Ordering::SeqCst
    )
}

macro_rules! loom_atomics {
    ($($name:ident $int:ty,)*) => {
        enum LoomAtomic {
            $($name(loom::sync::atomic::$name),)*
        }

        /// `std::sync::atomic`.
        #[expect(dead_code, reason = "every type has the methods of the shipped sources")]
        pub mod atomic {
            use super::{LoomAtomic, Mode, Slot, WALK, mode};
            use std::cell::{Cell, OnceCell, RefCell};
            pub use std::sync::atomic::Ordering;

            /// A fence orders nothing while there is one thread.
            #[track_caller]
            pub fn fence(ordering: Ordering) {
                if mode() == Mode::Threads {
                    if ordering == Ordering::SeqCst {
                        super::full_barrier();
                    } else {
                        super::full_barrier_or(ordering);
                        loom::sync::atomic::fence(ordering);
                    }
                    super::step(0, format_args!("fence {ordering:?}"), &());
                }
            }
            /// A read-modify-write: `walked` does it, and it has written if `wrote` says so.
            #[track_caller]
            fn swap<R>(
                order: Ordering,
                walked: impl FnOnce() -> R,
                wrote: impl FnOnce(&R) -> bool,
            ) -> R {
                let result = walked();
                if matches!(order, Ordering::AcqRel | Ordering::SeqCst)
                    && wrote(&result)
                    && !WALK.with(|walk| walk.language.get())
                {
                    let me = super::me();
                    WALK.with(|walk| walk.swapped.borrow_mut().insert(me));
                }
                result
            }
            /// The body of a spin. Its rounds are counted, so it needs no yield, after which loom
            /// would let the thread see no old value.
            pub fn compiler_fence(_: Ordering) {}

            $(
                /// The value of the last order it was used in is in that order's slot.
                pub struct $name {
                    first: Cell<$int>,
                    order: Cell<u32>,
                    slot: Cell<u32>,
                }
                // SAFETY: all threads of a walk are one OS thread.
                unsafe impl Sync for $name {}
                impl std::fmt::Debug for $name {
                    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                        f.write_str(stringify!($name))
                    }
                }
                impl $name {
                    pub const fn new(first: $int) -> Self {
                        Self { first: Cell::new(first), order: Cell::new(0), slot: Cell::new(0) }
                    }
                    fn slot(&self) -> &Slot {
                        let slot = WALK.with(|walk| {
                            let mut slots = walk.slots.borrow_mut();
                            if self.order.get() != walk.order.get() {
                                self.order.set(walk.order.get());
                                self.slot.set(slots.len() as u32);
                                slots.push(Box::new(Slot {
                                    plain: Cell::new(self.first.get() as u64),
                                    make: |value| {
                                        LoomAtomic::$name(loom::sync::atomic::$name::new(value as $int))
                                    },
                                    loom: OnceCell::new(),
                                    released_by: Cell::new(None),
                                    loaded_by: RefCell::new(Vec::new()),
                                    turns: OnceCell::new(),
                                }));
                            }
                            &raw const *slots[self.slot.get() as usize]
                        });
                        // SAFETY: a slot lives until the end of the order.
                        unsafe { &*slot }
                    }
                    #[track_caller]
                    fn on<R: std::fmt::Debug>(
                        &self,
                        step: std::fmt::Arguments<'_>,
                        writes: Option<Ordering>,
                        plain: impl FnOnce(&Cell<$int>) -> R,
                        walked: impl FnOnce(&loom::sync::atomic::$name) -> R,
                    ) -> R {
                        let slot = self.slot();
                        if mode() == Mode::Threads {
                            let atomic = slot.loom.get_or_init(|| (slot.make)(slot.plain.get()));
                            let LoomAtomic::$name(atomic) = atomic else { unreachable!() };
                            if writes.is_some() {
                                slot.before_write();
                            } else {
                                slot.before_load();
                            }
                            let result = walked(atomic);
                            if let Some(order) = writes {
                                slot.written(order);
                            }
                            super::step(self.slot.get(), step, &result);
                            result
                        } else {
                            let value = Cell::new(slot.plain.get() as $int);
                            let result = plain(&value);
                            slot.plain.set(value.get() as u64);
                            result
                        }
                    }
                    fn replaces(&self) {
                        let released_by = self.slot().released_by.get();
                        if released_by.is_some_and(|thread| thread != super::me()) {
                            WALK.with(|walk| walk.replaced.borrow_mut().insert(super::me()));
                        }
                    }
                    #[track_caller]
                    pub fn load(&self, order: Ordering) -> $int {
                        super::before_acquire(order);
                        self.on(format_args!("load {order:?}"), None, Cell::get, |a| a.load(order))
                    }
                    #[track_caller]
                    pub fn store(&self, value: $int, order: Ordering) {
                        self.on(format_args!("store {value} {order:?}"), Some(order), |v| v.set(value), |a| {
                            if WALK.with(|walk| walk.language.get()) {
                                return a.store(value, order);
                            }
                            // The value that this one replaces is ordered before it on every
                            // supported processor, with all that was done before a release of
                            // it; the language orders them only when the replacing store reads
                            // (tools/litmus/event_reset, c11_event_reset-*).
                            self.replaces();
                            a.swap(value, if order == Ordering::Relaxed { order } else { Ordering::Release });
                        })
                    }
                    #[track_caller]
                    pub fn swap(&self, value: $int, order: Ordering) -> $int {
                        super::before_acquire(order);
                        self.on(format_args!("swap {value} {order:?}"), Some(order), |v| v.replace(value), |a| swap(order, || a.swap(value, order), |_| true))
                    }
                    #[track_caller]
                    pub fn compare_exchange(
                        &self,
                        old: $int,
                        new: $int,
                        success: Ordering,
                        failure: Ordering,
                    ) -> Result<$int, $int> {
                        super::before_acquire(success);
                        self.on(
                            format_args!("compare_exchange {old} {new} {success:?}"),
                            // Counts as a releasing write below, if it is one.
                            Some(Ordering::Relaxed),
                            |v| if v.get() == old { Ok(v.replace(new)) } else { Err(v.get()) },
                            |a| {
                                let exchange = || a.compare_exchange(old, new, success, failure);
                                let result = swap(success, exchange, Result::is_ok);
                                if result.is_ok() {
                                    self.slot().written(success);
                                }
                                result
                            },
                        )
                    }
                    /// Never fails by itself: such a failure leads to another round of a loop.
                    #[track_caller]
                    pub fn compare_exchange_weak(
                        &self,
                        old: $int,
                        new: $int,
                        success: Ordering,
                        failure: Ordering,
                    ) -> Result<$int, $int> {
                        self.compare_exchange(old, new, success, failure)
                    }
                    #[track_caller]
                    pub fn fetch_add(&self, value: $int, order: Ordering) -> $int {
                        super::before_acquire(order);
                        self.on(format_args!("fetch_add {value} {order:?}"), Some(order), |v| v.replace(v.get().wrapping_add(value)), |a| swap(order, || a.fetch_add(value, order), |_| true))
                    }
                    #[track_caller]
                    pub fn fetch_sub(&self, value: $int, order: Ordering) -> $int {
                        super::before_acquire(order);
                        self.on(format_args!("fetch_sub {value} {order:?}"), Some(order), |v| v.replace(v.get().wrapping_sub(value)), |a| swap(order, || a.fetch_sub(value, order), |_| true))
                    }
                    #[track_caller]
                    pub fn fetch_and(&self, value: $int, order: Ordering) -> $int {
                        super::before_acquire(order);
                        self.on(format_args!("fetch_and {value} {order:?}"), Some(order), |v| v.replace(v.get() & value), |a| swap(order, || a.fetch_and(value, order), |_| true))
                    }
                    #[track_caller]
                    pub fn fetch_or(&self, value: $int, order: Ordering) -> $int {
                        super::before_acquire(order);
                        self.on(format_args!("fetch_or {value} {order:?}"), Some(order), |v| v.replace(v.get() | value), |a| swap(order, || a.fetch_or(value, order), |_| true))
                    }
                    pub fn get_mut(&mut self) -> &mut $int {
                        self.first.set(self.load(Ordering::Relaxed));
                        self.order.set(0);
                        self.first.get_mut()
                    }
                }
            )*

            #[derive(Debug)]
            pub struct AtomicBool(AtomicU32);
            impl AtomicBool {
                pub const fn new(value: bool) -> Self {
                    Self(AtomicU32::new(value as u32))
                }
                pub fn load(&self, order: Ordering) -> bool {
                    self.0.load(order) != 0
                }
                pub fn store(&self, value: bool, order: Ordering) {
                    self.0.store(value.into(), order);
                }
                pub fn compare_exchange(
                    &self,
                    old: bool,
                    new: bool,
                    success: Ordering,
                    failure: Ordering,
                ) -> Result<bool, bool> {
                    self.0
                        .compare_exchange(old.into(), new.into(), success, failure)
                        .map(|old| old != 0)
                        .map_err(|now| now != 0)
                }
                pub fn swap(&self, value: bool, order: Ordering) -> bool {
                    self.0.swap(value.into(), order) != 0
                }
            }
            /// A pointer is walked as its address.
            pub struct AtomicPtr<T> {
                first: *mut T,
                address: AtomicUsize,
            }
            // SAFETY: as for the integers above; the pointer is only handed out.
            unsafe impl<T> Sync for AtomicPtr<T> {}
            // SAFETY: as for `Sync`.
            unsafe impl<T> Send for AtomicPtr<T> {}
            impl<T> std::fmt::Debug for AtomicPtr<T> {
                fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("AtomicPtr")
                }
            }
            impl<T> Default for AtomicPtr<T> {
                fn default() -> Self {
                    Self::new(std::ptr::null_mut())
                }
            }
            impl<T> AtomicPtr<T> {
                pub const fn new(first: *mut T) -> Self {
                    Self { first, address: AtomicUsize::new(0) }
                }
                /// A plain pointer that the runtime also reads as an atomic one: not walked.
                pub unsafe fn from_ptr<'a>(pointer: *mut *mut T) -> &'a PlainPtr<T> {
                    // SAFETY: the caller's; `PlainPtr` is a transparent cell.
                    unsafe { &*pointer.cast() }
                }
                fn address(&self) -> &AtomicUsize {
                    if self.address.order.get() != WALK.with(|walk| walk.order.get()) {
                        self.address.first.set(self.first.expose_provenance());
                    }
                    &self.address
                }
                #[track_caller]
                pub fn load(&self, order: Ordering) -> *mut T {
                    std::ptr::with_exposed_provenance_mut(self.address().load(order))
                }
                #[track_caller]
                pub fn store(&self, value: *mut T, order: Ordering) {
                    self.address().store(value.expose_provenance(), order);
                }
                #[track_caller]
                pub fn swap(&self, value: *mut T, order: Ordering) -> *mut T {
                    std::ptr::with_exposed_provenance_mut(
                        self.address().swap(value.expose_provenance(), order),
                    )
                }
                #[track_caller]
                pub fn compare_exchange(
                    &self,
                    old: *mut T,
                    new: *mut T,
                    success: Ordering,
                    failure: Ordering,
                ) -> Result<*mut T, *mut T> {
                    self.address()
                        .compare_exchange(
                            old.expose_provenance(),
                            new.expose_provenance(),
                            success,
                            failure,
                        )
                        .map(std::ptr::with_exposed_provenance_mut)
                        .map_err(std::ptr::with_exposed_provenance_mut)
                }
                #[track_caller]
                pub fn compare_exchange_weak(
                    &self,
                    old: *mut T,
                    new: *mut T,
                    success: Ordering,
                    failure: Ordering,
                ) -> Result<*mut T, *mut T> {
                    self.compare_exchange(old, new, success, failure)
                }
                pub fn get_mut(&mut self) -> &mut *mut T {
                    self.first = self.load(Ordering::Relaxed);
                    self.address.order.set(0);
                    &mut self.first
                }
            }
            #[repr(transparent)]
            pub struct PlainPtr<T>(Cell<*mut T>);
            impl<T> PlainPtr<T> {
                pub fn load(&self, _: Ordering) -> *mut T {
                    self.0.get()
                }
                pub fn store(&self, value: *mut T, _: Ordering) {
                    self.0.set(value);
                }
            }

            #[derive(Debug)]
            pub struct AtomicU8(AtomicU32);
            impl AtomicU8 {
                pub const fn new(value: u8) -> Self {
                    Self(AtomicU32::new(value as u32))
                }
                pub fn load(&self, order: Ordering) -> u8 {
                    self.0.load(order) as u8
                }
                pub fn store(&self, value: u8, order: Ordering) {
                    self.0.store(value.into(), order);
                }
            }
        }
    };
}

loom_atomics! {
    AtomicU16 u16,
    AtomicU32 u32,
    AtomicU64 u64,
    AtomicI32 i32,
    AtomicI64 i64,
    AtomicUsize usize,
    AtomicIsize isize,
}

/// Plain memory that threads share. loom reports two accesses, one of them a write, that nothing
/// orders, also in an order in which they do not meet; and nobody may use it after its release.
pub struct Memory(loom::cell::UnsafeCell<bool>);

impl Memory {
    /// Made in the setup, or by the thread that publishes it.
    pub fn new() -> Self {
        Self(loom::cell::UnsafeCell::new(true))
    }
    #[track_caller]
    pub fn read(&self) {
        step(0, format_args!("read of the object"), &());
        // SAFETY: loom checks that no write is concurrent.
        self.0
            .with(|live| assert!(unsafe { *live }, "read after the release"));
    }
    #[track_caller]
    pub fn write(&self) {
        step(0, format_args!("write of the object"), &());
        // SAFETY: as for `read`, for any access.
        self.0
            .with_mut(|live| assert!(unsafe { *live }, "written after the release"));
    }
    #[track_caller]
    pub fn release(&self) {
        step(0, format_args!("release of the object"), &());
        // SAFETY: as for `write`.
        self.0.with_mut(|live| unsafe {
            assert!(*live, "released twice");
            *live = false;
        });
    }
}

/// Two words with their first values.
fn words() -> &'static [atomic::AtomicU32; 2] {
    let words: &[_; 2] = Box::leak(Box::new([const { atomic::AtomicU32::new(0) }; 2]));
    for word in words {
        word.load(Ordering::Relaxed);
    }
    words
}

/// Each of two threads swaps its word and looks at the word of the other.
fn swap_and_look(look: Ordering) -> Walked {
    walk(None, None, move || {
        let [one, other] = words();
        start();
        let seen: &'static Cell<u32> = Box::leak(Box::new(Cell::new(0)));
        let thread = spawn(1, move || {
            other.swap(1, Ordering::SeqCst);
            seen.set(one.load(look));
        });
        one.swap(1, Ordering::SeqCst);
        let here = other.load(look);
        thread.join().unwrap();
        assert!(here + seen.get() > 0, "both old");
    })
}

/// What every supported processor promises, and what only those with ARMv8.1 do.
#[test]
fn a_swap_comes_before_an_acquiring_load_but_not_before_a_relaxed_one() {
    assert_eq!(swap_and_look(Ordering::Acquire).failure, None);
    let relaxed = swap_and_look(Ordering::Relaxed).failure;
    assert!(relaxed.is_some_and(|failure| failure.contains("both old")));
}

/// Swaps of different words order nothing between two threads.
#[test]
fn a_swap_of_another_word_does_not_hide_a_race() {
    let walked = walk(None, None, || {
        let [one, other] = words();
        let object: &'static Memory = Box::leak(Box::new(Memory::new()));
        start();
        let reader = spawn(1, || {
            other.swap(1, Ordering::SeqCst);
            object.read();
        });
        object.write();
        one.swap(1, Ordering::SeqCst);
        reader.join().unwrap();
    });
    assert!(
        walked
            .failure
            .is_some_and(|failure| failure.contains(CONCURRENT))
    );
}

/// The reader has a barrier, but in front of its relaxed load and not behind it.
#[test]
fn the_other_order_of_two_barriers_shows_a_race() {
    let test = Arc::new(|| {
        let [flag, _] = words();
        let object: &'static Memory = Box::leak(Box::new(Memory::new()));
        start();
        let reader = spawn(1, || {
            atomic::fence(Ordering::SeqCst);
            if flag.load(Ordering::Relaxed) == 1 {
                object.read();
            }
        });
        object.write();
        atomic::fence(Ordering::SeqCst);
        flag.store(1, Ordering::Relaxed);
        reader.join().unwrap();
    });
    let failure = walk_as(None, None, true, &test).failure;
    assert!(failure.is_some_and(|failure| failure.contains(CONCURRENT)));
}

/// loom alone does not walk the order in which the exchange is between the two loads.
#[test]
fn a_write_after_a_load_of_its_own_comes_between_two_loads() {
    let walked = walk(None, None, || {
        let word: &'static atomic::AtomicU32 = Box::leak(Box::new(atomic::AtomicU32::new(0)));
        word.load(Ordering::Relaxed);
        start();
        let writer = spawn(1, || {
            let old = word.load(Ordering::Relaxed);
            word.compare_exchange(old, 1, Ordering::Relaxed, Ordering::Relaxed)
                .unwrap();
        });
        let loads = [(); 2].map(|()| word.load(Ordering::Relaxed));
        writer.join().unwrap();
        assert_ne!(loads, [0, 1], "between");
    });
    assert!(
        walked
            .failure
            .is_some_and(|failure| failure.contains("between"))
    );
}
