#[path = "../src/test_support.rs"]
mod test_support;

use arinsal_term::{MagicBin, TermBuilder, VecHeap};

struct Payload;
arinsal_term::magic_payload!(Payload => destroy_payload);

struct TrapState(usize);
arinsal_term::magic_payload!(TrapState => destroy_trap_state);
arinsal_term::exclusive_magic_payload!(TrapState);

#[test]
#[should_panic(expected = "magic binary trailing alignment")]
fn trailing_allocation_rejects_zero_alignment() {
    let _ = MagicBin::with_trailing_and_refn(Payload, 1, 0, 0, [0; 3]);
}

#[path = "support/mod.rs"]
mod support;

#[test]
fn trailing_pointer_rejects_invalid_alignment() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    let bin = MagicBin::with_trailing_and_refn(Payload, 1, 1, 0, [0; 3]);
    assert!(bin.trailing_ptr::<Payload>(0).is_none());
    assert!(bin.trailing_ptr::<Payload>(usize::MAX).is_none());
}

#[test]
fn exclusive_payload_mutation_uses_the_inline_magic_data() {
    arinsal_alloc::typed::configure(1, 0).unwrap();
    let owner = MagicBin::new(TrapState(3));
    similar_asserts::assert_eq!(
        owner.with_payload_mut::<TrapState, _>(|state| {
            state.0 += 4;
            state.0
        }),
        Some(7)
    );

    let mut heap = VecHeap::new();
    let term = TermBuilder::new(&mut heap).magic_ref(owner.clone());
    similar_asserts::assert_eq!(
        term.with_magic_payload_mut::<TrapState, _>(|state| state.0),
        Some(7)
    );
}
