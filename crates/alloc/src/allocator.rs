//! ERTS allocator registry and per-instance defaults.
// Port of erts/emulator/beam/erl_alloc.c, OTP-29.1.1.

use crate::alloc_util::{AllocUtilOptions, Strategy};

// Port of erts/emulator/utils/make_alloc_types (allocator numbers), OTP-29.1.1.
pub(crate) const ERTS_ALC_A_TEMPORARY: usize = 2;
const ERTS_ALC_A_SHORT_LIVED: usize = 3;
const ERTS_ALC_A_STANDARD: usize = 4;
const ERTS_ALC_A_LONG_LIVED: usize = 5;
const ERTS_ALC_A_EHEAP: usize = 6;
const ERTS_ALC_A_ETS: usize = 7;
pub(crate) const ERTS_ALC_A_FIXED_SIZE: usize = 8;
const ERTS_ALC_A_LITERAL: usize = 9;
const ERTS_ALC_A_BINARY: usize = 10;
const ERTS_ALC_A_DRIVER: usize = 11;
const ERTS_ALC_A_TEST: usize = 12;

/// Default options for one OTP allocator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AllocatorSpec {
    /// `AllctrInit_t.alloc_no` from `erl_alloc.types`.
    pub(crate) alloc_no: usize,
    /// Public allocator name used by `system_info/1`.
    pub name: &'static str,
    /// Prefix used by allocator block records.
    pub prefix: &'static str,
    /// Whether allocation is enabled by default.
    pub enabled: bool,
    /// Whether the allocator owns scheduler-local instances.
    pub thread_specific: bool,
    /// Strategy used by allocator operations.
    pub strategy: Strategy,
    /// Strategy of the shared instance 0 (used by dirty and auxiliary threads); erts gives
    /// `temp_alloc` goodfit there and the scheduler instances afit.
    pub global_strategy: Strategy,
    /// Strategy atom exposed through the `as` option.
    pub strategy_name: &'static str,
    /// Allocation origin tags mode: `0` = off, `1` = `true`, `2` = `code` (`AllctrInit_t.atags`).
    pub atags: u8,
    /// Allocator carrier settings.
    pub options: AllocUtilOptions,
}

/// Names returned by OTP's `system_info(alloc_util_allocators)`.
pub const ALLOC_UTIL_ALLOCATORS: &[&str] = &[
    "temp_alloc",
    "sl_alloc",
    "std_alloc",
    "ll_alloc",
    "eheap_alloc",
    "ets_alloc",
    "fix_alloc",
    "literal_alloc",
    "binary_alloc",
    "driver_alloc",
];

/// Return the OTP 29.1.1 allocator defaults for the configured scheduler count.
pub fn defaults(schedulers: usize) -> Vec<AllocatorSpec> {
    initial_specs()
        .into_iter()
        .filter(|spec| spec.enabled)
        .map(|mut spec| {
            spec.adjust(schedulers);
            spec
        })
        .collect()
}

// Port of erl_alloc.c (set_default_*_alloc_opts) and erl_alloc_util.h
// (ERTS_DEFAULT_ALLCTR_INIT), OTP-29.1.1.
pub(crate) fn initial_specs() -> [AllocatorSpec; 11] {
    let make = |alloc_no, name, prefix, strategy, atags, mmbcs, cpool, acul| {
        let options = AllocUtilOptions {
            rsbcst: 20,
            mmbcs,
            lmbcs: 10 * 1024 * 1024,
            smbcs: 1024 * 1024,
            acnl: 1000,
            acul,
            cpool,
            atags,
            ..AllocUtilOptions::default()
        };
        AllocatorSpec {
            alloc_no,
            name,
            prefix,
            enabled: true,
            thread_specific: true,
            strategy,
            global_strategy: strategy,
            strategy_name: strategy_name(strategy),
            atags,
            options,
        }
    };

    let mut temp = make(
        ERTS_ALC_A_TEMPORARY,
        "temp_alloc",
        "temp_",
        Strategy::Afit,
        0,
        128 * 1024,
        None,
        0,
    );
    // Port of erts/emulator/beam/erl_alloc.c (temp_alloc init): afit per scheduler, goodfit global.
    temp.global_strategy = Strategy::GoodFit;
    temp.options.rsbcst = 90;
    temp.options.rmbcmt = 100;

    let mut sl = make(
        ERTS_ALC_A_SHORT_LIVED,
        "sl_alloc",
        "sl_",
        Strategy::GoodFit,
        0,
        128 * 1024,
        Some('S'),
        60,
    );
    sl.options.rsbcst = 80;

    let std = make(
        ERTS_ALC_A_STANDARD,
        "std_alloc",
        "std_",
        Strategy::BestFit,
        0,
        128 * 1024,
        Some('D'),
        60,
    );

    let mut ll = make(
        ERTS_ALC_A_LONG_LIVED,
        "ll_alloc",
        "ll_",
        Strategy::AddressOrderBestFit,
        0,
        2 * 1024 * 1024,
        Some('L'),
        85,
    );
    ll.thread_specific = false;
    ll.options.sbct = usize::MAX;
    ll.options.asbcst = 0;
    ll.options.rsbcst = 0;
    ll.options.rsbcmt = 0;
    ll.options.rmbcmt = 0;
    ll.options.mmsbc = 0;

    let mut eheap = make(
        ERTS_ALC_A_EHEAP,
        "eheap_alloc",
        "eheap_",
        Strategy::GoodFit,
        0,
        512 * 1024,
        Some('H'),
        45,
    );
    eheap.options.rsbcst = 50;

    let ets = make(
        ERTS_ALC_A_ETS,
        "ets_alloc",
        "ets_",
        Strategy::BestFit,
        0,
        128 * 1024,
        Some('E'),
        60,
    );

    let fix = make(
        ERTS_ALC_A_FIXED_SIZE,
        "fix_alloc",
        "fix_",
        Strategy::AddressOrderBestFit,
        0,
        128 * 1024,
        Some('F'),
        60,
    );

    let mut literal = make(
        ERTS_ALC_A_LITERAL,
        "literal_alloc",
        "literal_",
        Strategy::AddressOrderBestFit,
        0,
        1024 * 1024,
        None,
        0,
    );
    literal.thread_specific = false;
    literal.options.sbct = usize::MAX;
    literal.options.asbcst = 0;
    literal.options.rsbcst = 0;
    literal.options.rsbcmt = 0;
    literal.options.rmbcmt = 0;
    literal.options.mmsbc = 0;

    let binary = make(
        ERTS_ALC_A_BINARY,
        "binary_alloc",
        "binary_",
        Strategy::BestFit,
        1,
        128 * 1024,
        Some('B'),
        60,
    );

    let driver = make(
        ERTS_ALC_A_DRIVER,
        "driver_alloc",
        "driver_",
        Strategy::BestFit,
        1,
        128 * 1024,
        Some('R'),
        60,
    );

    let mut test = make(
        ERTS_ALC_A_TEST,
        "test_alloc",
        "test_",
        Strategy::AoffCbf,
        1,
        0,
        Some('Z'),
        60,
    );
    test.enabled = false;
    test.options.sbct = crate::raw::ERTS_MMAP_SUPERALIGNED_SIZE;
    test.options.smbcs = test.options.sbct;
    test.options.lmbcs = test.options.sbct;

    [
        temp, sl, std, ll, eheap, ets, fix, literal, binary, driver, test,
    ]
}

impl AllocatorSpec {
    // Port of erl_alloc.c (adjust_carrier_migration_support, adjust_tpref), OTP-29.1.1.
    pub(crate) fn adjust(&mut self, schedulers: usize) {
        if self.alloc_no != ERTS_ALC_A_TEST && self.options.acul != 0 {
            self.thread_specific = true;
            if !matches!(
                self.strategy,
                Strategy::Aoff | Strategy::AoffCbf | Strategy::AoffCaobf
            ) {
                self.strategy = Strategy::AoffCbf;
            }
        }
        if self.alloc_no != ERTS_ALC_A_TEST {
            self.options.acful = self.options.acful.min(self.options.acul);
        }
        if self.alloc_no != ERTS_ALC_A_TEMPORARY {
            self.global_strategy = self.strategy;
            if self.thread_specific {
                self.options.mmbcs /= schedulers.clamp(1, 4);
                self.options.lmbcs /= schedulers.clamp(1, 2);
                self.options.smbcs /= schedulers.clamp(1, 4);
            }
        }
        self.strategy_name = strategy_name(self.strategy);
    }
}

fn strategy_name(strategy: Strategy) -> &'static str {
    match strategy {
        Strategy::BestFit => "bf",
        Strategy::AddressOrderBestFit => "aobf",
        Strategy::Aoff => "aoff",
        Strategy::AoffCbf => "aoffcbf",
        Strategy::AoffCaobf => "aoffcaobf",
        Strategy::GoodFit => "gf",
        Strategy::Afit => "af",
    }
}

/// Look up one allocator's default specification.
pub fn allocator(name: &str, schedulers: usize) -> Option<AllocatorSpec> {
    defaults(schedulers)
        .into_iter()
        .find(|spec| spec.name == name)
}

/// Number of instances including the shared global instance at index zero.
pub fn instance_count(spec: &AllocatorSpec, schedulers: usize, dirty_instances: usize) -> usize {
    if spec.thread_specific {
        1 + schedulers.max(1) + dirty_instances
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::{ALLOC_UTIL_ALLOCATORS, defaults, instance_count};
    use std::process::Command;

    #[test]
    fn alloc_a4_instance_counts_match_otp() {
        let Ok(output) = Command::new("erl")
            .args([
                "-noshell",
                "-eval",
                "As=erlang:system_info(alloc_util_allocators), io:format(\"~s\", [string:join([atom_to_list(A) ++ \":\" ++ integer_to_list(length([I || I={instance,_,_} <- erlang:system_info({allocator,A})])) || A <- As], \",\")]), halt().",
            ])
            .output()
        else {
            eprintln!("skipping alloc_a4_instance_counts_match_otp: erl is unavailable");
            return;
        };
        assert!(output.status.success());
        let reference = String::from_utf8(output.stdout).unwrap();
        let schedulers = Command::new("erl")
            .args([
                "-noshell",
                "-eval",
                "io:format(\"~p\",[erlang:system_info(schedulers)]),halt().",
            ])
            .output()
            .unwrap();
        let schedulers: usize = String::from_utf8(schedulers.stdout)
            .unwrap()
            .parse()
            .unwrap();
        let expected = defaults(schedulers)
            .iter()
            .map(|spec| format!("{}:{}", spec.name, instance_count(spec, schedulers, 0)))
            .collect::<Vec<_>>()
            .join(",");
        assert_eq!(reference, expected);
        assert_eq!(
            ALLOC_UTIL_ALLOCATORS,
            defaults(schedulers)
                .iter()
                .map(|spec| spec.name)
                .collect::<Vec<_>>()
        );
    }

    fn strategy_atom(strategy: crate::alloc_util::Strategy) -> &'static str {
        use crate::alloc_util::Strategy::*;
        match strategy {
            BestFit => "bf",
            AddressOrderBestFit => "aobf",
            Aoff => "aoff",
            AoffCbf => "aoffcbf",
            AoffCaobf => "aoffcaobf",
            GoodFit => "gf",
            Afit => "af",
        }
    }

    /// Every instance runs the strategy erts reports in its `as` option.
    #[test]
    fn instance_strategies_match_erl() {
        let Ok(output) = Command::new("erl")
            .args([
                "-noshell",
                "-eval",
                "As=erlang:system_info(alloc_util_allocators), lists:foreach(fun(A) -> io:format(\"~p:~s~n\", [A, string:join([atom_to_list(proplists:get_value(as, proplists:get_value(options, I))) || {instance,_,I} <- erlang:system_info({allocator,A})], \",\")]) end, As), halt().",
            ])
            .output()
        else {
            eprintln!("skipping instance_strategies_match_erl: erl is unavailable");
            return;
        };
        assert!(output.status.success());
        let reference = String::from_utf8(output.stdout).unwrap();
        let schedulers = Command::new("erl")
            .args([
                "-noshell",
                "-eval",
                "io:format(\"~p\",[erlang:system_info(schedulers)]),halt().",
            ])
            .output()
            .unwrap();
        let schedulers: usize = String::from_utf8(schedulers.stdout)
            .unwrap()
            .parse()
            .unwrap();
        let mut expected = String::new();
        for spec in defaults(schedulers) {
            let names = (0..instance_count(&spec, schedulers, 0))
                .map(|instance| {
                    if spec.thread_specific && instance == 0 {
                        strategy_atom(spec.global_strategy)
                    } else {
                        strategy_atom(spec.strategy)
                    }
                })
                .collect::<Vec<_>>()
                .join(",");
            expected.push_str(&format!("{}:{}\n", spec.name, names));
        }
        assert_eq!(reference, expected);
    }
}
