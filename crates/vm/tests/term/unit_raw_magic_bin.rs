//! Unit tests of `arinsal_term` (`crates/term/src/raw/magic_bin.rs`), on the runtime of the one VM image.

use arinsal_alloc::typed::{BIN_FLAG_MAGIC, ErtsAlcType};
use arinsal_term::raw::magic_bin::*;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

struct Counted(Arc<AtomicUsize>, u32);
impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}
arinsal_term::magic_payload!(Counted => destroy_counted_layout_test);

fn words(block: &MagicRef) -> [u64; 7] {
    // SAFETY: a live magic block has its 56-byte header at its address.
    unsafe { std::ptr::from_ref(block).cast::<[u64; 7]>().read() }
}

/// `ErtsMagicBinary` words (erl_binary.h), and the payload at `ERTS_MAGIC_BIN_DATA`.
#[test]
fn header_words_follow_erts_magic_binary() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let drops = Arc::new(AtomicUsize::new(0));
    let bin = MagicBin::with_erts_payload_size_and_refn(
        Counted(drops.clone(), 0x5a5a),
        size_of::<Counted>(),
        [1, 2, 3],
    );
    let block: &MagicRef = &bin;
    assert_eq!(std::ptr::from_ref(block) as usize % 8, 0);
    let w = words(block);
    assert_eq!(w[0], BIN_FLAG_MAGIC);
    assert_eq!(w[1], size_of::<Counted>() as u64);
    assert_eq!(w[2], 1, "the creator's reference is the first count");
    assert_eq!(w[3], (MAGIC_BIN_DATA_OFFSET + size_of::<Counted>()) as u64);
    assert_eq!(w[4], destroy_counted_fn_address());
    assert_eq!(w[5] as u32, 1);
    assert_eq!(w[5] >> 32, (2u64 | 1u64 << 17));
    assert_eq!(w[6] as u32, 3);
    assert_eq!(w[6] >> 32, u64::from(ErtsAlcType::BINARY.number()));
    let payload = block.downcast_ref::<Counted>().unwrap();
    assert_eq!(
        std::ptr::from_ref(payload) as usize - std::ptr::from_ref(block) as usize,
        56
    );
    assert_eq!(payload.1, 0x5a5a);
}

fn destroy_counted_fn_address() -> u64 {
    <Counted as MagicPayload>::DESTRUCTOR as usize as u64
}

/// The destructor runs once, at the last release, and the block is gone with it.
#[test]
fn destructor_runs_once_at_the_last_release() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let drops = Arc::new(AtomicUsize::new(0));
    let bin = MagicBin::new(Counted(drops.clone(), 0));
    let copy = bin.clone();
    assert_eq!(bin.refc(), 2);
    drop(bin);
    assert_eq!(drops.load(Ordering::SeqCst), 0);
    assert_eq!(copy.refc(), 1);
    drop(copy);
    assert_eq!(drops.load(Ordering::SeqCst), 1);
}

/// `ERTS_MAGIC_BIN_UNALIGNED_DATA` of an `ErtsResource`-sized head: user data at a fixed
/// offset after the payload, which stays inside the allocation.
#[test]
fn trailing_data_follows_the_payload_at_a_fixed_offset() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let drops = Arc::new(AtomicUsize::new(0));
    let bin = MagicBin::with_trailing_and_refn(Counted(drops, 0), 24, 8, 0, [0; 3]);
    let base = std::ptr::from_ref::<MagicRef>(&bin) as usize;
    let data = bin.trailing_ptr::<Counted>(8).unwrap() as usize;
    assert_eq!(data - base, 56 + size_of::<Counted>().next_multiple_of(8));
    assert!(bin.trailing_ptr::<Counted>(16).is_none());
    // SAFETY: the trailing bytes were allocated zeroed and nothing else reads them.
    assert_eq!(unsafe { *(data as *const u8).add(23) }, 0);
}
