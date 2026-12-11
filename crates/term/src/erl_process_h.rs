//! The process state and flag words of `struct process`: `p->state` and `p->xstate`
//! (`erts_atomic32_t`, `ERTS_PSFLG_*` / `ERTS_PXSFLG_*`), `p->flags` (`F_*`) and
//! `p->static_flags` (`ERTS_STC_FLG_*`).
// Port of erts/emulator/beam/erl_process.h:1231-1440 and erl_process.h (F_*), OTP-29.1.1.
//
// erts keeps every word as a plain `erts_aint32_t` / `Uint32` and the bits as macros. Here each
// word has its own bit-set type, so a `F_*` bit cannot be or-ed into the state word, and the
// two atomic words expose only erts' named `erts_atomic32_*` operations, each with the barrier
// erts names at its call site.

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
