//! The raw side of the `prim_tty` NIF library: the `TTYResource` payload, the NIF ABI
//! (argument vector, callback data, binaries, `enif_select`), the termcap library and the
//! libc calls of prim_tty_nif.c. Every `unsafe` of the crate is here; the callers see a safe
//! API.
// Port of the C-ABI side of erts/emulator/nifs/common/prim_tty_nif.c, OTP-29.1.1.

use std::cell::UnsafeCell;
use std::ffi::{CStr, c_char, c_int, c_long, c_void};
use std::ops::{Deref, DerefMut};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use arinsal_nif::{ErlNifBinary, ErlNifEnv, ErlNifIOVec, ErlNifMutex, SysIOVec};
use arinsal_term::Term;

// ErlNifEnv is opaque to C; only its address crosses the ABI.
#[allow(improper_ctypes)]
unsafe extern "C" {
    #[link_name = "enif_select"]
    safe fn c_enif_select(
        env: *mut ErlNifEnv,
        event: c_int,
        flags: c_int,
        obj: *mut c_void,
        pid: *const Term,
        msg: Term,
    ) -> c_int;
}
const _: arinsal_nif::erl_nif_api_funcs::EnifSelectFn = c_enif_select;

/// `enif_select(env, event, mode, obj, pid, ref)`.
pub(crate) fn enif_select(
    env: *mut ErlNifEnv,
    event: c_int,
    mode: c_int,
    obj: Tty,
    pid: *const Term,
    msg: Term,
) -> c_int {
    c_enif_select(env, event, mode, obj.as_obj(), pid, msg)
}

/// `enum TTYState`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:92-96, OTP-29.1.1.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TtyState {
    Unavailable = 0,
    Disabled = 1,
    Enabled = 2,
}

/// `TTYResource`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:98-118, OTP-29.1.1.
#[repr(C)]
pub(crate) struct TtyResource {
    /// stdout
    pub(crate) ofd: c_int,
    /// stdin
    pub(crate) ifd: c_int,
    pub(crate) self_: Term,
    pub(crate) reader: Term,
    /// if the tty is initialized
    pub(crate) tty: TtyState,
    pub(crate) tty_smode: libc::termios,
    pub(crate) tty_rmode: libc::termios,
}

/// `TTYResource *tty`: a pointer to the payload of a live `tty` resource.
#[derive(Clone, Copy)]
pub(crate) struct Tty(NonNull<TtyResource>);

impl Tty {
    fn as_obj(self) -> *mut c_void {
        self.0.as_ptr().cast()
    }
}

impl Deref for Tty {
    type Target = TtyResource;
    fn deref(&self) -> &TtyResource {
        // SAFETY: a `Tty` is made only from a `tty` resource payload written by
        // `alloc_tty`; the resource is kept by the term the NIF got or by the callback's
        // caller.
        unsafe { self.0.as_ref() }
    }
}

impl DerefMut for Tty {
    fn deref_mut(&mut self) -> &mut TtyResource {
        // SAFETY: as for `deref`. erts writes the fields through the same unsynchronized
        // pointer: `prim_tty` calls the NIFs on a handle from its owning process and its
        // reader in turn, and the callbacks run after those processes are gone.
        unsafe { self.0.as_mut() }
    }
}

/// `enif_alloc_resource(tty_rt, sizeof(TTYResource))` and `memset(tty, 0, sizeof(*tty))`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:990-992 (tty_create_nif), OTP-29.1.1.
pub(crate) fn alloc_tty(tty_rt: *mut c_void) -> Tty {
    let tty =
        arinsal_nif::enif_alloc_resource(tty_rt, size_of::<TtyResource>()).cast::<TtyResource>();
    let tty = NonNull::new(tty).expect("enif_alloc_resource");
    assert!(tty.is_aligned());
    // SAFETY: the resource has `size_of::<TtyResource>()` aligned, unused bytes at `tty`;
    // an all-zero `TTYResource` is valid (`unavailable`, fd 0, zero termios, zero terms
    // that `enif_set_pid_undefined` overwrites).
    unsafe { tty.as_ptr().write_bytes(0, 1) };
    Tty(tty)
}

/// `enif_get_resource(env, term, tty_rt, (void **)&tty)`.
pub(crate) fn get_tty(env: *mut ErlNifEnv, term: Term, tty_rt: *mut c_void) -> Option<Tty> {
    let mut obj = ptr::null_mut();
    if arinsal_nif::enif_get_resource(env, term, tty_rt, &mut obj) == 0 {
        return None;
    }
    NonNull::new(obj.cast()).map(Tty)
}

/// The `void *obj` of a `tty` resource callback.
pub(crate) fn callback_tty(obj: *mut c_void) -> Tty {
    Tty(NonNull::new(obj.cast()).expect("tty resource callback object"))
}

/// The `ErlNifPid *pid` of a down callback.
pub(crate) fn callback_pid(pid: *mut c_void) -> Term {
    // SAFETY: erts passes the `ErlNifPid *` of the monitored process, live for the call.
    unsafe { *pid.cast::<Term>() }
}

/// `enif_make_resource(env, tty)`.
pub(crate) fn make_resource(env: *mut ErlNifEnv, tty: Tty) -> Term {
    arinsal_nif::enif_make_resource(env, tty.as_obj())
}

/// `enif_release_resource(tty)`.
pub(crate) fn release_resource(tty: Tty) {
    arinsal_nif::enif_release_resource(tty.as_obj())
}

/// `enif_monitor_process(env, tty, pid, NULL)`.
pub(crate) fn monitor_process(env: *mut ErlNifEnv, tty: Tty, pid: &Term) -> c_int {
    arinsal_nif::enif_monitor_process(env, tty.as_obj(), pid, ptr::null_mut())
}

/// A `static ERL_NIF_TERM atom_*` slot set in `init`.
pub(crate) struct StaticTerm(AtomicU64);

impl StaticTerm {
    pub(crate) const fn new() -> Self {
        Self(AtomicU64::new(0))
    }
    pub(crate) fn set(&self, term: Term) {
        self.0.store(term.word(), Ordering::Relaxed)
    }
    pub(crate) fn get(&self) -> Term {
        // SAFETY: the slot holds an atom, an immediate that needs no heap.
        unsafe { Term::from_raw_bits(self.0.load(Ordering::Relaxed)) }
    }
}

/// `argv[0..argc]` of a NIF call.
pub(crate) fn args<'a>(argc: c_int, argv: *const Term) -> &'a [Term] {
    let Ok(len) = usize::try_from(argc) else {
        return &[];
    };
    if argv.is_null() || len == 0 {
        return &[];
    }
    // SAFETY: the emulator passes `argc` live argument registers at `argv` for the call.
    unsafe { std::slice::from_raw_parts(argv, len) }
}

/// `*priv_data = value` in a load or upgrade callback.
pub(crate) fn put_priv(priv_data: *mut *mut c_void, value: *mut c_void) {
    // SAFETY: the emulator passes a writable `void **priv_data` to the callback.
    unsafe { priv_data.write(value) }
}

/// `*priv_data` in an upgrade callback.
pub(crate) fn get_priv(priv_data: *mut *mut c_void) -> *mut c_void {
    // SAFETY: the emulator passes a readable `void **priv_data` to the callback.
    unsafe { priv_data.read() }
}

/// The bytes of an inspected binary (`bin->data[0..bin->size]`).
pub(crate) fn binary_bytes(bin: &ErlNifBinary) -> &[u8] {
    if bin.size == 0 {
        return &[];
    }
    // SAFETY: an allocated or inspected ErlNifBinary has `size` readable bytes at `data`.
    unsafe { std::slice::from_raw_parts(bin.data, bin.size) }
}

/// A new binary of `env` holding `bytes`: `enif_make_new_binary` and `memcpy`.
pub(crate) fn make_new_binary(env: *mut ErlNifEnv, bytes: &[u8]) -> Term {
    let mut term = Term::NIL;
    let data = arinsal_nif::enif_make_new_binary(env, bytes.len(), &mut term);
    if !bytes.is_empty() {
        // SAFETY: enif_make_new_binary returned `bytes.len()` writable bytes at `data`.
        unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()) };
    }
    term
}

/// `errno`.
pub(crate) fn errno() -> c_int {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// `isatty(fd)`.
pub(crate) fn isatty(fd: c_int) -> c_int {
    // SAFETY: isatty only examines the descriptor number.
    unsafe { libc::isatty(fd) }
}

/// `tcgetattr(fd, mode)`.
pub(crate) fn tcgetattr(fd: c_int, mode: &mut libc::termios) -> c_int {
    // SAFETY: `mode` is writable termios storage.
    unsafe { libc::tcgetattr(fd, mode) }
}

/// `tcsetattr(fd, TCSANOW, mode)`.
pub(crate) fn tcsetattr(fd: c_int, mode: &libc::termios) -> c_int {
    // SAFETY: `mode` is an initialized termios.
    unsafe { libc::tcsetattr(fd, libc::TCSANOW, mode) }
}

/// `sys_memcmp(a, b, sizeof(struct termios)) != 0`.
pub(crate) fn termios_differ(a: &libc::termios, b: &libc::termios) -> bool {
    // SAFETY: both are initialized termios values of the same size.
    unsafe {
        libc::memcmp(
            ptr::from_ref(a).cast(),
            ptr::from_ref(b).cast(),
            size_of::<libc::termios>(),
        ) != 0
    }
}

/// `ioctl(fd, TIOCGWINSZ, ws)`.
pub(crate) fn ioctl_tiocgwinsz(fd: c_int, ws: &mut libc::winsize) -> c_int {
    // SAFETY: TIOCGWINSZ writes one `struct winsize` to the provided storage.
    unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, ptr::from_mut(ws)) }
}

/// `poll(fds, 1, 0)`.
pub(crate) fn poll(fds: &mut libc::pollfd) -> c_int {
    // SAFETY: `fds` is one initialized pollfd.
    unsafe { libc::poll(fds, 1, 0) }
}

/// `read(fd, bin->data, bin->size)` into a binary from `enif_alloc_binary`.
pub(crate) fn read(fd: c_int, bin: &mut ErlNifBinary) -> isize {
    // SAFETY: a binary from enif_alloc_binary owns `size` writable bytes at `data`.
    unsafe { libc::read(fd, bin.data.cast(), bin.size) }
}

/// `writev(fd, iov, iovcnt)`.
pub(crate) fn writev(fd: c_int, iov: *const SysIOVec, iovcnt: c_int) -> isize {
    const {
        assert!(size_of::<SysIOVec>() == size_of::<libc::iovec>());
        assert!(align_of::<SysIOVec>() == align_of::<libc::iovec>());
    }
    // SAFETY: `iov` holds `iovcnt` entries from enif_inspect_iovec or enif_ioq_peek, each
    // pointing at readable bytes kept by the argument or the queue; SysIOVec is the iovec ABI.
    unsafe { libc::writev(fd, iov.cast(), iovcnt) }
}

/// `iovec->iov`, `iovec->size`, `iovec->iovcnt` after `enif_inspect_iovec`.
pub(crate) fn iovec_fields(iovec: *const ErlNifIOVec) -> (*mut SysIOVec, usize, c_int) {
    // SAFETY: enif_inspect_iovec succeeded, so `iovec` points to the filled inline or
    // environment vector.
    unsafe { ((*iovec).iov, (*iovec).size, (*iovec).iovcnt) }
}

/// `close(fd)`.
pub(crate) fn close(fd: c_int) -> c_int {
    // SAFETY: `fd` is the event the resource selected on; erts closes it in the stop callback.
    unsafe { libc::close(fd) }
}

unsafe extern "C" {
    fn wcwidth(wc: libc::wchar_t) -> c_int;
    fn wcswidth(wcs: *const libc::wchar_t, n: libc::size_t) -> c_int;
}

/// `isprint(c)`.
pub(crate) fn isprint(c: c_int) -> c_int {
    // SAFETY: isprint takes any int; erts passes `(char)i`.
    unsafe { libc::isprint(c) }
}

/// `wcwidth(wc)`.
pub(crate) fn wc_width(wc: libc::wchar_t) -> c_int {
    // SAFETY: wcwidth takes any wchar_t value.
    unsafe { wcwidth(wc) }
}

/// `wcswidth((wchar_t*)bin.data, bin.size / sizeof(wchar_t))`.
pub(crate) fn wcs_width(bin: &ErlNifBinary) -> c_int {
    // SAFETY: the binary has `size` readable bytes at `data`, so `size / sizeof(wchar_t)`
    // characters; erts casts `bin.data` the same way.
    unsafe {
        wcswidth(
            bin.data.cast::<libc::wchar_t>(),
            bin.size / size_of::<libc::wchar_t>(),
        )
    }
}

/// `setlocale(LC_CTYPE, "")` is not NULL and `nl_langinfo(CODESET)` is `"UTF-8"`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:763-768 (setlocale_nif), OTP-29.1.1.
pub(crate) fn setlocale_codeset_is_utf8() -> bool {
    // SAFETY: the locale name is a static C string.
    let l = unsafe { libc::setlocale(libc::LC_CTYPE, c"".as_ptr()) };
    if l.is_null() {
        return false;
    }
    // SAFETY: nl_langinfo(CODESET) returns a NUL-terminated string owned by libc.
    let codeset = unsafe { CStr::from_ptr(libc::nl_langinfo(libc::CODESET)) };
    codeset == c"UTF-8"
}

// erts' configure links the first of "tinfo ncurses curses termcap termlib" that has
// `tgetent` (erts/configure.ac:1239-1242): libtinfo on Linux, libncurses on macOS.
#[cfg_attr(target_os = "linux", link(name = "tinfo"))]
#[cfg_attr(not(target_os = "linux"), link(name = "ncurses"))]
unsafe extern "C" {
    fn setupterm(term: *const c_char, fildes: c_int, errret: *mut c_int) -> c_int;
    fn del_curterm(oterm: *mut c_void) -> c_int;
    fn tgetnum(id: *const c_char) -> c_int;
    fn tgetflag(id: *const c_char) -> c_int;
    fn tigetstr(capname: *const c_char) -> *mut c_char;
    fn tparm(str: *const c_char, ...) -> *mut c_char;
    fn tputs(str: *const c_char, affcnt: c_int, putc: extern "C" fn(c_int) -> c_int) -> c_int;
    static cur_term: *mut c_void;
    static boolnames: [*const c_char; 0];
    static boolcodes: [*const c_char; 0];
    static boolfnames: [*const c_char; 0];
    static numnames: [*const c_char; 0];
    static numcodes: [*const c_char; 0];
    static numfnames: [*const c_char; 0];
    static strnames: [*const c_char; 0];
    static strcodes: [*const c_char; 0];
    static strfnames: [*const c_char; 0];
}

/// `static TERMINAL *saved_term`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:775, OTP-29.1.1.
static SAVED_TERM: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

/// `setupterm(NULL, -1, &errret) < 0`, then `saved_term` replaced by `cur_term`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:777-796 (tty_setupterm_nif), OTP-29.1.1.
pub(crate) fn tty_setupterm() -> bool {
    let mut errret = 0;
    // SAFETY: NULL asks for $TERM; `errret` is writable.
    if unsafe { setupterm(ptr::null(), -1, &mut errret) } < 0 {
        return false;
    }
    let saved = SAVED_TERM.load(Ordering::Relaxed);
    if !saved.is_null() {
        // SAFETY: `saved_term` is the `cur_term` of an earlier successful setupterm.
        unsafe { del_curterm(saved) };
    }
    // SAFETY: setupterm succeeded and set `cur_term`.
    SAVED_TERM.store(unsafe { cur_term }, Ordering::Relaxed);
    true
}

/// `del_curterm(saved_term); saved_term = NULL` when the last library instance unloads.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:1289-1292 (unload), OTP-29.1.1.
pub(crate) fn del_saved_term() {
    let saved = SAVED_TERM.swap(ptr::null_mut(), Ordering::Relaxed);
    if !saved.is_null() {
        // SAFETY: `saved_term` is the `cur_term` of an earlier successful setupterm.
        unsafe { del_curterm(saved) };
    }
}

/// `tgetnum((char*)CAP.data)`.
pub(crate) fn tget_num(cap: &ErlNifBinary) -> c_int {
    // SAFETY: as erts, the capability binary is NUL-terminated by its only caller
    // (prim_tty:tigetnum/1 passes `[Char,0]`).
    unsafe { tgetnum(cap.data.cast()) }
}

/// `tgetflag((char*)CAP.data)`.
pub(crate) fn tget_flag(cap: &ErlNifBinary) -> c_int {
    // SAFETY: as erts, prim_tty:tigetflag/1 passes the NUL-terminated `[Char,0]`.
    unsafe { tgetflag(cap.data.cast()) }
}

/// Result of `tigetstr`.
pub(crate) enum Tigetstr<'a> {
    /// `NULL`: not supported by the terminal.
    Absent,
    /// `(char*)-1`: invalid capability.
    Invalid,
    Str(&'a [u8]),
}

/// `tigetstr((char*)CAP.data)`.
pub(crate) fn tiget_str<'a>(cap: &ErlNifBinary) -> Tigetstr<'a> {
    // SAFETY: as erts, prim_tty:tigetstr/1 passes the NUL-terminated `[Char,0]`.
    let str = unsafe { tigetstr(cap.data.cast()) };
    if str.is_null() {
        return Tigetstr::Absent;
    }
    if str as isize == -1 {
        return Tigetstr::Invalid;
    }
    // SAFETY: tigetstr returns a NUL-terminated string of the loaded terminal entry.
    Tigetstr::Str(unsafe { CStr::from_ptr(str) }.to_bytes())
}

/// One of the `boolnames`/`numnames`/`strnames` table triples.
#[derive(Clone, Copy)]
pub(crate) enum CapTable {
    Bool,
    Num,
    Str,
}

/// `names[i]`, `codes[i]`, `fnames[i]` of `table` while all three are set.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:808 (tty_tinfo_make_map loop), OTP-29.1.1.
pub(crate) fn cap_table_entry(table: CapTable, i: usize) -> Option<[*const c_char; 3]> {
    let (names, codes, fnames) = match table {
        CapTable::Bool => (
            ptr::addr_of!(boolnames),
            ptr::addr_of!(boolcodes),
            ptr::addr_of!(boolfnames),
        ),
        CapTable::Num => (
            ptr::addr_of!(numnames),
            ptr::addr_of!(numcodes),
            ptr::addr_of!(numfnames),
        ),
        CapTable::Str => (
            ptr::addr_of!(strnames),
            ptr::addr_of!(strcodes),
            ptr::addr_of!(strfnames),
        ),
    };
    // SAFETY: the termcap library exports NULL-terminated name arrays of equal length; the
    // loop stops at the first NULL, so `i` is never past an array's terminator.
    let row = unsafe {
        [
            *names.cast::<*const c_char>().add(i),
            *codes.cast::<*const c_char>().add(i),
            *fnames.cast::<*const c_char>().add(i),
        ]
    };
    row.iter().all(|p| !p.is_null()).then_some(row)
}

/// `static ErlNifMutex *tputs_mutex`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:883 (tputs_mutex), OTP-29.1.1.
pub(crate) static TPUTS_MUTEX: AtomicPtr<ErlNifMutex> = AtomicPtr::new(ptr::null_mut());

const STATIC_TPUTS_BUFFER_SIZE: usize = 1024;

/// `tputs_buffer_index`, `tputs_buffer_size`, `static_tputs_buffer` and `tputs_buffer`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:884-892, OTP-29.1.1.
struct TputsBuffer {
    index: usize,
    size: usize,
    static_buffer: [u8; STATIC_TPUTS_BUFFER_SIZE],
    buffer: *mut u8,
}

struct TputsState(UnsafeCell<TputsBuffer>);

// SAFETY: the state is only touched with `tputs_mutex` held (tty_tputs).
unsafe impl Sync for TputsState {}

static TPUTS_STATE: TputsState = TputsState(UnsafeCell::new(TputsBuffer {
    index: 0,
    size: 0,
    static_buffer: [0; STATIC_TPUTS_BUFFER_SIZE],
    buffer: ptr::null_mut(),
}));

/// `static_tputs_buffer`.
fn static_tputs_buffer() -> *mut u8 {
    // SAFETY: a place projection of the static state; no reference is created.
    unsafe { (&raw mut (*TPUTS_STATE.0.get()).static_buffer).cast() }
}

/// `tty_puts_putc`: append one byte, doubling the buffer when it is full.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:898-918 (tty_puts_putc), OTP-29.1.1.
extern "C" fn tty_puts_putc(c: c_int) -> c_int {
    let static_buffer = static_tputs_buffer();
    // SAFETY: tputs calls this only from tty_tputs, with `tputs_mutex` held and no other
    // borrow of the state live.
    let b = unsafe { &mut *TPUTS_STATE.0.get() };
    if b.index == b.size {
        if b.buffer == static_buffer {
            b.buffer = arinsal_nif::enif_alloc(b.size * 2).cast();
            // SAFETY: the new buffer has `size * 2` bytes; the static one `size` bytes.
            unsafe { ptr::copy_nonoverlapping(static_buffer, b.buffer, b.size) };
        } else {
            b.buffer = arinsal_nif::enif_realloc(b.buffer.cast(), b.size * 2).cast();
        }
        b.size *= 2;
    }
    // SAFETY: `index < size` and the buffer holds `size` bytes.
    unsafe { b.buffer.add(b.index).write(c as u8) };
    b.index += 1;
    0
}

/// `tparm` (when there are parameters) and `tputs` of `cap` into a new binary of `env`, with
/// `tputs_mutex` held. `None` when `tparm` fails (errno is set).
// Port of erts/emulator/nifs/common/prim_tty_nif.c:947-981 (tty_tputs_nif), OTP-29.1.1.
pub(crate) fn tty_tputs(
    env: *mut ErlNifEnv,
    cap: &ErlNifBinary,
    params: &[c_long; 9],
    slot: usize,
) -> Option<Term> {
    let tputs_mutex = TPUTS_MUTEX.load(Ordering::Relaxed);
    // Neither tparm nor tputs are thread safe..
    arinsal_nif::enif_mutex_lock(tputs_mutex);
    let ent = if slot != 0 {
        // SAFETY: as erts, prim_tty:tputs/2 passes a NUL-terminated capability; tparm is
        // called with nine arguments as portable code must.
        let ent = unsafe {
            tparm(
                cap.data.cast(),
                params[0],
                params[1],
                params[2],
                params[3],
                params[4],
                params[5],
                params[6],
                params[7],
                params[8],
            )
        };
        if ent.is_null() {
            arinsal_nif::enif_mutex_unlock(tputs_mutex);
            return None;
        }
        ent
    } else {
        cap.data.cast::<c_char>()
    };
    let static_buffer = static_tputs_buffer();
    {
        // SAFETY: `tputs_mutex` is held; the borrow ends before tputs calls back.
        let b = unsafe { &mut *TPUTS_STATE.0.get() };
        b.index = 0;
        b.size = STATIC_TPUTS_BUFFER_SIZE;
        b.buffer = static_buffer;
    }
    // SAFETY: `ent` is a NUL-terminated capability string; tputs only fails if it is NULL,
    // which it cannot be. The callback touches the state under the same mutex.
    let _ = unsafe { tputs(ent, 1, tty_puts_putc) };
    // SAFETY: `tputs_mutex` is still held; the callback has returned.
    let b = unsafe { &*TPUTS_STATE.0.get() };
    // SAFETY: the buffer holds `index` bytes written by the callback.
    let ret = make_new_binary(env, unsafe {
        std::slice::from_raw_parts(b.buffer, b.index)
    });
    if b.buffer != static_buffer {
        arinsal_nif::enif_free(b.buffer.cast());
    }
    arinsal_nif::enif_mutex_unlock(tputs_mutex);
    Some(ret)
}
