//! OTP 29.1.1 native function ABI hosted in the Arinsal executable.
//! Port of erts/emulator/beam/erl_nif.c and erts/emulator/beam/erl_nif.h.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

mod binref;
pub mod erl_nif_api_funcs;
mod extras;
mod internal_test;
mod ioq;
mod iovec;
mod iterators;
mod raw;
mod res_monitor;
mod resources;
mod terms;
mod thread;
pub use terms::{
    enif_alloc, enif_alloc_binary, enif_compare, enif_consume_timeslice, enif_free, enif_get_int,
    enif_get_int64, enif_get_list_cell, enif_get_list_length, enif_get_local_pid,
    enif_get_local_port, enif_get_long, enif_get_map_size, enif_get_map_value, enif_get_string,
    enif_get_string_length, enif_get_tuple, enif_get_uint, enif_get_uint64,
    enif_has_pending_exception, enif_inspect_binary, enif_inspect_iolist_as_binary, enif_is_atom,
    enif_is_binary, enif_is_empty_list, enif_is_exception, enif_is_identical, enif_is_list,
    enif_is_map, enif_is_number, enif_is_pid_undefined, enif_is_ref, enif_make_atom,
    enif_make_atom_len, enif_make_badarg, enif_make_binary, enif_make_copy, enif_make_double,
    enif_make_existing_atom, enif_make_int, enif_make_int64, enif_make_list_cell,
    enif_make_list_from_array, enif_make_map_from_arrays, enif_make_map_put, enif_make_new_binary,
    enif_make_ref, enif_make_string, enif_make_string_len, enif_make_sub_binary,
    enif_make_tuple_from_array, enif_make_uint, enif_make_uint64, enif_make_ulong,
    enif_raise_exception, enif_realloc, enif_realloc_binary, enif_release_binary,
    enif_set_pid_undefined,
};
pub use thread::{
    ErlNifCond, ErlNifMutex, ErlNifRWLock, ErlNifTSDKey, ErlNifThreadOpts, ErlNifTid,
    enif_cond_broadcast, enif_cond_create, enif_cond_destroy, enif_cond_name, enif_cond_signal,
    enif_cond_wait, enif_equal_tids, enif_mutex_create, enif_mutex_destroy, enif_mutex_lock,
    enif_mutex_name, enif_mutex_trylock, enif_mutex_unlock, enif_rwlock_create,
    enif_rwlock_destroy, enif_rwlock_name, enif_rwlock_rlock, enif_rwlock_runlock,
    enif_rwlock_rwlock, enif_rwlock_rwunlock, enif_rwlock_tryrlock, enif_rwlock_tryrwlock,
    enif_thread_create, enif_thread_exit, enif_thread_join, enif_thread_name,
    enif_thread_opts_create, enif_thread_opts_destroy, enif_thread_self, enif_tsd_get,
    enif_tsd_key_create, enif_tsd_key_destroy, enif_tsd_set,
};

pub use extras::{
    enif_alloc_env, enif_clear_env, enif_cpu_time, enif_free_env, enif_make_unique_integer,
    enif_monotonic_time, enif_now_time, enif_term_to_binary,
};
pub use ioq::{
    ERL_NIF_IOQ_NORMAL, ErlNifIOQueue, enif_ioq_create, enif_ioq_deq, enif_ioq_destroy,
    enif_ioq_enq_binary, enif_ioq_enqv, enif_ioq_peek, enif_ioq_peek_head, enif_ioq_size,
};
pub use iovec::{ErlNifIOVec, SysIOVec, enif_free_iovec, enif_inspect_iovec};
pub use iterators::{
    ERL_NIF_MAP_ITERATOR_FIRST, ErlNifMapIterator, enif_map_iterator_create,
    enif_map_iterator_destroy, enif_map_iterator_get_pair, enif_map_iterator_next,
};
pub use raw::{
    ErtsGetNowCpuFn, ErtsGetNowMicrosFn, ErtsNapiConvertTimeUnitFn, ErtsNapiMonotonicTimeFn,
    ErtsNapiTimeOffsetFn, ErtsProcSigSendDemonitorFn, ErtsProcSigSendMonitorFn,
    adopt_allocated_resource, enif_self, erts_nif_execute_on_halt, with_callback_resource,
};
pub use res_monitor::{
    ResourceMonitor, enif_demonitor_process, enif_monitor_process, erts_fire_nif_monitor,
    erts_nif_demonitored, monitored_resource_ref, monitored_resource_type, remove_resource_monitor,
    resource_monitor, resource_monitor_not_sent,
};
pub use resources::{
    LibraryRefs, enif_alloc_resource, enif_get_resource, enif_init_resource_type,
    enif_keep_resource, enif_make_resource, enif_open_resource_type, enif_open_resource_type_x,
    enif_release_resource, enif_sizeof_resource, erts_nif_call_tab_lock, resource_data_for_type,
    resource_down, resource_magic_orig_size, resource_stop, resource_stop_data, resource_term,
    resource_type_atoms,
};

// C ABI entry points implemented by shim.c and resolved by dynamically loaded NIFs.
pub const C_SHIM_EXPORTS: &[&str] = &[
    "enif_make_tuple",
    "enif_make_list",
    "enif_set_option",
    "enif_dlopen",
    "enif_dlsym",
    "enif_mutex_create",
    "enif_mutex_destroy",
    "enif_mutex_trylock",
    "enif_mutex_lock",
    "enif_mutex_unlock",
    "enif_mutex_name",
    "enif_cond_create",
    "enif_cond_destroy",
    "enif_cond_signal",
    "enif_cond_broadcast",
    "enif_cond_wait",
    "enif_cond_name",
    "enif_rwlock_create",
    "enif_rwlock_destroy",
    "enif_rwlock_tryrlock",
    "enif_rwlock_rlock",
    "enif_rwlock_runlock",
    "enif_rwlock_tryrwlock",
    "enif_rwlock_rwlock",
    "enif_rwlock_rwunlock",
    "enif_rwlock_name",
    "enif_tsd_key_create",
    "enif_tsd_key_destroy",
    "enif_tsd_set",
    "enif_tsd_get",
    "enif_thread_opts_create",
    "enif_thread_opts_destroy",
    "enif_thread_create",
    "enif_thread_self",
    "enif_equal_tids",
    "enif_thread_exit",
    "enif_thread_join",
    "enif_thread_name",
    "enif_system_info",
    "enif_fprintf",
    "enif_snprintf",
    "enif_vfprintf",
    "enif_vsnprintf",
    "enif_ioq_create",
    "enif_ioq_destroy",
    "enif_ioq_enq_binary",
    "enif_ioq_enqv",
    "enif_ioq_size",
    "enif_ioq_deq",
    "enif_ioq_peek",
    "enif_ioq_peek_head",
    "enif_inspect_iovec",
    "enif_free_iovec",
];

use crate::raw::{cstr, deref, deref_mut};
use arinsal_term::exc::ExcFields;
use arinsal_term::{HeapAlloc, MagicBin, Node, ProcessHeap, Term, WritableBinary};
pub(crate) use libloading::os::unix::Library;
use std::cell::UnsafeCell;
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::mem::ManuallyDrop;
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::{Arc, Mutex, Weak};

#[allow(non_upper_case_globals)]
mod layout {
    include!(concat!(env!("OUT_DIR"), "/layout.rs"));
}

/// Installed OTP 29 NIF callback signature.
pub type NifFn = unsafe extern "C" fn(*mut ErlNifEnv, c_int, *const Term) -> Term;
type LoadFn = unsafe extern "C" fn(*mut ErlNifEnv, *mut *mut c_void, Term) -> c_int;
/// C ABI of an upgrade callback.
pub type UpgradeFn =
    unsafe extern "C" fn(*mut ErlNifEnv, *mut *mut c_void, *mut *mut c_void, Term) -> c_int;
type UnloadFn = unsafe extern "C" fn(*mut ErlNifEnv, *mut c_void);
#[repr(C)]
struct EntryVersion {
    major: c_int,
    minor: c_int,
}
#[repr(C)]
struct EntryBase {
    major: c_int,
    minor: c_int,
    name: *const c_char,
    num_of_funcs: c_int,
    funcs: *const c_void,
    load: Option<LoadFn>,
    reload: Option<LoadFn>,
    upgrade: Option<UpgradeFn>,
    unload: Option<UnloadFn>,
}
#[repr(C)]
struct ErlNifFuncV1 {
    name: *const c_char,
    arity: c_uint,
    fptr: Option<NifFn>,
}

/// ABI mirror of OTP's function entry.
#[repr(C)]
pub struct ErlNifFunc {
    name: *const c_char,
    arity: c_uint,
    fptr: Option<NifFn>,
    flags: c_uint,
}
/// ABI mirror of OTP's library entry.
#[repr(C)]
pub struct ErlNifEntry {
    major: c_int,
    minor: c_int,
    name: *const c_char,
    num_of_funcs: c_int,
    funcs: *const ErlNifFunc,
    load: Option<LoadFn>,
    reload: Option<LoadFn>,
    upgrade: Option<UpgradeFn>,
    unload: Option<UnloadFn>,
    vm_variant: *const c_char,
    options: c_uint,
    resource_init_size: usize,
    min_erts: *const c_char,
}
/// The load callback of an [`ErlNifEntry`].
pub type NifLoadFn = LoadFn;
/// The unload callback of an [`ErlNifEntry`].
pub type NifUnloadFn = UnloadFn;
impl ErlNifFunc {
    /// A function entry of a static library (`{name, arity, fptr, flags}` in a C `ErlNifFunc`
    /// array).
    pub const fn new(
        name: &'static std::ffi::CStr,
        arity: c_uint,
        fptr: NifFn,
        flags: c_uint,
    ) -> Self {
        Self {
            name: name.as_ptr(),
            arity,
            fptr: Some(fptr),
            flags,
        }
    }
}
impl ErlNifEntry {
    /// The entry `ERL_NIF_INIT(NAME, FUNCS, LOAD, NULL, UPGRADE, UNLOAD)` builds for a static
    /// library.
    // Port of erts/emulator/beam/erl_nif.h:420-444 (ERL_NIF_INIT), OTP-29.1.1.
    pub const fn new(
        name: &'static std::ffi::CStr,
        funcs: &'static [ErlNifFunc],
        load: Option<LoadFn>,
        upgrade: Option<UpgradeFn>,
        unload: Option<UnloadFn>,
    ) -> Self {
        Self {
            major: 2,
            minor: 18,
            name: name.as_ptr(),
            num_of_funcs: funcs.len() as c_int,
            funcs: funcs.as_ptr(),
            load,
            reload: None,
            upgrade,
            unload,
            vm_variant: c"beam.vanilla".as_ptr(),
            options: 1,
            resource_init_size: size_of::<ErlNifResourceTypeInit>(),
            min_erts: c"erts-14.0".as_ptr(),
        }
    }
}
impl ErlNifEntry {
    /// The module the library is for (`entry->name`).
    pub fn name(&self) -> &'static std::ffi::CStr {
        // SAFETY: an entry is built by `ErlNifEntry::new` from a static string.
        unsafe { std::ffi::CStr::from_ptr(self.name) }
    }

    /// Whether `nif_funcs` contains `name/arity`.
    pub fn has_function(&self, name: &str, arity: u32) -> bool {
        raw::entry_has_function(self.funcs, self.num_of_funcs.max(0) as usize, name, arity)
    }
}
// SAFETY: a static entry and its function table are immutable data pointing to static strings
// and functions, as the `static ErlNifEntry` of a C library.
unsafe impl Sync for ErlNifFunc {}
// SAFETY: as for `ErlNifFunc`.
unsafe impl Sync for ErlNifEntry {}
/// ABI mirror of OTP's binary descriptor.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ErlNifBinary {
    /// Number of bytes.
    pub size: usize,
    /// Byte pointer.
    pub data: *mut u8,
    ref_bin: *mut c_void,
    spare: [*mut c_void; 2],
}
impl Default for ErlNifBinary {
    fn default() -> Self {
        Self {
            size: 0,
            data: ptr::null_mut(),
            ref_bin: ptr::null_mut(),
            spare: [ptr::null_mut(); 2],
        }
    }
}
/// `ErlNifResourceDtor`.
pub type DtorFn = unsafe extern "C" fn(*mut ErlNifEnv, *mut c_void);
/// `ErlNifResourceStop`.
pub type StopFn = unsafe extern "C" fn(*mut ErlNifEnv, *mut c_void, c_int, c_int);
/// `ErlNifResourceDown`.
pub type DownFn = unsafe extern "C" fn(*mut ErlNifEnv, *mut c_void, *mut c_void, *mut c_void);
/// `ErlNifResourceDynCall`.
pub type DyncallFn = unsafe extern "C" fn(*mut ErlNifEnv, *mut c_void, *mut c_void);

/// ABI mirror of OTP's resource callbacks.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct ErlNifResourceTypeInit {
    pub dtor: Option<DtorFn>,
    pub stop: Option<StopFn>,
    pub down: Option<DownFn>,
    pub members: c_int,
    pub dyncall: Option<DyncallFn>,
}
impl ErlNifResourceTypeInit {
    /// `{dtor, stop, down}` with `members = 3` (`enif_open_resource_type_x`).
    pub const fn with_stop_and_down(
        dtor: Option<DtorFn>,
        stop: Option<StopFn>,
        down: Option<DownFn>,
    ) -> Self {
        Self {
            dtor,
            stop,
            down,
            members: 3,
            dyncall: None,
        }
    }
}
macro_rules! layout_check {
    ($ty:ident, $size:ident, $($field:ident => $off:ident),+ $(,)?) => {
        const _: () = assert!(size_of::<$ty>() == layout::$size);
        $(const _: () = assert!(std::mem::offset_of!($ty, $field) == layout::$off);)+
    };
}
layout_check!(ErlNifFunc, SIZE_ErlNifFunc, name => OFF_ErlNifFunc_name,
    arity => OFF_ErlNifFunc_arity, fptr => OFF_ErlNifFunc_fptr, flags => OFF_ErlNifFunc_flags);
layout_check!(ErlNifEntry, SIZE_ErlNifEntry, major => OFF_ErlNifEntry_major,
    minor => OFF_ErlNifEntry_minor, name => OFF_ErlNifEntry_name,
    num_of_funcs => OFF_ErlNifEntry_num_of_funcs, funcs => OFF_ErlNifEntry_funcs,
    load => OFF_ErlNifEntry_load, reload => OFF_ErlNifEntry_reload,
    upgrade => OFF_ErlNifEntry_upgrade, unload => OFF_ErlNifEntry_unload,
    vm_variant => OFF_ErlNifEntry_vm_variant, options => OFF_ErlNifEntry_options,
    resource_init_size => OFF_ErlNifEntry_sizeof_ErlNifResourceTypeInit,
    min_erts => OFF_ErlNifEntry_min_erts);
layout_check!(ErlNifBinary, SIZE_ErlNifBinary, size => OFF_ErlNifBinary_size,
    data => OFF_ErlNifBinary_data, ref_bin => OFF_ErlNifBinary_ref_bin,
    spare => OFF_ErlNifBinary___spare__);
layout_check!(ErlNifResourceTypeInit, SIZE_ErlNifResourceTypeInit,
    dtor => OFF_ErlNifResourceTypeInit_dtor, stop => OFF_ErlNifResourceTypeInit_stop,
    down => OFF_ErlNifResourceTypeInit_down, members => OFF_ErlNifResourceTypeInit_members,
    dyncall => OFF_ErlNifResourceTypeInit_dyncall);
const _: () = assert!(size_of::<Term>() == layout::SIZE_ERL_NIF_TERM);

/// `MIN_HEAP_FRAG_SZ` (erl_nif.c): the extra words of a heap fragment `alloc_heap_heavy` adds.
const MIN_HEAP_FRAG_SZ: usize = 200;

/// The heap fields of `struct enif_environment_t`: `proc`, `hp`, `hp_end` and
/// `heap_frag`.
///
/// Port of erts/emulator/beam/global.h:57-72 (struct enif_environment_t), OTP-29.1.1.
#[repr(C)]
pub(crate) struct EnvHeap {
    /// The address of the process allocation, whose heap fields form its prefix.
    proc: *mut c_void,
    hp: *mut u64,
    hp_end: *mut u64,
    heap_frag: *mut arinsal_term::message::HeapFragment,
}
impl EnvHeap {
    // Port of erts/emulator/beam/erl_nif.c (enif_self), OTP-29.1.1.
    fn process_pid(&self) -> Option<Term> {
        let id = term(
            self.proc_ref()
                .abi
                .common
                .id
                .load(std::sync::atomic::Ordering::Relaxed),
        );
        (id.is_pid() && id != arinsal_term::ptab::INVALID_PID).then_some(id)
    }

    pub(crate) fn proc_mut(&mut self) -> &mut ProcessHeap {
        // SAFETY: `erts_pre_nif` ties `proc` to the running process for the whole callback.
        deref_mut(self.proc.cast())
    }
    fn proc_ref(&self) -> &ProcessHeap {
        // SAFETY: `erts_pre_nif` ties `proc` to the running process for the whole callback.
        deref(self.proc.cast())
    }
    /// Port of erts/emulator/beam/erl_nif.c:207-215 (alloc_heap), OTP-29.1.1.
    #[inline(always)]
    fn alloc_heap(&mut self, need: usize) -> *mut u64 {
        let hp = self.hp;
        let end = hp.wrapping_add(need);
        if end <= self.hp_end {
            self.hp = end;
            return hp;
        }
        self.alloc_heap_heavy(need, hp)
    }
    /// Port of erts/emulator/beam/erl_nif.c:217-237 (alloc_heap_heavy), OTP-29.1.1.
    #[cold]
    fn alloc_heap_heavy(&mut self, need: usize, hp: *mut u64) -> *mut u64 {
        self.hp = hp;
        self.flush_env();
        let hp = self
            .proc_mut()
            .heap_fragment_with_extra(need, MIN_HEAP_FRAG_SZ);
        let (fragment, mem, _, alloc_size) =
            self.proc_ref().mbuf_head().expect("erts_heap_alloc MBUF");
        self.heap_frag = fragment;
        self.hp = hp.wrapping_add(need);
        self.hp_end = mem.wrapping_add(alloc_size);
        hp
    }
    /// Port of erts/emulator/beam/erl_nif.c:571-590 (flush_env), OTP-29.1.1: write the cached
    /// heap pointers back so an ordinary `HAlloc` can run.
    pub(crate) fn flush_env(&mut self) {
        if self.heap_frag.is_null() {
            debug_assert_eq!(self.hp_end, self.proc_ref().heap_limit());
            debug_assert!(self.hp >= self.proc_ref().abi.htop);
            let top = self.hp;
            self.proc_mut().abi.htop = top;
        } else {
            let (fragment, mem, _, _) = self
                .proc_ref()
                .mbuf_head()
                .expect("the active heap fragment");
            debug_assert_eq!(fragment, self.heap_frag);
            let usz = (self.hp as usize - mem as usize) / 8;
            self.proc_mut().set_mbuf_head_used(usz);
        }
    }
    /// Port of erts/emulator/beam/erl_nif.c:592-607 (cache_env), OTP-29.1.1: reload the
    /// heap pointers after an ordinary `HAlloc`.
    pub(crate) fn cache_env(&mut self) {
        match self.proc_ref().mbuf_head() {
            None => {
                self.heap_frag = ptr::null_mut();
                self.hp = self.proc_ref().abi.htop;
                self.hp_end = self.proc_ref().heap_limit();
            }
            Some((fragment, mem, used, alloc_size)) => {
                self.heap_frag = fragment;
                self.hp = mem.wrapping_add(used);
                self.hp_end = mem.wrapping_add(alloc_size);
            }
        }
    }

    /// `env->proc->freason` / `fvalue`.
    pub(crate) fn exc_mut(&mut self) -> &mut ExcFields {
        &mut self.proc_mut().abi.exc
    }
    pub(crate) fn exc(&self) -> &ExcFields {
        &self.proc_ref().abi.exc
    }
}
impl HeapAlloc for EnvHeap {
    #[inline(always)]
    fn alloc(&mut self, n: usize) -> Option<*mut u64> {
        Some(self.alloc_heap(n))
    }
    fn alloc_fragment_only(&mut self, n: usize) -> Option<*mut u64> {
        // Port of erts/emulator/beam/erl_nif.c (flush_env; HAlloc; cache_env), OTP-29.1.1.
        self.flush_env();
        let hp = self.proc_mut().alloc_fragment_only(n);
        self.cache_env();
        hp
    }
    fn words_left(&self) -> Option<usize> {
        Some((self.hp_end as usize).saturating_sub(self.hp as usize) / 8)
    }
    fn hrelease(&mut self, endp: *mut u64, ptr: *mut u64) {
        if ptr != endp {
            debug_assert_eq!(self.hp, endp);
            self.hp = ptr;
        }
    }
    fn retain_binary(&mut self, x: Arc<arinsal_term::RefcBinary>) {
        self.proc_mut().retain_binary(x);
    }
    fn link_bin_ref(
        &mut self,
        bin_ref: *mut u64,
        writable: bool,
        overhead_words: u64,
        owner: Option<arinsal_term::OwnedBinaryRef>,
    ) {
        self.proc_mut()
            .link_bin_ref(bin_ref, writable, overhead_words, owner);
    }
    fn add_bin_vheap(&mut self, words: u64) {
        self.proc_mut().add_bin_vheap(words);
    }
    fn retain_writable_binary(&mut self, x: Arc<WritableBinary>) {
        self.proc_mut().retain_writable_binary(x);
    }
    fn retain_writable_binary_with_apparent_size(
        &mut self,
        x: Arc<WritableBinary>,
        apparent_size_bits: usize,
    ) {
        self.proc_mut()
            .retain_writable_binary_with_apparent_size(x, apparent_size_bits);
    }
    fn update_writable_binary_overhead(
        &mut self,
        source: Term,
        old_size_bits: usize,
        new_size_bits: usize,
    ) {
        self.proc_mut()
            .update_writable_binary_overhead(source, old_size_bits, new_size_bits);
    }
    fn supports_writable_binary(&self) -> bool {
        self.proc_ref().supports_writable_binary()
    }
    fn link_node(&mut self, thing: *mut u64, x: Node) {
        self.proc_mut().link_node(thing, x);
    }
    fn link_magic_ref(&mut self, thing: *mut u64, x: MagicBin) {
        self.proc_mut().link_magic_ref(thing, x);
    }
    fn supports_magic(&self) -> bool {
        self.proc_ref().supports_magic()
    }
}

#[repr(C)]
#[derive(Default)]
// Port of erts/emulator/beam/erl_nif.c (ErtsNifOnHaltData), OTP-29.1.1.
struct ErtsNifOnHaltData {
    next: *mut ErtsNifOnHaltData,
    prev: *mut ErtsNifOnHaltData,
    callback: Option<extern "C" fn(*mut c_void)>,
}

#[repr(C)]
#[derive(Default)]
struct EnvOptions {
    flags: c_int,
    on_halt: ErtsNifOnHaltData,
    on_unload_thread: Option<extern "C" fn(*mut c_void)>,
}

const ERTS_MOD_NIF_FLG_LOADING: c_int = 1 << 0;
const ERTS_MOD_NIF_FLG_DELAY_HALT: c_int = 1 << 1;
const ERTS_MOD_NIF_FLG_ON_HALT: c_int = 1 << 2;

/// The C callback environment. Its pointers refer to the current process and its NIF owner.
// Port of erts/emulator/beam/global.h (struct enif_environment_t), OTP-29.1.1.
#[repr(C)]
pub struct ErlNifEnv {
    mod_nif: *const ErtsModuleNif,
    heap: EnvHeap,
    /// Temporary objects of the call (`alloc_tmp_obj`).
    tmp_obj_list: raw::TmpObjList,
    /// `exception_thrown`: `enif_raise_exception` left the reason in `env->proc->fvalue`.
    exception_thrown: bool,
    /// `env->tracee`, a borrowed Process pointer for the duration of a tracer callback.
    tracee: *const c_void,
    /// The process's exit state after `erts_post_nif`.
    pub exiting: bool,
}

const _: () = assert!(
    std::mem::offset_of!(ErlNifEnv, mod_nif)
        == std::mem::offset_of!(arinsal_erts_process::ErtsNifEnvHead, mod_nif)
);

impl ErlNifEnv {
    /// Pointer to this environment's `ErtsNifEnvHead` prefix for `esdp->current_nif`.
    #[inline(always)]
    pub fn as_nif_env_head(&self) -> *const arinsal_erts_process::ErtsNifEnvHead {
        std::ptr::from_ref(self).cast()
    }

    /// Process identifier associated with this environment, if it belongs to a process call.
    pub fn process_pid(&self) -> Option<Term> {
        self.heap.process_pid()
    }

    fn module_nif(&self) -> Option<&ErtsModuleNif> {
        (!self.mod_nif.is_null()).then(|| raw::deref(self.mod_nif))
    }

    fn new(
        mod_nif: *const ErtsModuleNif,
        proc: *mut c_void,
        hp: *mut u64,
        hp_end: *mut u64,
        tracee: *const c_void,
    ) -> Self {
        Self {
            mod_nif,
            heap: EnvHeap {
                proc,
                hp,
                hp_end,
                heap_frag: ptr::null_mut(),
            },
            tracee,
            exception_thrown: false,
            exiting: false,
            tmp_obj_list: raw::TmpObjList::default(),
        }
    }

    /// Detach the independent environment's `heap_frag` chain for `erts_create_message_from_nif_env`.
    // Port of erts/emulator/beam/erl_nif.c:815-841 (erts_create_message_from_nif_env), OTP-29.1.1.
    pub fn take_message_heap(&mut self) -> Option<arinsal_term::message::NodeFragment> {
        assert!(self.process_pid().is_none());
        self.heap.flush_env();
        let fragment = arinsal_term::message::NodeFragment::from_nif_process(self.heap.proc_mut());
        // `MBUF(&menv->phony_proc)` is now empty; reset `heap_frag`, `hp`, `hp_end` so no cursor
        // dangles into the transferred fragment.
        self.heap.cache_env();
        fragment
    }
    /// `erts_pre_nif`: bind an environment to the process heap `p` (`env->proc`) and cache
    /// `HEAP_TOP(p)` / `HEAP_LIMIT(p)` in `hp` / `hp_end`. [`ErlNifEnv::post_nif`] must run
    /// before anything else allocates on `p`.
    ///
    /// Port of erts/emulator/beam/erl_nif.c:249-282 (erts_pre_nif), OTP-29.1.1.
    pub fn pre_nif(p: &mut ProcessHeap) -> Self {
        Self::new(
            ptr::null(),
            ptr::from_mut(p).cast(),
            p.abi.htop,
            p.heap_limit(),
            ptr::null(),
        )
    }

    /// `erts_post_nif`: write the cached heap pointers back to the process (`full_flush_env`)
    /// and free the temporary objects of the call (`free_tmp_objs`, by drop).
    ///
    /// Port of erts/emulator/beam/erl_nif.c:350-355 (erts_post_nif) and erl_nif.c:546-552
    /// (full_flush_env), OTP-29.1.1. A dirty call's shadow heap is flushed into the real
    /// process by the dirty executor (`erts_flush_dirty_shadow_proc`).
    pub fn post_nif(mut self) -> bool {
        self.flush_env();
        self.exception_thrown
    }

    /// Release the temporary objects that are valid only during the callback.
    // Port of erts/emulator/beam/erl_nif.c (free_tmp_objs), OTP-29.1.1.
    #[inline]
    pub fn free_tmp_objs(&mut self) {
        self.tmp_obj_list.free_tmp_objs();
    }

    /// Allocate a temporary object of the call, freed by `free_tmp_objs`.
    // Port of erts/emulator/beam/erl_nif.c (alloc_tmp_obj, is_proc_bound), OTP-29.1.1.
    fn alloc_tmp_obj(&mut self, size: usize) -> &mut [u8] {
        let proc_bound = !self.mod_nif.is_null();
        self.tmp_obj_list.alloc_tmp_obj(proc_bound, size)
    }

    /// Flushes the heap cursors before a dirty call merges its shadow back into the process.
    // Port of erts/emulator/beam/erl_nif.c:546-552 (full_flush_env), OTP-29.1.1.
    pub fn flush_env(&mut self) {
        self.heap.flush_env();
    }

    /// Whether this call raised an exception with `enif_raise_exception`.
    pub fn exception_thrown(&self) -> bool {
        self.exception_thrown
    }

    /// The heap bound to this NIF environment.
    pub fn process_heap(&self) -> &ProcessHeap {
        self.heap.proc_ref()
    }
}

/// `enif_msg_environment_t`: a callback environment and its invalid-PID phony process.
// Port of erts/emulator/beam/erl_nif.c (setup_nif_env, pre_nif_noproc), OTP-29.1.1.
#[repr(C)]
pub struct NifMessageEnv {
    env: ErlNifEnv,
    phony_proc: ManuallyDrop<ProcessHeap>,
}

impl NifMessageEnv {
    /// Set up a phony process for an environment allocated by `enif_alloc_env`.
    pub fn new() -> Self {
        Self::with_module(ptr::null(), ptr::null())
    }

    fn with_module(mod_nif: *const ErtsModuleNif, tracee: *const c_void) -> Self {
        let phony_proc = ProcessHeap::nif_phony_process();
        let top = phony_proc.abi.htop;
        let env = ErlNifEnv::new(mod_nif, ptr::null_mut(), top, top, tracee);
        Self { env, phony_proc }
    }

    /// Set `env->proc` after the message environment has reached its callback address.
    pub fn env(&mut self) -> &mut ErlNifEnv {
        self.env.heap.proc = ptr::from_mut(&mut *self.phony_proc).cast();
        &mut self.env
    }
}

impl Default for NifMessageEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for NifMessageEnv {
    // Port of erts/emulator/beam/erl_nif.c (post_nif_noproc, enif_clear_env), OTP-29.1.1.
    fn drop(&mut self) {
        self.env.free_tmp_objs();
        self.phony_proc.clear_nif_message_heap();
    }
}

/// `ErlNifEnv.tracee`, or NULL when this is an ordinary NIF environment.
pub fn env_tracee(env: *mut ErlNifEnv) -> *const c_void {
    if env.is_null() {
        ptr::null()
    } else {
        raw::deref(env).tracee
    }
}

/// Publish the environment's heap cursors before a process-bound runtime operation.
// Port of erts/emulator/beam/erl_nif.c:571-590 (flush_env), OTP-29.1.1.
pub fn flush_env(env: *mut ErlNifEnv) {
    raw::deref_mut(env).flush_env();
}

/// Reload the environment's heap cursors after a process-bound runtime operation.
// Port of erts/emulator/beam/erl_nif.c:592-607 (cache_env), OTP-29.1.1.
pub fn cache_env(env: *mut ErlNifEnv) {
    raw::deref_mut(env).heap.cache_env();
}

/// Take the message heap chain from a process-independent environment.
// Port of erts/emulator/beam/erl_nif.c:815-841 (erts_create_message_from_nif_env), OTP-29.1.1.
pub fn take_message_heap(env: *mut ErlNifEnv) -> Option<arinsal_term::message::NodeFragment> {
    if env.is_null() {
        return None;
    }
    raw::deref_mut(env).take_message_heap()
}

/// `make_copy(dst_env, src_term, &copy_sz)`: size `src_term` once, add the words to `copy_sz`,
/// and copy it into `dst_env`.
// Port of erts/emulator/beam/erl_nif.c:843-858 (make_copy), OTP-29.1.1.
pub fn make_copy_counted(dst_env: *mut ErlNifEnv, src_term: Term, copy_sz: &mut usize) -> Term {
    if src_term.is_immed() {
        return src_term;
    }
    let sz = arinsal_term::size_object(src_term);
    *copy_sz += sz;
    arinsal_term::copy_struct(src_term, &mut raw::deref_mut(dst_env).heap, sz)
}
/// Module name and argument term passed to the load callback.
pub struct LoadInfo<'a> {
    pub module: &'a str,
    pub term: Term,
}
/// Checked NIF load or call failure.
#[derive(Debug)]
pub enum NifError {
    /// `dlopen` failed. The string is `dlerror()`.
    Link(String),
    /// `nif_init` / `_nif_init` was not found. The string is `dlerror()`.
    MissingInit(String),
    /// Entry metadata is incompatible with OTP 29.1.1.
    /// The string is the `bad_lib` text erts would return.
    BadLibrary(String),
    /// Load callback rejected the load information.
    LoadRejected(i32),
    /// The new library does not provide an upgrade callback.
    UpgradeUnsupported,
    /// Upgrade callback rejected the load information.
    UpgradeRejected(i32),
}
impl std::fmt::Display for NifError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for NifError {}

/// A library callback with the same input and output contract as a BIF.
#[derive(Clone)]
pub struct NifFunction {
    pub name: String,
    pub arity: u32,
    pub fptr: NifFn,
    pub flags: u32,
    /// The owner when the function table is used by a standalone NIF caller.
    standalone: Weak<ErtsModuleNif>,
}
impl NifFunction {
    /// Invoke on the process heap `p`. An exception returns `THE_NON_VALUE` with the reason in
    /// `p`'s `freason`/`fvalue`, as `beam_jit_call_nif` sees it.
    ///
    pub fn call(&self, p: &mut ProcessHeap, args: &[Term]) -> Term {
        if args.len() != self.arity as usize {
            // BIF_ERROR(p, BADARG) (bif.h).
            p.abi.exc.freason = arinsal_term::exc::EXC_BADARG;
            return Term::NON_VALUE;
        }
        let lib = self.standalone.upgrade().expect("a loaded standalone NIF");
        let mut env = raw::pre_nif_standalone(&lib, p);
        let result = lib.call(&mut env, self.fptr, (args.as_ptr(), args.len()));
        if env.post_nif() {
            return Term::NON_VALUE;
        }
        result
    }
}
use raw::call_fptr;

/// `ERL_NIF_DIRTY_JOB_CPU_BOUND` from erl_nif.h.
pub const ERL_NIF_DIRTY_JOB_CPU_BOUND: u32 = 1;
/// `ERL_NIF_DIRTY_JOB_IO_BOUND` from erl_nif.h.
pub const ERL_NIF_DIRTY_JOB_IO_BOUND: u32 = 2;
/// `ERL_NIF_SELECT_READ` from erl_nif.h.
pub const ERL_NIF_SELECT_READ: c_int = 1;
/// `ERL_NIF_SELECT_WRITE` from erl_nif.h.
pub const ERL_NIF_SELECT_WRITE: c_int = 1 << 1;
/// `ERL_NIF_SELECT_STOP` from erl_nif.h.
pub const ERL_NIF_SELECT_STOP: c_int = 1 << 2;
/// `ERL_NIF_LATIN1` (`ErlNifCharEncoding`) from erl_nif.h.
pub const ERL_NIF_LATIN1: c_int = 1;
/// `ERL_NIF_RT_CREATE` from erl_nif.h.
pub const ERL_NIF_RT_CREATE: c_int = 1;
/// `ERL_NIF_RT_TAKEOVER` from erl_nif.h.
pub const ERL_NIF_RT_TAKEOVER: c_int = 2;
/// `ERL_NIF_THR_NORMAL_SCHEDULER` from erl_nif.h.
pub const ERL_NIF_THR_NORMAL_SCHEDULER: c_int = 1;

/// The fields of `erl_module_nif` used by the C NIF API.
// Port of erts/emulator/beam/erl_nif.c (struct erl_module_nif), OTP-29.1.1.
#[repr(C)]
pub struct ErtsModuleNif {
    /// Prefix read by `set_alloc_tag` (`erts_nif_get_module(env->mod_nif)->module`).
    head: arinsal_erts_process::ErtsNifModHead,
    /// Flags and halt callbacks set by `enif_set_option` during load.
    options: UnsafeCell<EnvOptions>,
    /// The `dlopen` handle, released by [`ErtsModuleNif::close`].
    library: Mutex<Option<Arc<Library>>>,
    closed: AtomicBool,
    module: String,
    functions: Vec<NifFunction>,
    load: Option<LoadFn>,
    upgrade: Option<UpgradeFn>,
    unload: Option<UnloadFn>,
    /// `erl_module_nif.priv_data`, which an upgrade of a newer library may replace.
    priv_data: AtomicPtr<c_void>,
    /// Resource types opened during this load (`opened_rt_list`).
    opened_rt_list: Mutex<Vec<resources::OpenedType>>,
}

const _: () = assert!(std::mem::offset_of!(ErtsModuleNif, head) == 0);
const _: () = assert!(std::mem::offset_of!(ErtsModuleNif, options) == 8);

impl ErtsModuleNif {
    /// Clear the owning module atom once the module instance is unloaded (`nif->mod = NULL`).
    // Port of erts/emulator/beam/erl_nif.c:5350 (`erts_unload_nif`), OTP-29.1.1.
    pub fn clear_module_atom(&self) {
        self.head.module_atom.store(
            arinsal_erts_process::ERTS_NIF_MOD_UNLOADED,
            Ordering::Release,
        );
    }

    /// Discard the resource types the load callback opened (a load that fails after the
    /// callback ran).
    pub fn rollback_resource_types(&self) {
        let opened = std::mem::take(&mut *self.opened_rt_list.lock().unwrap());
        resources::rollback_opened(opened);
    }
    /// Remove this library's resource types from the type list (the purge of its module).
    // Port of erts/emulator/beam/erl_nif.c:5345-5366 (erts_unload_nif), OTP-29.1.1.
    pub fn unload_resource_types(&self) {
        resources::unload_types(self);
    }
    /// `make_atom(env->mod_nif->mod->module)`: the atom of the module this library is loaded
    /// for.
    pub(crate) fn module_atom(&self) -> Term {
        Term::atom(arinsal_term::Atom(
            self.head.module_atom.load(Ordering::Relaxed),
        ))
    }
    /// Module name exported by this NIF library.
    pub fn module_name(&self) -> &str {
        &self.module
    }

    /// The registered load callback.
    pub fn load_callback(&self) -> Option<NifLoadFn> {
        self.load
    }

    /// The registered upgrade callback.
    pub fn upgrade_callback(&self) -> Option<UpgradeFn> {
        self.upgrade
    }

    /// The slot passed as `void **priv_data` to a load or upgrade callback.
    pub fn priv_data_slot(&self) -> *mut *mut c_void {
        self.priv_data.as_ptr()
    }

    /// `enif_priv_data` reads the slot the load or upgrade callback was given.
    pub fn priv_data(&self) -> *mut c_void {
        self.priv_data.load(Ordering::Acquire)
    }

    /// Restore the previous library's slot after a vetoed upgrade.
    pub fn restore_priv_data(&self, data: *mut c_void) {
        self.priv_data.store(data, Ordering::Release);
    }

    /// Return name, arity, address, and dirty flags for each entry.
    pub fn functions(&self) -> Vec<(String, u32, NifFn, u32)> {
        self.functions
            .iter()
            .map(|f| (f.name.clone(), f.arity, f.fptr, f.flags))
            .collect()
    }
    /// Resolve a callback by name and arity.
    pub fn lookup(&self, name: &str, arity: usize) -> Option<&NifFunction> {
        self.functions
            .iter()
            .find(|f| f.name == name && f.arity as usize == arity)
    }
    /// Callback at a table index, in `ErlNifEntry` order.
    pub fn function(&self, index: usize) -> Option<&NifFunction> {
        self.functions.get(index)
    }
    /// Invoke a function of this library or a scheduled function in its prepared environment.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:653 (beam_jit_call_nif), OTP-29.1.1.
    pub fn call(&self, env: &mut ErlNifEnv, fptr: NifFn, args: (*const Term, usize)) -> Term {
        call_fptr(env, fptr, args)
    }

    /// Whether a dirty call of this module blocks halt until its native function returns.
    // Port of erts/emulator/beam/erl_nif.c:468-500 (erts_call_dirty_nif), OTP-29.1.1.
    pub fn delays_halt(&self) -> bool {
        raw::option_flags(self) & ERTS_MOD_NIF_FLG_DELAY_HALT != 0
    }
    /// One call of `fptr` without a process context: the environment is process independent
    /// (the "phony" one), so nothing the call allocates is on a process heap and only an
    /// immediate result outlives it. An exception returns `THE_NON_VALUE`.
    // Port of erts/emulator/beam/erl_nif.c:5469-5482 (erts_nif_call_function, `p == NULL`:
    // pre_nif_noproc, `fptr(&msg_env.env, argc, argv)`, post_nif_noproc), OTP-29.1.1.
    pub fn call_noproc(
        &self,
        (fptr, argv, argc): (NifFn, *const Term, usize),
        tracee: *const c_void,
    ) -> Term {
        let mut message = NifMessageEnv::with_module(self, tracee);
        let env = message.env();
        let result = call_fptr(env, fptr, (argv, argc));
        if env.exception_thrown {
            return Term::NON_VALUE;
        }
        result
    }
    /// Run the unload callbacks and release the `dlopen` handle, once. No function of the
    /// library may be called afterwards.
    // Port of erts/emulator/beam/erl_nif.c:2602-2618 (really_close_dynlib), OTP-29.1.1.
    pub fn close(&self) {
        if self.closed.swap(true, Ordering::AcqRel) {
            return;
        }
        let priv_data = self.priv_data.load(Ordering::Acquire);
        if let Some(callback) = raw::on_unload_thread(self) {
            callback(priv_data);
        }
        if let Some(unload) = self.unload {
            let mut message = NifMessageEnv::with_module(self, ptr::null());
            raw::call_unload(unload, message.env(), priv_data);
        }
        drop(
            self.library
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take(),
        );
    }
}
/// A loaded NIF image whose `load` callback has not run yet.
///
/// Dropping it closes the dynamic library without calling `unload`.
pub struct NifImage {
    /// The `dlopen` handle; `None` for a static library linked into the executable.
    library: Option<Arc<Library>>,
    module: String,
    functions: Vec<NifFunction>,
    load: Option<LoadFn>,
    upgrade: Option<UpgradeFn>,
    unload: Option<UnloadFn>,
}
impl NifImage {
    /// Function table in `ErlNifEntry` order. Dirty flags are `0`, `1` (CPU), or `2` (I/O).
    pub fn functions(&self) -> &[NifFunction] {
        &self.functions
    }
    /// Initialize the library before resolving its stubs and calling its load callback.
    // Port of erts/emulator/beam/erl_nif.c (create_lib), OTP-29.1.1.
    pub fn create_lib(self) -> ErtsModuleNif {
        let module_atom = arinsal_term::global_atoms()
            .intern(&self.module)
            .map_or(arinsal_erts_process::ERTS_NIF_MOD_UNLOADED, |atom| atom.0);
        ErtsModuleNif {
            head: arinsal_erts_process::ErtsNifModHead {
                module_atom: std::sync::atomic::AtomicU32::new(module_atom),
            },
            options: UnsafeCell::new(EnvOptions::default()),
            library: Mutex::new(self.library),
            closed: AtomicBool::new(false),
            module: self.module,
            functions: self.functions,
            load: self.load,
            upgrade: self.upgrade,
            unload: self.unload,
            priv_data: AtomicPtr::new(ptr::null_mut()),
            opened_rt_list: Mutex::new(Vec::new()),
        }
    }

    /// Run a standalone load callback in a phony process.
    pub fn commit(self, term: Term) -> Result<NifLibrary, NifError> {
        self.finish_standalone(term, None)
    }

    fn finish_standalone(
        self,
        term: Term,
        old: Option<&ErtsModuleNif>,
    ) -> Result<NifLibrary, NifError> {
        let lib = Arc::new_cyclic(|weak| {
            let mut lib = self.create_lib();
            for function in &mut lib.functions {
                function.standalone = weak.clone();
            }
            lib
        });
        raw::load_standalone(&lib, old, term)?;
        Ok(NifLibrary(lib))
    }
}

/// A library loaded by a standalone caller without a VM module instance.
pub struct NifLibrary(Arc<ErtsModuleNif>);

impl std::ops::Deref for NifLibrary {
    type Target = ErtsModuleNif;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl NifLibrary {
    /// Make the resource types of this standalone library live.
    pub fn commit_standalone_types(&self) {
        raw::commit_standalone_types(&self.0);
    }
}

impl Drop for NifLibrary {
    fn drop(&mut self) {
        self.rollback_resource_types();
        self.unload_resource_types();
        self.close();
    }
}
/// A library opened by `dlopen`, before its init function is looked up.
pub struct DdllHandle {
    library: Arc<Library>,
}

/// A library whose `nif_init` function was found but not yet called.
pub struct NifInitFunc {
    library: Arc<Library>,
    init: unsafe extern "C" fn() -> *const EntryVersion,
}

/// `dlopen` uses `RTLD_NOW | RTLD_LOCAL` (flags `0x6` on macOS), matching OTP 29.1.1.
// Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_open), OTP-29.1.1.
pub fn erts_sys_ddll_open(path: &Path) -> Result<DdllHandle, NifError> {
    ensure_exports();
    // SAFETY: the opened code remains loaded in the returned handle.
    let library = Arc::new(
        unsafe {
            Library::open(
                Some(path),
                libloading::os::unix::RTLD_NOW | libloading::os::unix::RTLD_LOCAL,
            )
        }
        .map_err(|error| NifError::Link(error.to_string()))?,
    );
    Ok(DdllHandle { library })
}

impl DdllHandle {
    /// Symbol lookup tries `nif_init` and then `_nif_init`.
    // Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_load_nif_init),
    // OTP-29.1.1.
    pub fn erts_sys_ddll_load_nif_init(self) -> Result<NifInitFunc, NifError> {
        // SAFETY: Unix NIFs export this fixed-signature entry function; `self.library` keeps
        // the code loaded, and the copied function pointer is held with it in `NifInitFunc`.
        let init = unsafe {
            *self
                .library
                .get::<unsafe extern "C" fn() -> *const EntryVersion>(b"nif_init\0")
                .or_else(|_| self.library.get(b"_nif_init\0"))
                .map_err(|error| NifError::MissingInit(error.to_string()))?
        };
        Ok(NifInitFunc {
            library: self.library,
            init,
        })
    }
}

impl NifInitFunc {
    /// Calls `nif_init` and checks the entry it returns: the library's image before its load
    /// callback.
    // Port of erts/emulator/sys/unix/erl_unix_sys_ddll.c (erts_sys_ddll_call_nif_init) and the
    // entry checks of erl_nif.c:4794-4880 (erts_load_nif), OTP-29.1.1.
    pub fn erts_sys_ddll_call_nif_init(self, module: &str) -> Result<NifImage, NifError> {
        // SAFETY: the init function returns its library's static entry or NULL.
        let entry = unsafe { (self.init)() };
        nif_image(entry.cast(), Some(self.library), module)
    }
}

/// Open `path`, check the OTP 29 entry, and return it before the load callback.
///
/// For libraries loaded outside a module instance: there is no taint to add between the
/// steps, so they run back to back.
pub fn open_nif(path: &Path, module: &str) -> Result<NifImage, NifError> {
    erts_sys_ddll_open(path)?
        .erts_sys_ddll_load_nif_init()?
        .erts_sys_ddll_call_nif_init(module)
}
/// The image of the static library whose `nif_init` returned `entry`.
// Port of erts/emulator/beam/erl_nif.c:4751-4757 (erts_load_nif, static branch:
// `entry = sne->entry; is_static = 1`), OTP-29.1.1: a static library takes the same checks,
// create_lib and load callback as a dynamic one; only the dlopen is skipped.
pub fn static_nif_image(entry: &'static ErlNifEntry, module: &str) -> Result<NifImage, NifError> {
    nif_image(entry, None, module)
}
/// Checks `entry` and builds its image.
// Port of erts/emulator/beam/erl_nif.c:4775-4880 (erts_load_nif: init-call result, version
// checks, create_lib, function table checks), OTP-29.1.1.
fn nif_image(
    entry: *const ErlNifEntry,
    library: Option<Arc<Library>>,
    module: &str,
) -> Result<NifImage, NifError> {
    // SAFETY: a non-null entry points to static data while the library stays loaded.
    let version = unsafe { entry.cast::<EntryVersion>().as_ref() }
        .ok_or_else(|| NifError::BadLibrary("Library init-call unsuccessful".into()))?;
    // Port of erts/emulator/beam/erl_nif.c:4799 (erts_load_nif version checks), OTP-29.1.1.
    if version.major > 2 || (version.major == 2 && version.minor > 18) {
        let raw = version as *const EntryVersion as *const ErlNifEntry;
        // SAFETY: a too-new entry is at least 2.14 and carries min_erts.
        let min_erts_ptr = unsafe { std::ptr::addr_of!((*raw).min_erts).read() };
        let min_erts = if min_erts_ptr.is_null() {
            "erts-?".to_owned()
        } else {
            // SAFETY: min_erts is a terminated string in the loaded library.
            cstr(min_erts_ptr).to_string_lossy().into_owned()
        };
        return Err(NifError::BadLibrary(format!(
            "That '{module}' NIF library needs {min_erts} or newer. Either try to recompile the NIF lib or use a newer erts runtime."
        )));
    }
    if version.major < 2 || (version.major == 2 && version.minor == 5) || version.minor < 0 {
        return Err(NifError::BadLibrary(format!(
            "That old NIF library ({}.{}) is not compatible with this erts runtime (2.18). Try recompile the NIF lib.",
            version.major, version.minor
        )));
    }
    // Port of erts/emulator/beam/erl_nif.c:4565 (create_lib), OTP-29.1.1.
    // SAFETY: every supported entry has the base fields through unload.
    let base = unsafe { &*(version as *const EntryVersion as *const EntryBase) };
    let raw = version as *const EntryVersion as *const ErlNifEntry;
    let variant = if version.minor >= 1 {
        // SAFETY: the 2.1 entry added vm_variant at this offset.
        unsafe { std::ptr::addr_of!((*raw).vm_variant).read() }
    } else {
        c"beam.vanilla".as_ptr()
    };
    let entry = ErlNifEntry {
        major: base.major,
        minor: base.minor,
        name: base.name,
        num_of_funcs: base.num_of_funcs,
        funcs: base.funcs.cast(),
        load: base.load,
        reload: base.reload,
        upgrade: base.upgrade,
        unload: base.unload,
        vm_variant: variant,
        options: 0,
        resource_init_size: 0,
        min_erts: ptr::null(),
    };
    if entry.name.is_null()
        || entry.vm_variant.is_null()
        || entry.num_of_funcs < 0
        || entry.num_of_funcs > 10_000
        || entry.funcs.is_null()
    {
        return Err(NifError::BadLibrary("invalid entry fields".into()));
    }
    // SAFETY: validated pointers refer to terminated strings in the loaded library.
    let name = cstr(entry.name).to_string_lossy();
    // SAFETY: validated pointers refer to terminated strings in the loaded library.
    let variant = cstr(entry.vm_variant).to_string_lossy();
    if variant != "beam.vanilla" {
        return Err(NifError::BadLibrary(format!(
            "Library ({variant}) not compiled for this vm variant (beam.vanilla)."
        )));
    }
    if name != module {
        return Err(NifError::BadLibrary(format!(
            "Library module name '{name}' does not match calling module '{module}'"
        )));
    }
    let mut functions = Vec::with_capacity(entry.num_of_funcs as usize);
    for index in 0..entry.num_of_funcs as usize {
        let (fname_ptr, arity, fptr, flags) = if entry.minor >= 7 {
            // SAFETY: the 2.7+ function table has four fields per entry.
            let func = unsafe { &*entry.funcs.add(index) };
            (func.name, func.arity, func.fptr, func.flags)
        } else {
            // SAFETY: earlier function tables have three fields per entry.
            let func = unsafe { &*entry.funcs.cast::<ErlNifFuncV1>().add(index) };
            (func.name, func.arity, func.fptr, 0)
        };
        if fname_ptr.is_null() {
            return Err(NifError::BadLibrary("invalid NIF function".into()));
        }
        // SAFETY: entry function names are terminated strings.
        let fname = cstr(fname_ptr).to_string_lossy().into_owned();
        let fptr = fptr.ok_or_else(|| NifError::BadLibrary("null NIF function".into()))?;
        // Port of erts/emulator/beam/erl_nif.c:4868 (erts_load_nif flag check), OTP-29.1.1.
        if flags != 0 && flags != ERL_NIF_DIRTY_JOB_IO_BOUND && flags != ERL_NIF_DIRTY_JOB_CPU_BOUND
        {
            return Err(NifError::BadLibrary(format!(
                "Illegal flags field value {flags} for NIF {module}:{fname}/{arity}"
            )));
        }
        functions.push(NifFunction {
            name: fname,
            arity,
            fptr,
            flags,
            standalone: Weak::new(),
        });
    }
    Ok(NifImage {
        library,
        module: module.to_owned(),
        functions,
        load: entry.load,
        upgrade: entry.upgrade,
        unload: entry.unload,
    })
}
/// Load a NIF library, validate its entry, and invoke its load callback.
pub fn load_nif(path: &Path, info: LoadInfo<'_>) -> Result<NifLibrary, NifError> {
    let library = open_nif(path, info.module)?.commit(info.term)?;
    library.commit_standalone_types();
    Ok(library)
}
/// Load a replacement library and pass the old private data to its upgrade callback.
pub fn upgrade_nif(
    path: &Path,
    info: LoadInfo<'_>,
    old: &NifLibrary,
) -> Result<NifLibrary, NifError> {
    let library = open_nif(path, info.module)?.finish_standalone(info.term, Some(old))?;
    library.commit_standalone_types();
    Ok(library)
}
/// `dynlib_refc` of a library that is not bound to a module instance: nothing to count.
struct StandaloneRefs {
    _library: Arc<ErtsModuleNif>,
}
impl LibraryRefs for StandaloneRefs {
    fn dynlib_inc(&self) {}
    fn dynlib_dec(&self) {}
}
unsafe extern "C" {
    fn arinsal_nif_shim_anchor();
}
/// Force the C shim and its exported symbols into the final executable.
pub fn ensure_exports() {
    // SAFETY: the anchor has no arguments or side effects.
    unsafe { arinsal_nif_shim_anchor() };
    terms::retain_exports();
    resources::retain_exports();
    extras::retain_exports();
    iterators::retain_exports();
    internal_test::retain_exports();
    iovec::retain_exports();
    ioq::retain_exports();
    thread::retain_exports();
}
/// Write `value` through an out-parameter of the C caller; a NULL pointer is ignored.
pub(crate) fn put<T>(out: *mut T, value: T) {
    if !out.is_null() {
        // SAFETY: a non-NULL out-parameter of a NIF API call is writable by contract.
        unsafe { *out = value }
    }
}
/// `is_scheduler()`: 1 on a normal scheduler, -1 on a dirty one (0 off-scheduler threads
/// report as normal here).
// Port of erts/emulator/beam/erl_nif.c:168-177 (is_scheduler), OTP-29.1.1.
pub(crate) fn is_scheduler() -> c_int {
    match arinsal_erts_process::current_scheduler_type() {
        arinsal_erts_process::SchedulerType::Normal => 1,
        _ => -1,
    }
}
/// `BUMP_REDS(p, gc)`: take `gc` reductions from `p->fcalls`, not below zero.
// Port of erts/emulator/beam/bif.h:71-78 (BUMP_REDS), OTP-29.1.1.
pub(crate) fn bump_reds(p: &mut ProcessHeap, gc: i32) {
    p.abi.fcalls = (p.abi.fcalls - gc).max(0);
}
pub(crate) fn term(bits: u64) -> Term {
    // SAFETY: callers obtain bits from existing terms or the NIF ABI.
    unsafe { std::mem::transmute::<u64, Term>(bits) }
}
pub(crate) fn bits(term: Term) -> u64 {
    // SAFETY: the term remains on a live heap during the call.
    unsafe { term.raw_bits() }
}
