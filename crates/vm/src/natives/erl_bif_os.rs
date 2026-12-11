//! OS environment BIFs.
//!
//! Port of erts/emulator/beam/erl_bif_os.c (os_env_0, os_getenv_1, os_putenv_2,
//! os_unsetenv_1, os_getpid_0, os_set_signal_2), OTP-29.1.1. The environment storage is
//! `erts_osenv_t` in `crate::erl_osenv`, protected by its process-wide rwlock.

use super::bif::{bif_badarg, bif_badarg_with_cause};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{ErtsCodePtr, Term, TermBuilder, atoms};

/// `os:env/0`.
// Port of erts/emulator/beam/erl_bif_os.c:81-91 (os_getenv_foreach, os_env_0), OTP-29.1.1.
pub(crate) extern "C" fn env_0(c_p: *mut ProcessHeader, _reg: *mut Term, _i: ErtsCodePtr) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let env = crate::erl_osenv::read();
    let mut result = Term::NIL;
    for (key, value) in env.iter() {
        let key = super::erl_unicode::convert_native_to_filename(p, key);
        let value = super::erl_unicode::convert_native_to_filename(p, value);
        let mut heap = crate::ProcessHeapHandle(p.heap_mut());
        let pair = TermBuilder::new(&mut heap).tuple2(key, value);
        result = TermBuilder::new(&mut heap).cons(pair, result);
    }
    crate::native_hooks::from_raw(crate::native_hooks::raw(result))
}

/// `os:getpid/0`: the OS process id as a character list of decimal digits.
// Port of erts/emulator/beam/erl_bif_os.c:60-69 (os_getpid_0), OTP-29.1.1.
pub(crate) extern "C" fn getpid_0(
    c_p: *mut ProcessHeader,
    _reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let mut buf = [0u8; 21];
    let len = sys_get_pid(&mut buf);
    let mut heap = crate::ProcessHeapHandle(p.heap_mut());
    let term = TermBuilder::new(&mut heap).bytes_to_list(&buf[..len]);
    crate::native_hooks::from_raw(crate::native_hooks::raw(term))
}

/// Decimal OS pid into `buf`, as `sys_get_pid`.
fn sys_get_pid(buf: &mut [u8; 21]) -> usize {
    let mut n = u64::from(std::process::id());
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    let len = buf.len() - i;
    buf.copy_within(i.., 0);
    len
}

/// `os:getenv/1`.
// Port of erts/emulator/beam/erl_bif_os.c:94-111 (os_getenv_1), OTP-29.1.1.
pub(crate) extern "C" fn getenv_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let env = crate::erl_osenv::read();
    let Some(key) =
        crate::erl_osenv::convert_to_native(crate::bif_table::bif_args::<1>(reg)[0], true)
    else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    crate::native_hooks::from_raw(match env.get(&key) {
        Some(value) => {
            crate::native_hooks::raw(super::erl_unicode::convert_native_to_filename(p, value))
        }
        None => crate::native_hooks::raw(Term::atom(atoms::FALSE)),
    })
}

/// `os:putenv/2`.
// Port of erts/emulator/beam/erl_bif_os.c:113-127 (os_putenv_2), OTP-29.1.1.
pub(crate) extern "C" fn putenv_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let mut env = crate::erl_osenv::write();
    let [key, value] = crate::bif_table::bif_args::<2>(reg);
    let (Some(key), Some(value)) = (
        crate::erl_osenv::convert_to_native(key, true),
        crate::erl_osenv::convert_to_native(value, false),
    ) else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    env.put(&key, &value);
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::TRUE)))
}

/// `os:unsetenv/1`.
// Port of erts/emulator/beam/erl_bif_os.c:129-143 (os_unsetenv_1), OTP-29.1.1.
pub(crate) extern "C" fn unsetenv_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let mut env = crate::erl_osenv::write();
    let Some(key) =
        crate::erl_osenv::convert_to_native(crate::bif_table::bif_args::<1>(reg)[0], true)
    else {
        return crate::native_hooks::from_raw(bif_badarg(c_p));
    };
    env.unset(&key);
    crate::native_hooks::from_raw(crate::native_hooks::raw(Term::atom(atoms::TRUE)))
}

/// `os:set_signal/2`.
// Port of erts/emulator/beam/erl_bif_os.c:145-164 (os_set_signal_2), OTP-29.1.1.
pub(crate) extern "C" fn set_signal_2(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let [signal, action] = crate::bif_table::bif_args::<2>(reg);
    if action != Term::atom(atoms::IGNORE)
        && action != Term::atom(atoms::DEFAULT)
        && action != Term::atom(atoms::HANDLE)
    {
        return crate::native_hooks::from_raw(bif_badarg_with_cause(
            c_p,
            Term::atom(atoms::BADOPT),
        ));
    }
    crate::native_hooks::from_raw(if crate::sys_signals::erts_set_signal(signal, action) {
        Term::atom(atoms::OK).word()
    } else {
        bif_badarg(c_p)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn getpid_0_returns_decimal_charlist() {
        let mut process = crate::boot::test_empty_process();
        let term = getpid_0(
            std::ptr::from_mut::<crate::Process>(&mut process).cast(),
            std::ptr::null_mut(),
            arinsal_term::ErtsCodePtr::NULL,
        );
        assert_ne!(
            term,
            Term::NON_VALUE,
            "freason={}",
            process.heap.abi.exc.freason
        );
        let expected = std::process::id().to_string();
        let mut chars = String::new();
        let mut cursor = term;
        while cursor != Term::NIL {
            // SAFETY: `getpid_0` built this cons cell on `process.heap`.
            let (head, tail) = unsafe { cursor.cons_ref() }.expect("pid charlist cons");
            let code = head.as_small().expect("digit smallint") as u32;
            chars.push(char::from_u32(code).expect("digit char"));
            cursor = tail;
        }
        similar_asserts::assert_eq!(chars, expected);
    }
}
