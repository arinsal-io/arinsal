//! Updates through the steps the persistent_term BIFs take: the copy context, resumed with a
//! fresh slice of reductions until it is done (the BIF trap), the table update once thread
//! progress has passed, and the scheduled delete after the next thread progress. The test thread
//! is the only updater, which stands for update permission.

mod concurrency;
mod port;

use std::task::Poll;

use arinsal_term::{Term, TermError};

use crate::{CopyBudget, Store, TableUpdate};

/// `CONTEXT_REDS`: the reductions of a slice.
const CONTEXT_REDS: usize = 4000;

pub(crate) struct Updater<'a> {
    store: &'a Store,
    /// The scheduled delete ops, run by [`Updater::thread_progress`].
    deletes: Vec<*mut ()>,
}

impl<'a> Updater<'a> {
    pub(crate) fn new(store: &'a Store) -> Self {
        Self {
            store,
            deletes: Vec::new(),
        }
    }

    /// `persistent_term:put/2`.
    pub(crate) fn put(&mut self, key: Term, value: Term) -> Result<(), TermError> {
        let Ok(Some(mut context)) = self.store.prepare_put(key, value, false) else {
            return Ok(());
        };
        let update = loop {
            if let Poll::Ready(update) = context.step(&mut CopyBudget::from_reds(CONTEXT_REDS)) {
                break update?;
            }
        };
        self.publish(update);
        Ok(())
    }

    /// `persistent_term:erase/1`.
    pub(crate) fn erase(&mut self, key: Term) -> bool {
        let Some(mut context) = self.store.prepare_erase(key) else {
            return false;
        };
        let update = loop {
            if let Poll::Ready(update) = context.step(&mut CopyBudget::from_reds(CONTEXT_REDS)) {
                break update;
            }
        };
        self.publish(update);
        true
    }

    /// The table update runs at once, as after thread progress; its delete op is kept for
    /// [`Updater::thread_progress`].
    fn publish(&mut self, update: TableUpdate) {
        let next = self.store.stage_update(update);
        if let Some(op) = self.store.apply_update(next) {
            let (delete, _later_op, _cleanup_bytes) = self.store.delete_queue.append(op);
            self.deletes.push(delete);
        }
    }

    /// Run the delete ops once no reader can hold what they free. Returns the number of literal
    /// areas queued for the literal area collector.
    pub(crate) fn thread_progress(&mut self) -> usize {
        let store = self.store;
        self.deletes
            .drain(..)
            .map(|delete| store.run_deletes(delete))
            .sum()
    }
}

/// `persistent_term:info/0`: the count and the bytes of the table and its literal areas.
pub(crate) fn info(store: &Store) -> (usize, usize) {
    let table = store.active_table();
    let mut memory = table.bytes();
    let mut index = 0;
    while let Some((next, bucket)) = table.entry_from(index) {
        memory += bucket.bytes();
        index = next;
    }
    (table.len(), memory)
}
