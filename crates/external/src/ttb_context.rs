//! The state of one `term_to_binary` call that survives a yield: `TTBContext` with its size,
//! encode and compress parts, the `LOCAL_EXT` hash state and the I/O vector of `term_to_iovec`.
//!
//! Port of erts/emulator/beam/external.c (TTBContext, TTBCompressContext,
//! ttb_context_destructor) and erts/emulator/beam/dist.h (TTBSizeContext, TTBEncodeContext),
//! OTP-29.1.1.

use arinsal_term::raw::SavedWordStack;
use arinsal_term::{RefcBinary, Term};
use flate2::Compress;

use crate::dist;
use crate::encode_error::EncodeError;
use crate::ext_format::{TERM_TO_BINARY_DFLAGS, parse_t2b_opts};
use crate::local_hash::{BlockHashWalk, IovBlockHashWalk};
use crate::map_sort::MapSort;
use crate::raw;

impl TtbContext {
    /// Releases the resources owned by a context when its stack copy finishes.
    // Port of erts/emulator/beam/external.c (ttb_context_destructor), OTP-29.1.1.
    #[inline(always)]
    fn cleanup(&mut self) {
        match self.state {
            // `TTBSize`: only `s.sc.wstack` can be saved.
            TtbState::Size => self.size.wstack = SavedWordStack::new(),
            // `TTBEncode`, `TTBCompress`: the result binaries.
            TtbState::Encode(_) | TtbState::Compress(_) => {
                self.release_encode();
            }
        }
        if self.iov.is_some() {
            self.iov = None;
        }
    }

    /// `context->alive == 0`: the result has left the context, which owns nothing more, so the
    /// stack context is abandoned without a destructor as erts abandons `c_buff`.
    pub fn is_released(&self) -> bool {
        matches!(self.state, TtbState::Size) && self.iov.is_none() && self.encode.map_sort.is_none()
    }

    /// The `TTBEncode` and `TTBCompress` cases of `ttb_context_destructor`.
    #[inline(never)]
    fn release_encode(&mut self) {
        self.state = TtbState::Size;
        self.size.wstack = SavedWordStack::new();
        self.encode.work = SavedWordStack::new();
    }
}

impl Drop for TtbContext {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Stack storage for the initial `TTBContext c_buff`; it is initialized at its final address
/// and has no drop glue for the context itself. A context moves out only when erts exports it.
pub struct TtbContextStorage {
    pub(super) context: std::mem::MaybeUninit<TtbContext>,
    pub(super) initialized: bool,
}

impl TtbContextStorage {
    /// Initialize the context fields in caller-owned stack storage.
    // Port of erts/emulator/beam/external.c (erts_term_to_binary_int), OTP-29.1.1.
    #[inline(always)]
    pub fn initialize(
        storage: &mut std::mem::MaybeUninit<Self>,
        options_term: Option<Term>,
        iovec: bool,
    ) -> Result<&mut Self, EncodeError> {
        // The one-argument BIFs pass the constant TERM_TO_BINARY_DFLAGS.
        let (dflags, level) = match options_term {
            None => (TERM_TO_BINARY_DFLAGS, 0),
            Some(opts) => parse_t2b_opts(opts)?,
        };
        Ok(raw::initialize_ttb_storage(storage, dflags, level, iovec))
    }

    /// The active context in its original stack or exported magic-binary storage.
    #[inline(always)]
    pub fn context_mut(&mut self) -> &mut TtbContext {
        raw::ttb_context_mut(self)
    }

    /// Transfer the initialized context into its magic binary on the first yield.
    #[inline]
    pub fn take(&mut self) -> TtbContext {
        raw::take_ttb_context(self)
    }

    /// Release resources without running a Rust destructor on the stack context.
    #[inline]
    pub fn cleanup(&mut self) {
        if self.initialized {
            self.context_mut().cleanup();
            self.initialized = false;
        }
    }
}

/// The I/O vector of a `term_to_iovec` encode: the `ERTS_ALC_T_T2B_VEC` block and the
/// `TTBEncodeContext` fields that address it (`iov`, `binv`, `termv`, `fragment_eiovs`, `vlen`,
/// `frag_ix`, `cptr`).
// Port of erts/emulator/beam/dist.h (TTBEncodeContext), external.c (erts_ttb_iov_init),
// OTP-29.1.1.
pub(super) struct T2bVec {
    pub(super) block: raw::T2bVecBlock,
    pub(super) ec: dist::TtbDistEncodeContext,
}

/// `TTBSizeContext`: the state of `encode_size_struct_int` across a yield, and for
/// `term_to_iovec` and the dist size pass the I/O vector counts (`vlen >= 0`).
// Port of erts/emulator/beam/dist.h (TTBSizeContext), OTP-29.1.1.
pub struct TtbSizeContext {
    pub(super) dflags: u64,
    pub(super) fragment_size: usize,
    /// Where the previous referenced binary ended.
    pub(super) last_result: usize,
    /// Bytes of referenced binaries, which are not in the output buffer.
    pub(super) extra_size: usize,
    /// `ctx->result` saved at a yield.
    pub(super) result: usize,
    /// `ctx->obj` saved at a yield; `Some` exactly while the work stack is saved
    /// (`ctx->wstack.wstart != NULL`).
    pub(super) obj: Option<Term>,
    /// The saved work stack (`WSTACK_SAVE`).
    pub(super) wstack: SavedWordStack,
    /// I/O vector elements; `-1` without an I/O vector.
    pub(super) vlen: isize,
    /// The `LOCAL_EXT` headers of the nested `enc_term` calls of funs, which erts does not size.
    pub(super) local_headers: usize,
}

impl TtbSizeContext {
    /// `ERTS_INIT_TTBSizeContext(ctx, flags)`.
    // Port of erts/emulator/beam/dist.h (ERTS_INIT_TTBSizeContext), OTP-29.1.1.
    #[inline(always)]
    pub fn new(dflags: u64) -> Self {
        Self {
            dflags,
            fragment_size: usize::MAX,
            last_result: 0,
            extra_size: 0,
            result: 0,
            obj: None,
            wstack: SavedWordStack::new(),
            vlen: -1,
            local_headers: 0,
        }
    }
}

/// `TTBEncodeContext`: the state of `enc_term_int` across a yield.
// Port of erts/emulator/beam/dist.h (TTBEncodeContext), OTP-29.1.1.
pub(super) struct TtbEncodeContext {
    /// `ctx->wstack`: the saved work stack (`WSTACK_SAVE`); saved exactly while the walk yields.
    pub(super) work: SavedWordStack,
    /// `ctx->obj` saved at a yield; the non-value resumes in the outer loop.
    pub(super) obj: Term,
    /// `ctx->ep` saved at a yield.
    pub(super) ep: u64,
    /// `map_array`, `next_map_element` and `ycf_yield_state` of a deterministic map sort.
    pub(super) map_sort: Option<Box<MapSort>>,
    /// `ctx->continue_make_lext_hash`: the walk is done and the `LOCAL_EXT` hash yielded.
    pub(super) continue_make_lext_hash: bool,
    /// `ctx->lext_hash`: where the 32-bit `LOCAL_EXT` hash goes.
    pub(super) lext_hash: u64,
    /// `ctx->lext_vlen`: the I/O vector element the `LOCAL_EXT` hash starts at.
    pub(super) lext_vlen: usize,
    /// `ctx->lext_state`.
    pub(super) lext_state: LextState,
}

/// `union { ErtsBlockHashState block; ErtsIovBlockHashState iov_block; } lext_state`.
// Port of erts/emulator/beam/dist.h (TTBEncodeContext.lext_state), OTP-29.1.1.
pub(super) enum LextState {
    /// Not started.
    Unset,
    Block(BlockHashWalk),
    IovBlock(IovBlockHashWalk),
}

impl TtbEncodeContext {
    /// `ERTS_INIT_TTBEncodeContext`.
    // Port of erts/emulator/beam/dist.h (ERTS_INIT_TTBEncodeContext), OTP-29.1.1.
    #[inline(always)]
    pub(super) fn new() -> Self {
        Self {
            work: SavedWordStack::new(),
            obj: Term::NON_VALUE,
            ep: 0,
            map_sort: None,
            continue_make_lext_hash: false,
            lext_hash: 0,
            lext_vlen: 0,
            lext_state: LextState::Unset,
        }
    }
}

/// The `TTBEncodeContext *ctx` that `enc_term_int` receives: the walk saved across a yield and,
/// for `term_to_iovec` and the dist encoder, the I/O vector (`ctx->iov`, `ctx->cptr`,
/// `ctx->vlen`), which erts keeps in the same struct.
// Port of erts/emulator/beam/dist.h (TTBEncodeContext), OTP-29.1.1.
pub(super) struct EncodeCtx<'a, 'b> {
    pub(super) ec: &'a mut TtbEncodeContext,
    pub(super) iov: Option<dist::DistIovSink<'b>>,
}

/// `TTBCompressContext`: the zlib stream of the `TTBCompress` state across a yield.
// Port of erts/emulator/beam/external.c (TTBCompressContext), OTP-29.1.1.
pub(super) struct TtbCompressContext {
    pub(super) stream: Compress,
    pub(super) source: RefcBinary,
    pub(super) destination: RefcBinary,
}

/// `TTBContext.state` with the members of its union.
pub(super) enum TtbState {
    /// `TTBSize`: the walk is sizing the term.
    Size,
    /// `TTBEncode` into `s.ec.result_bin`, a refc binary of the sized length.
    Encode(RefcBinary),
    /// `TTBCompress`: `s.cc.result_bin` (the plain encoding) and `s.cc.destination_bin`.
    Compress(TtbCompressContext),
}

/// `TTBContext`: the state of one `term_to_binary` call, which lives on the caller's stack and
/// is copied into a magic binary only when the call yields.
// Port of erts/emulator/beam/external.c (TTBContext), OTP-29.1.1.
pub struct TtbContext {
    /// `TTBContext.state`.
    pub(super) state: TtbState,
    pub(super) dflags: u64,
    /// The zlib level; 0 encodes without compression.
    pub(super) level: u8,
    pub(super) size: TtbSizeContext,
    pub(super) encode: TtbEncodeContext,
    /// `s.ec.iov`: the I/O vector block of a `term_to_iovec` encode (`ERTS_ALC_T_T2B_VEC`).
    pub(super) iov: Option<Box<T2bVec>>,
}
