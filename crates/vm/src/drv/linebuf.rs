//! `{line, N}` port output splitting.
//! Port of erts/emulator/beam/io.c:176,3138-3300 (`LineBuf`, `allocate_linebuf`,
//! `resize_linebuf`, `read_linebuf`, `flush_linebuf`) and `erl_port.h:86-93`, OTP-29.1.1.

use arinsal_alloc::typed::{AllocBlock, ErtsAlcType, erts_alloc_enomem, erts_realloc_enomem};

const MAIN: u8 = 0;
const FULL: u8 = 1;
const CR_INSIDE: u8 = 2;
const CR_AFTER: u8 = 3;

/// `LINEBUF_INITIAL` (io.c:176).
const LINEBUF_INITIAL: usize = 100;

/// C layout of `LineBuf` (`erl_port.h:86-93`), used for `sizeof(LineBuf)` in `allocate_linebuf`,
/// `resize_linebuf`, and `erts_bld_port_info` (`memory`).
#[repr(C)]
struct CLineBuf {
    _bufsiz: usize,
    _ovlen: usize,
    _ovsiz: usize,
    _data: [u8; 1],
}

const LINEBUF_STRUCT_SIZE: usize = std::mem::size_of::<CLineBuf>();

/// One delivered chunk: the line bytes and whether a newline ended it.
pub(crate) type Line = (Vec<u8>, bool);

/// Line-oriented port buffer backed by an `ERTS_ALC_T_LINEBUF` allocation.
// Port of erts/emulator/beam/erl_port.h:86-93 (LineBuf), OTP-29.1.1.
pub(crate) struct LineBuf {
    bufsiz: usize,
    ovlen: usize,
    ovsiz: usize,
    state: u8,
    /// `ERTS_ALC_T_LINEBUF` block of `sizeof(LineBuf) + ovsiz` bytes (word-rounded).
    /// Freed automatically on drop (`erts_free(ERTS_ALC_T_LINEBUF, ...)`).
    block: AllocBlock,
}

impl LineBuf {
    /// Port of erts/emulator/beam/io.c:3149 (`allocate_linebuf`), OTP-29.1.1.
    pub(crate) fn new(bufsiz: usize) -> LineBuf {
        let ovsiz = bufsiz.min(LINEBUF_INITIAL);
        let bytes = LINEBUF_STRUCT_SIZE + ovsiz;
        let words = bytes.div_ceil(std::mem::size_of::<u64>());
        let block = AllocBlock::new(ErtsAlcType::LINEBUF, words)
            .unwrap_or_else(|_| erts_alloc_enomem(ErtsAlcType::LINEBUF, bytes));
        LineBuf {
            bufsiz,
            ovlen: 0,
            ovsiz,
            state: MAIN,
            block,
        }
    }

    /// Bytes counted by `port_info(Port, memory)`: `sizeof(LineBuf) + ovsiz`.
    // Port of erts/emulator/beam/erl_bif_info.c:3840-3841 (erts_bld_port_info), OTP-29.1.1.
    pub(crate) fn memory_bytes(&self) -> u64 {
        (LINEBUF_STRUCT_SIZE + self.ovsiz) as u64
    }

    /// Port of erts/emulator/beam/io.c:3182 (`resize_linebuf`), OTP-29.1.1.
    fn resize(&mut self) {
        let newsiz = self.ovsiz.saturating_mul(2).min(self.bufsiz);
        let bytes = LINEBUF_STRUCT_SIZE + newsiz;
        let words = bytes.div_ceil(std::mem::size_of::<u64>());
        self.block
            .realloc(words)
            .unwrap_or_else(|_| erts_realloc_enomem(ErtsAlcType::LINEBUF, bytes));
        self.ovsiz = newsiz;
    }

    fn push_byte(&mut self, byte: u8) {
        if self.ovlen >= self.ovsiz {
            self.resize();
        }
        let idx = self.ovlen;
        let word = &mut self.block.as_mut_slice()[idx / 8];
        let shift = (idx % 8) * 8;
        *word = (*word & !(0xff_u64 << shift)) | (u64::from(byte) << shift);
        self.ovlen = idx + 1;
    }

    fn take_bytes(&mut self) -> Vec<u8> {
        let len = self.ovlen;
        self.ovlen = 0;
        let mut out = Vec::with_capacity(len);
        let words = self.block.as_slice();
        let full_words = len / 8;
        for &word in &words[..full_words] {
            out.extend_from_slice(&word.to_le_bytes());
        }
        let rem = len % 8;
        if rem > 0 {
            let bytes = words[full_words].to_le_bytes();
            out.extend_from_slice(&bytes[..rem]);
        }
        out
    }

    /// Port of io.c:3246 (read_linebuf), repeated until LINEBUF_EMPTY.
    pub(crate) fn read(&mut self, mut buf: &[u8]) -> Vec<Line> {
        let mut out = Vec::new();
        loop {
            let Some(&byte) = buf.first() else {
                return out;
            };
            if byte == b'\n' {
                self.state = MAIN;
                buf = &buf[1..];
                out.push((self.take_bytes(), true));
                continue;
            }
            match self.state {
                MAIN => {
                    if self.ovlen == self.bufsiz {
                        self.state = FULL;
                    } else if byte == b'\r' {
                        buf = &buf[1..];
                        self.state = CR_INSIDE;
                    } else {
                        self.push_byte(byte);
                        buf = &buf[1..];
                    }
                }
                FULL => {
                    if byte == b'\r' {
                        buf = &buf[1..];
                        self.state = CR_AFTER;
                    } else {
                        out.push((self.take_bytes(), false));
                        self.state = MAIN;
                    }
                }
                CR_INSIDE => {
                    self.push_byte(b'\r');
                    self.state = MAIN;
                }
                _ => {
                    out.push((self.take_bytes(), false));
                    self.state = CR_INSIDE;
                }
            }
        }
    }

    /// Port of io.c:3190 (flush_linebuf), repeated until LINEBUF_EMPTY.
    pub(crate) fn flush(&mut self) -> Vec<Line> {
        let mut out = Vec::new();
        loop {
            match self.state {
                CR_INSIDE => {
                    self.push_byte(b'\r');
                    self.state = MAIN;
                    out.push((self.take_bytes(), false));
                }
                CR_AFTER => {
                    self.state = CR_INSIDE;
                    if self.ovlen == 0 {
                        return out;
                    }
                    out.push((self.take_bytes(), false));
                }
                _ => {
                    self.state = MAIN;
                    if self.ovlen > 0 {
                        out.push((self.take_bytes(), false));
                    }
                    return out;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{LINEBUF_STRUCT_SIZE, LineBuf};

    fn init_alloc() {
        let _ = arinsal_alloc::typed::erts_alloc_init(1, 0, &mut vec!["beam".into()]);
    }

    #[test]
    fn splits_lines_and_overlong_chunks() {
        init_alloc();
        let mut lb = LineBuf::new(3);
        let lines = lb.read(b"ab\r\nabcdef\nx");
        assert_eq!(
            lines,
            vec![
                (b"ab".to_vec(), true),
                (b"abc".to_vec(), false),
                (b"def".to_vec(), true)
            ]
        );
        assert_eq!(lb.flush(), vec![(b"x".to_vec(), false)]);
        assert!(lb.flush().is_empty());
    }

    #[test]
    fn memory_bytes_tracks_initial_and_resized_ovsiz() {
        init_alloc();
        assert_eq!(LINEBUF_STRUCT_SIZE, 32);
        assert_eq!(LineBuf::new(1).memory_bytes(), 33);
        assert_eq!(LineBuf::new(50).memory_bytes(), 82);
        assert_eq!(LineBuf::new(100).memory_bytes(), 132);

        let mut lb = LineBuf::new(500);
        assert_eq!(lb.memory_bytes(), 132);

        // 250 bytes forces 100 -> 200 -> 400.
        assert!(lb.read(&vec![b'a'; 250]).is_empty());
        assert_eq!(lb.memory_bytes(), 432);

        // 250 more bytes forces 400 -> min(800, 500) = 500.
        assert!(lb.read(&vec![b'b'; 250]).is_empty());
        assert_eq!(lb.memory_bytes(), 532);

        // Delivering the line resets ovlen to 0 but keeps ovsiz at 500.
        let lines = lb.read(b"\n");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0.len(), 500);
        assert!(lines[0].1);
        assert_eq!(lb.memory_bytes(), 532);
    }
}
