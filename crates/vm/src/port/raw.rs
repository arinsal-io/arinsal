//! Raw port operations with an exact ERTS descriptor or data-word owner.
// Port of erts/emulator/beam/erl_port.h, erl_port_task.c, erl_bif_port.c and
// erts/emulator/sys/unix/sys_drivers.c, OTP-29.1.1.

use rustix::fd::AsFd;
use std::alloc::Layout;
use std::ffi::{CStr, c_void};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use arinsal_alloc::typed::{AllocBlock, ErtsAlcType};
use arinsal_term::ptab::ErtsPTabElementCommon;
use arinsal_term::{HeapAlloc, Term, TermError, copy_struct};

use super::{Port, PortDataBlock};

/// `erts_port_lookup_raw`: the port in `slot` when its `common.id` is `id`. The invalid element
/// has another id, so the compare rejects it before a `Port` is formed over it.
// Port of erts/emulator/beam/erl_port.h (erts_port_lookup_raw), OTP-29.1.1.
pub(super) fn port_slot_by_id(slot: &AtomicPtr<()>, id: Term) -> Option<Port> {
    let element = slot.load(Ordering::Acquire).cast::<ErtsPTabElementCommon>();
    // SAFETY: a non-null slot holds a port or the static invalid element; both start with an
    // `ErtsPTabElementCommon`, and the caller delays thread progress or holds the listing lock.
    let port = unsafe { element.as_ref() }
        .filter(|common| common.id.load(Ordering::Relaxed) == id.tagged_word());
    // SAFETY: publish_port transfers a PortRef to the table, which outlives the delay; an element
    // with this id is a port.
    port.map(|common| unsafe { Port::from_ptr(std::ptr::NonNull::from(common).cast()) })
}

/// `erts_pix2port`: convert the reserved table slot to NULL.
// Port of erts/emulator/beam/erl_port.h (erts_pix2port), OTP-29.1.1.
pub(super) fn erts_pix2port(slot: &AtomicPtr<()>) -> Option<Port> {
    let port = Port::from_drv_port(slot.load(Ordering::Acquire).cast())?;
    (port != Port::ERTS_PORT_LOCK_BUSY).then_some(port)
}

// Port of erts/emulator/beam/erl_port_task.c (begin_port_cleanup), OTP-29.1.1.
pub(super) fn schedule_release_port(port: Port) {
    let ptr = port.as_ptr();
    // erts: "We might not be a scheduler, eg. traceing to port we are sys_msg_dispatcher".
    if crate::erl_process::sched_data_key::erts_get_scheduler_data_ref().is_none() {
        // SAFETY: begin_port_cleanup transferred the port table's reference to this release.
        unsafe {
            crate::erts_schedule_misc_aux_work(1, schedule_release_port_aux, ptr.cast());
        }
    } else {
        crate::erts_schedule_thr_prgr_later_op(release_port, ptr.cast(), port.release_op());
    }
}

// Port of erts/emulator/beam/erl_port_task.c:1927 (schedule_release_port), OTP-29.1.1.
unsafe fn schedule_release_port_aux(arg: *mut c_void) {
    // SAFETY: the retained port is live until release_port drops the table reference.
    let port = unsafe { Port::from_ptr(std::ptr::NonNull::new_unchecked(arg.cast())) };
    crate::erts_schedule_thr_prgr_later_op(release_port, arg.cast(), port.release_op());
}

// Port of erts/emulator/beam/erl_port_task.c (release_port), OTP-29.1.1.
fn release_port(port: *mut ()) {
    // erl_port.h (erts_port_dec_refc) on the table's reference.
    // SAFETY: The table's reference was transferred to this later op exactly once.
    drop(unsafe { crate::drv::PortRef::from_raw(port.cast::<crate::drv::PortStruct>()) });
}

// Port of erts/emulator/beam/erl_port_task.c (erts_port_task_schedule), OTP-29.1.1, with
// the run queue of the scheduler whose process activates the port as the starting queue
// (beyond erts: port affinity, see `port_wake_run_queue`).
pub(crate) fn erts_port_task_schedule(port: &crate::drv::Port) {
    let mut queue = crate::run_queue::erts_port_runq(port);
    if let Some(start) = crate::erl_process::port_wake_run_queue(queue.run_queue()) {
        port.run_queue().set(start);
        drop(queue);
        queue = crate::run_queue::erts_port_runq(port);
    }
    if let Some(target) = crate::balance::erts_check_emigration_need(
        queue.run_queue(),
        crate::balance::PORT_PRIO_LEVEL,
    ) {
        std::hint::cold_path();
        port.run_queue().set(target);
        drop(queue);
        queue = crate::run_queue::erts_port_runq(port);
    }
    // SAFETY: Port::activate claimed IN_RUNQ. sched_free leaves the table's
    // reference live while IN_RUNQ or EXEC is set, even after the slot is cleared.
    queue.enqueue_port(unsafe { crate::drv::ports::raw::PortPtr::scheduled(*port) });
    let runq = queue.run_queue();
    drop(queue);
    runq.erts_notify_inc_runq();
}

// Port of erts/emulator/beam/io.c:3784 (terminate_port), OTP-29.1.1.
pub(super) extern "C" fn release_and_flush_exit(port: &crate::drv::Port) -> ! {
    // SAFETY: terminate_port owns the port lock. The VM exits here, and the C ABI
    // prevents unwinding back to the outstanding guard.
    unsafe { crate::drv::ports::raw::release_for_exit(*port) };
    crate::erl_init::erts_flush_exit()
}

// Port of erts/emulator/beam/io.c (create_port, insert_port_struct), OTP-29.1.1.
pub(super) fn insert_port_struct(
    port: &crate::drv::ports::raw::NewPort,
) -> Option<(Term, Option<crate::drv::ports::raw::PortLockGuard<'_>>)> {
    #[cfg(debug_assertions)]
    let mut lock = None;
    #[cfg(not(debug_assertions))]
    let lock = port.port_init_instr(Term::NIL);
    // SAFETY: `common` is the first member of this unpublished port. The table keeps
    // its reference after publishing the initialized element.
    let inserted = unsafe {
        super::erts_port().erts_ptab_new_element(port.as_common_ptr(), |data| {
            let id = Term::port(data).expect("port table yields valid identifier data");
            #[cfg(debug_assertions)]
            {
                lock = port.port_init_instr(id);
            }
            port.init_id(id);
        })
    };
    inserted.then(|| (crate::drv::ports::raw::port_id(**port), lock))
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
pub(super) fn accept_cloexec(fd: impl AsFd, address: &mut [u8]) -> io::Result<OwnedFd> {
    let listen = fd.as_fd().as_raw_fd();
    let mut size = address.len() as libc::socklen_t;
    // SAFETY: `listen` is a listening socket and `address` is writable for `size` bytes.
    let accepted = unsafe { libc::accept(listen, address.as_mut_ptr().cast(), &mut size) };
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
pub(super) fn forker_fork_exec(executable: &CStr, helper_fd: RawFd, max_files: &CStr) {
    let argv0 = c"erl_child_setup";
    // forker_start holds the CPU topology read lock around fork when called by a bound
    // scheduler; the child restores the inherited affinity before replacing its image.
    let binding = crate::erts_sched_bind_atfork_prepare();
    // SAFETY: forker_start forks from the emulator; the child uses only async-signal-safe
    // calls (scheduler unbind, dup2, setsid, execv, _exit) before the image is replaced.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        crate::erts_sched_bind_atfork_child(&binding);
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
    crate::erts_sched_bind_atfork_parent(binding);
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
pub(crate) struct PortDataCell(AtomicU64);

impl PortDataCell {
    /// Create the cell with the port's initial immediate term.
    pub(crate) const fn new(initial: u64) -> Self {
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
        Ok(copy_struct(block.term, heap, block.hsize))
    }

    /// `erts_port_data_read(prt)`: the stored term in place, `undefined` when unset.
    // Port of erts/emulator/beam/erl_bif_port.c (erts_port_data_read), OTP-29.1.1.
    pub(super) fn read(&self) -> Term {
        let word = self.0.load(Ordering::Acquire);
        if word == 0 {
            return Term::atom(arinsal_term::atoms::UNDEFINED);
        }
        if word & 3 != 0 {
            return Term::from_immed_word(word)
                .unwrap_or(Term::atom(arinsal_term::atoms::UNDEFINED));
        }
        // SAFETY: as for `copy_term`: the reader is inside thread progress, which keeps the
        // block alive until a later progress point.
        unsafe { (*(word as *const PortDataBlock)).term }
    }

    /// Size in bytes of the stored port data heap block, or 0 for an immediate term.
    // Port of erts/emulator/beam/erl_bif_port.c:658 (`erts_port_data_size`), OTP-29.1.1.
    pub(super) fn data_size(&self) -> u64 {
        let word = self.0.load(Ordering::Acquire);
        if word == 0 || word & 3 != 0 {
            return 0;
        }
        let pointer = word as *const PortDataBlock;
        // SAFETY: caller holds the port lock (or thread-progress lookup); writers defer freeing
        // the old block until every reader has passed a later thread-progress point.
        let hsize = unsafe { (*pointer).hsize };
        port_data_alloc_size(hsize) as u64
    }

    /// `erts_port_data_offheap(prt)->first`: the off-heap list of the stored term's heap block,
    /// 0 for an immediate or unset data word.
    // Port of erts/emulator/beam/erl_bif_port.c (erts_port_data_offheap), OTP-29.1.1.
    pub(crate) fn off_heap_first(&self) -> usize {
        let word = self.0.load(Ordering::Acquire);
        if word == 0 || word & 3 != 0 {
            return 0;
        }
        // SAFETY: as for `read`: the caller blocks thread progress, which keeps the block alive.
        unsafe { (*(word as *const PortDataBlock))._owners.first() }
    }

    /// Atomically replace the immediate or heap-block pointer, matching `erts_atomic_xchg_wb`.
    // Port of erts/emulator/beam/erl_bif_port.c:720 (`port_set_data_2`), OTP-29.1.1.
    pub(super) fn swap(&self, new_word: u64) -> u64 {
        self.0.swap(new_word, Ordering::AcqRel)
    }
}

fn port_data_alloc_size(hsize: usize) -> usize {
    let (layout, _) = Layout::new::<PortDataBlock>()
        .extend(Layout::array::<std::mem::MaybeUninit<u64>>(hsize).expect("valid port heap size"))
        .expect("valid port data layout");
    layout.pad_to_align().size()
}

/// Allocate the header and copied words together, as `ErtsPortDataHeap` does.
// Port of erts/emulator/beam/erl_bif_port.c:704-716 (`port_set_data_2`), OTP-29.1.1.
pub(super) fn new_data_word(term: Term, hsize: usize) -> Result<u64, TermError> {
    let (layout, words_offset) = Layout::new::<PortDataBlock>()
        .extend(Layout::array::<std::mem::MaybeUninit<u64>>(hsize).map_err(|_| TermError::BadArg)?)
        .map_err(|_| TermError::BadArg)?;
    let layout = layout.pad_to_align();
    let allocation_words = layout.size() / std::mem::size_of::<u64>();
    let mut allocation = AllocBlock::new(ErtsAlcType::PORT_DATA_HEAP, allocation_words);
    let base = allocation.as_mut_slice().as_mut_ptr().cast::<u8>();
    let block = base.cast::<PortDataBlock>();
    // SAFETY: the allocation is aligned and large enough for the header and `hsize` trailing words.
    unsafe {
        block.write(PortDataBlock {
            later_op: crate::ErtsThrPrgrLaterOp::new(),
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
    // SAFETY: this allocation remains exclusively owned until published in the atomic word.
    unsafe { (*block).term = copied };
    Ok(allocation.into_raw().as_ptr() as u64)
}

/// Release an old heap block after any thread that loaded its `prt->data` word has quiesced.
// Port of erts/emulator/beam/erl_bif_port.c:626-636 (`cleanup_old_port_data`) and
// erl_process.c (`erts_schedule_thr_prgr_later_cleanup_op`), OTP-29.1.1.
pub(super) fn retire_data(word: u64) {
    if word == 0 || word & 3 != 0 {
        return;
    }
    let pointer = word as *mut PortDataBlock;
    // SAFETY: the atomic exchange transferred ownership of this live block; `hsize` and the
    // later-op node are read before enqueue, and the block stays alive until `free_port_data_heap`.
    let (hsize, lop) = unsafe { ((*pointer).hsize, &raw mut (*pointer).later_op) };
    let size = port_data_alloc_size(hsize);
    crate::erts_schedule_thr_prgr_later_cleanup_op(free_port_data_heap, pointer.cast(), lop, size);
}

fn free_port_data_heap(data: *mut ()) {
    let pointer = data.cast::<PortDataBlock>();
    // SAFETY: this later op runs once after thread progress; `hsize` recovers the allocation.
    let hsize = unsafe { (*pointer).hsize };
    let allocation_words = port_data_alloc_size(hsize) / std::mem::size_of::<u64>();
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
