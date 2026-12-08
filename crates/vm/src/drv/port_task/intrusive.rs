//! The port's task queues, linked through `ErtsPortTask.u.alive.next`, and the busy caller
//! table.
//!
//! Port of erts/emulator/beam/erl_port_task.c (enqueue_task, fetch_in_queue,
//! busy_wait_move_to_busy_queue, check_sig_dep_move_to_busy_queue, no_sig_dep_move_from_busyq,
//! popped_from_busy_queue, ErtsPortTaskBusyCallerTable), OTP-29.1.1. A task is in at most one
//! queue; the queue does not own it: the thread that pops a task frees it.

use super::raw::TaskPtr;
use arinsal_alloc::typed::{ErtsAlcType, erts_alloc_enomem, erts_alloc_fnf, erts_free};
use std::ptr::NonNull;

/// `first`/`last` of a task queue; every operation runs under the port scheduler lock.
#[derive(Default)]
pub(super) struct TaskQueue {
    first: Option<TaskPtr>,
    last: Option<TaskPtr>,
}

impl TaskQueue {
    pub(super) fn is_empty(&self) -> bool {
        self.first.is_none()
    }

    pub(super) fn first(&self) -> Option<TaskPtr> {
        self.first
    }

    // Port of erts/emulator/beam/erl_port_task.c:990 (enqueue_task), OTP-29.1.1.
    pub(super) fn push_back(&mut self, task: TaskPtr) {
        task.set_next(None);
        match self.last {
            Some(last) => last.set_next(Some(task)),
            None => self.first = Some(task),
        }
        self.last = Some(task);
    }

    pub(super) fn pop_front(&mut self) -> Option<TaskPtr> {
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
    pub(super) fn insert_after(&mut self, previous: TaskPtr, task: TaskPtr) {
        let next = previous.next();
        task.set_next(next);
        previous.set_next(Some(task));
        if next.is_none() {
            self.last = Some(task);
        }
    }

    /// Move the head prefix whose tasks match to the front of `destination`.
    // Port of erts/emulator/beam/erl_port_task.c:423 (no_sig_dep_move_from_busyq), OTP-29.1.1.
    pub(super) fn move_prefix_to_front(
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
    pub(super) fn append_to(&mut self, destination: &mut Self) {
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
struct BusyCaller {
    next: usize,
    caller: u64,
    count: usize,
    last: Option<TaskPtr>,
}

impl Default for BusyCaller {
    fn default() -> Self {
        Self {
            next: 0,
            caller: u64::MAX,
            count: 0,
            last: None,
        }
    }
}

/// `ErtsPortTaskBusyCallerTable` with 17 buckets and one preallocated caller entry.
#[derive(Default)]
pub(super) struct BusyCallerTable {
    buckets: [usize; 17],
    preallocated: BusyCaller,
    preallocated_used: bool,
}

impl BusyCallerTable {
    // Port of erts/emulator/beam/erl_port_task.c:252 (caller2bix), OTP-29.1.1.
    fn bucket(caller: u64) -> usize {
        (caller % 17) as usize
    }

    // Port of erts/emulator/beam/erl_port_task.c:308-351 (busy_wait_move_to_busy_queue), OTP-29.1.1.
    pub(super) fn add(&mut self, caller: u64, task: TaskPtr) {
        let bucket = Self::bucket(caller);
        let mut current = self.buckets[bucket];
        while current != 0 {
            // SAFETY: bucket entries are either the stable inline entry or BUSY_CALLER blocks
            // owned by this table; the port lock serializes access.
            let entry = unsafe { &mut *(current as *mut BusyCaller) };
            if entry.caller == caller {
                entry.count += 1;
                entry.last = Some(task);
                return;
            }
            current = entry.next;
        }
        let entry = if !self.preallocated_used {
            self.preallocated_used = true;
            &mut self.preallocated as *mut BusyCaller
        } else {
            busy_caller_alloc()
        };
        // SAFETY: entry points to either the table's stable inline slot or a block just
        // allocated; it is linked into exactly one bucket under the port lock.
        unsafe {
            (*entry).next = self.buckets[bucket];
            (*entry).caller = caller;
            (*entry).count = 1;
            (*entry).last = Some(task);
        }
        self.buckets[bucket] = entry as usize;
    }

    // Port of erts/emulator/beam/erl_port_task.c:376-421 (check_sig_dep_move_to_busy_queue), OTP-29.1.1.
    pub(super) fn last_task(&self, caller: u64) -> Option<TaskPtr> {
        self.find(caller).and_then(|entry| {
            // SAFETY: find returns a live entry owned by this table under the scheduler lock.
            unsafe { (*entry).last }
        })
    }

    // Port of erts/emulator/beam/erl_port_task.c:258-305 (popped_from_busy_queue), OTP-29.1.1.
    pub(super) fn remove(&mut self, caller: u64) {
        let bucket = Self::bucket(caller);
        let mut previous = &mut self.buckets[bucket] as *mut usize;
        loop {
            // SAFETY: previous points into this table or a live entry's next field; the
            // scheduler lock excludes concurrent updates.
            let current = unsafe { *previous };
            if current == 0 {
                break;
            }
            let entry = current as *mut BusyCaller;
            // SAFETY: current is a live entry in this table's bucket chain.
            let entry_ref = unsafe { &mut *entry };
            if entry_ref.caller == caller {
                assert!(entry_ref.count > 0, "busy caller count underflow");
                entry_ref.count -= 1;
                if entry_ref.count > 0 {
                    return;
                }
                // SAFETY: previous points to the bucket head or this entry's `next` field.
                unsafe { *previous = entry_ref.next };
                let preallocated = std::ptr::addr_of_mut!(self.preallocated);
                if self.preallocated_used && std::ptr::eq(entry, preallocated) {
                    *entry_ref = BusyCaller::default();
                    self.preallocated_used = false;
                } else {
                    busy_caller_free(entry);
                }
                return;
            }
            previous = &mut entry_ref.next;
        }
        panic!("missing busy caller table entry");
    }

    pub(super) fn is_empty(&self) -> bool {
        self.buckets.iter().all(|bucket| *bucket == 0)
    }

    fn find(&self, caller: u64) -> Option<*mut BusyCaller> {
        let mut current = self.buckets[Self::bucket(caller)];
        while current != 0 {
            // SAFETY: each pointer is a live inline or Box entry owned by this table; callers
            // hold the scheduler lock for the entire lookup.
            let entry = unsafe { &*(current as *const BusyCaller) };
            if entry.caller == caller {
                return Some(current as *mut BusyCaller);
            }
            current = entry.next;
        }
        None
    }
}

impl Drop for BusyCallerTable {
    fn drop(&mut self) {
        let preallocated = std::ptr::addr_of_mut!(self.preallocated) as usize;
        for bucket in &mut self.buckets {
            let mut current = *bucket;
            while current != 0 {
                // SAFETY: all non-inline pointers remaining in buckets are BUSY_CALLER blocks
                // exclusively owned by this table; the inline slot is never freed.
                let next = unsafe { (*(current as *mut BusyCaller)).next };
                if current != preallocated {
                    busy_caller_free(current as *mut BusyCaller);
                }
                current = next;
            }
            *bucket = 0;
        }
    }
}

/// `erts_alloc(ERTS_ALC_T_BUSY_CALLER, sizeof(ErtsPortTaskBusyCaller))`.
// Port of erts/emulator/beam/erl_port_task.c:363-365 (busy_wait_move_to_busy_queue), OTP-29.1.1.
fn busy_caller_alloc() -> *mut BusyCaller {
    let bytes = size_of::<BusyCaller>();
    let block = erts_alloc_fnf(ErtsAlcType::BUSY_CALLER, bytes)
        .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::BUSY_CALLER, bytes))
        .cast::<BusyCaller>();
    // SAFETY: the new block is aligned for and covers one BusyCaller, and is unpublished.
    unsafe { block.as_ptr().write(BusyCaller::default()) };
    block.as_ptr()
}

/// `erts_free(ERTS_ALC_T_BUSY_CALLER, bcp)` of an entry unlinked from its bucket.
fn busy_caller_free(entry: *mut BusyCaller) {
    let entry = NonNull::new(entry).expect("a linked busy caller entry");
    erts_free(ErtsAlcType::BUSY_CALLER, entry.cast());
}

/// `taskq.local.busy.table`: an `ErtsPortTaskBusyCallerTable` block from
/// `busy_caller_table_alloc()` (`ERTS_ALC_T_BUSY_CALLER_TAB`), freed with the busy queue.
// Port of erts/emulator/beam/erl_port_task.c:162 (busy_caller_table quick alloc), OTP-29.1.1.
pub(super) struct BusyCallerTablePtr(NonNull<BusyCallerTable>);

// SAFETY: the table is reached only through `taskq.local`, under the port lock.
unsafe impl Send for BusyCallerTablePtr {}

impl BusyCallerTablePtr {
    /// `busy_caller_table_alloc()` with empty buckets and a free preallocated entry.
    pub(super) fn alloc() -> Self {
        let bytes = size_of::<BusyCallerTable>();
        let block = erts_alloc_fnf(ErtsAlcType::BUSY_CALLER_TAB, bytes)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::BUSY_CALLER_TAB, bytes))
            .cast::<BusyCallerTable>();
        // SAFETY: the new block is aligned for and covers one table, and is unpublished.
        unsafe { block.as_ptr().write(BusyCallerTable::default()) };
        Self(block)
    }
}

impl std::ops::Deref for BusyCallerTablePtr {
    type Target = BusyCallerTable;

    fn deref(&self) -> &BusyCallerTable {
        // SAFETY: the block stays allocated until this owner drops it.
        unsafe { self.0.as_ref() }
    }
}

impl std::ops::DerefMut for BusyCallerTablePtr {
    fn deref_mut(&mut self) -> &mut BusyCallerTable {
        // SAFETY: as in deref; `&mut self` is the only reference to the table.
        unsafe { self.0.as_mut() }
    }
}

impl Drop for BusyCallerTablePtr {
    /// `busy_caller_table_free(tabp)`, after the remaining entries are freed.
    fn drop(&mut self) {
        // SAFETY: this owner is the last reference to the initialized table block.
        unsafe { std::ptr::drop_in_place(self.0.as_ptr()) };
        erts_free(ErtsAlcType::BUSY_CALLER_TAB, self.0.cast());
    }
}

#[cfg(test)]
mod tests {
    use super::super::raw::{
        ErtsPortTaskType, ErtsPortTaskTypeData, port_task_alloc, port_task_free,
    };
    use super::{BusyCallerTablePtr, TaskQueue};

    fn task() -> super::TaskPtr {
        crate::nif_test_support::start_nif_test_scheduler();
        port_task_alloc(ErtsPortTaskType::DistCmd, 0, ErtsPortTaskTypeData::None)
    }

    #[test]
    fn busy_caller_table_uses_inline_entry_then_releases_callers() {
        let (first, second) = (task(), task());
        let mut table = BusyCallerTablePtr::alloc();
        table.add(1, first);
        table.add(18, second);
        table.add(1, second);
        assert!(table.last_task(1) == Some(second));
        table.remove(1);
        assert!(table.last_task(1).is_some());
        table.remove(1);
        table.remove(18);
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
