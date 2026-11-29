// Port of erts/emulator/beam/erl_db.c (do_update_counter), OTP-29.1.1.

use crate::dbterm::Node;
use crate::{
    DbTerm, EtsError, Prefix, StoredTerm, TableOptions, db_add_counter, integer_is_negative,
};
use arinsal_arith::big;
use arinsal_term::raw::{Cons, Tuple};
use arinsal_term::{
    HeapAlloc, HeapReservation, Term, TermBuilder, VecHeap, copy_term, term_sequence,
};
use std::cmp::Ordering;

/// The operation list after the first `do_update_counter` pass validated its cells and tuples.
struct CounterOps {
    rest: Term,
    count: usize,
    heap_words: usize,
}

struct CounterOp {
    index: usize,
    increment: Term,
    threshold: Option<(Term, Term)>,
}

impl CounterOps {
    /// Validate operations and determine the space to reserve before changing the row.
    #[inline(always)]
    fn verify(
        operations: Term,
        keypos: usize,
        arity: usize,
        mut read: impl FnMut(usize) -> Result<Term, EtsError>,
    ) -> Result<Self, EtsError> {
        let mut count = 0;
        let mut heap_words = 0;
        let mut iter = operations;
        while iter != Term::NIL {
            let cell = Cons::list_val(iter).ok_or(EtsError::BadArg)?;
            let op = Tuple::try_from(cell.head()).map_err(|_| EtsError::BadArg)?;
            match op.arity() {
                4 => {
                    counter_integer_words(op.get(2).expect("threshold"))?;
                    heap_words += counter_integer_words(op.get(3).expect("reset"))?;
                }
                2 => (),
                _ => return Err(EtsError::BadArg),
            }
            let position = op.get(0).and_then(Term::as_small).ok_or(EtsError::BadArg)?;
            heap_words += 2 + counter_integer_words(op.get(1).expect("increment"))?;
            if position as usize == keypos {
                return Err(EtsError::BadArgCause("keypos"));
            }
            if position < 1 || position as usize > arity {
                return Err(EtsError::BadArgCause("position"));
            }
            heap_words += counter_integer_words(read(position as usize - 1)?)?;
            count += 1;
            iter = cell.tail();
        }
        Ok(Self {
            rest: operations,
            count,
            heap_words,
        })
    }
}

/// Verify the operations, then apply them to the held row before finalizing its storage.
// Port of erts/emulator/beam/erl_db.c (do_update_counter) and erl_db_util.c
// (db_do_read_element, db_do_update_element, db_finalize_resize), OTP-29.1.1.
#[inline(always)]
pub(crate) fn update_counter_record<P: Prefix, H: HeapAlloc>(
    object: &mut DbTerm<P>,
    options: &TableOptions,
    operations: Term,
    return_list: bool,
    heap: &mut H,
) -> Result<(Term, Option<isize>), EtsError> {
    let tuple = object.tpl_ptr();
    debug_assert_eq!(object.term().tagged_word() & !7, tuple as u64);
    // SAFETY: a table record's allocation starts its term payload with the tuple header.
    let arity = (unsafe { tuple.read() } >> 6) as usize;
    let mut expanded = None;
    let operations = CounterOps::verify(
        operations,
        options.keypos,
        arity,
        #[inline(always)]
        |index| {
            if options.compressed {
                return compressed_counter_field(object, &mut expanded, index);
            }
            // SAFETY: verify checked this position against the tuple header before the read.
            Ok(unsafe { Term::from_raw_bits(tuple.add(index + 1).read()) })
        },
    )?;

    let result = {
        let count = operations.count;
        let words = operations.heap_words + 2 * count * usize::from(return_list);
        let mut result_heap = HeapReservation::new(heap, words);
        let mut results = if return_list {
            Some(TermBuilder::new(&mut result_heap).reserve_cons_list(count)?)
        } else {
            None
        };
        let mut result = Term::NIL;
        for operation in operations {
            let index = operation.index;
            let increment = operation.increment;
            let old = match &expanded {
                Some((_, fields)) => fields[index],
                // SAFETY: the same verified position is in the held, still-live tuple.
                None => unsafe { Term::from_raw_bits(tuple.add(index + 1).read()) },
            };
            result = db_add_counter(old, increment, &mut result_heap)?;
            if let Some((threshold, reset)) = operation.threshold {
                let order = big::compare(result, threshold).expect("verified integer operands");
                let limit = if integer_is_negative(increment) {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
                if order == limit {
                    result = copy_term(reset, &mut result_heap)?;
                }
            }

            if let Some((_, fields)) = &mut expanded {
                fields[index] = result;
            } else if old.word() & result.word() & 3 == 3 {
                // SAFETY: the verified field belongs to the exclusively held tuple. Both
                // values are immediate, so the write leaves the row's size and roots intact.
                unsafe { tuple.add(index + 1).write(result.tagged_word()) };
            } else if !options.compressed
                && old
                    .bignum_digit_count()
                    .is_some_and(|size| result.bignum_digit_count() == Some(size))
            {
                let written = object.overwrite_boxed_element(index, result);
                debug_assert!(written);
            } else {
                let (scratch, mut fields) = expand_counter_record(object)?;
                fields[index] = result;
                expanded = Some((scratch, fields));
            }

            if let Some(results) = &mut results {
                results.append(result)?;
            } else {
                break;
            }
        }
        let result = match results {
            Some(list) => list.finish(Term::NIL)?,
            None => result,
        };
        result_heap.finish();
        result
    };
    let resized = if let Some((mut scratch, fields)) = expanded {
        let prefix_words = std::mem::offset_of!(Node<P>, data) / 8;
        let old_words = object.db_size_words();
        if options.compressed {
            let tuple = TermBuilder::new(&mut scratch).tuple(&fields)?;
            StoredTerm::overwrite_from_input(object, tuple, true, options.keypos, prefix_words)?;
        } else {
            StoredTerm::overwrite_counter_values(object, &fields, prefix_words)?;
        }
        Some(object.db_size_words() as isize - old_words as isize)
    } else {
        None
    };
    Ok((result, resized))
}

/// `db_do_read_element` of a compressed record: the first compressed field expands the row.
// Port of erts/emulator/beam/erl_db_util.c (db_do_read_element), OTP-29.1.1.
#[cold]
fn compressed_counter_field<P: Prefix>(
    object: &mut DbTerm<P>,
    expanded: &mut Option<(VecHeap, Vec<Term>)>,
    index: usize,
) -> Result<Term, EtsError> {
    if expanded.is_none()
        && object
            .compressed_elements()
            .get(index)
            .is_some_and(Option::is_some)
    {
        *expanded = Some(expand_counter_record(object)?);
    }
    Ok(match expanded {
        Some((_, fields)) => fields[index],
        // SAFETY: verify checked this position against the record's tuple header.
        None => unsafe { Term::from_raw_bits(object.tpl_ptr().add(index + 1).read()) },
    })
}

// Port of erts/emulator/beam/erl_db_util.c (db_alloc_tmp_uncompressed), OTP-29.1.1.
#[cold]
fn expand_counter_record(object: &StoredTerm) -> Result<(VecHeap, Vec<Term>), EtsError> {
    let mut scratch = VecHeap::new();
    let tuple = object.term_for_filter(&mut scratch)?;
    let fields = term_sequence(tuple).expect("stored record is a tuple");
    Ok((scratch, fields))
}

fn counter_integer_words(term: Term) -> Result<usize, EtsError> {
    if term.as_small().is_some() {
        Ok(0)
    } else {
        term.bignum_digit_count()
            .map(|arity| arity + 1)
            .ok_or(EtsError::BadArg)
    }
}

impl Iterator for CounterOps {
    type Item = CounterOp;

    #[inline(always)]
    fn next(&mut self) -> Option<Self::Item> {
        if self.rest == Term::NIL {
            return None;
        }
        // SAFETY: verify checked each live cons and each two- or four-tuple, including the
        // small position and its range. The operation terms stay rooted during both passes.
        unsafe {
            let cell = (self.rest.tagged_word() & !7) as *const u64;
            let tpl = (cell.read() & !7) as *const u64;
            self.rest = Term::from_raw_bits(cell.add(1).read());
            let position = (tpl.add(1).read() as i64) >> 4;
            let increment = Term::from_raw_bits(tpl.add(2).read());
            let threshold = (tpl.read() >> 6 == 4).then(|| {
                (
                    Term::from_raw_bits(tpl.add(3).read()),
                    Term::from_raw_bits(tpl.add(4).read()),
                )
            });
            Some(CounterOp {
                index: position as usize - 1,
                increment,
                threshold,
            })
        }
    }
}
