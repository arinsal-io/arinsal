//! Layout from erts/emulator/beam/erl_process.h and erl_ptab.h, OTP-29.1.1.
//! The x86_64 release offsets come from `ptype /o struct process` and
//! `ptype /o ErtsPTabElementCommon` on the installed beam.smp.

use super::Process;
use arinsal_term::{ErtsPTabAlive, NativeAbi, ProcessHeap};
use similar_asserts::assert_eq;
use std::mem::{align_of, offset_of, size_of};

type Allocation = crate::erl_process::Process<Process>;

#[test]
fn process_allocation_layout() {
    macro_rules! native_fields {
        ($($otp:literal, $($field:ident).+ => $offset:literal;)*) => {
            [$(($otp, $offset, offset_of!(Process, heap.abi.$($field).+))),*]
        };
    }

    assert_eq!(offset_of!(Process, heap.abi), 0);
    assert_eq!(size_of::<NativeAbi>(), 768);
    assert_eq!(align_of::<Allocation>(), 8);
    assert_eq!(size_of::<ErtsPTabAlive>(), 40);
    assert_eq!(size_of::<Allocation>(), Allocation::ALLOCATION_SIZE);
    eprintln!(
        "sizeof(Process): OTP 768, Arinsal {} (native prefix {}, heap {}, VM process {})",
        size_of::<Allocation>(),
        size_of::<NativeAbi>(),
        size_of::<ProcessHeap>(),
        size_of::<Process>(),
    );
    eprintln!("{:<36} {:>8} {:>8}", "Field", "OTP", "Arinsal");

    let common_data = offset_of!(Process, heap.abi.ptab_data);
    let sig_inq = offset_of!(Process, heap.abi.sig_inq_and_lock);
    let placed = native_fields! {
        "common.id", self_pid => 0;
        "common.refc", refc => 8;
        "common.timer", timer => 16;
        "common.u.release", ptab_data => 24;
        "common.tracee.all_trace_flags", all_trace_flags => 64;
        "common.tracee.first_ref", first_ref => 72;
        "htop", htop => 80;
        "stop", stop => 88;
        "frame_pointer", frame_pointer => 96;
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
        "mbuf", mbuf => 544;
        "live_hf_end", live_hf_end => 552;
        "msg_frag", msg_frag => 560;
        "mbuf_sz", mbuf_sz => 568;
        "bin_vheap_sz", bin_vheap_sz => 584;
        "sys_task_qs", sys_task_qs => 608;
        "dirty_sys_tasks", dirty_sys_tasks => 616;
        "state", state => 624;
        "xstate", xstate => 628;
        "run_queue", run_queue => 752;
    };
    // Incoming::NATIVE_SIZE checks these offsets inside the native overlay.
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
        ("sig_inq_contention_counter", 632, sig_inq),
        ("sig_inq", 640, sig_inq + 8),
        ("sig_inq_buffers", 680, sig_inq + 48),
        ("trace_msg_q", 688, sig_inq + 56),
        ("lock", 696, sig_inq + 64),
    ];
    for (field, otp, arinsal) in placed.into_iter().chain(overlays) {
        eprintln!("{field:<36} {otp:>8} {arinsal:>8}");
        assert_eq!(arinsal, otp, "{field}");
    }

    let out_of_slot = [
        ("common.u.alive.links", 40, offset_of!(Process, links)),
        (
            "common.u.alive.lt_monitors",
            48,
            offset_of!(Process, lt_monitors),
        ),
        ("common.u.alive.monitors", 56, offset_of!(Process, monitors)),
        ("bif_timers", 400, Allocation::BIF_TIMERS_OFFSET),
        ("dictionary", 408, offset_of!(Process, dictionary)),
        ("psd", 576, offset_of!(Process, psd)),
        ("scheduler_data", 744, offset_of!(Process, scheduler_data)),
        (
            "paused_bif_timers",
            760,
            Allocation::PAUSED_BIF_TIMERS_OFFSET,
        ),
    ];
    for (field, otp, arinsal) in out_of_slot {
        eprintln!("{field:<36} {otp:>8} {arinsal:>8}  out of slot");
    }
    for (field, otp) in [
        ("wrt_bins", 536),
        ("bin_old_vheap_sz", 592),
        ("bin_old_vheap", 600),
    ] {
        eprintln!("{field:<36} {otp:>8}  ProcessHeap owner tail");
    }
    for (field, arinsal) in [
        ("stats", offset_of!(Process, stats)),
        ("runtime", offset_of!(Process, runtime)),
        ("signal_probe", offset_of!(Process, signal_probe)),
        ("inbox", offset_of!(Process, inbox)),
        ("timer_pause", offset_of!(Process, timer_pause)),
        ("TaskCell.initialized", Allocation::INITIALIZED_OFFSET),
    ] {
        eprintln!("{field:<36} {:>8} {arinsal:>8}", "none");
    }
}
