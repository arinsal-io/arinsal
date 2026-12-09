//! The `-M` emulator switches of `erts_alloc_init`.
// Port of erts/emulator/beam/erl_alloc.c (handle_args, handle_au_arg, get_value, has_prefix,
// get_bool_value, kb_to_bytes, get_kb_value, get_mb_value, get_amount_value, get_acul_value,
// get_acful_value, bad_param, bad_value), OTP-29.1.1.

use crate::alloc_util::{AlcUInit, Strategy};
use crate::allocator::{
    AllocatorSpec, ERTS_ALC_A_EHEAP, ERTS_ALC_A_LONG_LIVED, ERTS_ALC_A_TEST, initial_specs,
};
use crate::typed::ALLOCATOR_NAMES;

/// `erts_alc_hndl_args_init_t`: the start options `handle_args` fills in.
// Port of erts/emulator/beam/erl_alloc.c (erts_alc_hndl_args_init_t), OTP-29.1.1.
pub(crate) struct ErtsAlcHndlArgsInit {
    pub(crate) mseg: crate::mseg::ErtsMsegInit,
    pub(crate) trim_threshold: i32,
    pub(crate) top_pad: i32,
    pub(crate) dirty_alloc_insts: usize,
    pub(crate) alloc_util: AlcUInit,
    /// The `struct au_init` of each alloc_util allocator, in [`ALLOCATOR_NAMES`] order.
    pub(crate) au: [AllocatorSpec; ALLOCATOR_NAMES.len()],
}

impl ErtsAlcHndlArgsInit {
    /// The defaults `erts_alloc_init` sets before `handle_args`.
    // Port of erts/emulator/beam/erl_alloc.c (erts_alloc_init: ERTS_MSEG_INIT_DEFAULT_INITIALIZER,
    // ERTS_DEFAULT_TRIM_THRESHOLD, ERTS_DEFAULT_TOP_PAD, ERTS_DEFAULT_ALCU_INIT,
    // set_default_*_alloc_opts), OTP-29.1.1.
    pub(crate) fn new() -> Self {
        Self {
            mseg: crate::mseg::ErtsMsegInit::default(),
            trim_threshold: crate::raw::ERTS_DEFAULT_TRIM_THRESHOLD,
            top_pad: crate::raw::ERTS_DEFAULT_TOP_PAD,
            dirty_alloc_insts: 0,
            alloc_util: AlcUInit::default(),
            au: initial_specs(),
        }
    }

    /// `&init-><X>_alloc` for the allocator letter of the `-M<X>` switches.
    fn au(&mut self, letter: u8) -> &mut AllocatorSpec {
        let ix = ALLOCATOR_CHARS
            .iter()
            .position(|&c| c == letter)
            .expect("allocator letter");
        &mut self.au[ix]
    }
}

/// The `-M<X>` letter of each allocator, in [`ALLOCATOR_NAMES`] order.
pub(crate) const ALLOCATOR_CHARS: [u8; ALLOCATOR_NAMES.len()] = *b"TSDLHEFIBRZ";

/// `aui[]` of `handle_args`: the allocators `-Mea` and `-Mu` change (not temp_alloc,
/// literal_alloc or test_alloc), in its order.
const AUI: [u8; 8] = *b"BDEHLRFS";

/// `argv[i][n]` with C's terminating NUL past the end.
#[inline]
fn at(arg: &str, n: usize) -> u8 {
    arg.as_bytes().get(n).copied().unwrap_or(0)
}

/// `has_prefix(prefix, &arg[n])`.
#[inline]
fn has_prefix(prefix: &str, arg: &str, n: usize) -> bool {
    arg.as_bytes()
        .get(n..)
        .is_some_and(|rest| rest.starts_with(prefix.as_bytes()))
}

/// `bad_param(param_start, param_end)`: `arg[start..end]` names the parameter.
fn bad_param(arg: &str, start: usize, end: usize) -> ! {
    let param = param_text(arg, start, end);
    crate::usage::erts_fprintf_stderr_line(&format!("bad \"{param}\" parameter"));
    crate::usage::erts_usage()
}

/// `bad_value(param_start, param_end, value)`.
fn bad_value(arg: &str, start: usize, end: usize, value: &str) -> ! {
    let param = param_text(arg, start, end);
    crate::usage::erts_fprintf_stderr_line(&format!("bad \"{param}\" value: {value}"));
    crate::usage::erts_usage()
}

/// The at most 99 bytes `bad_param` and `bad_value` copy out of the argument.
fn param_text(arg: &str, start: usize, end: usize) -> String {
    let bytes = arg.as_bytes();
    let end = end.min(bytes.len()).min(start + 99);
    String::from_utf8_lossy(&bytes[start.min(end)..end]).into_owned()
}

/// `get_value(rest, argv, ip)`: the value attached at `rest` of `argv[*ip]`, else the next
/// argument.
fn get_value<'a>(rest: usize, argv: &[&'a str], ip: &mut usize) -> &'a str {
    let arg = argv[*ip];
    if at(arg, rest) == 0 {
        let next = argv[*ip + 1];
        if next == "--" {
            bad_value(arg, 1, rest, "");
        }
        *ip += 1;
        return next;
    }
    &arg[rest..]
}

/// `ErtsStrToSint(value, &rest, 10)` as these getters check it: `None` when no digit was read
/// (`rest == value`) or the value overflows (`errno != 0`).
// Port of erts/emulator/beam/erl_alloc.c (ErtsStrToSint, strtol), OTP-29.1.1.
fn erts_str_to_sint(value: &str) -> Option<i64> {
    let value = value.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (negative, digits) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    let digits = digits.bytes().take_while(u8::is_ascii_digit);
    let mut read = false;
    let mut magnitude: i128 = 0;
    for digit in digits {
        read = true;
        magnitude = magnitude * 10 + i128::from(digit - b'0');
        if magnitude > i128::from(i64::MAX) + 1 {
            return None;
        }
    }
    if !read {
        return None;
    }
    i64::try_from(if negative { -magnitude } else { magnitude }).ok()
}

fn get_bool_value(param_end: usize, argv: &[&str], ip: &mut usize) -> bool {
    let arg = argv[*ip];
    match get_value(param_end, argv, ip) {
        "true" => true,
        "false" => false,
        value => bad_value(arg, 1, param_end, value),
    }
}

fn kb_to_bytes(kb: i64) -> Option<usize> {
    let max = usize::MAX / 1024 + 1;
    let kb = usize::try_from(kb).ok().filter(|&kb| kb <= max)?;
    Some(if kb == max { usize::MAX } else { kb * 1024 })
}

fn get_kb_value(param_end: usize, argv: &[&str], ip: &mut usize) -> usize {
    let arg = argv[*ip];
    let value = get_value(param_end, argv, ip);
    erts_str_to_sint(value)
        .and_then(kb_to_bytes)
        .unwrap_or_else(|| bad_value(arg, 1, param_end, value))
}

fn get_mb_value(param_end: usize, argv: &[&str], ip: &mut usize) -> usize {
    const MB: usize = 1024 * 1024;
    let arg = argv[*ip];
    let value = get_value(param_end, argv, ip);
    let max = usize::MAX / MB + 1;
    let mb = erts_str_to_sint(value)
        .and_then(|mb| usize::try_from(mb).ok())
        .filter(|&mb| mb <= max)
        .unwrap_or_else(|| bad_value(arg, 1, param_end, value));
    if mb == max { usize::MAX } else { mb * MB }
}

fn get_amount_value(param_end: usize, argv: &[&str], ip: &mut usize) -> usize {
    let arg = argv[*ip];
    let value = get_value(param_end, argv, ip);
    erts_str_to_sint(value)
        .and_then(|amount| usize::try_from(amount).ok())
        .unwrap_or_else(|| bad_value(arg, 1, param_end, value))
}

/// `ERTS_ALC_DEFAULT_ENABLED_ACUL*` of the allocator.
fn default_enabled_acul(au: &AllocatorSpec) -> usize {
    match au.alloc_no {
        ERTS_ALC_A_LONG_LIVED => 85,
        ERTS_ALC_A_EHEAP => 45,
        _ => 60,
    }
}

/// `get_acul_value` (`acful == false`) and `get_acful_value` (`acful == true`).
fn get_acul_value(
    au: &AllocatorSpec,
    acful: bool,
    param_end: usize,
    argv: &[&str],
    ip: &mut usize,
) -> usize {
    let arg = argv[*ip];
    let value = get_value(param_end, argv, ip);
    if value == "de" {
        // `ERTS_ALC_DEFAULT_ENABLED_ACFUL*` is the acul default less 20.
        return default_enabled_acul(au) - if acful { 20 } else { 0 };
    }
    erts_str_to_sint(value)
        .filter(|tmp| (0..=100).contains(tmp))
        .map(|tmp| tmp as usize)
        .unwrap_or_else(|| bad_value(arg, 1, param_end, value))
}

/// `handle_au_arg(auip, &argv[*ip][sub], argv, ip, u_switch)`.
pub(crate) fn handle_au_arg(
    au: &mut AllocatorSpec,
    sub: usize,
    argv: &[&str],
    ip: &mut usize,
    u_switch: bool,
) {
    let arg = argv[*ip];
    let bad_switch = || -> ! { bad_param(arg, 1, sub) };
    match at(arg, sub) {
        b'a' => {
            if at(arg, sub + 1) == b'c' {
                // Migration parameters "ac*".
                if !au.carrier_migration_allowed && !u_switch {
                    bad_switch();
                }
                let (value, field) = if has_prefix("acul", arg, sub) {
                    let value = get_acul_value(au, false, sub + 4, argv, ip);
                    (value, &mut au.options.acul)
                } else if has_prefix("acnl", arg, sub) {
                    (get_amount_value(sub + 4, argv, ip), &mut au.options.acnl)
                } else if has_prefix("acfml", arg, sub) {
                    (get_amount_value(sub + 5, argv, ip), &mut au.options.acfml)
                } else if has_prefix("acful", arg, sub) {
                    let value = get_acul_value(au, true, sub + 5, argv, ip);
                    (value, &mut au.options.acful)
                } else {
                    bad_switch();
                };
                if au.carrier_migration_allowed {
                    *field = value;
                }
            } else if has_prefix("asbcst", arg, sub) {
                au.options.asbcst = get_kb_value(sub + 6, argv, ip);
            } else if has_prefix("as", arg, sub) {
                let alg = get_value(sub + 2, argv, ip);
                au.strategy = match alg {
                    "bf" => Strategy::BestFit,
                    "aobf" => Strategy::AddressOrderBestFit,
                    "gf" => Strategy::GoodFit,
                    "af" => Strategy::Afit,
                    "aoff" => Strategy::Aoff,
                    "aoffcbf" => Strategy::AoffCbf,
                    "aoffcaobf" => Strategy::AoffCaobf,
                    "ageffcaoff" => Strategy::AgeffCaoff,
                    "ageffcbf" => Strategy::AgeffCbf,
                    "ageffcaobf" => Strategy::AgeffCaobf,
                    "chaosff" if au.alloc_no == ERTS_ALC_A_TEST => Strategy::ChaosFf,
                    _ => bad_value(arg, 1, sub + 1, alg),
                };
                // strategy_support_carrier_migration
                if !au.strategy.is_firstfit() {
                    au.options.acul = 0;
                    au.options.acful = 0;
                }
            } else if has_prefix("atags", arg, sub) {
                let param_end = sub + 5;
                let value = get_value(param_end, argv, ip);
                let atags = match value {
                    "true" => 1,
                    "false" => 0,
                    "code" => {
                        crate::alloc_util::set_code_atags_enabled();
                        2
                    }
                    _ => bad_value(arg, sub, param_end, value),
                };
                au.atags = atags;
                au.options.atags = atags;
            } else {
                bad_switch();
            }
        }
        b'c' => {
            if !has_prefix("cp", arg, sub) {
                bad_switch();
            }
            if !au.carrier_migration_allowed && !u_switch {
                bad_switch();
            }
            let param_end = sub + 2;
            let value = get_value(param_end, argv, ip);
            let cp = match value.as_bytes() {
                [cp @ (b'B' | b'D' | b'E' | b'F' | b'H' | b'L' | b'R' | b'S' | b'@')] => *cp,
                [b':'] => ALLOCATOR_CHARS[au.alloc_no - crate::allocator::ERTS_ALC_A_TEMPORARY],
                _ => bad_value(arg, 1, param_end, value),
            };
            if au.carrier_migration_allowed {
                au.options.cpool = Some(char::from(cp));
            }
        }
        b'e' => {
            let e = get_bool_value(sub + 1, argv, ip);
            if !au.disable_allowed && !e {
                if !u_switch {
                    bad_value(arg, 1, sub + 1, "false");
                }
            } else {
                au.enabled = e;
            }
        }
        b'l' => {
            if !has_prefix("lmbcs", arg, sub) {
                bad_switch();
            }
            au.default_.lmbcs = false;
            au.options.lmbcs = get_kb_value(sub + 5, argv, ip);
        }
        b'm' => {
            if has_prefix("mbcgs", arg, sub) {
                au.options.mbcgs = get_amount_value(sub + 5, argv, ip);
            } else if has_prefix("mbsd", arg, sub) {
                au.options.max_bucket_search = get_amount_value(sub + 4, argv, ip).max(1);
            } else if has_prefix("mmbcs", arg, sub) {
                au.default_.mmbcs = false;
                au.options.mmbcs = get_kb_value(sub + 5, argv, ip);
            } else if has_prefix("mmmbc", arg, sub) {
                au.default_.mmmbc = false;
                au.options.mmmbc = get_amount_value(sub + 5, argv, ip);
            } else if has_prefix("mmsbc", arg, sub) {
                au.options.mmsbc = get_amount_value(sub + 5, argv, ip);
            } else {
                bad_switch();
            }
        }
        b'r' => {
            if has_prefix("rsbcmt", arg, sub) {
                au.options.rsbcmt = get_amount_value(sub + 6, argv, ip).min(100);
            } else if has_prefix("rsbcst", arg, sub) {
                au.options.rsbcst = get_amount_value(sub + 6, argv, ip).min(100);
            } else if has_prefix("rmbcmt", arg, sub) {
                au.options.rmbcmt = get_amount_value(sub + 6, argv, ip).min(100);
            } else if has_prefix("ramv", arg, sub) {
                au.options.ramv = get_bool_value(sub + 4, argv, ip);
            } else {
                bad_switch();
            }
        }
        b's' => {
            if has_prefix("sbct", arg, sub) {
                au.options.sbct = get_kb_value(sub + 4, argv, ip);
            } else if has_prefix("smbcs", arg, sub) {
                au.default_.smbcs = false;
                au.options.smbcs = get_kb_value(sub + 5, argv, ip);
            } else {
                bad_switch();
            }
        }
        b't' => {
            if get_bool_value(sub + 1, argv, ip) {
                if !au.thr_spec_allowed {
                    if !u_switch {
                        bad_value(arg, 1, sub + 1, "true");
                    }
                } else {
                    au.thread_specific = true;
                }
            } else {
                au.thread_specific = false;
                au.options.acul = 0;
                au.options.acful = 0;
            }
        }
        _ => bad_switch(),
    }
}

/// `handle_args(argc, argv, init)` over the emulator arguments `argv` up to a `--`: it handles
/// the `-M...` switches (with the values erlexec left after them) and removes them from
/// `argv`, as erts NULLs them and compacts the vector.
///
/// A bad switch or value prints its diagnostic and `erts_usage` and exits, as in erts.
pub(crate) fn handle_args(
    argv: &mut Vec<String>,
    init: &mut ErtsAlcHndlArgsInit,
    erts_no_dirty_cpu_schedulers: usize,
) {
    let args: Vec<&str> = argv.iter().map(String::as_str).collect();
    let mut handled = vec![false; args.len()];
    let mut i = 1;
    while i < args.len() {
        let arg = args[i];
        if at(arg, 0) == b'-' {
            match at(arg, 1) {
                b'M' => {
                    let start = i;
                    handle_m_arg(&args, &mut i, init, erts_no_dirty_cpu_schedulers);
                    handled[start..=i].fill(true);
                }
                // End of system flags reached.
                b'-' if at(arg, 2) == 0 => break,
                _ => {}
            }
        }
        i += 1;
    }
    if init.dirty_alloc_insts > erts_no_dirty_cpu_schedulers {
        init.dirty_alloc_insts = erts_no_dirty_cpu_schedulers;
    }
    let mut ix = 0;
    argv.retain(|_| {
        ix += 1;
        !handled[ix - 1]
    });
}

/// The `case 'M':` arm of `handle_args`.
fn handle_m_arg(
    argv: &[&str],
    ip: &mut usize,
    init: &mut ErtsAlcHndlArgsInit,
    erts_no_dirty_cpu_schedulers: usize,
) {
    let arg = argv[*ip];
    match at(arg, 2) {
        letter @ (b'B' | b'D' | b'E' | b'F' | b'H' | b'L' | b'R' | b'S' | b'T' | b'Z') => {
            handle_au_arg(init.au(letter), 3, argv, ip, false);
        }
        b'I' => {
            if has_prefix("scs", arg, 3) {
                init.mseg.literal_mmap.scs = get_mb_value(6, argv, ip);
            } else {
                handle_au_arg(init.au(b'I'), 3, argv, ip, false);
            }
        }
        b'M' => {
            if has_prefix("amcbf", arg, 3) {
                init.mseg.cache.absolute_bad_fit = get_kb_value(8, argv, ip);
            } else if has_prefix("rmcbf", arg, 3) {
                init.mseg.cache.relative_bad_fit = get_amount_value(8, argv, ip);
            } else if has_prefix("mcs", arg, 3) {
                init.mseg.cache.max_cache_size = get_amount_value(6, argv, ip);
            } else if has_prefix("scs", arg, 3) {
                init.mseg.dflt_mmap.scs = get_mb_value(6, argv, ip);
            } else if has_prefix("sco", arg, 3) {
                init.mseg.dflt_mmap.sco = get_bool_value(6, argv, ip);
            } else if has_prefix("scrpm", arg, 3) {
                init.mseg.dflt_mmap.scrpm = get_bool_value(8, argv, ip);
            } else if has_prefix("scrfsd", arg, 3) {
                init.mseg.dflt_mmap.scrfsd = get_amount_value(9, argv, ip);
            } else if has_prefix("lp", arg, 3) {
                let param_end = 5;
                let lp = match get_value(param_end, argv, ip) {
                    "on" => true,
                    "off" => false,
                    value => bad_value(arg, 1, param_end, value),
                };
                init.mseg.dflt_mmap.lp = lp;
                init.mseg.literal_mmap.lp = lp;
            } else {
                bad_param(arg, 1, 3);
            }
        }
        // sys_alloc
        b'Y' => {
            if has_prefix("tt", arg, 3) || has_prefix("tp", arg, 3) {
                // Set the trim threshold or the top pad.
                let value = get_value(5, argv, ip);
                let kb = erts_str_to_sint(value)
                    .map(|kb| kb as i32)
                    .filter(|kb| (0..=i32::MAX / 1024).contains(kb))
                    .unwrap_or_else(|| bad_value(arg, 1, 5, value));
                if at(arg, 4) == b't' {
                    init.trim_threshold = kb * 1024;
                } else {
                    init.top_pad = kb * 1024;
                }
            } else if has_prefix("m", arg, 3) {
                // Has been handled by erlexec.
                let _ = get_value(4, argv, ip);
            } else if has_prefix("e", arg, 3) {
                let value = get_value(4, argv, ip);
                if value != "true" {
                    bad_value(arg, 1, 4, value);
                }
            } else {
                bad_param(arg, 1, 3);
            }
        }
        b'e' => {
            if at(arg, 3) != b'a' {
                bad_param(arg, 1, 2);
            }
            match get_value(4, argv, ip) {
                "min" => AUI.iter().for_each(|&a| init.au(a).enabled = false),
                "max" => AUI.iter().for_each(|&a| init.au(a).enabled = true),
                value @ ("r9c" | "r10b" | "r11b") => {
                    // set_default_<X>_alloc_opts of sl, std, ll, temp, eheap, binary, ets,
                    // driver and fix_alloc.
                    let defaults = initial_specs();
                    for (ix, &letter) in ALLOCATOR_CHARS.iter().enumerate() {
                        if !matches!(letter, b'I' | b'Z') {
                            init.au[ix] = defaults[ix];
                        }
                    }
                    init.au(b'R').enabled = false;
                    if value == "r9c" {
                        for letter in *b"SDBE" {
                            init.au(letter).enabled = false;
                        }
                    }
                    for &letter in &AUI {
                        let au = init.au(letter);
                        au.thread_specific = false;
                        au.options.acul = 0;
                        au.options.acful = 0;
                        au.options.ramv = false;
                        au.options.lmbcs = 5 * 1024 * 1024;
                    }
                }
                _ => bad_param(arg, 1, 4),
            }
        }
        b'l' => {
            if !has_prefix("pm", arg, 3) {
                bad_param(arg, 1, 3);
            }
            let lock = match get_value(5, argv, ip) {
                "all" => true,
                "no" => false,
                value => bad_value(arg, 1, 5, value),
            };
            crate::raw::set_lock_all_physical_memory(lock);
        }
        b'd' => {
            if !has_prefix("ai", arg, 3) {
                bad_param(arg, 1, 3);
            }
            let value = get_value(5, argv, ip);
            init.dirty_alloc_insts = if value == "max" {
                erts_no_dirty_cpu_schedulers
            } else {
                erts_str_to_sint(value)
                    .and_then(|tmp| usize::try_from(tmp).ok())
                    .unwrap_or_else(|| bad_value(arg, 1, 5, value))
            };
        }
        b'u' => {
            if has_prefix("ycs", arg, 3) {
                init.alloc_util.ycs = get_kb_value(6, argv, ip);
            } else if has_prefix("mmc", arg, 3) {
                init.alloc_util.mmc = get_amount_value(6, argv, ip);
            } else if has_prefix("sac", arg, 3) {
                init.alloc_util.sac = get_bool_value(6, argv, ip);
            } else if has_prefix("madtn", arg, 3) {
                init.alloc_util.madtn = get_bool_value(8, argv, ip);
            } else {
                // Every allocator of `aui[]` from the same argument (and value).
                let start = *ip;
                for &letter in &AUI {
                    *ip = start;
                    handle_au_arg(init.au(letter), 3, argv, ip, true);
                }
            }
        }
        _ => bad_param(arg, 1, 2),
    }
}
