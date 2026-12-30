//! Tests of `arinsal_alloc::alloc_util` (erl_alloc_util.c allocator instances), on the runtime
//! of the one VM image.

use arinsal_alloc::alloc_util::*;
use arinsal_test_child::CommandExt;
use proptest::{prop_assert, prop_assert_eq, proptest, test_runner::Config as ProptestConfig};
use similar_asserts::assert_eq;
use std::os::unix::process::ExitStatusExt;

#[test]
fn freeing_a_free_mbc_block_aborts() {
    const CHILD: &str = "ARINSAL_TEST_FREE_MBC_CHILD";
    if std::env::var_os(CHILD).is_some() {
        arinsal_alloc::typed::configure(1, 0);
        let mut allocator = AllocUtil::new(Strategy::Aoff, AllocUtilOptions::default());
        let _before = allocator.alloc(128).unwrap();
        let block = allocator.alloc(128).unwrap();
        let _after = allocator.alloc(128).unwrap();
        allocator.free(block);
        allocator.free(block);
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "alloc_util::freeing_a_free_mbc_block_aborts"])
        .env(CHILD, "1")
        .output_polled()
        .unwrap();
    assert_eq!(output.status.signal(), Some(libc::SIGABRT));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Invalid allocated MBC block header"),
        "{stderr}"
    );
}

#[test]
fn reallocating_a_free_mbc_block_aborts() {
    const CHILD: &str = "ARINSAL_TEST_REALLOC_FREE_MBC_CHILD";
    if std::env::var_os(CHILD).is_some() {
        arinsal_alloc::typed::configure(1, 0);
        let mut allocator = AllocUtil::new(Strategy::Aoff, AllocUtilOptions::default());
        let _before = allocator.alloc(128).unwrap();
        let block = allocator.alloc(128).unwrap();
        let _after = allocator.alloc(128).unwrap();
        allocator.free(block);
        let _result = allocator.realloc(block, 256);
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "alloc_util::reallocating_a_free_mbc_block_aborts",
        ])
        .env(CHILD, "1")
        .output_polled()
        .unwrap();
    assert_eq!(output.status.signal(), Some(libc::SIGABRT));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Invalid allocated MBC block header"),
        "{stderr}"
    );
}

#[test]
fn bf_and_aobf_allocate_and_coalesce() {
    arinsal_alloc::typed::configure(1, 0);
    for s in [
        Strategy::BestFit,
        Strategy::AddressOrderBestFit,
        Strategy::Aoff,
        Strategy::AoffCbf,
        Strategy::AoffCaobf,
        Strategy::GoodFit,
        Strategy::Afit,
    ] {
        let mut a = AllocUtil::new(
            s,
            AllocUtilOptions {
                sbct: 4096,
                smbcs: 8192,
                mmbcs: 8192,
                lmbcs: 8192,
                ..Default::default()
            },
        );
        let x = a.alloc(128).unwrap();
        let y = a.alloc(128).unwrap();
        a.free(x);
        a.free(y);
        a.validate();
        assert_eq!(a.block_count(), 0);
    }
}
/// The carriers of both classes in `allctr->mbcs` and `allctr->sbcs`: all of them, the mseg
/// ones and the sys_alloc ones.
fn carriers(a: &AllocUtil) -> (usize, usize, usize) {
    let info = a.info(false);
    (
        info.mbcs.carriers + info.sbcs.carriers,
        info.mbcs.mseg_alloc_carriers + info.sbcs.mseg_alloc_carriers,
        info.mbcs.sys_alloc_carriers + info.sbcs.sys_alloc_carriers,
    )
}

#[test]
fn sbc_threshold_uses_runtime_option() {
    arinsal_alloc::typed::configure(1, 0);
    let o = AllocUtilOptions {
        sbct: 128,
        ..Default::default()
    };
    let mut a = AllocUtil::new(Strategy::BestFit, o);
    let x = a.alloc(128).unwrap();
    assert_eq!(carriers(&a).0, 1);
    a.validate();
    a.free(x);
    assert_eq!(carriers(&a).0, 0);

    let options = AllocUtilOptions {
        sbct: 128,
        mmsbc: 0,
        ..Default::default()
    };
    let mut fallback = AllocUtil::new(Strategy::BestFit, options);
    let block = fallback.alloc(128).unwrap();
    assert_eq!(carriers(&fallback).2, 1);
    fallback.free(block);
}
#[test]
fn sbc_realloc_obeys_shrink_move_threshold_and_updates_calls() {
    arinsal_alloc::typed::configure(1, 0);
    let options = AllocUtilOptions {
        sbct: 512,
        rsbcmt: 100,
        mmsbc: 0,
        ..Default::default()
    };
    let mut allocator = AllocUtil::new(Strategy::BestFit, options);
    let block = allocator.alloc(600).unwrap();
    let resized = allocator.realloc(block, 300).unwrap();
    assert_eq!(allocator.info(false).calls.sys_realloc, 1);
    assert_eq!(allocator.info(false).sbcs.blocks_no(), 1);
    assert_eq!(allocator.info(false).mbcs.blocks_no(), 0);
    allocator.validate();
    allocator.free(resized);
}
#[test]
fn sbc_mseg_realloc_preserves_payload_and_accounts_resize() {
    arinsal_alloc::typed::configure(1, 0);
    let options = AllocUtilOptions {
        sbct: 512,
        mmsbc: 1,
        ..Default::default()
    };
    let mut allocator = AllocUtil::new(Strategy::BestFit, options);
    let block = allocator.alloc(600).unwrap();
    allocator.write(block, 0, &[0x5a, 0xa5]).unwrap();
    let resized = allocator.realloc(block, 5000).unwrap();
    let mut bytes = [0; 2];
    allocator.read(resized, 0, &mut bytes).unwrap();
    assert_eq!(bytes, [0x5a, 0xa5]);
    assert_eq!(allocator.info(false).calls.mseg_realloc, 1);
    allocator.validate();
    allocator.free(resized);
}
/// A segment that cannot be resized is not a failed `realloc`: the block moves to a carrier from
/// `malloc`, and the segment is freed.
// Port of erts/emulator/beam/erl_alloc_util.c (resize_carrier: "since mseg_realloc() failed"),
// OTP-29.1.1.
#[cfg(target_os = "linux")]
#[test]
fn an_sbc_whose_segment_cannot_be_resized_moves_to_malloc() {
    arinsal_alloc::typed::configure(1, 0);
    let options = AllocUtilOptions {
        sbct: 512,
        mmsbc: 1,
        ..Default::default()
    };
    let mut allocator = AllocUtil::new(Strategy::BestFit, options);
    let block = allocator.alloc(600).unwrap();
    allocator.write(block, 0, &[0x5a, 0xa5]).unwrap();
    let sbcs = |allocator: &AllocUtil| {
        let sbcs = allocator.info(false).sbcs;
        (sbcs.mseg_alloc_carriers, sbcs.sys_alloc_carriers)
    };
    assert_eq!(sbcs(&allocator), (1, 0));
    // The system refuses to resize the mapping, and then to map a new one for it.
    crate::os_faults::refuse_next([1, 1, 0]);
    let resized = allocator.realloc(block, 5_000_000);
    assert_eq!(crate::os_faults::refusals_left(), [0; 3]);
    let resized = resized.unwrap();
    assert_eq!(sbcs(&allocator), (0, 1));
    let calls = allocator.info(false).calls;
    assert_eq!((calls.mseg_realloc, calls.sys_alloc), (1, 1));
    let mut bytes = [0; 2];
    allocator.read(resized, 0, &mut bytes).unwrap();
    assert_eq!(bytes, [0x5a, 0xa5]);
    allocator.validate();
    allocator.free(resized);
    assert_eq!(sbcs(&allocator), (0, 0));
}
#[test]
fn rmbcmt_controls_mbc_shrink_moves() {
    arinsal_alloc::typed::configure(1, 0);
    let options = AllocUtilOptions {
        sbct: 4096,
        smbcs: 16 * 1024,
        mmbcs: 16 * 1024,
        lmbcs: 16 * 1024,
        rmbcmt: 0,
        ..Default::default()
    };
    let mut allocator = AllocUtil::new(Strategy::BestFit, options);
    let large = allocator.alloc(1000).unwrap();
    let hole = allocator.alloc(128).unwrap();
    let _guard = allocator.alloc(1000).unwrap();
    let old_offset = large.id();
    allocator.free(hole);
    let smaller = allocator.realloc(large, 16).unwrap();
    assert_ne!(smaller.id(), old_offset);
    assert_eq!(allocator.info(false).calls.alloc, 3);
    assert_eq!(allocator.info(false).calls.free, 1);
    allocator.validate();
}
#[test]
fn mbc_main_carrier_uses_sys_alloc_then_mseg_limit_applies() {
    arinsal_alloc::typed::configure(1, 0);
    let options = AllocUtilOptions {
        sbct: 64 * 1024,
        mmbcs: 8192,
        smbcs: 8192,
        lmbcs: 8192,
        mmmbc: 1,
        ..Default::default()
    };
    let mut allocator = AllocUtil::new(Strategy::BestFit, options);
    // erts_alcu_start: the main carrier (CFLG_MAIN_CARRIER) exists before the first alloc.
    allocator.initialize_main_carrier();
    let first = allocator.alloc(13_000).unwrap();
    similar_asserts::assert_eq!(carriers(&allocator).2, 1);
    let second = allocator.alloc(13_000).unwrap();
    similar_asserts::assert_eq!(carriers(&allocator).1, 1);
    let third = allocator.alloc(4000).unwrap();
    similar_asserts::assert_eq!(carriers(&allocator).1, 1);
    similar_asserts::assert_eq!(carriers(&allocator).2, 2);
    assert!(allocator.info(false).calls.mseg_alloc >= 1);
    allocator.validate();
    allocator.free(first);
    allocator.free(second);
    allocator.free(third);

    let limited_options = AllocUtilOptions {
        mmmbc: 0,
        ..options
    };
    let mut limited = AllocUtil::new(Strategy::BestFit, limited_options);
    let first = limited.alloc(13_000).unwrap();
    let second = limited.alloc(13_000).unwrap();
    assert_eq!(carriers(&limited).1, 0);
    // create_carrier rounds a sys_alloc MBC up to `sys_alloc_carrier_size` (`+Muycs`, 1 MiB by
    // default; SYS_ALLOC_CARRIER_CEILING), so the second block fits in the first carrier.
    assert_eq!(carriers(&limited).2, 1);
    limited.free(first);
    limited.free(second);
}
#[test]
fn bestfit_uses_smallest_fit_and_aobf_breaks_ties_by_address() {
    arinsal_alloc::typed::configure(1, 0);
    let options = AllocUtilOptions {
        sbct: 4096,
        smbcs: 16 * 1024,
        mmbcs: 16 * 1024,
        lmbcs: 16 * 1024,
        ..Default::default()
    };
    let mut best = AllocUtil::new(Strategy::BestFit, options);
    let large = best.alloc(1000).unwrap();
    let spacer = best.alloc(16).unwrap();
    let small = best.alloc(500).unwrap();
    let _guard = best.alloc(1000).unwrap();
    let small_address = small.id();
    best.free(large);
    best.free(small);
    let chosen = best.alloc(400).unwrap();
    assert_eq!(chosen.id(), small_address);
    best.free(spacer);

    let mut address = AllocUtil::new(Strategy::AddressOrderBestFit, options);
    let lower = address.alloc(500).unwrap();
    let separator = address.alloc(16).unwrap();
    let higher = address.alloc(500).unwrap();
    let _guard = address.alloc(1000).unwrap();
    let lower_address = address.allocation_ptr(lower) as usize;
    address.free(lower);
    address.free(higher);
    let chosen = address.alloc(500).unwrap();
    let chosen_address = address.allocation_ptr(chosen) as usize;
    assert_eq!(chosen_address, lower_address);
    address.free(separator);
    address.validate();
}

#[test]
fn literal_allocator_returns_empty_carriers_to_the_reserved_range() {
    arinsal_alloc::typed::configure(1, 0);
    let (start, size) = arinsal_alloc::mmap::literals_range();
    let end = start + size;
    let options = arinsal_alloc::allocator::allocator("literal_alloc", 1)
        .unwrap()
        .options;
    let mut allocator =
        AllocUtil::new_for_type(Strategy::AddressOrderBestFit, options, "literal_alloc");
    allocator.initialize_main_carrier();

    let first = allocator.alloc(600 * 1024).unwrap();
    let second = allocator.alloc(600 * 1024).unwrap();
    let second_ptr = allocator.allocation_ptr(second) as usize;
    assert!(second_ptr >= start && second_ptr < end);
    similar_asserts::assert_eq!(carriers(&allocator).0, 2);

    allocator.free(second);
    similar_asserts::assert_eq!(carriers(&allocator).0, 1);
    let reused = allocator.alloc(600 * 1024).unwrap();
    similar_asserts::assert_eq!(allocator.allocation_ptr(reused) as usize, second_ptr);
    allocator.free(reused);
    allocator.free(first);
    allocator.validate();
    allocator.stop();
}

#[test]
fn afit_selects_the_largest_block_at_the_free_list_head() {
    arinsal_alloc::typed::configure(1, 0);
    let options = AllocUtilOptions {
        sbct: 32 * 1024,
        smbcs: 16 * 1024,
        mmbcs: 16 * 1024,
        lmbcs: 16 * 1024,
        ..Default::default()
    };
    let mut allocator = AllocUtil::new(Strategy::Afit, options);
    let small = allocator.alloc(128).unwrap();
    let _separator = allocator.alloc(16).unwrap();
    let large = allocator.alloc(1024).unwrap();
    let _separator = allocator.alloc(16).unwrap();
    let _guard = allocator.alloc(14_400).unwrap();
    let large_offset = large.id() as usize;
    allocator.free(small);
    allocator.free(large);
    assert_eq!(allocator.afit_head, large_offset);
    let reused = allocator.alloc(512).unwrap();
    assert_eq!(reused.id() as usize, large_offset);
    assert_eq!(allocator.info(false).mbcs.carriers, 1);
    allocator.validate();
}

#[test]
fn goodfit_searches_the_requested_bucket_then_larger_buckets() {
    arinsal_alloc::typed::configure(1, 0);
    let options = AllocUtilOptions {
        sbct: 32 * 1024,
        smbcs: 64 * 1024,
        mmbcs: 64 * 1024,
        lmbcs: 64 * 1024,
        ..Default::default()
    };
    let mut allocator = AllocUtil::new(Strategy::GoodFit, options);
    let small = allocator.alloc(128).unwrap();
    let _separator = allocator.alloc(16).unwrap();
    let fitting = allocator.alloc(512).unwrap();
    let _separator = allocator.alloc(16).unwrap();
    let _guard = allocator.alloc(1024).unwrap();
    let fitting_offset = fitting.id() as usize;
    allocator.free(small);
    allocator.free(fitting);
    similar_asserts::assert_eq!(
        // UMEMSZ2BLKSZ(400): the payload plus ABLK_HDR_SZ (one word, `erts_alcu_test` op 0x016),
        // already unit aligned and above the goodfit minimum block.
        allocator.choose_free(400 + std::mem::size_of::<usize>()),
        Some(fitting_offset)
    );
    allocator.validate();
}
#[test]
fn payload_bounds_and_realloc() {
    arinsal_alloc::typed::configure(1, 0);
    let mut a = AllocUtil::new(Strategy::AddressOrderBestFit, AllocUtilOptions::default());
    let x = a.alloc(32).unwrap();
    a.write(x, 0, &[1, 2, 3]).unwrap();
    let y = a.realloc(x, 800).unwrap();
    let mut b = [0; 3];
    a.read(y, 0, &mut b).unwrap();
    assert_eq!(b, [1, 2, 3]);
    a.validate();
}
#[test]
fn info_reports_mbc_sbc_and_per_instance_calls() {
    arinsal_alloc::typed::configure(1, 0);
    let options = AllocUtilOptions {
        sbct: 256,
        smbcs: 16 * 1024,
        mmbcs: 16 * 1024,
        lmbcs: 16 * 1024,
        ..Default::default()
    };
    let mut allocator = AllocUtil::new(Strategy::BestFit, options);
    // erts_alcu_start: the main carrier (CFLG_MAIN_CARRIER) exists before the first alloc.
    allocator.initialize_main_carrier();
    let mbc_block = allocator.alloc(32).unwrap();
    let sbc_block = allocator.alloc(512).unwrap();
    let info = allocator.info(false);
    assert_eq!(info.mbcs.blocks_no(), 1);
    assert_eq!(info.sbcs.blocks_no(), 1);
    assert_eq!(info.mbcs.carriers, 1);
    assert_eq!(info.sbcs.carriers, 1);
    assert_eq!(info.calls.alloc, 2);
    allocator.free(mbc_block);
    allocator.free(sbc_block);
    let info = allocator.info(false);
    // The main carrier survives being emptied (erl_alloc_util.c:2791).
    assert_eq!(info.mbcs.carriers, 1);
    assert_eq!(info.sbcs.carriers, 0);
    assert_eq!(info.calls.free, 2);
    let own = info.mbcs.blocks[allocator.stat_ix()];
    assert_eq!((own.curr.no, own.max.no, own.max_ever.no), (0, 1, 1));
    assert_eq!(info.calls.free, 2);
    // erts_alcu_info with `begin_max_period` reports the period's max, then reset_max_values
    // starts a new period at the current values; max_ever stays.
    let info = allocator.info(true);
    assert_eq!(info.mbcs.blocks[allocator.stat_ix()].max.no, 1);
    assert_eq!(info.sbcs.carriers_max, 1);
    let info = allocator.info(false);
    let own = info.mbcs.blocks[allocator.stat_ix()];
    assert_eq!((own.curr.no, own.max.no, own.max_ever.no), (0, 0, 1));
    assert_eq!(
        (info.sbcs.carriers_max, info.sbcs.carriers_max_ever),
        (0, 1)
    );
    assert_eq!(info.mbcs.carriers_max, 1);
}

#[test]
fn erl_eheap_defaults_match() {
    let d = AllocUtilOptions::default();
    assert_eq!(
        (
            d.sbct, d.asbcst, d.rsbcst, d.rsbcmt, d.rmbcmt, d.mmbcs, d.mmmbc, d.mmsbc, d.smbcs,
            d.lmbcs, d.mbcgs
        ),
        (
            524288,
            4145152,
            50,
            80,
            50,
            131072,
            usize::MAX,
            256,
            262144,
            5242880,
            10
        )
    );
    assert_eq!(
        (d.acful, d.acul, d.acnl, d.acfml, d.cpool),
        (0, 0, 0, 0, None)
    );
}

#[test]
fn aoff_block_orders_follow_the_strategy() {
    arinsal_alloc::typed::configure(1, 0);
    for (strategy, best_fit_block) in [
        (Strategy::Aoff, false),
        (Strategy::AoffCbf, true),
        (Strategy::AoffCaobf, true),
    ] {
        let mut allocator = AllocUtil::new(strategy, AllocUtilOptions::default());
        let large = allocator.alloc(200).unwrap();
        let _fence_a = allocator.alloc(32).unwrap();
        let small = allocator.alloc(100).unwrap();
        let _fence_b = allocator.alloc(32).unwrap();
        allocator.free(large);
        allocator.free(small);
        let picked = allocator.alloc(90).unwrap();
        let expected = if best_fit_block { small } else { large };
        assert_eq!(picked.id(), expected.id(), "{strategy:?}");
        allocator.validate();
    }
}

#[test]
#[ignore = "timing: cargo test --release -p arinsal_alloc fragment_cycle_bench -- --ignored --nocapture"]
fn fragment_cycle_bench() {
    arinsal_alloc::typed::configure(1, 0);
    for strategy in [Strategy::AoffCbf, Strategy::Aoff] {
        let mut allocator = AllocUtil::new(strategy, AllocUtilOptions::default());
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let background: Vec<Allocation> = (0..2000)
            .map(|_| allocator.alloc(16 + (next() % 20) as usize * 16).unwrap())
            .collect();
        for allocation in background.iter().step_by(2) {
            allocator.free(*allocation);
        }
        let cycles: usize = std::env::var("FRAG_CYCLES")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(20_000);
        let mut fragments = Vec::with_capacity(32);
        let started = std::time::Instant::now();
        for _ in 0..cycles {
            for _ in 0..26 {
                fragments.push(allocator.alloc(8 + (next() % 12) as usize * 8).unwrap());
            }
            for allocation in fragments.drain(..) {
                allocator.free(allocation);
            }
        }
        let nanos = started.elapsed().as_nanos() as f64;
        eprintln!(
            "{strategy:?}: {:.1} ns per alloc+free pair",
            nanos / (cycles as f64 * 26.0)
        );
    }
}

#[test]
fn randomized_operations_preserve_allocator_invariants() {
    arinsal_alloc::typed::configure(1, 0);
    proptest!(ProptestConfig::with_cases(96), |(ops in proptest::collection::vec((0u8..3, 1u16..2048), 1..120))| {
        for strategy in [
            Strategy::BestFit,
            Strategy::AddressOrderBestFit,
            Strategy::Aoff,
            Strategy::AoffCbf,
            Strategy::AoffCaobf,
            Strategy::GoodFit,
            Strategy::Afit,
        ] {
            let mut allocator = AllocUtil::new(
                strategy,
                AllocUtilOptions { sbct: 4096, smbcs: 16 * 1024, mmbcs: 16 * 1024, lmbcs: 64 * 1024, ..Default::default() },
            );
            let mut live: Vec<Option<Allocation>> = Vec::new();
            for (operation_index, (op, raw_size)) in ops.iter().enumerate() {
                let size = usize::from(*raw_size);
                match *op {
                    0 | 1 if live.iter().any(Option::is_none) || live.is_empty() => {
                        let allocation = allocator.alloc(size).unwrap();
                        if let Some(slot) = live.iter_mut().find(|slot| slot.is_none()) { *slot = Some(allocation); }
                        else { live.push(Some(allocation)); }
                    }
                    0 => {
                        let index = usize::from(*raw_size) % live.len();
                        if let Some(allocation) = live[index].take() { allocator.free(allocation); }
                    }
                    1 => {
                        let index = usize::from(*raw_size) % live.len();
                        if let Some(allocation) = live[index] {
                            let resized = allocator.realloc(allocation, size);
                            prop_assert!(
                                resized.is_ok(),
                                "realloc failed: strategy={strategy:?}, op_index={operation_index}, size={size}, allocation={allocation:?}, error={:?}",
                                resized.as_ref().err(),
                            );
                            live[index] = Some(resized.unwrap());
                        }
                    }
                    _ => {
                        let allocation = allocator.alloc(size).unwrap();
                        live.push(Some(allocation));
                    }
                }
                allocator.validate();
                prop_assert_eq!(allocator.block_count(), live.iter().filter(|a| a.is_some()).count());
            }
        }
    });
}

/// Deep trees: thousands of live blocks force rotations and recolors in the aoff and
/// bestfit trees, which the short proptest sequences rarely reach.
#[test]
fn many_blocks_keep_tree_invariants_for_tree_strategies() {
    arinsal_alloc::typed::configure(1, 0);
    for strategy in [
        Strategy::BestFit,
        Strategy::AddressOrderBestFit,
        Strategy::Aoff,
        Strategy::AoffCbf,
        Strategy::AoffCaobf,
    ] {
        let mut allocator = AllocUtil::new(
            strategy,
            AllocUtilOptions {
                sbct: 64 * 1024,
                smbcs: 256 * 1024,
                mmbcs: 256 * 1024,
                lmbcs: 1024 * 1024,
                ..Default::default()
            },
        );
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut live: Vec<Allocation> = Vec::new();
        for step in 0..3000 {
            let roll = next() % 100;
            if roll < 55 || live.is_empty() {
                let size = 8 + (next() % 700) as usize;
                live.push(allocator.alloc(size).unwrap());
            } else {
                let index = (next() % live.len() as u64) as usize;
                allocator.free(live.swap_remove(index));
            }
            if step % 25 == 0 {
                allocator.validate();
            }
        }
        for allocation in live {
            allocator.free(allocation);
        }
        allocator.validate();
    }
}

#[test]
fn otp_default_thresholds_are_read_from_erl() {
    let eval = "[{instance,0,Info}|_] = erlang:system_info({allocator,eheap_alloc}), O = proplists:get_value(options,Info), io:format(\"~p ~p ~p ~p ~p ~p ~p ~p ~p ~p ~p ~p ~p ~p ~p ~p\", [proplists:get_value(sbct,O),proplists:get_value(asbcst,O),proplists:get_value(rsbcst,O),proplists:get_value(rsbcmt,O),proplists:get_value(rmbcmt,O),proplists:get_value(mmbcs,O),proplists:get_value(mmmbc,O),proplists:get_value(mmsbc,O),proplists:get_value(smbcs,O),proplists:get_value(lmbcs,O),proplists:get_value(mbcgs,O),proplists:get_value(acful,O),proplists:get_value(acul,O),proplists:get_value(acnl,O),proplists:get_value(acfml,O),proplists:get_value(cp,O)]), halt().";
    let output = std::process::Command::new("erl")
        .args(["-noshell", "-eval", eval])
        .output_polled();
    let Ok(output) = output else {
        eprintln!("skipping OTP allocator defaults check: erl is not installed");
        return;
    };
    assert!(
        output.status.success(),
        "erl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!(
            "524288 4145152 50 80 50 131072 {} 256 262144 5242880 10 0 0 0 0 undefined",
            usize::MAX
        )
    );
}

#[test]
fn ets_alloc_block_sizes_match_erl_differential() {
    arinsal_alloc::typed::configure(1, 0);
    let eval = "\
RowBytes = fun(TupleFn) -> \
T = ets:new(t, [ordered_set]), \
[ets:insert(T, TupleFn(K)) || K <- lists:seq(1, 1000)], \
B1 = erlang:memory(ets), \
[ets:insert(T, TupleFn(K)) || K <- lists:seq(1001, 2000)], \
B2 = erlang:memory(ets), \
ets:delete(T), \
(B2 - B1) div 1000 \
end, \
io:format(\"~p ~p ~p ~p\", [ \
RowBytes(fun(K) -> {K} end), \
RowBytes(fun(K) -> {K, a} end), \
RowBytes(fun(K) -> {K, a, b} end), \
RowBytes(fun(K) -> {K, a, b, c} end) \
]), \
erlang:halt(0).";
    let output = std::process::Command::new("erl")
        .args(["-noshell", "-eval", eval])
        .output_polled();
    let Ok(output) = output else {
        eprintln!("skipping differential block-size check: erl is not installed");
        return;
    };
    assert!(
        output.status.success(),
        "erl failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let erl_sizes: Vec<usize> = String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .map(|tok| tok.parse::<usize>().expect("integer bytes/row"))
        .collect();
    // DbTreeTerm payload before ABLK_HDR_SZ: 5 header words + (arity + 1) tuple words.
    let arinsal_sizes: Vec<usize> = [7, 8, 9, 10]
        .into_iter()
        .map(|words| {
            let payload_bytes = words * std::mem::size_of::<usize>();
            let mut alloc = AllocUtil::new(Strategy::AoffCbf, AllocUtilOptions::default());
            let before = alloc.current_size().blocks;
            let handle = alloc.alloc(payload_bytes).unwrap();
            let delta = alloc.current_size().blocks - before;
            alloc.free(handle);
            delta
        })
        .collect();
    similar_asserts::assert_eq!(arinsal_sizes, erl_sizes);
    similar_asserts::assert_eq!(arinsal_sizes, vec![64, 72, 80, 88]);
}

/// `erts_alcu_test` ops of allocator_test.h (alloc_SUITE_data).
const BLK_SZ: usize = 0x000;
const UMEM2BLK: usize = 0x005;
const BLK2UMEM: usize = 0x006;
const IS_SBC_BLK: usize = 0x008;
const SBC2BLK: usize = 0x00c;
const BLK_TO_SBC: usize = 0x00d;
const MBC_TO_FIRST_BLK: usize = 0x00e;
const FIRST_BLK_TO_MBC: usize = 0x00f;
const MBC_LIST_FIRST: usize = 0x010;
const SBC_LIST_FIRST: usize = 0x012;
const ABLK_HDR_SZ: usize = 0x016;
const MIN_BLOCK_SIZE: usize = 0x017;
const IS_MBC_FIRST_BLK: usize = 0x01a;
const UNIT_SZ: usize = 0x01b;
const BLK_TO_MBC: usize = 0x01c;
/// `erts_aoffalc_test` ops of allocator_test.h.
const IS_AOBF: usize = 0x500;
const RBT_ROOT: usize = 0x501;
const IS_CBF: usize = 0x50a;

/// The block of a live allocation (`UMEM2BLK`).
fn blk_of(allocation: Allocation) -> usize {
    erts_alcu_test(UMEM2BLK, allocation.payload_address(), 0)
}

#[test]
fn otp_header_layout_matches_arm64_abi() {
    arinsal_alloc::typed::configure(1, 0);
    const WORD: usize = std::mem::size_of::<usize>();
    assert_eq!(erts_alcu_test(ABLK_HDR_SZ, 0, 0), WORD);
    assert_eq!(erts_alcu_test(UNIT_SZ, 0, 0), 8);
    let options = AllocUtilOptions {
        sbct: 1 << 20,
        mmbcs: 1 << 20,
        smbcs: 1 << 20,
        lmbcs: 1 << 20,
        ..Default::default()
    };
    // min_block_size: sizeof(GFFreeBlock_t)/(AFFreeBlock_t) 4 words, RBTree_t 6 words,
    // RBTreeList_t/AOFF_RBTree_t 7 words, plus the footer; MBC_HEADER_SIZE with the aoff
    // carrier tree node and block root. `cpool.blocks` and `cpool.blocks_size` hold
    // `ERTS_ALC_A_COUNT` (12, `sys_alloc` included) words each.
    //
    // Beyond OTP, behind its 440 bytes: the state and the two links of an aoff carrier in the list
    // of those that the next look for free pages visits (docs/runtime/resident-memory.md).
    const LOOK_LIST: usize = 3 * WORD;
    for (strategy, min_block, mbc_header) in [
        (Strategy::GoodFit, 40, 368),
        (Strategy::Afit, 40, 368),
        (Strategy::AddressOrderBestFit, 56, 368),
        (Strategy::BestFit, 64, 368),
        (Strategy::AoffCbf, 64, 440 + LOOK_LIST),
    ] {
        let mut a = AllocUtil::new(strategy, options);
        let allctr = a.owner_address();
        assert_eq!(
            erts_alcu_test(MIN_BLOCK_SIZE, allctr, 0),
            min_block,
            "{strategy:?}"
        );
        let first = a.alloc(64).unwrap();
        let blk = blk_of(first);
        assert_eq!(erts_alcu_test(BLK2UMEM, blk, 0), first.payload_address());
        let crr = erts_alcu_test(MBC_LIST_FIRST, allctr, 0);
        assert_eq!(blk - crr, mbc_header, "{strategy:?}");
        assert_eq!(erts_alcu_test(MBC_TO_FIRST_BLK, allctr, crr), blk);
        assert_eq!(erts_alcu_test(FIRST_BLK_TO_MBC, allctr, blk), crr);
        assert_eq!(erts_alcu_test(IS_MBC_FIRST_BLK, allctr, blk), 1);
        assert_eq!(erts_alcu_test(BLK_TO_MBC, blk, 0), crr);
        a.free(first);
        a.validate();
    }
    // SBC_HEADER_SIZE: UNIT_CEILING(offsetof(Carrier_t, cpool) + ABLK_HDR_SZ) - ABLK_HDR_SZ.
    let mut a = AllocUtil::new(
        Strategy::BestFit,
        AllocUtilOptions {
            sbct: 4096,
            ..Default::default()
        },
    );
    let sbc = a.alloc(8192).unwrap();
    let blk = blk_of(sbc);
    let crr = erts_alcu_test(SBC_LIST_FIRST, a.owner_address(), 0);
    assert_eq!(erts_alcu_test(IS_SBC_BLK, blk, 0), 1);
    assert_eq!(blk - crr, 32);
    assert_eq!(erts_alcu_test(SBC2BLK, a.owner_address(), crr), blk);
    assert_eq!(erts_alcu_test(BLK_TO_SBC, 0, blk), crr);
    a.free(sbc);
    // UMEMSZ2BLKSZ with and without the allocation tag (BLK_ATAG_SZ, two words).
    for (atags, size, block) in [(0, 200_032, 200_040), (1, 200_032, 200_056), (1, 16, 64)] {
        let mut a = AllocUtil::new(Strategy::BestFit, AllocUtilOptions { atags, ..options });
        let allocation = a.alloc(size).unwrap();
        assert_eq!(erts_alcu_test(BLK_SZ, blk_of(allocation), 0), block);
        a.free(allocation);
    }
}

#[test]
fn aoff_carrier_header_holds_block_root_and_order() {
    arinsal_alloc::typed::configure(1, 0);
    for (strategy, aobf, bf) in [
        (Strategy::Aoff, 0, 0),
        (Strategy::AoffCaobf, 1, 0),
        (Strategy::AoffCbf, 0, 1),
    ] {
        let mut a = AllocUtil::new(strategy, AllocUtilOptions::default());
        let allctr = a.owner_address();
        let first = a.alloc(64).unwrap();
        let second = a.alloc(64).unwrap();
        assert_eq!(erts_aoffalc_test(IS_AOBF, allctr, 0), aobf, "{strategy:?}");
        assert_eq!(erts_aoffalc_test(IS_CBF, allctr, 0), bf, "{strategy:?}");
        // The carrier holding a free block of 64 bytes has a non-empty block tree.
        assert_ne!(erts_aoffalc_test(RBT_ROOT, allctr, 64), 0);
        a.free(first);
        a.free(second);
        a.validate();
    }
}
