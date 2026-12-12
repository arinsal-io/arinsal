//! The `ERTS_ALC_T_LINEBUF` block behind `prt->linebuf`.
//! Port of erts/emulator/beam/io.c (allocate_linebuf, resize_linebuf, LINEBUF_STATE,
//! LINEBUF_DATA) and erl_port.h (LineBuf), OTP-29.1.1.

use std::ptr::NonNull;

use arinsal_alloc::typed::{ErtsAlcType, erts_alloc, erts_free, erts_realloc};

use super::{LINEBUF_INITIAL, LINEBUF_MAIN, LineBuf};

/// `LineBuf *`: one `ERTS_ALC_T_LINEBUF` block of `sizeof(LineBuf) + ovsiz` bytes, owned by
/// `prt->linebuf` and used under `prt->lock`.
pub(crate) struct LineBufPtr(NonNull<LineBuf>);

impl LineBufPtr {
    /// Port of erts/emulator/beam/io.c (allocate_linebuf), OTP-29.1.1.
    pub(crate) fn allocate_linebuf(bufsiz: usize) -> Self {
        let ovsiz = bufsiz.min(LINEBUF_INITIAL);
        let lb = erts_alloc(ErtsAlcType::LINEBUF, std::mem::size_of::<LineBuf>() + ovsiz)
            .cast::<LineBuf>();
        // SAFETY: the fresh block holds a `LineBuf` header followed by `ovsiz` bytes, and has
        // the allocator's word alignment.
        unsafe {
            lb.as_ptr().write(LineBuf {
                bufsiz,
                ovlen: 0,
                ovsiz,
                data: [LINEBUF_MAIN],
            });
        }
        Self(lb)
    }

    /// `erts_free(ERTS_ALC_T_LINEBUF, (void *) prt->linebuf)`.
    pub(crate) fn free(self) {
        erts_free(ErtsAlcType::LINEBUF, self.0.cast());
    }

    /// The header fields.
    pub(super) fn header(&self) -> &LineBuf {
        // SAFETY: the block is live while this owner exists, and `&self` excludes writers.
        unsafe { self.0.as_ref() }
    }

    fn header_mut(&mut self) -> &mut LineBuf {
        // SAFETY: as `header`; `&mut self` is the only access.
        unsafe { self.0.as_mut() }
    }

    /// `LINEBUF_STATE(lc)`: `data[0]`.
    pub(super) fn state(&self) -> u8 {
        self.header().data[0]
    }

    pub(super) fn set_state(&mut self, state: u8) {
        self.header_mut().data[0] = state;
    }

    pub(super) fn set_ovlen(&mut self, ovlen: usize) {
        self.header_mut().ovlen = ovlen;
    }

    /// Port of erts/emulator/beam/io.c (resize_linebuf), OTP-29.1.1.
    fn resize_linebuf(&mut self) {
        let lb = self.header();
        let newsiz = if lb.ovsiz * 2 > lb.bufsiz {
            lb.bufsiz
        } else {
            lb.ovsiz * 2
        };
        self.0 = erts_realloc(
            ErtsAlcType::LINEBUF,
            self.0.cast(),
            std::mem::size_of::<LineBuf>() + newsiz,
        )
        .cast();
        self.header_mut().ovsiz = newsiz;
    }

    /// `if (ovlen >= ovsiz) resize_linebuf(b); LINEBUF_DATA(lc)[ovlen++] = byte`.
    pub(super) fn push(&mut self, byte: u8) {
        if self.header().ovlen >= self.header().ovsiz {
            self.resize_linebuf();
        }
        let ovlen = self.header().ovlen;
        // SAFETY: `LINEBUF_DATA` is `data + 1`; `ovlen < ovsiz`, and the block holds
        // `sizeof(LineBuf) + ovsiz` bytes, which covers `data[1 + ovlen]`.
        unsafe {
            (&raw mut (*self.0.as_ptr()).data)
                .cast::<u8>()
                .add(1 + ovlen)
                .write(byte);
        }
        self.header_mut().ovlen = ovlen + 1;
    }

    /// `LINEBUF_DATA(lc)` with `LINEBUF_DATALEN(lc)` (`retlen`) bytes.
    pub(super) fn data(&self, retlen: usize) -> &[u8] {
        debug_assert!(retlen <= self.header().ovsiz);
        // SAFETY: `retlen` is the `ovlen` before `read_linebuf`/`flush_linebuf` reset it: the
        // first `retlen` bytes after `data[0]` were written by `push`, inside the block
        // (`retlen <= ovsiz`), and stay there until the next `push`, which needs `&mut self`.
        unsafe {
            std::slice::from_raw_parts(
                (&raw const (*self.0.as_ptr()).data).cast::<u8>().add(1),
                retlen,
            )
        }
    }
}
