//! Port of erts/emulator/beam/erl_errno_str.c, OTP-29.1.1.

mod raw;

use arinsal_alloc::hash::Hash;
use arinsal_alloc::typed::ErtsAlcType;
use arinsal_thr_progress::InitOnceStatic;
use std::ffi::CStr;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

include!(concat!(env!("OUT_DIR"), "/errno.rs"));

const MAX_CACHED_ERRNO: i32 = if cfg!(debug_assertions) { 5 } else { 1000 };
const UNKNOWN_ERRNO_BUF_SZ: usize = 30;

struct ErrnoMap {
    /// `char **errno_map`.
    errno_map: *const *const std::ffi::c_char,
    max_errno: i32,
    used_before_init: bool,
}

static INIT_DONE: AtomicBool = AtomicBool::new(false);
static ERRNO_MAP: InitOnceStatic<ErrnoMap> = InitOnceStatic::new();

// Port of erts/emulator/beam/erl_errno_str.c:983 (errno_name), OTP-29.1.1.
fn errno_name(eno: i32) -> Option<&'static [u8]> {
    ERRNO_NAMES
        .iter()
        .find(|(code, _)| *code == eno)
        .map(|(_, name)| name.as_bytes())
        .or_else(|| raw::strerrorname(eno).map(CStr::to_bytes))
}

// Port of erts/emulator/beam/erl_errno_str.c:203 (write_unknown_errno), OTP-29.1.1.
fn write_unknown_errno(buf: &mut [u8; UNKNOWN_ERRNO_BUF_SZ], eno: i32) -> &[u8] {
    // erl_printf_format.c:693 (FMTC_d) negates in signed int width before widening
    // to ErlPfUWord. INT_MIN wraps and retains its sign when widened to a word.
    let sign = if eno < 0 { "-" } else { "" };
    let magnitude = eno.wrapping_abs() as usize;
    let remaining = {
        let mut out = &mut buf[..];
        write!(&mut out, "errno_{sign}{magnitude}").expect("errno fits in its buffer");
        out.len()
    };
    &buf[..buf.len() - remaining]
}

/// Builds the process-lifetime dense errno string map on the startup thread after `erts_alloc_init`.
pub fn erts_errno_init() {
    init_map(false);
}

/// Initializes the errno table's normal, long-lived rwmutex on the startup thread after
/// `erts_thr_late_init`.
pub fn erts_errno_late_init() {
    raw::erts_errno_late_init();
}

// Port of erts/emulator/beam/erl_errno_str.c:1123 (erts_errno_init), OTP-29.1.1.
fn init_map(used_before_init: bool) {
    if INIT_DONE.load(Ordering::Acquire) {
        return;
    }
    let mut scratch = [0; UNKNOWN_ERRNO_BUF_SZ];
    let mut unknown_sz = write_unknown_errno(&mut scratch, 0).len() + 1;
    let mut string_bytes = 0;
    let mut max_errno = 0;
    for eno in 1..MAX_CACHED_ERRNO {
        if let Some(name) = errno_name(eno) {
            max_errno = eno;
            string_bytes += unknown_sz + name.len() + 1;
            unknown_sz = 0;
        } else {
            unknown_sz += write_unknown_errno(&mut scratch, eno).len() + 1;
        }
    }
    let errno_map = raw::make_map(max_errno, string_bytes, used_before_init);
    ERRNO_MAP.init(ErrnoMap {
        errno_map,
        max_errno,
        used_before_init,
    });
    INIT_DONE.store(true, Ordering::Release);
}

// Port of erts/emulator/beam/erl_errno_str.c:183 (init_hash_table), OTP-29.1.1.
fn init_hash_table(used_before_init: bool) {
    raw::with_table_write(|errno_table| {
        if errno_table.is_none() {
            *errno_table = Some(raw::init_hash(used_before_init, || {
                let ty = ErtsAlcType::ENO_TAB_BKTS;
                if used_before_init {
                    Hash::init_malloc(ty, "errno_table", 1, raw::ErrnoHash)
                } else {
                    Hash::init(ty, "errno_table", 1, raw::ErrnoHash)
                }
            }));
        }
    });
}

/// `erl_errno_id`: the lowercase name from OTP's errno table, valid for the runtime lifetime.
/// Concurrent callers enter after `erts_errno_late_init`. Before then, only the runtime startup
/// thread can call this function.
// Port of erts/emulator/beam/erl_errno_str.c:1229 (erl_errno_id), OTP-29.1.1.
pub fn erl_errno_id(eno: i32) -> &'static CStr {
    if !INIT_DONE.load(Ordering::Acquire) {
        // Fatal errors can ask for an errno before the allocators are initialized.
        init_map(true);
    }
    let map = ERRNO_MAP.get();
    if (0..=map.max_errno).contains(&eno) {
        return raw::map_name(map, eno);
    }

    let existing = match raw::with_table_read(|table| table.map(|table| raw::hash_get(table, eno)))
    {
        Some(existing) => existing,
        None => {
            init_hash_table(map.used_before_init);
            raw::with_table_read(|table| raw::hash_get(table.expect("hash_initialized"), eno))
        }
    };
    if let Some(entry) = existing {
        return raw::entry_name(entry);
    }

    let mut scratch = [0; UNKNOWN_ERRNO_BUF_SZ];
    let name = errno_name(eno).unwrap_or_else(|| write_unknown_errno(&mut scratch, eno));
    let entry = raw::make_errno_entry(eno, name, map.used_before_init);
    let entry = raw::with_table_write(|table| {
        raw::hash_put(
            table.as_deref_mut().expect("hash_initialized"),
            entry,
            map.used_before_init,
        )
    });
    raw::entry_name(entry)
}
