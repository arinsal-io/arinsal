//! OTP 29.1.1 `re` BIFs using the patched PCRE2 engine.
//!
//! PCRE2's loop counter is retained in `ar_re_match`; matching resumes there
//! synchronously until scheduler support can pass a reduction budget.
#[cfg(test)]
use arinsal_term_test_symbols as _;

use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};

mod raw;
use raw::RestartContext;

use arinsal_term::erl_bits::with_binary_bytes;
use arinsal_term::erl_iolist::{IolistCopyWalk, IolistError, IolistSizeWalk};
use arinsal_term::raw::Cons;
use arinsal_term::{
    Atom, BinaryOwner, HeapAlloc, MagicBin, ProcessHeapHandle, Term, TermBuilder, TermError,
    TermKind, atoms, global_atoms,
};

const ANCHORED: u32 = 0x8000_0000;
const NO_UTF_CHECK: u32 = 0x4000_0000;
const UTF: u32 = 0x0008_0000;
const DUPNAMES: u32 = 0x40;
const INFO_BSR: u32 = 3;
const INFO_CAPTURES: u32 = 4;
const INFO_NAME_COUNT: u32 = 17;
const INFO_NAME_SIZE: u32 = 18;
const INFO_NAME_TABLE: u32 = 19;
const INFO_NEWLINE: u32 = 20;
const UNSET: usize = usize::MAX;
const DEFAULT_LOOP_LIMIT: u64 = 64_000;
static MAX_LOOP_LIMIT: AtomicU64 = AtomicU64::new(DEFAULT_LOOP_LIMIT);

/// Set the process-wide PCRE2 loop limit and return its previous value.
///
/// Port of `erts_re_set_loop_limit` in `erts/emulator/beam/erl_bif_re.c`, OTP-29.1.1.
pub fn set_max_loop_limit(limit: u64) -> u64 {
    let limit = if limit == 0 {
        DEFAULT_LOOP_LIMIT
    } else {
        limit
    };
    MAX_LOOP_LIMIT.swap(limit, Ordering::Relaxed)
}

/// The process-wide PCRE2 loop limit set by `erts_re_set_loop_limit`.
#[inline]
pub fn max_loop_limit() -> u64 {
    MAX_LOOP_LIMIT.load(Ordering::Relaxed)
}

#[repr(C)]
struct MatchResult {
    rc: i32,
    loops_consumed: u64,
}

#[repr(C)]
#[derive(Default)]
struct MatchSession {
    data: usize,
    context: usize,
    restart: usize,
}

/// `erts_get_stacklimit` for the PCRE compile recursion guard in the C bridge.
// Port of erts/emulator/beam/erl_bif_re.c (ERTS_STACK_LIMIT), OTP-29.1.1.
#[unsafe(no_mangle)]
extern "C" fn ar_re_get_stacklimit() -> *mut c_void {
    std::ptr::without_provenance_mut(arinsal_alloc::ethr::erts_get_stacklimit())
}

unsafe extern "C" {
    fn ar_re_compile(
        pattern: *const u8,
        len: usize,
        options: u32,
        newline: u32,
        bsr: u32,
        error: *mut i32,
        offset: *mut usize,
    ) -> *mut c_void;
    fn ar_re_code_free(code: *mut c_void);
    fn ar_re_info_u32(code: *const c_void, what: u32, out: *mut u32) -> i32;
    fn ar_re_info_ptr(code: *const c_void, what: u32, out: *mut *const u8) -> i32;
    fn ar_re_error_message(code: i32, out: *mut u8, cap: usize) -> i32;
    fn ar_re_version(out: *mut u8) -> i32;
    fn ar_re_serialize(code: *const c_void, out: *mut *mut u8, len: *mut usize) -> i32;
    fn ar_re_serial_free(bytes: *mut u8);
    fn ar_re_deserialize(bytes: *const u8, len: usize, code: *mut *mut c_void) -> i32;
    fn ar_re_capture_name(code: *const c_void, name: *const u8) -> i32;
    fn ar_re_capture_name_range(
        code: *const c_void,
        name: *const u8,
        first: *mut *const u8,
        last: *mut *const u8,
    ) -> i32;
    fn ar_re_match(
        code: *const c_void,
        subject: *const u8,
        len: usize,
        offset: usize,
        options: u32,
        match_limit: i32,
        depth_limit: i32,
        ovector: *mut usize,
        ovec_count: u32,
        loop_budget: i32,
        session: *mut MatchSession,
        mode: i32,
    ) -> MatchResult;
}

struct Code(*mut c_void);
impl Drop for Code {
    fn drop(&mut self) {
        // SAFETY: this pointer came from PCRE2 and is owned by this wrapper.
        unsafe { ar_re_code_free(self.0) }
    }
}
impl Code {
    /// The code's address, giving up ownership; a [`RunState`] frees it.
    fn into_raw(self) -> usize {
        let address = self.0 as usize;
        std::mem::forget(self);
        address
    }
    fn info(&self, what: u32) -> u32 {
        let mut value = 0;
        // SAFETY: `self.0` is a live PCRE2 code and `value` is writable.
        let rc = unsafe { ar_re_info_u32(self.0, what, &mut value) };
        assert_eq!(rc, 0, "PCRE2 pattern info");
        value
    }
    fn serialize(&self) -> Result<Vec<u8>, TermError> {
        let mut data = ptr::null_mut();
        let mut len = 0;
        // SAFETY: the output pointers are writable and PCRE2 owns the returned buffer.
        let rc = unsafe { ar_re_serialize(self.0, &mut data, &mut len) };
        if rc != 1 {
            return Err(TermError::SystemLimit);
        }
        // SAFETY: successful serialization returned `len` initialized bytes.
        let bytes = unsafe { std::slice::from_raw_parts(data, len).to_vec() };
        // SAFETY: `data` was allocated by `pcre2_serialize_encode`.
        unsafe { ar_re_serial_free(data) };
        Ok(bytes)
    }
    fn names(&self) -> Vec<(Vec<u8>, u32)> {
        let count = self.info(INFO_NAME_COUNT) as usize;
        if count == 0 {
            return Vec::new();
        }
        let size = self.info(INFO_NAME_SIZE) as usize;
        let mut table = ptr::null();
        // SAFETY: PCRE2 writes the table pointer for this live code.
        let rc = unsafe { ar_re_info_ptr(self.0, INFO_NAME_TABLE, &mut table) };
        assert_eq!(rc, 0);
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            // SAFETY: PCRE2's name table has `count` entries of `size` bytes.
            let entry = unsafe { std::slice::from_raw_parts(table.add(i * size), size) };
            let end = entry[2..].iter().position(|b| *b == 0).unwrap_or(size - 2);
            out.push((
                entry[2..2 + end].to_vec(),
                u32::from_be_bytes([0, 0, entry[0], entry[1]]),
            ));
        }
        out
    }
}

// Port of erts/emulator/beam/erl_bif_re.c (re_compile, re_run), OTP-29.1.1.
fn badopt_error() -> TermError {
    TermError::BadArg
}

fn iolist_error(error: IolistError) -> TermError {
    match error {
        IolistError::BadArg => TermError::BadArg,
        IolistError::SystemLimit => TermError::SystemLimit,
    }
}

// Port of erts_iolist_size and erts_iolist_to_buf used by erl_bif_re.c, OTP-29.1.1.
fn term_iodata(value: Term) -> Result<Vec<u8>, TermError> {
    let mut size = IolistSizeWalk::new(value);
    let (complete, _) = size
        .step(usize::MAX)
        .map_err(|(error, _)| iolist_error(error))?;
    if !complete {
        return Err(TermError::SystemLimit);
    }
    let mut bytes = Vec::new();
    let length = size.take_size();
    bytes
        .try_reserve_exact(length)
        .map_err(|_| TermError::SystemLimit)?;
    bytes.resize(length, 0);
    let mut copy = IolistCopyWalk::new(value);
    let (complete, _) = copy
        .step(&mut bytes, usize::MAX)
        .map_err(|(error, _)| iolist_error(error))?;
    if !complete {
        return Err(TermError::SystemLimit);
    }
    Ok(bytes)
}

fn term_iodata_unicode(value: Term) -> Result<Vec<u8>, TermError> {
    if !matches!(
        value.classify(),
        TermKind::Bitstring | TermKind::Nil | TermKind::List
    ) {
        return Err(TermError::BadArg);
    }
    let mut out = Vec::new();
    let mut stack = vec![value];
    while let Some(current) = stack.pop() {
        match current.classify() {
            TermKind::Bitstring => {
                with_aligned_binary_bytes(current, |bytes| {
                    out.extend_from_slice(bytes);
                    Ok(())
                })?;
            }
            TermKind::Nil => (),
            TermKind::List => {
                let mut head_items = Vec::new();
                let mut cursor = current;
                while let Ok(cons) = Cons::try_from(cursor) {
                    head_items.push(cons.head());
                    cursor = cons.tail();
                }
                match cursor.classify() {
                    TermKind::Nil => (),
                    TermKind::Bitstring => stack.push(cursor),
                    _ => return Err(TermError::BadArg),
                }
                for item in head_items.into_iter().rev() {
                    stack.push(item);
                }
            }
            TermKind::Number => {
                let n = current.as_small().ok_or(TermError::BadArg)?;
                let ch = u32::try_from(n)
                    .ok()
                    .and_then(char::from_u32)
                    .ok_or(TermError::BadArg)?;
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
            _ => return Err(TermError::BadArg),
        }
    }
    Ok(out)
}

fn term_iodata_with_unicode(value: Term, unicode: bool) -> Result<Vec<u8>, TermError> {
    if unicode {
        term_iodata_unicode(value)
    } else {
        term_iodata(value)
    }
}

fn with_aligned_binary_bytes<T>(
    term: Term,
    f: impl FnOnce(&[u8]) -> Result<T, TermError>,
) -> Result<T, TermError> {
    if term.classify() != TermKind::Bitstring {
        return Err(TermError::BadArg);
    }
    let mut f = Some(f);
    let aligned = with_binary_bytes(term, |view| {
        if !view.bit_len().is_multiple_of(8) {
            return Err(TermError::BadArg);
        }
        if !view.start_bit().is_multiple_of(8) {
            return Ok(None);
        }
        let start = view.start_bit() / 8;
        let len = view.bit_len() / 8;
        let end = start.checked_add(len).ok_or(TermError::BadArg)?;
        let bytes = view.bytes().get(start..end).ok_or(TermError::BadArg)?;
        let call = f.take().expect("callback called once");
        Ok(Some(call(bytes)?))
    })
    .ok_or(TermError::BadArg)??;
    match aligned {
        Some(value) => Ok(value),
        None => {
            let bytes = term_iodata(term)?;
            f.take().expect("callback called once")(&bytes)
        }
    }
}

#[derive(Clone, Default)]
pub struct Options {
    compile: u32,
    match_flags: u32,
    newline: u32,
    bsr: u32,
    unicode: bool,
    global: bool,
    report_errors: bool,
    export: bool,
    unique_compile: bool,
    unique_exec: bool,
    offset: usize,
    match_limit: i32,
    depth_limit: i32,
    capture: Option<(Term, CaptureType)>,
}
#[derive(Clone, Copy)]
enum CaptureType {
    Index,
    List,
    Binary,
}

// Port of erts/emulator/beam/erl_bif_re.c:350-530 (parse_options), OTP-29.1.1.
pub fn parse_options_term(value: Term) -> Result<Options, TermError> {
    let mut result = Options {
        match_limit: -1,
        depth_limit: -1,
        ..Options::default()
    };
    arinsal_term::erl_term::for_each_list_term(value, |item| {
        if item.classify() == TermKind::Tuple {
            let arity = arinsal_term::erl_term::tuple_arity(item).ok_or_else(badopt_error)?;
            let key = term_atom_name(
                arinsal_term::erl_term::tuple_element(item, 0).ok_or_else(badopt_error)?,
            )
            .ok_or_else(badopt_error)?;
            match (key, arity) {
                ("capture", 2) => {
                    let spec =
                        arinsal_term::erl_term::tuple_element(item, 1).ok_or_else(badopt_error)?;
                    result.capture = Some((spec, CaptureType::Index));
                    result.unique_exec = true;
                }
                ("capture", 3) => {
                    let spec =
                        arinsal_term::erl_term::tuple_element(item, 1).ok_or_else(badopt_error)?;
                    let ty =
                        arinsal_term::erl_term::tuple_element(item, 2).ok_or_else(badopt_error)?;
                    let kind = match term_atom_name(ty) {
                        Some("index") => CaptureType::Index,
                        Some("list") => CaptureType::List,
                        Some("binary") => CaptureType::Binary,
                        _ => return Err(badopt_error()),
                    };
                    result.capture = Some((spec, kind));
                    result.unique_exec = true;
                }
                ("offset", 2) => {
                    let n =
                        arinsal_term::erl_term::tuple_element(item, 1).ok_or_else(badopt_error)?;
                    result.offset = usize::try_from(term_number(n).ok_or_else(badopt_error)?)
                        .map_err(|_| badopt_error())?;
                    if result.offset > i32::MAX as usize {
                        return Err(badopt_error());
                    }
                    result.unique_exec = true;
                }
                ("match_limit", 2) => {
                    let n =
                        arinsal_term::erl_term::tuple_element(item, 1).ok_or_else(badopt_error)?;
                    result.match_limit = i32::try_from(term_number(n).ok_or_else(badopt_error)?)
                        .map_err(|_| badopt_error())?;
                    if result.match_limit < 0 {
                        return Err(badopt_error());
                    }
                    result.unique_exec = true;
                }
                ("match_limit_recursion", 2) => {
                    let n =
                        arinsal_term::erl_term::tuple_element(item, 1).ok_or_else(badopt_error)?;
                    result.depth_limit = i32::try_from(term_number(n).ok_or_else(badopt_error)?)
                        .map_err(|_| badopt_error())?;
                    if result.depth_limit < 0 {
                        return Err(badopt_error());
                    }
                    result.unique_exec = true;
                }
                ("newline", 2) => {
                    let value =
                        arinsal_term::erl_term::tuple_element(item, 1).ok_or_else(badopt_error)?;
                    result.newline = match term_atom_name(value) {
                        Some("cr") => 1,
                        Some("lf") => 2,
                        Some("crlf") => 3,
                        Some("any") => 4,
                        Some("anycrlf") => 5,
                        Some("nul") => 6,
                        _ => return Err(badopt_error()),
                    }
                }
                _ => return Err(badopt_error()),
            }
            return Ok(());
        }

        let name = term_atom_name(item).ok_or_else(badopt_error)?;
        match name {
            "anchored" => {
                result.compile |= ANCHORED;
                result.match_flags |= ANCHORED;
            }
            "caseless" => result.compile |= 0x8,
            "dollar_endonly" => result.compile |= 0x10,
            "dotall" => result.compile |= 0x20,
            "dupnames" => result.compile |= DUPNAMES,
            "extended" => result.compile |= 0x80,
            "firstline" => result.compile |= 0x100,
            "multiline" => result.compile |= 0x400,
            "never_utf" => result.compile |= 0x1000,
            "no_auto_capture" => result.compile |= 0x2000,
            "no_start_optimize" => result.compile |= 0x10000,
            "ucp" => result.compile |= 0x20000,
            "ungreedy" => result.compile |= 0x40000,
            "unicode" => {
                result.compile |= UTF;
                result.unicode = true;
            }
            "notbol" => result.match_flags |= 1,
            "noteol" => result.match_flags |= 2,
            "notempty" => result.match_flags |= 4,
            "notempty_atstart" => result.match_flags |= 8,
            "bsr_unicode" => result.bsr = 1,
            "bsr_anycrlf" => result.bsr = 2,
            "global" => result.global = true,
            "report_errors" => result.report_errors = true,
            "export" => result.export = true,
            _ => return Err(badopt_error()),
        }
        match name {
            "caseless" | "dollar_endonly" | "dotall" | "dupnames" | "extended" | "firstline"
            | "multiline" | "never_utf" | "no_auto_capture" | "no_start_optimize" | "ucp"
            | "ungreedy" | "unicode" | "export" => result.unique_compile = true,
            "notbol" | "noteol" | "notempty" | "notempty_atstart" | "global" | "report_errors" => {
                result.unique_exec = true
            }
            _ => (),
        }
        Ok(())
    })
    .map_err(|_| badopt_error())?;
    Ok(result)
}

fn term_atom_name(term: Term) -> Option<&'static str> {
    global_atoms().text(term.as_atom()?)
}

fn term_number(term: Term) -> Option<i64> {
    term.as_small()
}

fn compile_code(pattern: &[u8], opts: &Options) -> Result<Code, (i32, usize)> {
    let mut error = 0;
    let mut offset = 0;
    // SAFETY: pointers cover the given byte slice; PCRE2 owns the returned code.
    let code = unsafe {
        ar_re_compile(
            pattern.as_ptr(),
            pattern.len(),
            opts.compile,
            opts.newline,
            opts.bsr,
            &mut error,
            &mut offset,
        )
    };
    if code.is_null() {
        Err((error, offset))
    } else {
        Ok(Code(code))
    }
}
// Port of erts/emulator/beam/erl_bif_re.c:803-834 (build_compile_error), OTP-29.1.1.
fn build_compile_error(
    heap: &mut ProcessHeapHandle<'_>,
    err: i32,
    offset: usize,
    run: bool,
) -> Term {
    let mut bytes = [0u8; 120];
    // SAFETY: `bytes` is writable for its full length.
    let len = unsafe { ar_re_error_message(err, bytes.as_mut_ptr(), bytes.len()) };
    let mut builder = TermBuilder::new(heap);
    let message = if len < 0 {
        let fallback = format!("Unknown error ({err})");
        builder.bytes_to_list(fallback.as_bytes())
    } else {
        builder.bytes_to_list(&bytes[..len as usize])
    };
    let offset_term = builder.int_from_u64(offset as u64);
    let detail = builder.tuple2(message, offset_term);
    let body = if run {
        builder.tuple2(Term::atom(atoms::COMPILE), detail)
    } else {
        detail
    };
    builder.tuple2(Term::atom(atoms::ERROR), body)
}

// Port of erts/emulator/beam/erl_bif_re.c:645-701 (build_compile_export), OTP-29.1.1.
fn build_compile_export(
    heap: &mut ProcessHeapHandle<'_>,
    pattern: &[u8],
    original_options: Term,
    opts: &Options,
    code: &Code,
) -> Result<Term, TermError> {
    let bytes = code.serialize()?;
    let checksum = crc32(&bytes);
    let mut header = [0u8; 14];
    header[..8].copy_from_slice(b"re-PCRE2");
    header[8..12].copy_from_slice(&checksum.to_be_bytes());
    header[12] = 1;
    header[13] = u8::from(opts.unicode);
    let mut builder = TermBuilder::new(heap);
    let hdr_bin = builder.binary(&header);
    let regex_bin = builder.binary(pattern);
    let encode_bin = builder.binary(&bytes);
    let exported = builder.tuple5(
        Term::atom(atoms::RE_EXPORTED_PATTERN),
        hdr_bin,
        regex_bin,
        original_options,
        encode_bin,
    );
    Ok(builder.tuple2(Term::atom(atoms::OK), exported))
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for b in bytes {
        crc ^= u32::from(*b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (0u32.wrapping_sub(crc & 1)));
        }
    }
    !crc
}

// Port of erts/emulator/beam/erl_bif_re.c:842-848 (re_version_0), OTP-29.1.1.
pub fn version(heap: &mut ProcessHeapHandle<'_>) -> Result<Term, TermError> {
    let mut bytes = [0u8; 32];
    // SAFETY: PCRE2 writes a version string shorter than this buffer.
    let size = unsafe { ar_re_version(bytes.as_mut_ptr()) };
    let len = usize::try_from(size.saturating_sub(1))
        .unwrap_or(0)
        .min(bytes.len());
    Ok(TermBuilder::new(heap).binary(&bytes[..len]))
}

pub fn compile(
    heap: &mut ProcessHeapHandle<'_>,
    args: &[Term],
    options: Options,
) -> Result<Term, TermError> {
    compile_magic(heap, args, options)
}

// Port of erts/emulator/beam/erl_bif_re.c:1920-2013 (re_inspect_2), OTP-29.1.1.
pub fn inspect(heap: &mut ProcessHeapHandle<'_>, args: &[Term]) -> Result<Term, TermError> {
    if args.len() != 2 {
        return Err(TermError::BadArg);
    }
    let Some(compiled) = magic_code(args[0])? else {
        return Err(TermError::BadArg);
    };
    if args[1] != Term::atom(atoms::NAMELIST) {
        return Err(TermError::BadArg);
    }
    let code = std::mem::ManuallyDrop::new(Code(compiled.code as *mut c_void));
    let mut names = code
        .names()
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    names.dedup();
    let mut builder = TermBuilder::new(heap);
    let name_terms = names
        .iter()
        .map(|name| builder.binary(name))
        .collect::<Vec<_>>();
    let list = builder.list_from_slice(&name_terms);
    Ok(builder.tuple2(Term::atom(atoms::NAMELIST), list))
}

// Port of erts/emulator/beam/erl_bif_re.c:704-796 (re_import_1), OTP-29.1.1.
pub fn import(heap: &mut ProcessHeapHandle<'_>, args: &[Term]) -> Result<Term, TermError> {
    if args.len() != 1 {
        return Err(TermError::BadArg);
    }
    let arg = args[0];
    if arinsal_term::erl_term::tuple_arity(arg) != Some(5) {
        return Err(TermError::BadArg);
    }
    let tag = arinsal_term::erl_term::tuple_element(arg, 0).ok_or(TermError::BadArg)?;
    if tag != Term::atom(atoms::RE_EXPORTED_PATTERN) {
        return Err(TermError::BadArg);
    }
    let header_term = arinsal_term::erl_term::tuple_element(arg, 1).ok_or(TermError::BadArg)?;
    let orig_bin_term = arinsal_term::erl_term::tuple_element(arg, 2).ok_or(TermError::BadArg)?;
    let orig_opts_term = arinsal_term::erl_term::tuple_element(arg, 3).ok_or(TermError::BadArg)?;
    let encoded_term = arinsal_term::erl_term::tuple_element(arg, 4).ok_or(TermError::BadArg)?;

    let (enc_ver, checksum, header_unicode) = with_aligned_binary_bytes(header_term, |header| {
        if header.len() < 14 || &header[..8] != b"re-PCRE2" {
            return Err(TermError::BadArg);
        }
        let checksum = u32::from_be_bytes(header[8..12].try_into().unwrap());
        Ok((header[12], checksum, header[13] != 0))
    })?;

    let decode_rc = if enc_ver == 1 {
        let mut code = ptr::null_mut();
        let rc = with_aligned_binary_bytes(encoded_term, |bytes| {
            if bytes.len() < 32 || crc32(bytes) != checksum {
                return Err(TermError::BadArg);
            }
            // SAFETY: CRC and header identify a serialized PCRE2 pattern.
            Ok(unsafe { ar_re_deserialize(bytes.as_ptr(), bytes.len(), &mut code) })
        })?;
        if rc == 1 && !code.is_null() {
            return Ok(build_compile_result(
                heap,
                Code(code),
                header_unicode,
                false,
            ));
        }
        rc
    } else {
        -32
    };

    if decode_rc != -32 && decode_rc != -31 {
        return Err(TermError::BadArg);
    }
    let opts = parse_options_term(orig_opts_term)?;
    if opts.unique_exec {
        return Err(TermError::BadArg);
    }
    let code = with_aligned_binary_bytes(orig_bin_term, |pattern| {
        compile_code(pattern, &opts).map_err(|_| TermError::BadArg)
    })?;
    Ok(build_compile_result(heap, code, opts.unicode, false))
}

/// Whether `re:compile` must `BIF_TRAP2` to `re:ucompile/2`.
///
/// Port of erts/emulator/beam/erl_bif_re.c (re_compile: parse_options, then
/// `unicode && !is_bitstring`), OTP-29.1.1.
pub fn compile_traps_to_ucompile(re_arg: Term, opts: &Options) -> Result<bool, TermError> {
    if opts.unique_exec {
        return Err(badopt_error());
    }
    Ok(opts.unicode && re_arg.classify() != TermKind::Bitstring)
}

struct CompiledCode {
    code: usize,
    capture_count: u32,
    unicode: bool,
    owner: MagicBin,
}

// Port of erts/emulator/beam/erl_bif_re.c:1568-1592 (precompiled pattern validation), OTP-29.1.1.
fn magic_code(term: Term) -> Result<Option<CompiledCode>, TermError> {
    if arinsal_term::erl_term::tuple_arity(term) != Some(5) {
        return Ok(None);
    }
    if term_atom_name(arinsal_term::erl_term::tuple_element(term, 0).ok_or(TermError::BadArg)?)
        != Some("re_pattern")
    {
        return Ok(None);
    }
    let capture_count = arinsal_term::erl_term::tuple_element(term, 1)
        .ok_or(TermError::BadArg)?
        .as_small()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or(TermError::BadArg)?;
    let unicode = arinsal_term::erl_term::tuple_element(term, 2)
        .ok_or(TermError::BadArg)?
        .as_small()
        .ok_or(TermError::BadArg)?
        != 0;
    if arinsal_term::erl_term::tuple_element(term, 3)
        .ok_or(TermError::BadArg)?
        .as_small()
        .is_none()
    {
        return Err(TermError::BadArg);
    }
    let reference = arinsal_term::erl_term::tuple_element(term, 4).ok_or(TermError::BadArg)?;
    let Some(owner) = reference.magic_owner() else {
        return Ok(None);
    };
    let Some(handle) = owner.downcast_ref::<RegexHandle>() else {
        return Ok(None);
    };
    Ok(Some(CompiledCode {
        code: handle.0,
        capture_count,
        unicode,
        owner,
    }))
}

struct RegexHandle(usize);
// erl_bif_re.c: the compiled regex magic binary's destructor.
arinsal_term::magic_payload!(RegexHandle => regex_magic_destructor);

impl Drop for RegexHandle {
    fn drop(&mut self) {
        drop(Code(self.0 as *mut c_void));
    }
}

// Port of erts/emulator/beam/erl_bif_re.c:544-574 and :582-615 (compile and build_compile_result), OTP-29.1.1.
fn compile_magic(
    heap: &mut ProcessHeapHandle<'_>,
    args: &[Term],
    opts: Options,
) -> Result<Term, TermError> {
    let options_arg = args.get(1).copied().unwrap_or(Term::NIL);
    if opts.unique_exec {
        return Err(badopt_error());
    }
    let (pattern, result) = if opts.export || args[0].classify() != TermKind::Bitstring {
        let pattern = if opts.unicode && args[0].classify() == TermKind::List {
            term_iodata_unicode(args[0])?
        } else {
            term_iodata(args[0])?
        };
        let result = compile_code(&pattern, &opts);
        (Some(pattern), result)
    } else {
        let result =
            with_aligned_binary_bytes(args[0], |pattern| Ok(compile_code(pattern, &opts)))?;
        (None, result)
    };
    let code = match result {
        Ok(code) => code,
        Err((error, offset)) => return Ok(build_compile_error(heap, error, offset, false)),
    };
    if opts.export {
        let pattern = pattern.as_deref().ok_or(TermError::BadArg)?;
        return build_compile_export(heap, pattern, options_arg, &opts, &code);
    }
    Ok(build_compile_result(heap, code, opts.unicode, true))
}

// Port of erts/emulator/beam/erl_bif_re.c:582-615 (build_compile_result), OTP-29.1.1.
fn build_compile_result(
    heap: &mut ProcessHeapHandle<'_>,
    code: Code,
    unicode: bool,
    with_ok: bool,
) -> Term {
    let captures = code.info(INFO_CAPTURES);
    let newline = code.info(INFO_NEWLINE);
    let use_crlf = matches!(newline, 3..=5);
    // Port of erts/emulator/beam/erl_bif_re.c (struct regex_magic_indirect): one code pointer.
    let owner = MagicBin::with_erts_payload_size_and_refn(
        RegexHandle(code.into_raw()),
        8,
        arinsal_erts_process::unique::next_ref_words(),
    );
    let mut builder = TermBuilder::new(heap);
    let magic_ref = builder.magic_ref(owner);
    let compiled = builder.tuple5(
        Term::atom(atoms::RE_PATTERN),
        Term::small(i64::from(captures)).expect("PCRE2 capture count fits in small"),
        Term::small(i64::from(unicode)).expect("bool fits in small"),
        Term::small(i64::from(use_crlf)).expect("bool fits in small"),
        magic_ref,
    );
    if with_ok {
        builder.tuple2(Term::atom(atoms::OK), compiled)
    } else {
        compiled
    }
}

#[derive(Clone)]
enum Selection {
    All,
    AllButFirst,
    None,
    Specific(Vec<CaptureKey>),
}
#[derive(Clone)]
enum CaptureKey {
    Number(i32),
    Name(Vec<u8>),
}
// Port of erts/emulator/beam/erl_bif_re.c:1310-1490 (build_capture), OTP-29.1.1.
fn selection(
    code: &Code,
    spec: Option<&(Term, CaptureType)>,
) -> Result<(Selection, CaptureType), TermError> {
    let Some((value, kind)) = spec else {
        return Ok((Selection::All, CaptureType::Index));
    };
    let chosen = selection_term(code, *value)?;
    Ok((chosen, *kind))
}

fn selection_term(code: &Code, value: Term) -> Result<Selection, TermError> {
    let chosen = match term_atom_name(value) {
        Some("all") => Selection::All,
        Some("all_but_first") => Selection::AllButFirst,
        Some("first") => Selection::Specific(vec![CaptureKey::Number(0)]),
        Some("none") => Selection::None,
        Some("all_names") => all_names_selection(code),
        Some(_) => return Err(TermError::BadArg),
        None => {
            let mut keys = Vec::new();
            arinsal_term::erl_term::for_each_list_term(value, |item| {
                if let Some(number) = term_number(item) {
                    keys.push(CaptureKey::Number(
                        i32::try_from(number).map_err(|_| TermError::BadArg)?,
                    ));
                } else if let Some(name) = term_atom_name(item) {
                    keys.push(CaptureKey::Name(name.as_bytes().to_vec()));
                } else {
                    keys.push(CaptureKey::Name(term_iodata(item)?));
                }
                Ok(())
            })
            .map_err(|error| match error {
                arinsal_term::erl_term::ListWalkError::Improper => TermError::BadArg,
                arinsal_term::erl_term::ListWalkError::Visit(error) => error,
            })?;
            if keys.is_empty() {
                Selection::None
            } else {
                Selection::Specific(keys)
            }
        }
    };
    Ok(chosen)
}

fn all_names_selection(code: &Code) -> Selection {
    let mut names = code
        .names()
        .into_iter()
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
    names.dedup();
    if names.is_empty() {
        Selection::None
    } else {
        Selection::Specific(names.into_iter().map(CaptureKey::Name).collect())
    }
}
fn selected_key(
    code: &Code,
    key: &CaptureKey,
    capture_count: usize,
    ovector: &[usize],
) -> Option<usize> {
    match key {
        CaptureKey::Number(n) => usize::try_from(*n).ok(),
        CaptureKey::Name(name) => {
            let mut zname = name.clone();
            zname.push(0);
            // SAFETY: `zname` is NUL-terminated and `code` is live.
            let idx = unsafe { ar_re_capture_name(code.0, zname.as_ptr()) };
            if idx >= 0 {
                return Some(idx as usize);
            }
            let mut first = ptr::null();
            let mut last = ptr::null();
            // SAFETY: PCRE2 writes valid name table pointers for this code.
            let size =
                unsafe { ar_re_capture_name_range(code.0, zname.as_ptr(), &mut first, &mut last) };
            if size <= 0 || first.is_null() {
                return None;
            }
            let count = (last as usize - first as usize) / size as usize + 1;
            for i in 0..count {
                // SAFETY: name-table scan returned this inclusive range and stride.
                let entry = unsafe { std::slice::from_raw_parts(first.add(i * size as usize), 2) };
                let index = (usize::from(entry[0]) << 8) | usize::from(entry[1]);
                if index < capture_count && ovector[index * 2] != UNSET {
                    return Some(index);
                }
            }
            None
        }
    }
}

fn for_each_selected_index(
    code: &Code,
    selection: &Selection,
    capture_count: usize,
    ovector: &[usize],
    mut visit: impl FnMut(Option<usize>) -> Result<(), TermError>,
) -> Result<(), TermError> {
    match selection {
        Selection::None => Ok(()),
        Selection::All => (0..capture_count).try_for_each(|index| visit(Some(index))),
        Selection::AllButFirst => (1..capture_count).try_for_each(|index| visit(Some(index))),
        Selection::Specific(keys) => keys
            .iter()
            .try_for_each(|key| visit(selected_key(code, key, capture_count, ovector))),
    }
}

fn selected_indices(
    code: &Code,
    selection: &Selection,
    rc: i32,
    ovector: &[usize],
) -> Vec<Option<usize>> {
    let mut indexes = Vec::new();
    for_each_selected_index(code, selection, rc as usize, ovector, |index| {
        indexes.push(index);
        Ok(())
    })
    .expect("collecting selected capture indexes cannot fail");
    indexes
}
enum MatchFailure {
    Badarg,
    Limit(Atom),
}
enum Subject {
    Bytes(Vec<u8>),
    Binary {
        data: usize,
        len: usize,
        _owner: BinaryOwner,
    },
}

struct RunSubject {
    prepared: Option<Subject>,
    original: Option<Term>,
}

impl Subject {
    fn as_ptr(&self) -> *const u8 {
        match self {
            Self::Bytes(bytes) => bytes.as_ptr(),
            Self::Binary { data, .. } => *data as *const u8,
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Bytes(bytes) => bytes.len(),
            Self::Binary { len, .. } => *len,
        }
    }

    fn as_slice(&self) -> Option<&[u8]> {
        match self {
            Self::Bytes(bytes) => Some(bytes),
            Self::Binary { .. } => None,
        }
    }
}

// Port of erts/emulator/beam/erl_bif_re.c:1660-1687 (pin bitstring subjects), OTP-29.1.1.
fn prepared_subject(term: Term) -> Result<Option<Subject>, TermError> {
    if term.classify() != TermKind::Bitstring {
        return Ok(None);
    }
    let owner = arinsal_term::binary_owner(term);
    Ok(with_binary_bytes(term, |view| {
        if !view.start_bit().is_multiple_of(8) || !view.bit_len().is_multiple_of(8) {
            return None;
        }
        let start = view.start_bit() / 8;
        let len = view.bit_len() / 8;
        let end = start.checked_add(len)?;
        let bytes = view.bytes().get(start..end)?;
        if view.is_off_heap()
            && len > 64
            && let Some(owner) = owner
        {
            return Some(Subject::Binary {
                data: bytes.as_ptr() as usize,
                len,
                _owner: owner,
            });
        }
        Some(Subject::Bytes(bytes.to_vec()))
    })
    .flatten())
}

// Port of lib/stdlib/src/re.erl:1887-1915 (forward/forward2), OTP-29.1.1.
fn subject_byte_at(state: &RunState, subject: Option<Term>, index: usize) -> Option<u8> {
    if let Some(bytes) = state.subject.as_slice() {
        return bytes.get(index).copied();
    }
    let subject = subject?;
    with_binary_bytes(subject, |view| {
        if !view.start_bit().is_multiple_of(8)
            || !view.bit_len().is_multiple_of(8)
            || index >= view.bit_len() / 8
        {
            return None;
        }
        view.bytes().get(view.start_bit() / 8 + index).copied()
    })
    .flatten()
}

/// A match that ran out of its loop budget, with everything needed to continue it.
///
/// Port of erts/emulator/beam/erl_bif_re.c:1660-1680 (`RestartContext`), OTP-29.1.1. The
/// compiled code, subject storage and PCRE2 match state are retained here; addresses are plain
/// integers so the state can sit in a magic reference.
struct RunState {
    code: usize,
    code_owner: Option<MagicBin>,
    capture_count: usize,
    subject: Subject,
    session: MatchSession,
    matched: bool,
    match_rc: i32,
    ovector: Vec<usize>,
    unicode: bool,
    selection: Selection,
    capture_type: CaptureType,
    flags: u32,
    offset: usize,
    matches: Vec<Vec<Option<(usize, usize)>>>,
    suppress_duplicate: Option<(usize, usize)>,
    phase: Phase,
    /// The call's options, kept so a resumed run needs none of its arguments, as erts' trap
    /// export is called with the restart state in place of the options.
    opts: Options,
}
#[derive(Clone, Copy)]
enum Phase {
    /// The next match starts at `offset`.
    Main,
    /// An empty match at `start` is retried anchored and non-empty (`PCRE2_NOTEMPTY_ATSTART`).
    Retry { start: usize },
}
impl RunState {
    fn code(&self) -> std::mem::ManuallyDrop<Code> {
        std::mem::ManuallyDrop::new(Code(self.code as *mut c_void))
    }

    // Port of erts/emulator/beam/erl_bif_re.c:1732-1739, OTP-29.1.1.
    fn rebind_restart(&mut self) {
        if self.session.data != 0 {
            ffi_match(
                self.code,
                self.subject.as_ptr(),
                self.subject.len(),
                self.offset,
                self.flags,
                (self.opts.match_limit, self.opts.depth_limit),
                &mut self.ovector,
                (self.capture_count + 1) as u32,
                0,
                &mut self.session,
                2,
            );
        }
    }
}
impl Drop for RunState {
    fn drop(&mut self) {
        if self.session.data != 0 {
            let mut ovector = [0usize; 0];
            ffi_match(
                self.code,
                ptr::null(),
                0,
                0,
                0,
                (-1, -1),
                &mut ovector,
                0,
                0,
                &mut self.session,
                1,
            );
        }
        if self.code_owner.is_none() && self.code != 0 {
            drop(Code(self.code as *mut c_void));
        }
    }
}

/// The only call into the PCRE2 matcher. `session` is the unfinished match state, zero when
/// there is none; mode 1 frees it and mode 2 rebinds its restart-data pointer after a move.
#[allow(clippy::too_many_arguments)]
fn ffi_match(
    code: usize,
    subject: *const u8,
    subject_len: usize,
    offset: usize,
    flags: u32,
    limits: (i32, i32),
    ovector: &mut [usize],
    count: u32,
    budget: i32,
    session: &mut MatchSession,
    mode: i32,
) -> MatchResult {
    // SAFETY: `subject` is backed by the live Subject held in RunState, and `ovector` is writable;
    // `code` is live and, while the inline restart context is set, code and subject are the
    // original inputs. The bridge's session layout matches this stack or trapped state.
    unsafe {
        ar_re_match(
            code as *const c_void,
            subject,
            subject_len,
            offset,
            flags,
            limits.0,
            limits.1,
            ovector.as_mut_ptr(),
            count,
            budget,
            session,
            mode,
        )
    }
}

enum Slice {
    Done(Option<i32>),
    Yield,
}
/// Runs or resumes one `pcre2_match`, for at most `budget` loops.
fn match_slice(
    state: &mut RunState,
    offset: usize,
    flags: u32,
    opts: &Options,
    budget: i32,
    loops: &mut u64,
) -> Result<Slice, MatchFailure> {
    let count = state.capture_count + 1;
    let result = ffi_match(
        state.code,
        state.subject.as_ptr(),
        state.subject.len(),
        offset,
        flags,
        (opts.match_limit, opts.depth_limit),
        &mut state.ovector,
        count as u32,
        budget,
        &mut state.session,
        0,
    );
    *loops += result.loops_consumed;
    match result.rc {
        PCRE2_ERROR_LOOP_LIMIT => Ok(Slice::Yield),
        rc if rc > 0 => Ok(Slice::Done(Some(rc))),
        -1 | -52 | -63 => Ok(Slice::Done(None)),
        -47 if opts.report_errors => Err(MatchFailure::Limit(atoms::MATCH_LIMIT)),
        -53 if opts.report_errors => Err(MatchFailure::Limit(atoms::MATCH_LIMIT_RECURSION)),
        -47 | -53 => Ok(Slice::Done(None)),
        _ => Err(MatchFailure::Badarg),
    }
}
const PCRE2_ERROR_LOOP_LIMIT: i32 = -76;

/// What a finished match slice produced.
enum ExecOutcome {
    Match,
    NoMatch,
    Limit(Atom),
}

/// What a slice of a run produced.
enum Step {
    Done(ExecOutcome),
    Yield,
}

/// Port of lib/stdlib/src/re.erl:1823-1906 (do_grun/loopexec), OTP-29.1.1, as a state machine
/// that can stop in the middle of any match and continue later.
fn advance(
    state: &mut RunState,
    subject: Option<Term>,
    budget: i32,
    loops: &mut u64,
) -> Result<Step, TermError> {
    // The options live in the state; the matcher borrows the state mutably.
    let opts = std::mem::take(&mut state.opts);
    let result = advance_with(state, subject, &opts, budget, loops);
    state.opts = opts;
    result
}

fn advance_with(
    state: &mut RunState,
    subject: Option<Term>,
    opts: &Options,
    budget: i32,
    loops: &mut u64,
) -> Result<Step, TermError> {
    loop {
        match state.phase {
            Phase::Main => {
                if state.offset > state.subject.len() {
                    break;
                }
                let found = match match_slice(state, state.offset, state.flags, opts, budget, loops)
                {
                    Ok(Slice::Yield) => return Ok(Step::Yield),
                    Ok(Slice::Done(found)) => found,
                    Err(MatchFailure::Limit(reason)) => {
                        return Ok(Step::Done(ExecOutcome::Limit(reason)));
                    }
                    Err(MatchFailure::Badarg) => return Err(TermError::BadArg),
                };
                let Some(rc) = found else {
                    break;
                };
                let start = state.ovector[0];
                let end = state.ovector[1];
                let duplicate = state.suppress_duplicate.take() == Some((start, end));
                if !duplicate {
                    state.matched = true;
                    state.match_rc = rc;
                    if opts.global && !matches!(state.selection, Selection::None) {
                        push_match(
                            &mut state.matches,
                            state.code,
                            &state.selection,
                            rc,
                            &state.ovector,
                        );
                    }
                }
                if !opts.global {
                    break;
                }
                if end > start {
                    state.offset = end;
                    state.flags |= NO_UTF_CHECK;
                } else {
                    state.phase = Phase::Retry { start };
                }
            }
            Phase::Retry { start } => {
                let retry = match match_slice(
                    state,
                    state.offset,
                    state.flags | ANCHORED | 8,
                    opts,
                    budget,
                    loops,
                ) {
                    Ok(Slice::Yield) => return Ok(Step::Yield),
                    Ok(Slice::Done(found)) => found,
                    Err(MatchFailure::Limit(reason)) => {
                        return Ok(Step::Done(ExecOutcome::Limit(reason)));
                    }
                    Err(MatchFailure::Badarg) => return Err(TermError::BadArg),
                };
                if let Some(retry_rc) = retry
                    && (state.ovector[0], state.ovector[1]) != (start, start)
                {
                    // PCRE2's NOTEMPTY_ATSTART rejects an empty engine match. `\\K` may still
                    // reset the returned start to its end, so the ovector can be empty here.
                    state.matched = true;
                    state.match_rc = retry_rc;
                    if opts.global && !matches!(state.selection, Selection::None) {
                        push_match(
                            &mut state.matches,
                            state.code,
                            &state.selection,
                            retry_rc,
                            &state.ovector,
                        );
                    }
                    state.offset = state.ovector[1];
                    state.flags |= NO_UTF_CHECK;
                    state.phase = Phase::Main;
                    continue;
                }
                if start >= state.subject.len() {
                    break;
                }
                if state.offset != start {
                    state.offset = start;
                    state.flags |= NO_UTF_CHECK;
                    state.suppress_duplicate = Some((start, start));
                    state.phase = Phase::Main;
                    continue;
                }
                let step = if state.unicode {
                    let b = subject_byte_at(state, subject, start).unwrap_or(0);
                    if b & 0xe0 == 0xc0 {
                        2
                    } else if b & 0xf0 == 0xe0 {
                        3
                    } else if b & 0xf8 == 0xf0 {
                        4
                    } else {
                        1
                    }
                } else if matches!(state.code().info(INFO_NEWLINE), 3..=5)
                    && subject_byte_at(state, subject, start) == Some(b'\r')
                    && subject_byte_at(state, subject, start + 1) == Some(b'\n')
                {
                    2
                } else {
                    1
                };
                state.offset = start + step;
                state.flags |= NO_UTF_CHECK;
                state.phase = Phase::Main;
            }
        }
    }
    Ok(Step::Done(if !state.matched {
        ExecOutcome::NoMatch
    } else {
        ExecOutcome::Match
    }))
}

fn push_match(
    matches: &mut Vec<Vec<Option<(usize, usize)>>>,
    code: usize,
    selection: &Selection,
    rc: i32,
    ovector: &[usize],
) {
    let code = std::mem::ManuallyDrop::new(Code(code as *mut c_void));
    let indexes = selected_indices(&code, selection, rc, ovector);
    let ranges = indexes
        .into_iter()
        .map(|index| {
            index
                .filter(|i| *i < rc as usize && ovector[*i * 2] != UNSET)
                .map(|i| (ovector[i * 2], ovector[i * 2 + 1] - ovector[i * 2]))
        })
        .collect();
    matches.push(ranges);
}

/// Where a `re:run`/`re:internal_run` call stands after one slice.
pub enum Progress {
    /// The finished result.
    Done(Term),
    /// The loop budget ran out; resume with this magic reference.
    Yield(Term),
}

/// The result of preparing the `re:grun/3` continuation for a global run.
pub enum GlobalRun {
    /// The pattern failed to compile with `report_errors`, which returns immediately.
    Return(Term),
    /// Unicode inputs require the `re:urun/3` conversion export first.
    UnicodeTrap,
    /// The compiled pattern and options tuple passed to `re:grun/3`.
    Trap { pattern: Term, options: Term },
}

/// Whether a run continues in PCRE2 or traps to `re:grun/3`.
pub enum RunDispatch {
    /// A regular run slice and its PCRE2 loop count.
    Run { progress: Progress, loops: u64 },
    /// The global run's result or export trap.
    Global(GlobalRun),
}

/// Prepare the `re:grun/3` export trap for a global `re:run` call.
// Port of erts/emulator/beam/erl_bif_re.c:1542-1603 (global branches of re_run), OTP-29.1.1.
fn prepare_global_run(
    heap: &mut ProcessHeapHandle<'_>,
    name: &str,
    args: &[Term],
    opts: &Options,
) -> Result<GlobalRun, TermError> {
    let options_term = args.get(2).copied().unwrap_or(Term::NIL);
    if opts.export {
        return Err(badopt_error());
    }

    if name == "internal_run" {
        match args.get(3).and_then(|first| term_atom_name(*first)) {
            Some("true" | "false") => (),
            _ => return Err(TermError::BadArg),
        }
    }

    let subject = *args.first().ok_or(TermError::BadArg)?;
    let pattern_term = *args.get(1).ok_or(TermError::BadArg)?;
    let precompiled = arinsal_term::erl_term::tuple_arity(pattern_term) == Some(5);
    let (pattern, trap_options) = if precompiled {
        if opts.unique_compile {
            return Err(TermError::BadArg);
        }
        let Some(compiled) = magic_code(pattern_term)? else {
            return Err(TermError::BadArg);
        };
        if compiled.unicode && subject.classify() != TermKind::Bitstring {
            return Ok(GlobalRun::UnicodeTrap);
        }
        let code = std::mem::ManuallyDrop::new(Code(compiled.code as *mut c_void));
        if opts.newline != 0 && opts.newline != code.info(INFO_NEWLINE) {
            return Err(TermError::BadArg);
        }
        if opts.bsr != 0 && opts.bsr != code.info(INFO_BSR) {
            return Err(TermError::BadArg);
        }
        let options = TermBuilder::new(heap).tuple2(options_term, Term::atom(atoms::FALSE));
        (pattern_term, options)
    } else {
        if opts.unicode
            && (subject.classify() != TermKind::Bitstring
                || pattern_term.classify() != TermKind::Bitstring)
        {
            return Ok(GlobalRun::UnicodeTrap);
        }
        let pattern_bytes = term_iodata(pattern_term)?;
        let code = match compile_code(&pattern_bytes, opts) {
            Ok(code) => code,
            Err((error, offset)) if opts.report_errors => {
                let value = build_compile_error(heap, error, offset, true);
                return Ok(GlobalRun::Return(value));
            }
            Err(_) => return Err(TermError::BadArg),
        };
        let compiled = build_compile_result(heap, code, opts.unicode, false);
        let need_clean = Term::atom(if opts.unique_compile {
            atoms::TRUE
        } else {
            atoms::FALSE
        });
        let options = TermBuilder::new(heap).tuple3(options_term, need_clean, pattern_term);
        (compiled, options)
    };

    Ok(GlobalRun::Trap {
        pattern,
        options: trap_options,
    })
}

/// PCRE2 loops available in one BIF slice.
///
/// Port of the `MIN(reds_initial * LOOP_FACTOR, max_loop_limit)` in `re_run` and
/// `re_exec_trap`, `erts/emulator/beam/erl_bif_re.c`, OTP-29.1.1.
#[inline]
pub fn loop_limit_for_reductions(reds_initial: i32) -> i32 {
    let reductions_limit = reds_initial.saturating_mul(LOOP_FACTOR);
    reductions_limit.min(max_loop_limit().min(i32::MAX as u64) as i32)
}

/// Loops PCRE2 runs per reduction (`LOOP_FACTOR`, erl_bif_re.c:42).
pub const LOOP_FACTOR: i32 = 16;

/// Runs `re:run/2,3` or `re:internal_run/4` for at most `loop_budget` PCRE2 loops. `state` is
/// the unfinished run of an earlier slice, with the call's original arguments. Gives the
/// progress and the loops used.
///
/// Port of erts/emulator/beam/erl_bif_re.c:1495-1795 (re_run) and :1841-1900 (re_exec_trap),
/// OTP-29.1.1.
pub fn run_slice(
    heap: &mut ProcessHeapHandle<'_>,
    name: &str,
    args: &[Term],
    state: Option<Term>,
    loop_budget: i32,
) -> Result<(Progress, u64), TermError> {
    run_slice_inner(heap, name, args, state, loop_budget, None)
}

/// Run one slice, or prepare the OTP `re:grun/3` continuation for a global call.
///
/// Port of erts/emulator/beam/erl_bif_re.c:1542-1603 (global branches of re_run), OTP-29.1.1.
pub fn run_slice_or_global(
    heap: &mut ProcessHeapHandle<'_>,
    name: &str,
    args: &[Term],
    state: Option<Term>,
    loop_budget: i32,
    initial_options: Option<Options>,
) -> Result<RunDispatch, TermError> {
    let Some(state) = state else {
        let opts = initial_options.ok_or(TermError::BadArg)?;
        if opts.global {
            return Ok(RunDispatch::Global(prepare_global_run(
                heap, name, args, &opts,
            )?));
        }
        let (progress, loops) = run_slice_inner(heap, name, args, None, loop_budget, Some(opts))?;
        return Ok(RunDispatch::Run { progress, loops });
    };
    let (progress, loops) = run_slice_inner(heap, name, args, Some(state), loop_budget, None)?;
    Ok(RunDispatch::Run { progress, loops })
}

fn run_slice_inner(
    heap: &mut ProcessHeapHandle<'_>,
    name: &str,
    args: &[Term],
    state: Option<Term>,
    loop_budget: i32,
    initial_options: Option<Options>,
) -> Result<(Progress, u64), TermError> {
    if let Some(restart) = state {
        // Port of erts/emulator/beam/erl_bif_re.c (re_match_trap), OTP-29.1.1.
        return restart
            .with_magic_payload_mut::<RestartContext, _>(|slot| {
                let state = slot.0.as_mut().ok_or(TermError::BadArg)?;
                let result = execute_slice(heap, state, args.first().copied(), loop_budget);
                match result {
                    Ok((None, loops)) => Ok((Progress::Yield(restart), loops)),
                    result => {
                        // cleanup_restart_context releases the PCRE2 state at completion.
                        slot.0 = None;
                        result.map(|(term, loops)| {
                            (Progress::Done(term.expect("finished run")), loops)
                        })
                    }
                }
            })
            .ok_or(TermError::BadArg)?;
    }

    let first = match (name, args.len()) {
        ("run", 2 | 3) => true,
        ("internal_run", 4) => match args[3] {
            t if t == Term::atom(atoms::TRUE) => true,
            t if t == Term::atom(atoms::FALSE) => false,
            _ => return Err(TermError::BadArg),
        },
        _ => return Err(TermError::BadArg),
    };
    let parsed_options = match initial_options {
        Some(options) => options,
        None => parse_options_term(args.get(2).copied().unwrap_or(Term::NIL))?,
    };
    let subject_term = args[0];
    let pattern_term = args[1];
    let compiled = magic_code(pattern_term)?;
    let subject = prepared_subject(subject_term)?;
    run_new_slice(
        heap,
        subject_term,
        pattern_term,
        first,
        loop_budget,
        compiled,
        parsed_options,
        RunSubject {
            prepared: subject,
            original: Some(subject_term),
        },
    )
}

fn execute_slice(
    heap: &mut ProcessHeapHandle<'_>,
    state: &mut RunState,
    subject: Option<Term>,
    budget: i32,
) -> Result<(Option<Term>, u64), TermError> {
    let mut loops = 0;
    let Step::Done(outcome) = advance(state, subject, budget, &mut loops)? else {
        return Ok((None, loops));
    };
    let term = match outcome {
        ExecOutcome::Match => build_exec_return(state, subject, heap)?,
        ExecOutcome::NoMatch => Term::atom(atoms::NOMATCH),
        ExecOutcome::Limit(reason) => {
            TermBuilder::new(heap).tuple2(Term::atom(atoms::ERROR), Term::atom(reason))
        }
    };
    Ok((Some(term), loops))
}

// Port of erts/emulator/beam/erl_bif_re.c:1047-1256 (build_exec_return), OTP-29.1.1.
fn build_exec_return<H: HeapAlloc + ?Sized>(
    state: &RunState,
    subject: Option<Term>,
    heap: &mut H,
) -> Result<Term, TermError> {
    let tag = Term::atom(atoms::MATCH);
    if matches!(state.selection, Selection::None) {
        return Ok(tag);
    }
    let can_reference = subject
        .filter(|term| term.classify() == TermKind::Bitstring)
        .and_then(|term| {
            with_binary_bytes(term, |view| {
                view.is_off_heap()
                    && view.start_bit().is_multiple_of(8)
                    && view.bit_len().is_multiple_of(8)
                    && view.bit_len() > 64 * 8
            })
        })
        .unwrap_or(false);
    let captures = if state.opts.global {
        let mut matches = Vec::with_capacity(state.matches.len());
        for row in &state.matches {
            matches.push(build_capture_row(row, state, subject, can_reference, heap)?);
        }
        TermBuilder::new(&mut *heap).list_from_slice(&matches)
    } else {
        build_capture_current(state, subject, can_reference, heap)?
    };
    Ok(TermBuilder::new(&mut *heap).tuple2(tag, captures))
}

// Port of erts/emulator/beam/erl_bif_re.c:1120-1258 (capture result construction), OTP-29.1.1.
fn build_capture_row<H: HeapAlloc + ?Sized>(
    ranges: &[Option<(usize, usize)>],
    state: &RunState,
    subject: Option<Term>,
    can_reference: bool,
    heap: &mut H,
) -> Result<Term, TermError> {
    let mut captures = Vec::with_capacity(ranges.len());
    for range in ranges.iter().copied() {
        captures.push(build_capture_value(
            range,
            state,
            subject,
            can_reference,
            heap,
        )?);
    }
    Ok(TermBuilder::new(&mut *heap).list_from_slice(&captures))
}

fn build_capture_current<H: HeapAlloc + ?Sized>(
    state: &RunState,
    subject: Option<Term>,
    can_reference: bool,
    heap: &mut H,
) -> Result<Term, TermError> {
    let code = state.code();
    let rc = state.match_rc.max(0) as usize;
    let mut captures = Vec::new();
    for_each_selected_index(&code, &state.selection, rc, &state.ovector, |index| {
        let range = index
            .filter(|index| *index < rc && state.ovector[*index * 2] != UNSET)
            .map(|index| {
                (
                    state.ovector[index * 2],
                    state.ovector[index * 2 + 1] - state.ovector[index * 2],
                )
            });
        captures.push(build_capture_value(
            range,
            state,
            subject,
            can_reference,
            heap,
        )?);
        Ok(())
    })?;
    Ok(TermBuilder::new(&mut *heap).list_from_slice(&captures))
}

fn build_capture_value<H: HeapAlloc + ?Sized>(
    range: Option<(usize, usize)>,
    state: &RunState,
    subject: Option<Term>,
    can_reference: bool,
    heap: &mut H,
) -> Result<Term, TermError> {
    match (state.capture_type, range) {
        (CaptureType::Index, None) => Ok(TermBuilder::new(&mut *heap).tuple2(
            Term::small(-1).expect("-1 fits in small"),
            Term::small(0).expect("0 fits in small"),
        )),
        (CaptureType::Index, Some((start, length))) => {
            let mut builder = TermBuilder::new(&mut *heap);
            let start = builder.int_from_u64(start as u64);
            let length = builder.int_from_u64(length as u64);
            Ok(builder.tuple2(start, length))
        }
        (CaptureType::Binary, None) => Ok(TermBuilder::new(&mut *heap).binary(&[])),
        (CaptureType::Binary, Some((start, length))) if can_reference => {
            let subject = subject.ok_or(TermError::BadArg)?;
            TermBuilder::new(&mut *heap).extracted_sub_binary(subject, start * 8, length * 8)
        }
        (CaptureType::Binary, Some((start, length))) => {
            with_subject_range(state, subject, start, length, |bytes| {
                Ok(TermBuilder::new(&mut *heap).binary(bytes))
            })
        }
        (CaptureType::List, None) => Ok(Term::NIL),
        (CaptureType::List, Some((start, length))) => {
            with_subject_range(state, subject, start, length, |bytes| {
                let capture = if state.unicode {
                    match std::str::from_utf8(bytes) {
                        Ok(text) => build_charlist(text, heap),
                        Err(error) => {
                            let valid = std::str::from_utf8(&bytes[..error.valid_up_to()])
                                .expect("validated UTF-8 prefix");
                            let tag = Term::atom(if error.error_len().is_some() {
                                atoms::ERROR
                            } else {
                                atoms::INCOMPLETE
                            });
                            let valid = build_charlist(valid, heap);
                            let mut builder = TermBuilder::new(&mut *heap);
                            let rest = builder.binary(&bytes[error.valid_up_to()..]);
                            builder.tuple3(tag, valid, rest)
                        }
                    }
                } else {
                    TermBuilder::new(&mut *heap).bytes_to_list(bytes)
                };
                Ok(capture)
            })
        }
    }
}

// Port of erts/emulator/beam/erl_bif_re.c:1140-1225 (read captures from the original subject), OTP-29.1.1.
fn with_subject_range<T>(
    state: &RunState,
    subject: Option<Term>,
    start: usize,
    length: usize,
    f: impl FnOnce(&[u8]) -> Result<T, TermError>,
) -> Result<T, TermError> {
    let end = start.checked_add(length).ok_or(TermError::BadArg)?;
    if let Some(bytes) = state.subject.as_slice() {
        return f(bytes.get(start..end).ok_or(TermError::BadArg)?);
    }
    let subject = subject.ok_or(TermError::BadArg)?;
    with_binary_bytes(subject, |view| {
        if !view.start_bit().is_multiple_of(8)
            || !view.bit_len().is_multiple_of(8)
            || end > view.bit_len() / 8
        {
            return Err(TermError::BadArg);
        }
        let start = (view.start_bit() / 8)
            .checked_add(start)
            .ok_or(TermError::BadArg)?;
        let end = start.checked_add(length).ok_or(TermError::BadArg)?;
        f(view.bytes().get(start..end).ok_or(TermError::BadArg)?)
    })
    .ok_or(TermError::BadArg)?
}

fn build_charlist<H: HeapAlloc + ?Sized>(text: &str, heap: &mut H) -> Term {
    let count = text.chars().count();
    let mut builder = TermBuilder::new(heap);
    builder.reserve_cons_list(count).prepend_exact_with_tail(
        text.chars()
            .rev()
            .map(|ch| Term::small(i64::from(u32::from(ch))).expect("Unicode scalar fits in small")),
        Term::NIL,
    )
}

// Port of erts/emulator/beam/erl_bif_re.c:1495-1795 (re_run), OTP-29.1.1.
#[allow(clippy::too_many_arguments)]
fn run_new_slice(
    heap: &mut ProcessHeapHandle<'_>,
    subject_term: Term,
    pattern_term: Term,
    first: bool,
    loop_budget: i32,
    compiled_code: Option<CompiledCode>,
    opts: Options,
    run_subject: RunSubject,
) -> Result<(Progress, u64), TermError> {
    let RunSubject {
        prepared: prepared_subject,
        original: subject_term_opt,
    } = run_subject;
    let mut state = {
        if opts.export {
            return Err(badopt_error());
        }
        let (code, capture_count, code_owner, unicode) = if let Some(compiled) = compiled_code {
            if opts.unique_compile {
                return Err(TermError::BadArg);
            }
            let CompiledCode {
                code,
                capture_count,
                unicode,
                owner,
            } = compiled;
            let code_info = std::mem::ManuallyDrop::new(Code(code as *mut c_void));
            if opts.newline != 0 && opts.newline != code_info.info(INFO_NEWLINE) {
                return Err(TermError::BadArg);
            }
            if opts.bsr != 0 && opts.bsr != code_info.info(INFO_BSR) {
                return Err(TermError::BadArg);
            }
            (code, capture_count as usize, Some(owner), unicode)
        } else if arinsal_term::erl_term::tuple_arity(pattern_term) == Some(5) {
            return Err(TermError::BadArg);
        } else {
            let pattern = term_iodata_with_unicode(pattern_term, opts.unicode)?;
            match compile_code(&pattern, &opts) {
                Ok(code) => {
                    let capture_count = code.info(INFO_CAPTURES) as usize;
                    (code.into_raw(), capture_count, None, opts.unicode)
                }
                Err((err, pos)) if opts.report_errors => {
                    let term = build_compile_error(heap, err, pos, true);
                    return Ok((Progress::Done(term), 0));
                }
                Err(_) => return Err(TermError::BadArg),
            }
        };
        let subject = match prepared_subject {
            Some(subject) => subject,
            None => match term_iodata_with_unicode(subject_term, unicode) {
                Ok(subject) => Subject::Bytes(subject),
                Err(error) => {
                    if code_owner.is_none() {
                        drop(Code(code as *mut c_void));
                    }
                    return Err(error);
                }
            },
        };
        if opts.offset > subject.len() && !opts.global {
            if code_owner.is_none() {
                drop(Code(code as *mut c_void));
            }
            return Err(TermError::BadArg);
        }
        let code_info = std::mem::ManuallyDrop::new(Code(code as *mut c_void));
        let (selection, capture_type) = match selection(&code_info, opts.capture.as_ref()) {
            Ok(selection) => selection,
            Err(error) => {
                if code_owner.is_none() {
                    drop(Code(code as *mut c_void));
                }
                return Err(error);
            }
        };
        RunState {
            code,
            code_owner,
            capture_count,
            subject,
            suppress_duplicate: None,
            session: MatchSession::default(),
            matched: false,
            match_rc: 0,
            ovector: vec![UNSET; (capture_count + 1) * 2],
            unicode,
            selection,
            capture_type,
            flags: if first {
                opts.match_flags
            } else {
                opts.match_flags | NO_UTF_CHECK
            },
            offset: opts.offset,
            matches: Vec::new(),
            phase: Phase::Main,
            opts,
        }
    };
    let (result, loops) = execute_slice(heap, &mut state, subject_term_opt, loop_budget)?;
    if let Some(term) = result {
        return Ok((Progress::Done(term), loops));
    }
    // Port of erts/emulator/beam/erl_bif_re.c (re_run): rebind PCRE2 after the move into
    // `ERTS_MAGIC_BIN_DATA` and before publishing the reference.
    const ERTS_REGEX_RESTART_CONTEXT_SIZE: usize = 64;
    let context = MagicBin::with_erts_payload_size_and_refn(
        RestartContext(Some(state)),
        ERTS_REGEX_RESTART_CONTEXT_SIZE,
        arinsal_erts_process::unique::next_ref_words(),
    );
    context
        .with_payload_mut::<RestartContext, _>(|slot| {
            slot.0
                .as_mut()
                .expect("live restart context")
                .rebind_restart();
        })
        .expect("regex restart magic binary");
    let restart = TermBuilder::new(heap).magic_ref(context);
    Ok((Progress::Yield(restart), loops))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arinsal_difftest::{CallResult, Error as RefError, RefErl};
    use arinsal_etf::OwnedTerm as O;
    use arinsal_term::{ProcessHeap, from_owned, to_owned};
    use similar_asserts::assert_eq;

    fn test_heap(words: usize) -> ProcessHeap {
        arinsal_difftest::start_test_allocators();
        arinsal_term::init_global_literals();
        arinsal_term::init_atom_table();
        ProcessHeap::with_words(words)
    }

    fn reference() -> Option<&'static RefErl> {
        match RefErl::shared() {
            Ok(r) => Some(r),
            Err(RefError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipping OTP differential: erl or erlc not found");
                None
            }
            Err(e) => panic!("reference failed: {e}"),
        }
    }

    fn run_local(args: &[O]) -> CallResult {
        let mut heap = test_heap(8192);
        let mut alloc = ProcessHeapHandle(&mut heap);
        let terms: Vec<Term> = args
            .iter()
            .map(|arg| from_owned(arg, &mut alloc).expect("test arg"))
            .collect();
        let mut state = None;
        loop {
            match run_slice(
                &mut alloc,
                "run",
                &terms,
                state.take(),
                loop_limit_for_reductions(4_000),
            ) {
                Ok((Progress::Done(value), _)) => {
                    return CallResult::Ok(to_owned(value).expect("convert result"));
                }
                Ok((Progress::Yield(next), _)) => state = Some(next),
                Err(TermError::BadArg) => {
                    return CallResult::Exception {
                        class: "error".into(),
                        reason: O::atom("badarg"),
                        stack_top: None,
                    };
                }
                Err(other) => panic!("unexpected error: {other:?}"),
            }
        }
    }

    #[test]
    fn re_run_capture_types_and_specs_differential() {
        let Some(erl) = reference() else {
            return;
        };

        let small_subject = O::Binary(b"xxab123yy".to_vec());
        let large_subject =
            O::Binary(format!("{}ab123{}", "x".repeat(80), "y".repeat(80)).into_bytes());
        let pattern = O::Binary(b"(?<word>ab)(?<digits>[0-9]+)(?<opt>z)?".to_vec());

        let specs = [
            O::atom("all"),
            O::atom("all_but_first"),
            O::atom("first"),
            O::atom("none"),
            O::atom("all_names"),
            O::list(vec![
                O::atom("word"),
                O::Binary(b"digits".to_vec()),
                O::atom("opt"),
                O::atom("missing"),
            ]),
            O::list(vec![O::Int(0), O::Int(2), O::Int(3), O::Int(9)]),
        ];
        let types = [O::atom("index"), O::atom("list"), O::atom("binary")];

        for subject in [&small_subject, &large_subject] {
            for spec in &specs {
                for ty in &types {
                    let opts = O::list(vec![O::Tuple(vec![
                        O::atom("capture"),
                        spec.clone(),
                        ty.clone(),
                    ])]);
                    let args = [subject.clone(), pattern.clone(), opts];
                    let actual = run_local(&args);
                    let expected = erl.call("re", "run", &args);
                    assert_eq!(
                        actual, expected,
                        "subject={subject:?} spec={spec:?} ty={ty:?}"
                    );
                }
            }
        }

        // Dupnames + named capture resolution across alternatives.
        let dup_pattern = O::Binary(b"(?:(?<k>foo)|(?<k>bar))".to_vec());
        for subject in [b"bar".as_slice(), b"foo".as_slice(), b"baz".as_slice()] {
            for ty in &types {
                let opts = O::list(vec![
                    O::atom("dupnames"),
                    O::Tuple(vec![
                        O::atom("capture"),
                        O::list(vec![O::atom("k")]),
                        ty.clone(),
                    ]),
                ]);
                let args = [O::Binary(subject.to_vec()), dup_pattern.clone(), opts];
                let actual = run_local(&args);
                let expected = erl.call("re", "run", &args);
                assert_eq!(actual, expected, "dupnames subject={subject:?} ty={ty:?}");
            }
        }

        // Unicode subject & pattern with index, binary, and list captures.
        let uni_subject = O::Binary("αβγ-123".as_bytes().to_vec());
        let uni_pattern = O::Binary("(?<greek>\\p{L}+)-(?<num>\\d+)".as_bytes().to_vec());
        for ty in &types {
            let opts = O::list(vec![
                O::atom("unicode"),
                O::Tuple(vec![O::atom("capture"), O::atom("all_names"), ty.clone()]),
            ]);
            let args = [uni_subject.clone(), uni_pattern.clone(), opts];
            let actual = run_local(&args);
            let expected = erl.call("re", "run", &args);
            assert_eq!(actual, expected, "unicode ty={ty:?}");
        }
    }

    #[test]
    fn re_compile_export_import_inspect_and_errors_differential() {
        let Some(erl) = reference() else {
            return;
        };

        // Compile error in both compile/2 and run/3 with report_errors.
        let bad_pattern = O::Binary(b"(unclosed".to_vec());
        {
            let mut heap = test_heap(4096);
            let mut alloc = ProcessHeapHandle(&mut heap);
            let pat = from_owned(&bad_pattern, &mut alloc).unwrap();
            let opts = parse_options_term(Term::NIL).unwrap();
            let compiled = compile(&mut alloc, &[pat, Term::NIL], opts).unwrap();
            let actual = CallResult::Ok(to_owned(compiled).unwrap());
            let expected = erl.call("re", "compile", &[bad_pattern.clone(), O::Nil]);
            assert_eq!(actual, expected);
        }
        {
            let args = [
                O::Binary(b"abc".to_vec()),
                bad_pattern.clone(),
                O::list(vec![O::atom("report_errors")]),
            ];
            assert_eq!(run_local(&args), erl.call("re", "run", &args));
        }

        // Export -> import -> inspect -> run with HAlloc builders.
        let mut heap = test_heap(8192);
        let mut alloc = ProcessHeapHandle(&mut heap);
        let pat_term = from_owned(&O::Binary(b"(?<a>foo)(?<b>bar)".to_vec()), &mut alloc).unwrap();
        let exp_opts_term = from_owned(&O::list(vec![O::atom("export")]), &mut alloc).unwrap();
        let parsed = parse_options_term(exp_opts_term).unwrap();
        let exported_tuple = compile(&mut alloc, &[pat_term, exp_opts_term], parsed).unwrap();
        let exported = arinsal_term::erl_term::tuple_element(exported_tuple, 1).unwrap();
        let imported = import(&mut alloc, &[exported]).unwrap();
        let namelist_atom = Term::atom(atoms::NAMELIST);
        let inspected = inspect(&mut alloc, &[imported, namelist_atom]).unwrap();
        assert_eq!(
            to_owned(inspected).unwrap(),
            O::Tuple(vec![
                O::atom("namelist"),
                O::list(vec![O::Binary(b"a".to_vec()), O::Binary(b"b".to_vec())]),
            ])
        );
        let subj = from_owned(&O::Binary(b"xxfoobar".to_vec()), &mut alloc).unwrap();
        let run_opts = from_owned(
            &O::list(vec![O::Tuple(vec![
                O::atom("capture"),
                O::atom("all_names"),
                O::atom("binary"),
            ])]),
            &mut alloc,
        )
        .unwrap();
        let (Progress::Done(res), _) = run_slice(
            &mut alloc,
            "run",
            &[subj, imported, run_opts],
            None,
            loop_limit_for_reductions(4_000),
        )
        .unwrap() else {
            panic!("expected single-slice match");
        };
        assert_eq!(
            to_owned(res).unwrap(),
            O::Tuple(vec![
                O::atom("match"),
                O::list(vec![O::Binary(b"foo".to_vec()), O::Binary(b"bar".to_vec())]),
            ])
        );
    }
}
