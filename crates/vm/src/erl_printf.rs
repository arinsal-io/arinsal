//! Formatted printing of erl_printf.c.
//!
//! Port of erts/lib_src/common/erl_printf.c (erts_fdprintf) and
//! erts/emulator/beam/utils.c (erts_print, erts_putc), OTP-29.1.1.
//! `%T` is erl_printf_term.c's `erts_printf_term`, ported in
//! `arinsal_arith::printf_term`.

use arinsal_term::Term;
use std::fmt;
use std::io::Write;
use std::os::fd::RawFd;

mod raw;

/// The byte callback and descriptor destinations of `erts_print`.
pub(crate) enum ErtsPrintTo<'a> {
    Writer(&'a mut dyn Write),
    Fd(RawFd),
}

impl ErtsPrintTo<'_> {
    /// `fmtfn_t`: return the number of input bytes or a negative errno.
    pub(crate) fn write(&mut self, bytes: &[u8]) -> libc::c_int {
        match self {
            Self::Writer(to) => erts_printf_buf(*to, bytes),
            Self::Fd(fd) => raw::erts_write_fd(*fd, bytes),
        }
    }
}

/// `get_error_result` in erl_printf.c.
pub(super) fn get_error_result(error: std::io::Error) -> libc::c_int {
    -error.raw_os_error().filter(|&n| n > 0).unwrap_or(libc::EIO)
}

/// `erts_printf_buf` in erl_printf_format.c, including non-UTF-8 bytes.
pub(crate) fn erts_printf_buf(to: &mut (impl Write + ?Sized), bytes: &[u8]) -> libc::c_int {
    match to.write(bytes) {
        Ok(written) => written as libc::c_int,
        Err(error) => get_error_result(error),
    }
}

/// `erts_putc` in utils.c.
// Port of erts/emulator/beam/utils.c (erts_putc), OTP-29.1.1.
pub(crate) fn erts_putc(to: &mut impl Write, byte: u8) -> libc::c_int {
    erts_printf_buf(to, &[byte])
}

/// `erts_printf_format` in erl_printf_format.c. The formatter stops at the first
/// failing callback and returns its error in place of the character count.
fn erts_printf_format(to: ErtsPrintTo<'_>, args: fmt::Arguments<'_>) -> libc::c_int {
    struct Format<'a> {
        to: ErtsPrintTo<'a>,
        count: libc::c_int,
    }

    impl fmt::Write for Format<'_> {
        fn write_str(&mut self, text: &str) -> fmt::Result {
            let n = self.to.write(text.as_bytes());
            if n < 0 {
                self.count = n;
                return Err(fmt::Error);
            }
            self.count += n;
            Ok(())
        }
    }

    let mut format = Format { to, count: 0 };
    match fmt::write(&mut format, args) {
        Ok(()) => format.count,
        Err(_) if format.count < 0 => format.count,
        Err(_) => -libc::EINVAL,
    }
}

/// `erts_fdprintf` in erl_printf.c.
// Port of erts/lib_src/common/erl_printf.c (erts_fdprintf), OTP-29.1.1.
pub(crate) fn erts_fdprintf(fd: RawFd, args: fmt::Arguments<'_>) -> libc::c_int {
    erts_printf_format(ErtsPrintTo::Fd(fd), args)
}

/// `erts_print` in utils.c, with a Rust format argument list.
// Port of erts/emulator/beam/utils.c (erts_print), OTP-29.1.1.
pub(crate) fn erts_print(to: ErtsPrintTo<'_>, args: fmt::Arguments<'_>) -> libc::c_int {
    match to {
        ErtsPrintTo::Fd(fd) => erts_fdprintf(fd, args),
        ErtsPrintTo::Writer(_) => erts_printf_format(to, args),
    }
}

mod macros {
    macro_rules! erts_print {
        ($to:expr, $($args:tt)*) => {
            $crate::erl_printf::erts_print(
                $crate::erl_printf::ErtsPrintTo::Writer($to),
                format_args!($($args)*),
            )
        };
    }
    pub(crate) use erts_print;

    macro_rules! erts_println {
        ($to:expr, $($args:tt)*) => {
            $crate::erl_printf::erts_print!(
                $to, "{}\n", format_args!($($args)*)
            )
        };
    }
    pub(crate) use erts_println;
}
pub(crate) use macros::{erts_print, erts_println};

/// `erts_dsprintf(dsbufp, "%.*T", precision, term)`: the term printed into a buffer. A print to
/// a destination is [`erts_print_term`].
// Port of erts/emulator/beam/erl_printf_term.c (erts_printf_term) through erl_printf.c
// (erts_dsprintf), OTP-29.1.1.
pub(crate) fn printf_t(term: Term, precision: i32) -> Vec<u8> {
    let mut out = Vec::new();
    arinsal_arith::printf_term::erts_printf_t(&mut out, term, precision);
    out
}

/// `erts_print(to, to_arg, "%.*T", precision, term)`: `erts_printf_term` passes each piece of
/// the term to the callback as it makes it, so nothing is allocated.
// Port of erts/lib_src/common/erl_printf_format.c (erts_printf_format, `%T` through
// erts_printf_eterm_func), OTP-29.1.1.
pub(crate) fn erts_print_term(to: &mut (impl Write + ?Sized), term: Term, precision: i32) {
    // The callers in erts ignore the count or error of a term too.
    drop(arinsal_arith::printf_term::erts_cbprintf_t(
        to, term, precision,
    ));
}

/// `erts_printf("%.*T\n", INT_MAX, term)`: `write_f_add_cr` ends the line with CR LF.
// Port of erts/lib_src/common/erl_printf.c (erts_printf, write_f_add_cr), OTP-29.1.1.
pub(crate) fn erts_printf_term_line(term: Term) -> libc::c_int {
    let mut rendered = printf_t(term, i32::MAX);
    rendered.push(b'\n');
    erts_print_stdout(&rendered)
}

/// `erts_print(ERTS_PRINT_STDOUT, NULL, ...)`: stdout through `write_f_add_cr`, which turns
/// each `\n` into CR LF.
// Port of erts/lib_src/common/erl_printf.c (write_f_add_cr), OTP-29.1.1.
pub(crate) fn erts_print_stdout(text: &[u8]) -> libc::c_int {
    write_f_add_cr(&mut std::io::stdout().lock(), text)
}

pub(super) fn write_f_add_cr(to: &mut impl Write, text: &[u8]) -> libc::c_int {
    for &byte in text {
        if byte == b'\n' {
            let result = printf_putc(to, b'\r');
            if result < 0 {
                return result;
            }
        }
        let result = printf_putc(to, byte);
        if result < 0 {
            return result;
        }
    }
    text.len() as libc::c_int
}

// Port of erts/lib_src/common/erl_printf.c (printf_putc for stdout and stderr), OTP-29.1.1.
fn printf_putc(to: &mut impl Write, byte: u8) -> libc::c_int {
    loop {
        let result = erts_putc(to, byte);
        if result != -libc::EAGAIN && result != -libc::EINTR {
            return result;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use similar_asserts::assert_eq;
    use std::io::{self, Read};
    use std::os::fd::AsRawFd;

    #[test]
    fn erts_print_info_buffer_and_fd_counts() {
        let mut buf = Vec::new();
        let (reader, writer) = rustix::pipe::pipe().unwrap();
        let fd = writer.as_raw_fd();
        let value = 42;
        assert_eq!(erts_print!(&mut buf, "value: {value:#x}\n"), 12);
        assert_eq!(erts_fdprintf(fd, format_args!("value: {value:#x}\n")), 12);
        assert_eq!(ErtsPrintTo::Fd(fd).write(b"\xff"), 1);
        assert_eq!(erts_printf_buf(&mut buf, b"\xff"), 1);
        drop(writer);

        let mut from_fd = Vec::new();
        std::fs::File::from(reader)
            .read_to_end(&mut from_fd)
            .unwrap();
        assert_eq!(buf, b"value: 0x2a\n\xff");
        assert_eq!(from_fd, buf);
        assert_eq!(erts_fdprintf(-1, format_args!("value")), -libc::EBADF);
    }

    #[test]
    fn erts_print_info_returns_callback_error() {
        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(libc::ENOSPC))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut buf = Vec::new();
        assert_eq!(write_f_add_cr(&mut buf, b"\xff\n"), 2);
        assert_eq!(buf, b"\xff\r\n");
        assert_eq!(erts_print!(&mut Full, "a{}b", 42), -libc::ENOSPC);
        assert_eq!(write_f_add_cr(&mut Full, b"\n"), -libc::ENOSPC);
    }
}
