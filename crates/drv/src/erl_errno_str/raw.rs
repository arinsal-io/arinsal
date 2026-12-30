//! Port of erts/emulator/beam/erl_errno_str.c (map, entries and allocator dispatch), OTP-29.1.1.

use super::{ErrnoMap, UNKNOWN_ERRNO_BUF_SZ, errno_name, write_unknown_errno};
use arinsal_alloc::ethread::{ErtsRwMtxStatic, EthrRwMutexLived, EthrRwMutexOptions};
use arinsal_alloc::hash::{Hash, HashBucket, HashEntry, HashFunctions, HashValue};
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc, erts_alloc_permanent_cache_aligned, erts_free,
};
use arinsal_thr_progress::erts_cache_aligned;
use std::cell::UnsafeCell;
use std::ffi::{CStr, c_char};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};

/// `static Hash *errno_table`, non-NULL once `hash_initialized`.
struct ErrnoTable(UnsafeCell<Option<&'static mut Hash<ErrnoHash>>>);

// SAFETY: before late init only the startup thread accesses the table. After late init the
// errno rwmutex protects the table pointer and hash.
unsafe impl Sync for ErrnoTable {}

static ERRNO_TABLE: ErrnoTable = ErrnoTable(UnsafeCell::new(None));

// SAFETY: `errno_map` and its strings are written once by `erts_errno_init` before
// `init_done` is published, then only read.
unsafe impl Send for ErrnoMap {}
// SAFETY: as Send.
unsafe impl Sync for ErrnoMap {}
erts_cache_aligned! {
    static ERRNO_RWMTX: ErtsRwMtxStatic = ErtsRwMtxStatic::new();
}
static LATE_INIT_DONE: AtomicBool = AtomicBool::new(false);
// Port of erts/emulator/beam/erl_errno_str.c:1188 (erts_errno_late_init), OTP-29.1.1.
pub(super) fn erts_errno_late_init() {
    assert!(!LATE_INIT_DONE.load(Ordering::Relaxed));
    ERRNO_RWMTX.init(EthrRwMutexOptions {
        lived: EthrRwMutexLived::Long,
        ..Default::default()
    });
    LATE_INIT_DONE.store(true, Ordering::Release);
}

/// `rlock()` ... `runlock()` around reads of `errno_table` (`None` until `hash_initialized`).
// Port of erts/emulator/beam/erl_errno_str.c:1200 (rlock, runlock), OTP-29.1.1.
pub(super) fn with_table_read<T>(read: impl FnOnce(Option<&Hash<ErrnoHash>>) -> T) -> T {
    let _guard = LATE_INIT_DONE
        .load(Ordering::Acquire)
        .then(|| ERRNO_RWMTX.get().read());
    // SAFETY: startup is single threaded. After late init the guard excludes writers. A set
    // `errno_table` is the permanent `ERTS_ALC_T_ENO_TAB` block `init_hash` initialized.
    read(unsafe { (*ERRNO_TABLE.0.get()).as_deref() })
}

/// `rwlock()` ... `rwunlock()` around writes of `errno_table`.
// Port of erts/emulator/beam/erl_errno_str.c:1214 (rwlock, rwunlock), OTP-29.1.1.
pub(super) fn with_table_write<T>(
    write: impl FnOnce(&mut Option<&'static mut Hash<ErrnoHash>>) -> T,
) -> T {
    let _guard = LATE_INIT_DONE
        .load(Ordering::Acquire)
        .then(|| ERRNO_RWMTX.get().write());
    // SAFETY: startup is single threaded. After late init the guard excludes readers and
    // writers.
    write(unsafe { &mut *ERRNO_TABLE.0.get() })
}

#[cfg(erts_have_strerrorname_np)]
// SAFETY: this is the libc signature from <string.h> on targets that provide the symbol.
unsafe extern "C" {
    fn strerrorname_np(errnum: libc::c_int) -> *const c_char;
}

pub(super) fn strerrorname(eno: i32) -> Option<&'static CStr> {
    #[cfg(erts_have_strerrorname_np)]
    {
        // SAFETY: every int is accepted. Non-null results are permanent C strings.
        let name = unsafe { strerrorname_np(eno) };
        (!name.is_null()).then(|| {
            // SAFETY: libc supplied a non-null NUL-terminated result.
            unsafe { CStr::from_ptr(name) }
        })
    }
    #[cfg(not(erts_have_strerrorname_np))]
    {
        let _ = eno;
        None
    }
}

fn alloc(ty: ErtsAlcType, size: usize, used_before_init: bool, permanent: bool) -> NonNull<u8> {
    if used_before_init {
        // SAFETY: malloc is available before `erts_alloc_init` and accepts this size.
        NonNull::new(unsafe { libc::malloc(size) }.cast()).expect("allocate errno table storage")
    } else if permanent {
        erts_alloc_permanent_cache_aligned(ty, size)
    } else {
        erts_alloc(ty, size)
    }
}

// Port of erts/emulator/beam/erl_errno_str.c:1123 (erts_errno_init), OTP-29.1.1.
pub(super) fn make_map(
    max_errno: i32,
    string_bytes: usize,
    used_before_init: bool,
) -> *const *const c_char {
    let arr_sz = (max_errno as usize + 1) * size_of::<*const c_char>();
    let storage = alloc(
        ErtsAlcType::ENO_MAP,
        arr_sz + string_bytes,
        used_before_init,
        true,
    );
    let map = storage.cast::<*const c_char>().as_ptr();
    let mut dst = storage.as_ptr().wrapping_add(arr_sz);
    let mut scratch = [0; UNKNOWN_ERRNO_BUF_SZ];
    // SAFETY: the single allocation contains `max_errno + 1` pointer slots followed by
    // the sum of these strings' byte counts, including their NUL terminators.
    unsafe {
        let name = write_unknown_errno(&mut scratch, 0);
        map.write(dst.cast());
        write_c_name(dst, name);
        dst = dst.add(name.len() + 1);

        for eno in 1..=max_errno {
            let name = errno_name(eno).unwrap_or_else(|| write_unknown_errno(&mut scratch, eno));
            map.add(eno as usize).write(dst.cast());
            write_c_name(dst, name);
            dst = dst.add(name.len() + 1);
        }
    }
    map.cast_const()
}

/// `errno_map[eno]`.
pub(super) fn map_name(map: &ErrnoMap, eno: i32) -> &'static CStr {
    // SAFETY: the range check in erl_errno_id covers this slot, and both the pointer array
    // and its NUL-terminated strings are permanent and immutable after erts_errno_init.
    unsafe { CStr::from_ptr(map.errno_map.add(eno as usize).read()) }
}

/// `errno_table = permanent_alloc(ERTS_ALC_T_ENO_TAB, sizeof(Hash))` and `hash_init`.
// Port of erts/emulator/beam/erl_errno_str.c:183 (init_hash_table), OTP-29.1.1.
pub(super) fn init_hash(
    used_before_init: bool,
    hash: impl FnOnce() -> Hash<ErrnoHash>,
) -> &'static mut Hash<ErrnoHash> {
    let table = alloc(
        ErtsAlcType::ENO_TAB,
        size_of::<Hash<ErrnoHash>>(),
        used_before_init,
        true,
    )
    .cast::<Hash<ErrnoHash>>();
    // SAFETY: the permanent allocation is aligned and large enough for a Hash, never freed,
    // and owned by `errno_table` alone.
    unsafe {
        table.as_ptr().write(hash());
        &mut *table.as_ptr()
    }
}

// Port of erts/emulator/beam/erl_errno_str.c:64 (ErtsErrnoEntry), OTP-29.1.1.
#[repr(C)]
pub(super) struct ErrnoEntry {
    bucket: HashBucket,
    eno: i32,
    str: [u8; 4],
}

impl HashEntry for ErrnoEntry {}

pub(super) struct ErrnoKey {
    eno: i32,
    entry: *mut ErrnoEntry,
}

/// `errno_hash`, `errno_cmp`, `errno_alloc` and `errno_free`.
pub(super) struct ErrnoHash;

impl HashFunctions for ErrnoHash {
    type Entry = ErrnoEntry;
    type Template<'a> = ErrnoKey;

    fn hash(&self, key: &ErrnoKey) -> HashValue {
        (key.eno as HashValue).wrapping_mul(268437017)
    }

    fn cmp(&self, key: &ErrnoKey, entry: &ErrnoEntry) -> bool {
        key.eno == entry.eno
    }

    fn alloc(&self, key: &ErrnoKey) -> *mut ErrnoEntry {
        key.entry
    }

    fn free(&self, _obj: *mut ErrnoEntry) {}
}

// Port of erts/emulator/beam/erl_errno_str.c:127 (make_errno_entry), OTP-29.1.1.
pub(super) fn make_errno_entry(eno: i32, name: &[u8], used_before_init: bool) -> ErrnoKey {
    let size = size_of::<ErrnoEntry>() + (name.len() + 1).saturating_sub(4);
    let entry = alloc(ErtsAlcType::ENO_ENTRY, size, used_before_init, false)
        .cast::<ErrnoEntry>()
        .as_ptr();
    // SAFETY: the fresh entry has the fixed header and enough trailing space for the name.
    unsafe {
        entry.write(ErrnoEntry {
            bucket: HashBucket::new(),
            eno,
            str: [0; 4],
        });
        write_c_name(
            entry
                .cast::<u8>()
                .add(std::mem::offset_of!(ErrnoEntry, str)),
            name,
        );
    }
    ErrnoKey { eno, entry }
}

// Port of erts/emulator/beam/erl_errno_str.c:107 (tolower_copy_estring), OTP-29.1.1.
unsafe fn write_c_name(dst: *mut u8, name: &[u8]) {
    // SAFETY: the caller provided `name.len() + 1` writable bytes.
    unsafe {
        for (index, &byte) in name.iter().enumerate() {
            dst.add(index).write(byte.to_ascii_lowercase());
        }
        dst.add(name.len()).write(0);
    }
}

/// `&hash_res->str[0]`.
// Port of erts/emulator/beam/erl_errno_str.c:1278 (erl_errno_id), OTP-29.1.1.
pub(super) fn entry_name(entry: *const ErrnoEntry) -> &'static CStr {
    let name = entry.wrapping_byte_add(std::mem::offset_of!(ErrnoEntry, str));
    // SAFETY: linked hash entries and their NUL-terminated names are permanent.
    unsafe { CStr::from_ptr(name.cast()) }
}

/// `hash_get(errno_table, &tmpl)` with `tmpl.eno = eno`.
// Port of erts/emulator/beam/erl_errno_str.c:1274 (erl_errno_id), OTP-29.1.1.
pub(super) fn hash_get(table: &Hash<ErrnoHash>, eno: i32) -> Option<*const ErrnoEntry> {
    let key = ErrnoKey {
        eno,
        entry: ptr::null_mut(),
    };
    table.get(&key).map(ptr::from_ref)
}

/// `hash_put(errno_table, entry)`; the entry of a thread that won a racing insert frees
/// this one.
// Port of erts/emulator/beam/erl_errno_str.c:1294 (erl_errno_id), OTP-29.1.1.
pub(super) fn hash_put(
    table: &mut Hash<ErrnoHash>,
    key: ErrnoKey,
    used_before_init: bool,
) -> *const ErrnoEntry {
    let entry = table.put(&key);
    if entry != key.entry {
        if used_before_init {
            // SAFETY: the losing entry is still owned by this call and came from malloc.
            unsafe { libc::free(key.entry.cast()) };
        } else {
            erts_free(
                ErtsAlcType::ENO_ENTRY,
                NonNull::new(key.entry.cast()).unwrap(),
            );
        }
    }
    entry
}
