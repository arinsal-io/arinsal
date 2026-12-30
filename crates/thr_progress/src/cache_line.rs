//! Globals that threads write while the node runs, on cache lines of their own.
//!
//! Port of erts/emulator/beam/sys.h (`erts_align_attribute`) and erl_alloc.h
//! (`ERTS_CACHE_LINE_SIZE`), and of the `union { ...; char align__[...]; }` around the
//! globals that use them, OTP-29.1.1.
//!
//! erts separates its globals from both sides: `ERTS_WRITE_UNLIKELY` puts those that are only
//! read into the section `ERTS_LOW_WRITE`, and the most contended of the written ones are
//! aligned and padded. Without either, the linker decides whether a word that every scheduler
//! reads shares its line with one that a scheduler writes at each wait. The type does it from
//! one side only, for every written global: nothing else can be in its lines, so a global that
//! is only read needs neither a section nor a mark.

use std::ops::Deref;

/// The distance that keeps two globals from disturbing each other. erts takes 64 bytes on every
/// platform (`ASSUMED_CACHE_LINE_SIZE`, configure.ac). Here it is 128: the line of Apple's arm64
/// cores, and on x86 the pair of 64-byte lines that the adjacent-line prefetcher loads together.
pub const ERTS_GLOBAL_LINE_SIZE: usize = 128;

/// `union { T; char align__[...]; } erts_align_attribute(ERTS_CACHE_LINE_SIZE)`: a value on
/// lines of its own, at offset 0. A global gets it from [`erts_cache_aligned!`](crate::erts_cache_aligned).
#[repr(C, align(128))]
pub struct ErtsCacheAligned<T>(T);

const _: () = assert!(align_of::<ErtsCacheAligned<u8>>() == ERTS_GLOBAL_LINE_SIZE);

impl<T> ErtsCacheAligned<T> {
    /// The value on lines of its own.
    pub const fn new(value: T) -> Self {
        Self(value)
    }
}

impl<T> Deref for ErtsCacheAligned<T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        &self.0
    }
}

/// Declares a global that is written while the node runs: an [`ErtsCacheAligned`] static.
///
/// The reference in `KEEP_LINES` keeps the padding. LLVM's GlobalOpt splits a static that is only
/// loaded and stored into the parts that are accessed, and gives the padding to whatever the linker
/// places next; without the reference `erts_thr_prgr__.current` was eight bytes long in the release
/// build. The attribute `#[used]` is on the reference, not on the global: it makes a symbol
/// external to the link-time optimiser, and position-independent code then loads the address of
/// the global from the GOT before each access.
/// `crates/vm/tests/process/shared_globals.rs` looks at the addresses and the symbols in the built
/// binary.
#[macro_export]
macro_rules! erts_cache_aligned {
    ($(#[$attribute:meta])* $visibility:vis static $name:ident: $type:ty = $value:expr;) => {
        $(#[$attribute])*
        $visibility static $name: $crate::ErtsCacheAligned<$type> =
            $crate::ErtsCacheAligned::new($value);
        const _: () = {
            #[used]
            static KEEP_LINES: &$crate::ErtsCacheAligned<$type> = &$name;
        };
    };
}
