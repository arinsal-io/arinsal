//! The NIF ABI boundary of `prim_tty`: the argument vector, the `tty` resource payload,
//! libc/ncurses calls and new binaries. Every raw access of the library is here.
// Port of the C-ABI side of erts/emulator/nifs/common/prim_tty_nif.c, OTP-29.1.1.

use std::ffi::{CStr, c_char, c_int, c_long, c_void};
use std::io;
use std::os::fd::RawFd;
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, AtomicPtr, Ordering};

use arinsal_nif::{
    ERL_NIF_IOQ_NORMAL, ErlNifEnv, ErlNifIOQueue, ErlNifIOVec, SysIOVec, enif_inspect_iovec,
    enif_ioq_create, enif_ioq_deq, enif_ioq_destroy, enif_ioq_enqv, enif_ioq_peek,
    enif_is_identical,
};
use arinsal_term::Term;

unsafe extern "C" {
    #[link_name = "enif_select"]
    fn c_enif_select(
        env: *mut c_void,
        event: c_int,
        flags: c_int,
        obj: *mut c_void,
        pid: *const Term,
        msg: Term,
    ) -> c_int;
}

/// Register or cancel a descriptor in the emulator's `enif_select_x` table.
pub(crate) fn enif_select(
    env: *mut ErlNifEnv,
    event: c_int,
    flags: c_int,
    obj: *mut c_void,
    pid: *const Term,
    msg: Term,
) -> c_int {
    // SAFETY: the VM exports the OTP C ABI symbol and the NIF API pointer arguments are live.
    unsafe { c_enif_select(env.cast(), event, flags, obj, pid, msg) }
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
    pub(crate) ofd: i32,
    pub(crate) ifd: i32,
    pub(crate) self_pid: Term,
    pub(crate) reader: Term,
    pub(crate) tty: TtyState,
    pub(crate) tty_smode: libc::termios,
    pub(crate) tty_rmode: libc::termios,
}

/// `saved_term`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:775, OTP-29.1.1.
static SAVED_TERM: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

/// `library_refc`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:883, OTP-29.1.1.
pub(crate) static LIBRARY_REFC: AtomicIsize = AtomicIsize::new(0);

/// `tputs_mutex`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:885, OTP-29.1.1.
static TPUTS: Mutex<()> = Mutex::new(());

#[link(name = "ncurses")]
unsafe extern "C" {
    #[link_name = "setupterm"]
    fn c_setupterm(term: *const c_char, fd: c_int, err: *mut c_int) -> c_int;
    fn tgetnum(cap: *const c_char) -> c_int;
    fn tgetflag(cap: *const c_char) -> c_int;
    fn tigetstr(cap: *const c_char) -> *mut c_char;
    fn tparm(cap: *const c_char, ...) -> *mut c_char;
    fn tputs(cap: *const c_char, affcnt: c_int, putc: extern "C" fn(c_int) -> c_int) -> c_int;
    fn del_curterm(term: *mut c_void) -> c_int;
    static mut cur_term: *mut c_void;
    static boolnames: *const c_char;
    static boolcodes: *const c_char;
    static boolfnames: *const c_char;
    static numnames: *const c_char;
    static numcodes: *const c_char;
    static numfnames: *const c_char;
    static strnames: *const c_char;
    static strcodes: *const c_char;
    static strfnames: *const c_char;
}

unsafe extern "C" {
    fn wcwidth(wc: libc::wchar_t) -> c_int;
    fn wcswidth(wcs: *const libc::wchar_t, n: libc::size_t) -> c_int;
    fn isprint(c: c_int) -> c_int;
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

/// A new `tty` resource with `ifd`/`ofd`, as a term of `env`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:988-1071 (tty_create_nif), OTP-29.1.1.
pub(crate) fn new_tty(env: *mut ErlNifEnv, kind: *mut c_void, ifd: i32, ofd: i32) -> Option<Term> {
    let data = alloc_tty(kind)?;
    let mut rmode = zero_termios();
    // SAFETY: `rmode` is writable termios storage and `ofd` is an open descriptor.
    let ready = unsafe { libc::tcgetattr(ofd, &mut rmode) } >= 0;
    let mut self_pid = Term::NIL;
    let mut reader = Term::NIL;
    arinsal_nif::enif_set_pid_undefined(&mut self_pid);
    arinsal_nif::enif_set_pid_undefined(&mut reader);
    let payload = TtyResource {
        ofd,
        ifd,
        self_pid,
        reader,
        tty: if ready {
            TtyState::Disabled
        } else {
            TtyState::Unavailable
        },
        tty_smode: rmode,
        tty_rmode: rmode,
    };
    // SAFETY: the resource has `size_of::<TtyResource>()` aligned, unused bytes at `data`.
    unsafe { data.write(payload) };
    let term = arinsal_nif::enif_make_resource(env, data.cast());
    arinsal_nif::enif_release_resource(data.cast());
    Some(term)
}

fn alloc_tty(kind: *mut c_void) -> Option<*mut TtyResource> {
    let data =
        arinsal_nif::enif_alloc_resource(kind, size_of::<TtyResource>()).cast::<TtyResource>();
    if data.is_null() || !data.is_aligned() {
        return None;
    }
    Some(data)
}

fn zero_termios() -> libc::termios {
    // SAFETY: a zeroed termios is the memset(0) erts does before tcgetattr.
    unsafe { std::mem::zeroed() }
}

/// The `tty` payload of `term`, when it is a resource of type `kind`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c (enif_get_resource of tty_rt), OTP-29.1.1.
pub(crate) fn tty<'a>(kind: *mut c_void, term: Term) -> Option<&'a TtyResource> {
    let mut data = ptr::null_mut();
    if arinsal_nif::enif_get_resource(ptr::null_mut(), term, kind, &mut data) == 0 {
        return None;
    }
    // SAFETY: a resource of the `tty` type holds a `TtyResource` written by `new_tty`.
    unsafe { data.cast::<TtyResource>().as_ref() }
}

/// Mutable `tty` payload of `term`.
pub(crate) fn tty_mut<'a>(kind: *mut c_void, term: Term) -> Option<&'a mut TtyResource> {
    let mut data = ptr::null_mut();
    if arinsal_nif::enif_get_resource(ptr::null_mut(), term, kind, &mut data) == 0 {
        return None;
    }
    // SAFETY: a resource of the `tty` type holds a `TtyResource` written by `new_tty`.
    unsafe { data.cast::<TtyResource>().as_mut() }
}

/// Resource data pointer of `term` for `enif_select` / `enif_monitor_process`.
pub(crate) fn tty_ptr(kind: *mut c_void, term: Term) -> Option<*mut TtyResource> {
    let mut data = ptr::null_mut();
    if arinsal_nif::enif_get_resource(ptr::null_mut(), term, kind, &mut data) == 0 {
        return None;
    }
    Some(data.cast())
}

/// `tty_select_stop`: close a selected event that is not stdin.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:1247-1253, OTP-29.1.1.
pub(crate) extern "C" fn tty_select_stop(
    _env: *mut ErlNifEnv,
    _obj: *mut c_void,
    event: c_int,
    _is_direct_call: c_int,
) {
    if event != 0 {
        // SAFETY: `event` is the fd `enif_select` registered; erts closes it when it is not 0.
        unsafe {
            libc::close(event);
        }
    }
}

/// `tty_monitor_down`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:1235-1245, OTP-29.1.1.
pub(crate) extern "C" fn tty_monitor_down(
    env: *mut ErlNifEnv,
    obj: *mut c_void,
    pid: *mut c_void,
    _mon: *mut c_void,
) {
    if obj.is_null() {
        return;
    }
    // SAFETY: the down callback receives the `TtyResource` written by `new_tty`.
    let tty = unsafe { &mut *obj.cast::<TtyResource>() };
    let pid = if pid.is_null() {
        Term::NIL
    } else {
        // SAFETY: erts passes `ErlNifPid*` which is a live term through the callback.
        unsafe { *pid.cast::<Term>() }
    };
    if pid == tty.self_pid {
        // SAFETY: `ifd` is the input fd of this resource; `tty_rmode` came from tcgetattr.
        unsafe {
            libc::tcsetattr(tty.ifd, libc::TCSANOW, &tty.tty_rmode);
        }
    }
    if pid == tty.reader {
        enif_select(
            env,
            tty.ifd,
            arinsal_nif::ERL_NIF_SELECT_STOP,
            obj,
            ptr::null(),
            arinsal_nif::enif_make_atom(env, c"undefined".as_ptr()),
        );
    }
}

/// A new binary of `env` holding `bytes`.
pub(crate) fn make_binary(env: *mut ErlNifEnv, bytes: &[u8]) -> Option<Term> {
    let mut term = Term::NIL;
    let data = arinsal_nif::enif_make_new_binary(env, bytes.len(), &mut term);
    if data.is_null() {
        return None;
    }
    // SAFETY: enif_make_new_binary returned `bytes.len()` writable bytes at `data`.
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len()) };
    Some(term)
}

/// `*priv_data = value` in a load or upgrade callback.
pub(crate) fn put_priv(priv_data: *mut *mut c_void, value: *mut c_void) {
    if !priv_data.is_null() {
        // SAFETY: the emulator passes a writable `void **priv_data` to the callback.
        unsafe { priv_data.write(value) }
    }
}

/// `*priv_data` in an upgrade callback.
pub(crate) fn get_priv(priv_data: *mut *mut c_void) -> *mut c_void {
    if priv_data.is_null() {
        return ptr::null_mut();
    }
    // SAFETY: the emulator passes a readable `void **priv_data` to the callback.
    unsafe { priv_data.read() }
}

/// Duplicate `fd` with `FD_CLOEXEC`.
pub(crate) fn duplicate(fd: RawFd) -> io::Result<i32> {
    // SAFETY: dup creates a fresh descriptor; mark it close-on-exec before it can
    // be published to another thread or inherited by a concurrently spawned port.
    let copy = unsafe {
        let copy = libc::dup(fd);
        if copy >= 0 && libc::fcntl(copy, libc::F_SETFD, libc::FD_CLOEXEC) < 0 {
            let error = io::Error::last_os_error();
            libc::close(copy);
            return Err(error);
        }
        copy
    };
    if copy < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(copy)
}

/// `isatty(fd)` as erts: true, false (ENOTTY/EINVAL), or ebadf.
pub(crate) fn isatty(fd: i32) -> Result<bool, ()> {
    // SAFETY: isatty only examines the descriptor.
    if unsafe { libc::isatty(fd) } != 0 {
        return Ok(true);
    }
    match io::Error::last_os_error().raw_os_error() {
        Some(libc::EINVAL | libc::ENOTTY) => Ok(false),
        _ => Err(()),
    }
}

/// Last errno.
pub(crate) fn last_errno() -> i32 {
    io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EINVAL)
}

/// Byte-wise compare of two termios values (`sys_memcmp` in tty_init_nif).
pub(crate) fn termios_eq(a: &libc::termios, b: &libc::termios) -> bool {
    // SAFETY: both values are fully initialized termios structs.
    unsafe {
        std::slice::from_raw_parts(
            std::ptr::from_ref(a).cast::<u8>(),
            size_of::<libc::termios>(),
        ) == std::slice::from_raw_parts(
            std::ptr::from_ref(b).cast::<u8>(),
            size_of::<libc::termios>(),
        )
    }
}

/// Apply the raw (non-canonical, no-echo) flags erts sets when `input => raw`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:1108-1127, OTP-29.1.1.
pub(crate) fn apply_raw(mode: &mut libc::termios) {
    mode.c_iflag &= !(libc::ISTRIP | libc::ICRNL);
    mode.c_lflag &= !(libc::ICANON | libc::ECHO);
    mode.c_oflag &= !libc::OPOST;
    mode.c_cc[libc::VMIN] = 1;
    mode.c_cc[libc::VTIME] = 0;
    #[cfg(target_os = "macos")]
    {
        mode.c_cc[libc::VDSUSP] = 0;
    }
}

/// `tcsetattr(ofd, TCSANOW, mode)`.
pub(crate) fn tcsetattr(ofd: i32, mode: &libc::termios) -> io::Result<()> {
    // SAFETY: `ofd` is the resource's output fd and `mode` is a valid termios.
    if unsafe { libc::tcsetattr(ofd, libc::TCSANOW, mode) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// `TIOCGWINSZ` on `fd`.
pub(crate) fn window_size(fd: i32) -> Option<(u16, u16)> {
    let mut ws = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: ioctl writes the provided winsize on success.
    if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } < 0 {
        None
    } else {
        Some((ws.ws_col, ws.ws_row))
    }
}

/// `poll(fd, POLLHUP, 0)` for `tty_is_open`.
pub(crate) fn poll_hup(fd: i32) -> io::Result<Option<bool>> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLHUP,
        revents: 0,
    };
    // SAFETY: pfd is initialized and poll uses one entry.
    let result = unsafe { libc::poll(&mut pfd, 1, 0) };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    if result == 0 {
        return Ok(Some(true));
    }
    if pfd.revents & libc::POLLHUP != 0 {
        return Ok(Some(false));
    }
    Ok(None)
}

/// Result of `tty_write_nif`.
pub(crate) enum WriteOutcome {
    Ok,
    Badarg,
    Errno(i32),
}

#[cfg(any(target_os = "linux", target_os = "android"))]
const MAXIOV: usize = 1024;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
const MAXIOV: usize = 16;

/// `tty_write_nif`: `enif_inspect_iovec` then `writev`, with `enif_ioq_*` on a partial write.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:354-427, OTP-29.1.1.
pub(crate) fn write_iodata(env: *mut ErlNifEnv, ofd: i32, mut head: Term) -> WriteOutcome {
    let mut storage = std::mem::MaybeUninit::<ErlNifIOVec>::uninit();
    let mut iovec = storage.as_mut_ptr();
    while enif_is_identical(head, Term::NIL) == 0 {
        let mut tail = Term::NIL;
        if enif_inspect_iovec(env, MAXIOV, head, &mut tail, &mut iovec) == 0 {
            return WriteOutcome::Badarg;
        }
        head = tail;
        // SAFETY: `enif_inspect_iovec` filled `iovec`.
        let (mut iov, mut size, mut iovcnt) =
            unsafe { ((*iovec).iov, (*iovec).size, (*iovec).iovcnt) };
        let mut q: *mut ErlNifIOQueue = ptr::null_mut();
        loop {
            let res = writev_retry(ofd, iov, iovcnt);
            if res < 0 {
                if !q.is_null() {
                    enif_ioq_destroy(q);
                }
                return WriteOutcome::Errno(last_errno());
            }
            let written = res as usize;
            if written != size && q.is_null() {
                q = enif_ioq_create(ERL_NIF_IOQ_NORMAL);
                enif_ioq_enqv(q, iovec, 0);
            }
            if q.is_null() {
                break;
            }
            let mut remaining = 0usize;
            enif_ioq_deq(q, written, &mut remaining);
            size = remaining;
            if size == 0 {
                enif_ioq_destroy(q);
                break;
            }
            iov = enif_ioq_peek(q, &mut iovcnt);
        }
    }
    WriteOutcome::Ok
}

/// `writev` retrying `EINTR`/`EAGAIN`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:376-380, OTP-29.1.1.
fn writev_retry(fd: i32, iov: *mut SysIOVec, iovcnt: c_int) -> isize {
    loop {
        // SAFETY: `iov` holds `iovcnt` live `SysIOVec` entries with the same layout as `iovec`.
        let n = unsafe { libc::writev(fd, iov.cast(), iovcnt) };
        if n < 0 {
            let err = last_errno();
            if err == libc::EINTR || err == libc::EAGAIN {
                continue;
            }
        }
        return n;
    }
}

/// `read(fd, buf)`.
pub(crate) fn read_fd(fd: i32, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `buf` is writable and `fd` remains open during the call.
    let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// `isprint((char)i)`.
pub(crate) fn is_print(i: i32) -> bool {
    // SAFETY: libc isprint accepts a C int; this cast matches OTP's `(char)i`.
    unsafe { isprint(i as i8 as i32) != 0 }
}

/// `wcwidth((wchar_t)i)`.
pub(crate) fn wide_width(i: i32) -> i32 {
    // SAFETY: wchar_t is a signed integer wide enough for the Unicode scalar.
    unsafe { wcwidth(i as libc::wchar_t) }
}

/// `wcswidth` of native-endian `wchar_t` units in `bytes`.
pub(crate) fn wide_widths(bytes: &[u8]) -> i32 {
    let chars = bytes
        .as_chunks::<{ std::mem::size_of::<libc::wchar_t>() }>()
        .0
        .iter()
        .map(|chunk| libc::wchar_t::from_ne_bytes(*chunk))
        .collect::<Vec<_>>();
    // SAFETY: chars is a valid contiguous wchar_t array for the supplied count.
    unsafe { wcswidth(chars.as_ptr(), chars.len()) }
}

/// `setlocale(LC_CTYPE, "")` then whether `nl_langinfo(CODESET)` is UTF-8.
pub(crate) fn locale_is_utf8() -> bool {
    // SAFETY: C string is static; setlocale returns a process-owned string.
    let locale = unsafe { libc::setlocale(libc::LC_CTYPE, c"".as_ptr()) };
    if locale.is_null() {
        return false;
    }
    // SAFETY: nl_langinfo(CODESET) returns a process-owned NUL-terminated string.
    unsafe { CStr::from_ptr(libc::nl_langinfo(libc::CODESET)) }.to_bytes() == b"UTF-8"
}

/// `setupterm(NULL, -1, &err)`.
pub(crate) fn setupterm() -> io::Result<()> {
    let _lock = TPUTS.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut err = 0;
    // SAFETY: null asks ncurses to use TERM; `err` is writable.
    let status = unsafe { c_setupterm(ptr::null(), -1, &mut err) };
    if status < 0 {
        return Err(io::Error::last_os_error());
    }
    let saved = SAVED_TERM.swap(ptr::null_mut(), Ordering::AcqRel);
    if !saved.is_null() {
        // SAFETY: the previous successful setupterm supplied this ncurses terminal.
        unsafe { del_curterm(saved) };
    }
    // SAFETY: setupterm succeeded while TPUTS serializes all ncurses calls.
    SAVED_TERM.store(unsafe { cur_term }, Ordering::Release);
    Ok(())
}

/// Drop `saved_term` when the last library reference unloads.
pub(crate) fn unload_terminfo() {
    let saved = SAVED_TERM.swap(ptr::null_mut(), Ordering::AcqRel);
    if !saved.is_null() {
        // SAFETY: saved_term is a cur_term from a successful setupterm.
        unsafe { del_curterm(saved) };
    }
}

fn cap_cstr(bytes: &[u8]) -> Option<std::ffi::CString> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    std::ffi::CString::new(&bytes[..end]).ok()
}

/// `tgetnum`.
pub(crate) fn tget_num(bytes: &[u8]) -> Option<i32> {
    let cap = cap_cstr(bytes)?;
    let _lock = TPUTS.lock().unwrap_or_else(|poison| poison.into_inner());
    // SAFETY: cap is NUL-terminated and ncurses global state is serialized.
    Some(unsafe { tgetnum(cap.as_ptr()) })
}

/// `tgetflag`.
pub(crate) fn tget_flag(bytes: &[u8]) -> Option<bool> {
    let cap = cap_cstr(bytes)?;
    let _lock = TPUTS.lock().unwrap_or_else(|poison| poison.into_inner());
    // SAFETY: cap is NUL-terminated and ncurses global state is serialized.
    Some(unsafe { tgetflag(cap.as_ptr()) } != 0)
}

/// `tigetstr`: `Ok(None)` is not supported (`false`), `Err(())` is badarg (`(char*)-1`).
pub(crate) fn tiget_str(bytes: &[u8]) -> Result<Option<Vec<u8>>, ()> {
    let cap = cap_cstr(bytes).ok_or(())?;
    let _lock = TPUTS.lock().unwrap_or_else(|poison| poison.into_inner());
    // SAFETY: cap is NUL-terminated; returned string is owned by ncurses while locked.
    let p = unsafe { tigetstr(cap.as_ptr()) };
    if p.is_null() {
        return Ok(None);
    }
    if p as isize == -1 {
        return Err(());
    }
    // SAFETY: ncurses returns a NUL-terminated capability string.
    Ok(Some(unsafe { CStr::from_ptr(p) }.to_bytes().to_vec()))
}

thread_local! {
    static TPUTS_BYTES: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

extern "C" fn collect_putc(c: c_int) -> c_int {
    TPUTS_BYTES.with(|out| out.borrow_mut().push(c as u8));
    0
}

/// `tparm`/`tputs` of `cap` with `params` (at most 9).
pub(crate) fn tputs_bytes(cap: &[u8], params: &[i64]) -> io::Result<Vec<u8>> {
    let cap = cap_cstr(cap).ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
    let mut slots = [0 as c_long; 9];
    for (slot, value) in params.iter().take(9).enumerate() {
        slots[slot] = *value as c_long;
    }
    let _lock = TPUTS.lock().unwrap_or_else(|poison| poison.into_inner());
    TPUTS_BYTES.with(|out| out.borrow_mut().clear());
    let ent = if params.is_empty() {
        cap.as_ptr()
    } else {
        // SAFETY: cap is NUL-terminated and all nine portable tparm arguments are supplied.
        unsafe {
            tparm(
                cap.as_ptr(),
                slots[0],
                slots[1],
                slots[2],
                slots[3],
                slots[4],
                slots[5],
                slots[6],
                slots[7],
                slots[8],
            )
        }
    };
    if ent.is_null() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ent points to a NUL-terminated ncurses capability; callback appends into TLS.
    unsafe { tputs(ent, 1, collect_putc) };
    Ok(TPUTS_BYTES.with(|out| out.borrow().clone()))
}

fn cstr_bytes(p: *const c_char) -> Option<Vec<u8>> {
    if p.is_null() {
        return None;
    }
    // SAFETY: entries in ncurses name arrays are NUL-terminated strings.
    Some(unsafe { CStr::from_ptr(p) }.to_bytes().to_vec())
}

type CapRow = (Vec<u8>, Vec<u8>, Vec<u8>);

fn walk_cap_table(
    names: *const *const c_char,
    codes: *const *const c_char,
    full: *const *const c_char,
) -> Vec<CapRow> {
    let mut rows = Vec::new();
    for i in 0..1024 {
        // SAFETY: ncurses exports three null-terminated arrays of equal length.
        let (name, code, fullname) = unsafe { (*names.add(i), *codes.add(i), *full.add(i)) };
        let (Some(name), Some(code), Some(fullname)) =
            (cstr_bytes(name), cstr_bytes(code), cstr_bytes(fullname))
        else {
            break;
        };
        rows.push((name, code, fullname));
    }
    rows.reverse();
    rows
}

/// Capability metadata tables for `tinfo_nif`.
pub(crate) fn tinfo_tables() -> [Vec<CapRow>; 3] {
    let _lock = TPUTS.lock().unwrap_or_else(|poison| poison.into_inner());
    [
        walk_cap_table(
            ptr::addr_of!(boolnames),
            ptr::addr_of!(boolcodes),
            ptr::addr_of!(boolfnames),
        ),
        walk_cap_table(
            ptr::addr_of!(numnames),
            ptr::addr_of!(numcodes),
            ptr::addr_of!(numfnames),
        ),
        walk_cap_table(
            ptr::addr_of!(strnames),
            ptr::addr_of!(strcodes),
            ptr::addr_of!(strfnames),
        ),
    ]
}
