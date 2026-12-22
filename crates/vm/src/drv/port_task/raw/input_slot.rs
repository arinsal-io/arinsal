//! The input event of a port that has nothing else to do, kept in the port itself.
//!
//! Beyond erts: erl_port_task.c (erts_port_task_schedule) allocates an `ErtsPortTask` for each
//! `ERTS_PORT_TASK_INPUT` and queues it under `sched.mtx`. See `docs/runtime/port-input-slot.md`.

use super::{AtomicPtr, ErtsPortTaskHandle, NonNull, Ordering, ptr};
use crate::drv::Port;
use crate::drv::select::ErtsIoTask;

/// Bit 0 of the slot word: `td.io.is_scheduler_event`.
const SCHEDULER_EVENT: usize = 1;
/// Bit 0 of a handle word: the rest is the port whose slot holds the event.
const IN_PORT: usize = 1;

const _: () = {
    assert!(align_of::<ErtsIoTask>() > SCHEDULER_EVENT);
    assert!(align_of::<super::ErtsPortTask>() > IN_PORT);
    assert!(align_of::<crate::drv::PortStruct>() > IN_PORT);
};

/// `ErtsIoTask *` of the scheduled input event, or null. The word is the task state: storing it
/// is `ERTS_PT_STATE_SCHEDULED`, and the thread that takes it out executes or aborts the event.
#[derive(Default)]
pub(crate) struct InputSlot(AtomicPtr<ErtsIoTask>);

/// An input event taken out of its slot, or about to be put there.
#[derive(Clone, Copy)]
pub(crate) struct InputEvent {
    task: NonNull<ErtsIoTask>,
    pub(crate) is_scheduler_event: bool,
}

impl InputEvent {
    pub(crate) fn new(task: &ErtsIoTask, is_scheduler_event: bool) -> Self {
        Self {
            task: NonNull::from_ref(task),
            is_scheduler_event,
        }
    }

    fn word(self) -> *mut ErtsIoTask {
        let tag = if self.is_scheduler_event {
            SCHEDULER_EVENT
        } else {
            0
        };
        self.task.as_ptr().map_addr(|addr| addr | tag)
    }

    fn from_word(word: *mut ErtsIoTask) -> Option<Self> {
        NonNull::new(word.map_addr(|addr| addr & !SCHEDULER_EVENT)).map(|task| Self {
            task,
            is_scheduler_event: word.addr() & SCHEDULER_EVENT != 0,
        })
    }

    /// The `ErtsIoTask` of the descriptor.
    pub(crate) fn io_task(&self) -> &ErtsIoTask {
        // SAFETY: the select state keeps its `ErtsIoTask` in place while the handle in it is
        // scheduled (`check_fd_cleanup`), and the owner of the event resets the handle last.
        unsafe { self.task.as_ref() }
    }
}

impl InputSlot {
    /// Put `event` in the empty slot.
    pub(crate) fn put(&self, event: InputEvent) -> bool {
        self.0
            .compare_exchange(
                ptr::null_mut(),
                event.word(),
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .is_ok()
    }

    /// Take whatever event is there, to execute it or to report it stale.
    pub(crate) fn take(&self) -> Option<InputEvent> {
        InputEvent::from_word(self.0.swap(ptr::null_mut(), Ordering::AcqRel))
    }

    /// Whether the slot holds an event, for a caller that excludes a new one.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.load(Ordering::Acquire).is_null()
    }

    /// Take the event of `pthp`, to abort it.
    pub(crate) fn take_task_of(&self, pthp: &ErtsPortTaskHandle) -> Option<InputEvent> {
        let word = self.0.load(Ordering::Acquire);
        let event = InputEvent::from_word(word)?;
        // `task` is the first field of `ErtsIoTask`.
        if !ptr::eq(event.task.as_ptr().cast(), pthp) {
            return None;
        }
        self.0
            .compare_exchange(word, ptr::null_mut(), Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
            .then_some(event)
    }
}

impl ErtsPortTaskHandle {
    /// `set_handle` for an event in the slot of `port`.
    pub(crate) fn publish_input(&self, port: Port) {
        self.0.store(
            port.as_ptr()
                .cast::<super::ErtsPortTask>()
                .map_addr(|addr| addr | IN_PORT),
            Ordering::Release,
        );
    }

    /// The port whose slot holds the event of this handle. The caller delays thread progress
    /// while it uses the port, as for `handle2task`.
    pub(crate) fn input_port(&self) -> Option<Port> {
        let word = self.0.load(Ordering::Acquire);
        if !is_in_port(word) {
            return None;
        }
        let port = NonNull::new(word.map_addr(|addr| addr & !IN_PORT).cast())?;
        // SAFETY: a port with an event in its slot is not released before the event is taken
        // and its handle reset, and the caller's thread progress delay covers the time after.
        Some(unsafe { Port::from_ptr(port) })
    }
}

/// Whether a handle word names the port that holds the event, not an `ErtsPortTask`.
pub(super) fn is_in_port(word: *mut super::ErtsPortTask) -> bool {
    word.addr() & IN_PORT != 0
}
