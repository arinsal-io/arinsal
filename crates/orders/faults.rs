/// A fault that a test plants in the shipped text and that the walk must find.
pub struct Fault {
    pub name: &'static str,
    /// Path under `crates/`.
    pub file: &'static str,
    /// Occurs exactly once in the file, or the build fails.
    pub shipped: &'static str,
    /// Its replacement; `PLANTED` is true in the test that plants this fault.
    pub planted: &'static str,
}

pub const FAULTS: &[Fault] = &[
    Fault {
        name: "delay without the look at the changed counter",
        file: "thr_progress/src/lib.rs",
        shipped: "if tmp_ix == umrefc_ix {",
        planted: "if tmp_ix == umrefc_ix || PLANTED {",
    },
    Fault {
        name: "delay without the barrier after the count",
        file: "thr_progress/src/lib.rs",
        shipped: "        mb_after_write();
        let tmp_ix =",
        planted: "        if !PLANTED { mb_after_write(); }
        let tmp_ix =",
    },
    Fault {
        name: "leader without the barrier after the change of counters",
        file: "thr_progress/src/lib.rs",
        shipped: "            tpd.leader_umrefc_current.set(new_umrefc_ix);
            fence(Ordering::SeqCst);",
        planted: "            tpd.leader_umrefc_current.set(new_umrefc_ix);
            if !PLANTED { fence(Ordering::SeqCst); }",
    },
    Fault {
        name: "value of progress followed by a load barrier only",
        file: "thr_progress/src/lib.rs",
        shipped: "fn set_mb(slot: &AtomicU64, value: u64) {",
        planted: "fn set_mb(slot: &AtomicU64, value: u64) {
    if PLANTED {
        slot.store(value, MB_WRITE_ORDER);
        return fence(Ordering::Acquire);
    }",
    },
    Fault {
        name: "owner released at once",
        file: "nif/src/raw.rs",
        shipped: "pub(crate) fn free_type_owner_later(real: *mut crate::resources::TypeOwner) {",
        planted: "pub(crate) fn free_type_owner_later(real: *mut crate::resources::TypeOwner) {
    if PLANTED { return free_type_owner(real); }",
    },
    Fault {
        name: "owner read without a delay",
        file: "nif/src/resources.rs",
        shipped: "let _delay = arinsal_thr_progress::erts_thr_progress_unmanaged_delay();",
        planted: "let _delay = (!PLANTED).then(arinsal_thr_progress::erts_thr_progress_unmanaged_delay);",
    },
    Fault {
        name: "callback without a reference to its library",
        file: "nif/src/resources.rs",
        shipped: "have_callbacks(&real.callbacks) && !arinsal_thr_progress::is_managed_thread();",
        planted: "have_callbacks(&real.callbacks) && !arinsal_thr_progress::is_managed_thread() && !PLANTED;",
    },
    Fault {
        name: "unlock without release",
        file: "term/src/erl_process_lock.rs",
        shipped: ".compare_exchange(expected, new, Ordering::Release, Ordering::Relaxed)",
        planted: ".compare_exchange(expected, new, if PLANTED { Ordering::Relaxed } else { Ordering::Release }, Ordering::Relaxed)",
    },
    Fault {
        name: "hand-over without release",
        file: "term/src/erl_process_lock.rs",
        shipped: "wake.uaflgs.store(0, Ordering::Release);",
        planted: "wake.uaflgs.store(0, if PLANTED { Ordering::Relaxed } else { Ordering::Release });",
    },
    Fault {
        name: "wait flag cleared after the queue was released",
        file: "term/src/erl_process_lock.rs",
        shipped: "    if unset_waiter != 0 {
        lck.flags_band(!(unset_waiter << ERTS_PROC_LOCK_WAITER_SHIFT));
    }
    drop(pix_guard);",
        planted: "    let mut pix_guard = Some(pix_guard);
    if PLANTED { drop(pix_guard.take()); }
    if unset_waiter != 0 {
        lck.flags_band(!(unset_waiter << ERTS_PROC_LOCK_WAITER_SHIFT));
    }
    drop(pix_guard);",
    },
    Fault {
        name: "waiter that resets its event after the look",
        file: "term/src/erl_process_lock.rs",
        shipped: "            erts_tse_reset(wtr);
            if wtr.uaflgs.load(Ordering::Acquire) == 0 {
                break;
            }",
        planted: "            if !PLANTED { erts_tse_reset(wtr); }
            if wtr.uaflgs.load(Ordering::Acquire) == 0 {
                break;
            }
            if PLANTED { erts_tse_reset(wtr); }",
    },
    Fault {
        name: "poke without its barrier",
        file: "erts_process/src/ssi.rs",
        shipped: "    fence(Ordering::SeqCst);
    if ssi.flags.load(Ordering::Relaxed) & ERTS_SSI_FLG_SLEEPING != 0 {",
        planted: "    if !PLANTED { fence(Ordering::SeqCst); }
    if ssi.flags.load(Ordering::Relaxed) & ERTS_SSI_FLG_SLEEPING != 0 {",
    },
    Fault {
        name: "relaxed look for aux work",
        file: "vm/src/erl_process/scheduler.rs",
        shipped: "let mut aux_work = ssi.aux_work.load(Ordering::Acquire);",
        planted: "let mut aux_work = ssi.aux_work.load(if PLANTED { Ordering::Relaxed } else { Ordering::Acquire });",
    },
    Fault {
        name: "sleep of a scheduler that was woken",
        file: "erts_process/src/ssi.rs",
        shipped: "                if oflgs & (ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING)
                    != (ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING)
                {
                    return oflgs;",
        planted:
            "                if !PLANTED && oflgs & (ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING)
                    != (ERTS_SSI_FLG_SLEEPING | ERTS_SSI_FLG_WAITING)
                {
                    return oflgs;",
    },
    Fault {
        name: "pollset made ready after the scheduler said that it sleeps",
        file: "erts_process/src/ssi.rs",
        shipped: "        ssi.erts_check_io_interrupt(false);
    }
    loop {
        match ssi
            .flags
            .compare_exchange(xflgs, nflgs, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => return nflgs,",
        planted: "        if !PLANTED { ssi.erts_check_io_interrupt(false); }
    }
    loop {
        match ssi
            .flags
            .compare_exchange(xflgs, nflgs, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => {
                if PLANTED && sleep_type == ERTS_SSI_FLG_POLL_SLEEPING {
                    ssi.erts_check_io_interrupt(false);
                }
                return nflgs;
            }",
    },
    Fault {
        name: "wait for the end of a stop without its barrier",
        file: "erts_process/src/ssi.rs",
        shipped: "    arinsal_thr_progress::mb_after_write();",
        planted: "    if !PLANTED { arinsal_thr_progress::mb_after_write(); }",
    },
    Fault {
        name: "end of a delay without its barrier",
        file: "thr_progress/src/lib.rs",
        shipped: "        mb_after_write();
        let lflgs = intrnl().misc().lflgs.load(Ordering::Relaxed);",
        planted: "        if !PLANTED { mb_after_write(); }
        let lflgs = intrnl().misc().lflgs.load(Ordering::Relaxed);",
    },
    Fault {
        name: "aux work flag cleared without its barrier",
        file: "erts_process/src/ssi.rs",
        shipped: "        ssi.aux_work.fetch_and(!flags, Ordering::Release);
        fence(Ordering::SeqCst);",
        planted: "        ssi.aux_work.fetch_and(!flags, Ordering::Release);
        if !PLANTED { fence(Ordering::SeqCst); }",
    },
    Fault {
        name: "event reset with a load barrier only",
        file: "thr_progress/src/raw.rs",
        shipped: "        self.futex.store(FUTEX_EVENT_OFF, Ordering::Relaxed);
        std::sync::atomic::fence(Ordering::SeqCst);",
        planted: "        self.futex.store(FUTEX_EVENT_OFF, Ordering::Relaxed);
        std::sync::atomic::fence(if PLANTED { Ordering::Acquire } else { Ordering::SeqCst });",
    },
];
