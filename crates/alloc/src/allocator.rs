//! ERTS allocator registry and per-instance defaults.
// Port of erts/emulator/beam/erl_alloc.c, OTP-29.1.1.

use crate::alloc_util::{AllocUtilOptions, Strategy};

// Port of erts/emulator/utils/make_alloc_types (allocator numbers), OTP-29.1.1.
pub(crate) const ERTS_ALC_A_TEMPORARY: usize = 2;
const ERTS_ALC_A_SHORT_LIVED: usize = 3;
const ERTS_ALC_A_STANDARD: usize = 4;
pub(crate) const ERTS_ALC_A_LONG_LIVED: usize = 5;
pub(crate) const ERTS_ALC_A_EHEAP: usize = 6;
const ERTS_ALC_A_ETS: usize = 7;
pub(crate) const ERTS_ALC_A_FIXED_SIZE: usize = 8;
const ERTS_ALC_A_LITERAL: usize = 9;
const ERTS_ALC_A_BINARY: usize = 10;
const ERTS_ALC_A_DRIVER: usize = 11;
pub(crate) const ERTS_ALC_A_TEST: usize = 12;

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
    /// `astrat`: the strategy of the instances; `start_au_allocator` gives the thread-safe
    /// instances of a thread-specific afit allocator goodfit.
    pub strategy: Strategy,
    /// Allocation origin tags mode: `0` = off, `1` = `true`, `2` = `code` (`AllctrInit_t.atags`).
    pub atags: u8,
    /// Allocator carrier settings.
    pub options: AllocUtilOptions,
    /// `default_`: the sizes no `+M` switch set, which `adjust_tpref` may shrink.
    pub default_: AuDefaults,
    /// `disable_allowed`: `+M<S>e false` is accepted.
    pub disable_allowed: bool,
    /// `thr_spec_allowed`: `+M<S>t true` is accepted.
    pub thr_spec_allowed: bool,
    /// `carrier_migration_allowed`: the `+M<S>ac*` and `+M<S>cp` switches apply.
    pub carrier_migration_allowed: bool,
}

/// `struct au_init.default_` (erl_alloc.c): whether `mmbcs`, `lmbcs`, `smbcs` and `mmmbc`
/// still have their default values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AuDefaults {
    pub mmbcs: bool,
    pub lmbcs: bool,
    pub smbcs: bool,
    pub mmmbc: bool,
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
            atags,
            options,
            // ERTS_AU_INIT__
            default_: AuDefaults {
                mmbcs: true,
                lmbcs: true,
                smbcs: true,
                mmmbc: true,
            },
            disable_allowed: true,
            thr_spec_allowed: true,
            carrier_migration_allowed: true,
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
    temp.options.rsbcst = 90;
    temp.options.rmbcmt = 100;
    temp.disable_allowed = false;
    temp.carrier_migration_allowed = false;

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
    literal.disable_allowed = false;
    literal.thr_spec_allowed = false;
    literal.carrier_migration_allowed = false;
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
    /// The adjustments `erts_alloc_init` makes once `handle_args` has run.
    // Port of erts/emulator/beam/erl_alloc.c (erts_alloc_init), OTP-29.1.1.
    pub(crate) fn adjust(&mut self, schedulers: usize) {
        match self.alloc_no {
            ERTS_ALC_A_TEMPORARY => {
                self.options.acul = 0;
                self.options.acful = 0;
                // Only temp_alloc uses the thread specific interface; afit is refused only
                // when it does not.
                if !self.thread_specific {
                    self.refuse_af_strategy();
                }
            }
            ERTS_ALC_A_TEST => {
                self.adjust_tpref(schedulers);
                self.refuse_af_strategy();
            }
            _ => {
                self.adjust_carrier_migration_support();
                self.adjust_tpref(schedulers);
                self.refuse_af_strategy();
            }
        }
    }

    // Port of erts/emulator/beam/erl_alloc.c (adjust_carrier_migration_support), OTP-29.1.1.
    fn adjust_carrier_migration_support(&mut self) {
        if self.options.acul != 0 {
            // Need thread preferred.
            self.thread_specific = true;
            // A strategy that cannot migrate carriers defaults to aoffcbf.
            if !self.strategy.is_firstfit() {
                self.strategy = Strategy::AoffCbf;
            }
        }
        if self.options.acful > self.options.acul {
            self.options.acful = self.options.acul;
        }
    }

    // Port of erts/emulator/beam/erl_alloc.c (adjust_tpref), OTP-29.1.1.
    fn adjust_tpref(&mut self, schedulers: usize) {
        if self.thread_specific {
            let no_sched = schedulers.max(1);
            if self.default_.mmbcs {
                self.options.mmbcs /= no_sched.min(4);
            }
            if self.default_.lmbcs {
                self.options.lmbcs /= no_sched.min(2);
            }
            if self.default_.smbcs {
                self.options.smbcs /= no_sched.min(4);
            }
        }
    }

    // Port of erts/emulator/beam/erl_alloc.c (refuse_af_strategy), OTP-29.1.1.
    fn refuse_af_strategy(&mut self) {
        if self.strategy == Strategy::Afit {
            self.strategy = Strategy::GoodFit;
        }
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
