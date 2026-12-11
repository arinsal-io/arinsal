//! `unicode:characters_to_binary/2` of erl_unicode.c.
//!
//! Port of erts/emulator/beam/erl_unicode.c (unicode_characters_to_binary_2, utf8_need,
//! do_build_utf8, copy_utf8_bin, build_utf8_return, characters_to_utf8_trap), OTP-29.1.1.
//! Each BIF is `bif_table[].f` with `(c_p, reg, I)`. A conversion that runs out of loop
//! iterations traps with `BIF_TRAP4` to the hidden `erlang:characters_to_utf8_trap/4` export,
//! the binary being filled and the rest of the input in its arguments.

mod raw;

use crate::Process;
use crate::erl_sys_common_misc::{
    ERL_FILENAME_LATIN1, ERL_FILENAME_UTF8, ERL_FILENAME_UTF8_MAC, ERL_FILENAME_WARNING_ERROR,
    ERL_FILENAME_WARNING_IGNORE, ERL_PRINTABLE_CHARACTERS_UNICODE, erts_get_filename_warning_type,
    erts_get_native_filename_encoding, erts_get_printable_characters,
};
use crate::natives::bif::bif_badarg;
use crate::natives::bif::bif_trap_export;
use crate::natives::bif::bump_all_reds;
use crate::natives::bif::erts_bif_prep_trap;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ProcessHeapHandle;
use arinsal_term::erl_bits::with_aligned_bytes;
use arinsal_term::raw::estack::ErtsEStack;
use arinsal_term::raw::{BinRef, Cons, bitstring_extent, cons_at};
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, atoms};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, Ordering};

static CHARACTERS_TO_UTF8_TRAP_EXPORT: crate::export::ExportStatic =
    crate::export::ExportStatic::new();
static CHARACTERS_TO_LIST_TRAP_1_EXPORT: crate::export::ExportStatic =
    crate::export::ExportStatic::new();
static CHARACTERS_TO_LIST_TRAP_2_EXPORT: crate::export::ExportStatic =
    crate::export::ExportStatic::new();
static CHARACTERS_TO_LIST_TRAP_3_EXPORT: crate::export::ExportStatic =
    crate::export::ExportStatic::new();
static CHARACTERS_TO_LIST_TRAP_4_EXPORT: crate::export::ExportStatic =
    crate::export::ExportStatic::new();
static CHARACTERS_TO_BINARY_INT_EXPORT: crate::export::ExportPtr = crate::export::ExportPtr::new();
static CHARACTERS_TO_LIST_INT_EXPORT: crate::export::ExportPtr = crate::export::ExportPtr::new();

/// Initialize Unicode's private continuation exports and internal Erlang exports.
// Port of erts/emulator/beam/erl_unicode.c:79-102 (erts_init_unicode), OTP-29.1.1.
pub(crate) fn init_trap_exports() {
    crate::natives::bif::erts_init_trap_export(
        &CHARACTERS_TO_UTF8_TRAP_EXPORT,
        "erlang",
        "characters_to_utf8_trap",
        4,
        crate::bif_table::bif!(characters_to_utf8_trap),
    );
    crate::natives::bif::erts_init_trap_export(
        &CHARACTERS_TO_LIST_TRAP_1_EXPORT,
        "erlang",
        "characters_to_list_trap_1",
        3,
        crate::bif_table::bif!(characters_to_list_trap_1),
    );
    crate::natives::bif::erts_init_trap_export(
        &CHARACTERS_TO_LIST_TRAP_2_EXPORT,
        "erlang",
        "characters_to_list_trap_2",
        3,
        crate::bif_table::bif!(characters_to_list_trap_2),
    );
    crate::natives::bif::erts_init_trap_export(
        &CHARACTERS_TO_LIST_TRAP_3_EXPORT,
        "erlang",
        "characters_to_list_trap_3",
        3,
        crate::bif_table::bif!(characters_to_list_trap_3),
    );
    crate::natives::bif::erts_init_trap_export(
        &CHARACTERS_TO_LIST_TRAP_4_EXPORT,
        "erlang",
        "characters_to_list_trap_4",
        1,
        crate::bif_table::bif!(characters_to_list_trap_4),
    );
    crate::export::export_put_into(
        &CHARACTERS_TO_BINARY_INT_EXPORT,
        "unicode",
        "characters_to_binary_int",
        2,
    );
    crate::export::export_put_into(
        &CHARACTERS_TO_LIST_INT_EXPORT,
        "unicode",
        "characters_to_list_int",
        2,
    );
}

fn characters_to_utf8_trap_export() -> &'static arinsal_term::ExportEntry {
    CHARACTERS_TO_UTF8_TRAP_EXPORT.get()
}

fn characters_to_list_trap_1_export() -> &'static arinsal_term::ExportEntry {
    CHARACTERS_TO_LIST_TRAP_1_EXPORT.get()
}

fn characters_to_list_trap_2_export() -> &'static arinsal_term::ExportEntry {
    CHARACTERS_TO_LIST_TRAP_2_EXPORT.get()
}

fn characters_to_list_trap_3_export() -> &'static arinsal_term::ExportEntry {
    CHARACTERS_TO_LIST_TRAP_3_EXPORT.get()
}

fn characters_to_list_trap_4_export() -> &'static arinsal_term::ExportEntry {
    CHARACTERS_TO_LIST_TRAP_4_EXPORT.get()
}

fn characters_to_binary_int_export() -> &'static arinsal_term::ExportEntry {
    CHARACTERS_TO_BINARY_INT_EXPORT.get()
}

fn characters_to_list_int_export() -> &'static arinsal_term::ExportEntry {
    CHARACTERS_TO_LIST_INT_EXPORT.get()
}

/// `LOOP_FACTOR` and `LOOP_FACTOR_SIMPLE`.
const LOOP_FACTOR: i32 = 10;
const LOOP_FACTOR_SIMPLE: i32 = 50;
const DEFAULT_LOOP_LIMIT: u64 = (crate::process::CONTEXT_REDS * LOOP_FACTOR) as u64;
static MAX_LOOP_LIMIT: AtomicU64 = AtomicU64::new(DEFAULT_LOOP_LIMIT);
/// `ERL_ONHEAP_BINARY_LIMIT`.
const ERL_ONHEAP_BINARY_LIMIT: i64 = 64;

/// Set the Unicode work limit for erts_debug, returning its previous value.
// Port of erts/emulator/beam/erl_unicode.c (erts_unicode_set_loop_limit), OTP-29.1.1.
pub(super) fn erts_unicode_set_loop_limit(limit: i64) -> i64 {
    let limit = if limit <= 0 {
        DEFAULT_LOOP_LIMIT
    } else {
        limit as u64
    };
    MAX_LOOP_LIMIT.swap(limit, Ordering::Relaxed) as i64
}

/// `allowed_iterations`.
// Port of erts/emulator/beam/erl_unicode.c (allowed_iterations), OTP-29.1.1.
fn allowed_iterations(process: &Process) -> i64 {
    let tmp = process.heap.abi.fcalls.wrapping_mul(LOOP_FACTOR);
    let max_loop_limit = MAX_LOOP_LIMIT.load(Ordering::Relaxed) as i32;
    i64::from(max_loop_limit.min(tmp))
}

/// `cost_to_proc`.
// Port of erts/emulator/beam/erl_unicode.c (cost_to_proc), OTP-29.1.1.
fn cost_to_proc(p: &mut crate::CP<'_>, cost: i64) {
    let reds = (cost / i64::from(LOOP_FACTOR)) as i32;
    crate::natives::bif::bump_reds(p, reds);
}

/// `simple_loops_to_common`.
fn simple_loops_to_common(cost: i64) -> i64 {
    i64::from(cost as i32 / (LOOP_FACTOR_SIMPLE / LOOP_FACTOR))
}

/// The bytes of a byte-sized bitstring (`erts_get_aligned_binary_bytes`), copying when the
/// binary does not start on a byte boundary; `None` when its size is not a whole number of
/// bytes.
fn aligned_bytes(term: Term) -> Option<std::borrow::Cow<'static, [u8]>> {
    let view = BinRef::try_from(term).ok()?;
    if let Some(bytes) = view.bytes() {
        return Some(std::borrow::Cow::Borrowed(bytes));
    }
    let bits = view.bit_len();
    if !bits.is_multiple_of(8) {
        return None;
    }
    let mut copy = vec![0u8; bits / 8];
    arinsal_term::erl_bits::copy_bitstring_range(term, 0, &mut copy, bits).ok()?;
    Some(std::borrow::Cow::Owned(copy))
}

/// Return the bit count of a byte-sized bitstring, or -1 for an invalid size.
/// The UTF-8 sizing walk uses this count directly.
// Port of erts/emulator/beam/erl_unicode.c (aligned_binary_size), OTP-29.1.1.
fn aligned_binary_size(term: Term) -> i64 {
    match bitstring_extent(term) {
        Some((_, size)) if size.is_multiple_of(8) => i64::try_from(size).unwrap_or(-1),
        _ => -1,
    }
}

/// `latin1_binary_need`.
fn latin1_binary_need(term: Term) -> i64 {
    with_aligned_bytes(term, |bytes| {
        bytes
            .iter()
            .map(|&byte| if byte & 0x80 != 0 { 2 } else { 1 })
            .sum()
    })
    .unwrap_or(-1)
}

fn is_bitstring(term: Term) -> bool {
    bitstring_extent(term).is_some()
}

/// `utf8_len`.
fn utf8_len(first: u8) -> i32 {
    if first & 0x80 == 0 {
        1
    } else if first & 0xE0 == 0xC0 {
        2
    } else if first & 0xF0 == 0xE0 {
        3
    } else if first & 0xF8 == 0xF0 {
        4
    } else {
        -1
    }
}

/// What `copy_utf8_bin` reports besides the bytes copied: the position of the first invalid
/// byte of `source`, if any.
struct CopyResult {
    copied: usize,
    err_pos: Option<usize>,
}

/// `copy_utf8_bin`: copy the valid UTF-8 of `source` to `target`, holding back an incomplete
/// character at the end in `leftover` when one is given.
// Port of erts/emulator/beam/erl_unicode.c (copy_utf8_bin), OTP-29.1.1.
fn copy_utf8_bin(
    target: &mut [MaybeUninit<u8>],
    source: &[u8],
    mut leftover: Option<(&mut [u8; 4], &mut usize)>,
    characters: &mut usize,
) -> CopyResult {
    let mut copied = 0usize;
    let mut at = 0usize;
    let mut size = source.len();
    if let Some((buffer, count)) = leftover.as_mut()
        && **count != 0
    {
        let need = utf8_len(buffer[0]);
        let from_source = need as usize - **count;
        if size < from_source {
            buffer[**count..**count + size].copy_from_slice(source);
            **count += size;
            return CopyResult {
                copied: 0,
                err_pos: None,
            };
        }
        buffer[**count..**count + from_source].copy_from_slice(&source[..from_source]);
        let result = copy_utf8_bin(
            &mut target[..need as usize],
            &buffer[..need as usize],
            None,
            characters,
        );
        if result.err_pos.is_some() {
            return CopyResult {
                copied: 0,
                err_pos: Some(0),
            };
        }
        copied += result.copied;
        **count = 0;
        size -= from_source;
        at += from_source;
    }
    let source = &source[at..];
    let mut s = 0usize;
    let mut t = copied;
    macro_rules! stop {
        () => {
            return CopyResult {
                copied: t,
                err_pos: Some(at + s),
            }
        };
    }
    while size > 0 {
        let byte = source[s];
        if byte & 0x80 == 0 {
            target[t].write(byte);
            t += 1;
            s += 1;
            size -= 1;
        } else if byte & 0xE0 == 0xC0 {
            if let Some((buffer, count)) = leftover.as_mut()
                && size < 2
            {
                buffer[0] = byte;
                **count = 1;
                break;
            }
            if size < 2 || source[s + 1] & 0xC0 != 0x80 || byte < 0xC2 {
                stop!();
            }
            target[t..t + 2].write_copy_of_slice(&source[s..s + 2]);
            t += 2;
            s += 2;
            size -= 2;
        } else if byte & 0xF0 == 0xE0 {
            if let Some((buffer, count)) = leftover.as_mut()
                && size < 3
            {
                buffer[..size].copy_from_slice(&source[s..s + size]);
                **count = size;
                break;
            }
            if size < 3
                || source[s + 1] & 0xC0 != 0x80
                || source[s + 2] & 0xC0 != 0x80
                || (byte == 0xE0 && source[s + 1] < 0xA0)
            {
                stop!();
            }
            if byte & 0xF == 0xD && source[s + 1] & 0x20 != 0 {
                stop!();
            }
            target[t..t + 3].write_copy_of_slice(&source[s..s + 3]);
            t += 3;
            s += 3;
            size -= 3;
        } else if byte & 0xF8 == 0xF0 {
            if let Some((buffer, count)) = leftover.as_mut()
                && size < 4
            {
                buffer[..size].copy_from_slice(&source[s..s + size]);
                **count = size;
                break;
            }
            if size < 4
                || source[s + 1] & 0xC0 != 0x80
                || source[s + 2] & 0xC0 != 0x80
                || source[s + 3] & 0xC0 != 0x80
                || (byte == 0xF0 && source[s + 1] < 0x90)
            {
                stop!();
            }
            if byte & 0x7 > 0x4 || (byte & 0x7 == 0x4 && source[s + 1] & 0x3F > 0xF) {
                stop!();
            }
            target[t..t + 4].write_copy_of_slice(&source[s..s + 4]);
            t += 4;
            s += 4;
            size -= 4;
        } else {
            stop!();
        }
        *characters += 1;
    }
    CopyResult {
        copied: t,
        err_pos: None,
    }
}

/// `utf8_need`: the size of the UTF-8 (or Latin-1 turned UTF-8) result, -1 when the input is
/// not a chardata, and the cost in loop iterations.
// Port of erts/emulator/beam/erl_unicode.c (utf8_need), OTP-29.1.1.
fn utf8_need(ioterm: Term, latin1: bool) -> (i64, i64) {
    if ioterm == Term::NIL {
        return (0, 0);
    }
    if is_bitstring(ioterm) {
        return if latin1 {
            let x = latin1_binary_need(ioterm);
            (x, x)
        } else {
            (aligned_binary_size(ioterm), 1)
        };
    }
    if Cons::list_val(ioterm).is_none() {
        return (-1, 0);
    }
    let mut default = [MaybeUninit::uninit(); 16];
    let mut stack = ErtsEStack::new(&mut default);
    let mut need = 0i64;
    let mut cost = 0i64;
    stack.push(ioterm);
    while !stack.is_empty() {
        let mut ioterm = stack.pop();
        if ioterm == Term::NIL {
            continue;
        }
        if let Some(mut cell) = Cons::list_val(ioterm) {
            'again: loop {
                let mut obj = cell.head();
                loop {
                    if is_small(obj) {
                        loop {
                            let x = unsigned_val(obj);
                            need += if x < 0x80 {
                                1
                            } else if x < 0x800 {
                                2
                            } else if x < 0x10000 {
                                3
                            } else {
                                4
                            };
                            cost += 1;
                            ioterm = cell.tail();
                            let Some(next) = Cons::list_val(ioterm) else {
                                break;
                            };
                            cell = next;
                            obj = cell.head();
                            if !is_small(obj) {
                                break;
                            }
                        }
                    } else if obj == Term::NIL {
                        ioterm = cell.tail();
                        let Some(next) = Cons::list_val(ioterm) else {
                            break;
                        };
                        cell = next;
                        obj = cell.head();
                    } else if let Some(next) = Cons::list_val(obj) {
                        stack.push(cell.tail());
                        cell = next;
                        continue 'again;
                    } else if is_bitstring(obj) {
                        let x = if latin1 {
                            let x = latin1_binary_need(obj);
                            if x < 0 {
                                return (x, cost);
                            }
                            cost += x;
                            x
                        } else {
                            let x = aligned_binary_size(obj);
                            if x < 0 {
                                return (x, cost);
                            }
                            cost += 1;
                            x
                        };
                        need += x;
                        ioterm = cell.tail();
                        if let Some(next) = Cons::list_val(ioterm) {
                            cell = next;
                            obj = cell.head();
                        }
                    } else if is_bignum(obj) {
                        // An error that do_build_utf8 reports with the informative tuple.
                        return (need, cost);
                    } else {
                        return (-1, cost);
                    }
                    if Cons::list_val(ioterm).is_none() {
                        break;
                    }
                }
                break;
            }
        }
        if Cons::list_val(ioterm).is_none() && ioterm != Term::NIL {
            // Improper list end.
            if is_bitstring(ioterm) {
                let x = if latin1 {
                    let x = latin1_binary_need(ioterm);
                    if x < 0 {
                        return (x, cost);
                    }
                    cost += x;
                    x
                } else {
                    let x = aligned_binary_size(ioterm);
                    if x < 0 {
                        return (x, cost);
                    }
                    cost += 1;
                    x
                };
                need += x;
            } else {
                return (-1, cost);
            }
        }
    }
    (need, cost)
}

// Port of erts/emulator/beam/erl_term.h (is_small, unsigned_val), OTP-29.1.1.
#[inline(always)]
fn is_small(obj: Term) -> bool {
    obj.tagged_word() & 15 == 15
}

/// Extract the payload after `is_small`; negative terms are outside the code point range.
#[inline(always)]
fn unsigned_val(obj: Term) -> u64 {
    obj.tagged_word() >> 4
}

/// `is_big`.
fn is_bignum(term: Term) -> bool {
    term.header()
        .is_some_and(|header| matches!(header & 63, 0x10 | 0x14))
}

/// The state `do_build_utf8` threads through its recursion (`pos`, `characters`,
/// `left`, `err`, `leftover`, `num_leftovers`).
struct BuildState {
    pos: usize,
    characters: usize,
    left: i64,
    err: bool,
    leftover: [u8; 4],
    num_leftovers: usize,
}

impl BuildState {
    fn new(pos: usize, characters: usize, left: i64) -> Self {
        Self {
            pos,
            characters,
            left,
            err: false,
            leftover: [0; 4],
            num_leftovers: 0,
        }
    }
}

/// `CONS(hp, head, tail)` on the process heap.
fn cons(p: &mut crate::CP<'_>, head: Term, tail: Term) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).cons(head, tail)
}

/// `do_build_utf8`: convert `ioterm` into `state.target` until `state.left` runs out; returns
/// what is left of the input (`NIL` when all was converted).
// Port of erts/emulator/beam/erl_unicode.c (do_build_utf8), OTP-29.1.1.
fn do_build_utf8(
    p: &mut crate::CP<'_>,
    ioterm: Term,
    state: &mut BuildState,
    target: &mut [MaybeUninit<u8>],
    latin1: bool,
) -> Term {
    let mut ioterm = ioterm;
    state.err = false;
    if state.left <= 0 || ioterm == Term::NIL {
        return ioterm;
    }
    if is_bitstring(ioterm) {
        return match with_aligned_bytes(ioterm, |bytes| {
            let orig_size = bytes.len();
            let mut size = orig_size;
            let mut res_term = Term::NIL;
            // Do not split a binary in the middle of a character.
            if !latin1 {
                while size as i64 > state.left && bytes[state.left as usize] & 0xC0 == 0x80 {
                    state.left += 1;
                }
            }
            if size as i64 > state.left {
                let left = state.left as usize;
                res_term = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                    .extracted_sub_binary(ioterm, left * 8, (size - left) * 8)
                    .expect("a range within the source binary");
                size = left;
            }
            if !latin1 {
                let leftover = Some((&mut state.leftover, &mut state.num_leftovers));
                let result = copy_utf8_bin(
                    &mut target[state.pos..],
                    &bytes[..size],
                    leftover,
                    &mut state.characters,
                );
                state.pos += result.copied;
                if let Some(rest_offset) = result.err_pos {
                    state.err = true;
                    return Err((rest_offset, orig_size - rest_offset));
                }
            } else {
                for &byte in &bytes[..size] {
                    if byte < 0x80 {
                        target[state.pos].write(byte);
                        state.pos += 1;
                    } else {
                        target[state.pos].write((byte >> 6) | 0xC0);
                        target[state.pos + 1].write((byte & 0x3F) | 0x80);
                        state.pos += 2;
                    }
                    state.characters += 1;
                }
            }
            state.left -= size as i64;
            Ok(res_term)
        }) {
            Some(Ok(rest)) => rest,
            Some(Err((offset, size))) => TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
                .extracted_sub_binary(ioterm, offset * 8, size * 8)
                .expect("a range within the source binary"),
            None => {
                state.err = true;
                ioterm
            }
        };
    }
    if Cons::list_val(ioterm).is_none() {
        state.err = true;
        return ioterm;
    }
    let mut default = [MaybeUninit::uninit(); 16];
    let mut stack = ErtsEStack::new(&mut default);
    stack.push(ioterm);
    'outer: while !stack.is_empty() && state.left != 0 {
        ioterm = stack.pop();
        if ioterm == Term::NIL {
            continue;
        }
        if let Some(mut cell) = Cons::list_val(ioterm) {
            'again: loop {
                let mut obj = cell.head();
                loop {
                    if is_small(obj) {
                        if state.num_leftovers != 0 {
                            // Rest from a previous binary and now an integer: not allowed.
                            state.err = true;
                            break 'outer;
                        }
                        // The run of integers keeps its cursor and counters in locals, as the C
                        // function does, so the byte stores cannot force a reload of the state.
                        let mut pos = state.pos;
                        let mut characters = state.characters;
                        let mut left = state.left;
                        loop {
                            let x = unsigned_val(obj);
                            let written = raw::put_utf8_codepoint(target, pos, x, latin1);
                            if written == 0 {
                                state.pos = pos;
                                state.characters = characters;
                                state.left = left;
                                state.err = true;
                                break 'outer;
                            }
                            pos += written;
                            characters += 1;
                            left -= 1;
                            ioterm = cell.tail();
                            let Some(next) = Cons::list_val(ioterm) else {
                                break;
                            };
                            if left == 0 {
                                break;
                            }
                            cell = next;
                            obj = cell.head();
                            if !is_small(obj) {
                                break;
                            }
                        }
                        state.pos = pos;
                        state.characters = characters;
                        state.left = left;
                    } else if obj == Term::NIL {
                        ioterm = cell.tail();
                        let Some(next) = Cons::list_val(ioterm) else {
                            break;
                        };
                        cell = next;
                        obj = cell.head();
                    } else if let Some(next) = Cons::list_val(obj) {
                        stack.push(cell.tail());
                        ioterm = obj;
                        cell = next;
                        continue 'again;
                    } else if is_bitstring(obj) {
                        let rest_term = do_build_utf8(p, obj, state, target, latin1);
                        if state.err {
                            ioterm = cons(p, rest_term, cell.tail());
                            break 'outer;
                        }
                        if rest_term != Term::NIL {
                            ioterm = cons(p, rest_term, cell.tail());
                            state.left = 0;
                            break;
                        }
                        ioterm = cell.tail();
                        if let Some(next) = Cons::list_val(ioterm) {
                            cell = next;
                            obj = cell.head();
                        }
                    } else {
                        state.err = true;
                        break 'outer;
                    }
                    if state.left == 0 || Cons::list_val(ioterm).is_none() {
                        break;
                    }
                }
                break;
            }
        }
        if state.left != 0 && Cons::list_val(ioterm).is_none() && ioterm != Term::NIL {
            // Improper list end.
            if is_bitstring(ioterm) {
                ioterm = do_build_utf8(p, ioterm, state, target, latin1);
                if state.err {
                    break;
                }
            } else {
                state.err = true;
                break;
            }
        }
    }
    finish_stack(p, &mut stack, ioterm)
}

/// The `done:` label of `do_build_utf8`: what is left of the stack becomes the tail of the
/// rest term.
fn finish_stack(
    p: &mut crate::CP<'_>,
    stack: &mut ErtsEStack<'_, Term, 16>,
    mut ioterm: Term,
) -> Term {
    if !stack.is_empty() {
        let mut hp = p.heap_mut().alloc_halloc(2 * stack.len());
        while !stack.is_empty() {
            ioterm = cons_at(hp, ioterm, stack.pop());
            hp = hp.wrapping_add(2);
        }
    }
    ioterm
}

/// `check_leftovers`: 0 when `leftover` is the start of a valid but incomplete character.
fn check_leftovers(source: &[u8]) -> i32 {
    let size = source.len();
    let first = source[0];
    if first & 0xE0 == 0xC0 {
        return 0;
    } else if first & 0xF0 == 0xE0 {
        if size < 2 || (size < 3 && source[1] & 0xC0 == 0x80) {
            return 0;
        }
    } else if first & 0xF8 == 0xF0
        && (size < 2
            || (size < 3 && source[1] & 0xC0 == 0x80)
            || (size < 4 && source[1] & 0xC0 == 0x80 && source[2] & 0xC0 == 0x80))
    {
        return 0;
    }
    -1
}

/// `build_utf8_return`.
// Port of erts/emulator/beam/erl_unicode.c (build_utf8_return), OTP-29.1.1.
fn build_utf8_return(
    p: &mut crate::CP<'_>,
    bin: Term,
    state: &BuildState,
    rest_term: Term,
    encoding: Term,
) -> u64 {
    let (pos, err, num_leftovers) = (state.pos, state.err, state.num_leftovers);
    let leftover = &state.leftover[..num_leftovers];
    let mut rest_term = rest_term;
    let result = if !err && rest_term == Term::NIL && num_leftovers == 0 {
        raw::mk_utf8_result_bin(bin, pos)
    } else if !err && rest_term != Term::NIL {
        // Trap.
        if num_leftovers > 0 {
            let leftover_bin = binary(p, leftover);
            rest_term = cons(p, leftover_bin, rest_term);
        }
        bump_all_reds(p);
        let pos_term =
            TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(pos as u64);
        let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
        erts_bif_prep_trap(
            p,
            reg,
            characters_to_utf8_trap_export(),
            &[bin, pos_term, rest_term, encoding],
        );
        return arinsal_term::THE_NON_VALUE;
    } else {
        let mut reason = Term::atom(atoms::ERROR);
        if err {
            if num_leftovers > 0 {
                let leftover_bin = binary(p, leftover);
                let hp = p.heap_mut().alloc_halloc(4);
                rest_term = cons_at(hp, rest_term, Term::NIL);
                rest_term = cons_at(hp.wrapping_add(2), leftover_bin, rest_term);
            }
        } else {
            rest_term = binary(p, leftover);
            if check_leftovers(leftover) == 0 {
                reason = Term::atom(atoms::INCOMPLETE);
            }
        }
        let hp = p.heap_mut().alloc_halloc(4);
        let bin = raw::mk_utf8_result_bin(bin, pos);
        arinsal_term::tuple3_at(hp, reason, bin, rest_term)
    };
    crate::native_hooks::raw(result)
}

/// `erts_new_binary_from_data`.
fn binary(p: &mut crate::CP<'_>, bytes: &[u8]) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).new_binary_from_data(bytes)
}

/// `unicode:characters_to_binary/2`.
// Port of erts/emulator/beam/erl_unicode.c (unicode_characters_to_binary_2), OTP-29.1.1.
pub(crate) extern "C" fn unicode_characters_to_binary_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg1, arg2] = crate::bif_table::bif_args::<2>(reg);
    let latin1 = if arg2 == Term::atom(atoms::LATIN1) {
        true
    } else if arg2 == Term::atom(atoms::UNICODE) || arg2 == Term::atom(atoms::UTF8) {
        false
    } else {
        let reg = crate::beam_common::erts_proc_sched_x_reg_array(p.process());
        erts_bif_prep_trap(p, reg, characters_to_binary_int_export(), &[arg1, arg2]);
        return crate::native_hooks::from_raw(arinsal_term::THE_NON_VALUE);
    };
    let subject = match Cons::list_val(arg1) {
        Some(cell) if is_bitstring(cell.head()) && cell.tail() == Term::NIL => cell.head(),
        _ => arg1,
    };
    let (need, cost_of_utf8_need) = utf8_need(subject, latin1);
    if need < 0 {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    if is_bitstring(subject)
        && aligned_binary_size(subject) == need
        && (latin1
            || with_aligned_bytes(subject, |bytes| analyze_utf8(bytes, None).0 == ERTS_UTF8_OK)
                == Some(true))
    {
        cost_to_proc(p, simple_loops_to_common(cost_of_utf8_need));
        return crate::native_hooks::from_raw(crate::native_hooks::raw(subject));
    }
    let need = need as usize;
    let (bin, address) =
        TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).bitstring_with_address(need * 8);
    cost_to_proc(p, simple_loops_to_common(cost_of_utf8_need));
    let mut left = allowed_iterations(p.process()) - simple_loops_to_common(cost_of_utf8_need);
    // Give the first slice enough iterations to fill a heap binary.
    if left <= ERL_ONHEAP_BINARY_LIMIT {
        left = ERL_ONHEAP_BINARY_LIMIT;
    }
    let mut state = BuildState::new(0, 0, left);
    let rest_term = raw::build_utf8(p, subject, address, need, &mut state, latin1);
    cost_to_proc(p, left - state.left);
    crate::native_hooks::from_raw(build_utf8_return(p, bin, &state, rest_term, arg2))
}

/// `characters_to_utf8_trap/4`.
// Port of erts/emulator/beam/erl_unicode.c (characters_to_utf8_trap), OTP-29.1.1.
pub(crate) extern "C" fn characters_to_utf8_trap(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [bin, pos_term, rest, encoding] = crate::bif_table::bif_args::<4>(reg);
    let pos = crate::natives::erl_bif_binary::term_to_uint(pos_term).expect("trap byte offset");
    let latin1 = encoding == Term::atom(atoms::LATIN1);
    let (address, need) = raw::trap_binary_payload(bin);
    let left = allowed_iterations(p.process());
    let mut state = BuildState::new(pos, 0, left);
    let rest_term = raw::build_utf8(p, rest, address, need, &mut state, latin1);
    cost_to_proc(p, left - state.left);
    crate::native_hooks::from_raw(build_utf8_return(p, bin, &state, rest_term, encoding))
}

// ---- unicode:characters_to_list/2 ---------------------------------------------------------

const ERTS_UTF8_OK: i32 = 0;
const ERTS_UTF8_INCOMPLETE: i32 = 1;
const ERTS_UTF8_ERROR: i32 = 2;
const ERTS_UTF8_ANALYZE_MORE: i32 = 3;

/// `sizeof(RestartContext)` on a 64-bit build: the magic binary's `orig_size`.
const ERTS_RESTART_CONTEXT_SIZE: usize = 40;

/// `RestartContext`: the UTF-8 buffer built so far and what remains to turn into a list.
// Port of erts/emulator/beam/erl_unicode.c (RestartContext), OTP-29.1.1.
struct RestartContext {
    bytes: Vec<u8>,
    num_processed_bytes: usize,
    num_bytes_to_process: usize,
    num_resulting_chars: usize,
    state: i32,
}

type RestartHolder = crate::bif_traps::TrapContext<RestartContext>;

// `cleanup_restart_context_bin`: dropping the context frees its buffer.
arinsal_term::magic_payload!(RestartHolder => cleanup_restart_context_bin);

/// `make_magic_bin_for_restart`: a magic reference holding `rc`.
fn make_magic_bin_for_restart(p: &mut crate::CP<'_>, rc: RestartContext) -> Term {
    let bin = arinsal_term::MagicBin::with_erts_payload_size_and_refn(
        RestartHolder::new(rc),
        ERTS_RESTART_CONTEXT_SIZE,
        crate::unique::next_ref_words(),
    );
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).magic_ref(bin)
}

/// `analyze_utf8` without the Latin-1 and maximum-character options: the state, the end of the
/// accepted prefix and the characters in it. `left` counts down one per character.
// Port of erts/emulator/beam/erl_unicode.c (analyze_utf8, erts_analyze_utf8), OTP-29.1.1.
fn analyze_utf8(source: &[u8], mut left: Option<&mut i64>) -> (i32, usize, usize) {
    let mut res = ERTS_UTF8_OK;
    let mut at = 0usize;
    let mut size = source.len();
    let mut nchars = 0usize;
    let mut err_pos = 0usize;
    while size > 0 {
        let byte = source[at];
        if byte & 0x80 == 0 {
            at += 1;
            size -= 1;
        } else if byte & 0xE0 == 0xC0 {
            if size < 2 {
                res = ERTS_UTF8_INCOMPLETE;
                break;
            }
            if source[at + 1] & 0xC0 != 0x80 || byte < 0xC2 {
                res = ERTS_UTF8_ERROR;
                break;
            }
            at += 2;
            size -= 2;
        } else if byte & 0xF0 == 0xE0 {
            if size < 3 {
                res = ERTS_UTF8_INCOMPLETE;
                break;
            }
            if source[at + 1] & 0xC0 != 0x80
                || source[at + 2] & 0xC0 != 0x80
                || (byte == 0xE0 && source[at + 1] < 0xA0)
                || (byte & 0xF == 0xD && source[at + 1] & 0x20 != 0)
            {
                res = ERTS_UTF8_ERROR;
                break;
            }
            at += 3;
            size -= 3;
        } else if byte & 0xF8 == 0xF0 {
            if size < 4 {
                res = ERTS_UTF8_INCOMPLETE;
                break;
            }
            if source[at + 1] & 0xC0 != 0x80
                || source[at + 2] & 0xC0 != 0x80
                || source[at + 3] & 0xC0 != 0x80
                || (byte == 0xF0 && source[at + 1] < 0x90)
                || byte & 0x7 > 0x4
                || (byte & 0x7 == 0x4 && source[at + 1] & 0x3F > 0xF)
            {
                res = ERTS_UTF8_ERROR;
                break;
            }
            at += 4;
            size -= 4;
        } else {
            res = ERTS_UTF8_ERROR;
            break;
        }
        nchars += 1;
        err_pos = at;
        if let Some(left) = left.as_deref_mut() {
            *left -= 1;
            if *left <= 0 && size > 0 {
                res = ERTS_UTF8_ANALYZE_MORE;
                break;
            }
        }
    }
    (res, err_pos, nchars)
}

/// `do_utf8_to_list` / `erts_make_list_from_utf8_buf`: the last `num` (at most `left`)
/// characters of the valid UTF-8 `bytes`, prepended to `tail`; returns the list, the
/// characters built and the bytes eaten from the end.
// Port of erts/emulator/beam/erl_unicode.c (do_utf8_to_list, erts_make_list_from_utf8_buf),
// OTP-29.1.1.
fn do_utf8_to_list(
    p: &mut crate::CP<'_>,
    num: usize,
    bytes: &[u8],
    left: usize,
    tail: Term,
) -> (Term, usize, usize) {
    let mut num = num;
    if left < num {
        num = if left > 0 { left } else { 1 };
    }
    let mut points: smallvec::SmallVec<[Term; 64]> = smallvec::SmallVec::new();
    let mut remaining = num;
    let mut source = bytes.len();
    while source > 0 {
        source -= 1;
        let b = bytes[source];
        let unipoint = if b & 0x80 == 0 {
            u32::from(b)
        } else if b & 0xE0 == 0xC0 {
            (u32::from(b & 0x1F) << 6) | u32::from(bytes[source + 1] & 0x3F)
        } else if b & 0xF0 == 0xE0 {
            (u32::from(b & 0xF) << 12)
                | (u32::from(bytes[source + 1] & 0x3F) << 6)
                | u32::from(bytes[source + 2] & 0x3F)
        } else if b & 0xF8 == 0xF0 {
            (u32::from(b & 0x7) << 18)
                | (u32::from(bytes[source + 1] & 0x3F) << 12)
                | (u32::from(bytes[source + 2] & 0x3F) << 6)
                | u32::from(bytes[source + 3] & 0x3F)
        } else {
            // Ignore 2#10XXXXXX.
            continue;
        };
        points.push(Term::small(i64::from(unipoint)).expect("a code point is small"));
        remaining -= 1;
        if remaining == 0 {
            break;
        }
    }
    points.reverse();
    let eaten = bytes.len() - source;
    let list = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
        .list_from_slice_with_tail(&points, tail);
    (list, num, eaten)
}

/// `{Tag, Converted, Rest}` as `finalize_list_to_list` and `do_bif_utf8_to_list` return it.
fn tuple3(p: &mut crate::CP<'_>, tag: arinsal_term::Atom, converted: Term, rest: Term) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).tuple3(Term::atom(tag), converted, rest)
}

/// `erts_make_integer`.
fn make_integer(p: &mut crate::CP<'_>, value: usize) -> Term {
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).int_from_u64(value as u64)
}

/// `finalize_list_to_list`: the last step of `characters_to_list`, building the list from the
/// UTF-8 buffer, trapping to `characters_to_list_trap_2` when the reductions run out.
// Port of erts/emulator/beam/erl_unicode.c (finalize_list_to_list), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn finalize_list_to_list(
    _c_p: *mut ProcessHeader,
    _i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    bytes: Vec<u8>,
    rest: Term,
    num_processed_bytes: usize,
    num_bytes_to_process: usize,
    num_resulting_chars: usize,
    state: i32,
    left: i64,
    tail: Term,
) -> u64 {
    let converted = if num_bytes_to_process == 0 {
        tail
    } else {
        let (converted, num_built, num_eaten) = do_utf8_to_list(
            p,
            num_resulting_chars,
            &bytes[..num_bytes_to_process],
            left as u64 as usize,
            tail,
        );
        cost_to_proc(p, num_built as i64);
        if num_built != num_resulting_chars {
            // Work left to do.
            let rc = RestartContext {
                bytes,
                num_processed_bytes: num_processed_bytes + num_eaten,
                num_bytes_to_process: num_bytes_to_process - num_eaten,
                num_resulting_chars: num_resulting_chars - num_built,
                state,
            };
            bump_all_reds(p);
            let mref = make_magic_bin_for_restart(p, rc);
            return bif_trap_export(
                p,
                characters_to_list_trap_2_export(),
                &[mref, rest, converted],
            );
        }
        converted
    };
    // No more trapping: the temporary array is released (`free_restart`).
    drop(bytes);
    let ret = if state == ERTS_UTF8_INCOMPLETE {
        tuple3(p, atoms::INCOMPLETE, converted, rest)
    } else if state == ERTS_UTF8_ERROR {
        tuple3(p, atoms::ERROR, converted, rest)
    } else {
        converted
    };
    crate::native_hooks::raw(ret)
}

/// `build_list_return`.
// Port of erts/emulator/beam/erl_unicode.c (build_list_return), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn build_list_return(
    c_p: *mut ProcessHeader,
    i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    bytes: Vec<u8>,
    state: &BuildState,
    rest_term: Term,
    latin1: Term,
    left: i64,
) -> u64 {
    let left = if left <= 0 { 1 } else { left };
    let (pos, characters, err, num_leftovers) =
        (state.pos, state.characters, state.err, state.num_leftovers);
    let leftover = &state.leftover[..num_leftovers];
    let mut rest_term = rest_term;
    if err {
        if num_leftovers > 0 {
            let leftover_bin = binary(p, leftover);
            rest_term = cons(p, rest_term, Term::NIL);
            rest_term = cons(p, leftover_bin, rest_term);
        }
        return finalize_list_to_list(
            c_p,
            i,
            p,
            bytes,
            rest_term,
            0,
            pos,
            characters,
            ERTS_UTF8_ERROR,
            left,
            Term::NIL,
        );
    }
    if rest_term == Term::NIL && num_leftovers != 0 {
        let leftover_bin = binary(p, leftover);
        let state = if check_leftovers(leftover) != 0 {
            ERTS_UTF8_ERROR
        } else {
            ERTS_UTF8_INCOMPLETE
        };
        return finalize_list_to_list(
            c_p,
            i,
            p,
            bytes,
            leftover_bin,
            0,
            pos,
            characters,
            state,
            left,
            Term::NIL,
        );
    }
    if rest_term != Term::NIL {
        // Trap.
        if num_leftovers > 0 {
            let rest_bin = binary(p, leftover);
            rest_term = cons(p, rest_bin, rest_term);
        }
        bump_all_reds(p);
        let rc = RestartContext {
            bytes,
            num_processed_bytes: 0,
            num_bytes_to_process: pos,
            num_resulting_chars: characters,
            state: ERTS_UTF8_OK,
        };
        let mref = make_magic_bin_for_restart(p, rc);
        return bif_trap_export(
            p,
            characters_to_list_trap_1_export(),
            &[mref, rest_term, latin1],
        );
    }
    finalize_list_to_list(
        c_p,
        i,
        p,
        bytes,
        Term::NIL,
        0,
        pos,
        characters,
        ERTS_UTF8_OK,
        left,
        Term::NIL,
    )
}

/// `unicode:characters_to_list/2`.
// Port of erts/emulator/beam/erl_unicode.c (unicode_characters_to_list_2), OTP-29.1.1.
pub(crate) extern "C" fn unicode_characters_to_list_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [arg1, arg2] = crate::bif_table::bif_args::<2>(reg);
    let latin1 = if arg2 == Term::atom(atoms::LATIN1) {
        true
    } else if arg2 == Term::atom(atoms::UNICODE) || arg2 == Term::atom(atoms::UTF8) {
        false
    } else {
        return crate::native_hooks::from_raw(bif_trap_export(
            p,
            characters_to_list_int_export(),
            &[arg1, arg2],
        ));
    };
    if is_bitstring(arg1) && !latin1 {
        // Optimized behaviour for this case: `utf8_to_list`.
        if aligned_binary_size(arg1) < 0 {
            return crate::native_hooks::from_raw(bif_badarg(c_p));
        }
        return crate::native_hooks::from_raw(do_bif_utf8_to_list(
            c_p,
            i,
            p,
            arg1,
            0,
            0,
            0,
            ERTS_UTF8_ANALYZE_MORE,
            Term::NIL,
        ));
    }
    let (need, cost_of_utf8_need) = utf8_need(arg1, latin1);
    if need < 0 {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    }
    let mut bytes = vec![0u8; need as usize];
    cost_to_proc(p, simple_loops_to_common(cost_of_utf8_need));
    let mut left = allowed_iterations(p.process()) - simple_loops_to_common(cost_of_utf8_need);
    if left <= 0 {
        // Simplified: let everything be set up by setting left to 1.
        left = 1;
    }
    let sleft = left;
    let mut state = BuildState::new(0, 0, left);
    let rest_term = raw::build_utf8(
        p,
        arg1,
        bytes.as_mut_ptr() as usize,
        bytes.len(),
        &mut state,
        latin1,
    );
    cost_to_proc(p, sleft - state.left);
    crate::native_hooks::from_raw(build_list_return(
        c_p, i, p, bytes, &state, rest_term, arg2, state.left,
    ))
}

/// `do_bif_utf8_to_list`: a plain UTF-8 binary is analyzed from its start while the result is
/// built from the end of the accepted part, trapping in either phase.
// Port of erts/emulator/beam/erl_unicode.c (do_bif_utf8_to_list), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn do_bif_utf8_to_list(
    _c_p: *mut ProcessHeader,
    _i: ErtsCodePtr,
    p: &mut crate::CP<'_>,
    orig_bin: Term,
    num_processed_bytes: usize,
    mut num_bytes_to_process: usize,
    mut num_resulting_chars: usize,
    mut state: i32,
    tail: Term,
) -> u64 {
    let Some(bytes) = aligned_bytes(orig_bin) else {
        let ret = tuple3(p, atoms::ERROR, Term::NIL, orig_bin);
        return crate::native_hooks::raw(ret);
    };
    let size = bytes.len();
    let mut left = allowed_iterations(p.process());
    if state == ERTS_UTF8_ANALYZE_MORE {
        let (analyzed, end, numchar) =
            analyze_utf8(&bytes[num_bytes_to_process..], Some(&mut left));
        state = analyzed;
        cost_to_proc(p, numchar as i64);
        num_resulting_chars += numchar;
        num_bytes_to_process += end;
        if state == ERTS_UTF8_ANALYZE_MORE {
            let epos = make_integer(p, num_bytes_to_process);
            let enumchar = make_integer(p, num_resulting_chars);
            bump_all_reds(p);
            return bif_trap_export(
                p,
                characters_to_list_trap_3_export(),
                &[orig_bin, epos, enumchar],
            );
        }
    }
    // Everything is analyzed: build.
    let converted = if num_bytes_to_process == 0 {
        tail
    } else {
        let (list, num_built, num_eaten) = do_utf8_to_list(
            p,
            num_resulting_chars,
            &bytes[..num_bytes_to_process],
            left as u64 as usize,
            tail,
        );
        cost_to_proc(p, num_built as i64);
        if num_built != num_resulting_chars {
            let new_chars = make_integer(p, num_resulting_chars - num_built);
            let new_bytes = make_integer(p, num_bytes_to_process - num_eaten);
            let new_processed = make_integer(p, num_processed_bytes + num_eaten);
            let state_term = Term::small(i64::from(state)).expect("a small state");
            let trap_tuple = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut())).tuple(&[
                orig_bin,
                new_processed,
                new_bytes,
                new_chars,
                state_term,
                list,
            ]);
            bump_all_reds(p);
            return bif_trap_export(p, characters_to_list_trap_4_export(), &[trap_tuple]);
        }
        list
    };
    // No more trapping: build the rest binary if there is one.
    let b_sz = size - (num_bytes_to_process + num_processed_bytes);
    let mut rest = Term::NIL;
    if b_sz != 0 {
        let offset = num_bytes_to_process + num_processed_bytes;
        rest = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
            .sub_binary(orig_bin, offset * 8, b_sz * 8)
            .expect("HAlloc");
    }
    let error = |p: &mut crate::CP<'_>, converted: Term, rest: Term| {
        let ret = tuple3(p, atoms::ERROR, converted, rest);
        crate::native_hooks::raw(ret)
    };
    if state == ERTS_UTF8_INCOMPLETE {
        let from = num_bytes_to_process + num_processed_bytes;
        if check_leftovers(&bytes[from..from + b_sz]) != 0 {
            return error(p, converted, rest);
        }
        let ret = tuple3(p, atoms::INCOMPLETE, converted, rest);
        return crate::native_hooks::raw(ret);
    }
    if state == ERTS_UTF8_ERROR {
        return error(p, converted, rest);
    }
    crate::native_hooks::raw(converted)
}

/// `characters_to_list_trap_1/3`.
// Port of erts/emulator/beam/erl_unicode.c (characters_to_list_trap_1), OTP-29.1.1.
pub(crate) extern "C" fn characters_to_list_trap_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [mref, rest, encoding] = crate::bif_table::bif_args::<3>(reg);
    let latin1 = encoding == Term::atom(atoms::LATIN1);
    let taken = mref.with_magic_payload_mut::<RestartHolder, _>(|holder| {
        let rc = &mut holder.0;
        Some((
            std::mem::take(&mut rc.bytes),
            rc.num_bytes_to_process,
            rc.num_resulting_chars,
        ))
    });
    let Some(Some((mut bytes, pos, characters))) = taken else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let sleft = allowed_iterations(p.process());
    let mut state = BuildState::new(pos, characters, sleft);
    let rest_term = raw::build_utf8(
        p,
        rest,
        bytes.as_mut_ptr() as usize,
        bytes.len(),
        &mut state,
        latin1,
    );
    cost_to_proc(p, sleft - state.left);
    crate::native_hooks::from_raw(build_list_return(
        c_p, i, p, bytes, &state, rest_term, encoding, state.left,
    ))
}

/// `characters_to_list_trap_2/3`.
// Port of erts/emulator/beam/erl_unicode.c (characters_to_list_trap_2), OTP-29.1.1.
pub(crate) extern "C" fn characters_to_list_trap_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [mref, rest, tail] = crate::bif_table::bif_args::<3>(reg);
    let taken = mref.with_magic_payload_mut::<RestartHolder, _>(|holder| {
        let rc = &mut holder.0;
        Some((
            std::mem::take(&mut rc.bytes),
            rc.num_processed_bytes,
            rc.num_bytes_to_process,
            rc.num_resulting_chars,
            rc.state,
        ))
    });
    let Some(Some((bytes, processed, to_process, chars, state))) = taken else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let left = allowed_iterations(p.process());
    crate::native_hooks::from_raw(finalize_list_to_list(
        c_p, i, p, bytes, rest, processed, to_process, chars, state, left, tail,
    ))
}

/// `characters_to_list_trap_3/3`: analyzing is still to be done.
// Port of erts/emulator/beam/erl_unicode.c (characters_to_list_trap_3), OTP-29.1.1.
pub(crate) extern "C" fn characters_to_list_trap_3(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [bin, analyzed, chars] = crate::bif_table::bif_args::<3>(reg);
    let (Some(analyzed), Some(chars)) = (
        analyzed.as_small().and_then(|n| usize::try_from(n).ok()),
        chars.as_small().and_then(|n| usize::try_from(n).ok()),
    ) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(do_bif_utf8_to_list(
        c_p,
        i,
        p,
        bin,
        0,
        analyzed,
        chars,
        ERTS_UTF8_ANALYZE_MORE,
        Term::NIL,
    ))
}

/// `characters_to_list_trap_4/1`: analyzing is done and the building trapped.
// Port of erts/emulator/beam/erl_unicode.c (characters_to_list_trap_4), OTP-29.1.1.
pub(crate) extern "C" fn characters_to_list_trap_4(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [state_tuple] = crate::bif_table::bif_args::<1>(reg);
    let element = |index: usize| arinsal_term::erl_term::tuple_element(state_tuple, index);
    let (
        Some(orig_bin),
        Some(processed),
        Some(to_process),
        Some(chars),
        Some(last_state),
        Some(tail),
    ) = (
        element(0),
        element(1).and_then(|t| t.as_small()),
        element(2).and_then(|t| t.as_small()),
        element(3).and_then(|t| t.as_small()),
        element(4).and_then(|t| t.as_small()),
        element(5),
    )
    else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(do_bif_utf8_to_list(
        c_p,
        i,
        p,
        orig_bin,
        processed as usize,
        to_process as usize,
        chars as usize,
        last_state as i32,
        tail,
    ))
}

// ---- filename conversion --------------------------------------------------------------------

fn valid_cp(cp: u32) -> bool {
    cp <= 0x10ffff && !(0xd800..=0xdfff).contains(&cp)
}

/// `erts_native_filename_need` and the copy of `erts_convert_filename_to_native`: the bytes of a
/// name given as a (deep) list of code points; `None` when it is not a valid name.
// Port of erts/emulator/beam/erl_unicode.c (erts_native_filename_need), OTP-29.1.1.
fn filename_list_bytes(root: Term, encoding: i32) -> Option<Vec<u8>> {
    if root != Term::NIL && Cons::try_from(root).is_err() {
        return None;
    }
    let mut result = Vec::new();
    let mut stack = Vec::new();
    let mut current = root;
    loop {
        if current == Term::NIL {
            match stack.pop() {
                Some(next) => current = next,
                None => break,
            }
            continue;
        }
        let cell = Cons::try_from(current).ok()?;
        let (head, tail) = cell.pair();
        if head == Term::NIL {
            current = tail;
        } else if Cons::try_from(head).is_ok() {
            stack.push(tail);
            current = head;
        } else {
            let cp = head.as_small().and_then(|n| u32::try_from(n).ok())?;
            if cp == 0 || !valid_cp(cp) {
                return None;
            }
            match encoding {
                ERL_FILENAME_LATIN1 => result.push(u8::try_from(cp).ok()?),
                ERL_FILENAME_UTF8 | ERL_FILENAME_UTF8_MAC => {
                    let mut buffer = [0; 4];
                    result.extend_from_slice(
                        char::from_u32(cp)
                            .expect("a valid code point")
                            .encode_utf8(&mut buffer)
                            .as_bytes(),
                    );
                }
                _ => return None,
            }
            current = tail;
        }
    }
    Some(result)
}

/// `erts_native_filename_need` and `erts_native_filename_put` in the runtime's native file name
/// encoding: the bytes of a (deep) list of code points; `None` where erts' need is -1 (a binary,
/// a 0, or a code point the encoding cannot hold, such as one above 255 in latin1).
// Port of erts/emulator/beam/erl_unicode.c:2222,2400 (erts_native_filename_need,
// erts_native_filename_put), OTP-29.1.1.
pub(crate) fn native_filename_bytes(name: Term) -> Option<Vec<u8>> {
    filename_list_bytes(name, erts_get_native_filename_encoding())
}

/// `erts_native_filename_need` and `erts_native_filename_put` of an atom: its name in the native
/// encoding; `None` under latin1 for a name beyond latin1 (`latin1_chars` of -1), and for a name
/// holding a 0.
// Port of erts/emulator/beam/erl_unicode.c:2222,2400 (erts_native_filename_need,
// erts_native_filename_put: is_atom), OTP-29.1.1.
pub(crate) fn native_atom_bytes(atom: arinsal_term::Atom) -> Option<Vec<u8>> {
    let text = arinsal_term::global_atoms().text(atom)?;
    if text.contains('\0') {
        return None;
    }
    match erts_get_native_filename_encoding() {
        ERL_FILENAME_LATIN1 => text
            .chars()
            .map(|c| u8::try_from(u32::from(c)).ok())
            .collect(),
        ERL_FILENAME_UTF8 | ERL_FILENAME_UTF8_MAC => Some(text.as_bytes().to_vec()),
        _ => None,
    }
}

/// `erts_convert_native_to_filename`: native bytes as a list of code points, decoded by the
/// runtime's native file name encoding; bytes that are not UTF-8 under a UTF-8 encoding come back
/// one code point per byte, as under latin1.
// Port of erts/emulator/beam/erl_unicode.c:2164 (erts_convert_native_to_filename), OTP-29.1.1.
pub(crate) fn convert_native_to_filename(p: &mut crate::CP<'_>, bytes: &[u8]) -> Term {
    let points: Vec<u32> = match (
        erts_get_native_filename_encoding(),
        std::str::from_utf8(bytes),
    ) {
        (ERL_FILENAME_UTF8_MAC, Ok(text)) => {
            super::erl_unicode_normalize::do_utf8_to_list_normalize(text.as_bytes())
        }
        (ERL_FILENAME_UTF8, Ok(text)) => text.chars().map(|c| c as u32).collect(),
        _ => bytes.iter().map(|&b| u32::from(b)).collect(),
    };
    codepoint_list(p, &points)
}

/// A list of the code points, in order, from one reservation.
fn codepoint_list(p: &mut crate::CP<'_>, points: &[u32]) -> Term {
    let terms: smallvec::SmallVec<[Term; 64]> = points
        .iter()
        .map(|&cp| Term::small(i64::from(cp)).expect("a code point is small"))
        .collect();
    TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
        .list_from_slice_with_tail(&terms, Term::NIL)
}

/// `prim_file:internal_name2native/1`.
// Port of erts/emulator/beam/erl_unicode.c (prim_file_internal_name2native_1), OTP-29.1.1.
pub(crate) extern "C" fn prim_file_internal_name2native_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [name] = crate::bif_table::bif_args::<1>(reg);
    let data = if is_bitstring(name) {
        match aligned_bytes(name) {
            Some(bytes) if !bytes.contains(&0) => bytes.into_owned(),
            _ => return crate::native_hooks::from_raw(bif_badarg(c_p)),
        }
    } else {
        match filename_list_bytes(name, erts_get_native_filename_encoding()) {
            Some(bytes) => bytes,
            None => return crate::native_hooks::from_raw(bif_badarg(c_p)),
        }
    };
    let mut data = data;
    data.push(0);
    let result = binary(p, &data);
    crate::native_hooks::from_raw(crate::native_hooks::raw(result))
}

/// `prim_file:internal_native2name/1`.
// Port of erts/emulator/beam/erl_unicode.c (prim_file_internal_native2name_1), OTP-29.1.1.
pub(crate) extern "C" fn prim_file_internal_native2name_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [name] = crate::bif_table::bif_args::<1>(reg);
    let Some(data) = aligned_bytes(name) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    if data.is_empty() {
        return crate::native_hooks::from_raw(crate::native_hooks::raw(Term::NIL));
    }
    let encoding = erts_get_native_filename_encoding();
    match encoding {
        ERL_FILENAME_LATIN1 => {
            let points: Vec<u32> = data.iter().map(|&b| u32::from(b)).collect();
            let list = codepoint_list(p, &points);
            return crate::native_hooks::from_raw(crate::native_hooks::raw(list));
        }
        ERL_FILENAME_UTF8 | ERL_FILENAME_UTF8_MAC => {}
        _ => return crate::native_hooks::from_raw(crate::native_hooks::raw(name)),
    }
    let Ok(text) = std::str::from_utf8(&data) else {
        let warn_type = match erts_get_filename_warning_type() {
            ERL_FILENAME_WARNING_IGNORE => atoms::IGNORE,
            ERL_FILENAME_WARNING_ERROR => atoms::ERROR,
            _ => atoms::WARNING,
        };
        let result = TermBuilder::new(&mut ProcessHeapHandle(p.heap_mut()))
            .tuple2(Term::atom(atoms::ERROR), Term::atom(warn_type));
        return crate::native_hooks::from_raw(crate::native_hooks::raw(result));
    };
    let points: Vec<u32> = if encoding == ERL_FILENAME_UTF8_MAC {
        super::erl_unicode_normalize::do_utf8_to_list_normalize(text.as_bytes())
    } else {
        text.chars().map(|c| c as u32).collect()
    };
    let list = codepoint_list(p, &points);
    crate::native_hooks::from_raw(crate::native_hooks::raw(list))
}

/// `prim_file:internal_normalize_utf8/1`.
// Port of erts/emulator/beam/erl_unicode.c (prim_file_internal_normalize_utf8_1), OTP-29.1.1.
pub(crate) extern "C" fn prim_file_internal_normalize_utf8_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [name] = crate::bif_table::bif_args::<1>(reg);
    let Some(data) = aligned_bytes(name) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let Ok(text) = std::str::from_utf8(&data) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let normalized = super::erl_unicode_normalize::do_utf8_to_list_normalize(text.as_bytes());
    let list = codepoint_list(p, &normalized);
    crate::native_hooks::from_raw(crate::native_hooks::raw(list))
}

/// `prim_file:is_translatable/1`.
// Port of erts/emulator/beam/erl_unicode.c (prim_file_is_translatable_1), OTP-29.1.1.
pub(crate) extern "C" fn prim_file_is_translatable_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [name] = crate::bif_table::bif_args::<1>(reg);
    let Some(data) = aligned_bytes(name) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    let translatable = data.is_empty()
        || match erts_get_native_filename_encoding() {
            // If the encoding is latin1, the pathname is always translatable.
            ERL_FILENAME_LATIN1 => true,
            ERL_FILENAME_UTF8 | ERL_FILENAME_UTF8_MAC => std::str::from_utf8(&data).is_ok(),
            _ => false,
        };
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(if translatable {
        atoms::TRUE
    } else {
        atoms::FALSE
    })))
}

/// `file:native_name_encoding/0`.
// Port of erts/emulator/beam/erl_unicode.c (file_native_name_encoding_0), OTP-29.1.1.
pub(crate) extern "C" fn file_native_name_encoding_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(
        match erts_get_native_filename_encoding() {
            ERL_FILENAME_LATIN1 => atoms::LATIN1,
            ERL_FILENAME_UTF8 | ERL_FILENAME_UTF8_MAC => atoms::UTF8,
            _ => atoms::UNDEFINED,
        },
    )))
}

/// `io:printable_range/0`: the `+pc` range.
// Port of erts/emulator/beam/erl_unicode.c (io_printable_range_0), OTP-29.1.1.
pub(crate) extern "C" fn io_printable_range_0(
    _c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(
        if erts_get_printable_characters() == ERL_PRINTABLE_CHARACTERS_UNICODE {
            atoms::UNICODE
        } else {
            atoms::LATIN1
        },
    )))
}
