//! The one term printer: the `%T` conversion of `erts_printf`.
//!
//! It lives with big.c because `print_term` prints bignums with `erts_big_to_string`.
//!
//! Port of erts/emulator/beam/erl_printf_term.c (`erts_printf_term`, `print_term`,
//! `print_atom_name`, `is_printable_string`), OTP-29.1.1, and of the `FMTC_T` case of
//! erts/lib_src/common/erl_printf_format.c that maps the printf precision to the print
//! budget. Output is raw bytes (Latin-1 list elements are written as single bytes), written to
//! an `io::Write` where erts calls its `fmtfn_t`, as they are made: the crash dump prints while
//! it holds the schedulers suspended, one of which may own the lock of malloc, so nothing here
//! may collect its text in a `String`. The first error of the writer ends the print, as a
//! negative result of `fn` does in erts. Truncation to a buffer (`erts_vsnprintf`) is the
//! caller's.

use crate::big::{big_integer_estimate, erts_big_to_string};
use arinsal_term::raw::{self, BinRef, Cons, Tuple};
use arinsal_term::{
    Atom, FunRef, Identity, Term, TermKind, global_atoms, hashmap_node_children, this_node,
};
use std::io::{self, Write};

/// `DECLARE_WSTACK(s)`. Allocates with the first entry, so not for an atom, a number or an
/// identifier, which is all that a crash dump prints while the schedulers are suspended.
type Stack<'h> = Vec<Prt<'h>>;

/// `MAX_ATOM_SZ_LIMIT` of erts/emulator/beam/global.h: the temporary budget used to print
/// the module and function of an export fun in one piece.
const MAX_ATOM_SZ_LIMIT: i64 = 255 * 4;

/// `erts_cbprintf(fn, arg, "%.*T", precision, term)`: the `FMTC_T` mapping of the precision to
/// the print budget (`-1`, no precision, is 100000; `INT_MAX` is unlimited).
// Port of erts/lib_src/common/erl_printf_format.c (erts_printf_format, FMTC_T), OTP-29.1.1.
pub fn erts_cbprintf_t(
    out: &mut (impl Write + ?Sized),
    term: Term,
    precision: i32,
) -> io::Result<()> {
    let budget = if precision < 0 {
        100_000
    } else if precision == i32::MAX {
        i64::MAX
    } else {
        i64::from(precision)
    };
    erts_printf_term(out, term, budget)
}

/// `erts_dsprintf(dsbufp, "%.*T", precision, term)`: the term appended to a buffer.
// Port of erts/lib_src/common/erl_printf.c (erts_dsprintf), OTP-29.1.1.
pub fn erts_printf_t(out: &mut Vec<u8>, term: Term, precision: i32) {
    erts_cbprintf_t(out, term, precision).expect("a Vec takes every write");
}

/// Print `term` with a budget of `precision` units; an exhausted budget ends the output with
/// `"... "`.
// Port of erts/emulator/beam/erl_printf_term.c (erts_printf_term), OTP-29.1.1.
pub fn erts_printf_term(
    out: &mut (impl Write + ?Sized),
    term: Term,
    precision: i64,
) -> io::Result<()> {
    let mut dcount = precision;
    print_term(out, term, &mut dcount)?;
    if dcount <= 0 {
        out.write_all(b"... ")?;
    }
    Ok(())
}

/// `IS_LOWER` with `LATIN1` defined.
fn is_lower(c: u32) -> bool {
    (u32::from(b'a')..=u32::from(b'z')).contains(&c) || ((128 + 95)..=255).contains(&c) && c != 247
}

/// `IS_UPPER` with `LATIN1` defined.
fn is_upper(c: u32) -> bool {
    (u32::from(b'A')..=u32::from(b'Z')).contains(&c)
        || ((128 + 64)..=(128 + 94)).contains(&c) && c != 247 - 32
}

/// `IS_ALNUM`.
fn is_alnum(c: u32) -> bool {
    (u32::from(b'0')..=u32::from(b'9')).contains(&c) || is_lower(c) || is_upper(c)
}

/// Whether `list` is a non-empty flat list of printable Latin-1 characters.
// Port of erts/emulator/beam/erl_printf_term.c (is_printable_string), OTP-29.1.1.
fn is_printable_string(list: Term) -> bool {
    let mut rest = list;
    let mut len = 0usize;
    while let Ok(cons) = Cons::try_from(rest) {
        let Some(c) = cons.head().as_small().and_then(|v| u8::try_from(v).ok()) else {
            return false;
        };
        let cntrl = c < b' ' || c == 127 || (128..128 + 32).contains(&c);
        let space = matches!(c, b' ' | b'\n' | b'\t' | b'\r');
        if cntrl && !space {
            return false;
        }
        len += 1;
        rest = cons.tail();
    }
    rest == Term::NIL && len > 0
}

/// The octet `index` of a bit string that starts `bitoffs` bits into `bytes`.
fn octet_at(bytes: &[u8], bitoffs: usize, index: usize) -> u8 {
    if bitoffs == 0 {
        bytes[index]
    } else {
        (bytes[index] << bitoffs) | (bytes[index + 1] >> (8 - bitoffs))
    }
}

/// `is_printable_ascii` over `bytesize` octets.
// Port of erts/emulator/beam/erl_printf_term.c (is_printable_ascii), OTP-29.1.1.
fn is_printable_ascii(bytes: &[u8], bytesize: usize, bitoffs: usize) -> bool {
    (0..bytesize).all(|i| {
        let octet = octet_at(bytes, bitoffs, i);
        (b' '..127).contains(&octet)
    })
}

/// Print an atom, quoting it if necessary. The budget is charged the atom's byte length.
// Port of erts/emulator/beam/erl_printf_term.c (print_atom_name), OTP-29.1.1.
fn print_atom_name(
    out: &mut (impl Write + ?Sized),
    atom: Atom,
    dcount: &mut i64,
) -> io::Result<()> {
    // `(index > 0) || (index <= atom_table_size())` holds for every index, so erts always
    // takes `atom_tab(index)`.
    let text = global_atoms().text(atom);
    *dcount -= text.len() as i64;
    let mut chars = text.chars().map(u32::from);
    let Some(first) = chars.next() else {
        return out.write_all(b"''");
    };
    // Quoting is needed unless the first character is a Latin-1 lowercase letter and the rest
    // are Latin-1 alphanumerics or '_'.
    let need_quote = !is_lower(first) || chars.any(|c| !is_alnum(c) && c != u32::from(b'_'));
    if need_quote {
        out.write_all(b"'")?;
    }
    for c in text.chars() {
        match c {
            '\'' => out.write_all(b"\\'")?,
            '\\' => out.write_all(b"\\\\")?,
            '\n' => out.write_all(b"\\n")?,
            '\u{c}' => out.write_all(b"\\f")?,
            '\t' => out.write_all(b"\\t")?,
            '\r' => out.write_all(b"\\r")?,
            '\u{8}' => out.write_all(b"\\b")?,
            '\u{b}' => out.write_all(b"\\v")?,
            c if u32::from(c) < 32 || (128..=159).contains(&u32::from(c)) => {
                write!(out, "\\{:03o}", u32::from(c))?;
            }
            c => {
                let mut buffer = [0; 4];
                out.write_all(c.encode_utf8(&mut buffer).as_bytes())?;
            }
        }
    }
    if need_quote {
        out.write_all(b"'")?;
    }
    Ok(())
}

/// `%e` with precision 6, the way C prints a double.
fn print_double(out: &mut (impl Write + ?Sized), value: f64) -> io::Result<()> {
    // The longest is "-1.234567e-308".
    let mut buf = [0_u8; 32];
    let mut rest = &mut buf[..];
    write!(rest, "{value:.6e}")?;
    let unused = rest.len();
    let text = &buf[..buf.len() - unused];
    // Rust writes the exponent as "e5" or "e-5", C as "e+05" or "e-05".
    let at = text.iter().position(|&c| c == b'e').unwrap_or(text.len());
    let (mantissa, exponent) = text.split_at(at);
    let digits = exponent.strip_prefix(b"e").unwrap_or(exponent);
    let (sign, digits) = match digits.strip_prefix(b"-") {
        Some(digits) => (b"e-", digits),
        None => (b"e+", digits),
    };
    out.write_all(mantissa)?;
    out.write_all(sign)?;
    if digits.len() < 2 {
        out.write_all(b"0")?;
    }
    out.write_all(digits)
}

/// `dist_entry_channel_no`: 0 for this node (and its earlier incarnations), the atom index of
/// the node name for any other node.
// Port of erts/emulator/beam/erl_node_container_utils.h (dist_entry_channel_no), OTP-29.1.1.
fn channel_no(node: Atom) -> u64 {
    if node == this_node().0 {
        0
    } else {
        u64::from(node.0)
    }
}

/// The work stack items of `print_term` (`PRT_*`).
#[derive(Clone, Copy)]
enum Prt<'h> {
    /// `PRT_BAR`, `PRT_COMMA`, ...: a fixed text.
    Text(&'static [u8]),
    Term(Term),
    OneCons(Term),
    /// `PRT_LAST_ARRAY_ELEMENT + n`: the tuple elements from `next` on.
    Array(Tuple<'h>, usize),
}

impl Prt<'_> {
    const BAR: Self = Self::Text(b"|");
    const COMMA: Self = Self::Text(b",");
    const CLOSE_LIST: Self = Self::Text(b"]");
    const CLOSE_TUPLE: Self = Self::Text(b"}");
    const ASSOC: Self = Self::Text(b"=>");
    const EQUALS: Self = Self::Text(b"=");
}

/// `L_print_one_cons`: the head of the cell is the next object; the tail is queued.
fn print_one_cons(stack: &mut Stack<'_>, cell: Term) -> Term {
    let Ok(cons) = Cons::try_from(cell) else {
        return Term::NON_VALUE;
    };
    let (head, tail) = cons.pair();
    if tail != Term::NIL {
        if Cons::try_from(tail).is_ok() {
            stack.push(Prt::OneCons(tail));
            stack.push(Prt::COMMA);
        } else {
            stack.push(Prt::Term(tail));
            stack.push(Prt::BAR);
        }
    }
    head
}

/// Queue `key => value` so that it pops in this order, and a comma behind it unless it is the
/// last one of its map or node.
fn push_assoc(stack: &mut Stack<'_>, (key, value): (Term, Term), last: bool) {
    if !last {
        stack.push(Prt::COMMA);
    }
    stack.push(Prt::Term(value));
    stack.push(Prt::ASSOC);
    stack.push(Prt::Term(key));
}

/// The body of a HAMT node: the entries of `head[1..n]` in storage order.
fn push_hamt_node(stack: &mut Stack<'_>, node: Term) {
    let children = hashmap_node_children(node).unwrap_or_default();
    for (index, &child) in children.iter().enumerate().rev() {
        if index + 1 != children.len() {
            stack.push(Prt::COMMA);
        }
        if let Ok(cell) = Cons::try_from(child) {
            push_assoc(stack, cell.pair(), true);
        } else if let Ok(collision) = Tuple::try_from(child) {
            // Collision node: a tuple of key/value cells.
            for i in (0..collision.arity()).rev() {
                if let Some(cell) = collision.get(i).and_then(|c| Cons::try_from(c).ok()) {
                    push_assoc(stack, cell.pair(), i + 1 == collision.arity());
                }
            }
        } else {
            stack.push(Prt::Term(child));
        }
    }
}

/// `print_term`, small and big integers and floats.
fn print_number(out: &mut (impl Write + ?Sized), obj: Term) -> io::Result<()> {
    if let Some(small) = obj.as_small() {
        write!(out, "{small}")?;
    } else if obj.is_big() {
        // BIG_DEF: a 64-byte stack buffer unless the estimate needs more.
        let sz = big_integer_estimate(obj, 10) + 1;
        let mut def_buf = [0_u8; 64];
        let mut tmp;
        let buf = if sz <= 64 {
            &mut def_buf[..sz]
        } else {
            tmp = vec![0_u8; sz];
            &mut tmp[..]
        };
        out.write_all(erts_big_to_string(obj, 10, buf))?;
    } else if let Some(float) = raw::float_value(obj) {
        print_double(out, float)?;
    }
    Ok(())
}

/// `print_term`, references.
fn print_ref(out: &mut (impl Write + ?Sized), obj: Term) -> io::Result<()> {
    let (internal, external);
    let (channel, numbers) = if obj.is_internal_ref() {
        // REF_DEF: the numbers of a magic reference must stay resolvable.
        if !arinsal_thr_progress::erl_init::erts_is_crash_dumping() {
            obj.save_magic_ref();
        }
        // A pid reference (an alias) prints its pid too: `list_to_ref/1` reads it.
        let (numbers, count) = obj.internal_ref_numbers_n();
        internal = numbers;
        (0, &internal[..count])
    } else if let Some(Identity::Ref { node, ids, .. }) = obj.identity() {
        external = ids;
        (channel_no(node), &external[..])
    } else {
        out.write_all(b"<unknown:>")?;
        return Ok(());
    };
    write!(out, "#Ref<{channel}")?;
    for number in numbers.iter().rev() {
        write!(out, ".{number}")?;
    }
    out.write_all(b">")
}

/// `print_term`, process identifiers.
fn print_pid(out: &mut (impl Write + ?Sized), obj: Term) -> io::Result<()> {
    let (channel, number, serial) = if let Some((number, serial)) = obj.as_pid() {
        (0, number, serial)
    } else if let Some(Identity::Pid {
        node,
        index,
        serial,
        ..
    }) = obj.identity()
    {
        (channel_no(node), index, serial)
    } else {
        out.write_all(b"<unknown:>")?;
        return Ok(());
    };
    write!(out, "<{channel}.{number}.{serial}>")
}

/// `print_term`, port identifiers.
fn print_port(out: &mut (impl Write + ?Sized), obj: Term) -> io::Result<()> {
    let (channel, number) = if let Some(number) = obj.as_port() {
        (0, number)
    } else if let Some(Identity::Port { node, id, .. }) = obj.identity() {
        (channel_no(node), id)
    } else {
        out.write_all(b"<unknown:>")?;
        return Ok(());
    };
    write!(out, "#Port<{channel}.{number}>")
}

/// `print_term`, a list of printable characters. `true` when the budget is exhausted.
fn print_string(out: &mut (impl Write + ?Sized), obj: Term, dcount: &mut i64) -> io::Result<bool> {
    out.write_all(b"\"")?;
    let mut rest = obj;
    while let Ok(cons) = Cons::try_from(rest) {
        let used = *dcount;
        *dcount -= 1;
        if used <= 0 {
            return Ok(true);
        }
        let c = cons.head().as_small().map_or(0, |v| v as u8);
        if c == b'\n' {
            out.write_all(b"\\n")?;
        } else {
            if c == b'"' {
                out.write_all(b"\\")?;
            }
            out.write_all(&[c])?;
        }
        rest = cons.tail();
    }
    out.write_all(b"\"")?;
    Ok(false)
}

/// `print_term`, a native record. `true` when the budget is exhausted.
fn print_record(
    out: &mut (impl Write + ?Sized),
    stack: &mut Stack<'_>,
    obj: Term,
    dcount: &mut i64,
) -> io::Result<bool> {
    if let Some(record) = raw::record_view(&obj) {
        out.write_all(b"#")?;
        print_atom_name(out, record.module(), dcount)?;
        if *dcount <= 0 {
            return Ok(true);
        }
        out.write_all(b":")?;
        print_atom_name(out, record.name(), dcount)?;
        if *dcount <= 0 {
            return Ok(true);
        }
        out.write_all(b"{")?;
        stack.push(Prt::CLOSE_TUPLE);
        for index in (0..record.len()).rev() {
            if index + 1 != record.len() {
                stack.push(Prt::COMMA);
            }
            if let Some(value) = record.value(index) {
                stack.push(Prt::Term(value));
            }
            stack.push(Prt::EQUALS);
            if let Some(key) = record.key(index) {
                stack.push(Prt::Term(Term::atom(key)));
            }
        }
    }
    Ok(false)
}

/// `print_term`, flatmaps and hashmaps.
fn print_map(out: &mut (impl Write + ?Sized), stack: &mut Stack<'_>, obj: Term) -> io::Result<()> {
    if let Ok(map) = raw::MapRef::try_from(obj) {
        out.write_all(b"#{")?;
        stack.push(Prt::CLOSE_TUPLE);
        for i in (0..map.len()).rev() {
            if let Some(pair) = map.pair(i) {
                push_assoc(stack, pair, i + 1 == map.len());
            }
        }
    } else {
        // A HAMT head prints its braces; an inner node is only its entries.
        let node_type = raw::boxed_header(obj).map_or(0, |h| (h >> 6) & 3);
        if node_type >= 2 {
            out.write_all(b"#{")?;
            stack.push(Prt::CLOSE_TUPLE);
        }
        push_hamt_node(stack, obj);
    }
    Ok(())
}

/// Print `obj`, using the budget `dcount`; the walk stops when it is used up.
// Port of erts/emulator/beam/erl_printf_term.c (print_term), OTP-29.1.1.
fn print_term(out: &mut (impl Write + ?Sized), obj: Term, dcount: &mut i64) -> io::Result<()> {
    let mut stack = Stack::new();
    // `L_jump_start` is entered with `Some`; `L_outer_loop` pops the stack.
    let mut next = Some(obj);
    loop {
        let obj = match next.take() {
            Some(obj) => obj,
            None => match stack.pop() {
                None => return Ok(()),
                Some(Prt::Text(text)) => {
                    out.write_all(text)?;
                    continue;
                }
                Some(Prt::Term(term)) => term,
                Some(Prt::OneCons(cell)) => print_one_cons(&mut stack, cell),
                Some(Prt::Array(tuple, index)) => {
                    if index + 1 < tuple.arity() {
                        stack.push(Prt::Array(tuple, index + 1));
                        stack.push(Prt::COMMA);
                    }
                    tuple.get(index).unwrap_or(Term::NON_VALUE)
                }
            },
        };

        let used = *dcount;
        *dcount -= 1;
        if used <= 0 {
            return Ok(());
        }
        if obj.is_non_value() {
            out.write_all(b"<TNV>")?;
            return Ok(());
        }
        if obj == Term::catch(0) {
            // Missing default value in a native record definition.
            out.write_all(b"<novalue>")?;
            continue;
        }
        match obj.classify() {
            TermKind::Nil => out.write_all(b"[]")?,
            TermKind::Atom => {
                if let Some(atom) = obj.as_atom() {
                    print_atom_name(out, atom, dcount)?;
                    if *dcount <= 0 {
                        return Ok(());
                    }
                }
            }
            TermKind::Number => print_number(out, obj)?,
            TermKind::Ref => print_ref(out, obj)?,
            TermKind::Pid => print_pid(out, obj)?,
            TermKind::Port => print_port(out, obj)?,
            TermKind::List => {
                if is_printable_string(obj) {
                    if print_string(out, obj, dcount)? {
                        return Ok(());
                    }
                } else {
                    out.write_all(b"[")?;
                    stack.push(Prt::CLOSE_LIST);
                    next = Some(print_one_cons(&mut stack, obj));
                }
            }
            TermKind::Record => {
                if print_record(out, &mut stack, obj, dcount)? {
                    return Ok(());
                }
            }
            TermKind::Tuple => {
                if let Ok(tuple) = Tuple::try_from(obj) {
                    out.write_all(b"{")?;
                    stack.push(Prt::CLOSE_TUPLE);
                    if tuple.arity() > 0 {
                        stack.push(Prt::Array(tuple, 0));
                    }
                }
            }
            TermKind::Bitstring => {
                if print_bitstring(out, obj, dcount)? {
                    return Ok(());
                }
            }
            TermKind::Fun => {
                if print_fun(out, obj, dcount)? {
                    return Ok(());
                }
            }
            TermKind::Map => print_map(out, &mut stack, obj)?,
            TermKind::BinRef => out.write_all(b"#BinRef")?,
            TermKind::Catch | TermKind::Invalid => {
                // PRINT_POINTER (erts_printf_pointer): `0x` and all digits of a word.
                write!(out, "<unknown:{:#018x}>", obj.word())?;
            }
        }
    }
}

/// The `BITSTRING_DEF` case. Returns whether the walk must stop (budget exhausted).
fn print_bitstring(
    out: &mut (impl Write + ?Sized),
    obj: Term,
    dcount: &mut i64,
) -> io::Result<bool> {
    let Ok(bits) = BinRef::try_from(obj) else {
        return Ok(false);
    };
    let window = bits.window();
    let bitoffs = bits.start_bit() % 8;
    let bytes = &window[(bits.start_bit() / 8).min(window.len())..];
    let size = bits.bit_len();
    let mut bytesize = size / 8;
    let bitsize = size % 8;
    let mut at = 0usize;
    let spend = |dcount: &mut i64| {
        let used = *dcount;
        *dcount -= 1;
        used <= 0
    };

    if bitsize != 0 || bytesize == 0 || !is_printable_ascii(bytes, bytesize, bitoffs) {
        let mut is_first = true;
        out.write_all(b"<<")?;
        while bytesize > 0 {
            if is_first {
                is_first = false;
            } else {
                out.write_all(b",")?;
            }
            write!(out, "{}", octet_at(bytes, bitoffs, at))?;
            at += 1;
            bytesize -= 1;
            if spend(dcount) {
                return Ok(true);
            }
        }
        if bitsize != 0 {
            let total = bitoffs + bitsize;
            let mut octet = u32::from(bytes[at]);
            if total < 8 {
                octet >>= 8 - total;
            } else if total > 8 {
                let in_last = total - 8;
                octet <<= in_last;
                octet |= u32::from(bytes[at + 1]) >> (8 - in_last);
            }
            let octet = (octet as u8) & (((1u32 << bitsize) - 1) as u8);
            if !is_first {
                out.write_all(b",")?;
            }
            write!(out, "{octet}:{bitsize}")?;
        }
        out.write_all(b">>")?;
    } else {
        out.write_all(b"<<\"")?;
        while bytesize > 0 {
            let octet = octet_at(bytes, bitoffs, at);
            if octet == b'"' {
                out.write_all(b"\\")?;
            }
            out.write_all(&[octet])?;
            at += 1;
            bytesize -= 1;
            if spend(dcount) {
                return Ok(true);
            }
        }
        out.write_all(b"\">>")?;
    }
    Ok(false)
}

/// The `FUN_DEF` case. Returns whether the walk must stop.
fn print_fun(out: &mut (impl Write + ?Sized), obj: Term, dcount: &mut i64) -> io::Result<bool> {
    match raw::fun_view(&obj) {
        Some(FunRef::Local { entry, .. }) => {
            let module = global_atoms().text(entry.module);
            out.write_all(b"#Fun<")?;
            out.write_all(module.as_bytes())?;
            write!(
                out,
                ".{}.{}>",
                entry.old_index as i32, entry.old_uniq as i32
            )?;
        }
        Some(FunRef::Export { entry }) => {
            out.write_all(b"fun ")?;
            // A temporary budget keeps the fun from being split between module and
            // function name; the real one is charged afterwards.
            for (index, atom) in [entry.module(), entry.function()].into_iter().enumerate() {
                let mut tdcount = MAX_ATOM_SZ_LIMIT;
                print_atom_name(out, atom, &mut tdcount)?;
                *dcount -= MAX_ATOM_SZ_LIMIT - tdcount;
                if index == 0 {
                    out.write_all(b":")?;
                }
            }
            write!(out, "/{}", entry.arity())?;
        }
        None => {}
    }
    Ok(false)
}
