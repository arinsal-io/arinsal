//! OS environment BIFs.
//!
//! Port of erts/emulator/beam/erl_bif_os.c (os_env_0, os_getenv_1, os_putenv_2,
//! os_unsetenv_1, os_getpid_0, os_set_signal_2), OTP-29.1.1. The environment storage is
//! `erts_osenv_t` in `crate::erl_osenv`, protected by its process-wide rwlock.

use crate::VmError;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::{Term, TermBuilder, TermKind, atoms};

fn native_bytes(term: Term, key: bool) -> Result<Vec<u8>, VmError> {
    if term.as_atom().is_some() {
        return Err(super::bif::badarg());
    }
    let mut out = Vec::new();
    if term.classify() == TermKind::Bitstring {
        let bits =
            arinsal_term::erl_bits::bitstring_bit_len(term).ok_or_else(super::bif::badarg)?;
        if !bits.is_multiple_of(8) {
            return Err(super::bif::badarg());
        }
        out.resize(bits / 8, 0);
        arinsal_term::erl_bits::copy_binary_range(term, 0, &mut out)
            .map_err(|_| super::bif::badarg())?;
    } else {
        let mut cursor = term;
        while cursor != Term::NIL {
            if cursor.classify() != TermKind::List {
                return Err(super::bif::badarg());
            }
            // SAFETY: BIF arguments remain rooted in the active process heap during conversion.
            let (head, tail) = unsafe { cursor.cons_ref() }.ok_or_else(super::bif::badarg)?;
            let code = head
                .as_small()
                .and_then(|n| u32::try_from(n).ok())
                .and_then(char::from_u32)
                .ok_or_else(super::bif::badarg)?;
            let mut encoded = [0; 4];
            out.extend_from_slice(code.encode_utf8(&mut encoded).as_bytes());
            cursor = tail;
        }
    }
    if out.contains(&0) || (key && out.contains(&b'=')) {
        return Err(super::bif::badarg());
    }
    std::str::from_utf8(&out).map_err(|_| super::bif::badarg())?;
    Ok(out)
}

fn filename_term(process: &mut crate::Process, bytes: &[u8]) -> Result<Term, VmError> {
    let text = std::str::from_utf8(bytes).map_err(|_| super::bif::badarg())?;
    let mut tail = Term::NIL;
    for ch in text.chars().rev() {
        let code = Term::small(i64::from(ch as u32)).ok_or_else(super::bif::badarg)?;
        let mut heap = crate::ProcessHeapHandle(&mut process.heap);
        tail = TermBuilder::new(&mut heap)
            .cons(code, tail)
            .map_err(|_| super::bif::badarg())?;
    }
    Ok(tail)
}

/// `os:env/0`.
// Port of erts/emulator/beam/erl_bif_os.c:81-91 (os_getenv_foreach, os_env_0), OTP-29.1.1.
pub(crate) extern "C" fn env_0(c_p: *mut ProcessHeader, _reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let env = crate::erl_osenv::read();
    let mut result = Term::NIL;
    for (key, value) in env.iter() {
        let key = match filename_term(process, key) {
            Ok(term) => term,
            Err(error) => return super::bif::bif_ret(c_p, i, Err(error)),
        };
        let value = match filename_term(process, value) {
            Ok(term) => term,
            Err(error) => return super::bif::bif_ret(c_p, i, Err(error)),
        };
        let mut heap = crate::ProcessHeapHandle(&mut process.heap);
        let pair = match TermBuilder::new(&mut heap).tuple(&[key, value]) {
            Ok(term) => term,
            Err(_) => return super::bif::bif_badarg(c_p),
        };
        result = match TermBuilder::new(&mut heap).cons(pair, result) {
            Ok(term) => term,
            Err(_) => return super::bif::bif_badarg(c_p),
        };
    }
    crate::native_hooks::raw(result)
}

/// `os:getpid/0`: the OS process id as a character list of decimal digits.
// Port of erts/emulator/beam/erl_bif_os.c:60-69 (os_getpid_0), OTP-29.1.1.
pub(crate) extern "C" fn getpid_0(c_p: *mut ProcessHeader, _reg: *mut u64, _i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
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
pub(crate) extern "C" fn getenv_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let env = crate::erl_osenv::read();
    let key = match native_bytes(crate::bif_table::bif_args::<1>(reg)[0], true) {
        Ok(key) => key,
        Err(error) => return super::bif::bif_ret(c_p, i, Err(error)),
    };
    match env.get(&key) {
        Some(value) => match filename_term(process, value) {
            Ok(value) => crate::native_hooks::raw(value),
            Err(error) => super::bif::bif_ret(c_p, i, Err(error)),
        },
        None => crate::native_hooks::raw(Term::atom(atoms::FALSE)),
    }
}

/// `os:putenv/2`.
// Port of erts/emulator/beam/erl_bif_os.c:113-127 (os_putenv_2), OTP-29.1.1.
pub(crate) extern "C" fn putenv_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let mut env = crate::erl_osenv::write();
    let key = match native_bytes(crate::bif_table::bif_args::<1>(reg)[0], true) {
        Ok(key) => key,
        Err(error) => return super::bif::bif_ret(c_p, i, Err(error)),
    };
    let value = match native_bytes(crate::bif_table::bif_args::<2>(reg)[1], false) {
        Ok(value) => value,
        Err(error) => return super::bif::bif_ret(c_p, i, Err(error)),
    };
    env.put(&key, &value);
    crate::native_hooks::raw(Term::atom(atoms::TRUE))
}

/// `os:unsetenv/1`.
// Port of erts/emulator/beam/erl_bif_os.c:129-143 (os_unsetenv_1), OTP-29.1.1.
pub(crate) extern "C" fn unsetenv_1(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let mut env = crate::erl_osenv::write();
    let key = match native_bytes(crate::bif_table::bif_args::<1>(reg)[0], true) {
        Ok(key) => key,
        Err(error) => return super::bif::bif_ret(c_p, i, Err(error)),
    };
    env.unset(&key);
    crate::native_hooks::raw(Term::atom(atoms::TRUE))
}

/// `os:set_signal/2`.
// Port of erts/emulator/beam/erl_bif_os.c:145-164 (os_set_signal_2), OTP-29.1.1.
pub(crate) extern "C" fn set_signal_2(c_p: *mut ProcessHeader, reg: *mut u64, i: u64) -> u64 {
    let Some(process) = crate::native_hooks::process_from_header(c_p) else {
        return 0;
    };
    process.heap.note_bif_entry();
    let [signal, action] = crate::bif_table::bif_args::<2>(reg);
    if action != Term::atom(atoms::IGNORE)
        && action != Term::atom(atoms::DEFAULT)
        && action != Term::atom(atoms::HANDLE)
    {
        let error = super::bif::badarg_ext(
            crate::atom_cache::put("os").as_atom().expect("os atom"),
            "set_signal",
            2,
            Term::atom(atoms::BADOPT),
        );
        return super::bif::bif_ret(c_p, i, Err(error));
    }
    match crate::sys_signals::set_signal(process, signal, action) {
        Ok(value) => crate::native_hooks::raw(value),
        Err(error) => super::bif::bif_ret(c_p, i, Err(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Process;

    #[test]
    fn getpid_0_returns_decimal_charlist() {
        let mut process = Process::new();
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
