//! `ets:lookup/2` on a full heap (docs/runtime/ets-collect-first.md), one step at a time: what
//! another process does between the two lookups happens here at that moment.

use super::{KeptArgs, ets_lookup, ets_lookup_2, ets_lookup_collected, make_room};
use crate::natives::erl_db::{ets_delete_1, ets_insert_2, ets_new_2};
use crate::nif_test_support::{new_test_process, run_on_normal_scheduler};
use crate::raw::gc_ffi::gc_after_bif_desired;
use arinsal_term::raw::INVALID_HFRAG_PTR;
use arinsal_term::{ErtsCodePtr, Incoming, Term, TermBuilder, VecHeap, atoms, exact_eq};

/// The numbers in the row of a new [`Reader`]. The first lookup in a table takes the table lock and
/// collects first from 256 words.
const LENGTH: i64 = 200;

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
    /// The arguments again, for other calls.
    kept: KeptArgs,
    /// `live_hf_end` of the call: a fragment that the process had before.
    live_hf_end: usize,
}

impl Reader {
    /// The table has a row with a list of [`LENGTH`] numbers, and the heap room for 2 words.
    fn new() -> Self {
        Self::with_room(2)
    }

    /// The same with room for `left` words.
    fn with_room(left: usize) -> Self {
        let mut p = new_test_process();
        crate::erl_process::sched_data_key::erts_get_scheduler_data_ref()
            .map(|esdp| p.scheduler_data().set_scheduler(Some(esdp)))
            .expect("a normal scheduler");
        let public = TermBuilder::new(&mut p.heap).list_from_iter([Term::atom(atoms::PUBLIC)]);
        let mut args = [Term::atom(atoms::TRUE), public];
        let tid = ets_new_2(p.native_header(), args.as_mut_ptr(), ErtsCodePtr::NULL);
        assert!(!tid.is_non_value());
        let key = TermBuilder::new(&mut p.heap).tuple2(Term::make_small(7), Term::NIL);
        let words = p.heap.heap_words_left() - left;
        TermBuilder::new(&mut p.heap).tuple(&vec![Term::NIL; words - 1]);
        assert_eq!(p.heap.heap_words_left(), left);
        TermBuilder::new(&mut p.heap).tuple(&vec![Term::NIL; left]);
        let live_hf_end = p.heap.abi.mbuf.head_addr();
        assert_ne!(live_hf_end, 0);
        let mut reader = Self {
            p,
            reg: [tid, key],
            kept: KeptArgs::copy([tid, key].as_mut_ptr()),
            live_hf_end,
        };
        reader.insert(LENGTH);
        reader
    }

    fn insert(&mut self, length: i64) {
        let mut other = VecHeap::new();
        let [tid, key] = self.kept.args;
        let mut args = [tid, row(&mut other, key, length)];
        let mut writer = new_test_process();
        let ret = ets_insert_2(writer.native_header(), args.as_mut_ptr(), ErtsCodePtr::NULL);
        assert_eq!(ret, Term::atom(atoms::TRUE));
    }

    /// The first lookup and the collection.
    fn make_room(&mut self) -> Option<KeptArgs> {
        let mut rows = Incoming::default();
        let ret = ets_lookup(
            self.p.native_header(),
            self.reg.as_mut_ptr(),
            Some(&mut rows),
        );
        assert!(ret.is_non_value());
        // {Key, List} with a copy of the key, the cells and the cell of the result.
        assert_eq!(rows.words, 3 + 3 + 2 * LENGTH as usize + 2);
        make_room(self.p.native_header(), self.reg.as_mut_ptr(), rows)
    }

    /// The second lookup.
    fn look_again(&mut self, kept: KeptArgs) -> Term {
        ets_lookup_collected(self.p.native_header(), self.reg.as_mut_ptr(), kept)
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
        let mut args = [self.kept.args[0]];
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
        reader.assert_found(ret, LENGTH);
    });
}

/// The lookup collects first only if the caller of the BIF would collect the row from a fragment.
/// The 61 words of the first fragment and the 408 of the row are less than the free bytes of 60
/// words, and the code for x86-64 looks at bytes.
#[test]
fn the_row_stays_in_a_fragment_when_the_caller_does_not_collect() {
    run_on_normal_scheduler(|| {
        for (left, collects) in [(2, true), (60, cfg!(not(target_arch = "x86_64")))] {
            let mut reader = Reader::with_room(left);
            let ret = ets_lookup_2(
                reader.p.native_header(),
                reader.reg.as_mut_ptr(),
                ErtsCodePtr::NULL,
            );
            assert_eq!(reader.p.heap.abi.mbuf.is_empty(), collects, "{left} words");
            assert!(!reader.p.heap.fragments_gc_due(0));
            reader.assert_found(ret, LENGTH);
        }
    });
}

/// It is cheaper to let the caller of the BIF move a row of 128 words than to take
/// the table lock again.
#[test]
fn a_small_row_is_left_to_the_collection_after_the_lookup() {
    run_on_normal_scheduler(|| {
        let mut reader = Reader::new();
        reader.insert(60);
        let ret = ets_lookup_2(
            reader.p.native_header(),
            reader.reg.as_mut_ptr(),
            ErtsCodePtr::NULL,
        );
        assert_ne!(reader.p.heap.abi.mbuf.head_addr(), reader.live_hf_end);
        assert!(reader.p.heap.fragments_gc_due(0));
        reader.assert_found(ret, 60);
    });
}

/// The row was moved by the collection in OTP: it is below the high water mark, and the next minor
/// collection tenures it.
#[test]
fn the_row_counts_as_moved_by_the_collection() {
    run_on_normal_scheduler(|| {
        let mut reader = Reader::new();
        let ret = ets_lookup_2(
            reader.p.native_header(),
            reader.reg.as_mut_ptr(),
            ErtsCodePtr::NULL,
        );
        assert_eq!(reader.p.heap.words_since_high_water(), 0);
        let mut roots = [ret];
        let stats = reader.p.heap.collect(&mut roots, &mut [], 0);
        assert_eq!((stats.words_copied, stats.words_promoted), (0, 408));
        reader.assert_found(roots[0], LENGTH);
    });
}

/// The fragment for a row that has grown is the first one after the collection, which has freed
/// the fragment that the caller of the BIF remembers. So the BIF collects it; the code after it on
/// x86-64 would leave it for later, and nothing may tell the next collection that it is live.
#[test]
fn a_row_that_grew_during_the_collection_goes_to_a_fragment() {
    run_on_normal_scheduler(|| {
        let mut reader = Reader::new();
        let kept = reader.make_room().expect("a collection");
        assert!(reader.p.heap.abi.mbuf.is_empty());
        reader.insert(3000);
        let ret = reader.look_again(kept);
        assert!(reader.p.heap.abi.mbuf.is_empty());
        assert_eq!(reader.p.heap.abi.live_hf_end, INVALID_HFRAG_PTR);
        assert!(!gc_after_bif_desired(reader.p.native_header()));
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
        let kept = reader.make_room().expect("a collection");
        let left = reader.p.heap.heap_words_left();
        // The first length whose row, 8 + 2 * length words, does not fit.
        let length = (left - 8) / 2 + 1;
        reader.insert(length as i64);
        let ret = reader.look_again(kept);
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
        let kept = reader.make_room().expect("a collection");
        let mut args = reader.kept.args;
        let mut writer = new_test_process();
        super::ets_delete_2(writer.native_header(), args.as_mut_ptr(), ErtsCodePtr::NULL);
        assert_eq!(reader.look_again(kept), Term::NIL);
    });
}

/// The error has the arguments, which the collection has not moved.
#[test]
fn a_lookup_that_fails_after_the_collection_has_its_arguments() {
    run_on_normal_scheduler(|| {
        let mut reader = Reader::new();
        let kept = reader.make_room().expect("a collection");
        let mut args = [reader.kept.args[0]];
        ets_delete_1(
            reader.p.native_header(),
            args.as_mut_ptr(),
            ErtsCodePtr::NULL,
        );
        assert!(reader.look_again(kept).is_non_value());
        for (arg, kept) in reader.reg.into_iter().zip(reader.kept.args) {
            assert!(exact_eq(arg, kept));
        }
        let key = (reader.reg[1].tagged_word() & !7) as *mut u64;
        assert!((reader.p.heap.abi.heap..reader.p.heap.abi.htop).contains(&key));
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
            reader.assert_found(ret, LENGTH);
        }
    });
}

/// `freason` of the exit has to stay: the lookup, which could fail, is not made.
#[test]
fn a_process_killed_by_the_collection_does_not_look_up() {
    run_on_normal_scheduler(|| {
        let mut reader = Reader::new();
        reader.p.proc_state().read_bor_nob(crate::psflg::EXITING);
        let ret = ets_lookup_2(
            reader.p.native_header(),
            reader.reg.as_mut_ptr(),
            ErtsCodePtr::NULL,
        );
        assert!(ret.is_non_value());
        assert_eq!(reader.p.heap.abi.mbuf.head_addr(), reader.live_hf_end);
    });
}
