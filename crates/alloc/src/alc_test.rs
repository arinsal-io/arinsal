//! `erts_alc_test`: the C entry of the invasive allocator tests. alloc_SUITE's C test drivers
//! (`allocator_test.h`) resolve the symbol from the emulator and pass raw `Allctr_t *`,
//! block, carrier, mutex, condition and thread addresses through it.
//!
//! Port of erts/emulator/beam/erl_alloc.c (erts_alc_test), OTP-29.1.1.

mod raw;

use crate::alloc_util::{
    AllocUtil, AllocUtilOptions, Allocation, Strategy, erts_alcu_test, erts_aoffalc_test,
};
use crate::typed::{ErtsAlcType, erts_alloc_fnf, erts_free};

/// `ERTS_ALC_TEST_ABORT`: `erts_exit(ERTS_ABORT_EXIT, "%s:%d: Internal error\n")`.
fn alc_test_abort() -> ! {
    eprintln!("{}:{}: Internal error", file!(), line!());
    std::process::abort()
}

/// `erts_alloc(ERTS_ALC_T_TEST, size)`.
fn test_alloc(size: usize) -> usize {
    erts_alloc_fnf(ErtsAlcType::TEST, size)
        .unwrap_or_else(|_| crate::typed::erts_alloc_enomem(ErtsAlcType::TEST, size))
        .as_ptr()
        .expose_provenance()
}

/// `erts_free(ERTS_ALC_T_TEST, ptr)`.
fn test_free(ptr: usize) {
    if let Some(block) = std::ptr::NonNull::new(std::ptr::with_exposed_provenance_mut(ptr)) {
        erts_free(ErtsAlcType::TEST, block);
    }
}

/// `erts_alcu_alloc_ts` / `erts_alcu_alloc` of op `0xf00`: the payload, or NULL.
fn alcu_alloc(allctr: usize, size: usize) -> usize {
    crate::raw::with_allctr_ts(allctr, |state| {
        state.alloc(size).map_or(0, Allocation::payload_address)
    })
}

/// `erts_alcu_realloc_ts` / `erts_alcu_realloc` of op `0xf01`: a NULL `ptr` allocates.
fn alcu_realloc(allctr: usize, ptr: usize, size: usize) -> usize {
    if ptr == 0 {
        return alcu_alloc(allctr, size);
    }
    crate::raw::with_allctr_ts(allctr, |state| {
        let old = Allocation::from_payload(std::ptr::with_exposed_provenance_mut(ptr), 0);
        state
            .realloc(old, size, &mut None)
            .map_or(0, Allocation::payload_address)
    })
}

/// `erts_alcu_free_ts` / `erts_alcu_free` of op `0xf02`: a NULL `ptr` is ignored.
fn alcu_free(allctr: usize, ptr: usize) {
    if ptr == 0 {
        return;
    }
    crate::raw::with_allctr_ts(allctr, |state| {
        let block = Allocation::from_payload(std::ptr::with_exposed_provenance_mut(ptr), 0);
        state.free(block).unwrap_or_else(|_| alc_test_abort());
    });
}

/// Op `0xf03` (`START_ALC`): a thread-safe allocator numbered `ERTS_ALC_A_TEST`, goodfit with
/// the default options (`SET_DEFAULT_ALLOC_OPTS`) unless `argv` (NULL-terminated `-t<switch>
/// <value>` pairs, `handle_au_arg`) says otherwise; NULL when an argument is not `-t...`.
fn start_alc(argv: &[&str]) -> usize {
    let mut spec = crate::allocator::initial_specs()[crate::typed::ALLOCATOR_NAMES.len() - 1];
    spec.strategy = Strategy::GoodFit;
    spec.options = AllocUtilOptions::default();
    let mut i = 0;
    while i < argv.len() {
        let Some(switch) = argv[i].strip_prefix("-t") else {
            return 0;
        };
        let value = argv.get(i + 1).copied().unwrap_or("");
        crate::typed::apply_allocator_start_option(&mut spec, switch, value, 'Z', 60);
        i += 2;
    }
    let mut allocator =
        AllocUtil::new_for_instance(spec.strategy, spec.options, "test_alloc", 0, true, None);
    allocator
        .initialize_main_carrier()
        .unwrap_or_else(|_| alc_test_abort());
    allocator.into_raw()
}

/// Op `0xf04` (`STOP_ALC`): `erts_alcu_stop` and the release of the `Allctr_t`.
fn stop_alc(allctr: usize) {
    let mut allocator = AllocUtil::from_raw(allctr);
    allocator.stop();
}

/// `erts_alc_test(op, a1, a2, a3)`: the test operations of erl_alloc.c and, by `op >> 8`, of
/// the allocator files.
/// The C drivers reach it through the exported symbol `erts_alc_test` (`raw`).
// Port of erts/emulator/beam/erl_alloc.c (erts_alc_test), OTP-29.1.1.
pub fn erts_alc_test(op: usize, a1: usize, a2: usize, a3: usize) -> usize {
    match op >> 8 {
        0x0 => erts_alcu_test(op, a1, a2),
        0x5 => erts_aoffalc_test(op, a1, a2),
        0xf => match op {
            0xf00 => alcu_alloc(a1, a2),
            0xf01 => alcu_realloc(a1, a2, a3),
            0xf02 => {
                alcu_free(a1, a2);
                0
            }
            0xf03 => {
                let argv = raw::c_argv(a3);
                let argv: Vec<&str> = argv.iter().map(|arg| arg.to_str().unwrap_or("")).collect();
                start_alc(&argv)
            }
            0xf04 => {
                stop_alc(a1);
                0
            }
            0xf05 => 1,
            0xf06 | 0xf07 => usize::from(crate::raw::allctr_thread_safe(a1)),
            0xf08 => {
                let mtx = test_alloc(std::mem::size_of::<crate::ethread::EthrMutex>());
                raw::mutex_init(mtx);
                mtx
            }
            0xf09 => {
                if raw::mutex_destroy(a1) != 0 {
                    alc_test_abort();
                }
                test_free(a1);
                0
            }
            0xf0a => {
                raw::mutex_lock(a1);
                0
            }
            0xf0b => {
                raw::mutex_unlock(a1);
                0
            }
            0xf0c => {
                let cnd = test_alloc(std::mem::size_of::<crate::ethread::EthrCond>());
                raw::cond_init(cnd);
                cnd
            }
            0xf0d => {
                if raw::cond_destroy(a1) != 0 {
                    alc_test_abort();
                }
                test_free(a1);
                0
            }
            0xf0e => {
                raw::cond_broadcast(a1);
                0
            }
            0xf0f => {
                while raw::cond_wait(a1, a2) == libc::EINTR {}
                0
            }
            0xf10 => {
                let tid = test_alloc(std::mem::size_of::<libc::pthread_t>());
                if raw::thr_create(tid, a1, a2) != 0 {
                    alc_test_abort();
                }
                tid
            }
            0xf11 => {
                if raw::thr_join(a1) != 0 {
                    alc_test_abort();
                }
                test_free(a1);
                0
            }
            0xf12 => raw::thr_exit(a1),
            0xf13 => 1,
            0xf14 => test_alloc(a1),
            0xf15 => {
                test_free(a1);
                0
            }
            0xf16 => crate::typed::erts_realloc_fnf(
                ErtsAlcType::TEST,
                std::ptr::with_exposed_provenance_mut(a1),
                a2,
            )
            .expose_provenance(),
            // `SET_TEST_MBC_USER_HEADER` and `GET_TEST_MBC_SIZE` need the `creating_mbc` /
            // `destroying_mbc` hooks and `largest_mbc_size` of `Allctr_t`, not ported.
            0xf17 | 0xf18 => panic!("erts_alc_test: op {op:#x} is not supported"),
            _ => 0,
        },
        _ => panic!("erts_alc_test: op {op:#x} is not supported"),
    }
}
