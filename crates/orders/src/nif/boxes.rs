//! `std::boxed::Box` for the shipped code that releases what other threads may still use.

use crate::model::{Memory, alloc_block, order};
use std::cell::RefCell;
use std::collections::BTreeMap;

/// `std::boxed::Box` of a value that threads reach by its address: [`uses`] finds its [`Memory`].
pub struct Box<T>(*mut T);

thread_local! {
    /// The boxes of an order by the address of their value.
    static BOXES: RefCell<(u32, BTreeMap<usize, &'static Memory>)> =
        const { RefCell::new((0, BTreeMap::new())) };
}

fn boxes<R>(f: impl FnOnce(&mut BTreeMap<usize, &'static Memory>) -> R) -> R {
    BOXES.with(|boxes| {
        let mut boxes = boxes.borrow_mut();
        if boxes.0 != order() {
            *boxes = (order(), BTreeMap::new());
        }
        f(&mut boxes.1)
    })
}

/// A thread uses what is at `pointer`: an error if a [`Box`] there was released, or if nothing
/// orders the use after its making and before its release.
#[track_caller]
pub fn uses<T>(pointer: *const T) {
    if let Some(memory) = boxes(|boxes| boxes.get(&pointer.addr()).copied()) {
        memory.read();
    }
}

impl<T> Box<T> {
    /// The value and its [`Memory`] stay until the end of the order.
    pub fn new(value: T) -> Self {
        let block = alloc_block(size_of::<T>()).cast::<T>();
        // SAFETY: a fresh block of this size, aligned to 128 bytes.
        unsafe { block.write(value) };
        let memory = alloc_block(size_of::<Memory>()).cast::<Memory>();
        // SAFETY: as above; the reference is dropped with the order.
        let memory: &'static Memory = unsafe {
            memory.write(Memory::new());
            &*memory
        };
        boxes(|boxes| boxes.insert(block.addr(), memory));
        memory.write();
        Self(block)
    }
    pub fn into_raw(this: Self) -> *mut T {
        let pointer = this.0;
        std::mem::forget(this);
        pointer
    }
    pub unsafe fn from_raw(pointer: *mut T) -> Self {
        Self(pointer)
    }
}

impl<T> Drop for Box<T> {
    fn drop(&mut self) {
        let memory = boxes(|boxes| boxes[&self.0.addr()]);
        memory.release();
        // SAFETY: released once, or `release` has failed.
        unsafe { std::ptr::drop_in_place(self.0) };
    }
}
