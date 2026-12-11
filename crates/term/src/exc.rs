//! Exit codes and exception flags of a process (`c_p->freason`).
//!
//! Port of erts/emulator/beam/error.h, OTP-29.1.1. The class is in bits 0..2
//! (`EXTAG_*`), the flags above it (`EXF_*`), and the index into the short-hand error table
//! from bit 10 (`GET_EXC_INDEX`).

/// The primary exception class stored in `freason`.
// Port of the `EXC_ERROR`, `EXC_EXIT`, and `EXC_THROWN` classes in erts/emulator/beam/error.h,
// OTP-29.1.1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// `error` (`EXTAG_ERROR`).
    Error,
    /// `exit` (`EXTAG_EXIT`).
    Exit,
    /// `throw` (`EXTAG_THROWN`).
    Throw,
}

/// Class tag: `error`.
pub const EXTAG_ERROR: u64 = 0;
/// Class tag: `exit`.
pub const EXTAG_EXIT: u64 = 1;
/// Class tag: `throw`.
pub const EXTAG_THROWN: u64 = 2;
/// Mask of the class bits (`EXC_CLASSBITS`).
pub const EXC_CLASSBITS: u64 = 3;

const EXF_OFFSET: u32 = 2;
/// Ignore catches.
pub const EXF_PANIC: u64 = 1 << EXF_OFFSET;
/// Nonlocal return.
pub const EXF_THROWN: u64 = 1 << (EXF_OFFSET + 1);
/// Write to the logger on termination.
pub const EXF_LOG: u64 = 1 << (EXF_OFFSET + 2);
/// Occurred in native code.
pub const EXF_NATIVE: u64 = 1 << (EXF_OFFSET + 3);
/// Flags retained by `PRIMARY_EXCEPTION`.
pub const EXF_PRIMARY: u64 = EXF_PANIC | EXF_THROWN | EXF_LOG | EXF_NATIVE;
/// Save the stacktrace in internal form.
pub const EXF_SAVETRACE: u64 = 1 << (EXF_OFFSET + 4);
/// Has an argument list for the top of the trace.
pub const EXF_ARGLIST: u64 = 1 << (EXF_OFFSET + 5);
/// Restore the original BIF or NIF after a native-function wrapper fails.
pub const EXF_RESTORE_NFUNC: u64 = 1 << (EXF_OFFSET + 6);
/// Has extended error information; `raw_raise` of a stacktrace uses it.
pub const EXF_HAS_EXT_INFO: u64 = 1 << (EXF_OFFSET + 7);

/// Keeps the class and primary flags, as `PRIMARY_EXCEPTION` does in `error.h`.
pub const fn primary_exception(freason: u64) -> u64 {
    freason & (EXF_PRIMARY | EXC_CLASSBITS)
}

/// Bit position of the error-table index.
pub const EXC_OFFSET: u32 = 10;
/// Mask of the error-table index (`EXC_INDEXBITS`).
pub const EXC_INDEXBITS: u64 = 0x1f << EXC_OFFSET;

/// `GET_EXC_INDEX`.
pub const fn exc_index(freason: u64) -> u64 {
    (freason & EXC_INDEXBITS) >> EXC_OFFSET
}

/// Initial value of `freason`: no exception.
pub const EXC_NULL: u64 = 0;
const EXC_PRIMARY: u64 = EXF_SAVETRACE;
/// Generic error, reason in `fvalue`.
pub const EXC_ERROR: u64 = EXC_PRIMARY | EXTAG_ERROR | EXF_LOG;
/// Internal runtime error that bypasses `try`/`catch` handlers.
// Port of erts/emulator/beam/error.h (`EXC_INTERNAL_ERROR`), OTP-29.1.1.
pub const EXC_INTERNAL_ERROR: u64 = (2 << EXC_OFFSET) | EXC_ERROR | EXF_PANIC;
/// Generic exit, reason in `fvalue`.
pub const EXC_EXIT: u64 = EXC_PRIMARY | EXTAG_EXIT;
/// Normal exit (`EXC_NORMAL` in erts/emulator/beam/error.h, OTP-29.1.1).
pub const EXC_NORMAL: u64 = (1 << EXC_OFFSET) | EXC_EXIT;
/// Generic nonlocal return, thrown term in `fvalue`.
pub const EXC_THROWN: u64 = EXC_PRIMARY | EXTAG_THROWN | EXF_THROWN;
/// Error with a given arglist term (`error/2`).
pub const EXC_ERROR_2: u64 = EXC_ERROR | EXF_ARGLIST;
/// Error with a given arglist term and extended error info (`error/3`).
pub const EXC_ERROR_3: u64 = EXC_ERROR | EXF_ARGLIST | EXF_HAS_EXT_INFO;

const fn coded(index: u64) -> u64 {
    (index << EXC_OFFSET) | EXC_ERROR
}
/// Bad argument to a BIF.
pub const EXC_BADARG: u64 = coded(3);
/// Bad arithmetic.
pub const EXC_BADARITH: u64 = coded(4);
/// Bad match in a function body.
pub const EXC_BADMATCH: u64 = coded(5);
/// No matching function head.
pub const EXC_FUNCTION_CLAUSE: u64 = coded(6);
/// No matching case clause.
pub const EXC_CASE_CLAUSE: u64 = coded(7);
/// No matching if clause.
pub const EXC_IF_CLAUSE: u64 = coded(8);
/// No function of that arity.
pub const EXC_UNDEF: u64 = coded(9);
/// Not a fun.
pub const EXC_BADFUN: u64 = coded(10);
/// Fun called with the wrong arity.
pub const EXC_BADARITY: u64 = coded(11);
/// Bad time out value.
// Port of erts/emulator/beam/error.h (EXC_TIMEOUT_VALUE), OTP-29.1.1.
pub const EXC_TIMEOUT_VALUE: u64 = coded(12);
/// No such process.
// Port of erts/emulator/beam/error.h (EXC_NOPROC), OTP-29.1.1.
pub const EXC_NOPROC: u64 = coded(13);
/// Not distributed.
// Port of erts/emulator/beam/error.h (EXC_NOTALIVE), OTP-29.1.1.
pub const EXC_NOTALIVE: u64 = coded(14);
/// Ran out of something.
pub const EXC_SYSTEM_LIMIT: u64 = coded(15);
/// No matching try clause.
pub const EXC_TRY_CLAUSE: u64 = coded(16);
/// Not supported.
pub const EXC_NOTSUP: u64 = coded(17);
/// Bad map.
pub const EXC_BADMAP: u64 = coded(18);
/// Bad key in a map.
pub const EXC_BADKEY: u64 = coded(19);
/// Bad record.
pub const EXC_BADRECORD: u64 = coded(20);
/// Bad record field.
pub const EXC_BADFIELD: u64 = coded(21);
/// Record field with no value.
pub const EXC_NOVALUE: u64 = coded(22);

/// BIF trap to Erlang code (`TRAP`).
pub const TRAP: u64 = 1 << EXC_OFFSET;

/// The class tag of an `freason` (`GET_EXC_CLASS`).
pub const fn exc_class(freason: u64) -> u64 {
    freason & EXC_CLASSBITS
}

/// `c_p->freason` and `c_p->fvalue`: adjacent in erts `struct process` (erl_process.h)
/// so ARM BeamAsm can `stp` them. `ftrace` is later in the process (`offsetof` 288 on
/// x86_64), not packed here.
// Port of erts/emulator/beam/erl_process.h (`freason`, `fvalue`), OTP-29.1.1.
#[repr(C)]
#[derive(Debug)]
pub struct ExcFields {
    /// Exit code with class bits and `EXF_*` flags; zero is no exception.
    pub freason: u64,
    /// Exception value term.
    pub fvalue: crate::Term,
}

impl Default for ExcFields {
    // Port of erts/emulator/beam/erl_process.c (erts_init_empty_process), OTP-29.1.1.
    fn default() -> Self {
        Self {
            freason: EXC_NULL,
            fvalue: crate::Term::NIL,
        }
    }
}
