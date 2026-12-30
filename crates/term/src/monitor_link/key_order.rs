//! The order of tree keys: references and pid-like words as `ml_cmp_keys` compares them.
//!
//! Port of erts/emulator/beam/erl_monitor_link.c (`ml_cmp_keys`), OTP-29.1.1.

use super::raw;
use arinsal_term::Term;
use std::cmp::Ordering;

/// Order of keys in a tree (erts `ml_cmp_keys` for the key kinds this tree holds).
pub trait KeyOrder {
    fn compare(left: Term, right: Term) -> Ordering;
}

/// References compare as erts compares internal references: `ml_cmp_keys` uses `sys_memcmp` on
/// the ordinary reference number words (`internal_non_magic_ref_thing_numbers`).
pub struct ReferenceOrder;

impl KeyOrder for ReferenceOrder {
    /// Port of erts/emulator/beam/erl_monitor_link.c (`ml_cmp_keys`), OTP-29.1.1: compare the
    /// inline reference-number bytes in the same order as `sys_memcmp`.
    #[inline(always)]
    fn compare(left: Term, right: Term) -> Ordering {
        match (left.is_immed(), right.is_immed()) {
            (true, true) => PidOrder::compare(left, right),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => raw::compare_ref_keys(left, right),
        }
    }
}

/// Link keys: the `Eterm` word at the far end (internal pid, internal port, boxed external
/// pid), ordered as `ml_cmp_keys` orders them.
pub struct PidOrder;

impl KeyOrder for PidOrder {
    /// Port of erts/emulator/beam/erl_monitor_link.c:91 (ml_cmp_keys), OTP-29.1.1: equal words
    /// are equal; two immediates compare by `_TAG_IMMED1_MASK` tag (pid < port), then by
    /// word; an immediate sorts before a boxed key; two boxed keys compare by contents.
    #[inline(always)]
    fn compare(left: Term, right: Term) -> Ordering {
        let (left, right) = (left.word(), right.word());
        if left == right {
            return Ordering::Equal;
        }
        match (left & 3 == 3, right & 3 == 3) {
            (true, true) => (left & 0xf).cmp(&(right & 0xf)).then(left.cmp(&right)),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => external_keys_cmp(left, right),
        }
    }
}

/// `ml_cmp_keys` of two boxed keys, external pids or ports, off the internal-key path.
#[cold]
#[inline(never)]
fn external_keys_cmp(left: u64, right: u64) -> Ordering {
    arinsal_term::raw::compare_external_link_keys(
        raw::external_link_key(left),
        raw::external_link_key(right),
    )
}
