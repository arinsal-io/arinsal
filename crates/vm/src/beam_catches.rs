//! Catch handler tables of native code, indexed by the active or staging code index.
// Port of erts/emulator/beam/beam_catches.c and beam_catches.h, OTP-29.1.1.

mod raw;

use arinsal_thr_progress::erts_cache_aligned;
use std::sync::atomic::Ordering::Relaxed;

use crate::code_ix::{erts_active_code_ix, erts_staging_code_ix};
use arinsal_term::{ERTS_NUM_CODE_IX, Term};
use raw::{BcPool, BeamCatch};

const TAG_IMMED2_SIZE: u32 = 6;
const TAG_IMMED2_MASK: u64 = (1 << TAG_IMMED2_SIZE) - 1;
const TAG_IMMED2_CATCH: u64 = Term::catch(0).word();

/// Test the immediate catch tag on a stack word.
// Port of erts/emulator/beam/erl_term.h:1385-1389 (is_catch), OTP-29.1.1.
#[inline]
pub(crate) const fn is_catch(word: u64) -> bool {
    word & TAG_IMMED2_MASK == TAG_IMMED2_CATCH
}

/// The handler PC named by a catch-tagged stack word.
// Port of erts/emulator/beam/beam_catches.h:45 (catch_pc) and
// erl_term.h:1388-1390 (catch_val), OTP-29.1.1.
#[inline]
pub(crate) fn catch_pc(word: u64) -> usize {
    debug_assert!(is_catch(word));
    beam_catches_car((word >> TAG_IMMED2_SIZE) as u32)
}

const DEFAULT_TABSIZE: u32 = 1024;

/// End of a module's catch list (`(unsigned)-1`).
pub(crate) const BEAM_CATCHES_NIL: u32 = u32::MAX;

erts_cache_aligned! {
    /// `static struct bc_pool bccix[ERTS_NUM_CODE_IX]`.
    static BCCIX: [BcPool; ERTS_NUM_CODE_IX] = [const { BcPool::empty() }; ERTS_NUM_CODE_IX];
}

/// Installs the initial catch area shared by each code index, before schedulers start.
// Port of erts/emulator/beam/beam_catches.c:59-75 (beam_catches_init), OTP-29.1.1.
pub(crate) fn beam_catches_init() {
    let table = raw::alloc(DEFAULT_TABSIZE);
    for pool in BCCIX.iter() {
        pool.free_list.store(-1, Relaxed);
        pool.high_mark.store(0, Relaxed);
        pool.tabsize.store(DEFAULT_TABSIZE, Relaxed);
        pool.beam_catches.store(table, Relaxed);
    }
}

// Port of erts/emulator/beam/beam_catches.c:76-87 (gc_old_vec), OTP-29.1.1.
fn gc_old_vec(table: *mut BeamCatch) {
    if BCCIX
        .iter()
        .all(|pool| pool.beam_catches.load(Relaxed) != table)
    {
        raw::free(table);
    }
}

/// The staging pool becomes a copy of the active one (sharing its table).
// Port of erts/emulator/beam/beam_catches.c:89-99 (beam_catches_start_staging), OTP-29.1.1.
pub(crate) fn beam_catches_start_staging() {
    let dst = &BCCIX[erts_staging_code_ix()];
    let src = &BCCIX[erts_active_code_ix()];
    #[cfg(debug_assertions)]
    debug_assert!(src.is_staging.load(Relaxed) == 0 && dst.is_staging.load(Relaxed) == 0);
    let previous = dst.beam_catches.load(Relaxed);
    dst.free_list.store(src.free_list.load(Relaxed), Relaxed);
    dst.high_mark.store(src.high_mark.load(Relaxed), Relaxed);
    dst.tabsize.store(src.tabsize.load(Relaxed), Relaxed);
    dst.beam_catches
        .store(src.beam_catches.load(Relaxed), Relaxed);
    gc_old_vec(previous);
    #[cfg(debug_assertions)]
    dst.is_staging.store(1, Relaxed);
}

/// Leaves the catch staging area. The commit publishes the selected pool with its code index.
// Port of erts/emulator/beam/beam_catches.c:102-105 (beam_catches_end_staging), OTP-29.1.1.
pub(crate) fn beam_catches_end_staging(_commit: bool) {
    #[cfg(debug_assertions)]
    BCCIX[erts_staging_code_ix()].is_staging.store(0, Relaxed);
}

/// Adds a handler to the staging pool in front of the module's list `cdr`.
// Port of erts/emulator/beam/beam_catches.c:107-144 (beam_catches_cons), OTP-29.1.1.
#[unsafe(no_mangle)]
pub extern "C" fn beam_catches_cons(cp: usize, cdr: u32, cdrpp: *mut *mut usize) -> u32 {
    let pool = &BCCIX[erts_staging_code_ix()];
    #[cfg(debug_assertions)]
    debug_assert_eq!(pool.is_staging.load(Relaxed), 1);
    let mut table = pool.beam_catches.load(Relaxed);
    let free_list = pool.free_list.load(Relaxed);
    let i = if free_list >= 0 {
        let i = free_list as u32;
        pool.free_list.store(raw::cdr(table, i) as i32, Relaxed);
        i
    } else {
        let high_mark = pool.high_mark.load(Relaxed);
        let tabsize = pool.tabsize.load(Relaxed);
        if high_mark >= tabsize {
            let previous = table;
            let size = tabsize * 2;
            table = raw::alloc(size);
            pool.beam_catches.store(table, Relaxed);
            raw::copy(previous, table, tabsize);
            gc_old_vec(previous);
            pool.tabsize.store(size, Relaxed);
        }
        pool.high_mark.store(high_mark + 1, Relaxed);
        high_mark
    };
    raw::write(table, i, cp, cdr, cdrpp);
    i
}
const _: arinsal_beamasm::common::beam_jit_common_hpp::BeamCatchesConsFn = beam_catches_cons;

/// Handler address of catch `i` in `bccix[erts_active_code_ix()]`.
// Port of erts/emulator/beam/beam_catches.c:146-154 (beam_catches_car), OTP-29.1.1.
// Keep the call from the stack walk out of line as in beam_catches.h:39.
#[inline(never)]
fn beam_catches_car(i: u32) -> usize {
    let pool = raw::active_pool(&BCCIX);
    if i >= pool.tabsize.load(Relaxed) {
        catch_index_out_of_range(i);
    }
    raw::cp(pool.beam_catches.load(Relaxed), i)
}

// Port of the out-of-range erts_exit call in erts/emulator/beam/beam_catches.c:151,
// OTP-29.1.1. Build the diagnostic after entering the fatal path.
#[cold]
#[inline(never)]
fn catch_index_out_of_range(i: u32) -> ! {
    crate::natives::node::erts_exit_dump(&format!(
        "beam_catches_delmod: index {i:#x} is out of range"
    ));
}

/// Moves a purged module's catch list to the free list of `code_ix`.
// Port of erts/emulator/beam/beam_catches.c:166-205 (beam_catches_delmod), OTP-29.1.1.
pub(crate) fn beam_catches_delmod(head: u32, code_start: usize, code_bytes: usize, code_ix: usize) {
    let pool = &BCCIX[code_ix];
    let table = pool.beam_catches.load(Relaxed);
    let mut i = head;
    while i != BEAM_CATCHES_NIL {
        if i >= pool.tabsize.load(Relaxed) {
            catch_index_out_of_range(i);
        }
        let catch_addr = raw::cp(table, i);
        if !(code_start..code_start + code_bytes).contains(&catch_addr) {
            crate::natives::node::erts_exit_dump(&format!(
                "beam_catches_delmod: item {i:#x} has cp {catch_addr:#x} which is not in module's range [{code_start:#x},{:#x}[",
                code_start + code_bytes
            ));
        }
        let next = raw::release(table, i, pool.free_list.load(Relaxed));
        pool.free_list.store(i as i32, Relaxed);
        i = next;
    }
}

/// Returns `(handler_pc, catch_term)` for every catch of a loaded module instance in
/// emission order (reversing the linked list rooted at `head`).
pub(crate) fn module_catches(head: u32, code_ix: usize) -> Vec<(usize, u32)> {
    let pool = &BCCIX[code_ix];
    let table = pool.beam_catches.load(Relaxed);
    let tabsize = pool.tabsize.load(Relaxed);
    let mut out = Vec::new();
    let mut i = head;
    while i != BEAM_CATCHES_NIL {
        assert!(i < tabsize, "module catch index {i:#x} out of range");
        let cp = raw::cp(table, i);
        let term = Term::catch(u64::from(i)).word() as u32;
        out.push((cp, term));
        i = raw::cdr(table, i);
    }
    out.reverse();
    out
}
