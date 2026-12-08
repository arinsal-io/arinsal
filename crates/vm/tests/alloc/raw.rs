//! Tests of `arinsal_alloc::raw`.

use arinsal_alloc::raw::*;

#[test]
fn raw_map_reads_writes() {
    let mut r = RawRegion::map(32).unwrap();
    assert!(r.write_byte(0, 9));
    assert_eq!(r.read_byte(0), Some(9));
}
#[test]
fn preserving_resize_keeps_the_prefix() {
    let mut region = RawRegion::map(32).unwrap();
    assert!(region.write_byte(0, 0x5a));
    region
        .resize_preserving(page_size() * 2, page_size())
        .unwrap();
    assert_eq!(region.len(), page_size() * 2);
    assert_eq!(region.read_byte(0), Some(0x5a));
}

#[test]
fn same_size_resize_keeps_the_mapping() {
    let mut region = RawRegion::map(page_size()).unwrap();
    let address = region.as_ptr();
    region.resize_preserving(page_size(), page_size()).unwrap();
    assert_eq!(region.as_ptr(), address);
    assert_eq!(region.len(), page_size());
}

#[test]
fn shrink_unmaps_the_tail_in_place() {
    let mut region = RawRegion::map(page_size() * 2).unwrap();
    let address = region.as_ptr();
    region.write_byte(page_size(), 0x5a);
    region.resize_preserving(page_size(), page_size()).unwrap();
    assert_eq!(region.as_ptr(), address);
    assert_eq!(region.len(), page_size());
}
#[test]
fn raw_byte_rejects_end() {
    let mut r = RawRegion::map(1).unwrap();
    assert!(!r.write_byte(r.len(), 1));
    assert_eq!(r.read_byte(r.len()), None);
}
#[test]
fn raw_word_roundtrip() {
    let mut r = RawRegion::map(32).unwrap();
    assert!(r.write_word(8, 0x1234));
    assert_eq!(r.read_word(8), Some(0x1234));
}
#[test]
fn raw_word_rejects_unaligned() {
    let r = RawRegion::map(32).unwrap();
    assert_eq!(r.read_word(1), None);
}
#[test]
fn raw_word_rejects_overrun() {
    let r = RawRegion::map(1).unwrap();
    assert_eq!(r.read_word(r.len()), None);
}
#[test]
fn aligned_mapping_respects_alignment() {
    let r = RawRegion::map_aligned(4096, 1 << 20).unwrap();
    assert_eq!((r.as_ptr() as usize) % (1 << 20), 0);
}
#[test]
fn mapping_is_page_aligned() {
    let r = RawRegion::map(2).unwrap();
    assert_eq!((r.as_ptr() as usize) % page_size(), 0);
    assert_eq!(r.len(), page_size());
}
#[test]
fn protect_roundtrip() {
    let mut r = RawRegion::map(1).unwrap();
    r.protect(Protection::READ_WRITE).unwrap();
}
#[test]
fn protection_blocks_safe_writes() {
    let mut r = RawRegion::map(1).unwrap();
    r.protect(Protection {
        read: true,
        write: false,
        execute: false,
    })
    .unwrap();
    assert!(!r.write_byte(0, 1));
    assert_eq!(r.read_byte(0), Some(0));
}
#[test]
fn bounds_word_last_valid() {
    let mut r = RawRegion::map(16).unwrap();
    assert!(r.write_word(8, 7));
    assert_eq!(r.read_word(8), Some(7));
}
#[test]
fn zero_length_still_has_page() {
    let r = RawRegion::map(0).unwrap();
    assert_eq!(r.len(), page_size());
}
