//! `ErtsCodePtr`: an instruction or continuation pointer into BEAM/BeamAsm code, and its `Term` encoding as a CP.
//!
//! Port of erts/emulator/beam/sys.h (`ErtsCodePtr`), beam_code.h and erl_term.h (`_is_legal_cp`, `make_cp`, `is_CP`, `cp_val`), OTP-29.1.1.

use crate::Term;

/// `ErtsCodePtr`: an instruction or continuation pointer into BEAM/BeamAsm code (`const void *`).
// Port of erts/emulator/beam/sys.h:465 (`typedef const void *ErtsCodePtr`),
// beam_code.h, and erl_term.h:1373-1383 (`_is_legal_cp`, `make_cp`, `is_CP`, `cp_val`),
// OTP-29.1.1.
#[repr(transparent)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct ErtsCodePtr(*const core::ffi::c_void);

impl ErtsCodePtr {
    /// Null code pointer (`NULL`).
    pub const NULL: Self = Self(core::ptr::null());

    /// Construct a code pointer from a raw code address.
    #[inline(always)]
    pub const fn from_addr(addr: usize) -> Self {
        Self(addr as *const core::ffi::c_void)
    }

    /// Construct a code pointer from a raw C pointer (`const void *`).
    #[inline(always)]
    pub const fn from_ptr(ptr: *const core::ffi::c_void) -> Self {
        Self(ptr)
    }

    /// Raw C pointer representation (`ErtsCodePtr` in FFI).
    #[inline(always)]
    pub const fn as_ptr(self) -> *const core::ffi::c_void {
        self.0
    }

    /// Numeric code address (`0` when null).
    #[inline(always)]
    pub fn addr(self) -> usize {
        self.0 as usize
    }

    /// Whether this code pointer is null.
    #[inline(always)]
    pub fn is_null(self) -> bool {
        self.0.is_null()
    }

    /// Non-null numeric address, or `None` when null.
    #[inline(always)]
    pub fn non_null_addr(self) -> Option<usize> {
        let addr = self.addr();
        (addr != 0).then_some(addr)
    }

    /// `_is_legal_cp`: whether the low two tag bits (`_CPMASK`) are zero so this code pointer
    /// can be stored as a tagged CP word on an Erlang stack.
    // Port of erts/emulator/beam/erl_term.h:1373 (`_is_legal_cp`), OTP-29.1.1.
    #[inline(always)]
    pub fn is_legal_cp(self) -> bool {
        is_cp(self.addr() as u64)
    }

    /// `make_cp(x)`: encode a legal continuation pointer as a stack `Term`.
    // Port of erts/emulator/beam/erl_term.h:1374-1376 (`make_cp`) and erl_term.c:214, OTP-29.1.1.
    #[inline(always)]
    pub fn make_cp(self) -> Term {
        debug_assert!(
            self.is_legal_cp(),
            "make_cp: unaligned code pointer {:p}",
            self.0
        );
        Term(self.addr() as u64)
    }

    /// `cp_val(x)`: decode a stack `Term` carrying a CP back into an `ErtsCodePtr`.
    // Port of erts/emulator/beam/erl_term.h:1381-1383 (`cp_val`) and erl_term.c:215, OTP-29.1.1.
    #[inline(always)]
    pub fn from_cp(word: Term) -> Self {
        debug_assert!(is_cp(word.0), "cp_val: word {:#x} is not a CP", word.0);
        Self::from_addr(usize::try_from(word.0).unwrap())
    }
}

impl Default for ErtsCodePtr {
    #[inline(always)]
    fn default() -> Self {
        Self::NULL
    }
}

/// `is_CP(x)`: whether a raw word has the continuation-pointer tag bits (`0b00`) used by erts.
// Port of erts/emulator/beam/erl_term.h:1378-1379 (`is_CP`), OTP-29.1.1.
#[inline(always)]
pub const fn is_cp(word: u64) -> bool {
    word & 3 == 0
}

/// `make_cp(x)`: encode a legal continuation pointer as a stack `Term`.
// Port of erts/emulator/beam/erl_term.h:1374-1376 (`make_cp`) and erl_term.c:214, OTP-29.1.1.
#[inline(always)]
pub fn make_cp(ptr: ErtsCodePtr) -> Term {
    ptr.make_cp()
}

/// `cp_val(x)`: decode a stack `Term` carrying a CP back into an `ErtsCodePtr`.
// Port of erts/emulator/beam/erl_term.h:1381-1383 (`cp_val`) and erl_term.c:215, OTP-29.1.1.
#[inline(always)]
pub fn cp_val(word: Term) -> ErtsCodePtr {
    ErtsCodePtr::from_cp(word)
}
