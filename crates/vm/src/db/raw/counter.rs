// Port of erts/emulator/beam/erl_db.c (do_update_counter), OTP-29.1.1.

use crate::db::{
    DbTable, DbTerm, DbUpdateHandle, EtsError, Prefix, db_add_counter, integer_is_negative,
};
use arinsal_arith::big;
use arinsal_term::raw::{Cons, Tuple};
use arinsal_term::{HeapAlloc, HeapReservation, Term, TermBuilder};
use std::cmp::Ordering;

/// The operation list after the first `do_update_counter` pass validated its cells and tuples.
struct CounterOps {
    rest: Term,
    count: usize,
    heap_words: usize,
}

struct CounterOp {
    position: usize,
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
                return Err(EtsError::BadArgCause(arinsal_term::atoms::KEYPOS));
            }
            if position < 1 || position as usize > arity {
                return Err(EtsError::BadArgCause(arinsal_term::atoms::POSITION));
            }
            heap_words += counter_integer_words(read(position as usize)?)?;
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
pub(in crate::db) fn update_counter_record<P: Prefix, H: HeapAlloc>(
    (object, handle): (&mut DbTerm<P>, &mut DbUpdateHandle),
    tb: &DbTable,
    operations: Term,
    return_list: bool,
    heap: &mut H,
) -> Result<Term, EtsError> {
    let operations = CounterOps::verify(
        operations,
        tb.keypos(),
        object.arity(),
        #[inline(always)]
        |position| handle.read_element(object, tb, position),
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
            let position = operation.position;
            let increment = operation.increment;
            let old = handle.read_element(object, tb, position)?;
            result = db_add_counter(old, increment, &mut result_heap)?;
            if let Some((threshold, reset)) = operation.threshold {
                let order = big::compare(result, threshold).expect("verified integer operands");
                let limit = if integer_is_negative(increment) {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
                if order == limit {
                    result = reset;
                }
            }
            handle.update_element(object, tb, position, result)?;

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
    Ok(result)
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
                position: position as usize,
                increment,
                threshold,
            })
        }
    }
}
