//! Layout from erts/emulator/beam/erl_process.h and erl_ptab.h, OTP-29.1.1.
//! The x86_64 release offsets come from `ptype /o struct process` and
//! `ptype /o ErtsPTabElementCommon` on the installed beam.smp. Without
//! `ERLANG_FRAME_POINTERS` (anything but the x86-64 JIT on Linux) there is no
//! `frame_pointer` and every later field is one word lower.

use super::Process;
use arinsal_term::ptab::ErtsPTabAlive;
use arinsal_term::{NO_FRAME_POINTER_SHIFT, NativeAbi, ProcessHeap};
use similar_asserts::assert_eq;
use std::mem::{align_of, offset_of, size_of};

/// The host offset of a field at x86-64 Linux offset `x86_64_linux`.
fn host_offset(x86_64_linux: usize) -> usize {
    if x86_64_linux > 96 {
        x86_64_linux - NO_FRAME_POINTER_SHIFT
    } else {
        x86_64_linux
    }
}

#[test]
fn process_allocation_layout() {
    macro_rules! native_fields {
        ($($otp:literal, $($field:ident).+ => $offset:literal;)*) => {
            [$(($otp, host_offset($offset), offset_of!(Process, heap.abi.$($field).+))),*]
        };
    }

    assert_eq!(offset_of!(Process, heap.abi), 0);
    let otp_size = 768 - NO_FRAME_POINTER_SHIFT;
    // Beyond erts: the map token and its caller metadata follow `struct process`.
    let size =
        otp_size + size_of::<u64>() + size_of::<[arinsal_term::erl_process_h::LinearMapSite; 2]>();
    assert_eq!(size_of::<NativeAbi>(), size);
    assert_eq!(align_of::<Process>(), 8);
    assert_eq!(size_of::<ErtsPTabAlive>(), 40);
    assert_eq!(size_of::<Process>(), Process::ALLOCATION_SIZE);
    assert_eq!(size_of::<Process>(), size);
    eprintln!(
        "sizeof(Process): OTP {otp_size}, Arinsal {} (native prefix {}, heap {})",
        size_of::<Process>(),
        size_of::<NativeAbi>(),
        size_of::<ProcessHeap>(),
    );
    eprintln!("{:<36} {:>8} {:>8}", "Field", "OTP", "Arinsal");

    let common_data = offset_of!(Process, heap.abi.common.u);
    let placed = native_fields! {
        "common.id", common.id => 0;
        "common.refc", common.refc => 8;
        "common.timer", common.timer => 16;
        "common.u.release", common.u => 24;
        "common.tracee.all_trace_flags", common.tracee.all_trace_flags => 64;
        "common.tracee.first_ref", common.tracee.first_ref => 72;
        "htop", htop => 80;
        "stop", stop => 88;
        "freason", exc.freason => 104;
        "fvalue", exc.fvalue => 112;
        "fcalls", fcalls => 120;
        "flags", flags => 124;
        "rcount", rcount => 128;
        "schedule_count", schedule_count => 132;
        "arity", arity => 133;
        "max_arg_reg", max_arg_reg => 134;
        "arg_reg", arg_reg => 136;
        "def_arg_reg", def_arg_reg => 144;
        "heap", heap => 192;
        "hend", hend => 200;
        "abandoned_heap", abandoned_heap => 208;
        "heap_sz", heap_sz => 216;
        "min_heap_size", min_heap_size => 224;
        "min_vheap_size", min_vheap_size => 232;
        "max_heap_size", max_heap_size => 240;
        "i", i => 248;
        "catches", catches => 256;
        "return_trace_frames", return_trace_frames => 264;
        "reds", reds => 272;
        "group_leader", group_leader => 280;
        "ftrace", ftrace => 288;
        "next", next => 296;
        "uniq", uniq => 304;
        "sig_qs", sig_qs => 312;
        "bif_timers", bif_timers => 400;
        "dictionary", dictionary => 408;
        "seq_trace_clock", seq_trace_clock => 416;
        "seq_trace_lastcnt", seq_trace_lastcnt => 424;
        "seq_trace_token", seq_trace_token => 432;
        "u", u => 440;
        "current", current => 464;
        "parent", parent => 472;
        "static_flags", static_flags => 480;
        "gen_gcs", gen_gcs => 484;
        "max_gen_gcs", max_gen_gcs => 486;
        "high_water", high_water => 488;
        "old_hend", old_hend => 496;
        "old_htop", old_htop => 504;
        "old_heap", old_heap => 512;
        "off_heap", off_heap => 520;
        "wrt_bins", wrt_bins => 536;
        "mbuf", mbuf => 544;
        "live_hf_end", live_hf_end => 552;
        "msg_frag", msg_frag => 560;
        "mbuf_sz", mbuf_sz => 568;
        "psd", psd => 576;
        "bin_vheap_sz", bin_vheap_sz => 584;
        "bin_old_vheap_sz", bin_old_vheap_sz => 592;
        "bin_old_vheap", bin_old_vheap => 600;
        "sys_task_qs", sys_task_qs => 608;
        "dirty_sys_tasks", dirty_sys_tasks => 616;
        "state", state => 624;
        "xstate", xstate => 628;
        "scheduler_data", scheduler_data => 744;
        "run_queue", run_queue => 752;
        "sig_inq_contention_counter", sig_inq_contention_counter => 632;
        "sig_inq", sig_inq => 640;
        "sig_inq_buffers", sig_inq_buffers => 680;
        "trace_msg_q", trace_msg_q => 688;
        "lock", lock => 696;
        "paused_bif_timers", paused_bif_timers => 760;
        "uniq_map (beyond erts)", uniq_map => 768;
        "map_callers (beyond erts)", map_callers => 776;
    };
    let overlays = [
        (
            "common.u.alive.started_interval",
            24,
            common_data + offset_of!(ErtsPTabAlive, started_interval),
        ),
        (
            "common.u.alive.reg",
            32,
            common_data + offset_of!(ErtsPTabAlive, reg),
        ),
        ("common.u.alive.links", 40, Process::LINKS_OFFSET),
        (
            "common.u.alive.lt_monitors",
            48,
            Process::LT_MONITORS_OFFSET,
        ),
        ("common.u.alive.monitors", 56, Process::MONITORS_OFFSET),
    ];
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    let frame_pointer = [(
        "frame_pointer",
        96,
        offset_of!(Process, heap.abi.frame_pointer),
    )];
    #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
    let frame_pointer: [(&str, usize, usize); 0] = [];
    for (field, otp, arinsal) in placed.into_iter().chain(frame_pointer).chain(overlays) {
        eprintln!("{field:<36} {otp:>8} {arinsal:>8}");
        assert_eq!(arinsal, otp, "{field}");
    }
}
