//! OTP 29.1.1 `prim_tty` NIF library, linked into the executable as a static NIF library.
//!
//! [`prim_tty_nif_init`] returns the library's `ErlNifEntry` (`ERL_NIF_INIT(prim_tty, ...)`),
//! which the emulator's `erts_static_nif_tab` lists; `erlang:load_nif/2` from `prim_tty` binds
//! it through the same path as a dynamic library. TTY handles are `tty` resources.
// Port of erts/emulator/nifs/common/prim_tty_nif.c, OTP-29.1.1.

mod raw;

use std::ffi::{CStr, c_int, c_void};
use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicPtr, Ordering};

use arinsal_etf::OwnedTerm as O;
use arinsal_nif::{
    ERL_NIF_DIRTY_JOB_IO_BOUND, ERL_NIF_RT_CREATE, ERL_NIF_RT_TAKEOVER, ERL_NIF_SELECT_READ,
    ErlNifEntry, ErlNifEnv, ErlNifFunc, ErlNifResourceTypeInit,
};
use arinsal_term::{ProcessHeap, Term, to_owned};
use num_traits::ToPrimitive;

/// `tty_rt`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:129, OTP-29.1.1.
static TTY_RT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

const IO: u32 = ERL_NIF_DIRTY_JOB_IO_BOUND;

/// `nif_funcs`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:153-174, OTP-29.1.1.
static NIF_FUNCS: [ErlNifFunc; 20] = [
    ErlNifFunc::new(c"isatty", 1, isatty_nif, 0),
    ErlNifFunc::new(c"tty_create", 1, tty_create_nif, 0),
    ErlNifFunc::new(c"tty_init", 2, tty_init_nif, 0),
    ErlNifFunc::new(c"setlocale", 1, setlocale_nif, 0),
    ErlNifFunc::new(c"tty_is_open", 2, tty_is_open_nif, 0),
    ErlNifFunc::new(c"tty_select", 2, tty_select_nif, 0),
    ErlNifFunc::new(c"tty_window_size", 1, tty_window_size_nif, 0),
    ErlNifFunc::new(c"write_nif", 2, tty_write_nif, IO),
    ErlNifFunc::new(c"tty_encoding", 1, tty_encoding_nif, 0),
    ErlNifFunc::new(c"read_nif", 3, tty_read_nif, IO),
    ErlNifFunc::new(c"isprint", 1, isprint_nif, 0),
    ErlNifFunc::new(c"wcwidth", 1, wcwidth_nif, 0),
    ErlNifFunc::new(c"wcswidth", 1, wcswidth_nif, 0),
    ErlNifFunc::new(c"sizeof_wchar", 0, sizeof_wchar_nif, 0),
    ErlNifFunc::new(c"setupterm_nif", 0, tty_setupterm_nif, 0),
    ErlNifFunc::new(c"tigetnum_nif", 1, tty_tigetnum_nif, 0),
    ErlNifFunc::new(c"tigetflag_nif", 1, tty_tigetflag_nif, 0),
    ErlNifFunc::new(c"tinfo_nif", 0, tty_tinfo_nif, 0),
    ErlNifFunc::new(c"tigetstr_nif", 1, tty_tigetstr_nif, 0),
    ErlNifFunc::new(c"tputs_nif", 2, tty_tputs_nif, 0),
];

// Port of erts/emulator/nifs/common/prim_tty_nif.c:181 (ERL_NIF_INIT), OTP-29.1.1.
static ENTRY: ErlNifEntry = ErlNifEntry::new(
    c"prim_tty",
    &NIF_FUNCS,
    Some(load),
    Some(upgrade),
    Some(unload),
);

/// `prim_tty_nif_init`: the entry of the static `prim_tty` library.
// Port of erts/emulator/beam/erl_nif.h:403-404 (ERL_NIF_INIT_DECL with STATIC_ERLANG_NIF),
// OTP-29.1.1.
pub fn prim_tty_nif_init() -> &'static ErlNifEntry {
    &ENTRY
}

/// The atoms `init` creates (`ATOMS`).
// Port of erts/emulator/nifs/common/prim_tty_nif.c:183-199, OTP-29.1.1.
const LOAD_ATOMS: [&CStr; 16] = [
    c"canon",
    c"echo",
    c"ebadf",
    c"undefined",
    c"error",
    c"true",
    c"stdout",
    c"ok",
    c"input",
    c"false",
    c"stdin",
    c"stdout",
    c"stderr",
    c"select",
    c"raw",
    c"sig",
];

fn rt() -> *mut c_void {
    TTY_RT.load(Ordering::Acquire)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1255-1272 (init), OTP-29.1.1.
fn init(env: *mut ErlNifEnv, flags: c_int) {
    let init = ErlNifResourceTypeInit::with_stop_and_down(
        None,
        Some(raw::tty_select_stop),
        Some(raw::tty_monitor_down),
    );
    let kind = arinsal_nif::enif_open_resource_type_x(
        env,
        c"tty".as_ptr(),
        &init,
        flags,
        std::ptr::null_mut(),
    );
    TTY_RT.store(kind, Ordering::Release);
    if raw::LIBRARY_REFC.load(Ordering::Relaxed) == 0 {
        for name in LOAD_ATOMS {
            arinsal_nif::enif_make_atom(env, name.as_ptr());
        }
    }
    raw::LIBRARY_REFC.fetch_add(1, Ordering::Relaxed);
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1274-1278 (load), OTP-29.1.1.
extern "C" fn load(env: *mut ErlNifEnv, priv_data: *mut *mut c_void, _info: Term) -> c_int {
    raw::put_priv(priv_data, std::ptr::null_mut());
    init(env, ERL_NIF_RT_CREATE);
    0
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1281-1295 (unload), OTP-29.1.1.
extern "C" fn unload(_env: *mut ErlNifEnv, _priv_data: *mut c_void) {
    let prev = raw::LIBRARY_REFC.fetch_sub(1, Ordering::Relaxed);
    if prev == 1 {
        raw::unload_terminfo();
    }
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1297-1308 (upgrade), OTP-29.1.1.
extern "C" fn upgrade(
    env: *mut ErlNifEnv,
    priv_data: *mut *mut c_void,
    old_priv_data: *mut *mut c_void,
    _info: Term,
) -> c_int {
    if !raw::get_priv(old_priv_data).is_null() || !raw::get_priv(priv_data).is_null() {
        return -1;
    }
    raw::put_priv(priv_data, std::ptr::null_mut());
    init(env, ERL_NIF_RT_TAKEOVER);
    0
}

/// Switch `LC_CTYPE` to the environment's locale and report whether its codeset is UTF-8.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:747 (setlocale_nif) and
// erts/emulator/sys/common/erl_sys_common_misc.c (erts_init_sys_common_misc), OTP-29.1.1.
pub fn locale_is_utf8() -> bool {
    raw::locale_is_utf8()
}

/// Allocate a `tty` resource for arbitrary fds (erts' `tty_create` only accepts stdout/stderr).
/// The fds are duplicated; `tty_select_stop` closes the copies when the event is not 0.
pub fn create_with_fds(heap: &mut ProcessHeap, input: RawFd, output: RawFd) -> io::Result<Term> {
    let ifd = raw::duplicate(input)?;
    let ofd = raw::duplicate(output)?;
    let mut env = ErlNifEnv::pre_nif(heap, None);
    let term = raw::new_tty(&mut env, rt(), ifd, ofd);
    let _ = env.post_nif();
    term.ok_or_else(|| io::Error::from_raw_os_error(libc::ENOMEM))
}

/// Whether the static library table contains `name/arity`.
pub fn has(name: &str, arity: u32) -> bool {
    ENTRY.has_function(name, arity)
}

/// A NIF argument of the wrong type: the call raises `badarg`.
#[derive(Debug, Clone, Copy)]
struct Badarg;

type Outcome = Result<O, Badarg>;

fn make(env: *mut ErlNifEnv, value: &O) -> Term {
    match value {
        O::Atom(name) => arinsal_nif::enif_make_atom_len(env, name.as_ptr().cast(), name.len()),
        O::Int(n) => arinsal_nif::enif_make_int64(env, *n),
        O::BigInt(n) => match n.to_u64() {
            Some(n) => arinsal_nif::enif_make_uint64(env, n),
            None => arinsal_nif::enif_make_badarg(env),
        },
        O::Float(f) => arinsal_nif::enif_make_double(env, *f),
        O::Binary(bytes) => {
            raw::make_binary(env, bytes).unwrap_or_else(|| arinsal_nif::enif_make_badarg(env))
        }
        O::Tuple(items) => {
            let items = items.iter().map(|item| make(env, item)).collect::<Vec<_>>();
            arinsal_nif::enif_make_tuple_from_array(env, items.as_ptr(), items.len() as u32)
        }
        O::Nil => Term::NIL,
        O::List { elems, tail } if **tail == O::Nil => {
            let items = elems.iter().map(|item| make(env, item)).collect::<Vec<_>>();
            arinsal_nif::enif_make_list_from_array(env, items.as_ptr(), items.len() as u32)
        }
        O::Map(entries) => {
            let keys = entries
                .iter()
                .map(|(key, _)| make(env, key))
                .collect::<Vec<_>>();
            let vals = entries
                .iter()
                .map(|(_, value)| make(env, value))
                .collect::<Vec<_>>();
            let mut out = Term::NIL;
            if arinsal_nif::enif_make_map_from_arrays(
                env,
                keys.as_ptr(),
                vals.as_ptr(),
                keys.len(),
                &mut out,
            ) == 0
            {
                return arinsal_nif::enif_make_badarg(env);
            }
            out
        }
        _ => arinsal_nif::enif_make_badarg(env),
    }
}

fn call(
    env: *mut ErlNifEnv,
    argc: c_int,
    argv: *const Term,
    op: impl FnOnce(&[O]) -> Outcome,
) -> Term {
    let args = raw::args(argc, argv)
        .iter()
        .map(|arg| to_owned(*arg).map_err(|_| Badarg))
        .collect::<Result<Vec<_>, _>>();
    match args.and_then(|args| op(&args)) {
        Ok(result) => make(env, &result),
        Err(Badarg) => arinsal_nif::enif_make_badarg(env),
    }
}

fn atom(name: &str) -> O {
    O::atom(name)
}
fn pair(a: O, b: O) -> O {
    O::Tuple(vec![a, b])
}
fn ok() -> O {
    atom("ok")
}
fn success(value: O) -> O {
    pair(ok(), value)
}
fn error(name: &str) -> O {
    pair(atom("error"), atom(name))
}
fn make_enotsup() -> O {
    error("enotsup")
}
fn make_errno() -> O {
    posix_atom(raw::last_errno())
}
fn posix_atom(code: i32) -> O {
    atom(posix_name(code))
}
fn posix_name(code: i32) -> &'static str {
    match code {
        libc::EPERM => "eperm",
        libc::ENOENT => "enoent",
        libc::ESRCH => "esrch",
        libc::EINTR => "eintr",
        libc::EIO => "eio",
        libc::ENXIO => "enxio",
        libc::E2BIG => "e2big",
        libc::ENOEXEC => "enoexec",
        libc::EBADF => "ebadf",
        libc::ECHILD => "echild",
        libc::EDEADLK => "edeadlk",
        libc::ENOMEM => "enomem",
        libc::EACCES => "eacces",
        libc::EAGAIN => "eagain",
        libc::EBUSY => "ebusy",
        libc::EEXIST => "eexist",
        libc::EXDEV => "exdev",
        libc::ENODEV => "enodev",
        libc::ENOTDIR => "enotdir",
        libc::EISDIR => "eisdir",
        libc::EINVAL => "einval",
        libc::ENFILE => "enfile",
        libc::EMFILE => "emfile",
        libc::ENOTTY => "enotty",
        libc::EFBIG => "efbig",
        libc::ENOSPC => "enospc",
        libc::ESPIPE => "espipe",
        libc::EROFS => "erofs",
        libc::EMLINK => "emlink",
        libc::EPIPE => "epipe",
        libc::EDOM => "edom",
        libc::ERANGE => "erange",
        libc::ENAMETOOLONG => "enametoolong",
        libc::ENOTEMPTY => "enotempty",
        libc::ELOOP => "eloop",
        libc::EOVERFLOW => "eoverflow",
        libc::ENOTSUP => "enotsup",
        libc::EILSEQ => "eilseq",
        libc::ETIMEDOUT => "etimedout",
        libc::ECANCELED => "ecanceled",
        _ => "eio",
    }
}
fn make_errno_error(function: &str) -> O {
    pair(atom("error"), pair(atom(function), make_errno()))
}
fn fd_atom(value: &O) -> Option<i32> {
    match value {
        O::Atom(s) if s == "stdin" => Some(0),
        O::Atom(s) if s == "stdout" => Some(1),
        O::Atom(s) if s == "stderr" => Some(2),
        _ => None,
    }
}
fn number(value: &O) -> Option<i64> {
    match value {
        O::Int(n) => Some(*n),
        O::BigInt(n) => n.to_i64(),
        _ => None,
    }
}
fn unsigned(value: &O) -> Option<u64> {
    match value {
        O::Int(n) => (*n).try_into().ok(),
        O::BigInt(n) => n.to_u64(),
        _ => None,
    }
}
fn list(value: &O) -> Option<&[O]> {
    match value {
        O::Nil => Some(&[]),
        O::List { elems, tail } if **tail == O::Nil => Some(elems),
        _ => None,
    }
}
fn iolist(value: &O, bytes: &mut Vec<u8>) -> Result<(), Badarg> {
    match value {
        O::Binary(b) => bytes.extend_from_slice(b),
        O::Int(n) if (0..=255).contains(n) => bytes.push(*n as u8),
        O::Nil => {}
        O::List { elems, tail } => {
            for e in elems {
                iolist(e, bytes)?;
            }
            iolist(tail, bytes)?;
        }
        _ => return Err(Badarg),
    }
    Ok(())
}

fn ok_term(env: *mut ErlNifEnv) -> Term {
    arinsal_nif::enif_make_atom(env, c"ok".as_ptr())
}

fn result(env: *mut ErlNifEnv, value: Outcome) -> Term {
    match value {
        Ok(value) => make(env, &value),
        Err(Badarg) => arinsal_nif::enif_make_badarg(env),
    }
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:257 (isatty_nif), OTP-29.1.1.
extern "C" fn isatty_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let fd = fd_atom(&a[0]).ok_or(Badarg)?;
        Ok(match raw::isatty(fd) {
            Ok(true) => atom("true"),
            Ok(false) => atom("false"),
            Err(()) => atom("ebadf"),
        })
    })
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:287 (tty_encoding_nif), OTP-29.1.1.
extern "C" fn tty_encoding_nif(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    arinsal_nif::enif_make_atom(env, c"utf8".as_ptr())
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:988 (tty_create_nif), OTP-29.1.1.
extern "C" fn tty_create_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(name) = args.first().and_then(|term| to_owned(*term).ok()) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(ofd) = fd_atom(&name) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if ofd == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    match raw::new_tty(env, rt(), 0, ofd) {
        Some(handle) => {
            let items = [ok_term(env), handle];
            arinsal_nif::enif_make_tuple_from_array(env, items.as_ptr(), 2)
        }
        None => make(env, &make_errno_error("enomem")),
    }
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1074 (tty_init_nif), OTP-29.1.1.
extern "C" fn tty_init_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let (Some(&handle), Some(&opts)) = (args.first(), args.get(1)) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Ok(opts) = to_owned(opts) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let O::Map(entries) = &opts else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(input) = entries
        .iter()
        .find(|(k, _)| *k == atom("input"))
        .map(|(_, v)| v)
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(tty) = raw::tty_mut(rt(), handle) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if tty.tty == raw::TtyState::Unavailable {
        return result(
            env,
            Ok(if *input == atom("raw") {
                make_enotsup()
            } else {
                ok()
            }),
        );
    }
    tty.tty = if *input == atom("raw") {
        raw::TtyState::Enabled
    } else {
        raw::TtyState::Disabled
    };
    let modes_differ = !raw::termios_eq(&tty.tty_smode, &tty.tty_rmode);
    if tty.tty == raw::TtyState::Enabled || modes_differ {
        tty.tty_smode = tty.tty_rmode;
        if tty.tty == raw::TtyState::Enabled {
            raw::apply_raw(&mut tty.tty_smode);
        }
        if raw::tcsetattr(tty.ofd, &tty.tty_smode).is_err() {
            return make(env, &make_errno_error("tcsetattr"));
        }
    }
    let mut pid = Term::NIL;
    if !arinsal_nif::enif_self(env, &mut pid).is_null() {
        tty.self_pid = pid;
        if let Some(obj) = raw::tty_ptr(rt(), handle) {
            arinsal_nif::enif_monitor_process(env, obj.cast(), &pid, std::ptr::null_mut());
        }
    }
    ok_term(env)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:747 (setlocale_nif), OTP-29.1.1.
extern "C" fn setlocale_nif(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    arinsal_nif::enif_make_atom(
        env,
        if raw::locale_is_utf8() {
            c"true".as_ptr()
        } else {
            c"false".as_ptr()
        },
    )
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1213 (tty_select_nif), OTP-29.1.1.
extern "C" fn tty_select_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let (Some(&handle), Some(&reference)) = (args.first(), args.get(1)) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(obj) = raw::tty_ptr(rt(), handle) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(tty) = raw::tty_mut(rt(), handle) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    raw::enif_select(
        env,
        tty.ifd,
        ERL_NIF_SELECT_READ,
        obj.cast(),
        std::ptr::null(),
        reference,
    );
    let mut pid = Term::NIL;
    if !arinsal_nif::enif_self(env, &mut pid).is_null() {
        tty.reader = pid;
        arinsal_nif::enif_monitor_process(env, obj.cast(), &pid, std::ptr::null_mut());
    }
    ok_term(env)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:678 (tty_is_open), OTP-29.1.1.
extern "C" fn tty_is_open_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let (Some(&handle), Some(name)) = (args.first(), args.get(1)) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if raw::tty(rt(), handle).is_none() {
        return arinsal_nif::enif_make_badarg(env);
    }
    let Ok(name) = to_owned(*name) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(fd) = fd_atom(&name) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    match raw::poll_hup(fd) {
        Err(_) => make(env, &make_errno_error("tty_is_open")),
        Ok(Some(true)) => arinsal_nif::enif_make_atom(env, c"true".as_ptr()),
        Ok(Some(false)) => arinsal_nif::enif_make_atom(env, c"false".as_ptr()),
        Ok(None) => arinsal_nif::enif_make_badarg(env),
    }
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1171 (tty_window_size_nif), OTP-29.1.1.
extern "C" fn tty_window_size_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let Some(&handle) = args.first() else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(tty) = raw::tty(rt(), handle) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let ws = raw::window_size(tty.ifd).or_else(|| raw::window_size(tty.ofd));
    let Some((cols, rows)) = ws else {
        return make(env, &make_enotsup());
    };
    let width = if cols > 0 { i64::from(cols) } else { -1 };
    let height = if rows > 0 { i64::from(rows) } else { -1 };
    if width < 0 && height < 0 {
        return make(env, &make_enotsup());
    }
    make(env, &success(pair(O::Int(width), O::Int(height))))
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:354 (tty_write_nif), OTP-29.1.1.
extern "C" fn tty_write_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let (Some(&handle), Some(&iodata)) = (args.first(), args.get(1)) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(tty) = raw::tty(rt(), handle) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    match raw::write_iodata(env, tty.ofd, iodata) {
        raw::WriteOutcome::Ok => ok_term(env),
        raw::WriteOutcome::Badarg => arinsal_nif::enif_make_badarg(env),
        raw::WriteOutcome::Errno(code) => make(env, &pair(atom("error"), posix_atom(code))),
    }
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:429 (tty_read_nif), OTP-29.1.1.
extern "C" fn tty_read_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let args = raw::args(argc, argv);
    let (Some(&handle), Some(&reference), Some(&nterm)) = (args.first(), args.get(1), args.get(2))
    else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(obj) = raw::tty_ptr(rt(), handle) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(tty) = raw::tty(rt(), handle) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Ok(nterm) = to_owned(nterm) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let Some(n) = unsigned(&nterm) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let n = n.min(1024) as usize;
    let mut buf = vec![0u8; n];
    let res = match raw::read_fd(tty.ifd, &mut buf) {
        Ok(0) => return make(env, &error("closed")),
        Ok(got) => got,
        Err(err) => {
            let kind = err.kind();
            if kind != io::ErrorKind::WouldBlock && kind != io::ErrorKind::Interrupted {
                return make(env, &make_errno_error("read"));
            }
            0
        }
    };
    raw::enif_select(
        env,
        tty.ifd,
        ERL_NIF_SELECT_READ,
        obj.cast(),
        std::ptr::null(),
        reference,
    );
    buf.truncate(res);
    make(env, &success(O::Binary(buf)))
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:300 (isprint_nif), OTP-29.1.1.
extern "C" fn isprint_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let i = i32::try_from(number(&a[0]).ok_or(Badarg)?).map_err(|_| Badarg)?;
        Ok(atom(if raw::is_print(i) { "true" } else { "false" }))
    })
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:309 (wcwidth_nif), OTP-29.1.1.
extern "C" fn wcwidth_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let i = i32::try_from(number(&a[0]).ok_or(Badarg)?).map_err(|_| Badarg)?;
        let width = raw::wide_width(i);
        Ok(if width == -1 {
            error("not_printable")
        } else {
            O::Int(i64::from(width))
        })
    })
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:327 (wcswidth_nif), OTP-29.1.1.
extern "C" fn wcswidth_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let mut bytes = Vec::new();
        iolist(&a[0], &mut bytes)?;
        let width = raw::wide_widths(&bytes);
        Ok(if width == -1 {
            error("not_printable")
        } else {
            success(O::Int(i64::from(width)))
        })
    })
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:350 (sizeof_wchar_nif), OTP-29.1.1.
extern "C" fn sizeof_wchar_nif(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    arinsal_nif::enif_make_int(env, size_of::<libc::wchar_t>() as c_int)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:777 (tty_setupterm_nif), OTP-29.1.1.
extern "C" fn tty_setupterm_nif(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    match raw::setupterm() {
        Ok(()) => ok_term(env),
        Err(_) => make(env, &make_errno_error("setupterm")),
    }
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:841 (tty_tigetnum_nif), OTP-29.1.1.
extern "C" fn tty_tigetnum_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let mut bytes = Vec::new();
        iolist(&a[0], &mut bytes)?;
        let n = raw::tget_num(&bytes).ok_or(Badarg)?;
        Ok(O::Int(i64::from(n)))
    })
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:852 (tty_tigetflag_nif), OTP-29.1.1.
extern "C" fn tty_tigetflag_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let mut bytes = Vec::new();
        iolist(&a[0], &mut bytes)?;
        Ok(atom(if raw::tget_flag(&bytes).ok_or(Badarg)? {
            "true"
        } else {
            "false"
        }))
    })
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:865 (tty_tigetstr_nif), OTP-29.1.1.
extern "C" fn tty_tigetstr_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let mut bytes = Vec::new();
        iolist(&a[0], &mut bytes)?;
        match raw::tiget_str(&bytes) {
            Err(()) => Err(Badarg),
            Ok(None) => Ok(atom("false")),
            Ok(Some(bytes)) => Ok(success(O::Binary(bytes))),
        }
    })
}

fn cap_maps(rows: Vec<(Vec<u8>, Vec<u8>, Vec<u8>)>) -> O {
    let charlist =
        |bytes: Vec<u8>| O::list(bytes.into_iter().map(|b| O::Int(i64::from(b))).collect());
    O::list(
        rows.into_iter()
            .map(|(name, code, full)| {
                O::Map(vec![
                    (atom("name"), charlist(name)),
                    (atom("code"), charlist(code)),
                    (atom("full_name"), charlist(full)),
                ])
            })
            .collect(),
    )
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:818 (tty_tinfo_nif), OTP-29.1.1.
extern "C" fn tty_tinfo_nif(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    let [bools, nums, strs] = raw::tinfo_tables();
    make(
        env,
        &O::Map(vec![
            (atom("bool"), cap_maps(bools)),
            (atom("num"), cap_maps(nums)),
            (atom("str"), cap_maps(strs)),
        ]),
    )
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:922 (tty_tputs_nif), OTP-29.1.1.
extern "C" fn tty_tputs_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    call(env, argc, argv, |a| {
        let mut cap = Vec::new();
        iolist(&a[0], &mut cap)?;
        let params = list(&a[1]).ok_or(Badarg)?;
        if params.len() > 9 {
            return Err(Badarg);
        }
        let mut values = Vec::with_capacity(params.len());
        for value in params {
            values.push(number(value).ok_or(Badarg)?);
        }
        match raw::tputs_bytes(&cap, &values) {
            Ok(bytes) => Ok(success(O::Binary(bytes))),
            Err(_) => Ok(make_errno_error("tparm")),
        }
    })
}

#[cfg(test)]
use arinsal_term_test_symbols as _;
