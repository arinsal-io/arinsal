//! Tests of `arinsal_alloc::mmap` (erl_mmap.c), on the runtime of the one VM image through the
//! two mappers erl_mmap.h names: `erts_dflt_mmapper` and `erts_literal_mmapper`.

use arinsal_alloc::mmap::{
    ERTS_DFLT_MMAPPER, ERTS_LITERAL_MMAPPER, ERTS_MMAPFLG_SUPERALIGNED,
    ERTS_MMAPFLG_SUPERCARRIER_ONLY, ErtsMemMapper, ErtsMmapInfoStruct, erts_mmap, erts_mmap_info,
    erts_mmap_info_options, erts_mmap_no_os_mmap, erts_mmap_supercarrier, erts_mremap, erts_munmap,
};
use arinsal_alloc::raw::{ERTS_MMAP_SUPERALIGNED_SIZE, page_size};
use similar_asserts::assert_eq;

fn info(mm: &'static ErtsMemMapper) -> ErtsMmapInfoStruct {
    let mut emis = ErtsMmapInfoStruct::default();
    erts_mmap_info(mm, &mut emis);
    emis
}

/// `erts_dflt_mmapper` has no supercarrier (`+MMscs 0`), so `size.os.used` follows every OS
/// mapping; `erts_mremap` shrinks in place, keeps a same-size mapping and grows.
#[test]
fn mmap_os_usage_tracks_mapping_resize_and_release() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mm = &ERTS_DFLT_MMAPPER;
    assert!(!erts_mmap_supercarrier(mm));
    assert!(!erts_mmap_no_os_mmap(mm));
    let page = page_size();
    let used = || info(mm).os_used;
    let before = used();
    let mut size = page * 2 - 1;
    let seg = erts_mmap(mm, 0, &mut size);
    assert!(seg != 0 && seg.is_multiple_of(page));
    assert_eq!(size, page * 2);
    assert_eq!(used(), before + page * 2);

    let mut new_size = page;
    assert_eq!(erts_mremap(mm, 0, seg, size, &mut new_size), seg);
    assert_eq!(new_size, page);
    assert_eq!(used(), before + page);

    let mut same = page;
    assert_eq!(erts_mremap(mm, 0, seg, page, &mut same), seg);
    assert_eq!(same, page);

    let mut grown = page * 4;
    let moved = erts_mremap(mm, 0, seg, page, &mut grown);
    assert!(moved != 0);
    assert_eq!(grown, page * 4);
    assert_eq!(used(), before + page * 4);
    erts_munmap(mm, 0, moved, grown);
    assert_eq!(used(), before);

    let mut sa = page;
    let seg = erts_mmap(mm, ERTS_MMAPFLG_SUPERALIGNED, &mut sa);
    assert!(seg.is_multiple_of(ERTS_MMAP_SUPERALIGNED_SIZE));
    assert_eq!(sa, ERTS_MMAP_SUPERALIGNED_SIZE.max(page));
    erts_munmap(mm, ERTS_MMAPFLG_SUPERALIGNED, seg, sa);
    assert_eq!(used(), before);

    let mut none = page;
    assert_eq!(
        erts_mmap(mm, ERTS_MMAPFLG_SUPERCARRIER_ONLY, &mut none),
        0,
        "no supercarrier"
    );
    assert_eq!(none, 0);
}

/// The literal mapper's supercarrier (`+MIscs`): freed segments go to the free-segment map of
/// their area, a later mapping of their size reuses one, and neighbours coalesce on release.
#[test]
fn mmap_supercarrier_reuses_and_coalesces_free_segments() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mm = &ERTS_LITERAL_MMAPPER;
    assert!(erts_mmap_supercarrier(mm));
    let options = erts_mmap_info_options(mm);
    assert!(options.sco && !options.scrpm);
    // `scs` is `sua.top - sa.bot`: the 1 GiB reservation less the descriptor area before
    // `sa.bot`, which holds `scrfsd` descriptors.
    assert_eq!(info(mm).sizes[0], 1024 * 1024 * 1024);
    assert!(options.scs < info(mm).sizes[0] && options.scrfsd >= 1 << 10);
    let unit = ERTS_MMAP_SUPERALIGNED_SIZE.max(page_size());
    let base = info(mm);
    for superaligned in [true, false] {
        let flags = ERTS_MMAPFLG_SUPERCARRIER_ONLY
            | if superaligned {
                ERTS_MMAPFLG_SUPERALIGNED
            } else {
                0
            };
        let area = if superaligned { 4 } else { 5 };
        let mut segments: Vec<_> = (0..16)
            .map(|index| {
                let mut size = unit * (index % 3 + 1);
                let seg = erts_mmap(mm, flags, &mut size);
                assert!(seg != 0);
                Some((seg, size))
            })
            .collect();
        let first_address = segments[1].unwrap().0;
        for index in [1, 3, 5, 7, 9, 11, 13] {
            let (seg, size) = segments[index].take().unwrap();
            erts_munmap(mm, flags, seg, size);
        }
        let now = info(mm);
        assert_eq!(now.segs[0], base.segs[0] + 7);
        assert_eq!(now.segs[area], base.segs[area] + 7);
        let mut size = unit * 2;
        let reused = erts_mmap(mm, flags, &mut size);
        if superaligned {
            assert_eq!(reused, first_address);
        }
        erts_munmap(mm, flags, reused, size);
        for (seg, size) in segments.into_iter().flatten() {
            erts_munmap(mm, flags, seg, size);
        }
        let now = info(mm);
        for size in [1, 2, 4, 5] {
            assert_eq!(now.sizes[size], base.sizes[size]);
        }
        assert_eq!(now.segs[0], base.segs[0]);
        // `no.free_segs.max`: the most descriptors ever in use.
        assert_eq!(now.segs[1], base.segs[1].max(base.segs[0] + 7));
    }
}

/// `erts_mremap` in the supercarrier: a segment at the top of the superaligned area grows and
/// shrinks in place, moving `sa.top`.
#[test]
fn mmap_supercarrier_resizes_in_place_at_the_area_top() {
    arinsal_vm::nif_test_support::start_nif_test_scheduler();
    let mm = &ERTS_LITERAL_MMAPPER;
    let unit = ERTS_MMAP_SUPERALIGNED_SIZE.max(page_size());
    let flags = ERTS_MMAPFLG_SUPERCARRIER_ONLY | ERTS_MMAPFLG_SUPERALIGNED;
    let base = info(mm);
    let mut size = unit;
    let seg = erts_mmap(mm, flags, &mut size);
    assert!(seg != 0);
    assert_eq!(info(mm).sizes[1], base.sizes[1] + unit);
    let mut grown = unit * 3;
    assert_eq!(erts_mremap(mm, flags, seg, size, &mut grown), seg);
    assert_eq!(grown, unit * 3);
    assert_eq!(info(mm).sizes[1], base.sizes[1] + unit * 3);
    assert_eq!(info(mm).sizes[4], base.sizes[4] + unit * 3);
    erts_munmap(mm, flags, seg, grown);
    assert_eq!(info(mm).sizes[1], base.sizes[1]);
    assert_eq!(info(mm).sizes[4], base.sizes[4]);
}
