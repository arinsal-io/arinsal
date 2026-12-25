//! `ets:lookup/2` on a full heap (docs/runtime/ets-collect-first.md), one step at a time: what
//! another process does between the two lookups happens here at that moment.

use super::{bif_args, ets_lookup, ets_lookup_2, ets_lookup_collected, make_room};
use crate::erl_gc::erts_gc_after_bif_call_lhf;
use crate::natives::erl_db::{ets_delete_1, ets_insert_2, ets_new_2};
use crate::nif_test_support::{new_test_process, run_on_normal_scheduler};
use crate::raw::gc_ffi::gc_after_bif_desired;
use arinsal_term::raw::INVALID_HFRAG_PTR;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, VecHeap, atoms, exact_eq};

/// `{Key, lists:seq(1, length)}`.
fn row(heap: &mut VecHeap, key: Term, length: i64) -> Term {
    let list: Vec<_> = (1..=length).map(Term::make_small).collect();
    let mut builder = TermBuilder::new(heap);
    let list = builder.list_from_iter(list);
    builder.tuple2(key, list)
}

/// A process that is about to look up the row of `Key`, a term on its heap.
struct Reader {
    p: crate::EmptyProcess,
    reg: [Term; 2],
    /// `live_hf_end` of the call: a fragment that the process had before.
    live_hf_end: usize,
}

impl Reader {
    /// The table has a row with a list of 40 numbers, and the heap room for 20 words.
    fn new() -> Self {
        let mut p = new_test_process();
        crate::erl_process::sched_data_key::erts_get_scheduler_data_ref()
            .map(|esdp| p.scheduler_data().set_scheduler(Some(esdp)))
            .expect("a normal scheduler");
        let public = TermBuilder::new(&mut p.heap).list_from_iter([Term::atom(atoms::PUBLIC)]);
        let mut args = [Term::atom(atoms::TRUE), public];
        let tid = ets_new_2(p.native_header(), args.as_mut_ptr(), ErtsCodePtr::NULL);
        assert!(!tid.is_non_value());
        let key = TermBuilder::new(&mut p.heap).tuple2(Term::make_small(7), Term::NIL);
        let left = 20;
        let words = p.heap.heap_words_left() - left;
        TermBuilder::new(&mut p.heap).tuple(&vec![Term::NIL; words - 1]);
        assert_eq!(p.heap.heap_words_left(), left);
        TermBuilder::new(&mut p.heap).tuple(&vec![Term::NIL; left]);
        let live_hf_end = p.heap.abi.mbuf.head_addr();
        assert_ne!(live_hf_end, 0);
        let mut reader = Self {
            p,
            reg: [tid, key],
            live_hf_end,
        };
        reader.insert(40);
        reader
    }

    fn insert(&mut self, length: i64) {
        let mut other = VecHeap::new();
        let mut args = [self.reg[0], row(&mut other, self.reg[1], length)];
        let mut writer = new_test_process();
        let ret = ets_insert_2(writer.native_header(), args.as_mut_ptr(), ErtsCodePtr::NULL);
        assert_eq!(ret, Term::atom(atoms::TRUE));
    }

    /// The first lookup and the collection.
    fn make_room(&mut self) -> bool {
        let mut words = 0;
        let ret = ets_lookup(
            self.p.native_header(),
            self.reg.as_mut_ptr(),
            Some(&mut words),
        );
        assert!(ret.is_non_value());
        // {Key, List} with a copy of the key, 40 cells and the cell of the result.
        assert_eq!(words, 3 + 3 + 2 * 40 + 2);
        let made = make_room::<2>(self.p.native_header(), self.reg.as_mut_ptr(), words);
        let mut expected = VecHeap::new();
        let key = TermBuilder::new(&mut expected).tuple2(Term::make_small(7), Term::NIL);
        assert!(exact_eq(bif_args::<2>(self.reg.as_ptr())[1], key));
        made
    }

    /// The value after the collection that follows the BIF.
    fn epilogue(&mut self, ret: Term) -> Term {
        erts_gc_after_bif_call_lhf(&mut self.p.c_p(), self.live_hf_end, ret, &mut self.reg, 2)
    }

    fn assert_found(&self, ret: Term, length: i64) {
        let mut expected = VecHeap::new();
        let mut key = VecHeap::new();
        let key = TermBuilder::new(&mut key).tuple2(Term::make_small(7), Term::NIL);
        let expected_row = row(&mut expected, key, length);
        let expected = TermBuilder::new(&mut expected).list_from_iter([expected_row]);
        assert!(exact_eq(ret, expected), "a row with {length} numbers");
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        let mut args = [self.reg[0]];
        ets_delete_1(self.p.native_header(), args.as_mut_ptr(), ErtsCodePtr::NULL);
    }
}

#[test]
fn the_row_is_copied_to_the_collected_heap() {
    run_on_normal_scheduler(|| {
        let mut reader = Reader::new();
        let ret = ets_lookup_2(
            reader.p.native_header(),
            reader.reg.as_mut_ptr(),
            ErtsCodePtr::NULL,
        );
        assert!(reader.p.heap.abi.mbuf.is_empty());
        reader.assert_found(ret, 40);
    });
}

/// The fragment for a row that has grown is the first one after the collection, which has freed
/// the fragment that the caller of the BIF remembers.
#[test]
fn a_row_that_grew_during_the_collection_goes_to_a_fragment() {
    run_on_normal_scheduler(|| {
        let mut reader = Reader::new();
        assert!(reader.make_room());
        assert!(reader.p.heap.abi.mbuf.is_empty());
        reader.insert(3000);
        let ret = ets_lookup_collected(reader.p.native_header(), reader.reg.as_mut_ptr());
        assert!(!reader.p.heap.abi.mbuf.is_empty());
        let ret = reader.epilogue(ret);
        assert!(reader.p.heap.abi.mbuf.is_empty());
        reader.assert_found(ret, 3000);
    });
}

/// The reserved words between heap and stack are not for the row, but they count when the caller of
/// the BIF decides about the collection. When it makes none, the next one, whoever asks for it,
/// must not take every fragment there is by then for a live one.
#[test]
fn a_fragment_that_is_not_collected_after_the_lookup_is_not_marked_live() {
    run_on_normal_scheduler(|| {
        let mut reader = Reader::new();
        assert!(reader.make_room());
        let left = reader.p.heap.heap_words_left();
        // The first length whose row, 8 + 2 * length words, does not fit.
        let length = (left - 8) / 2 + 1;
        reader.insert(length as i64);
        let ret = ets_lookup_collected(reader.p.native_header(), reader.reg.as_mut_ptr());
        assert!(!reader.p.heap.abi.mbuf.is_empty());
        assert!(!gc_after_bif_desired(reader.p.native_header()));
        assert_eq!(reader.p.heap.abi.live_hf_end, INVALID_HFRAG_PTR);
        reader.assert_found(ret, length as i64);
    });
}

#[test]
fn a_row_that_went_during_the_collection_is_not_found() {
    run_on_normal_scheduler(|| {
        let mut reader = Reader::new();
        assert!(reader.make_room());
        let mut args = reader.reg;
        let mut writer = new_test_process();
        super::ets_delete_2(writer.native_header(), args.as_mut_ptr(), ErtsCodePtr::NULL);
        assert_eq!(
            ets_lookup_collected(reader.p.native_header(), reader.reg.as_mut_ptr()),
            Term::NIL
        );
    });
}

#[test]
fn a_disabled_collection_is_not_made_before_the_copy() {
    run_on_normal_scheduler(|| {
        for flag in [
            arinsal_term::pflags::F_DISABLE_GC,
            arinsal_term::pflags::F_DELAY_GC,
        ] {
            let mut reader = Reader::new();
            reader.p.heap.set_flag(flag, true);
            let heap = reader.p.heap.abi.heap;
            let ret = ets_lookup_2(
                reader.p.native_header(),
                reader.reg.as_mut_ptr(),
                ErtsCodePtr::NULL,
            );
            assert_eq!(reader.p.heap.abi.heap, heap);
            assert_ne!(reader.p.heap.abi.mbuf.head_addr(), reader.live_hf_end);
            reader.assert_found(ret, 40);
        }
    });
}

/// `freason` of the exit has to stay: the lookup, which could fail, is not made.
#[test]
fn a_process_killed_by_the_collection_does_not_look_up() {
    run_on_normal_scheduler(|| {
        let mut reader = Reader::new();
        reader.p.proc_state().read_bor_nob(crate::psflg::EXITING);
        assert!(!reader.make_room());
    });
}
