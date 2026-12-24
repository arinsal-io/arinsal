//! `pid_to_list/1`, `ref_to_list/1`, `port_to_list/1`, `fun_to_list/1` and
//! `list_to_pid/1`, `list_to_port/1`, `list_to_ref/1`.
//!
//! Port of erts/emulator/beam/bif.c (pid_to_list_1, ref_to_list_1, port_to_list_1,
//! fun_to_list_1, list_to_pid_1, list_to_port_1, list_to_ref_1) and erts/emulator/beam/utils.c
//! (intlist_to_buf), OTP-29.1.1.

use super::bif_h::bif_badarg;
use crate::bif_table::bif_args;
use arinsal_beamasm::ProcessHeader;
use arinsal_term::ErtsCodePtr;
use arinsal_term::Term;
use arinsal_term::TermBuilder;
use arinsal_term::TermKind;

/// `erlang:pid_to_list/1`.
// Port of erts/emulator/beam/bif.c (pid_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn pid_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [pid] = bif_args::<1>(reg);
    if pid.classify() != TermKind::Pid {
        return bif_badarg(c_p);
    }
    crate::natives::proc::term2list_dsprintf(p, pid)
}

/// `erlang:ref_to_list/1`.
// Port of erts/emulator/beam/bif.c (ref_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn ref_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [reference] = bif_args::<1>(reg);
    if reference.classify() != TermKind::Ref {
        return bif_badarg(c_p);
    }
    reference.save_magic_ref();
    crate::natives::proc::term2list_dsprintf(p, reference)
}

/// `erlang:port_to_list/1`.
// Port of erts/emulator/beam/bif.c (port_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn port_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [port] = bif_args::<1>(reg);
    if port.classify() != TermKind::Port {
        return bif_badarg(c_p);
    }
    crate::natives::proc::term2list_dsprintf(p, port)
}

/// `erlang:fun_to_list/1`.
// Port of erts/emulator/beam/bif.c (fun_to_list_1), OTP-29.1.1.
pub(crate) extern "C" fn fun_to_list_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [fun] = bif_args::<1>(reg);
    if fun.classify() != TermKind::Fun {
        return bif_badarg(c_p);
    }
    crate::natives::proc::term2list_dsprintf(p, fun)
}

/// `intlist_to_buf(list, buf, len)` followed by `buf[i] = '\0'`: the bytes of a list of bytes
/// of at most `len` elements, with the terminator the callers store. `None` for `-1` (not a
/// list of bytes) and `-2` (more than `len` elements).
// Port of erts/emulator/beam/utils.c (intlist_to_buf), OTP-29.1.1.
fn intlist_to_buf(list: Term, len: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(len + 1);
    arinsal_term::erl_term::for_each_list_term(list, |byte| {
        if buf.len() >= len {
            return Err(());
        }
        let byte = byte
            .as_small()
            .filter(|n| (0..=255).contains(n))
            .ok_or(())?;
        buf.push(byte as u8);
        Ok(())
    })
    .ok()?;
    buf.push(0);
    Some(buf)
}

/// The cursor of the `*cp` / `*cp++` walks of bif.c over a NUL-terminated buffer: a read past
/// the terminator never happens because every walk stops at the first byte that does not match.
struct CStr<'a> {
    buf: &'a [u8],
    at: usize,
}

impl CStr<'_> {
    /// `*cp`.
    fn peek(&self) -> u8 {
        self.buf[self.at]
    }

    /// `*cp++ == expected`.
    fn eat(&mut self, expected: u8) -> bool {
        let found = self.buf[self.at] == expected;
        self.at += 1;
        found
    }

    /// `*cp >= '0' && *cp <= '9'`.
    fn at_digit(&self) -> bool {
        self.peek().is_ascii_digit()
    }

    /// `while (*cp >= '0' && *cp <= '9') { n = 10*n + (*cp - '0'); cp++; }` in a `Uint`, which
    /// wraps; the caller has checked `at_digit`.
    fn uint(&mut self) -> u64 {
        let mut n = 0u64;
        while self.at_digit() {
            n = n
                .wrapping_mul(10)
                .wrapping_add(u64::from(self.peek() - b'0'));
            self.at += 1;
        }
        n
    }
}

/// `erlang:list_to_port/1`.
// Port of erts/emulator/beam/bif.c (list_to_port_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_port_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [list] = bif_args::<1>(reg);
    // `char buf[6 /* #Port< */ + 11 /* Node. */ + 21 /* Num> */ + 1 /* \0 */]`.
    let Some(buf) = intlist_to_buf(list, 6 + 11 + 21) else {
        return bif_badarg(c_p);
    };
    if !buf.starts_with(b"#Port<") {
        return bif_badarg(c_p);
    }
    let mut cp = CStr { buf: &buf, at: 6 };
    if !cp.at_digit() {
        return bif_badarg(c_p);
    }
    // `Uint32 node`: the digits wrap at 32 bits.
    let node = cp.uint() as u32;
    if !cp.eat(b'.') || !cp.at_digit() {
        return bif_badarg(c_p);
    }
    let num = cp.uint();
    if !cp.eat(b'>') || cp.peek() != 0 {
        return bif_badarg(c_p);
    }
    let Some(dep) = crate::node_tables::erts_channel_no_to_dist_entry(u64::from(node)) else {
        return bif_badarg(c_p);
    };
    if dep.is_this() {
        return match Term::port(num) {
            Some(port) => port,
            None => bif_badarg(c_p),
        };
    }
    if dep.cid() == Term::NIL {
        return bif_badarg(c_p);
    }
    let creation = dep.rlock().rest.creation;
    let node = arinsal_term::Node::new(dep.sysname, creation);
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    TermBuilder::new(&mut heap).external_port(node, num)
}

/// `erlang:list_to_ref/1`.
// Port of erts/emulator/beam/bif.c (list_to_ref_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_ref_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    const ERTS_REF_NUMBERS: usize = 3;
    const ERTS_PID_REF_NUMBERS: usize = 5;
    const ERTS_MAX_REF_NUMBERS: usize = 5;
    /// `MAX_REFERENCE`: the first reference number of an internal reference has 18 bits.
    const MAX_REFERENCE: u32 = 1 << 18;
    /// `ERTS_REF1_MAGIC_MARKER_BIT__` and `ERTS_REF1_PID_MARKER_BIT__` of `ref[1]`.
    const REF1_MAGIC_MARKER_BIT: u32 = 1 << 17;
    const REF1_PID_MARKER_BIT: u32 = 1 << 16;

    let p = &mut crate::CP::bif_p(c_p);
    let [list] = bif_args::<1>(reg);
    // `char buf[5 /* #Ref< */ + (1 + ERTS_MAX_REF_NUMBERS)*(10 + 1) /* N.X.Y.Z> */ + 1]`.
    let Some(buf) = intlist_to_buf(list, 5 + (1 + ERTS_MAX_REF_NUMBERS) * 11) else {
        return bif_badarg(c_p);
    };
    if !buf.starts_with(b"#Ref<") {
        return bif_badarg(c_p);
    }
    let mut cp = CStr { buf: &buf, at: 5 };
    let mut ints = [0u64; 1 + ERTS_MAX_REF_NUMBERS];
    let mut parsed = 0;
    let mut last = 0;
    for (i, slot) in ints.iter_mut().enumerate() {
        if !cp.at_digit() {
            return bif_badarg(c_p);
        }
        *slot = cp.uint();
        parsed += 1;
        last = i;
        if *slot > u64::from(u32::MAX) {
            return bif_badarg(c_p);
        }
        if cp.peek() == b'>' {
            break;
        }
        if !cp.eat(b'.') {
            return bif_badarg(c_p);
        }
    }
    if !cp.eat(b'>') || cp.peek() != 0 || parsed < 2 {
        return bif_badarg(c_p);
    }
    // `refn[n++] = ints[i]` for i = last down to 1: the printed order is reversed.
    let mut refn = [0u32; ERTS_MAX_REF_NUMBERS];
    let mut n = 0;
    for i in (1..=last).rev() {
        refn[n] = ints[i] as u32;
        n += 1;
    }
    let Some(dep) = crate::node_tables::erts_channel_no_to_dist_entry(ints[0]) else {
        return bif_badarg(c_p);
    };
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    if dep.is_this() {
        if refn[0] >= MAX_REFERENCE || (n != ERTS_REF_NUMBERS && n != ERTS_PID_REF_NUMBERS) {
            return bif_badarg(c_p);
        }
        let numbers = [refn[0], refn[1], refn[2]];
        if crate::unique::erts_get_ref_numbers_thr_id(numbers)
            > crate::erl_process::erts_no_schedulers()
        {
            return bif_badarg(c_p);
        }
        let ordinary = |heap: &mut arinsal_term::ProcessHeapHandle<'_>| {
            TermBuilder::new(heap).local_ref(numbers)
        };
        if numbers[1] & (REF1_MAGIC_MARKER_BIT | REF1_PID_MARKER_BIT) == 0 {
            return ordinary(&mut heap);
        }
        // `erts_pid_ref_lookup(refn, n)`: only five numbers with the pid marker carry a pid.
        if n == ERTS_PID_REF_NUMBERS && numbers[1] & REF1_PID_MARKER_BIT != 0 {
            let pid = Term::from_immed_word(u64::from(refn[3]) | (u64::from(refn[4]) << 32));
            return match pid.filter(|pid| pid.classify() == TermKind::Pid) {
                Some(pid) => TermBuilder::new(&mut heap).local_pid_ref(numbers, pid),
                None => bif_badarg(c_p),
            };
        }
        // `erts_magic_ref_lookup_bin(refn)`.
        let saved = (numbers[1] & REF1_MAGIC_MARKER_BIT != 0)
            .then(|| arinsal_term::MagicBin::lookup_saved_numbers(numbers))
            .flatten();
        return match saved {
            Some(owner) => TermBuilder::new(&mut heap).magic_ref(owner),
            None => ordinary(&mut heap),
        };
    }
    if dep.cid() == Term::NIL {
        return bif_badarg(c_p);
    }
    let creation = dep.rlock().rest.creation;
    let node = arinsal_term::Node::new(dep.sysname, creation);
    TermBuilder::new(&mut heap).external_ref(node, &refn[..n])
}

/// `list_to_pid/1`.
// Port of erts/emulator/beam/bif.c (list_to_pid_1), OTP-29.1.1.
pub(crate) extern "C" fn list_to_pid_1(
    c_p: *mut ProcessHeader,
    reg: *mut Term,
    _i: ErtsCodePtr,
) -> Term {
    let p = &mut crate::CP::bif_p(c_p);
    let [list] = bif_args::<1>(reg);
    // Max 'Uint64' has 20 decimal digits: `<X.Y.Z>` is at most 64 characters.
    let Some(buf) = intlist_to_buf(list, 64) else {
        return bif_badarg(c_p);
    };
    let mut cp = CStr { buf: &buf, at: 0 };
    if !cp.eat(b'<') || !cp.at_digit() {
        return bif_badarg(c_p);
    }
    let a = cp.uint();
    if !cp.eat(b'.') || !cp.at_digit() {
        return bif_badarg(c_p);
    }
    let b = cp.uint();
    if !cp.eat(b'.') || !cp.at_digit() {
        return bif_badarg(c_p);
    }
    let c = cp.uint();
    if !cp.eat(b'>') || cp.peek() != 0 {
        return bif_badarg(c_p);
    }
    // <a.b.c>: a = node, b = process number, c = serial.
    let Some(dep) = crate::node_tables::erts_channel_no_to_dist_entry(a) else {
        return bif_badarg(c_p);
    };
    if dep.is_this() {
        // `c > ERTS_MAX_INTERNAL_PID_SERIAL || b > ERTS_MAX_INTERNAL_PID_NUMBER`.
        return match (u32::try_from(b), u32::try_from(c)) {
            (Ok(number), Ok(serial)) => match Term::pid(number, serial) {
                Some(pid) => pid,
                None => bif_badarg(c_p),
            },
            _ => bif_badarg(c_p),
        };
    }
    if dep.cid() == Term::NIL {
        return bif_badarg(c_p);
    }
    let creation = dep.rlock().rest.creation;
    let node = arinsal_term::Node::new(dep.sysname, creation);
    let mut heap = arinsal_term::ProcessHeapHandle(p.heap_mut());
    // `etp->data.pid.num = b; etp->data.pid.ser = c`: 32-bit fields.
    TermBuilder::new(&mut heap).external_pid(node, b as u32, c as u32)
}
