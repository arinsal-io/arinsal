//! In place of `erts_process/src/erl_poll.rs`: a pollset without files but for its wakeup pipe,
//! which a scheduler sleeps in until it is interrupted. The interrupts are the shipped ones.

use crate::model::atomic::{AtomicI32, AtomicU32, Ordering};
use crate::model::futex::{self, Errno};
use crate::thr_progress::ErtsThrPrgrData;
use std::mem::MaybeUninit;

/// `ErtsPollThread`.
pub struct ErtsPollThread {
    ps: ErtsPollSet,
}
struct ErtsPollSet {
    control: PollControl,
}
struct PollControl {
    wake_read: Option<&'static Pipe>,
    wake_write: Option<&'static Pipe>,
    wakeup_state: AtomicI32,
}
type ErtsPollResFd = ();

impl ErtsPollThread {
    /// `erts_create_pollset_thread` of the scheduler pollset.
    pub fn new() -> Self {
        // As every block of a walk, it is there for the next orders, too: the atomic starts anew.
        let pipe = std::boxed::Box::leak(std::boxed::Box::new(Pipe(AtomicU32::new(0))));
        Self {
            ps: ErtsPollSet {
                control: PollControl {
                    wake_read: Some(pipe),
                    wake_write: Some(pipe),
                    wakeup_state: AtomicI32::new(ERTS_POLL_NOT_WOKEN),
                },
            },
        }
    }
    pub fn erts_check_io_interrupt(&self, set: bool) {
        erts_poll_interrupt(&self.ps, set);
    }
    pub fn wait(&self, timeout_time: i64) -> Result<usize, Errno> {
        erts_poll_wait(&self.ps, &mut [], None, timeout_time)
    }
}

include!(concat!(env!("OUT_DIR"), "/poll.rs"));
include!(concat!(env!("OUT_DIR"), "/poll_control.rs"));

/// The wakeup pipe: the number of bytes in it. The kernel takes locks for each of the calls below,
/// so each finds the newest state, and a read sees what was done before the write.
struct Pipe(AtomicU32);
type BorrowedFd<'a> = &'a Pipe;
impl Pipe {
    fn as_fd(&self) -> &Self {
        self
    }
    fn as_raw_fd(&self) -> i32 {
        0
    }
}

fn write_fd(pipe: &Pipe, bytes: &[u8]) -> Result<usize, Errno> {
    pipe.0.fetch_add(bytes.len() as u32, Ordering::Release);
    futex::wake(&pipe.0, futex::Flags::PRIVATE, 1)?;
    Ok(bytes.len())
}

fn read_fd(pipe: &Pipe, _: &mut [u8]) -> Result<usize, Errno> {
    match pipe.0.swap(0, Ordering::Acquire) {
        0 => Err(Errno::AGAIN),
        bytes => Ok(bytes as usize),
    }
}

impl PollControl {
    /// `epoll_wait`. No time passes in a walk: it returns for the pipe only.
    fn check_fd_events(
        &self,
        _: &mut [MaybeUninit<ErtsPollResFd>],
        timeout_time: i64,
    ) -> Result<usize, Errno> {
        let pipe = &self.wake_read.expect("the scheduler pollset has a pipe").0;
        while pipe.fetch_or(0, Ordering::Acquire) == 0 {
            if timeout_time == ERTS_POLL_NO_TIMEOUT {
                return Ok(0);
            }
            match futex::wait(pipe, futex::Flags::PRIVATE, 0, None) {
                Ok(()) | Err(Errno::AGAIN) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(1)
    }
}

fn fatal_error(text: std::fmt::Arguments<'_>) {
    panic!("{text}");
}

mod raw {
    use super::{Errno, ErtsPollResFd, MaybeUninit, PollControl};

    /// `erl_poll/raw.rs`, for the only descriptor there is.
    pub fn save_kernel_result(
        control: &PollControl,
        _: &mut [MaybeUninit<ErtsPollResFd>],
        _: usize,
    ) -> usize {
        let pipe = control.wake_read.expect("the scheduler pollset has a pipe");
        super::cleanup_wakeup_pipe(pipe.as_fd(), &control.wakeup_state);
        0
    }
    pub fn errno_id(_: Errno) -> &'static std::ffi::CStr {
        c"errno"
    }
    pub mod emulator {
        pub fn erts_get_monotonic_time() -> i64 {
            crate::scheduler::NOW
        }
    }
}
use crate::scheduler::{MsaccState, msacc};
