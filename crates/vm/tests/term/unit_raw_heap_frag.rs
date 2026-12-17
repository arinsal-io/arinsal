//! Unit tests of `arinsal_term::raw::heap_frag` (`ErlHeapFragment`, erl_message.h/.c), on the
//! runtime of the one VM image.

use arinsal_alloc::typed::ErtsAlcType;
use arinsal_term::raw::heap_frag::{
    HEAP_FRAG_MEM_OFFSET, HeapFrag, INVALID_HFRAG_PTR, MbufList, free_message_buffer, iter,
};
use arinsal_term::{HeapFactory, TermBuilder};
use similar_asserts::assert_eq;

#[test]
fn literal_fragment_factory_grows_and_moves_into_one_area() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    // A list of 40 cons cells and a refc binary (an off-heap object) on a fragment of
    // only 4 words: `erts_reserve_heap__` chains newer fragments in front.
    let mut factory = HeapFactory::literal_fragment_init(4);
    let text = "a literal list longer than its first fragment";
    let mut builder = TermBuilder::new(&mut factory);
    let list = builder.string_to_list(text);
    let binary = builder.binary(&[7u8; 200]);
    let mut value = builder.tuple2(list, binary);
    let mut fragments = factory.close_literal_fragments();
    assert!(
        !HeapFrag::from_ptr(fragments.head())
            .unwrap()
            .next()
            .is_null()
    );
    let used = fragments.used_frag_sz();
    assert!(used >= 2 * text.len());
    let expected = arinsal_term::to_owned(value).unwrap();
    let area = arinsal_term::move_literal_entries(&mut [(fragments, &mut value)]);
    assert!(iter(fragments.head()).all(|frag| !frag.has_off_heap()));
    fragments.free();
    assert!(fragments.is_null());
    assert_eq!(arinsal_term::to_owned(value).unwrap(), expected);
    drop(area);
}

// erts_factory_undo (FACTORY_HEAP_FRAGS): the fragments and their off-heap objects are freed.
#[test]
fn an_undone_literal_factory_frees_its_fragments() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut factory = HeapFactory::literal_fragment_init(2);
    TermBuilder::new(&mut factory).binary(&[1u8; 100]);
    factory.erts_factory_undo();
}

#[test]
fn a_record_literal_fits_its_tmp_size_block() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let atom = |text: &str| arinsal_term::global_atoms().intern(text).unwrap();
    for num_fields in 0..6u32 {
        let words = arinsal_term::native_record_literal_words(num_fields as usize);
        let mut block = arinsal_alloc::typed::AllocBlock::new(ErtsAlcType::TMP, words);
        let start = block.as_mut_ptr();
        let mut factory = HeapFactory::tmp_init(start, words, ErtsAlcType::TMP);
        let fields: Vec<_> = (0..num_fields)
            .map(|i| {
                (
                    atom(&format!("field_{}", 9 - i)),
                    Some(arinsal_term::Term::NIL),
                )
            })
            .collect();
        TermBuilder::new(&mut factory)
            .native_record_literal(atom("module"), atom("record"), true, &fields)
            .unwrap();
        assert!(
            factory.cursor().addr() <= start.addr() + words * 8
                && factory.cursor().addr() >= start.addr(),
            "{num_fields} fields grew the block"
        );
    }
}

#[test]
fn new_message_buffer_initializes_the_header() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let bp = HeapFrag::new_message_buffer(10, 4);
    assert_eq!(bp.alloc_size(), 10);
    assert_eq!(bp.used_size(), 4);
    assert!(bp.next().is_null());
    assert!(!bp.has_off_heap());
    assert_eq!(HeapFrag::from_mem(bp.mem()), bp);
    assert_eq!(
        bp.mem() as usize - bp.as_ptr() as usize,
        HEAP_FRAG_MEM_OFFSET
    );
    free_message_buffer(bp);
}

#[test]
fn list_links_newest_first_and_frees_up_to_a_kept_fragment() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mut list = MbufList::EMPTY;
    let a = HeapFrag::new_message_buffer(4, 1);
    let b = HeapFrag::new_message_buffer(4, 2);
    let c = HeapFrag::new_message_buffer(4, 3);
    list.push(a);
    list.push(b);
    list.push(c);
    let used: Vec<usize> = list.iter().map(HeapFrag::used_size).collect();
    assert_eq!(used, [3, 2, 1]);
    list.free_until(a.as_ptr());
    assert_eq!(list.head(), Some(a));
    assert_eq!(list.iter().count(), 1);

    let mut other = MbufList::EMPTY;
    other.push(HeapFrag::new_message_buffer(2, 2));
    other.push(HeapFrag::new_message_buffer(2, 1));
    list.prepend(other);
    let used: Vec<usize> = list.iter().map(HeapFrag::used_size).collect();
    assert_eq!(used, [1, 2, 1]);
    drop(list);
}

#[test]
fn invalid_hfrag_ptr_is_erts_value() {
    assert_eq!(INVALID_HFRAG_PTR, usize::MAX - 7);
}
