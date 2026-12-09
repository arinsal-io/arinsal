//! Tests of `arinsal_alloc::mseg` (erl_mseg.h segment allocator).

use arinsal_alloc::mseg::*;
use arinsal_alloc::raw::page_size;
use arinsal_test_child::CommandExt;
use arinsal_vm::nif_test_support::run_on_scheduler;
use proptest::prelude::*;

#[test]
fn defaults_match_header() {
    assert_eq!(
        CacheConfig::default(),
        CacheConfig {
            absolute_bad_fit: 4_194_304,
            relative_bad_fit: 20,
            max_cache_size: 10
        }
    );
}
#[test]
fn runtime_defaults_match_erl() {
    let output = std::process::Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~p\", [erlang:system_info({allocator,mseg_alloc})]), halt().",
        ])
        .output_polled()
        .expect("erl must be installed per task environment");
    let output = String::from_utf8_lossy(&output.stdout);
    assert!(output.contains("{amcbf,4194304}"), "{output}");
    assert!(output.contains("{rmcbf,20}"), "{output}");
    assert!(output.contains("{mcs,10}"), "{output}");
}
/// `ErtsMsegOpt_t` selecting the calling scheduler's instance.
const SS: ErtsMsegOpt = ErtsMsegOpt {
    sched_spec: true,
    ..ERTS_MSEG_DEFAULT_OPT
};
const SS_NO_CACHE: ErtsMsegOpt = ErtsMsegOpt { cache: false, ..SS };

/// `f` on scheduler 1 with its mseg instance (1) and instance 0 emptied of cached segments.
fn on_instance_1(f: impl FnOnce() + Send + 'static) {
    run_on_scheduler(1, move || {
        erts_mseg_clear_cache();
        f();
    });
}

fn alloc(size: usize, flags: u32, opt: &ErtsMsegOpt) -> (usize, usize) {
    let mut size = size;
    let seg = erts_mseg_alloc_opt(&mut size, flags, opt);
    assert_ne!(seg, 0);
    (seg, size)
}

#[test]
fn info_options_match_erl_defaults() {
    run_on_scheduler(1, || {
        assert_eq!(erts_mseg_info_options(0), CacheConfig::default());
        assert_eq!(erts_mseg_info(1, false).config, CacheConfig::default());
    });
}

#[test]
fn mseg_cache_hit_counts() {
    on_instance_1(|| {
        let base = erts_mseg_info(1, false);
        let (seg, size) = alloc(4096, ERTS_MSEG_FLG_NONE, &SS);
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS);
        let (seg, size) = alloc(4096, ERTS_MSEG_FLG_NONE, &SS);
        assert_eq!(
            erts_mseg_info(1, false).status.cache_hits,
            base.status.cache_hits + 1
        );
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
    });
}

#[test]
fn mseg_cache_capacity_obeys_mcs() {
    on_instance_1(|| {
        let mcs = erts_mseg_info_options(0).max_cache_size;
        let segments: Vec<_> = (0..mcs + 2)
            .map(|_| alloc(page_size(), ERTS_MSEG_FLG_NONE, &SS))
            .collect();
        for (seg, size) in segments {
            erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS);
        }
        assert_eq!(erts_mseg_info(1, false).status.cached_segments, mcs);
        erts_mseg_clear_cache();
        assert_eq!(erts_mseg_info(1, false).status.cached_segments, 0);
    });
}

#[test]
fn mseg_check_cache_drops_one() {
    on_instance_1(|| {
        let (seg, size) = alloc(4096, ERTS_MSEG_FLG_NONE, &SS);
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS);
        assert_eq!(erts_mseg_info(1, false).status.cached_segments, 1);
        erts_mseg_cache_check();
        assert_eq!(erts_mseg_info(1, false).status.cached_segments, 0);
    });
}

#[test]
fn mseg_instance_counters_are_separate() {
    on_instance_1(|| {
        let one = erts_mseg_info(1, false);
        let (seg, size) = alloc(4096, ERTS_MSEG_FLG_NONE, &SS);
        assert_eq!(
            erts_mseg_info(1, false).calls.alloc.count,
            one.calls.alloc.count + 1
        );
        assert_eq!(
            erts_mseg_info(1, false).status.segments_current,
            one.status.segments_current + 1
        );
        assert_eq!(erts_mseg_no(&SS), one.status.segments_current + 1);
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
    });
}

#[test]
fn mseg_sizes_track_realloc() {
    on_instance_1(|| {
        let base = erts_mseg_info(1, false).status.size_current;
        let (seg, size) = alloc(4096, ERTS_MSEG_FLG_NONE, &SS);
        let mut new_size = 8192;
        let seg = erts_mseg_realloc_opt(seg, size, &mut new_size, ERTS_MSEG_FLG_NONE, &SS);
        assert_ne!(seg, 0);
        assert_eq!(
            erts_mseg_info(1, false).status.size_current,
            base + new_size
        );
        erts_mseg_dealloc_opt(seg, new_size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
        assert_eq!(erts_mseg_info(1, false).status.size_current, base);
    });
}

#[test]
fn mseg_calls_and_watermark_report() {
    on_instance_1(|| {
        let base = erts_mseg_info(1, false);
        let (seg, size) = alloc(1, ERTS_MSEG_FLG_NONE, &SS);
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS);
        let i = erts_mseg_info(1, false);
        assert_eq!(i.calls.alloc.count, base.calls.alloc.count + 1);
        assert_eq!(i.calls.dealloc.count, base.calls.dealloc.count + 1);
        assert!(i.status.segments_watermark > 0);
    });
}

#[test]
fn mseg_zero_realloc_frees() {
    on_instance_1(|| {
        let base = erts_mseg_info(1, false);
        let (seg, size) = alloc(4096, ERTS_MSEG_FLG_NONE, &SS);
        let mut new_size = 0;
        assert_eq!(
            erts_mseg_realloc_opt(seg, size, &mut new_size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE),
            0
        );
        let i = erts_mseg_info(1, false);
        assert_eq!(i.status.segments_current, base.status.segments_current);
        // mseg_realloc undoes the dealloc count of its mseg_dealloc (DEC_CC).
        assert_eq!(i.calls.dealloc.count, base.calls.dealloc.count);
    });
}

#[test]
fn powered_cache_reuses_aligned_segment() {
    on_instance_1(|| {
        let base = erts_mseg_info(1, false);
        let (seg, size) = alloc(1, ERTS_MSEG_FLG_2POW, &SS);
        assert_eq!(seg % erts_mseg_unit_size(), 0);
        assert_eq!(size, erts_mseg_unit_size());
        erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_2POW, &SS);
        let (again, size) = alloc(1, ERTS_MSEG_FLG_2POW, &SS);
        assert_eq!(again, seg);
        assert_eq!(
            erts_mseg_info(1, false).status.cache_hits,
            base.status.cache_hits + 1
        );
        erts_mseg_dealloc_opt(again, size, ERTS_MSEG_FLG_2POW, &SS_NO_CACHE);
    });
}

#[test]
fn realloc_respects_preserve_and_shrink_thresholds() {
    on_instance_1(|| {
        let page = page_size();
        let base = erts_mseg_info(1, false);
        let (seg, size) = alloc(4 * page, ERTS_MSEG_FLG_NONE, &SS);
        let shrink_opt = ErtsMsegOpt {
            abs_shrink_th: 4 * page,
            rel_shrink_th: 100,
            ..SS
        };
        let mut new_size = 2 * page;
        let seg = erts_mseg_realloc_opt(seg, size, &mut new_size, ERTS_MSEG_FLG_NONE, &shrink_opt);
        assert_ne!(seg, 0);
        assert_eq!(new_size, 4 * page);
        let no_preserv = ErtsMsegOpt {
            preserv: false,
            cache: false,
            ..SS
        };
        let old_size = new_size;
        new_size = 8 * page;
        let seg = erts_mseg_realloc_opt(
            seg,
            old_size,
            &mut new_size,
            ERTS_MSEG_FLG_NONE,
            &no_preserv,
        );
        assert_ne!(seg, 0);
        assert_eq!(new_size, 8 * page);
        let info = erts_mseg_info(1, false);
        // The !preserv grow runs mseg_dealloc + mseg_alloc, both counted (erl_mseg.c).
        assert_eq!(info.calls.alloc.count, base.calls.alloc.count + 2);
        assert_eq!(info.calls.dealloc.count, base.calls.dealloc.count + 1);
        assert_eq!(info.calls.realloc.count, base.calls.realloc.count + 2);
        erts_mseg_dealloc_opt(seg, new_size, ERTS_MSEG_FLG_NONE, &SS_NO_CACHE);
    });
}

#[test]
fn cache_policy_matches_fifo_model() {
    on_instance_1(|| {
        let mcs = erts_mseg_info_options(0).max_cache_size;
        let mut runner = proptest::test_runner::TestRunner::default();
        runner
            .run(&prop::collection::vec(1u16..32, 1..40), |sizes| {
                erts_mseg_clear_cache();
                let segments: Vec<_> = sizes
                    .iter()
                    .map(|size| alloc(*size as usize * page_size(), ERTS_MSEG_FLG_NONE, &SS))
                    .collect();
                let mut model_count = 0usize;
                for (seg, size) in segments {
                    erts_mseg_dealloc_opt(seg, size, ERTS_MSEG_FLG_NONE, &SS);
                    model_count = (model_count + 1).min(mcs);
                    prop_assert_eq!(erts_mseg_info(1, false).status.cached_segments, model_count);
                }
                Ok(())
            })
            .unwrap();
        erts_mseg_clear_cache();
    });
}

/// `erts_mseg_test` ops 0x400-0x406 on instance 0, as alloc_SUITE's `allocator_test.h` uses them.
#[test]
fn mseg_test_ops_follow_erl_mseg_c() {
    run_on_scheduler(1, || {
        assert_eq!(erts_mseg_test(0x400, 0, 0, 0), 1);
        let mut size: u64 = 1;
        let seg = erts_mseg_test(0x401, &raw mut size as usize, 0, 0);
        assert_ne!(seg, 0);
        assert_eq!(size as usize, page_size());
        let mut new_size: u64 = 3 * page_size() as u64;
        let seg = erts_mseg_test(0x403, seg, size as usize, &raw mut new_size as usize);
        assert_ne!(seg, 0);
        assert_eq!(new_size as usize, 3 * page_size());
        erts_mseg_test(0x402, seg, new_size as usize, 0);
        assert!(erts_mseg_test(0x406, 0, 0, 0) >= 1);
        erts_mseg_test(0x404, 0, 0, 0);
        assert_eq!(erts_mseg_test(0x406, 0, 0, 0), 0);
    });
}

/// Whether `address` lies in a live mapping: `mincore` fails with `ENOMEM` on an unmapped page.
fn mapped(address: *mut u8) -> bool {
    let mut residency = [0u8; 1];
    // SAFETY: `mincore` only writes the residency byte of the one page it is asked about, and
    // reports an unmapped page as an error instead of touching it.
    let result =
        unsafe { libc::mincore(address.cast(), page_size(), residency.as_mut_ptr().cast()) };
    result == 0
}

/// `erts_mseg_cache_check` on a scheduler's instance destroys the oldest cached segment of the
/// smallest powered cache class first, then of the unpowered class (erl_mseg.c
/// `mseg_check_cache`).
#[test]
fn mseg_check_cache_evicts_oldest_in_smallest_powered_class_first() {
    on_instance_1(|| {
        let base = erts_mseg_info(1, false);
        assert_eq!(base.status.cached_segments, 0);
        let small = erts_mseg_unit_size();
        let segments = [
            (
                alloc(small * 2, ERTS_MSEG_FLG_2POW, &SS),
                ERTS_MSEG_FLG_2POW,
            ),
            (alloc(small, ERTS_MSEG_FLG_2POW, &SS), ERTS_MSEG_FLG_2POW),
            (alloc(small, ERTS_MSEG_FLG_2POW, &SS), ERTS_MSEG_FLG_2POW),
            (alloc(small, ERTS_MSEG_FLG_NONE, &SS), ERTS_MSEG_FLG_NONE),
        ];
        let addresses = segments.map(|((seg, _), _)| seg as *mut u8);
        for ((seg, size), flags) in segments {
            erts_mseg_dealloc_opt(seg, size, flags, &SS);
        }
        assert_eq!(erts_mseg_info(1, false).status.cached_segments, 4);
        let mut evicted = Vec::new();
        for victim in [addresses[1], addresses[2], addresses[0], addresses[3]] {
            erts_mseg_cache_check();
            evicted.push(victim);
            for address in addresses {
                assert_eq!(mapped(address), !evicted.contains(&address));
            }
        }
        let info = erts_mseg_info(1, false);
        assert_eq!(info.calls.destroy.count, base.calls.destroy.count + 4);
        assert_eq!(info.status.cached_segments, 0);
    });
}
