//! The `prim_tty` NIFs: the function table, load/upgrade/unload, the `tty` resource and its
//! stop/down callbacks, tty I/O, locale and wide-character queries and the termcap calls.
// Port of erts/emulator/nifs/common/prim_tty_nif.c, OTP-29.1.1 (the Unix side).

use std::ffi::{CStr, c_int, c_long, c_void};
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

use arinsal_nif::{
    ERL_NIF_DIRTY_JOB_IO_BOUND, ERL_NIF_IOQ_NORMAL, ERL_NIF_LATIN1, ERL_NIF_RT_CREATE,
    ERL_NIF_RT_TAKEOVER, ERL_NIF_SELECT_READ, ERL_NIF_SELECT_STOP, ErlNifBinary, ErlNifEntry,
    ErlNifEnv, ErlNifFunc, ErlNifIOQueue, ErlNifIOVec, ErlNifResourceTypeInit,
};
use arinsal_term::Term;

use crate::raw::{self, CapTable, StaticTerm, Tigetstr, TtyState};

/// `MAXIOV`: `IOV_MAX` (1024 on Linux and macOS).
const MAXIOV: usize = 1024;

/// `static ErlNifResourceType *tty_rt`.
static TTY_RT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

fn tty_rt() -> *mut c_void {
    TTY_RT.load(Ordering::Relaxed)
}

const IO: u32 = ERL_NIF_DIRTY_JOB_IO_BOUND;

/// `nif_funcs`.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:153-174, OTP-29.1.1.
static NIF_FUNCS: [ErlNifFunc; 20] = [
    ErlNifFunc::new(c"isatty", 1, isatty_nif, 0),
    ErlNifFunc::new(c"tty_create", 1, tty_create_nif, 0),
    ErlNifFunc::new(c"tty_init", 2, tty_init_nif, 0),
    ErlNifFunc::new(c"setlocale", 1, setlocale_nif, 0),
    ErlNifFunc::new(c"tty_is_open", 2, tty_is_open, 0),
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
pub(crate) static ENTRY: ErlNifEntry = ErlNifEntry::new(
    c"prim_tty",
    &NIF_FUNCS,
    Some(load),
    Some(upgrade),
    Some(unload),
);

// ATOMS (prim_tty_nif.c:183-199).
static ATOM_CANON: StaticTerm = StaticTerm::new();
static ATOM_ECHO: StaticTerm = StaticTerm::new();
static ATOM_EBADF: StaticTerm = StaticTerm::new();
static ATOM_UNDEFINED: StaticTerm = StaticTerm::new();
static ATOM_ERROR: StaticTerm = StaticTerm::new();
static ATOM_TRUE: StaticTerm = StaticTerm::new();
static ATOM_STDOUT: StaticTerm = StaticTerm::new();
static ATOM_OK: StaticTerm = StaticTerm::new();
static ATOM_INPUT: StaticTerm = StaticTerm::new();
static ATOM_FALSE: StaticTerm = StaticTerm::new();
static ATOM_STDIN: StaticTerm = StaticTerm::new();
static ATOM_STDERR: StaticTerm = StaticTerm::new();
static ATOM_SELECT: StaticTerm = StaticTerm::new();
static ATOM_RAW: StaticTerm = StaticTerm::new();
static ATOM_SIG: StaticTerm = StaticTerm::new();

fn make_atom(env: *mut ErlNifEnv, name: &CStr) -> Term {
    arinsal_nif::enif_make_atom(env, name.as_ptr())
}

fn make_tuple2(env: *mut ErlNifEnv, a: Term, b: Term) -> Term {
    arinsal_nif::enif_make_tuple_from_array(env, [a, b].as_ptr(), 2)
}

fn make_error(env: *mut ErlNifEnv, reason: Term) -> Term {
    make_tuple2(env, ATOM_ERROR.get(), reason)
}

fn make_enotsup(env: *mut ErlNifEnv) -> Term {
    let reason = make_atom(env, c"enotsup");
    make_error(env, reason)
}

/// `enif_make_atom(env, erl_errno_id(errno))`.
fn make_errno(env: *mut ErlNifEnv, errno: c_int) -> Term {
    let name = arinsal_drv::errno_id(errno);
    arinsal_nif::enif_make_atom_len(env, name.as_ptr().cast(), name.len())
}

fn make_errno_error(env: *mut ErlNifEnv, function: &CStr) -> Term {
    let errno = raw::errno();
    let function = make_atom(env, function);
    let reason = make_errno(env, errno);
    let reason = make_tuple2(env, function, reason);
    make_error(env, reason)
}

fn is_identical(a: Term, b: Term) -> bool {
    arinsal_nif::enif_is_identical(a, b) != 0
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:224-236 (tty_get_fd), OTP-29.1.1.
fn tty_get_fd(atom: Term) -> Option<c_int> {
    if is_identical(atom, ATOM_STDOUT.get()) {
        Some(libc::STDOUT_FILENO)
    } else if is_identical(atom, ATOM_STDIN.get()) {
        Some(libc::STDIN_FILENO)
    } else if is_identical(atom, ATOM_STDERR.get()) {
        Some(libc::STDERR_FILENO)
    } else {
        None
    }
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:257-285 (isatty_nif), OTP-29.1.1.
extern "C" fn isatty_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    if let Some(fd) = tty_get_fd(argv[0]) {
        if raw::isatty(fd) != 0 {
            return ATOM_TRUE.get();
        }
        let errno = raw::errno();
        if errno == libc::EINVAL || errno == libc::ENOTTY {
            return ATOM_FALSE.get();
        }
        return ATOM_EBADF.get();
    }
    arinsal_nif::enif_make_badarg(env)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:287-298 (tty_encoding_nif), OTP-29.1.1.
extern "C" fn tty_encoding_nif(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    make_atom(env, c"utf8")
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:300-307 (isprint_nif), OTP-29.1.1.
extern "C" fn isprint_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let mut i: c_int = 0;
    if arinsal_nif::enif_get_int(env, argv[0], &mut i) != 0 {
        return if raw::isprint(c_int::from(i as i8)) != 0 {
            ATOM_TRUE.get()
        } else {
            ATOM_FALSE.get()
        };
    }
    arinsal_nif::enif_make_badarg(env)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:309-325 (wcwidth_nif), OTP-29.1.1.
extern "C" fn wcwidth_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let mut i: c_int = 0;
    if arinsal_nif::enif_get_int(env, argv[0], &mut i) != 0 {
        let width = raw::wc_width(i as libc::wchar_t);
        if width == -1 {
            let reason = make_atom(env, c"not_printable");
            return make_error(env, reason);
        }
        return arinsal_nif::enif_make_int(env, width);
    }
    arinsal_nif::enif_make_badarg(env)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:327-348 (wcswidth_nif), OTP-29.1.1.
extern "C" fn wcswidth_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let mut bin = ErlNifBinary::default();
    if arinsal_nif::enif_inspect_iolist_as_binary(env, argv[0], &mut bin) != 0 {
        let width = raw::wcs_width(&bin);
        if width == -1 {
            let reason = make_atom(env, c"not_printable");
            return make_error(env, reason);
        }
        let width = arinsal_nif::enif_make_int(env, width);
        return make_tuple2(env, ATOM_OK.get(), width);
    }
    arinsal_nif::enif_make_badarg(env)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:350-352 (sizeof_wchar_nif), OTP-29.1.1.
extern "C" fn sizeof_wchar_nif(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    arinsal_nif::enif_make_int(env, size_of::<libc::wchar_t>() as c_int)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:354-427 (tty_write_nif), OTP-29.1.1.
extern "C" fn tty_write_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let mut head = argv[1];
    let mut tail = Term::NIL;
    let mut q: *mut ErlNifIOQueue = std::ptr::null_mut();
    let mut vec = ErlNifIOVec::prealloc();
    let mut iovec: *mut ErlNifIOVec = &raw mut vec;
    let Some(tty) = raw::get_tty(env, argv[0], tty_rt()) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    while !is_identical(head, Term::NIL) {
        if arinsal_nif::enif_inspect_iovec(env, MAXIOV, head, &mut tail, &mut iovec) == 0 {
            return arinsal_nif::enif_make_badarg(env);
        }
        head = tail;
        let (mut iov, mut size, mut iovcnt) = raw::iovec_fields(iovec);
        loop {
            let res = loop {
                let res = raw::writev(tty.ofd, iov, iovcnt);
                if !(res < 0 && matches!(raw::errno(), libc::EINTR | libc::EAGAIN)) {
                    break res;
                }
            };
            if res < 0 {
                let errno = raw::errno();
                if !q.is_null() {
                    arinsal_nif::enif_ioq_destroy(q);
                }
                let reason = make_errno(env, errno);
                return make_error(env, reason);
            }
            if res as usize != size && q.is_null() {
                q = arinsal_nif::enif_ioq_create(ERL_NIF_IOQ_NORMAL);
                arinsal_nif::enif_ioq_enqv(q, iovec, 0);
            }
            if !q.is_null() {
                arinsal_nif::enif_ioq_deq(q, res as usize, &mut size);
                if size == 0 {
                    arinsal_nif::enif_ioq_destroy(q);
                    q = std::ptr::null_mut();
                } else {
                    iov = arinsal_nif::enif_ioq_peek(q, &mut iovcnt);
                }
            }
            if q.is_null() {
                break;
            }
        }
    }
    ATOM_OK.get()
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:429-676 (tty_read_nif), OTP-29.1.1.
extern "C" fn tty_read_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let mut bin = ErlNifBinary::default();
    let mut n: u64 = 0;
    debug_assert_eq!(argv.len(), 3);
    let Some(tty) = raw::get_tty(env, argv[0], tty_rt()) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    if arinsal_nif::enif_get_uint64(env, argv[2], &mut n) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let n = n.min(1024) as usize;
    let select_event = tty.ifd;
    arinsal_nif::enif_alloc_binary(n, &mut bin);
    let mut res = raw::read(tty.ifd, &mut bin);
    if res < 0 {
        let errno = raw::errno();
        if errno != libc::EAGAIN && errno != libc::EINTR {
            arinsal_nif::enif_release_binary(&mut bin);
            return make_errno_error(env, c"read");
        }
        res = 0;
    } else if res == 0 {
        arinsal_nif::enif_release_binary(&mut bin);
        let reason = make_atom(env, c"closed");
        return make_error(env, reason);
    }
    raw::enif_select(
        env,
        select_event,
        ERL_NIF_SELECT_READ,
        tty,
        std::ptr::null(),
        argv[1],
    );
    let res = res as usize;
    let res_term = if res == bin.size {
        arinsal_nif::enif_make_binary(env, &mut bin)
    } else if res < bin.size / 2 {
        let res_term = raw::make_new_binary(env, &raw::binary_bytes(&bin)[..res]);
        arinsal_nif::enif_release_binary(&mut bin);
        res_term
    } else {
        arinsal_nif::enif_realloc_binary(&mut bin, res);
        arinsal_nif::enif_make_binary(env, &mut bin)
    };
    make_tuple2(env, ATOM_OK.get(), res_term)
}

/// Poll if stdin/stdout/stderr are still open.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:678-745 (tty_is_open), OTP-29.1.1.
extern "C" fn tty_is_open(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    if raw::get_tty(env, argv[0], tty_rt()).is_none() {
        return arinsal_nif::enif_make_badarg(env);
    }
    if let Some(fd) = tty_get_fd(argv[1]) {
        let mut fds = libc::pollfd {
            fd,
            events: libc::POLLHUP,
            revents: 0,
        };
        let ret = raw::poll(&mut fds);
        if ret < 0 {
            return make_errno_error(env, c"tty_is_open");
        } else if ret == 0 {
            return ATOM_TRUE.get();
        } else if ret == 1 && fds.revents & libc::POLLHUP != 0 {
            return ATOM_FALSE.get();
        }
    }
    arinsal_nif::enif_make_badarg(env)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:747-771 (setlocale_nif), OTP-29.1.1.
extern "C" fn setlocale_nif(_env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    // Set international environment
    if raw::setlocale_codeset_is_utf8() {
        return ATOM_TRUE.get();
    }
    ATOM_FALSE.get()
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:777-796 (tty_setupterm_nif), OTP-29.1.1.
extern "C" fn tty_setupterm_nif(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    if !raw::tty_setupterm() {
        return make_errno_error(env, c"setupterm");
    }
    ATOM_OK.get()
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:798-816 (tty_tinfo_make_map), OTP-29.1.1.
fn tty_tinfo_make_map(env: *mut ErlNifEnv, table: CapTable) -> Term {
    let mut res = Term::NIL;
    let ks = [
        make_atom(env, c"name"),
        make_atom(env, c"code"),
        make_atom(env, c"full_name"),
    ];
    let mut i = 0;
    while let Some([name, code, fname]) = raw::cap_table_entry(table, i) {
        let mut map = Term::NIL;
        let vs = [
            arinsal_nif::enif_make_string(env, name, ERL_NIF_LATIN1),
            arinsal_nif::enif_make_string(env, code, ERL_NIF_LATIN1),
            arinsal_nif::enif_make_string(env, fname, ERL_NIF_LATIN1),
        ];
        arinsal_nif::enif_make_map_from_arrays(env, ks.as_ptr(), vs.as_ptr(), 3, &mut map);
        res = arinsal_nif::enif_make_list_cell(env, map, res);
        i += 1;
    }
    res
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:818-839 (tty_tinfo_nif), OTP-29.1.1.
extern "C" fn tty_tinfo_nif(env: *mut ErlNifEnv, _argc: c_int, _argv: *const Term) -> Term {
    let ks = [
        make_atom(env, c"bool"),
        make_atom(env, c"num"),
        make_atom(env, c"str"),
    ];
    let vs = [
        tty_tinfo_make_map(env, CapTable::Bool),
        tty_tinfo_make_map(env, CapTable::Num),
        tty_tinfo_make_map(env, CapTable::Str),
    ];
    let mut res = Term::NIL;
    arinsal_nif::enif_make_map_from_arrays(env, ks.as_ptr(), vs.as_ptr(), 3, &mut res);
    res
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:841-850 (tty_tigetnum_nif), OTP-29.1.1.
extern "C" fn tty_tigetnum_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let mut cap = ErlNifBinary::default();
    if arinsal_nif::enif_inspect_iolist_as_binary(env, argv[0], &mut cap) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    arinsal_nif::enif_make_int(env, raw::tget_num(&cap))
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:852-863 (tty_tigetflag_nif), OTP-29.1.1.
extern "C" fn tty_tigetflag_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let mut cap = ErlNifBinary::default();
    if arinsal_nif::enif_inspect_iolist_as_binary(env, argv[0], &mut cap) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    if raw::tget_flag(&cap) != 0 {
        return ATOM_TRUE.get();
    }
    ATOM_FALSE.get()
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:865-881 (tty_tigetstr_nif), OTP-29.1.1.
extern "C" fn tty_tigetstr_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let mut cap = ErlNifBinary::default();
    if arinsal_nif::enif_inspect_iolist_as_binary(env, argv[0], &mut cap) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    match raw::tiget_str(&cap) {
        // Not supported by terminal
        Tigetstr::Absent => ATOM_FALSE.get(),
        // Invalid capability
        Tigetstr::Invalid => arinsal_nif::enif_make_badarg(env),
        Tigetstr::Str(str) => {
            let ret = raw::make_new_binary(env, str);
            make_tuple2(env, ATOM_OK.get(), ret)
        }
    }
}

/// `static int library_refc`.
static LIBRARY_REFC: AtomicUsize = AtomicUsize::new(0);

// Port of erts/emulator/nifs/common/prim_tty_nif.c:920-985 (tty_tputs_nif), OTP-29.1.1.
extern "C" fn tty_tputs_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let mut cap = ErlNifBinary::default();
    let mut params: [c_long; 9] = [0; 9];
    let mut slot = 0;
    if arinsal_nif::enif_inspect_iolist_as_binary(env, argv[0], &mut cap) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    {
        let mut head = Term::NIL;
        let mut tail = argv[1];
        while arinsal_nif::enif_get_list_cell(env, tail, &mut head, &mut tail) != 0 {
            // erts writes `params + slot` unchecked; prim_tty passes at most 9 parameters.
            let Some(param) = params.get_mut(slot) else {
                return arinsal_nif::enif_make_badarg(env);
            };
            if arinsal_nif::enif_get_long(env, head, param) == 0 {
                return arinsal_nif::enif_make_badarg(env);
            }
            slot += 1;
        }
        if arinsal_nif::enif_is_empty_list(env, tail) == 0 {
            arinsal_nif::enif_make_badarg(env);
        }
    }
    let Some(ret) = raw::tty_tputs(env, &cap, &params, slot) else {
        return make_errno_error(env, c"tparm");
    };
    make_tuple2(env, ATOM_OK.get(), ret)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:988-1072 (tty_create_nif), OTP-29.1.1.
extern "C" fn tty_create_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let mut tty = raw::alloc_tty(tty_rt());
    tty.tty = TtyState::Unavailable;
    tty.ifd = 0;
    tty.ofd = 0;
    match tty_get_fd(argv[0]) {
        Some(ofd) if ofd != 0 => tty.ofd = ofd,
        _ => return arinsal_nif::enif_make_badarg(env),
    }
    let ofd = tty.ofd;
    if raw::tcgetattr(ofd, &mut tty.tty_rmode) >= 0 {
        tty.tty = TtyState::Disabled;
    }
    tty.tty_smode = tty.tty_rmode;
    let tty_term = raw::make_resource(env, tty);
    raw::release_resource(tty);
    arinsal_nif::enif_set_pid_undefined(&mut tty.self_);
    arinsal_nif::enif_set_pid_undefined(&mut tty.reader);
    make_tuple2(env, ATOM_OK.get(), tty_term)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1074-1169 (tty_init_nif), OTP-29.1.1.
extern "C" fn tty_init_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let mut input = Term::NIL;
    if argc != 2 || arinsal_nif::enif_is_map(env, argv[1]) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    let Some(mut tty) = raw::get_tty(env, argv[0], tty_rt()) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    let input_key = make_atom(env, c"input");
    if arinsal_nif::enif_get_map_value(env, argv[1], input_key, &mut input) == 0 {
        return arinsal_nif::enif_make_badarg(env);
    }
    if tty.tty == TtyState::Unavailable {
        if is_identical(input, ATOM_RAW.get()) {
            return make_enotsup(env);
        }
        return ATOM_OK.get();
    }
    tty.tty = if is_identical(input, ATOM_RAW.get()) {
        TtyState::Enabled
    } else {
        TtyState::Disabled
    };
    if tty.tty == TtyState::Enabled || raw::termios_differ(&tty.tty_smode, &tty.tty_rmode) {
        // Restore the original mode, that is canonical echo mode
        tty.tty_smode = tty.tty_rmode;
        if tty.tty == TtyState::Enabled {
            // Default characteristics for all usage including termcap output.
            tty.tty_smode.c_iflag &= !libc::ISTRIP;
            // Turn canonical (line mode) off.
            tty.tty_smode.c_iflag &= !libc::ICRNL;
            tty.tty_smode.c_lflag &= !libc::ICANON;
            tty.tty_smode.c_oflag &= !libc::OPOST;
            tty.tty_smode.c_cc[libc::VMIN] = 1;
            tty.tty_smode.c_cc[libc::VTIME] = 0;
            #[cfg(any(target_os = "macos", target_os = "freebsd"))]
            {
                tty.tty_smode.c_cc[libc::VDSUSP] = 0;
            }
            // Turn echo off.
            tty.tty_smode.c_lflag &= !libc::ECHO;
        }
        if raw::tcsetattr(tty.ofd, &tty.tty_smode) < 0 {
            return make_errno_error(env, c"tcsetattr");
        }
    }
    arinsal_nif::enif_self(env, &mut tty.self_);
    let self_ = tty.self_;
    raw::monitor_process(env, tty, &self_);
    ATOM_OK.get()
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1171-1211 (tty_window_size_nif), OTP-29.1.1.
extern "C" fn tty_window_size_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let mut width: c_int = -1;
    let mut height: c_int = -1;
    let Some(tty) = raw::get_tty(env, argv[0], tty_rt()) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    {
        let mut ws = libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        if raw::ioctl_tiocgwinsz(tty.ifd, &mut ws) == 0
            || raw::ioctl_tiocgwinsz(tty.ofd, &mut ws) == 0
        {
            if ws.ws_col > 0 {
                width = c_int::from(ws.ws_col);
            }
            if ws.ws_row > 0 {
                height = c_int::from(ws.ws_row);
            }
        }
    }
    if width == -1 && height == -1 {
        return make_enotsup(env);
    }
    let size = make_tuple2(
        env,
        arinsal_nif::enif_make_int(env, width),
        arinsal_nif::enif_make_int(env, height),
    );
    make_tuple2(env, ATOM_OK.get(), size)
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1213-1233 (tty_select_nif), OTP-29.1.1.
extern "C" fn tty_select_nif(env: *mut ErlNifEnv, argc: c_int, argv: *const Term) -> Term {
    let argv = raw::args(argc, argv);
    let Some(mut tty) = raw::get_tty(env, argv[0], tty_rt()) else {
        return arinsal_nif::enif_make_badarg(env);
    };
    raw::enif_select(
        env,
        tty.ifd,
        ERL_NIF_SELECT_READ,
        tty,
        std::ptr::null(),
        argv[1],
    );
    arinsal_nif::enif_self(env, &mut tty.reader);
    let reader = tty.reader;
    raw::monitor_process(env, tty, &reader);
    ATOM_OK.get()
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1235-1245 (tty_monitor_down), OTP-29.1.1.
extern "C" fn tty_monitor_down(
    caller_env: *mut ErlNifEnv,
    obj: *mut c_void,
    pid: *mut c_void,
    _mon: *mut c_void,
) {
    let tty = raw::callback_tty(obj);
    let pid = raw::callback_pid(pid);
    if arinsal_nif::enif_compare(pid, tty.self_) == 0 {
        raw::tcsetattr(tty.ifd, &tty.tty_rmode);
    }
    if arinsal_nif::enif_compare(pid, tty.reader) == 0 {
        raw::enif_select(
            caller_env,
            tty.ifd,
            ERL_NIF_SELECT_STOP,
            tty,
            std::ptr::null(),
            ATOM_UNDEFINED.get(),
        );
    }
}

/// Only used to close the signal pipe on unix.
// Port of erts/emulator/nifs/common/prim_tty_nif.c:1247-1253 (tty_select_stop), OTP-29.1.1.
extern "C" fn tty_select_stop(
    _caller_env: *mut ErlNifEnv,
    _obj: *mut c_void,
    event: c_int,
    _is_direct_call: c_int,
) {
    if event != 0 {
        raw::close(event);
    }
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1255-1272 (init), OTP-29.1.1.
fn init(env: *mut ErlNifEnv, rt_flags: c_int) {
    let rt = ErlNifResourceTypeInit::with_stop_and_down(
        None,
        Some(tty_select_stop),
        Some(tty_monitor_down),
    );
    let tty_rt = arinsal_nif::enif_open_resource_type_x(
        env,
        c"tty".as_ptr(),
        &rt,
        rt_flags,
        std::ptr::null_mut(),
    );
    TTY_RT.store(tty_rt, Ordering::Relaxed);
    if LIBRARY_REFC.load(Ordering::Relaxed) == 0 {
        raw::TPUTS_MUTEX.store(
            arinsal_nif::enif_mutex_create(c"tputs_muex".as_ptr().cast_mut()),
            Ordering::Relaxed,
        );
        for (slot, name) in [
            (&ATOM_CANON, c"canon"),
            (&ATOM_ECHO, c"echo"),
            (&ATOM_EBADF, c"ebadf"),
            (&ATOM_UNDEFINED, c"undefined"),
            (&ATOM_ERROR, c"error"),
            (&ATOM_TRUE, c"true"),
            (&ATOM_STDOUT, c"stdout"),
            (&ATOM_OK, c"ok"),
            (&ATOM_INPUT, c"input"),
            (&ATOM_FALSE, c"false"),
            (&ATOM_STDIN, c"stdin"),
            (&ATOM_STDOUT, c"stdout"),
            (&ATOM_STDERR, c"stderr"),
            (&ATOM_SELECT, c"select"),
            (&ATOM_RAW, c"raw"),
            (&ATOM_SIG, c"sig"),
        ] {
            slot.set(make_atom(env, name));
        }
    }
    LIBRARY_REFC.fetch_add(1, Ordering::Relaxed);
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1274-1279 (load), OTP-29.1.1.
extern "C" fn load(env: *mut ErlNifEnv, priv_data: *mut *mut c_void, _load_info: Term) -> c_int {
    raw::put_priv(priv_data, std::ptr::null_mut());
    init(env, ERL_NIF_RT_CREATE);
    0
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1281-1295 (unload), OTP-29.1.1.
extern "C" fn unload(_env: *mut ErlNifEnv, _priv_data: *mut c_void) {
    if LIBRARY_REFC.fetch_sub(1, Ordering::Relaxed) == 1 {
        arinsal_nif::enif_mutex_destroy(
            raw::TPUTS_MUTEX.swap(std::ptr::null_mut(), Ordering::Relaxed),
        );
        raw::del_saved_term();
    }
}

// Port of erts/emulator/nifs/common/prim_tty_nif.c:1297-1309 (upgrade), OTP-29.1.1.
extern "C" fn upgrade(
    env: *mut ErlNifEnv,
    priv_data: *mut *mut c_void,
    old_priv_data: *mut *mut c_void,
    _load_info: Term,
) -> c_int {
    if !raw::get_priv(old_priv_data).is_null() {
        return -1; // Don't know how to do that
    }
    if !raw::get_priv(priv_data).is_null() {
        return -1; // Don't know how to do that
    }
    raw::put_priv(priv_data, std::ptr::null_mut());
    init(env, ERL_NIF_RT_TAKEOVER);
    0
}
