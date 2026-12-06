//! Updates through the steps the persistent_term BIFs take: the copy context, resumed with a
//! fresh slice of reductions until it is done (the BIF trap), `table_updater` once thread progress
//! has passed, and `scheduled_deleter` after the next thread progress. The test thread is the only
//! updater, which stands for update permission.

use std::task::Poll;

use arinsal_pterm::{CopyBudget, PutNewConflict, Store};
use arinsal_term::{Term, TermError};

/// `CONTEXT_REDS`: the reductions of a slice.
const CONTEXT_REDS: usize = 4000;

pub struct Updater<'a> {
    store: &'a Store,
    /// The scheduled delete ops, run by [`Updater::thread_progress`].
    deletes: Vec<*mut ()>,
}

#[allow(dead_code)]
impl<'a> Updater<'a> {
    pub fn new(store: &'a Store) -> Self {
        Self {
            store,
            deletes: Vec::new(),
        }
    }

    /// `persistent_term:put/2`.
    pub fn put(&mut self, key: Term, value: Term) -> Result<(), TermError> {
        self.put_common(key, value, false).map(|_| ())
    }

    /// `persistent_term:put_new/2`: `false` for an existing unequal value (badarg).
    pub fn put_new(&mut self, key: Term, value: Term) -> Result<bool, TermError> {
        self.put_common(key, value, true)
    }

    fn put_common(&mut self, key: Term, value: Term, only_new: bool) -> Result<bool, TermError> {
        // SAFETY: this thread is the only updater, and the key and value outlive the update.
        let mut context = match unsafe { self.store.put_context(key, value, only_new) } {
            Ok(Some(context)) => context,
            Ok(None) => return Ok(true),
            Err(PutNewConflict) => return Ok(false),
        };
        let update = loop {
            if let Poll::Ready(update) = context.step(&mut CopyBudget::from_reds(CONTEXT_REDS)) {
                break update?;
            }
        };
        self.publish(update);
        Ok(true)
    }

    /// `persistent_term:erase/1`.
    pub fn erase(&mut self, key: Term) -> bool {
        // SAFETY: this thread is the only updater.
        let Some(mut context) = (unsafe { self.store.erase_context(key) }) else {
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

    fn publish(&mut self, update: arinsal_pterm::TableUpdate) {
        // SAFETY: this thread is the only updater; the table update runs at once, as after
        // thread progress, and its delete op is kept for `thread_progress`.
        unsafe {
            let data = self.store.schedule_update(update);
            if let Some((delete, _later_op, _cleanup_bytes)) = self.store.table_updater(data) {
                self.deletes.push(delete);
            }
        }
    }

    /// Run the delete ops once no reader can hold what they free. Returns the number of literal
    /// areas queued for the literal area collector.
    pub fn thread_progress(&mut self) -> usize {
        self.deletes
            .drain(..)
            // SAFETY: every reader of the replaced tables and literals has finished.
            .map(|delete| unsafe { self.store.scheduled_deleter(delete) })
            .sum()
    }
}

/// `persistent_term:info/0`: the count and the bytes of the table and its literal areas.
// Port of erts/emulator/beam/erl_bif_persistent.c (do_info), OTP-29.1.1.
#[allow(dead_code)]
pub fn info(store: &Store) -> (usize, usize) {
    // SAFETY: the test thread is the only updater.
    let table = unsafe { store.trap_table() };
    let mut memory = table.bytes();
    let mut index = 0;
    while let Some((next, bucket)) = table.entry_from(index) {
        memory += bucket.bytes();
        index = next;
    }
    (table.len(), memory)
}
