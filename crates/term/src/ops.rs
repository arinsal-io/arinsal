//! Arithmetic of small integers, sizes of terms, and a search in one.
// Port of erts/emulator/beam/utils.c and copy.c, OTP-29.1.1.
use crate::raw::estack::{ErtsEStack, read_size_word};
use crate::raw::heap_children;
use crate::stack::EStack;
use crate::{Header, Term, exact_eq};
use std::mem::MaybeUninit;

/// Add two small integers, preserving their tag and detecting 60-bit overflow.
#[inline]
pub fn small_add(a: Term, b: Term) -> Option<Term> {
    let (a, b) = (a.bits(), b.bits());
    if a & 15 != 15 || b & 15 != 15 {
        return None;
    }
    let sum = a.wrapping_add(b).wrapping_sub(15);
    if ((a ^ sum) & (b ^ sum) & (1 << 63)) != 0 {
        None
    } else {
        Some(Term(sum))
    }
}
/// Subtract two small integers with overflow detection.
#[inline]
pub fn small_sub(a: Term, b: Term) -> Option<Term> {
    let (a, b) = (a.bits(), b.bits());
    if a & 15 != 15 || b & 15 != 15 {
        return None;
    }
    let difference = a.wrapping_sub(b).wrapping_add(15);
    if ((a ^ b) & (a ^ difference) & (1 << 63)) != 0 {
        None
    } else {
        Some(Term(difference))
    }
}
/// Multiply two small integers with overflow detection.
#[inline]
pub fn small_mul(a: Term, b: Term) -> Option<Term> {
    a.as_small()?
        .checked_mul(b.as_small()?)
        .and_then(Term::small)
}

/// Whether `needle` occurs anywhere in the heap terms reachable from `root`.
///
/// Port of `prio_queue_check_recv_marks` in erts/emulator/beam/erl_proc_sig_queue.c:9139-9297,
/// OTP-29.1.1. The explicit work stack follows list cells, tuple fields, function environments,
/// and map nodes without encoding or copying the message.
pub fn term_contains(root: Term, needle: Term) -> bool {
    let mut work = EStack::<16>::new();
    work.push(root);
    while let Some(term) = work.pop() {
        // `prio_queue_check_recv_marks` only compares reference terms against receive marks.
        if term.classify() == crate::TermKind::Ref && exact_eq(term, needle) {
            return true;
        }
        work.extend(heap_children(&term).iter().copied().map(Term));
    }
    false
}
/// Number of words needed for a deep copy, counting shared objects each time.
/// Port of `erts/emulator/beam/copy.c:88` (`size_object_x`), OTP-29.1.1.
pub fn size_object(root: Term) -> usize {
    size_object_x(root, None)
}

/// Words a literal-aware copy needs: literals outside the purge area are not copied.
/// Port of erts/emulator/beam/copy.c:88 (size_object_x with a litopt), OTP-29.1.1.
pub fn size_object_litopt(root: Term, literals: &crate::LiteralAreas) -> usize {
    size_object_x(root, Some(literals))
}

/// Flat size of `obj`. Sharing is not collapsed. Literals outside the purge area
/// contribute nothing when `litopt` is set.
/// Port of erts/emulator/beam/copy.c:88 (`size_object_x`), OTP-29.1.1.
pub(crate) fn size_object_x(mut obj: Term, litopt: Option<&crate::LiteralAreas>) -> usize {
    let mut sum = 0usize;
    let (literal_start, literal_end) = litopt.map_or((0, 0), |_| crate::literal::literal_area());
    let literal_size = literal_end - literal_start;
    // DECLARE_ESTACK uses DEF_ESTACK_SIZE (global.h:322).
    let mut default = [MaybeUninit::uninit(); 16];
    let mut stack = ErtsEStack::new(&mut default);

    'walk: loop {
        'pop_next: {
            if obj.0 & 1 == 0 {
                if obj.0 & 2 == 0 {
                    size_object_bad_tag(obj);
                }
                let mut ptr = (obj.0 & !7) as *const u64;
                if litopt.is_some_and(|areas| {
                    let address = ptr as usize;
                    address.wrapping_sub(literal_start) < literal_size
                        && !areas.in_purge_area(address)
                }) {
                    break 'pop_next;
                }
                let hdr = read_size_word(ptr);
                debug_assert_eq!(hdr & 3, 0);
                match hdr & 63 {
                    crate::ARITY | crate::RECORD => {
                        let mut arity = (hdr >> 6) as usize;
                        debug_assert!(arity > 0 || hdr & 63 != crate::RECORD);
                        // Empty tuple is the global literal and adds no words (copy.c:130).
                        if arity == 0 {
                            debug_assert!(litopt.is_none() && obj == crate::global_empty_tuple());
                            break 'pop_next;
                        }
                        sum += arity + 1;
                        while arity > 1 {
                            arity -= 1;
                            ptr = ptr.wrapping_add(1);
                            obj = Term(read_size_word(ptr));
                            if !obj.is_immed() {
                                stack.push(obj);
                            }
                        }
                        obj = Term(read_size_word(ptr.wrapping_add(1)));
                    }
                    crate::FUN => {
                        // ERL_FUN_SIZE is 2 (thing word + entry); env is the flexible tail.
                        let nfree = ((hdr >> 16) & 255) as usize;
                        sum += 2 + nfree;
                        let env = ptr.wrapping_add(2);
                        for i in 1..nfree {
                            obj = Term(read_size_word(env.wrapping_add(i)));
                            if !obj.is_immed() {
                                stack.push(obj);
                            }
                        }
                        if nfree > 0 {
                            obj = Term(read_size_word(env));
                        } else {
                            break 'pop_next;
                        }
                    }
                    crate::MAP => match (hdr >> 6) & 3 {
                        0 => {
                            let n =
                                usize::try_from(read_size_word(ptr.wrapping_add(1))).unwrap() + 1;
                            sum += n + 2;
                            ptr = ptr.wrapping_add(2);
                            for _ in 0..n {
                                obj = Term(read_size_word(ptr));
                                ptr = ptr.wrapping_add(1);
                                if !obj.is_immed() {
                                    stack.push(obj);
                                }
                            }
                            break 'pop_next;
                        }
                        1..=3 => {
                            let mut sz = Header::from_bits(hdr).hamt_bitmap().count_ones() as usize;
                            let hdr_arity = ((hdr >> 8) & 0xff) as usize;
                            sum += 1 + sz + hdr_arity;
                            let head = ptr.wrapping_add(1 + hdr_arity);
                            if sz == 0 {
                                break 'pop_next;
                            }
                            while sz > 1 {
                                sz -= 1;
                                obj = Term(read_size_word(head.wrapping_add(sz)));
                                if !obj.is_immed() {
                                    stack.push(obj);
                                }
                            }
                            obj = Term(read_size_word(head));
                        }
                        _ => unreachable!(),
                    },
                    crate::SUB_BITS => {
                        let orig = read_size_word(ptr.wrapping_add(4));
                        let underlying = (orig & !7) as *const u64;
                        if read_size_word(underlying) == (2 << 6) | crate::BIN_REF {
                            // Sub-bits and its BinRef are one unit (copy.c:224-230).
                            sum += 8;
                        } else {
                            // Match context over a heap bitstring: the copy is a
                            // heap bitstring of the window, not the context (copy.c:233-238).
                            debug_assert!(crate::is_match_context(obj));
                            let end = usize::try_from(read_size_word(ptr.wrapping_add(3))).unwrap();
                            let start =
                                usize::try_from(read_size_word(ptr.wrapping_add(2))).unwrap();
                            sum += heap_bits_words(end - start);
                        }
                        break 'pop_next;
                    }
                    _ => {
                        sum += ((hdr >> 6) as usize) + 1;
                        break 'pop_next;
                    }
                }
            } else if obj.0 & 2 != 0 {
                break 'pop_next;
            } else {
                let ptr = (obj.0 & !7) as *const u64;
                if litopt.is_some_and(|areas| {
                    let address = ptr as usize;
                    address.wrapping_sub(literal_start) < literal_size
                        && !areas.in_purge_area(address)
                }) {
                    break 'pop_next;
                }
                sum += 2;
                obj = Term(read_size_word(ptr));
                if !obj.is_immed() {
                    stack.push(obj);
                }
                obj = Term(read_size_word(ptr.wrapping_add(1)));
            }
            continue 'walk;
        }
        if stack.is_empty() {
            return sum;
        }
        obj = stack.pop();
    }
}

#[cold]
#[inline(never)]
fn size_object_bad_tag(obj: Term) -> ! {
    crate::erl_init::erts_exit(
        crate::erl_init::ExitMode::Abort,
        &format!("size_object: bad tag for {:#x}", obj.0),
    )
}

#[inline]
fn heap_bits_words(num_bits: usize) -> usize {
    // Port of erl_bits.h:156-161 (`heap_bits_size`).
    let nbytes = num_bits.div_ceil(8);
    2 + nbytes.div_ceil(8)
}

/// Alias for the number of words in a flattened copy.
pub fn flat_size(term: Term) -> usize {
    size_object(term)
}
