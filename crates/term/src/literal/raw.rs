//! Port of erts/emulator/beam/global.h (ErtsLiteralArea), OTP-29.1.1.
use super::{ErtsLiteralArea, LiteralAreaOwner, LiteralChunk};
use std::ptr::NonNull;

impl LiteralChunk {
    /// Zero the reserved part of this uniquely owned chunk.
    pub(crate) fn initialize_words(&mut self, start: usize, end: usize) -> bool {
        if start > end || end > self.words {
            return false;
        }
        for index in start..end {
            // SAFETY: this exclusive chunk owns the checked reserved range.
            unsafe { self.as_ptr().add(index).write(0) };
        }
        true
    }
}

impl LiteralAreaOwner {
    pub(super) fn set_end(&mut self, end: usize) {
        // SAFETY: the exclusive owner is initializing its live literal-area header.
        unsafe { (&raw mut (*self.as_ptr()).end).write(end) };
    }

    pub(crate) fn set_off_heap(&mut self, head: usize) {
        // SAFETY: the exclusive owner is initializing its live literal-area header.
        unsafe { (&raw mut (*self.as_ptr()).off_heap).write(head) };
    }
}

// Port of erts/emulator/beam/global.h (ERTS_LITERAL_AREA_ALLOC_SIZE), OTP-29.1.1.
pub(super) fn initialize_chunk(base: NonNull<u8>, words: usize, bytes: usize) -> LiteralChunk {
    // SAFETY: the fresh literal allocation fits the header and the trailing words.
    unsafe {
        base.cast::<ErtsLiteralArea>()
            .as_ptr()
            .write(ErtsLiteralArea {
                off_heap: 0,
                end: base.as_ptr().add(bytes) as usize,
                start: [],
            });
    }
    LiteralChunk {
        base: base.as_ptr() as usize,
        words,
    }
}
