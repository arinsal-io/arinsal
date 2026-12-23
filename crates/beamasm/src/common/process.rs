//! `offsetof(Process, field)` of the fields native code addresses through `c_p`, the same
//! compile-time constants on every architecture.
//!
//! Port of erts/emulator/beam/erl_process.h (struct process), OTP-29.1.1: Arinsal's
//! `ProcessHeader` is the native prefix of the process.

use crate::ProcessHeader;
use core::mem::offset_of;

/// `offsetof(Process, htop)`.
pub const HTOP: i32 = offset_of!(ProcessHeader, htop) as i32;
/// `offsetof(Process, stop)`.
pub const STOP: i32 = offset_of!(ProcessHeader, stop) as i32;
/// `offsetof(Process, heap)`.
pub const HEAP: i32 = offset_of!(ProcessHeader, heap) as i32;
/// `offsetof(Process, hend)`.
pub const HEND: i32 = offset_of!(ProcessHeader, hend) as i32;
/// `offsetof(Process, fcalls)`.
pub const FCALLS: i32 = offset_of!(ProcessHeader, fcalls) as i32;
/// `offsetof(Process, freason)`.
pub const FREASON: i32 = offset_of!(ProcessHeader, exc.freason) as i32;
/// `offsetof(Process, fvalue)`.
pub const FVALUE: i32 = offset_of!(ProcessHeader, exc.fvalue) as i32;
/// `offsetof(Process, ftrace)`.
pub const FTRACE: i32 = offset_of!(ProcessHeader, ftrace) as i32;
/// `offsetof(Process, frame_pointer)` (`ERLANG_FRAME_POINTERS`: the x86-64 JIT on Linux).
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
pub const FRAME_POINTER: i32 = offset_of!(ProcessHeader, frame_pointer) as i32;
/// `offsetof(Process, i)`.
pub const I: i32 = offset_of!(ProcessHeader, i) as i32;
/// `offsetof(Process, arity)`.
pub const ARITY: i32 = offset_of!(ProcessHeader, arity) as i32;
/// `offsetof(Process, current)`.
pub const CURRENT: i32 = offset_of!(ProcessHeader, current) as i32;
/// `offsetof(Process, common.id)`.
pub const SELF_PID: i32 = offset_of!(ProcessHeader, common.id) as i32;
/// `offsetof(Process, flags)`.
pub const FLAGS: i32 = offset_of!(ProcessHeader, flags) as i32;
/// `offsetof(Process, catches)`.
// Port of erts/emulator/beam/erl_process.h (struct process), OTP-29.1.1.
pub const CATCHES: i32 = offset_of!(ProcessHeader, catches) as i32;
/// `offsetof(Process, mbuf)`.
pub const MBUF: i32 = offset_of!(ProcessHeader, mbuf) as i32;
/// `offsetof(Process, mbuf_sz)`.
pub const MBUF_SZ: i32 = offset_of!(ProcessHeader, mbuf_sz) as i32;
/// `offsetof(Process, high_water)`.
pub const HIGH_WATER: i32 = offset_of!(ProcessHeader, high_water) as i32;
/// `offsetof(Process, bin_vheap_sz)`. The process starts with its `ProcessHeap` (the VM
/// asserts `offset_of!(Process, heap) == 0`), so the heap's offsets are `c_p`'s.
pub const BIN_VHEAP_SZ: i32 = arinsal_term::ProcessHeap::BIN_VHEAP_SIZE_OFFSET as i32;
/// `offsetof(Process, off_heap.overhead)`, see [`BIN_VHEAP_SZ`].
pub const OFF_HEAP_OVERHEAD: i32 = arinsal_term::ProcessHeap::OFF_HEAP_OVERHEAD_OFFSET as i32;
/// `offsetof(Process, old_heap)`, see [`BIN_VHEAP_SZ`].
pub const OLD_HEAP: i32 = arinsal_term::ProcessHeap::OLD_HEAP_OFFSET as i32;
/// `offsetof(Process, old_htop)`, see [`BIN_VHEAP_SZ`].
pub const OLD_HTOP: i32 = arinsal_term::ProcessHeap::OLD_HTOP_OFFSET as i32;
/// `offsetof(Process, bin_old_vheap)`, see [`BIN_VHEAP_SZ`].
pub const BIN_OLD_VHEAP: i32 = arinsal_term::ProcessHeap::BIN_OLD_VHEAP_OFFSET as i32;
/// `offsetof(Process, def_arg_reg[5])`.
pub const DEF_ARG_REG5: i32 = arinsal_term::ProcessHeap::DEF_ARG_REG5_OFFSET as i32;
/// `offsetof(Process, sig_qs.save)`.
pub const SIGQ_SAVE: i32 = arinsal_term::ProcessHeap::SIGQ_SAVE_OFFSET as i32;
/// `offsetof(Process, state)`.
pub const STATE: i32 = arinsal_term::ProcessHeap::STATE_OFFSET as i32;

const _: () = assert!(
    FLAGS as usize == arinsal_term::ProcessHeap::FLAGS_OFFSET
        && MBUF_SZ as usize == arinsal_term::ProcessHeap::MBUF_SZ_OFFSET
);

/// erts 29.1.1 x86_64 Linux `struct process` offsets of every field native code addresses
/// (`erl +JDdump true` `[r13+N]`, gdb `ptype /o`). Without `ERLANG_FRAME_POINTERS` there
/// is no `frame_pointer` and every later field is [`erts_host_offset`] one word lower.
pub const ERTS_X86_64_PROCESS_OFFSETS: &[(&str, i32)] = &[
    ("common.id", 0),
    ("htop", 80),
    ("stop", 88),
    ("frame_pointer", 96),
    ("freason", 104),
    ("fvalue", 112),
    ("fcalls", 120),
    ("flags", 124),
    ("arity", 133),
    ("def_arg_reg[5]", 184),
    ("heap", 192),
    ("hend", 200),
    ("i", 248),
    ("catches", 256),
    ("ftrace", 288),
    ("sig_qs.save", 328),
    ("current", 464),
    ("high_water", 488),
    ("off_heap.overhead", 528),
    ("mbuf", 544),
    ("mbuf_sz", 568),
    ("bin_vheap_sz", 584),
    ("state", 624),
];

/// The host erts offset of a field at x86-64 Linux offset `x86_64_linux` (after
/// `frame_pointer` at 96, one word lower without `ERLANG_FRAME_POINTERS`).
pub const fn erts_host_offset(x86_64_linux: i32) -> i32 {
    if x86_64_linux > 96 {
        x86_64_linux - arinsal_term::NO_FRAME_POINTER_SHIFT as i32
    } else {
        x86_64_linux
    }
}

#[cfg(test)]
mod erts_layout {
    use super::*;

    fn prefix_offset(field: &str) -> Option<i32> {
        Some(match field {
            "common.id" => SELF_PID,
            "htop" => HTOP,
            "stop" => STOP,
            #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
            "frame_pointer" => FRAME_POINTER,
            "freason" => FREASON,
            "fvalue" => FVALUE,
            "fcalls" => FCALLS,
            "flags" => FLAGS,
            "arity" => ARITY,
            "heap" => HEAP,
            "hend" => HEND,
            "i" => I,
            "catches" => CATCHES,
            "ftrace" => FTRACE,
            "current" => CURRENT,
            "high_water" => HIGH_WATER,
            "off_heap.overhead" => OFF_HEAP_OVERHEAD,
            "mbuf" => MBUF,
            "mbuf_sz" => MBUF_SZ,
            "bin_vheap_sz" => BIN_VHEAP_SZ,
            "def_arg_reg[5]" => DEF_ARG_REG5,
            "sig_qs.save" => SIGQ_SAVE,
            "state" => STATE,
            _ => unreachable!("unknown process field {field}"),
        })
    }

    /// `ProcessHeader` / `process::` offsets versus erts 29.1.1 on this host.
    #[test]
    fn process_header_matches_erts_x86_64() {
        let mut mismatches = Vec::new();
        for &(name, erts) in ERTS_X86_64_PROCESS_OFFSETS {
            if name == "frame_pointer" && !cfg!(all(target_arch = "x86_64", target_os = "linux")) {
                continue;
            }
            let erts = erts_host_offset(erts);
            match prefix_offset(name) {
                None => mismatches.push((name, erts, None)),
                Some(ours) if ours != erts => mismatches.push((name, erts, Some(ours))),
                Some(_) => {}
            }
        }
        eprintln!("prefix mismatches vs erts: {mismatches:?}");
        similar_asserts::assert_eq!(mismatches, Vec::<(&str, i32, Option<i32>)>::new());
    }
}
