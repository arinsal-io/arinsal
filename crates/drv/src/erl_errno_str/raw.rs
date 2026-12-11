//! Port of erts/emulator/beam/erl_errno_str.c (map, entries and allocator dispatch), OTP-29.1.1.

use super::{ErrnoMap, UNKNOWN_ERRNO_BUF_SZ, errno_name, write_unknown_errno};
use arinsal_alloc::ethread::{ErtsRwMtxStatic, EthrRwMutexLived, EthrRwMutexOptions};
use arinsal_alloc::hash::{Hash, HashBucket, HashEntry, HashFunctions, HashValue};
use arinsal_alloc::typed::{
    ErtsAlcType, erts_alloc_fnf, erts_alloc_permanent_cache_aligned, erts_free,
};
use std::cell::UnsafeCell;
use std::ffi::{CStr, c_char};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};

struct ErrnoTable(UnsafeCell<Option<usize>>);

// SAFETY: before late init only the startup thread accesses the table. After late init the
// errno rwmutex protects the table pointer and hash.
unsafe impl Sync for ErrnoTable {}

static ERRNO_TABLE: ErrnoTable = ErrnoTable(UnsafeCell::new(None));
static ERRNO_RWMTX: ErtsRwMtxStatic = ErtsRwMtxStatic::new();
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

// Port of erts/emulator/beam/erl_errno_str.c:1200 (rlock, runlock), OTP-29.1.1.
pub(super) fn with_table_read<T>(read: impl FnOnce(Option<usize>) -> T) -> T {
    let _guard = LATE_INIT_DONE
        .load(Ordering::Acquire)
        .then(|| ERRNO_RWMTX.get().read());
    // SAFETY: startup is single threaded. After late init the guard excludes writers.
    read(unsafe { *ERRNO_TABLE.0.get() })
}

// Port of erts/emulator/beam/erl_errno_str.c:1214 (rwlock, rwunlock), OTP-29.1.1.
pub(super) fn with_table_write<T>(write: impl FnOnce(&mut Option<usize>) -> T) -> T {
    let _guard = LATE_INIT_DONE
        .load(Ordering::Acquire)
        .then(|| ERRNO_RWMTX.get().write());
    // SAFETY: startup is single threaded. After late init the guard excludes readers and writers.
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
        erts_alloc_fnf(ty, size).expect("allocate errno entry")
    }
}

// Port of erts/emulator/beam/erl_errno_str.c:1123 (erts_errno_init), OTP-29.1.1.
pub(super) fn make_map(max_errno: i32, string_bytes: usize, used_before_init: bool) -> usize {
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
    map as usize
}

pub(super) fn map_name(map: &ErrnoMap, eno: i32) -> &'static CStr {
    // SAFETY: the range check in erl_errno_id covers this slot, and both the pointer array
    // and its NUL-terminated strings are permanent and immutable after erts_errno_init.
    unsafe { CStr::from_ptr((map.addr as *const *const c_char).add(eno as usize).read()) }
}

pub(super) fn init_hash(used_before_init: bool, hash: impl FnOnce() -> Hash) -> usize {
    let table = alloc(
        ErtsAlcType::ENO_TAB,
        size_of::<Hash>(),
        used_before_init,
        true,
    )
    .cast::<Hash>();
    // SAFETY: the permanent allocation is aligned and large enough for a Hash.
    unsafe { table.as_ptr().write(hash()) };
    table.as_ptr() as usize
}

// Port of erts/emulator/beam/erl_errno_str.c:64 (ErtsErrnoEntry), OTP-29.1.1.
#[repr(C)]
struct ErrnoEntry {
    bucket: HashBucket,
    eno: i32,
    str: [u8; 4],
}

impl HashEntry for ErrnoEntry {}

pub(super) struct ErrnoKey {
    eno: i32,
    entry: *mut ErrnoEntry,
}

struct ErrnoHash;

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

// Port of erts/emulator/beam/erl_errno_str.c:1278 (erl_errno_id), OTP-29.1.1.
pub(super) fn entry_name(entry: usize) -> &'static CStr {
    let name = (entry as *const u8).wrapping_add(std::mem::offset_of!(ErrnoEntry, str));
    // SAFETY: linked hash entries and their NUL-terminated names are permanent.
    unsafe { CStr::from_ptr(name.cast()) }
}

// Port of erts/emulator/beam/erl_errno_str.c:1274 (erl_errno_id), OTP-29.1.1.
pub(super) fn hash_get(table: usize, eno: i32) -> Option<usize> {
    // SAFETY: init_hash published the table. This is single-threaded startup or the caller
    // holds the read lock.
    let table = unsafe { &*(table as *const Hash) };
    let key = ErrnoKey {
        eno,
        entry: ptr::null_mut(),
    };
    table
        .get(&ErrnoHash, &key)
        .map(|entry| ptr::from_ref(entry) as usize)
}

// Port of erts/emulator/beam/erl_errno_str.c:1294 (erl_errno_id), OTP-29.1.1.
pub(super) fn hash_put(table: &mut usize, key: ErrnoKey, used_before_init: bool) -> usize {
    // SAFETY: init_hash published the table. This is single-threaded startup or the caller
    // holds the write lock.
    let table = unsafe { &mut *(*table as *mut Hash) };
    let entry = table.put(&ErrnoHash, &key);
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
    entry as usize
}
