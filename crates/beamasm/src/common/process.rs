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
/// `offsetof(Process, frame_pointer)` (`ERLANG_FRAME_POINTERS`).
pub const FRAME_POINTER: i32 = offset_of!(ProcessHeader, frame_pointer) as i32;
/// `offsetof(Process, i)`.
pub const I: i32 = offset_of!(ProcessHeader, i) as i32;
/// `offsetof(Process, arity)`.
pub const ARITY: i32 = offset_of!(ProcessHeader, arity) as i32;
/// `offsetof(Process, current)`.
pub const CURRENT: i32 = offset_of!(ProcessHeader, current) as i32;
/// `offsetof(Process, common.id)`.
pub const SELF_PID: i32 = offset_of!(ProcessHeader, self_pid) as i32;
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

const _: () = assert!(
    FLAGS as usize == arinsal_term::ProcessHeap::FLAGS_OFFSET
        && MBUF_SZ as usize == arinsal_term::ProcessHeap::MBUF_SZ_OFFSET
);

/// erts 29.1.1 x86_64 `struct process` offsets of every field native code addresses
/// (`erl +JDdump true` `[r13+N]`, gdb `ptype /o`).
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

#[cfg(test)]
mod erts_layout {
    use super::*;

    fn prefix_offset(field: &str) -> Option<i32> {
        Some(match field {
            "common.id" => SELF_PID,
            "htop" => HTOP,
            "stop" => STOP,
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
            "def_arg_reg[5]" | "sig_qs.save" | "state" => return None,
            _ => unreachable!("unknown process field {field}"),
        })
    }

    /// `ProcessHeader` / `process::` offsets versus erts 29.1.1 x86_64. Live `def_arg_reg`,
    /// `sig_qs` and `state` are not in the 768-byte prefix. `off_heap.overhead` and
    /// `bin_vheap_sz` still live in `ProcessHeap` after that prefix.
    #[test]
    fn process_header_matches_erts_x86_64_except_listed_mismatches() {
        let mut mismatches = Vec::new();
        for &(name, erts) in ERTS_X86_64_PROCESS_OFFSETS {
            match prefix_offset(name) {
                None => mismatches.push((name, erts, None)),
                Some(ours) if ours != erts => mismatches.push((name, erts, Some(ours))),
                Some(_) => {}
            }
        }
        eprintln!("prefix mismatches vs erts: {mismatches:?}");
        similar_asserts::assert_eq!(
            mismatches,
            vec![
                ("def_arg_reg[5]", 184, None),
                ("sig_qs.save", 328, None),
                ("off_heap.overhead", 528, Some(OFF_HEAP_OVERHEAD)),
                ("bin_vheap_sz", 584, Some(BIN_VHEAP_SZ)),
                ("state", 624, None),
            ]
        );
    }
}
