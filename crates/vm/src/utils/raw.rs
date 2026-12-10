//! Port of erts/emulator/beam/utils.c (saved_emu_args, erts_save_emu_args), OTP-29.1.1.

use arinsal_thr_progress::InitOnceStatic;
use std::{ptr, slice};

#[repr(C)]
pub(super) struct ErtsEmuArg {
    sz: usize,
    ptr: *const u8,
}

#[repr(C)]
pub(super) struct ErtsEmuArgs {
    argc: libc::c_int,
    arg: *const ErtsEmuArg,
    no_bytes: usize,
}

// SAFETY: erl_init publishes an immutable, permanent allocation before starting threads.
unsafe impl Send for ErtsEmuArgs {}
// SAFETY: the published allocation has no writers for the life of the runtime.
unsafe impl Sync for ErtsEmuArgs {}

static SAVED_EMU_ARGS: InitOnceStatic<ErtsEmuArgs> = InitOnceStatic::with_value(ErtsEmuArgs {
    argc: 0,
    arg: ptr::null(),
    no_bytes: 0,
});

/// Saves descriptors and NUL-terminated argument bytes in one permanent allocation.
// Port of erts/emulator/beam/utils.c:3215 (erts_save_emu_args), OTP-29.1.1.
pub(crate) fn erts_save_emu_args(argv: &[String]) {
    let argc = libc::c_int::try_from(argv.len()).expect("argc fits in int");
    let arg_bytes = argv.len() * size_of::<ErtsEmuArg>();
    let mut arg_sz = [0; 100];
    let mut no_bytes = 0;
    for (index, arg) in argv.iter().enumerate() {
        let sz = arg.len();
        if index < arg_sz.len() {
            arg_sz[index] = sz;
        }
        no_bytes += sz;
    }
    let size = arg_bytes + no_bytes + argv.len();
    // SAFETY: this is the permanent argv storage, allocated before the ERTS allocators exist.
    let block = unsafe { libc::malloc(size) }.cast::<u8>();
    if block.is_null() {
        arinsal_term::erts_exit(
            arinsal_term::ExitMode::Abort,
            "malloc failed to allocate memory",
        );
    }
    let args = block.cast::<ErtsEmuArg>();
    let mut dst = block.wrapping_add(arg_bytes);
    for (index, arg) in argv.iter().enumerate() {
        let sz = if index < arg_sz.len() {
            arg_sz[index]
        } else {
            arg.len()
        };
        // SAFETY: the first part of the allocation holds one descriptor per argument. The
        // remaining part holds each argument's bytes and its NUL terminator.
        unsafe {
            args.add(index).write(ErtsEmuArg { sz, ptr: dst });
            ptr::copy_nonoverlapping(arg.as_ptr(), dst, sz);
            dst.add(sz).write(0);
        }
        dst = dst.wrapping_add(sz + 1);
    }
    debug_assert_eq!(dst, block.wrapping_add(size));
    SAVED_EMU_ARGS.init(ErtsEmuArgs {
        argc,
        arg: args,
        no_bytes,
    });
}

pub(super) fn saved_emu_args() -> &'static ErtsEmuArgs {
    SAVED_EMU_ARGS.get()
}

impl ErtsEmuArgs {
    pub(super) fn no_bytes(&self) -> usize {
        self.no_bytes
    }

    pub(super) fn args(&self) -> &[ErtsEmuArg] {
        if self.argc == 0 {
            return &[];
        }
        // SAFETY: erts_save_emu_args allocated and filled all argc descriptors permanently.
        unsafe { slice::from_raw_parts(self.arg, self.argc as usize) }
    }
}

impl ErtsEmuArg {
    pub(super) fn as_bytes(&self) -> &[u8] {
        // SAFETY: erts_save_emu_args copied exactly sz bytes into this permanent string.
        unsafe { slice::from_raw_parts(self.ptr, self.sz) }
    }
}
