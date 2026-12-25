//! The native `struct process` layout and its state and flag words.
//!
//! `p->state` and `p->xstate`
//! (`erts_atomic32_t`, `ERTS_PSFLG_*` / `ERTS_PXSFLG_*`), `p->flags` (`F_*`) and
//! `p->static_flags` (`ERTS_STC_FLG_*`).
// Port of erts/emulator/beam/erl_process.h:1231-1440 and erl_process.h (F_*), OTP-29.1.1.
//
// erts keeps every word as a plain `erts_aint32_t` / `Uint32` and the bits as macros. Here each
// word has its own bit-set type, so a `F_*` bit cannot be or-ed into the state word, and the
// two atomic words expose only erts' named `erts_atomic32_*` operations, each with the barrier
// erts names at its call site.

use crate::Term;
use crate::message::{ErlOffHeap, ErtsSignalPrivQueues};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU32, Ordering};

/// The bit-set value type of one flag word: a transparent `u32` with set operations.
macro_rules! flag_set {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
        #[repr(transparent)]
        pub struct $name(u32);

        impl $name {
            /// No bit set.
            pub const EMPTY: Self = Self(0);
            /// The value with exactly the bits of `bits`.
            #[inline(always)]
            pub const fn from_bits(bits: u32) -> Self {
                Self(bits)
            }
            /// The raw word.
            #[inline(always)]
            pub const fn bits(self) -> u32 {
                self.0
            }
            /// `self | other`, usable in `const` items.
            #[inline(always)]
            pub const fn union(self, other: Self) -> Self {
                Self(self.0 | other.0)
            }
            /// `(self & other) != 0`.
            #[inline(always)]
            pub const fn intersects(self, other: Self) -> bool {
                self.0 & other.0 != 0
            }
            /// `(self & other) == other`.
            #[inline(always)]
            pub const fn contains(self, other: Self) -> bool {
                self.0 & other.0 == other.0
            }
            /// `self == 0`.
            #[inline(always)]
            pub const fn is_empty(self) -> bool {
                self.0 == 0
            }
        }

        impl core::ops::BitOr for $name {
            type Output = Self;
            #[inline(always)]
            fn bitor(self, rhs: Self) -> Self {
                Self(self.0 | rhs.0)
            }
        }
        impl core::ops::BitAnd for $name {
            type Output = Self;
            #[inline(always)]
            fn bitand(self, rhs: Self) -> Self {
                Self(self.0 & rhs.0)
            }
        }
        impl core::ops::Not for $name {
            type Output = Self;
            #[inline(always)]
            fn not(self) -> Self {
                Self(!self.0)
            }
        }
        impl core::ops::BitOrAssign for $name {
            #[inline(always)]
            fn bitor_assign(&mut self, rhs: Self) {
                self.0 |= rhs.0;
            }
        }
        impl core::ops::BitAndAssign for $name {
            #[inline(always)]
            fn bitand_assign(&mut self, rhs: Self) {
                self.0 &= rhs.0;
            }
        }
        impl core::fmt::Debug for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                write!(f, concat!(stringify!($name), "({:#x})"), self.0)
            }
        }
        impl core::fmt::LowerHex for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                core::fmt::LowerHex::fmt(&self.0, f)
            }
        }
    };
}

/// An `erts_atomic32_t` holding a flag word, with erts' named operations only. The suffix is
/// the erts barrier: `_nob` none (`Relaxed`), `_acqb` acquire, `_relb` release, `_mb` full
/// (`SeqCst`). `cmpxchg_*` takes `(new, exp)` and returns the value it found, as erts.
macro_rules! erts_atomic32_flags {
    ($(#[$meta:meta])* $name:ident, $flags:ident) => {
        $(#[$meta])*
        #[repr(transparent)]
        pub struct $name(AtomicU32);

        impl $name {
            /// A word initialized to `value`, for building the struct before publication.
            #[inline(always)]
            pub const fn new(value: $flags) -> Self {
                Self(AtomicU32::new(value.0))
            }
            /// `erts_atomic32_init_nob`.
            #[inline(always)]
            pub fn init_nob(&self, value: $flags) {
                self.0.store(value.0, Ordering::Relaxed);
            }
            /// `erts_atomic32_read_nob`.
            #[inline(always)]
            pub fn read_nob(&self) -> $flags {
                $flags(self.0.load(Ordering::Relaxed))
            }
            /// `erts_atomic32_read_acqb`.
            #[inline(always)]
            pub fn read_acqb(&self) -> $flags {
                $flags(self.0.load(Ordering::Acquire))
            }
            /// `erts_atomic32_read_mb`.
            #[inline(always)]
            pub fn read_mb(&self) -> $flags {
                $flags(self.0.load(Ordering::SeqCst))
            }
            /// `erts_atomic32_set_nob`.
            #[inline(always)]
            pub fn set_nob(&self, value: $flags) {
                self.0.store(value.0, Ordering::Relaxed);
            }
            /// `erts_atomic32_set_relb`.
            #[inline(always)]
            pub fn set_relb(&self, value: $flags) {
                self.0.store(value.0, Ordering::Release);
            }
            /// `erts_atomic32_set_mb`.
            #[inline(always)]
            pub fn set_mb(&self, value: $flags) {
                self.0.store(value.0, Ordering::SeqCst);
            }
            /// `erts_atomic32_read_bor_nob`: or in `bits`, return the old value.
            #[inline(always)]
            pub fn read_bor_nob(&self, bits: $flags) -> $flags {
                $flags(self.0.fetch_or(bits.0, Ordering::Relaxed))
            }
            /// `erts_atomic32_read_bor_acqb`.
            #[inline(always)]
            pub fn read_bor_acqb(&self, bits: $flags) -> $flags {
                $flags(self.0.fetch_or(bits.0, Ordering::Acquire))
            }
            /// `erts_atomic32_read_bor_relb`.
            #[inline(always)]
            pub fn read_bor_relb(&self, bits: $flags) -> $flags {
                $flags(self.0.fetch_or(bits.0, Ordering::Release))
            }
            /// `erts_atomic32_read_bor_mb`.
            #[inline(always)]
            pub fn read_bor_mb(&self, bits: $flags) -> $flags {
                $flags(self.0.fetch_or(bits.0, Ordering::SeqCst))
            }
            /// `erts_atomic32_read_band_nob`: and with `mask`, return the old value.
            #[inline(always)]
            pub fn read_band_nob(&self, mask: $flags) -> $flags {
                $flags(self.0.fetch_and(mask.0, Ordering::Relaxed))
            }
            /// `erts_atomic32_read_band_acqb`.
            #[inline(always)]
            pub fn read_band_acqb(&self, mask: $flags) -> $flags {
                $flags(self.0.fetch_and(mask.0, Ordering::Acquire))
            }
            /// `erts_atomic32_read_band_relb`.
            #[inline(always)]
            pub fn read_band_relb(&self, mask: $flags) -> $flags {
                $flags(self.0.fetch_and(mask.0, Ordering::Release))
            }
            /// `erts_atomic32_read_band_mb`.
            #[inline(always)]
            pub fn read_band_mb(&self, mask: $flags) -> $flags {
                $flags(self.0.fetch_and(mask.0, Ordering::SeqCst))
            }
            /// `erts_atomic32_read_bset_nob`: `(old & ~mask) | set`, return the old value.
            #[inline(always)]
            pub fn read_bset_nob(&self, mask: $flags, set: $flags) -> $flags {
                self.read_bset(mask, set, Ordering::Relaxed, Ordering::Relaxed)
            }
            /// `erts_atomic32_read_bset_acqb`.
            #[inline(always)]
            pub fn read_bset_acqb(&self, mask: $flags, set: $flags) -> $flags {
                self.read_bset(mask, set, Ordering::Acquire, Ordering::Acquire)
            }
            /// `erts_atomic32_read_bset_relb`.
            #[inline(always)]
            pub fn read_bset_relb(&self, mask: $flags, set: $flags) -> $flags {
                self.read_bset(mask, set, Ordering::Release, Ordering::Relaxed)
            }
            /// `erts_atomic32_read_bset_mb`.
            #[inline(always)]
            pub fn read_bset_mb(&self, mask: $flags, set: $flags) -> $flags {
                self.read_bset(mask, set, Ordering::SeqCst, Ordering::SeqCst)
            }
            // ethr_atomic32_read_bset: a cmpxchg loop (ethr_atomic_common.h).
            #[inline(always)]
            fn read_bset(&self, mask: $flags, set: $flags, ok: Ordering, fail: Ordering) -> $flags {
                let mut exp = self.0.load(Ordering::Relaxed);
                loop {
                    let new = (exp & !mask.0) | set.0;
                    match self.0.compare_exchange(exp, new, ok, fail) {
                        Ok(old) => return $flags(old),
                        Err(act) => exp = act,
                    }
                }
            }
            /// `erts_atomic32_cmpxchg_nob`: store `new` if the word is `exp`; return the word
            /// found.
            #[inline(always)]
            pub fn cmpxchg_nob(&self, new: $flags, exp: $flags) -> $flags {
                self.cmpxchg(new, exp, Ordering::Relaxed, Ordering::Relaxed)
            }
            /// `erts_atomic32_cmpxchg_acqb`.
            #[inline(always)]
            pub fn cmpxchg_acqb(&self, new: $flags, exp: $flags) -> $flags {
                self.cmpxchg(new, exp, Ordering::Acquire, Ordering::Acquire)
            }
            /// `erts_atomic32_cmpxchg_relb`.
            #[inline(always)]
            pub fn cmpxchg_relb(&self, new: $flags, exp: $flags) -> $flags {
                self.cmpxchg(new, exp, Ordering::Release, Ordering::Relaxed)
            }
            /// `erts_atomic32_cmpxchg_mb`.
            #[inline(always)]
            pub fn cmpxchg_mb(&self, new: $flags, exp: $flags) -> $flags {
                self.cmpxchg(new, exp, Ordering::SeqCst, Ordering::SeqCst)
            }
            #[inline(always)]
            fn cmpxchg(&self, new: $flags, exp: $flags, ok: Ordering, fail: Ordering) -> $flags {
                match self.0.compare_exchange(exp.0, new.0, ok, fail) {
                    Ok(old) | Err(old) => $flags(old),
                }
            }
        }

        impl core::fmt::Debug for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                self.read_nob().fmt(f)
            }
        }
    };
}

flag_set! {
    /// A value of `p->state`: the `ERTS_PSFLG_*` bits and the three two-bit priority fields
    /// (`erts_aint32_t` in erts).
    PsFlg
}

erts_atomic32_flags! {
    /// `p->state`: `erts_atomic32_t` holding [`PsFlg`]. Generated code loads this word from
    /// `c_p` (`offsetof(Process, state.counter)`).
    ErtsPsState, PsFlg
}

/// The erts process state word bits (`ERTS_PSFLG_*`).
// Port of erts/emulator/beam/erl_process.h:1231-1340, OTP-29.1.1.
pub mod psflg {
    use super::PsFlg;

    /// `ERTS_PSFLGS_ZERO_BIT_OFFSET`: three two-bit priority fields precede the flags.
    const ZERO_BIT_OFFSET: u32 = 3 * 2;
    /// `ERTS_PSFLG_BIT(n)`.
    const fn bit(n: u32) -> PsFlg {
        PsFlg::from_bits(1 << (ZERO_BIT_OFFSET + n))
    }
    /// `ERTS_PSFLG_IN_PRQ_MAX`/`HIGH`/`NORMAL`/`LOW`: the process has an entry in that priority
    /// queue (its own struct or a proxy).
    pub const IN_PRQ_MAX: PsFlg = bit(0);
    /// See [`IN_PRQ_MAX`].
    pub const IN_PRQ_HIGH: PsFlg = bit(1);
    /// See [`IN_PRQ_MAX`].
    pub const IN_PRQ_NORMAL: PsFlg = bit(2);
    /// See [`IN_PRQ_MAX`].
    pub const IN_PRQ_LOW: PsFlg = bit(3);
    /// `ERTS_PSFLGS_PRIO_MASK`: one two-bit priority field.
    pub const PRIO_MASK: u32 = 3;
    /// `ERTS_PSFLGS_ACT_PRIO_OFFSET`: the actual priority, the user priority possibly elevated
    /// by pending system tasks.
    pub const ACT_PRIO_OFFSET: u32 = 0;
    /// `ERTS_PSFLGS_ACT_PRIO_MASK`.
    pub const ACT_PRIO_MASK: PsFlg = PsFlg::from_bits(PRIO_MASK << ACT_PRIO_OFFSET);
    /// `ERTS_PSFLGS_USR_PRIO_OFFSET`: the priority `process_flag(priority, _)` set.
    pub const USR_PRIO_OFFSET: u32 = 2;
    /// `ERTS_PSFLGS_USR_PRIO_MASK`.
    pub const USR_PRIO_MASK: PsFlg = PsFlg::from_bits(PRIO_MASK << USR_PRIO_OFFSET);
    /// `ERTS_PSFLGS_GET_ACT_PRIO`.
    #[inline(always)]
    pub const fn act_prio(state: PsFlg) -> u32 {
        (state.bits() >> ACT_PRIO_OFFSET) & PRIO_MASK
    }
    /// `ERTS_PSFLGS_GET_USR_PRIO`.
    #[inline(always)]
    pub const fn usr_prio(state: PsFlg) -> u32 {
        (state.bits() >> USR_PRIO_OFFSET) & PRIO_MASK
    }
    /// `ERTS_PSFLGS_GET_PRQ_PRIO`.
    #[inline(always)]
    pub const fn prq_prio(state: PsFlg) -> u32 {
        (state.bits() >> PRQ_PRIO_OFFSET) & PRIO_MASK
    }
    /// The `ACT_PRIO` field holding `prio`: `prio << ERTS_PSFLGS_ACT_PRIO_OFFSET`.
    #[inline(always)]
    pub const fn act_prio_bits(prio: u32) -> PsFlg {
        PsFlg::from_bits(prio << ACT_PRIO_OFFSET)
    }
    /// The `USR_PRIO` field holding `prio`: `prio << ERTS_PSFLGS_USR_PRIO_OFFSET`.
    #[inline(always)]
    pub const fn usr_prio_bits(prio: u32) -> PsFlg {
        PsFlg::from_bits(prio << USR_PRIO_OFFSET)
    }
    /// The `PRQ_PRIO` field holding `prio`: `prio << ERTS_PSFLGS_PRQ_PRIO_OFFSET`.
    #[inline(always)]
    pub const fn prq_prio_bits(prio: u32) -> PsFlg {
        PsFlg::from_bits(prio << PRQ_PRIO_OFFSET)
    }
    /// The `IN_PRQ_*` bit of priority queue `prio`:
    /// `1 << (ERTS_PSFLGS_IN_PRQ_MASK_OFFSET + prio)`.
    #[inline(always)]
    pub const fn in_prq(prio: u32) -> PsFlg {
        PsFlg::from_bits(IN_PRQ_MAX.bits() << prio)
    }
    /// `ERTS_PSFLGS_IN_PRQ_MASK`.
    pub const IN_PRQ_MASK: PsFlg = IN_PRQ_MAX
        .union(IN_PRQ_HIGH)
        .union(IN_PRQ_NORMAL)
        .union(IN_PRQ_LOW);
    /// `ERTS_PSFLGS_IN_PRQ_MASK_OFFSET`: the first `IN_PRQ_*` bit.
    pub const IN_PRQ_OFFSET: u32 = ZERO_BIT_OFFSET;
    /// `ERTS_PSFLGS_PRQ_PRIO_OFFSET`: the priority queue the process struct itself is in.
    pub const PRQ_PRIO_OFFSET: u32 = 4;
    /// `ERTS_PSFLGS_PRQ_PRIO_MASK`.
    pub const PRQ_PRIO_MASK: PsFlg = PsFlg::from_bits(PRIO_MASK << PRQ_PRIO_OFFSET);
    /// `ERTS_PSFLG_FREE`.
    pub const FREE: PsFlg = bit(4);
    /// `ERTS_PSFLG_EXITING`.
    pub const EXITING: PsFlg = bit(5);
    /// `ERTS_PSFLG_MSG_SIG_IN_Q`: message signals in the outer signal queue.
    pub const MSG_SIG_IN_Q: PsFlg = bit(6);
    /// `ERTS_PSFLG_ACTIVE`.
    pub const ACTIVE: PsFlg = bit(7);
    /// `ERTS_PSFLG_IN_RUNQ`.
    pub const IN_RUNQ: PsFlg = bit(8);
    /// `ERTS_PSFLG_RUNNING`.
    pub const RUNNING: PsFlg = bit(9);
    /// `ERTS_PSFLG_SUSPENDED`.
    pub const SUSPENDED: PsFlg = bit(10);
    /// `ERTS_PSFLG_GC`: the process is being garbage collected (read by
    /// `erts_process_state2status`).
    pub const GC: PsFlg = bit(11);
    /// `ERTS_PSFLG_SYS_TASKS`: system tasks are queued on the process.
    pub const SYS_TASKS: PsFlg = bit(12);
    /// `ERTS_PSFLG_NMSG_SIG_IN_Q`: non-message signals in the outer signal queue.
    pub const NMSG_SIG_IN_Q: PsFlg = bit(13);
    /// `ERTS_PSFLG_ACTIVE_SYS`.
    pub const ACTIVE_SYS: PsFlg = bit(14);
    /// `ERTS_PSFLG_RUNNING_SYS`.
    pub const RUNNING_SYS: PsFlg = bit(15);
    /// `ERTS_PSFLG_PROXY`: the struct is a proxy entry, never set on a process struct.
    pub const PROXY: PsFlg = bit(16);
    /// `ERTS_PSFLG_DELAYED_SYS`: delayed (GC) system tasks while GC is disabled.
    pub const DELAYED_SYS: PsFlg = bit(17);
    /// `ERTS_PSFLG_OFF_HEAP_MSGQ`: the message queue is off heap, so a sender builds each
    /// message in a combined node instead of trying the receiver's heap
    /// (erl_message.c erts_alloc_message_heap_state).
    pub const OFF_HEAP_MSGQ: PsFlg = bit(18);
    /// `ERTS_PSFLG_SIG_Q`: unhandled signals in the middle signal queue.
    pub const SIG_Q: PsFlg = bit(19);
    /// `ERTS_PSFLG_SIG_IN_Q`: either kind of signal in the outer signal queue.
    pub const SIG_IN_Q: PsFlg = MSG_SIG_IN_Q.union(NMSG_SIG_IN_Q);
    /// `ERTS_PSFLG_DIRTY_CPU_PROC`: the process has work for a dirty CPU scheduler.
    pub const DIRTY_CPU_PROC: PsFlg = bit(20);
    /// `ERTS_PSFLG_DIRTY_IO_PROC`: the process has work for a dirty I/O scheduler.
    pub const DIRTY_IO_PROC: PsFlg = bit(21);
    /// `ERTS_PSFLG_DIRTY_ACTIVE_SYS`: the process waits for a dirty scheduler to run a system
    /// task (the dirty GC).
    pub const DIRTY_ACTIVE_SYS: PsFlg = bit(22);
    /// `ERTS_PSFLG_DIRTY_RUNNING`: the process executes on a dirty scheduler.
    pub const DIRTY_RUNNING: PsFlg = bit(23);
    /// `ERTS_PSFLG_DIRTY_RUNNING_SYS`: a dirty scheduler executes a system task of the process.
    pub const DIRTY_RUNNING_SYS: PsFlg = bit(24);
    /// `ERTS_PSFLGS_DIRTY_WORK`.
    pub const DIRTY_WORK: PsFlg = DIRTY_CPU_PROC.union(DIRTY_IO_PROC).union(DIRTY_ACTIVE_SYS);
    /// `ERTS_PSFLGS_VOLATILE_HEAP`.
    pub const VOLATILE_HEAP: PsFlg = EXITING.union(DIRTY_RUNNING).union(DIRTY_RUNNING_SYS);

    /// The initial state of a new process at priority `prio`: user and actual priority.
    // Port of erts/emulator/beam/erl_process.c:12511 (erl_create_process), OTP-29.1.1.
    #[inline(always)]
    pub const fn initial(prio: u32) -> PsFlg {
        usr_prio_bits(prio).union(act_prio_bits(prio))
    }
}

flag_set! {
    /// A value of `p->xstate`: the `ERTS_PXSFLG_*` bits.
    PxsFlg
}

erts_atomic32_flags! {
    /// `p->xstate`: `erts_atomic32_t` holding [`PxsFlg`].
    ErtsPxsState, PxsFlg
}

/// Extra process-state bits on `p->xstate` besides the dirty-run-queue `IN_PRQ` bits.
// Port of erts/emulator/beam/erl_process.h:1390-1415, OTP-29.1.1.
pub mod pxsflg {
    use super::PxsFlg;

    /// `ERTS_PXSFLG_IN_CPU_PRQ_MAX`: the first in-dirty-CPU-run-queue bit; queue `prio` is
    /// this shifted left by `prio`.
    pub const IN_CPU_PRQ_MAX: PxsFlg = PxsFlg::from_bits(1 << 0);
    /// `ERTS_PXSFLG_IN_IO_PRQ_MAX`: as [`IN_CPU_PRQ_MAX`] for the dirty I/O run queue.
    pub const IN_IO_PRQ_MAX: PxsFlg = PxsFlg::from_bits(1 << 4);
    /// `ERTS_PXSFLG_MAYBE_SELF_SIGS`: outstanding signals from this process to itself.
    // Port of erts/emulator/beam/erl_process.h:1404-1406, OTP-29.1.1.
    pub const MAYBE_SELF_SIGS: PxsFlg = PxsFlg::from_bits(1 << 8);
    /// A code modification permission was handed off to this process.
    pub const HANDOVER_CODE_MOD_PERM: PxsFlg = PxsFlg::from_bits(1 << 9);
    /// A code staging permission was handed off to this process.
    pub const HANDOVER_CODE_STAGE_PERM: PxsFlg = PxsFlg::from_bits(1 << 10);
    /// The process is collecting garbage.
    pub const GC: PxsFlg = PxsFlg::from_bits(1 << 11);
}

flag_set! {
    /// A value of `p->flags`: the `F_*` bits (`Uint32` in erts). Written only by the thread
    /// that holds the process.
    PFlags
}

/// The `c_p->flags` bits (`F_*`).
// Port of erts/emulator/beam/erl_process.h:1630-1656 (F_*), OTP-29.1.1.
pub mod pflags {
    use super::PFlags;

    /// Schedule out after a hibernate operation.
    pub const F_HIBERNATE_SCHED: PFlags = PFlags::from_bits(1 << 0);
    /// In the timer queue.
    pub const F_INSLPQUEUE: PFlags = PFlags::from_bits(1 << 1);
    /// Timed out.
    pub const F_TIMO: PFlags = PFlags::from_bits(1 << 2);
    /// The heap grows at the next collection.
    pub const F_HEAP_GROW: PFlags = PFlags::from_bits(1 << 3);
    /// The next collection is a fullsweep.
    pub const F_NEED_FULLSWEEP: PFlags = PFlags::from_bits(1 << 4);
    /// The process has created ETS tables.
    pub const F_USING_DB: PFlags = PFlags::from_bits(1 << 5);
    /// The process is used in distribution (`net_kernel`): its exit runs
    /// `erts_do_net_exits`.
    pub const F_DISTRIBUTION: PFlags = PFlags::from_bits(1 << 6);
    /// The process has used the DDLL interface.
    pub const F_USING_DDLL: PFlags = PFlags::from_bits(1 << 7);
    /// The process has blocked multi-scheduling.
    pub const F_HAVE_BLCKD_MSCHED: PFlags = PFlags::from_bits(1 << 8);
    /// ETS super user.
    pub const F_ETS_SUPER_USER: PFlags = PFlags::from_bits(1 << 9);
    /// Force a collection at the next opportunity.
    pub const F_FORCE_GC: PFlags = PFlags::from_bits(1 << 10);
    /// Collection is disabled.
    pub const F_DISABLE_GC: PFlags = PFlags::from_bits(1 << 11);
    /// The abandoned heap is in use.
    pub const F_ABANDONED_HEAP_USE: PFlags = PFlags::from_bits(1 << 12);
    /// Collection is delayed (a receive looks at a message).
    pub const F_DELAY_GC: PFlags = PFlags::from_bits(1 << 13);
    /// Waiting to change schedulers online.
    pub const F_SCHDLR_ONLN_WAITQ: PFlags = PFlags::from_bits(1 << 14);
    /// The process has blocked normal multi-scheduling.
    pub const F_HAVE_BLCKD_NMSCHED: PFlags = PFlags::from_bits(1 << 15);
    /// Delayed delete of the process (dirty exit).
    pub const F_DELAYED_DEL_PROC: PFlags = PFlags::from_bits(1 << 16);
    /// Dirty copy literal area scheduled.
    pub const F_DIRTY_CLA: PFlags = PFlags::from_bits(1 << 17);
    /// Dirty hibernate collection scheduled.
    pub const F_DIRTY_GC_HIBERNATE: PFlags = PFlags::from_bits(1 << 18);
    /// Dirty major collection scheduled.
    pub const F_DIRTY_MAJOR_GC: PFlags = PFlags::from_bits(1 << 19);
    /// Dirty minor collection scheduled.
    pub const F_DIRTY_MINOR_GC: PFlags = PFlags::from_bits(1 << 20);
    /// The heap holds exactly the live data of a hibernated process.
    pub const F_HIBERNATED: PFlags = PFlags::from_bits(1 << 21);
    /// Trapping exits.
    pub const F_TRAP_EXIT: PFlags = PFlags::from_bits(1 << 22);
    /// A distributed fragmented send is in progress.
    pub const F_FRAGMENTED_SEND: PFlags = PFlags::from_bits(1 << 23);
    /// Debug: the last BIF call was a forced trap.
    pub const F_DBG_FORCED_TRAP: PFlags = PFlags::from_bits(1 << 24);
    /// Check whether a copy literal area collection is scheduled.
    pub const F_DIRTY_CHECK_CLA: PFlags = PFlags::from_bits(1 << 25);
    /// Truly asynchronous distribution.
    pub const F_ASYNC_DIST: PFlags = PFlags::from_bits(1 << 26);
    /// Beyond erts (docs/runtime/direct-signals.md): in this slice the process ended a monitor
    /// of itself with its reply, for which erts would still get a demonitor signal.
    pub const F_DEMONITORED: PFlags = PFlags::from_bits(1 << 27);
}

flag_set! {
    /// A value of `p->static_flags`: the `ERTS_STC_FLG_*` bits (`Uint32` in erts), fixed
    /// before the process is published.
    StcFlags
}

/// `ERTS_STC_FLG_SYSTEM_PROC`: a process spawned by `erl_spawn_system_process`.
pub const ERTS_STC_FLG_SYSTEM_PROC: StcFlags = StcFlags::from_bits(1 << 0);
/// `ERTS_STC_FLG_SHADOW_PROC`: a dirty scheduler's shadow process.
pub const ERTS_STC_FLG_SHADOW_PROC: StcFlags = StcFlags::from_bits(1 << 1);

/// `ErtsRunQueue`, which the VM defines: `p->run_queue` names one, the term layer never reads
/// its fields.
// Port of erts/emulator/beam/erl_process.h (`typedef struct ErtsRunQueue_ ErtsRunQueue`),
// OTP-29.1.1.
#[repr(C)]
pub struct ErtsRunQueueHead {
    _opaque: [u8; 0],
}

/// `ErtsSchedulerData`, which the VM defines: `p->scheduler_data` names one, the term layer
/// never reads its fields.
// Port of erts/emulator/beam/erl_process.h (`typedef struct ErtsSchedulerData_
// ErtsSchedulerData`), OTP-29.1.1.
#[repr(C)]
pub struct ErtsSchedulerDataHead {
    _opaque: [u8; 0],
}

/// Initial MFA, proxy target, or exit continuation in `Process.u`.
// Port of erts/emulator/beam/erl_process.h (struct process.u), OTP-29.1.1.
#[repr(C)]
pub union ProcessU {
    /// `u.initial`: the initial call in a live process.
    pub initial: crate::ErtsCodeMfa,
    /// `u.real_proc`: the process retained by a run-queue proxy.
    pub real_proc: *mut NativeAbi,
    /// `u.terminate`: the suspended exit, then the literal-area release reference.
    pub terminate: *mut (),
}

/// The erts `struct process` prefix native code addresses through `c_p`.
///
/// Layout is erts 29.1.1 `struct process` (`erl_process.h`) with lock-count off and debug off,
/// same field order, sizes and padding. `frame_pointer` exists only with
/// `ERLANG_FRAME_POINTERS` (the x86-64 JIT on Linux): 768 bytes there, 760 elsewhere, every
/// field after it one word lower. Arinsal-only `ProcessHeap` state follows this prefix.
/// Live `def_arg_reg`, `sig_qs`, `off_heap`, `bin_vheap_sz`, `state` and `xstate` sit at the
/// erts offsets so generated code and the runtime share one word each.
// Port of erts/emulator/beam/erl_process.h (`struct process`), OTP-29.1.1.
#[repr(C)]
pub struct NativeAbi {
    /// `p->common`: `id`, `refc`, `timer`, `u` and `tracee` at their erts offsets.
    pub common: crate::ptab::ErtsPTabElementCommon,
    /// Current young heap allocation pointer.
    pub htop: *mut u64,
    /// Erlang stack pointer, growing toward lower addresses.
    pub stop: *mut u64,
    /// `p->frame_pointer` (`ERLANG_FRAME_POINTERS`).
    #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
    pub frame_pointer: *mut u64,
    /// `c_p->freason` and `c_p->fvalue`.
    pub exc: crate::exc::ExcFields,
    /// Reductions remaining in the current scheduler slice.
    pub fcalls: i32,
    /// `c_p->flags`: the [`crate::pflags`] `F_*` bits. Written only by the thread that holds the
    /// process (erts changes `p->flags` with the main lock held).
    pub flags: PFlags,
    /// `p->rcount`: active suspends of the process, read and written only under
    /// `ERTS_PROC_LOCK_STATUS`, also by other processes while this one runs.
    // Port of erts/emulator/beam/erl_process.h (`Process.rcount`), OTP-29.1.1.
    pub rcount: Rcount,
    /// `p->schedule_count`: visits left before the low-priority process runs.
    pub schedule_count: std::sync::atomic::AtomicU8,
    /// Current function arity.
    pub arity: u8,
    /// `p->max_arg_reg`: length of `arg_reg` (6 while it is `def_arg_reg`).
    pub max_arg_reg: u8,
    /// Beyond erts, in a padding byte of `struct process`: the length of the process's last run,
    /// written by its scheduler at schedule-out and read by the scheduler that wakes it
    /// (arinsal_vm `erl_process/wake_affinity.rs`).
    pub last_run: std::sync::atomic::AtomicU8,
    /// `p->arg_reg`: saved X registers, `def_arg_reg` until the file grows past six.
    pub arg_reg: *mut u64,
    /// `p->def_arg_reg[6]`; generated code keeps `REDS_IN` in `[5]` at offset 184.
    pub def_arg_reg: [Term; 6],
    /// Young heap start.
    pub heap: *mut u64,
    /// Young heap end.
    pub hend: *mut u64,
    /// Original young heap while the active heap is in an `ErlHeapFragment`.
    pub abandoned_heap: *mut u64,
    /// Size in words of the allocated young heap, including when it is abandoned.
    pub heap_sz: usize,
    /// Minimum young heap size in words.
    pub min_heap_size: usize,
    /// Minimum virtual binary heap size in words (`p->min_vheap_size`).
    pub min_vheap_size: u64,
    /// Maximum heap size in machine words with the three `MAX_HEAP_SIZE_*` flags.
    // Port of erts/emulator/beam/erl_process.h (`Process.max_heap_size`), OTP-29.1.1.
    pub max_heap_size: u64,
    /// Next instruction or native code pointer (`ErtsCodePtr i`).
    // Port of erts/emulator/beam/erl_process.h (`ErtsCodePtr i`), OTP-29.1.1.
    pub i: crate::ErtsCodePtr,
    /// Number of active catch tags in the process stack.
    pub catches: usize,
    /// Active return and exception trace frames on the process stack.
    // Port of erts/emulator/beam/erl_process.h (`Process.return_trace_frames`), OTP-29.1.1.
    pub return_trace_frames: isize,
    /// Reductions executed by this process across scheduler slices.
    // Port of erts/emulator/beam/erl_process.h (`Process.reds`), OTP-29.1.1.
    pub reds: u64,
    /// `p->group_leader`, a local pid or a boxed pid on the process heap.
    pub group_leader: Term,
    /// Saved stacktrace term (`c_p->ftrace`).
    pub ftrace: Term,
    /// `p->next`: run queue link, or the real process for a dirty shadow.
    pub next: std::sync::atomic::AtomicPtr<NativeAbi>,
    /// Process-local counter shared by unlink IDs and priority-message markers.
    pub uniq: i64,
    /// `p->sig_qs`: inner and middle queues. `save` is at offset 328.
    pub sig_qs: ErtsSignalPrivQueues,
    /// `p->bif_timers`: the root of the BIF timers aimed at the process, under
    /// `ERTS_PROC_LOCK_BTM`.
    // Port of erts/emulator/beam/erl_process.h (`Process.bif_timers`), OTP-29.1.1.
    pub bif_timers: UnsafeCell<*mut crate::erl_hl_timer::ErtsBifTimers>,
    /// `p->dictionary`: nullable `ProcDict *`, under MAIN.
    pub dictionary: UnsafeCell<Option<crate::erl_process_dict::ProcDict>>,
    /// `seq_trace_clock`: the process's next sequential trace serial is based on this clock.
    pub seq_trace_clock: u64,
    /// `seq_trace_lastcnt`: serial of the last sequential trace token received.
    pub seq_trace_lastcnt: u64,
    /// `seq_trace_token`: `SEQ_TRACE_TOKEN(p)`, `NIL` or the token five-tuple on this heap
    /// (erl_process.h), a GC root.
    pub seq_trace_token: Term,
    /// `p->u`, reused under MAIN when the process begins to exit.
    pub u: UnsafeCell<ProcessU>,
    /// `p->current`: the MFA of the function the process runs, when known.
    pub current: *const crate::ErtsCodeMfa,
    /// `parent`.
    pub parent: Term,
    /// `p->static_flags`, set before publication by `erl_create_process`.
    pub static_flags: StcFlags,
    /// Generational collections since the most recent full sweep.
    pub gen_gcs: u16,
    /// Generational collections allowed between full sweeps.
    pub max_gen_gcs: u16,
    /// First heap address safe for destructive tuple updates.
    pub high_water: *mut u64,
    /// End of the old-generation allocation.
    pub old_hend: *mut u64,
    /// Top of the initialized old-generation objects.
    pub old_htop: *mut u64,
    /// Beginning of the old-generation allocation, or null until one is needed.
    pub old_heap: *mut u64,
    /// `p->off_heap` (`first` at 520, `overhead` at 528).
    pub off_heap: ErlOffHeap,
    /// `p->wrt_bins`: head of the list of writable `BinRef`s, rebuilt in place by
    /// `sweep_off_heap`; 0 when empty.
    pub wrt_bins: usize,
    /// `c_p->mbuf`: the process's heap fragments, newest first. Generated code tests it
    /// against null after a light BIF.
    // Port of erts/emulator/beam/erl_process.h (`ErlHeapFragment* mbuf`), OTP-29.1.1.
    pub mbuf: crate::raw::heap_frag::MbufList,
    /// Heap fragment mark saved when a BIF first traps with collection disabled.
    // Port of erts/emulator/beam/erl_gc.c (erts_gc_after_bif_call_lhf), OTP-29.1.1.
    pub live_hf_end: usize,
    /// `c_p->msg_frag`: the head of the saved `ErtsMessage` list.
    pub msg_frag: Option<std::ptr::NonNull<u8>>,
    /// `c_p->mbuf_sz`: the used words of `mbuf` and of the heap fragments of `msg_frag`.
    pub mbuf_sz: usize,
    /// `p->psd`: nullable `ErtsPSD *`, allocated when a PSD value is first stored.
    pub psd: std::sync::atomic::AtomicPtr<crate::erl_process_psd::ErtsPSD>,
    /// `p->bin_vheap_sz`: young virtual binary heap block size.
    pub bin_vheap_sz: u64,
    /// `p->bin_old_vheap_sz`: old virtual binary heap block size.
    pub bin_old_vheap_sz: u64,
    /// `p->bin_old_vheap`: old virtual binary heap usage, in words.
    pub bin_old_vheap: u64,
    /// `p->sys_task_qs`: the system task queues, NULL while none is queued, under
    /// `ERTS_PROC_LOCK_STATUS`.
    pub sys_task_qs: UnsafeCell<Option<crate::erl_process_sys_task::SysTaskQsRef>>,
    /// `p->dirty_sys_tasks`: the tasks waiting for dirty execution, under MAIN.
    pub dirty_sys_tasks: UnsafeCell<crate::erl_process_sys_task::DirtySysTasks>,
    /// `p->state`: `ERTS_PSFLG_*` bits. Generated code loads this word from `c_p`.
    pub state: ErtsPsState,
    /// `p->xstate`: `ERTS_PXSFLG_*` bits for dirty queues, signals, and code permissions.
    // Port of erts/emulator/beam/erl_process.h (Process.xstate), OTP-29.1.1.
    pub xstate: ErtsPxsState,
    /// `p->sig_inq_contention_counter`: contended MSGQ acquisitions by senders, under MSGQ.
    pub sig_inq_contention_counter: std::sync::atomic::AtomicUsize,
    /// `p->sig_inq`: the outer signal queue, under `ERTS_PROC_LOCK_MSGQ`.
    pub sig_inq: UnsafeCell<crate::erl_proc_sig_queue::ErtsSignalInQueue>,
    /// `p->sig_inq_buffers`: the sender buffers, NULL while not installed.
    pub sig_inq_buffers: crate::erl_proc_sig_queue::BufferArraySlot,
    /// `p->trace_msg_q`: trace messages waiting for a busy receiver, under
    /// `ERTS_PROC_LOCK_TRACE`.
    pub trace_msg_q: UnsafeCell<crate::erl_proc_sig_queue::TraceMessageQueues>,
    /// `p->lock`: every lock bit, waiter bit and waiter queue of the process.
    pub lock: crate::erl_process_lock::ErtsProcLock,
    /// `p->scheduler_data`: the normal scheduler running the process, set and cleared by
    /// `erts_schedule`; the VM reads it through its typed view.
    pub scheduler_data: UnsafeCell<*const ErtsSchedulerDataHead>,
    /// `p->run_queue`: aligned run queue pointer with the bound flag in bit zero.
    pub run_queue: std::sync::atomic::AtomicPtr<ErtsRunQueueHead>,
    /// `p->paused_bif_timers`: nullable, set while a suspend holds the BIF timers, under
    /// `ERTS_PROC_LOCK_BTM`.
    // Port of erts/emulator/beam/erl_process.h (`Process.paused_bif_timers`), OTP-29.1.1.
    pub paused_bif_timers: UnsafeCell<*mut crate::erl_hl_timer::ErtsPausedBifTimers>,
    /// Beyond erts (docs/runtime/maps-in-place-update.md): the map token word. It holds one of
    /// three things: 0 (no token); the boxed word of the one flatmap block known to have a
    /// single live reference (the token); or the return address of a linear fun whose caller
    /// check failed (a refused caller), which is 4-byte aligned and so never equals a term.
    /// Set and consumed by the linear map updates; cleared by every collection or heap move,
    /// every raise and the unloaded-fun path, at an escape of a linear value, and by a linear
    /// function's return of the block unless it returns to a threading site of its own fun.
    pub uniq_map: u64,
    /// Last threading sites at which the live caller's lambda matched or differed.
    pub map_callers: [LinearMapSite; 2],
    /// The prefix is shared memory, as erts' `Process *`: other threads write `refc`, `all_trace_flags`,
    /// `state`, `xstate`, `timer`, `next`, `run_queue`, `schedule_count` and `rcount` while the
    /// process's own thread holds MAIN and a `&mut` to the process. `!Unpin` takes the
    /// uniqueness (`noalias`) assumption off every `&mut` that covers the prefix, which C's
    /// `Process *` never has; it is the stable form of `UnsafePinned` (RFC 3467) on those words.
    pub _shared: std::marker::PhantomData<std::marker::PhantomPinned>,
}

/// Beyond erts: metadata for a map update's caller. A zero return address is empty.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct LinearMapSite {
    /// Return address in the calling module's code image.
    pub ra: usize,
    /// The update's `ErlFunEntry` address, used as an identity only.
    pub lambda: u64,
    /// The calling frame's Y slot for its fun.
    pub slot: u16,
}

/// The `p->rcount` word. Its cell is private: a `&mut` to the process must not reach the
/// count (`UnsafeCell::get_mut`) without STATUS; [`NativeAbi::rcount_ptr`] is the only access.
#[repr(transparent)]
#[derive(Default)]
pub struct Rcount(UnsafeCell<u32>);

impl NativeAbi {
    /// Forget map ownership and caller metadata before entering a debugger or error path.
    pub fn clear_map_callers(&mut self) {
        self.uniq_map = 0;
        self.map_callers[0].ra = 0;
        self.map_callers[1].ra = 0;
    }

    /// `&p->rcount` of the prefix at `abi`; the caller reads and writes it only under the
    /// process's STATUS lock.
    // Port of erts/emulator/beam/erl_process.h (`Process.rcount`), OTP-29.1.1.
    #[inline(always)]
    pub fn rcount_ptr(abi: *const Self) -> *mut u32 {
        abi.wrapping_byte_add(std::mem::offset_of!(Self, rcount))
            .cast::<u32>()
            .cast_mut()
    }

    /// `FRAME_POINTER(p)`: the current frame pointer on the Erlang stack. Without
    /// `ERLANG_FRAME_POINTERS` the process has no such field and `erts_frame_layout` is always
    /// `ERTS_FRAME_LAYOUT_RA`, so reaching this is a bug.
    // Port of erts/emulator/beam/erl_process.h:1001-1012 (FRAME_POINTER), OTP-29.1.1.
    #[inline(always)]
    pub fn frame_pointer(&self) -> *mut u64 {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        {
            self.frame_pointer
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        {
            unreachable!("FRAME_POINTER without ERLANG_FRAME_POINTERS")
        }
    }

    /// `FRAME_POINTER(p) = fp`, see [`NativeAbi::frame_pointer`].
    // Port of erts/emulator/beam/erl_process.h:1001-1012 (FRAME_POINTER), OTP-29.1.1.
    #[inline(always)]
    pub fn set_frame_pointer(&mut self, fp: *mut u64) {
        #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
        {
            self.frame_pointer = fp;
        }
        #[cfg(not(all(target_arch = "x86_64", target_os = "linux")))]
        {
            let _ = fp;
            unreachable!("FRAME_POINTER without ERLANG_FRAME_POINTERS")
        }
    }
}

impl Default for NativeAbi {
    fn default() -> Self {
        Self {
            common: crate::ptab::ErtsPTabElementCommon::new(),
            htop: std::ptr::null_mut(),
            stop: std::ptr::null_mut(),
            #[cfg(all(target_arch = "x86_64", target_os = "linux"))]
            frame_pointer: std::ptr::null_mut(),
            exc: crate::exc::ExcFields::default(),
            fcalls: 0,
            flags: PFlags::EMPTY,
            rcount: Rcount::default(),
            schedule_count: std::sync::atomic::AtomicU8::new(0),
            arity: 0,
            max_arg_reg: 6,
            last_run: std::sync::atomic::AtomicU8::new(0),
            arg_reg: std::ptr::null_mut(),
            def_arg_reg: [Term::NIL; 6],
            heap: std::ptr::null_mut(),
            hend: std::ptr::null_mut(),
            abandoned_heap: std::ptr::null_mut(),
            heap_sz: 0,
            min_heap_size: 233,
            min_vheap_size: 46_422,
            max_heap_size: 0,
            i: crate::ErtsCodePtr::NULL,
            catches: 0,
            return_trace_frames: 0,
            reds: 0,
            group_leader: Term::NIL,
            ftrace: Term::NIL,
            next: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            uniq: 0,
            sig_qs: ErtsSignalPrivQueues::default(),
            bif_timers: UnsafeCell::new(std::ptr::null_mut()),
            dictionary: UnsafeCell::new(None),
            seq_trace_clock: 0,
            seq_trace_lastcnt: 0,
            seq_trace_token: Term::NIL,
            u: UnsafeCell::new(ProcessU {
                initial: crate::ErtsCodeMfa {
                    module: Term::NON_VALUE,
                    function: Term::NON_VALUE,
                    arity: 0,
                },
            }),
            current: std::ptr::null(),
            parent: Term::atom(crate::atoms::UNDEFINED),
            static_flags: StcFlags::EMPTY,
            gen_gcs: 0,
            max_gen_gcs: u16::MAX,
            high_water: std::ptr::null_mut(),
            old_hend: std::ptr::null_mut(),
            old_htop: std::ptr::null_mut(),
            old_heap: std::ptr::null_mut(),
            off_heap: ErlOffHeap::default(),
            wrt_bins: 0,
            mbuf: crate::raw::heap_frag::MbufList::EMPTY,
            live_hf_end: crate::raw::heap_frag::INVALID_HFRAG_PTR,
            msg_frag: None,
            mbuf_sz: 0,
            psd: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            bin_vheap_sz: 46_422,
            // erl_process.c:13230-13231 (erts_init_empty_process: `bin_old_vheap_sz =
            // BIN_VH_MIN_SIZE`, `bin_old_vheap = 0`).
            bin_old_vheap_sz: 46_422,
            bin_old_vheap: 0,
            sys_task_qs: UnsafeCell::new(None),
            dirty_sys_tasks: UnsafeCell::new(crate::erl_process_sys_task::DirtySysTasks::EMPTY),
            state: ErtsPsState::new(crate::PsFlg::EMPTY),
            // Port of erts/emulator/beam/erl_process.c (erts_init_empty_process), OTP-29.1.1.
            xstate: ErtsPxsState::new(crate::PxsFlg::EMPTY),
            sig_inq_contention_counter: std::sync::atomic::AtomicUsize::new(0),
            sig_inq: UnsafeCell::new(crate::erl_proc_sig_queue::ErtsSignalInQueue::new_unbound()),
            sig_inq_buffers: crate::erl_proc_sig_queue::BufferArraySlot::new(),
            trace_msg_q: UnsafeCell::new(crate::erl_proc_sig_queue::TraceMessageQueues::new()),
            // `erts_proc_lock_init(p)` with the pid of the table slot, at alloc_process.
            lock: crate::erl_process_lock::ErtsProcLock::new(),
            scheduler_data: UnsafeCell::new(std::ptr::null()),
            run_queue: std::sync::atomic::AtomicPtr::new(std::ptr::null_mut()),
            paused_bif_timers: UnsafeCell::new(std::ptr::null_mut()),
            uniq_map: 0,
            map_callers: [LinearMapSite::default(); 2],
            _shared: std::marker::PhantomData,
        }
    }
}

/// How far the `struct process` fields after `frame_pointer` sit below their x86-64 Linux
/// offsets: erts has `frame_pointer` only with `ERLANG_FRAME_POINTERS` (the x86-64 JIT on
/// Linux), so elsewhere the process is one word smaller.
// Port of erts/configure.ac (ERLANG_FRAME_POINTERS) and erts/emulator/beam/erl_process.h
// (`struct process`), OTP-29.1.1.
pub const NO_FRAME_POINTER_SHIFT: usize = if cfg!(all(target_arch = "x86_64", target_os = "linux"))
{
    0
} else {
    8
};

// erts 29.1.1 x86_64 Linux `struct process` (gdb `ptype /o`, `erl +JDdump true` `[r13+N]`),
// less `NO_FRAME_POINTER_SHIFT` after `frame_pointer`.
// Beyond erts: `uniq_map` and its caller metadata follow the erts layout.
const _: () = assert!(std::mem::size_of::<NativeAbi>() == 824 - NO_FRAME_POINTER_SHIFT);
const _: () =
    assert!(std::mem::offset_of!(NativeAbi, min_heap_size) == 224 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, gen_gcs) == 484 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, max_gen_gcs) == 486 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, common) == 0);
const _: () = assert!(std::mem::size_of::<crate::ptab::ErtsPTabElementCommon>() == 80);
const _: () = assert!(std::mem::offset_of!(NativeAbi, htop) == 80);
const _: () = assert!(std::mem::offset_of!(NativeAbi, stop) == 88);
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
const _: () = assert!(std::mem::offset_of!(NativeAbi, frame_pointer) == 96);
const _: () = assert!(std::mem::offset_of!(NativeAbi, exc) == 104 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, fcalls) == 120 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, flags) == 124 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, rcount) == 128 - NO_FRAME_POINTER_SHIFT);
// `NativeAbi` stays `!Unpin`: a blanket impl and an `Unpin` impl of the same trait make the
// method path ambiguous, so this fails to compile if the prefix ever becomes `Unpin`.
const _: fn() = || {
    trait AmbiguousIfUnpin<A> {
        fn check() {}
    }
    impl<T: ?Sized> AmbiguousIfUnpin<()> for T {}
    impl<T: ?Sized + Unpin> AmbiguousIfUnpin<u8> for T {}
    <NativeAbi as AmbiguousIfUnpin<_>>::check();
};
const _: () =
    assert!(std::mem::offset_of!(NativeAbi, schedule_count) == 132 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, arity) == 133 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, heap) == 192 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, hend) == 200 - NO_FRAME_POINTER_SHIFT);
const _: () =
    assert!(std::mem::offset_of!(NativeAbi, abandoned_heap) == 208 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, heap_sz) == 216 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, i) == 248 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, catches) == 256 - NO_FRAME_POINTER_SHIFT);
const _: () =
    assert!(std::mem::offset_of!(NativeAbi, return_trace_frames) == 264 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, reds) == 272 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, ftrace) == 288 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, uniq) == 304 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, u) == 440 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, current) == 464 - NO_FRAME_POINTER_SHIFT);
const _: () =
    assert!(std::mem::offset_of!(NativeAbi, static_flags) == 480 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, high_water) == 488 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, old_hend) == 496 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, old_htop) == 504 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, old_heap) == 512 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, max_arg_reg) == 134 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, arg_reg) == 136 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, def_arg_reg) == 144 - NO_FRAME_POINTER_SHIFT);
const _: () =
    assert!(std::mem::offset_of!(NativeAbi, max_heap_size) == 240 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, sig_qs) == 312 - NO_FRAME_POINTER_SHIFT);
// erl_message.h ErtsSignalPrivQueues on LP64: the typed links keep the erts word layout.
const _: () = {
    use std::mem::offset_of;
    assert!(offset_of!(ErtsSignalPrivQueues, first) == 0);
    assert!(offset_of!(ErtsSignalPrivQueues, last) == 8);
    assert!(offset_of!(ErtsSignalPrivQueues, save) == 16);
    assert!(offset_of!(ErtsSignalPrivQueues, mq_len) == 24);
    assert!(offset_of!(ErtsSignalPrivQueues, cont) == 32);
    assert!(offset_of!(ErtsSignalPrivQueues, cont_last) == 40);
    assert!(offset_of!(ErtsSignalPrivQueues, nmsigs_next) == 48);
    assert!(offset_of!(ErtsSignalPrivQueues, nmsigs_last) == 56);
    assert!(offset_of!(ErtsSignalPrivQueues, mlenoffs) == 64);
    assert!(offset_of!(ErtsSignalPrivQueues, recv_mrk_blk) == 72);
    assert!(offset_of!(ErtsSignalPrivQueues, flags) == 80);
};
const _: () = assert!(std::mem::size_of::<ErtsSignalPrivQueues>() == 88);
const _: () = assert!(std::mem::offset_of!(NativeAbi, off_heap) == 520 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(ErlOffHeap, overhead) == 8);
const _: () = assert!(std::mem::offset_of!(NativeAbi, mbuf) == 544 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, msg_frag) == 560 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, mbuf_sz) == 568 - NO_FRAME_POINTER_SHIFT);
const _: () =
    assert!(std::mem::offset_of!(NativeAbi, bin_vheap_sz) == 584 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, live_hf_end) == 552 - NO_FRAME_POINTER_SHIFT);
const _: () =
    assert!(std::mem::offset_of!(NativeAbi, seq_trace_clock) == 416 - NO_FRAME_POINTER_SHIFT);
const _: () =
    assert!(std::mem::offset_of!(NativeAbi, seq_trace_lastcnt) == 424 - NO_FRAME_POINTER_SHIFT);
const _: () =
    assert!(std::mem::offset_of!(NativeAbi, seq_trace_token) == 432 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, next) == 296 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, sys_task_qs) == 608 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, state) == 624 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, xstate) == 628 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(
    std::mem::offset_of!(NativeAbi, sig_inq_contention_counter) == 632 - NO_FRAME_POINTER_SHIFT
);
const _: () = assert!(std::mem::offset_of!(NativeAbi, sig_inq) == 640 - NO_FRAME_POINTER_SHIFT);
const _: () =
    assert!(std::mem::offset_of!(NativeAbi, sig_inq_buffers) == 680 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, trace_msg_q) == 688 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, lock) == 696 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, run_queue) == 752 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, dictionary) == 408 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(std::mem::offset_of!(NativeAbi, psd) == 576 - NO_FRAME_POINTER_SHIFT);
const _: () =
    assert!(std::mem::offset_of!(NativeAbi, scheduler_data) == 744 - NO_FRAME_POINTER_SHIFT);
const _: () = assert!(
    crate::pflags::F_DISABLE_GC.bits() == 0x800 && crate::pflags::F_FORCE_GC.bits() == 0x400
);
const _: () = assert!(
    crate::pflags::F_DELAY_GC.bits() == 0x2000 && crate::pflags::F_TRAP_EXIT.bits() == 0x40_0000
);
