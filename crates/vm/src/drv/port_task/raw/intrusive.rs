//! The port's task queues, linked through `ErtsPortTask.u.alive.next`, and the busy caller
//! table.
//!
//! Port of erts/emulator/beam/erl_port_task.c (enqueue_task, fetch_in_queue,
//! busy_wait_move_to_busy_queue, check_sig_dep_move_to_busy_queue, no_sig_dep_move_from_busyq,
//! popped_from_busy_queue, ErtsPortTaskBusyCallerTable), OTP-29.1.1. A task is in at most one
//! queue; the queue does not own it: the thread that pops a task frees it.

use super::TaskPtr;
use crate::Pid;
use arinsal_alloc::sspa::SspaPool;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use arinsal_term::{Term, atoms};
use arinsal_thr_progress::InitOnceStatic;
use std::ptr::{self, NonNull};

const AM_UNDEFINED: Term = Term::atom(atoms::UNDEFINED);

/// `first`/`last` of a task queue; every operation runs under the port scheduler lock.
#[derive(Default)]
pub(in crate::drv::port_task) struct TaskQueue {
    first: Option<TaskPtr>,
    last: Option<TaskPtr>,
}

impl TaskQueue {
    pub(in crate::drv::port_task) fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    pub(in crate::drv::port_task) fn first(&self) -> Option<TaskPtr> {
        self.first
    }

    // Port of erts/emulator/beam/erl_port_task.c:990 (enqueue_task), OTP-29.1.1.
    pub(in crate::drv::port_task) fn push_back(&mut self, task: TaskPtr) {
        task.set_next(None);
        match self.last {
            Some(last) => last.set_next(Some(task)),
            None => self.first = Some(task),
        }
        self.last = Some(task);
    }

    pub(in crate::drv::port_task) fn pop_front(&mut self) -> Option<TaskPtr> {
        let task = self.first?;
        self.first = task.next();
        if self.first.is_none() {
            self.last = None;
        }
        task.set_next(None);
        Some(task)
    }

    // Port of erts/emulator/beam/erl_port_task.c:376 (check_sig_dep_move_to_busy_queue),
    // OTP-29.1.1.
    fn insert_after(&mut self, previous: TaskPtr, task: TaskPtr) {
        let next = previous.next();
        task.set_next(next);
        previous.set_next(Some(task));
        if next.is_none() {
            self.last = Some(task);
        }
    }

    /// Move the head prefix whose tasks match to the front of `destination`.
    // Port of erts/emulator/beam/erl_port_task.c:423 (no_sig_dep_move_from_busyq), OTP-29.1.1.
    pub(in crate::drv::port_task) fn move_prefix_to_front(
        &mut self,
        destination: &mut Self,
        mut matches: impl FnMut(TaskPtr) -> bool,
        mut moved: impl FnMut(TaskPtr),
    ) {
        let Some(first) = self.first else {
            return;
        };
        let mut last = None;
        let mut cursor = Some(first);
        while let Some(task) = cursor {
            if !matches(task) {
                break;
            }
            moved(task);
            last = Some(task);
            cursor = task.next();
        }
        let Some(last) = last else {
            return;
        };
        last.set_next(destination.first);
        self.first = cursor;
        if cursor.is_none() {
            self.last = None;
        }
        if destination.last.is_none() {
            destination.last = Some(last);
        }
        destination.first = Some(first);
    }

    /// Append every task to `destination`.
    // Port of erts/emulator/beam/erl_port_task.c:1225 (fetch_in_queue), OTP-29.1.1.
    pub(in crate::drv::port_task) fn append_to(&mut self, destination: &mut Self) {
        let Some(first) = self.first.take() else {
            return;
        };
        match destination.last {
            Some(last) => last.set_next(Some(first)),
            None => destination.first = Some(first),
        }
        destination.last = self.last.take();
    }
}

/// `ErtsPortTaskBusyCaller`.
#[repr(C)]
struct BusyCaller {
    next: *mut BusyCaller,
    caller: Term,
    count: isize,
    last: Option<TaskPtr>,
}

impl Default for BusyCaller {
    fn default() -> Self {
        Self {
            next: ptr::null_mut(),
            caller: AM_UNDEFINED,
            count: 0,
            last: None,
        }
    }
}

/// `ErtsPortTaskBusyCallerTable` with 17 buckets and one preallocated caller entry.
#[repr(C)]
struct BusyCallerTable {
    buckets: [*mut BusyCaller; 17],
    preallocated: BusyCaller,
}

/// Owns the table at a stable address so a bucket can point into its inline entry.
// Port of erts/emulator/beam/erl_port_task.c (ErtsPortTaskBusyCallerTable), OTP-29.1.1.
pub(in crate::drv::port_task) struct BusyCallerTablePtr(NonNull<BusyCallerTable>);

// SAFETY: the table is reached only through taskq.local, under the port lock.
unsafe impl Send for BusyCallerTablePtr {}

impl BusyCallerTablePtr {
    // Port of erts/emulator/beam/erl_port_task.c:252 (caller2bix), OTP-29.1.1.
    fn bucket(&self, caller: Pid) -> *mut *mut BusyCaller {
        let index = (caller.pixdata() % 17) as usize;
        // SAFETY: the owner keeps the table alive and index is within its bucket array.
        unsafe {
            ptr::addr_of_mut!((*self.0.as_ptr()).buckets)
                .cast::<*mut BusyCaller>()
                .add(index)
        }
    }

    // Port of erts/emulator/beam/erl_port_task.c:308-351 (busy_wait_move_to_busy_queue), OTP-29.1.1.
    pub(in crate::drv::port_task) fn add(&mut self, caller: Pid, task: TaskPtr) {
        let bucket = self.bucket(caller);
        let caller = Term::from(caller);
        // SAFETY: the table owns all linked nodes and the port lock serializes both the bucket
        // traversal and publication. A pointer to the inline entry stays within this allocation.
        unsafe {
            let mut current = *bucket;
            while !current.is_null() {
                if (*current).caller == caller {
                    (*current).count += 1;
                    (*current).last = Some(task);
                    return;
                }
                current = (*current).next;
            }
            let preallocated = ptr::addr_of_mut!((*self.0.as_ptr()).preallocated);
            let entry = if (*preallocated).caller == AM_UNDEFINED {
                preallocated
            } else {
                busy_caller_alloc()
            };
            entry.write(BusyCaller {
                next: *bucket,
                caller,
                count: 1,
                last: Some(task),
            });
            *bucket = entry;
        }
    }

    // Port of erts/emulator/beam/erl_port_task.c:376-421 (check_sig_dep_move_to_busy_queue), OTP-29.1.1.
    pub(in crate::drv::port_task) fn insert_dependent(
        &mut self,
        caller: Pid,
        task: TaskPtr,
        busy: &mut TaskQueue,
    ) -> bool {
        let Some(entry) = self.find(caller) else {
            return false;
        };
        entry.count += 1;
        busy.insert_after(entry.last.expect("busy caller has a last task"), task);
        entry.last = Some(task);
        true
    }

    // Port of erts/emulator/beam/erl_port_task.c:258-305 (popped_from_busy_queue), OTP-29.1.1.
    pub(in crate::drv::port_task) fn remove(&mut self, caller: Pid) {
        let mut previous = self.bucket(caller);
        let caller = Term::from(caller);
        // SAFETY: previous always names a bucket head or a live predecessor's next field.
        // The port lock serializes the traversal, unlink and free.
        unsafe {
            let mut entry = *previous;
            while !entry.is_null() {
                if (*entry).caller == caller {
                    assert!((*entry).count > 0, "busy caller count underflow");
                    (*entry).count -= 1;
                    if (*entry).count == 0 {
                        *previous = (*entry).next;
                        if ptr::eq(entry, ptr::addr_of_mut!((*self.0.as_ptr()).preallocated)) {
                            (*entry).caller = AM_UNDEFINED;
                        } else {
                            busy_caller_free(entry);
                        }
                    }
                    return;
                }
                previous = ptr::addr_of_mut!((*entry).next);
                entry = *previous;
            }
        }
        panic!("missing busy caller table entry");
    }

    pub(in crate::drv::port_task) fn is_empty(&self) -> bool {
        // SAFETY: only the bucket array is borrowed from the live table under the port lock.
        unsafe { (*self.0.as_ptr()).buckets.iter().all(|head| head.is_null()) }
    }

    fn find(&mut self, caller: Pid) -> Option<&mut BusyCaller> {
        let bucket = self.bucket(caller);
        let caller = Term::from(caller);
        // SAFETY: the locked table owns each linked node. Only the matching node is
        // borrowed, and the lifetime is limited by the exclusive borrow of this owner.
        unsafe {
            let mut current = *bucket;
            while !current.is_null() {
                if (*current).caller == caller {
                    return Some(&mut *current);
                }
                current = (*current).next;
            }
        }
        None
    }
}

/// `erts_alloc(ERTS_ALC_T_BUSY_CALLER, sizeof(ErtsPortTaskBusyCaller))`.
// Port of erts/emulator/beam/erl_port_task.c:363-365 (busy_wait_move_to_busy_queue), OTP-29.1.1.
fn busy_caller_alloc() -> *mut BusyCaller {
    let bytes = size_of::<BusyCaller>();
    erts_alloc_fnf(ErtsAlcType::BUSY_CALLER, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::BUSY_CALLER, bytes))
        .cast::<BusyCaller>()
        .as_ptr()
}

/// `erts_free(ERTS_ALC_T_BUSY_CALLER, bcp)` of an entry unlinked from its bucket.
fn busy_caller_free(entry: *mut BusyCaller) {
    let entry = NonNull::new(entry).expect("a linked busy caller entry");
    erts_free(ErtsAlcType::BUSY_CALLER, entry.cast());
}

static BUSY_CALLER_TABLE_PRE: InitOnceStatic<SspaPool> = InitOnceStatic::new();

/// Initialize the scheduler-preferred storage for busy caller tables.
// Port of erts/emulator/beam/erl_port_task.c (init_busy_caller_table_alloc), OTP-29.1.1.
pub(crate) fn init_busy_caller_table_alloc(schedulers: usize) {
    let bytes = size_of::<BusyCallerTable>();
    let pool = SspaPool::new(bytes, 50, schedulers)
        .unwrap_or_else(|| erts_alloc_enomem(ErtsAlcType::PRE_ALLOC_DATA, bytes * 50));
    BUSY_CALLER_TABLE_PRE.init(pool);
}

impl BusyCallerTablePtr {
    /// `busy_caller_table_alloc()` with empty buckets and a free preallocated entry.
    pub(in crate::drv::port_task) fn alloc() -> Self {
        let bytes = size_of::<BusyCallerTable>();
        let scheduler = arinsal_erts_process::erts_get_scheduler_id();
        let block = BUSY_CALLER_TABLE_PRE
            .get()
            .alloc(scheduler.wrapping_sub(1))
            .unwrap_or_else(|| {
                erts_alloc_fnf(ErtsAlcType::BUSY_CALLER_TAB, bytes)
                    .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::BUSY_CALLER_TAB, bytes))
            })
            .cast::<BusyCallerTable>();
        // SAFETY: the new block is aligned for and covers one table, and is unpublished.
        unsafe {
            block.as_ptr().write(BusyCallerTable {
                buckets: [ptr::null_mut(); 17],
                preallocated: BusyCaller::default(),
            })
        };
        Self(block)
    }
}

impl Drop for BusyCallerTablePtr {
    /// `busy_caller_table_free(tabp)`, after the remaining entries are freed.
    // Port of erts/emulator/beam/erl_port_task.c (begin_port_cleanup), OTP-29.1.1.
    fn drop(&mut self) {
        let table = self.0.as_ptr();
        // SAFETY: this owner has exclusive access to the live table and its bucket chains.
        // The inline entry is part of the table allocation and freed with it.
        unsafe {
            let preallocated = ptr::addr_of!((*table).preallocated);
            for mut current in (*table).buckets {
                while !current.is_null() {
                    let next = (*current).next;
                    if !ptr::eq(current, preallocated) {
                        busy_caller_free(current);
                    }
                    current = next;
                }
            }
        }
        let ix = arinsal_erts_process::erts_get_scheduler_id() as isize - 1;
        if !BUSY_CALLER_TABLE_PRE.get().free(ix, self.0.cast()) {
            erts_free(ErtsAlcType::BUSY_CALLER_TAB, self.0.cast());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ErtsPortTaskType, ErtsPortTaskTypeData, port_task_alloc, port_task_free};
    use super::{BusyCallerTablePtr, Pid, TaskQueue};

    fn task() -> super::TaskPtr {
        crate::nif_test_support::start_nif_test_scheduler();
        port_task_alloc(ErtsPortTaskType::DistCmd, 0, ErtsPortTaskTypeData::None)
    }

    #[test]
    fn busy_caller_table_uses_inline_entry_then_releases_callers() {
        let (first, second) = (task(), task());
        let mut table = BusyCallerTablePtr::alloc();
        let caller = Pid::from_data(1);
        let other = Pid::from_data(18);
        table.add(caller, first);
        table.add(other, second);
        table.add(caller, second);
        assert!(table.find(caller).and_then(|entry| entry.last) == Some(second));
        table.remove(caller);
        assert!(table.find(caller).and_then(|entry| entry.last).is_some());
        table.remove(caller);
        table.remove(other);
        assert!(table.is_empty());
        drop(table);
        port_task_free(first);
        port_task_free(second);
    }

    #[test]
    fn queue_keeps_fifo_order_through_moves() {
        let tasks: Vec<_> = (0..4).map(|_| task()).collect();
        let mut queue = TaskQueue::default();
        let mut other = TaskQueue::default();
        for &t in &tasks[..3] {
            queue.push_back(t);
        }
        let mut seen = 0;
        queue.move_prefix_to_front(
            &mut other,
            |_| {
                seen += 1;
                seen <= 2
            },
            |_| {},
        );
        other.insert_after(tasks[1], tasks[3]);
        queue.append_to(&mut other);
        assert!(queue.is_empty());
        let mut order = Vec::new();
        while let Some(t) = other.pop_front() {
            order.push(t);
        }
        assert!(order == [tasks[0], tasks[1], tasks[3], tasks[2]]);
        for t in tasks {
            port_task_free(t);
        }
    }
}
