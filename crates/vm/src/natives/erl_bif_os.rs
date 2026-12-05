//! OS environment BIFs.
//!
//! Port of erts/emulator/beam/erl_bif_os.c (os_env_0, os_getenv_1, os_putenv_2,
//! os_unsetenv_1, os_getpid_0, os_set_signal_2), OTP-29.1.1. The environment storage is
//! `erts_osenv_t` in `crate::erl_osenv`, protected by its process-wide rwlock.

use super::bif::{bif_badarg, bif_badarg_with_cause, bif_error};
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{Term, TermBuilder, TermKind, atoms};

fn native_bytes(term: Term, key: bool) -> Option<Vec<u8>> {
    if term.as_atom().is_some() {
        return None;
    }
    let mut out = Vec::new();
    if term.classify() == TermKind::Bitstring {
        let bits = arinsal_term::erl_bits::bitstring_bit_len(term)?;
        if !bits.is_multiple_of(8) {
            return None;
        }
        out.resize(bits / 8, 0);
        arinsal_term::erl_bits::copy_binary_range(term, 0, &mut out).ok()?;
    } else {
        let mut cursor = term;
        while cursor != Term::NIL {
            if cursor.classify() != TermKind::List {
                return None;
            }
            // SAFETY: BIF arguments remain rooted in the active process heap during conversion.
            let (head, tail) = unsafe { cursor.cons_ref() }?;
            let code = head
                .as_small()
                .and_then(|n| u32::try_from(n).ok())
                .and_then(char::from_u32)?;
            let mut encoded = [0; 4];
            out.extend_from_slice(code.encode_utf8(&mut encoded).as_bytes());
            cursor = tail;
        }
    }
    if out.contains(&0) || (key && out.contains(&b'=')) {
        return None;
    }
    std::str::from_utf8(&out).ok()?;
    Some(out)
}

fn filename_term(process: &mut crate::Process, bytes: &[u8]) -> Option<Term> {
    let text = std::str::from_utf8(bytes).ok()?;
    let mut tail = Term::NIL;
    for ch in text.chars().rev() {
        let code = Term::small(i64::from(ch as u32))?;
        let mut heap = crate::ProcessHeapHandle(&mut process.heap);
        tail = TermBuilder::new(&mut heap).cons(code, tail);
    }
    Some(tail)
}

/// `os:env/0`.
// Port of erts/emulator/beam/erl_bif_os.c:81-91 (os_getenv_foreach, os_env_0), OTP-29.1.1.
pub(crate) extern "C" fn env_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let env = crate::erl_osenv::read();
    let mut result = Term::NIL;
    for (key, value) in env.iter() {
        let Some(key) = filename_term(process, key) else {
            return bif_badarg(c_p);
        };
        let Some(value) = filename_term(process, value) else {
            return bif_badarg(c_p);
        };
        let mut heap = crate::ProcessHeapHandle(&mut process.heap);
        let pair = TermBuilder::new(&mut heap).tuple2(key, value);
        result = TermBuilder::new(&mut heap).cons(pair, result);
    }
    crate::native_hooks::raw(result)
}

/// `os:getpid/0`: the OS process id as a character list of decimal digits.
// Port of erts/emulator/beam/erl_bif_os.c:60-69 (os_getpid_0), OTP-29.1.1.
pub(crate) extern "C" fn getpid_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let mut buf = [0u8; 21];
    let len = sys_get_pid(&mut buf);
    let mut heap = crate::ProcessHeapHandle(&mut process.heap);
    let term = TermBuilder::new(&mut heap)
        .bytes_to_list(&buf[..len])
        .expect("HAlloc");
    crate::native_hooks::raw(term)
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
pub(crate) extern "C" fn getenv_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let env = crate::erl_osenv::read();
    let Some(key) = native_bytes(crate::bif_table::bif_args::<1>(reg)[0], true) else {
        return bif_badarg(c_p);
    };
    match env.get(&key) {
        Some(value) => match filename_term(process, value) {
            Some(value) => crate::native_hooks::raw(value),
            None => bif_badarg(c_p),
        },
        None => crate::native_hooks::raw(Term::atom(atoms::FALSE)),
    }
}

/// `os:putenv/2`.
// Port of erts/emulator/beam/erl_bif_os.c:113-127 (os_putenv_2), OTP-29.1.1.
pub(crate) extern "C" fn putenv_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let mut env = crate::erl_osenv::write();
    let [key, value] = crate::bif_table::bif_args::<2>(reg);
    let (Some(key), Some(value)) = (native_bytes(key, true), native_bytes(value, false)) else {
        return bif_badarg(c_p);
    };
    env.put(&key, &value);
    crate::native_hooks::raw(Term::atom(atoms::TRUE))
}

/// `os:unsetenv/1`.
// Port of erts/emulator/beam/erl_bif_os.c:129-143 (os_unsetenv_1), OTP-29.1.1.
pub(crate) extern "C" fn unsetenv_1(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let mut env = crate::erl_osenv::write();
    let Some(key) = native_bytes(crate::bif_table::bif_args::<1>(reg)[0], true) else {
        return bif_badarg(c_p);
    };
    env.unset(&key);
    crate::native_hooks::raw(Term::atom(atoms::TRUE))
}

/// `os:set_signal/2`.
// Port of erts/emulator/beam/erl_bif_os.c:145-164 (os_set_signal_2), OTP-29.1.1.
pub(crate) extern "C" fn set_signal_2(c_p: *mut ProcessHeader, reg: *mut u64, _i: u64) -> u64 {
    let process = crate::proc_create::raw::process_from_header(c_p);
    let [signal, action] = crate::bif_table::bif_args::<2>(reg);
    if action != Term::atom(atoms::IGNORE)
        && action != Term::atom(atoms::DEFAULT)
        && action != Term::atom(atoms::HANDLE)
    {
        return bif_badarg_with_cause(c_p, Term::atom(atoms::BADOPT));
    }
    match crate::sys_signals::erts_set_signal(process, signal, action) {
        Ok(true) => Term::atom(atoms::OK).word(),
        Ok(false) => bif_badarg(c_p),
        Err(_) => bif_error(c_p, arinsal_term::exc::EXC_UNDEF),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Process;

    #[test]
    fn getpid_0_returns_decimal_charlist() {
        let mut process = Process::new(crate::boot::test_runtime());
        let raw = getpid_0(
            std::ptr::from_mut(&mut process).cast(),
            std::ptr::null_mut(),
            0,
        );
        assert_ne!(
            raw,
            arinsal_term::THE_NON_VALUE,
            "freason={}",
            process.heap.abi.exc.freason
        );
        let term = crate::native_hooks::from_raw(raw);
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
