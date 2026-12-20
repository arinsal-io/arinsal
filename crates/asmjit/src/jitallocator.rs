//! Port of erts/emulator/asmjit/core/jitallocator.cpp, OTP-29.1.1.
//! BeamAsm uses a single pool with initial padding and default granularity.

use core::fmt;

#[allow(unsafe_code)]
mod raw;
pub use raw::{JitAllocator, Span, allocator, init_allocator};

const GRANULARITY: usize = 64;
const GRANULARITY_LOG2: u32 = GRANULARITY.trailing_zeros();
const BLOCK_SIZE: usize = 32 << 20;
const MAX_BLOCK_SIZE: usize = 64 << 20;
const MAX_REQUEST_SIZE: usize = u32::MAX as usize / 2;
const INITIAL_AREA_START: u32 = 1;
const WORD_BITS: u32 = u64::BITS;

/// Errors from AsmJit executable memory or access to an owned span.
#[derive(Debug)]
pub enum ExecError {
    /// BeamAsm has not published an allocator.
    NotInitialized,
    /// The aligned allocation size is zero.
    InvalidSize,
    /// The request exceeds AsmJit's supported span size.
    RequestTooLarge,
    /// A virtual-memory operation failed.
    MappingFailed(std::io::Error),
    /// A Mach virtual-memory operation failed.
    ProtectionFailed(i32),
    /// The allocator could not allocate metadata.
    OutOfMemory,
    /// A write exceeds the executable span.
    OutOfBounds {
        offset: usize,
        len: usize,
        capacity: usize,
    },
    /// The RX address does not identify an allocated span.
    InvalidSpan,
    /// The platform does not provide the requested mapping.
    UnsupportedTarget,
    /// No executable mapping landed inside the window a span must lie in
    /// ([`JitAllocator::alloc_within`]).
    OutOfReach,
}

impl fmt::Display for ExecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotInitialized => f.write_str("executable memory allocator is not initialized"),
            Self::InvalidSize => f.write_str("executable memory size must be nonzero"),
            Self::RequestTooLarge => f.write_str("executable memory request is too large"),
            Self::MappingFailed(error) => write!(f, "executable memory mapping failed: {error}"),
            Self::ProtectionFailed(code) => write!(f, "Mach virtual memory error {code}"),
            Self::OutOfMemory => f.write_str("executable memory allocator is out of memory"),
            Self::OutOfBounds {
                offset,
                len,
                capacity,
            } => write!(
                f,
                "range [{offset}..{}) exceeds executable span capacity {capacity}",
                offset.saturating_add(*len)
            ),
            Self::InvalidSpan => f.write_str("executable span is not allocated"),
            Self::UnsupportedTarget => {
                f.write_str("executable mapping is unsupported on this target")
            }
            Self::OutOfReach => f.write_str("no executable mapping inside the requested window"),
        }
    }
}

impl std::error::Error for ExecError {}

impl From<ExecError> for std::io::Error {
    fn from(error: ExecError) -> Self {
        use std::io::ErrorKind;
        match error {
            ExecError::MappingFailed(error) => error,
            ExecError::OutOfMemory => ErrorKind::OutOfMemory.into(),
            ExecError::InvalidSize | ExecError::RequestTooLarge | ExecError::OutOfBounds { .. } => {
                Self::new(ErrorKind::InvalidInput, error)
            }
            ExecError::InvalidSpan => Self::new(ErrorKind::NotFound, error),
            ExecError::UnsupportedTarget => Self::new(ErrorKind::Unsupported, error),
            ExecError::ProtectionFailed(_) | ExecError::NotInitialized | ExecError::OutOfReach => {
                Self::other(error)
            }
        }
    }
}

// Port of erts/emulator/asmjit/core/jitallocator.cpp (BitVectorRangeIterator), OTP-29.1.1.
struct BitVectorRangeIterator<'a> {
    words: &'a [u64],
    index: u32,
    end: u32,
    word: u64,
}

impl<'a> BitVectorRangeIterator<'a> {
    fn new(words: &'a [u64], start: u32, end: u32) -> Self {
        let index = start / WORD_BITS * WORD_BITS;
        let word = if index < end {
            !words[(index / WORD_BITS) as usize] & (u64::MAX << (start % WORD_BITS))
        } else {
            0
        };
        Self {
            words,
            index,
            end,
            word,
        }
    }

    fn next_range(&mut self, hint: u32) -> Option<(u32, u32)> {
        while self.word == 0 {
            self.index += WORD_BITS;
            if self.index >= self.end {
                return None;
            }
            self.word = !self.words[(self.index / WORD_BITS) as usize];
        }

        let first = self.word.trailing_zeros();
        let start = self.index + first;
        self.word ^= u64::MAX << first;

        if self.word != 0 {
            let last = self.word.trailing_zeros();
            self.word ^= u64::MAX << last;
            return Some((start, (self.index + last).min(self.end)));
        }

        let mut end = (self.index + WORD_BITS).min(self.end);
        while end - start < hint {
            self.index += WORD_BITS;
            if self.index >= self.end {
                break;
            }
            self.word = !self.words[(self.index / WORD_BITS) as usize];
            if self.word != u64::MAX {
                let last = (!self.word).trailing_zeros();
                end = (self.index + last).min(self.end);
                self.word ^= !(u64::MAX << last);
                break;
            }
            end = (self.index + WORD_BITS).min(self.end);
            self.word = 0;
        }
        Some((start, end))
    }
}

// Port of erts/emulator/asmjit/support/support.h (bit_vector_fill, bit_vector_clear), OTP-29.1.1.
fn set_range(words: &mut [u64], start: u32, end: u32, set: bool) {
    let first = (start / WORD_BITS) as usize;
    let last = ((end - 1) / WORD_BITS) as usize;
    let first_mask = u64::MAX << (start % WORD_BITS);
    let last_mask = u64::MAX >> ((WORD_BITS - end % WORD_BITS) % WORD_BITS);
    if first == last {
        set_word(&mut words[first], first_mask & last_mask, set);
    } else {
        set_word(&mut words[first], first_mask, set);
        words[first + 1..last].fill(if set { u64::MAX } else { 0 });
        set_word(&mut words[last], last_mask, set);
    }
}

fn set_word(word: &mut u64, mask: u64, set: bool) {
    if set {
        *word |= mask;
    } else {
        *word &= !mask;
    }
}

// Port of erts/emulator/asmjit/support/support.h (bit_vector_index_of), OTP-29.1.1.
fn stop_area(words: &[u64], start: u32) -> Option<u32> {
    let first = (start / WORD_BITS) as usize;
    let word = words[first] & (u64::MAX << (start % WORD_BITS));
    if word != 0 {
        return Some(first as u32 * WORD_BITS + word.trailing_zeros() + 1);
    }
    for (index, word) in words.iter().enumerate().skip(first + 1) {
        if *word != 0 {
            return Some(index as u32 * WORD_BITS + word.trailing_zeros() + 1);
        }
    }
    None
}
