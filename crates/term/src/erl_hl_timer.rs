//! The BIF timer types the process struct names: `p->bif_timers` and `p->paused_bif_timers`.
//!
//! Port of erts/emulator/beam/erl_hl_timer.h (`ErtsBifTimers`, `ErtsPausedBifTimers`),
//! OTP-29.1.1. As in erts both are incomplete here; the timer service in the VM
//! (erl_hl_timer.c) defines their bodies and is the only code that looks inside.

use std::marker::{PhantomData, PhantomPinned};

/// `typedef struct ErtsBifTimer_ ErtsBifTimers`: a node of the receiver's BIF timer tree,
/// the type of the `p->bif_timers` root.
#[repr(C)]
pub struct ErtsBifTimers {
    _opaque: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}

/// `typedef struct ErtsPausedBifTimers_ ErtsPausedBifTimers`: the block `p->paused_bif_timers`
/// points to while a suspend holds the process's BIF timers.
#[repr(C)]
pub struct ErtsPausedBifTimers {
    _opaque: [u8; 0],
    _marker: PhantomData<(*mut u8, PhantomPinned)>,
}
