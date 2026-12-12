//! `{line, N}` port output splitting.
//! Port of erts/emulator/beam/io.c:176,3138-3300 (`LineBuf`, `allocate_linebuf`,
//! `resize_linebuf`, `read_linebuf`, `flush_linebuf`) and `erl_port.h:86-93`, OTP-29.1.1.

#[allow(unsafe_code)]
mod raw;
pub(crate) use raw::LineBufPtr;

// Port of erts/emulator/beam/io.c:3140-3143 (buffer states), OTP-29.1.1.
const LINEBUF_MAIN: u8 = 0;
const LINEBUF_FULL: u8 = 1;
const LINEBUF_CR_INSIDE: u8 = 2;
const LINEBUF_CR_AFTER: u8 = 3;

// Port of erts/emulator/beam/io.c:166-169 (read_linebuf / flush_linebuf results), OTP-29.1.1.
/// No more data that can be determined as a line.
pub(crate) const LINEBUF_EMPTY: i32 = 0;
/// A whole line was delivered.
pub(crate) const LINEBUF_EOL: i32 = 1;
/// The buffer size was exceeded: a line chunk without its end.
pub(crate) const LINEBUF_NOEOL: i32 = 2;
const LINEBUF_ERROR: i32 = -1;

/// `LINEBUF_INITIAL` (io.c:176).
const LINEBUF_INITIAL: usize = 100;

/// `LineBuf`: the header of an `ERTS_ALC_T_LINEBUF` block. `data[0]` is the state
/// (`LINEBUF_STATE`), the overflow bytes follow it (`LINEBUF_DATA`).
// Port of erts/emulator/beam/erl_port.h:86-93 (LineBuf), OTP-29.1.1.
#[repr(C)]
pub(crate) struct LineBuf {
    bufsiz: usize,
    ovlen: usize,
    ovsiz: usize,
    data: [u8; 1],
}

impl LineBufPtr {
    /// Bytes counted by `port_info(Port, memory)`: `sizeof(LineBuf) + ovsiz`.
    // Port of erts/emulator/beam/erl_bif_info.c:3840-3841 (erts_bld_port_info), OTP-29.1.1.
    pub(crate) fn memory_bytes(&self) -> u64 {
        (std::mem::size_of::<LineBuf>() + self.header().ovsiz) as u64
    }
}

/// `LineBufContext`: one pass of `read_linebuf` or `flush_linebuf` over `prt->linebuf`. A
/// delivered line is `LINEBUF_DATA(lc)` with `LINEBUF_DATALEN(lc)` bytes, read in place from
/// the buffer before the next call.
// Port of erts/emulator/beam/io.c:160-174 (LineBufContext, LINEBUF_STATE, LINEBUF_DATA,
// LINEBUF_DATALEN), OTP-29.1.1.
pub(crate) struct LineBufContext<'a> {
    b: &'a mut LineBufPtr,
    /// `buf` and `left`: the input not yet split.
    buf: &'a [u8],
    retlen: usize,
}

impl<'a> LineBufContext<'a> {
    /// `init_linebuf_context(lc, &prt->linebuf, buf, len)`.
    // Port of erts/emulator/beam/io.c:3171 (init_linebuf_context), OTP-29.1.1.
    pub(crate) fn init_linebuf_context(lb: &'a mut LineBufPtr, buf: &'a [u8]) -> Self {
        Self {
            b: lb,
            buf,
            retlen: 0,
        }
    }

    /// `LINEBUF_DATA(lc)` with `LINEBUF_DATALEN(lc)` bytes: the line the last call delivered.
    pub(crate) fn data(&self) -> &[u8] {
        self.b.data(self.retlen)
    }

    /// `bp->retlen = (*bp->b)->ovlen; (*bp->b)->ovlen = 0`.
    fn deliver(&mut self) {
        self.retlen = self.b.header().ovlen;
        self.b.set_ovlen(0);
    }

    /// Split the input into lines; called until it returns [`LINEBUF_EMPTY`]. Handles both
    /// `<LF>` and `<CR><LF>` newlines.
    // Port of erts/emulator/beam/io.c:3246 (read_linebuf), OTP-29.1.1.
    pub(crate) fn read_linebuf(&mut self) -> i32 {
        loop {
            let Some(&byte) = self.buf.first() else {
                return LINEBUF_EMPTY;
            };
            if byte == b'\n' {
                self.b.set_state(LINEBUF_MAIN);
                self.buf = &self.buf[1..];
                self.deliver();
                return LINEBUF_EOL;
            }
            match self.b.state() {
                LINEBUF_MAIN => {
                    if self.b.header().ovlen == self.b.header().bufsiz {
                        self.b.set_state(LINEBUF_FULL);
                    } else if byte == b'\r' {
                        self.buf = &self.buf[1..];
                        self.b.set_state(LINEBUF_CR_INSIDE);
                    } else {
                        self.b.push(byte);
                        self.buf = &self.buf[1..];
                    }
                }
                LINEBUF_FULL => {
                    if byte == b'\r' {
                        self.buf = &self.buf[1..];
                        self.b.set_state(LINEBUF_CR_AFTER);
                    } else {
                        self.deliver();
                        self.b.set_state(LINEBUF_MAIN);
                        return LINEBUF_NOEOL;
                    }
                }
                LINEBUF_CR_INSIDE => {
                    self.b.push(b'\r');
                    self.b.set_state(LINEBUF_MAIN);
                }
                LINEBUF_CR_AFTER => {
                    self.deliver();
                    self.b.set_state(LINEBUF_CR_INSIDE);
                    return LINEBUF_NOEOL;
                }
                _ => return LINEBUF_ERROR,
            }
        }
    }

    /// Deliver all data in the buffer regardless of newlines (always [`LINEBUF_NOEOL`]);
    /// called until it returns [`LINEBUF_EMPTY`].
    // Port of erts/emulator/beam/io.c:3197 (flush_linebuf), OTP-29.1.1.
    pub(crate) fn flush_linebuf(&mut self) -> i32 {
        self.retlen = self.b.header().ovlen;
        match self.b.state() {
            state @ (LINEBUF_CR_INSIDE | LINEBUF_MAIN | LINEBUF_FULL) => {
                if state == LINEBUF_CR_INSIDE {
                    self.b.push(b'\r');
                    self.retlen += 1;
                }
                self.b.set_ovlen(0);
                self.b.set_state(LINEBUF_MAIN);
                if self.retlen == 0 {
                    return LINEBUF_EMPTY;
                }
                LINEBUF_NOEOL
            }
            LINEBUF_CR_AFTER => {
                self.b.set_state(LINEBUF_CR_INSIDE);
                self.b.set_ovlen(0);
                if self.retlen == 0 {
                    return LINEBUF_EMPTY;
                }
                LINEBUF_NOEOL
            }
            _ => LINEBUF_ERROR,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LINEBUF_EMPTY, LINEBUF_EOL, LINEBUF_NOEOL, LineBuf, LineBufContext, LineBufPtr};

    fn init_alloc() {
        arinsal_alloc::typed::configure(1, 0);
    }

    /// The `(line, eol)` pairs of `deliver_linebuf_message`'s loop over `buf`.
    fn read_all(lb: &mut LineBufPtr, buf: &[u8]) -> Vec<(Vec<u8>, bool)> {
        let mut lc = LineBufContext::init_linebuf_context(lb, buf);
        let mut out = Vec::new();
        loop {
            let ret = lc.read_linebuf();
            if ret <= LINEBUF_EMPTY {
                return out;
            }
            out.push((lc.data().to_vec(), ret == LINEBUF_EOL));
        }
    }

    /// The `(line, eol)` pairs of `flush_linebuf_messages`'s loop.
    fn flush_all(lb: &mut LineBufPtr) -> Vec<(Vec<u8>, bool)> {
        let mut lc = LineBufContext::init_linebuf_context(lb, &[]);
        let mut out = Vec::new();
        loop {
            let ret = lc.flush_linebuf();
            if ret <= LINEBUF_EMPTY {
                return out;
            }
            assert_eq!(ret, LINEBUF_NOEOL);
            out.push((lc.data().to_vec(), false));
        }
    }

    #[test]
    fn splits_lines_and_overlong_chunks() {
        init_alloc();
        let mut lb = LineBufPtr::allocate_linebuf(3);
        let lines = read_all(&mut lb, b"ab\r\nabcdef\nx");
        assert_eq!(
            lines,
            vec![
                (b"ab".to_vec(), true),
                (b"abc".to_vec(), false),
                (b"def".to_vec(), true)
            ]
        );
        assert_eq!(flush_all(&mut lb), vec![(b"x".to_vec(), false)]);
        assert!(flush_all(&mut lb).is_empty());
        lb.free();
    }

    #[test]
    fn flush_delivers_pending_cr() {
        init_alloc();
        let mut lb = LineBufPtr::allocate_linebuf(3);
        // A full line followed by `\r`: LINEBUF_CR_AFTER, then the `\r` alone.
        assert_eq!(read_all(&mut lb, b"abc\r"), Vec::new());
        assert_eq!(
            flush_all(&mut lb),
            vec![(b"abc".to_vec(), false), (b"\r".to_vec(), false)]
        );
        // A trailing `\r` inside a line is delivered with the line.
        assert_eq!(read_all(&mut lb, b"a\r"), Vec::new());
        assert_eq!(flush_all(&mut lb), vec![(b"a\r".to_vec(), false)]);
        lb.free();
    }

    #[test]
    fn memory_bytes_tracks_initial_and_resized_ovsiz() {
        init_alloc();
        assert_eq!(std::mem::size_of::<LineBuf>(), 32);
        for (bufsiz, bytes) in [(1, 33), (50, 82), (100, 132)] {
            let lb = LineBufPtr::allocate_linebuf(bufsiz);
            assert_eq!(lb.memory_bytes(), bytes);
            lb.free();
        }

        let mut lb = LineBufPtr::allocate_linebuf(500);
        assert_eq!(lb.memory_bytes(), 132);

        // 250 bytes forces 100 -> 200 -> 400.
        assert!(read_all(&mut lb, &[b'a'; 250]).is_empty());
        assert_eq!(lb.memory_bytes(), 432);

        // 250 more bytes forces 400 -> min(800, 500) = 500.
        assert!(read_all(&mut lb, &[b'b'; 250]).is_empty());
        assert_eq!(lb.memory_bytes(), 532);

        // Delivering the line resets ovlen to 0 but keeps ovsiz at 500.
        let lines = read_all(&mut lb, b"\n");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0.len(), 500);
        assert!(lines[0].1);
        assert_eq!(lb.memory_bytes(), 532);
        lb.free();
    }
}
