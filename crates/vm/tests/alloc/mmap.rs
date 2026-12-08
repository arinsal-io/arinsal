//! Tests of `arinsal_alloc::mmap` (erl_mmap.c), on the runtime of the one VM image through the
//! two mappers erl_mmap.h names: `erts_dflt_mmapper` and `erts_literal_mmapper`.

use arinsal_alloc::mmap::{default_mapper, literal_mapper};
use arinsal_alloc::raw::{ERTS_MMAP_SUPERALIGNED_SIZE, page_size};
use similar_asserts::assert_eq;

/// `erts_dflt_mmapper` has no supercarrier (`+MMscs 0`), so `os_used` follows every OS mapping.
#[test]
fn mmap_os_usage_tracks_mapping_resize_and_release() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mapper = default_mapper();
    assert!(mapper.info().supercarrier.is_none());
    let page = page_size();
    let used = || mapper.info().os_used.unwrap();
    let before = used();
    let mut region = mapper.map(page * 2, false, false).unwrap();
    assert_eq!(used(), before + page * 2);
    mapper.resize(&mut region, page, false).unwrap();
    assert_eq!(used(), before + page);
    mapper.unmap(region);
    assert_eq!(used(), before);
}

/// The literal mapper's supercarrier (`+MIscs`): freed segments go to the free-segment map of
/// their area, a later mapping of their size reuses one, and neighbours coalesce on release.
#[test]
fn mmap_supercarrier_reuses_and_coalesces_free_segments() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mapper = literal_mapper();
    let unit = ERTS_MMAP_SUPERALIGNED_SIZE.max(page_size());
    let base = mapper.info().supercarrier.unwrap();
    for superaligned in [true, false] {
        let area = if superaligned { 4 } else { 5 };
        let mut segments: Vec<_> = (0..16)
            .map(|index| {
                mapper
                    .map(unit * (index % 3 + 1), superaligned, true)
                    .unwrap()
            })
            .map(Some)
            .collect();
        let first_address = segments[1].as_ref().unwrap().as_ptr();
        for index in [1, 3, 5, 7, 9, 11, 13] {
            mapper.unmap(segments[index].take().unwrap());
        }
        let info = mapper.info().supercarrier.unwrap();
        assert_eq!(info.free_segs[0], base.free_segs[0] + 7);
        assert_eq!(info.free_segs[area], base.free_segs[area] + 7);
        let reused = mapper.map(unit * 2, superaligned, true).unwrap();
        if superaligned {
            assert_eq!(reused.as_ptr(), first_address);
        }
        mapper.unmap(reused);
        for region in segments.into_iter().flatten() {
            mapper.unmap(region);
        }
        let info = mapper.info().supercarrier.unwrap();
        for size in [1, 2, 4, 5] {
            assert_eq!(info.sizes[size], base.sizes[size]);
        }
        assert_eq!(info.free_segs[0], base.free_segs[0]);
        // `desc.max`: the most descriptors ever in use.
        assert_eq!(
            info.free_segs[1],
            base.free_segs[1].max(base.free_segs[0] + 7)
        );
    }
}
