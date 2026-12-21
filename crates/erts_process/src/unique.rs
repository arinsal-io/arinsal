//! Per-scheduler reference and unique-integer state.
//!
//! Port of erts/emulator/beam/erl_bif_unique.c and erl_bif_unique.h, OTP-29.1.1.

mod raw;

use raw::{UniqueDataRead, init_unique_data, next_global_val1, unique_data_read};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Low 18 bits of a reference number (`REF_MASK` in `erl_term.h`).
const REF_MASK: u64 = (1 << 18) - 1;
/// Scheduler ID field in `ref[1]` (`ERTS_REF1_THR_ID_MASK__`).
const THR_ID_MASK: u32 = (1 << 16) - 1;
/// PID-reference marker bit in `ref[1]` (`ERTS_REF1_PID_MARKER_BIT__`).
const REF1_PID_MARKER_BIT: u32 = 1 << 16;
/// Magic-reference marker bit in `ref[1]` (`ERTS_REF1_MAGIC_MARKER_BIT__`).
const REF1_MAGIC_MARKER_BIT: u32 = 1 << 17;
/// Counter bits held in the three reference words (`ERTS_REF1_NUM_MASK__`).
const REF1_NUM_MASK: u32 = !(THR_ID_MASK | REF1_MAGIC_MARKER_BIT | REF1_PID_MARKER_BIT);
/// Counter bits in the internal ordinary-reference identifier.
const VALUE_BITS: u32 = 48;
const VALUE_MASK: u64 = (1 << VALUE_BITS) - 1;
const MIN_SMALL: i128 = -(1_i128 << 59);

/// Whether these numbers need neither PID words nor a saved magic binary.
// Port of erts/emulator/beam/erl_bif_unique.h:152 (erts_is_ordinary_ref_numbers), OTP-29.1.1.
#[inline]
pub fn erts_is_ordinary_ref_numbers(numbers: &[u32; 3]) -> bool {
    numbers[1] & (REF1_MAGIC_MARKER_BIT | REF1_PID_MARKER_BIT) == 0
}

/// The `thr_id`, `unique` and `ref` fields of a scheduler's `SchedRefUnique`.
///
/// They are fields of the scheduler's data (`ErtsSchedulerData`), which code without an
/// `esdp` at hand (VM and NIF calls) reaches through `erts_get_scheduler_data()`.
// Port of erts/emulator/beam/erl_process.h:718-720 (`SchedRefUnique.thr_id`, `.unique`,
// `.ref`) and erl_process.c (`init_scheduler_data`), OTP-29.1.1.
pub struct SchedRefUnique {
    thr_id: Cell<u32>,
    ref_n: Cell<u64>,
    unique_n: Cell<u64>,
}

impl Default for SchedRefUnique {
    fn default() -> Self {
        Self {
            thr_id: Cell::new(0),
            ref_n: Cell::new(REF_INIT_VALUE.load(Ordering::Relaxed)),
            unique_n: Cell::new(0),
        }
    }
}

impl SchedRefUnique {
    /// Allocate the service fields for one normal scheduler.
    pub fn new_normal(thr_id: u32) -> Self {
        Self {
            thr_id: Cell::new(thr_id & THR_ID_MASK),
            ..Self::default()
        }
    }

    /// Allocate the service fields for one dirty scheduler with its erts thread ID.
    pub fn new_dirty(thr_id: u32) -> Self {
        Self {
            thr_id: Cell::new(thr_id & THR_ID_MASK),
            ..Self::default()
        }
    }

    /// Write the next ordinary-reference numbers from this scheduler's `esdp->ref` counter into
    /// `ref_n`.
    // Port of erts/emulator/beam/erl_bif_unique.h:170 (`erts_sched_make_ref_in_array`), OTP-29.1.1.
    #[inline]
    pub fn erts_sched_make_ref_in_array(&self, ref_n: &mut [u32; 3]) {
        let value = self.ref_n.get();
        self.ref_n.set(value.wrapping_add(1));
        erts_set_ref_numbers(ref_n, self.thr_id.get(), value);
    }

    /// Write the next magic-reference numbers from this scheduler's `esdp->ref` counter into
    /// `ref_n`.
    // Port of erts/emulator/beam/erl_bif_unique.h:181 (`erts_sched_make_magic_ref_in_array`),
    // OTP-29.1.1.
    #[inline]
    pub fn erts_sched_make_magic_ref_in_array(&self, ref_n: &mut [u32; 3]) {
        self.erts_sched_make_ref_in_array(ref_n);
        debug_assert_eq!(ref_n[1] & REF1_MAGIC_MARKER_BIT, 0);
        ref_n[1] |= REF1_MAGIC_MARKER_BIT;
    }

    /// Advance this scheduler's unique-integer counter.
    #[inline(always)]
    pub fn bump_unique(&self, positive: bool) -> i128 {
        let value = self.unique_n.get();
        self.unique_n.set(value.wrapping_add(1));
        combine_unique(
            u64::from(self.thr_id.get()),
            value,
            positive,
            unique_data_read(),
        )
    }
}

// Port of erts/emulator/beam/erl_bif_unique.c:41-44, 68 (`global_reference`, `ref_init_value`),
// OTP-29.1.1.
#[repr(C, align(64))]
struct GlobalReference {
    count: AtomicU64,
}

static GLOBAL_REFERENCE: GlobalReference = GlobalReference {
    count: AtomicU64::new(0),
};
static REF_INIT_VALUE: AtomicU64 = AtomicU64::new(0);

// Port of erts/emulator/beam/erl_bif_unique.c (`init_reference`), OTP-29.1.1.
fn init_reference() {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mut value = elapsed.as_secs();
    let micros = elapsed.subsec_micros();
    value |= u64::from(micros) << 32;
    value = value.wrapping_mul(268_438_039);
    value = value.wrapping_add(u64::from(micros));
    let init = value & VALUE_MASK;
    REF_INIT_VALUE.store(init, Ordering::Relaxed);
    GLOBAL_REFERENCE.count.store(init, Ordering::Relaxed);
}

fn ref_key(thr_id: u32, value: u64) -> u64 {
    (u64::from(thr_id & THR_ID_MASK) << VALUE_BITS) | (value & VALUE_MASK)
}

/// Reference words for an ordinary reference identifier.
// Port of erts/emulator/beam/erl_bif_unique.h (`erts_set_ref_numbers`), OTP-29.1.1.
#[inline]
pub fn ordinary_ref_words(id: u64) -> [u32; 3] {
    let thr_id = (id >> VALUE_BITS) as u32;
    let value = id & VALUE_MASK;
    let mut ref_n = [0; 3];
    erts_set_ref_numbers(&mut ref_n, thr_id, value);
    ref_n
}

/// Identifier recovered from three ordinary-reference words.
// Port of erts/emulator/beam/erl_bif_unique.h (`erts_get_ref_numbers_value`), OTP-29.1.1.
#[inline]
pub fn ordinary_ref_key(ids: [u32; 3]) -> u64 {
    let thr_id = ids[1] & THR_ID_MASK;
    let value = (u64::from(ids[2]) << 32)
        | (u64::from(ids[1]) & u64::from(REF1_NUM_MASK))
        | (u64::from(ids[0]) & REF_MASK);
    ref_key(thr_id, value)
}

/// Scheduler identity encoded in the packed ordinary-reference key.
pub fn ref_numbers_thr_id(key: u64) -> usize {
    (key >> VALUE_BITS) as usize
}

/// Scheduler identity encoded in the reference's three numbers.
// Port of erts/emulator/beam/erl_bif_unique.h (erts_get_ref_numbers_thr_id), OTP-29.1.1.
pub fn erts_get_ref_numbers_thr_id(numbers: [u32; 3]) -> usize {
    (numbers[1] & THR_ID_MASK) as usize
}

/// Write `thr_id` and `value` into the three reference words `ref_n`.
// Port of erts/emulator/beam/erl_bif_unique.h:118 (`erts_set_ref_numbers`), OTP-29.1.1.
#[inline]
pub fn erts_set_ref_numbers(ref_n: &mut [u32; 3], thr_id: u32, value: u64) {
    debug_assert_eq!(thr_id, thr_id & THR_ID_MASK);
    ref_n[0] = (value & REF_MASK) as u32;
    ref_n[1] = (value as u32 & REF1_NUM_MASK) | (thr_id & THR_ID_MASK);
    ref_n[2] = (value >> 32) as u32;
}

/// Write the next ordinary-reference numbers from the current scheduler, or the global counter
/// off-scheduler, into `ref_n`.
// Port of erts/emulator/beam/erl_bif_unique.c:101-114 (`erts_make_ref_in_array`), OTP-29.1.1:
// defined in the emulator next to `ErtsSchedulerData`, which it reads through
// `erts_get_scheduler_data()`.
#[inline]
pub fn erts_make_ref_in_array(ref_n: &mut [u32; 3]) {
    crate::raw::emulator::erts_make_ref_in_array(ref_n);
}

/// Write the next magic-reference numbers from the current scheduler, or the global counter
/// off-scheduler, into `ref_n`.
// Port of erts/emulator/beam/erl_bif_unique.c:117-122 (`erts_make_magic_ref_in_array`),
// OTP-29.1.1.
#[inline]
pub fn erts_make_magic_ref_in_array(ref_n: &mut [u32; 3]) {
    erts_make_ref_in_array(ref_n);
    debug_assert_eq!(ref_n[1] & REF1_MAGIC_MARKER_BIT, 0);
    ref_n[1] |= REF1_MAGIC_MARKER_BIT;
}

/// Next ordinary-reference words from the current scheduler, or the global counter off-scheduler.
// Port of erts/emulator/beam/erl_bif_unique.c (`make_ref_in_array`), OTP-29.1.1.
#[inline]
pub fn next_ref_words() -> [u32; 3] {
    let mut ref_n = [0; 3];
    erts_make_ref_in_array(&mut ref_n);
    ref_n
}

/// Next ordinary-reference identifier.
#[inline]
pub fn next_ref_id() -> u64 {
    let mut ref_n = [0; 3];
    erts_make_ref_in_array(&mut ref_n);
    ordinary_ref_key(ref_n)
}

// Keep the atomic increment out of line while leaving `global_make_ref_in_array` inline so the
// caller's `ref_n` array never escapes to memory on the hot scheduler path.
#[cold]
#[inline(never)]
fn global_ref_next_value() -> u64 {
    GLOBAL_REFERENCE
        .count
        .fetch_add(1, Ordering::SeqCst)
        .wrapping_add(1)
}

/// `global_make_ref_in_array`: the next reference numbers from the global counter, the
/// `erts_make_ref_in_array` path of a thread without scheduler data.
// Port of erts/emulator/beam/erl_bif_unique.c:91 (`global_make_ref_in_array`), OTP-29.1.1.
#[inline]
pub fn global_make_ref_in_array(thr_id: u32, ref_n: &mut [u32; 3]) {
    let value = global_ref_next_value();
    erts_set_ref_numbers(ref_n, thr_id, value);
}

static NORMAL_SCHEDULERS: AtomicU64 = AtomicU64::new(1);

/// Set the node's scheduler counts and initialize reference/unique-integer state once at startup,
/// before starting its scheduler threads.
// Port of erts/emulator/beam/erl_bif_unique.c (`erts_bif_unique_init`, `init_unique_integer`),
// OTP-29.1.1.
pub fn init_unique_scheduler_count(normal: u32, dirty_cpu: u32, dirty_io: u32) {
    NORMAL_SCHEDULERS.store(u64::from(normal.max(1)), Ordering::Relaxed);
    init_reference();
    let val0_max = u64::from(normal) + u64::from(dirty_cpu) + u64::from(dirty_io);
    let bits = val0_max.max(1).ilog2() + 1;
    init_unique_data(bits);
}

/// Configured normal scheduler count used to number dirty schedulers.
// Port of erts/emulator/beam/erl_bif_unique.c (`init_unique_integer`), OTP-29.1.1.
#[inline]
pub fn normal_scheduler_count() -> u32 {
    NORMAL_SCHEDULERS.load(Ordering::Relaxed) as u32
}

/// Next non-monotonic unique integer on the current scheduler.
// Port of erts/emulator/beam/erl_bif_unique.c (`unique_integer_bif`,
// `bld_unique_integer_term`), OTP-29.1.1: defined in the emulator next to `ErtsSchedulerData`.
#[inline]
pub fn next_unique_integer(positive: bool) -> i128 {
    crate::raw::emulator::next_unique_integer(positive)
}

/// The unique integer of a thread without scheduler data: thread id 0 and the global
/// `unique_data.w.val1` counter.
// Port of erts/emulator/beam/erl_bif_unique.c (`unique_integer_bif`, `bld_unique_integer_term`),
// OTP-29.1.1.
#[inline]
pub fn global_unique_integer(positive: bool) -> i128 {
    combine_unique(0, next_global_val1(), positive, unique_data_read())
}

// Port of erts/emulator/beam/erl_bif_unique.c (bld_unique_integer_term), OTP-29.1.1.
#[inline(always)]
fn combine_unique(thr_id: u64, unique: u64, positive: bool, data: &UniqueDataRead) -> i128 {
    let mut low = thr_id | unique.wrapping_shl(data.left_shift);
    let mut high = unique.wrapping_shr(data.right_shift) & data.mask;
    if positive {
        low = low.wrapping_add(1);
        if low == 0 {
            high = high.wrapping_add(1);
        }
    } else if high == 0 && low < (1_u64 << 59) {
        return MIN_SMALL + i128::from(low);
    } else {
        if low < (1_u64 << 59) {
            high = high.wrapping_sub(1);
        }
        low = low.wrapping_add(MIN_SMALL as u64);
    }
    ((u128::from(high) << 64) | u128::from(low)) as i128
}

/// The integer produced by `erts_debug:get_internal_state({make_unique_integer, Val0, Val1})`.
// Port of erts/emulator/beam/erl_bif_unique.c (`erts_debug_make_unique_integer`), OTP-29.1.1.
pub fn debug_make_unique_integer(val0: u64, val1: u64) -> i128 {
    combine_unique(val0, val1, false, unique_data_read())
}

#[repr(C, align(64))]
struct RawUniqueMonotonicInteger {
    value: AtomicU64,
}

// Port of erts/emulator/beam/erl_bif_unique.c:648-653 (`raw_unique_monotonic_integer`),
// OTP-29.1.1.
static RAW_UNIQUE_MONOTONIC_INTEGER: RawUniqueMonotonicInteger = RawUniqueMonotonicInteger {
    value: AtomicU64::new(0),
};

/// Return the raw counter value shared by monotonic integers and port unlink ids.
// Port of erts/emulator/beam/erl_bif_unique.c (erts_raw_get_unique_monotonic_integer), OTP-29.1.1.
pub fn raw_get_unique_monotonic_integer() -> u64 {
    RAW_UNIQUE_MONOTONIC_INTEGER
        .value
        .fetch_add(1, Ordering::SeqCst)
}

/// Next strictly monotonic unique integer, as `erlang:unique_integer([monotonic])`.
// Port of erts/emulator/beam/erl_bif_unique.c (`get_raw_unique_monotonic_integer`,
// `make_unique_monotonic_integer_value`), OTP-29.1.1.
pub fn next_unique_monotonic() -> i128 {
    MIN_SMALL + i128::from(raw_get_unique_monotonic_integer())
}

/// Next strictly increasing positive monotonic unique integer.
pub fn next_unique_monotonic_positive() -> i128 {
    i128::from(raw_get_unique_monotonic_integer().wrapping_add(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;

    #[test]
    fn debug_unique_integer_follows_the_layout_width() {
        let build = |bits, val0, val1| combine_unique(val0, val1, false, &raw::layout_for(bits));
        assert_eq!(build(5, 0, 1), MIN_SMALL + 32);
        assert_eq!(build(6, 0, 1), MIN_SMALL + 64);
        assert_eq!(build(6, 3, 0), MIN_SMALL + 3);
    }

    #[test]
    fn ref_words_roundtrip_the_id() {
        let value = 0x1234_5678_9abc;
        let mut words = [0; 3];
        erts_set_ref_numbers(&mut words, 3, value);
        assert_eq!(ordinary_ref_key(words), ref_key(3, value));
        assert_eq!(words[1] & THR_ID_MASK, 3);
        assert_eq!(ordinary_ref_words(ordinary_ref_key(words)), words);
    }

    #[test]
    fn scheduler_data_keeps_its_reference_counter() {
        let data = SchedRefUnique {
            thr_id: Cell::new(7),
            ref_n: Cell::new(9),
            unique_n: Cell::new(0),
        };
        let mut first = [0; 3];
        let mut second = [0; 3];
        let mut expected_first = [0; 3];
        let mut expected_second = [0; 3];
        data.erts_sched_make_ref_in_array(&mut first);
        data.erts_sched_make_ref_in_array(&mut second);
        erts_set_ref_numbers(&mut expected_first, 7, 9);
        erts_set_ref_numbers(&mut expected_second, 7, 10);
        assert_eq!(first, expected_first);
        assert_eq!(second, expected_second);

        let mut magic = [0; 3];
        let mut expected_magic = [0; 3];
        data.erts_sched_make_magic_ref_in_array(&mut magic);
        erts_set_ref_numbers(&mut expected_magic, 7, 11);
        expected_magic[1] |= REF1_MAGIC_MARKER_BIT;
        assert_eq!(magic, expected_magic);
    }
}
