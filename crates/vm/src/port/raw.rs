//! Raw port operations with an exact ERTS descriptor or data-word owner.
// Port of erts/emulator/beam/erl_port.h, erl_port_task.c, erl_bif_port.c and
// erts/emulator/sys/unix/sys_drivers.c, OTP-29.1.1.

use rustix::fd::AsFd;
use std::alloc::Layout;
use std::cell::UnsafeCell;
use std::ffi::CStr;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::Arc;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_sched::Scheduler;
use arinsal_term::{HeapAlloc, Term, TermError, copy_struct};

use crate::Process;

use super::{PortDataBlock, PortHandle};

/// A port table slot holds the address of the port, and owns its initial reference.
// Port of erts/emulator/beam/erl_ptab.h (erts_ptab_pix2intptr_ddrb), OTP-29.1.1.
#[derive(Default)]
pub(super) struct PortSlot(AtomicPtr<PortHandle>);

impl PortSlot {
    pub(super) fn occupied(&self) -> bool {
        !self.0.load(Ordering::Acquire).is_null()
    }

    pub(super) fn publish(&self, port: Arc<PortHandle>) {
        let ptr = Arc::into_raw(port).cast_mut();
        debug_assert!(!self.occupied());
        self.0.store(ptr, Ordering::Release);
    }

    pub(super) fn with<R>(&self, f: impl FnOnce(&PortHandle) -> R) -> Option<R> {
        self.with_ptr(|port| port.map(f))
    }

    pub(super) fn with_ptr<R>(&self, f: impl FnOnce(Option<&PortHandle>) -> R) -> R {
        let ptr = self.0.load(Ordering::Acquire);
        // SAFETY: Each caller either holds the table lock or delays thread progress.
        // Port task cleanup hands the slot's reference to a later op after unpublishing it.
        f(unsafe { ptr.as_ref() })
    }

    pub(super) fn unpublish(&self, port: &PortHandle) {
        debug_assert_eq!(
            self.0.load(Ordering::Relaxed).cast_const(),
            std::ptr::from_ref(port)
        );
        // The reference survives unpublication; begin_port_cleanup hands it to release_port.
        self.0.store(std::ptr::null_mut(), Ordering::Release);
    }
}

impl Drop for PortSlot {
    fn drop(&mut self) {
        let ptr = *self.0.get_mut();
        if !ptr.is_null() {
            // SAFETY: The slot is exclusively owned and still holds its published reference.
            unsafe { Arc::decrement_strong_count(ptr) };
        }
    }
}

/// `Port.common.u.release`, used after the port has been removed from the table.
#[derive(Default)]
pub(super) struct PortRelease(UnsafeCell<arinsal_sched::ErtsThrPrgrLaterOp>);

// SAFETY: The port task's exit state gives one caller ownership of its release node.
unsafe impl Sync for PortRelease {}

// Port of erts/emulator/beam/erl_port_task.c (begin_port_cleanup), OTP-29.1.1.
pub(super) fn schedule_release_port(port: &PortHandle) {
    port.scheduler.erts_schedule_thr_prgr_later_op(
        release_port,
        std::ptr::from_ref(port).cast_mut().cast(),
        port.release.0.get(),
    );
}

// Port of erts/emulator/beam/erl_port_task.c (release_port), OTP-29.1.1.
fn release_port(port: *mut ()) {
    // SAFETY: The table's reference was transferred to this later op exactly once.
    unsafe { Arc::decrement_strong_count(port.cast::<PortHandle>()) };
}

// Port of erts/emulator/beam/erl_port_task.c (erts_port_task_schedule), OTP-29.1.1.
pub(super) fn enqueue_port(scheduler: &Scheduler<Process>, port: &arinsal_drv::DriverPort) {
    // SAFETY: DriverPort::activate claimed IN_RUNQ. sched_free leaves the table's
    // reference live while IN_RUNQ or EXEC is set, even after the slot is cleared.
    scheduler.enqueue_port(unsafe { arinsal_drv::ports::raw::PortPtr::scheduled(port) });
}

/// The `Port` which contains `port`. Driver callbacks already borrow that allocation.
pub(super) fn port_handle(port: &arinsal_drv::DriverPort) -> &PortHandle {
    // SAFETY: All VM driver ports are constructed in make_driver_handle. The driver
    // half and PortHandle remain live together; only VM callbacks use this projection.
    unsafe { &*port.owner_ptr().cast::<PortHandle>() }
}

// Port of erts/emulator/beam/io.c:3784 (terminate_port), OTP-29.1.1.
pub(super) extern "C" fn release_and_flush_exit(port: &arinsal_drv::DriverPort) -> ! {
    // SAFETY: terminate_port owns the port lock. The VM exits here, and the C ABI
    // prevents unwinding back to the outstanding guard.
    unsafe { arinsal_drv::ports::raw::release_for_exit(port) };
    crate::erl_init::erts_flush_exit()
}

// Port of erts/emulator/beam/io.c:781 (driver_create_port), OTP-29.1.1.
pub(super) fn publish_created_port(
    creator: &arinsal_drv::DriverPort,
    port: &arinsal_drv::PortRef,
    publish: impl FnOnce() -> Option<arinsal_drv::PortRef>,
) -> Option<arinsal_drv::PortRef> {
    // SAFETY: Called by driver_create_port inside the creator's locked callback, with
    // a child just allocated from the creator's driver.
    unsafe { creator.publish_created_port(port, publish) }
}

/// `erts_port_inc_refc` for callers which retain a port beyond the lookup or callback.
pub(super) fn inc_refc(port: &PortHandle) -> Arc<PortHandle> {
    let ptr = std::ptr::from_ref(port);
    // SAFETY: All PortHandles are allocated by Arc::new_cyclic. The caller already
    // borrows the live port, so its reference count stays live until this increment.
    unsafe {
        Arc::increment_strong_count(ptr);
        Arc::from_raw(ptr)
    }
}

/// Create an OTP-shaped port timer whose head retains the port receiver.
// Port of erts/emulator/beam/erl_hl_timer.c (erts_set_port_timer), OTP-29.1.1.
pub(super) fn start_port_timer(
    runtime: &'static crate::process::Runtime,
    ms: i64,
    owner: arinsal_drv::PortRef,
) -> u64 {
    let scheduler = runtime
        .scheduler()
        .expect("VM ports are created after scheduler startup");
    // SAFETY: make_driver_handle embeds DriverPort in its Arc<PortHandle> and initializes
    // DriverPort's self weak reference from that same allocation.
    let receiver = unsafe { arinsal_drv::PortTimerReceiver::new(owner) };
    scheduler.start_port_timer(ms, receiver)
}

// Port of erts/emulator/beam/erl_hl_timer.c (erts_read_port_timer), OTP-29.1.1.
pub(super) fn read_port_timer(runtime: &crate::process::Runtime, timer: u64) -> i64 {
    let scheduler = runtime
        .scheduler()
        .expect("VM ports are created after scheduler startup");
    // SAFETY: DriverPort::read_timer loads this pointer while holding its progress delay.
    unsafe { scheduler.read_port_timer(timer) }
}

/// `SET_CLOEXEC(fd)`: `fcntl(fd, F_SETFD, fcntl(fd, F_GETFD) | FD_CLOEXEC)`.
// Port of erts/emulator/sys/unix/erl_child_setup.c (`SET_CLOEXEC`), OTP-29.1.1.
pub(super) fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: `fd` is a live descriptor the caller still owns; F_GETFD only reads its flags.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is still live; F_SETFD writes the previous flags with FD_CLOEXEC set.
    let rc = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// `pipe()` with no close-on-exec: spawn_start's `ifd`/`ofd` must survive `exec`.
// Port of erts/emulator/sys/unix/sys_drivers.c (`spawn_start`), OTP-29.1.1.
pub(super) fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `pipe` writes two new descriptors into `fds` or returns -1.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors are live and uniquely owned by this function.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// `socket()` then `SET_CLOEXEC`.
// Port of erts/emulator/drivers/common/inet_drv.c (`sock_open`) and
// erts/emulator/sys/unix/erl_child_setup.c (`SET_CLOEXEC`), OTP-29.1.1.
pub(super) fn socket_cloexec(domain: i32, kind: i32, protocol: i32) -> io::Result<OwnedFd> {
    // SAFETY: `socket` returns a new descriptor or -1.
    let fd = unsafe { libc::socket(domain, kind, protocol) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a live descriptor this function still owns.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    set_cloexec(fd)?;
    Ok(owned)
}

/// `accept()` then `SET_CLOEXEC`.
// Port of erts/emulator/drivers/common/inet_drv.c (`sock_accept`) and
// erts/emulator/sys/unix/erl_child_setup.c (`SET_CLOEXEC`), OTP-29.1.1.
pub(super) fn accept_cloexec(fd: impl AsFd) -> io::Result<OwnedFd> {
    let listen = fd.as_fd().as_raw_fd();
    // SAFETY: `listen` is a listening socket; a null address buffer is valid for accept(2).
    let accepted = unsafe { libc::accept(listen, std::ptr::null_mut(), std::ptr::null_mut()) };
    if accepted < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `accepted` is a live descriptor this function still owns.
    let owned = unsafe { OwnedFd::from_raw_fd(accepted) };
    set_cloexec(accepted)?;
    Ok(owned)
}

/// `socketpair()` with no close-on-exec: forker_start creates the UDS before fork.
// Port of erts/emulator/sys/unix/sys_drivers.c (`forker_start`), OTP-29.1.1.
pub(super) fn socketpair(domain: i32, kind: i32, protocol: i32) -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: `socketpair` writes two new descriptors into `fds` or returns -1.
    if unsafe { libc::socketpair(domain, kind, protocol, fds.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: both descriptors are live and uniquely owned by this function.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

/// `fork`, then in the child `dup2` the UDS onto fd 3, `setsid`, `execv`.
// Port of erts/emulator/sys/unix/sys_drivers.c (`forker_start`), OTP-29.1.1.
pub(super) fn forker_fork_exec(
    executable: &CStr,
    helper_fd: RawFd,
    max_files: &CStr,
) -> io::Result<()> {
    let argv0 = c"erl_child_setup";
    // forker_start holds the CPU topology read lock around fork when called by a bound
    // scheduler; the child restores the inherited affinity before replacing its image.
    let binding = arinsal_sched::erts_sched_bind_atfork_prepare::<crate::Process>();
    // SAFETY: forker_start forks from the emulator; the child uses only async-signal-safe
    // calls (scheduler unbind, dup2, setsid, execv, _exit) before the image is replaced.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        let error = io::Error::last_os_error();
        arinsal_sched::erts_sched_bind_atfork_parent(binding);
        return Err(error);
    }
    if pid == 0 {
        arinsal_sched::erts_sched_bind_atfork_child(&binding);
        // SAFETY: this is the forked child; only async-signal-safe calls until execv/_exit.
        unsafe {
            if helper_fd != 3 && libc::dup2(helper_fd, 3) < 0 {
                libc::_exit(1);
            }
            libc::setsid();
            let argv: [*const libc::c_char; 3] =
                [argv0.as_ptr(), max_files.as_ptr(), std::ptr::null()];
            libc::execv(executable.as_ptr(), argv.as_ptr());
            libc::_exit(1);
        }
    }
    arinsal_sched::erts_sched_bind_atfork_parent(binding);
    Ok(())
}

/// `isatty(0) && isatty(1)` of forker_start's tty-mode write.
// Port of erts/emulator/sys/unix/sys_drivers.c (`forker_start`), OTP-29.1.1.
pub(super) fn stdio_is_tty() -> bool {
    // SAFETY: isatty only inspects stdin/stdout of this process.
    unsafe { libc::isatty(0) != 0 && libc::isatty(1) != 0 }
}

/// Write `sizeof(termios)` of stdin's mode to `fd`, as forker_start does for erl_child_setup.
// Port of erts/emulator/sys/unix/sys_drivers.c (`forker_start`), OTP-29.1.1.
pub(super) fn write_tty_mode(fd: RawFd) -> io::Result<()> {
    // SAFETY: termios is a C POD; zeroed is a valid bit pattern for tcgetattr to overwrite.
    let mut mode = unsafe { std::mem::zeroed::<libc::termios>() };
    // SAFETY: tcgetattr writes into the local `mode` from fd 0.
    if unsafe { libc::tcgetattr(0, &mut mode) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `mode` is a live local; the slice is its exact byte size and not mutated here.
    let bytes = unsafe {
        std::slice::from_raw_parts(
            (&raw const mode).cast::<u8>(),
            std::mem::size_of::<libc::termios>(),
        )
    };
    let mut pos = 0;
    while pos < bytes.len() {
        // SAFETY: `fd` is the forker UDS still in blocking mode; `bytes[pos..]` is readable.
        let n = unsafe { libc::write(fd, bytes[pos..].as_ptr().cast(), bytes.len() - pos) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted || err.kind() == io::ErrorKind::WouldBlock {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "erl_child_setup closed",
            ));
        }
        pos += n as usize;
    }
    Ok(())
}

/// `dup` then `SET_CLOEXEC`.
// Port of erts/emulator/sys/unix/sys_drivers.c (`spawn_start` `dup`) and
// erts/emulator/sys/unix/erl_child_setup.c (`SET_CLOEXEC`), OTP-29.1.1.
pub(super) fn duplicate_fd_cloexec(fd: RawFd) -> io::Result<OwnedFd> {
    // SAFETY: `dup` only reads `fd` and returns a new owned descriptor.
    let duplicate = unsafe { libc::dup(fd) };
    if duplicate < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `duplicate` is a live descriptor this function still owns.
    let owned = unsafe { OwnedFd::from_raw_fd(duplicate) };
    set_cloexec(duplicate)?;
    Ok(owned)
}

/// The atomic `prt->data` word: an immediate term or a pointer to its heap block.
pub(super) struct PortDataCell(AtomicU64);

impl PortDataCell {
    /// Create the cell with the port's initial immediate term.
    pub(super) const fn new(initial: u64) -> Self {
        Self(AtomicU64::new(initial))
    }

    /// Copy the current port data to the caller's process heap while the port-table lookup is
    /// protected by thread progress.
    // Port of erts/emulator/beam/erl_bif_port.c:743 (`port_get_data_1`), OTP-29.1.1.
    pub(super) fn copy_term(&self, heap: &mut impl HeapAlloc) -> Result<Term, TermError> {
        let word = self.0.load(Ordering::Acquire);
        if word == 0 {
            return Err(TermError::BadArg);
        }
        if word & 3 != 0 {
            return Term::from_immed_word(word).ok_or(TermError::BadArg);
        }
        let pointer = word as *const PortDataBlock;
        // SAFETY: `PortTable::lookup` keeps this lookup in its thread-progress
        // section. Writers atomically exchange the word and defer freeing the old block until
        // every such lookup has passed a later thread-progress point, as erts does for port data.
        let block = unsafe { &*pointer };
        copy_struct(block.term, heap, block.hsize)
    }

    /// Atomically replace the immediate or heap-block pointer, matching `erts_atomic_xchg_wb`.
    // Port of erts/emulator/beam/erl_bif_port.c:720 (`port_set_data_2`), OTP-29.1.1.
    pub(super) fn swap(&self, new_word: u64) -> u64 {
        self.0.swap(new_word, Ordering::AcqRel)
    }
}

/// Allocate the header and copied words together, as `ErtsPortDataHeap` does.
// Port of erts/emulator/beam/erl_bif_port.c:704-716 (`port_set_data_2`), OTP-29.1.1.
pub(super) fn new_data_word(term: Term, hsize: usize) -> Result<u64, TermError> {
    let (layout, words_offset) = Layout::new::<PortDataBlock>()
        .extend(Layout::array::<std::mem::MaybeUninit<u64>>(hsize).map_err(|_| TermError::BadArg)?)
        .map_err(|_| TermError::BadArg)?;
    let layout = layout.pad_to_align();
    let allocation_words = layout.size() / std::mem::size_of::<u64>();
    let mut allocation = AllocBlock::new(ErtsAlcType::PORT_DATA_HEAP, allocation_words)
        .expect("port data heap allocation failed");
    let base = allocation.as_mut_slice().as_mut_ptr().cast::<u8>();
    let block = base.cast::<PortDataBlock>();
    // SAFETY: the allocation is aligned and large enough for the header and `hsize` trailing words.
    unsafe {
        block.write(PortDataBlock {
            later_op: arinsal_sched::ErtsThrPrgrLaterOp::new(),
            term,
            hsize,
            _owners: arinsal_term::message::InlineHeapOwners::new(),
        });
    }
    // SAFETY: the computed offset lies within this allocation.
    let words = unsafe { base.add(words_offset) }.cast::<std::mem::MaybeUninit<u64>>();
    // SAFETY: `words` points to the trailing `hsize` slots in this live allocation.
    let words = unsafe { std::slice::from_raw_parts_mut(words, hsize) };
    // SAFETY: the owner header is exclusively borrowed while this block is being initialized.
    let owners = unsafe { &mut (*block)._owners };
    let copied = {
        let mut heap = arinsal_term::message::InlineHeapAlloc::new(words, owners);
        copy_struct(term, &mut heap, hsize)
    };
    match copied {
        Ok(copied) => {
            // SAFETY: this allocation remains exclusively owned until published in the atomic word.
            unsafe { (*block).term = copied };
            Ok(allocation.into_raw().as_ptr() as u64)
        }
        Err(error) => {
            // SAFETY: the header was initialized above; dropping it releases linked off-heap owners.
            unsafe { std::ptr::drop_in_place(block) };
            Err(error)
        }
    }
}

/// Release an old heap block after any thread that loaded its `prt->data` word has quiesced.
// Port of erts/emulator/beam/erl_bif_port.c:626-636 (`cleanup_old_port_data`) and
// erl_process.c (`erts_schedule_thr_prgr_later_cleanup_op`), OTP-29.1.1.
pub(super) fn retire_data(word: u64, scheduler: &Scheduler<Process>) {
    if word == 0 || word & 3 != 0 {
        return;
    }
    let pointer = word as *mut PortDataBlock;
    // SAFETY: the atomic exchange transferred ownership of this live block; `hsize` and the
    // later-op node are read before enqueue, and the block stays alive until `free_port_data_heap`.
    let (hsize, lop) = unsafe { ((*pointer).hsize, &raw mut (*pointer).later_op) };
    let (layout, _) = Layout::new::<PortDataBlock>()
        .extend(Layout::array::<std::mem::MaybeUninit<u64>>(hsize).expect("valid port heap size"))
        .expect("valid port data layout");
    let size = layout.pad_to_align().size();
    scheduler.erts_schedule_thr_prgr_later_cleanup_op(
        free_port_data_heap,
        pointer.cast(),
        lop,
        size,
    );
}

fn free_port_data_heap(data: *mut ()) {
    let pointer = data.cast::<PortDataBlock>();
    // SAFETY: this later op runs once after thread progress; `hsize` recovers the allocation.
    let hsize = unsafe { (*pointer).hsize };
    let (layout, _) = Layout::new::<PortDataBlock>()
        .extend(Layout::array::<std::mem::MaybeUninit<u64>>(hsize).expect("valid port heap size"))
        .expect("valid port data layout");
    let allocation_words = layout.pad_to_align().size() / std::mem::size_of::<u64>();
    // SAFETY: the exchange transferred this exact live ERTS allocation; thread progress
    // excludes readers.
    unsafe { std::ptr::drop_in_place(pointer) };
    // SAFETY: this non-null pointer and allocation type/word count identify the same live block.
    let allocation = unsafe {
        AllocBlock::from_raw(
            std::ptr::NonNull::new_unchecked(pointer.cast()),
            ErtsAlcType::PORT_DATA_HEAP,
            allocation_words,
        )
    };
    drop(allocation);
}
