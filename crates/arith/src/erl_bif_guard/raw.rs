//! Port of erts/emulator/beam/erl_bif_guard.c, OTP-29.1.1.

use arinsal_term::raw::make_boxed;
use arinsal_term::{HeapAlloc, MAX_SMALL, MIN_SMALL, Term};

use crate::big::{NEG_BIG, POS_BIG};

// OTP's erl_bif_guard.c calls platform libm. The glibc symbol versions keep
// compiler-builtins' portable copies from winning the static link.
// readelf showed a local floor relocation and perf sampled it instead of __floor_sse41.
// SAFETY: libm declares these functions as double(double) for every floating-point input.
#[link(name = "m")]
unsafe extern "C" {
    #[cfg_attr(
        all(target_env = "gnu", target_arch = "x86_64"),
        link_name = "floor@GLIBC_2.2.5"
    )]
    #[cfg_attr(
        all(target_env = "gnu", target_arch = "aarch64"),
        link_name = "floor@GLIBC_2.17"
    )]
    pub(super) safe fn floor(value: f64) -> f64;

    #[cfg_attr(
        all(target_env = "gnu", target_arch = "x86_64"),
        link_name = "ceil@GLIBC_2.2.5"
    )]
    #[cfg_attr(
        all(target_env = "gnu", target_arch = "aarch64"),
        link_name = "ceil@GLIBC_2.17"
    )]
    pub(super) safe fn ceil(value: f64) -> f64;

    #[cfg_attr(
        all(target_env = "gnu", target_arch = "x86_64"),
        link_name = "round@GLIBC_2.2.5"
    )]
    #[cfg_attr(
        all(target_env = "gnu", target_arch = "aarch64"),
        link_name = "round@GLIBC_2.17"
    )]
    pub(super) safe fn round(value: f64) -> f64;
}

// Port of erts/emulator/beam/erl_bif_guard.c:399 (double_to_integer), OTP-29.1.1.
pub(super) fn double_to_integer<H: HeapAlloc + ?Sized>(heap: &mut H, mut value: f64) -> Term {
    if value < (MAX_SMALL + 1) as f64 && value > (MIN_SMALL - 1) as f64 {
        return Term::make_small(value as i64);
    }

    let negative = value < 0.0;
    if negative {
        value = -value;
    }
    let base = (u64::MAX as f64) + 1.0;
    let mut digits = 0;
    while value >= 1.0 {
        value /= base;
        digits += 1;
    }

    let tag = if negative { NEG_BIG } else { POS_BIG };
    let header = ((digits as u64) << 6) | tag;
    let hp = heap.alloc_halloc(digits + 1);
    // SAFETY: the fragment reserves the header and every digit written below.
    unsafe {
        for index in (0..digits).rev() {
            value *= base;
            let digit = value as u64;
            hp.add(1 + index).write(digit);
            value -= digit as f64;
        }
        hp.write(header);
    }
    make_boxed(hp)
}
