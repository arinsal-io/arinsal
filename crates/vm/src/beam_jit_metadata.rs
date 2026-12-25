//! The names, sizes and source lines of generated code for `perf`.
//!
//! Port of erts/emulator/beam/jit/beam_jit_metadata.cpp (`JitPerfDump`, `JitPerfMap`,
//! `JitPerfSupport`, `beamasm_metadata_*`) and beam_jit_common.cpp
//! (`BeamModuleAssembler::register_metadata`), OTP-29.1.1.

use crate::beam_jit_main::{
    BEAMASM_PERF_DUMP, BEAMASM_PERF_MAP, ERTS_JIT_PERF_SUPPORT, PERF_DIRECTORY_SIZE,
    etrs_jit_perf_directory,
};
use crate::beam_ranges::{LINE_INVALID_LOCATION, loc_file, loc_line};
use crate::code_ix::raw as hdr;
use arinsal_alloc::ethread::ErtsMtx;
use arinsal_term::{Atom, ErtsCodeInfo, Term};
use arinsal_thr_progress::InitOnceStatic;
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};

/// `AsmRange`: a named piece of generated code.
// Port of erts/emulator/beam/jit/beam_jit_common.hpp:58-70, OTP-29.1.1.
struct AsmRange {
    start: usize,
    stop: usize,
    name: Vec<u8>,
    lines: Vec<LineData>,
}

/// `AsmRange::LineData`: `file:line` from `start` on.
struct LineData {
    start: usize,
    file: String,
    line: u32,
}

/// `JitPerfDump`: `jit-<pid>.dump` in the format `perf inject --jit` reads.
// Port of erts/emulator/beam/jit/beam_jit_metadata.cpp:298-468, OTP-29.1.1.
struct JitPerfDump {
    file: File,
    /// Written under `JitPerfSupport::mutex`.
    code_index: AtomicU64,
}

/// `JIT_CODE_LOAD`.
const JIT_CODE_LOAD: u32 = 0;
/// `JIT_CODE_DEBUG_INFO`.
const JIT_CODE_DEBUG_INFO: u32 = 2;
/// `elf_mach` of the file header: erts writes it on every architecture, and `perf inject` does
/// not read it.
const EM_X86_64: u32 = 62;
/// `sizeof(FileHeader)`.
const FILE_HEADER_BYTES: usize = 4 * 10;
/// `sizeof(JitCodeLoadRecord)`.
const LOAD_RECORD_BYTES: usize = 56;
/// `sizeof(JitCodeDebugInfoRecord)`.
const DEBUG_INFO_RECORD_BYTES: usize = 32;
/// `sizeof(JitCodeDebugEntry)`.
const DEBUG_ENTRY_BYTES: usize = 16;

impl JitPerfDump {
    // Port of erts/emulator/beam/jit/beam_jit_metadata.cpp:315-381 (FileHeader,
    // JitPerfDump::init), OTP-29.1.1.
    fn init() -> Option<Self> {
        let mut name = [0; PERF_DIRECTORY_SIZE];
        let path = perf_file_name(&mut name, "jit-", ".dump");
        let mut file = open_perf_file(path)?;
        let mut header = Vec::with_capacity(FILE_HEADER_BYTES);
        put_u32(&mut header, 0x4A69_5444); // "JiTD"
        put_u32(&mut header, 1); // version
        put_u32(&mut header, FILE_HEADER_BYTES as u32);
        put_u32(&mut header, EM_X86_64);
        put_u32(&mut header, 0);
        put_u32(&mut header, std::process::id());
        put_u64(&mut header, timestamp());
        put_u64(&mut header, 0); // flags
        debug_assert_eq!(header.len(), FILE_HEADER_BYTES);
        drop(file.write_all(&header));
        // Inform perf of the location of the dump file.
        if let Err(errno) = arinsal_asmjit::map_file_executable(&file, FILE_HEADER_BYTES) {
            use std::os::fd::AsRawFd;
            let mut message = b"perf: mmap of ".to_vec();
            message.extend_from_slice(path.as_os_str().as_bytes());
            drop(write!(
                &mut message,
                "({}) failed: {errno}\r\n",
                file.as_raw_fd()
            ));
            crate::utils::send_error_to_logger_bytes_nogl(&message);
            return None;
        }
        Some(Self {
            file,
            code_index: AtomicU64::new(0),
        })
    }

    // Port of erts/emulator/beam/jit/beam_jit_metadata.cpp:383-466 (JitPerfDump::update),
    // OTP-29.1.1.
    fn update(&self, ranges: &[AsmRange]) {
        let mut out = Vec::new();
        for range in ranges {
            // Line entries must be written first, if present.
            if !range.lines.is_empty() {
                let entries: usize = range
                    .lines
                    .iter()
                    .map(|line| DEBUG_ENTRY_BYTES + line.file.len() + 1)
                    .sum();
                // A dummy line terminates the function. Otherwise, the line section stops
                // right before the final line.
                let total_size = DEBUG_INFO_RECORD_BYTES + entries + DEBUG_ENTRY_BYTES + 1;
                put_u32(&mut out, JIT_CODE_DEBUG_INFO);
                put_u32(&mut out, total_size as u32);
                put_u64(&mut out, timestamp());
                put_u64(&mut out, range.start as u64);
                put_u64(&mut out, range.lines.len() as u64 + 1);
                let mut entry = |address: usize, line: u32, file: &str| {
                    put_u64(&mut out, address as u64);
                    put_u32(&mut out, line);
                    put_u32(&mut out, 0); // column
                    out.extend_from_slice(file.as_bytes());
                    out.push(0);
                };
                for line in &range.lines {
                    entry(line.start, line.line, &line.file);
                }
                entry(range.stop, 0, "");
            }

            let code_size = range.stop - range.start;
            let total_size = LOAD_RECORD_BYTES + range.name.len() + 1 + code_size;
            let code_index = self.code_index.fetch_add(1, Ordering::Relaxed) + 1;
            put_u32(&mut out, JIT_CODE_LOAD);
            put_u32(&mut out, total_size as u32);
            put_u64(&mut out, timestamp());
            put_u32(&mut out, std::process::id());
            put_u32(&mut out, crate::erl_crash_dump::erts_thr_self() as u32);
            put_u64(&mut out, range.start as u64); // vma
            put_u64(&mut out, range.start as u64); // code_addr
            put_u64(&mut out, code_size as u64);
            put_u64(&mut out, code_index);
            out.extend_from_slice(&range.name);
            out.push(0);
            let code = out.len();
            out.resize(code + code_size, 0);
            crate::beamasm_integration::read_code(range.start, &mut out[code..]);
        }
        drop((&self.file).write_all(&out));
    }
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_ne_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_ne_bytes());
}

/// `erts_os_monotonic_time()`: the clock of `perf record -k mono`.
fn timestamp() -> u64 {
    crate::erl_time_sup::erts_os_monotonic_time() as u64
}

/// `JitPerfMap`: `perf-<pid>.map`, one line per range.
// Port of erts/emulator/beam/jit/beam_jit_metadata.cpp:472-508, OTP-29.1.1.
struct JitPerfMap {
    file: File,
}

impl JitPerfMap {
    fn init() -> Option<Self> {
        let mut name = [0; PERF_DIRECTORY_SIZE];
        let override_name = std::env::var_os("ERL_SYM_MAP_FILE");
        let path = match override_name.as_deref() {
            Some(path) if path.len() < PERF_DIRECTORY_SIZE => Path::new(path),
            _ => perf_file_name(&mut name, "perf-", ".map"),
        };
        Some(Self {
            file: open_perf_file(path)?,
        })
    }

    fn update(&self, ranges: &[AsmRange]) {
        let mut out = Vec::new();
        for range in ranges {
            drop(write!(
                out,
                "{:#x} {:x} $",
                range.start,
                range.stop - range.start
            ));
            out.extend_from_slice(&range.name);
            out.push(b'\n');
        }
        drop((&self.file).write_all(&out));
    }
}

/// `"%s/<prefix>%d<suffix>"` of `etrs_jit_perf_directory` and the pid; `erts_snprintf` keeps
/// what fits before the terminating NUL.
fn perf_file_name<'a>(
    name: &'a mut [u8; PERF_DIRECTORY_SIZE],
    prefix: &str,
    suffix: &str,
) -> &'a Path {
    let limit = name.len() - 1;
    let mut rest = &mut name[..limit];
    drop(rest.write_all(etrs_jit_perf_directory().as_bytes()));
    drop(write!(rest, "/{prefix}{}{suffix}", std::process::id()));
    let end = limit - rest.len();
    Path::new(OsStr::from_bytes(&name[..end]))
}

/// `fopen(name, "w+")`, or the logger event of a failed one.
fn open_perf_file(path: &Path) -> Option<File> {
    let opened = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path);
    match opened {
        Ok(file) => Some(file),
        Err(error) => {
            let mut message = b"perf: Failed to open ".to_vec();
            message.extend_from_slice(path.as_os_str().as_bytes());
            drop(write!(
                &mut message,
                " ({})",
                error.raw_os_error().unwrap_or_default()
            ));
            crate::utils::send_error_to_logger_bytes_nogl(&message);
            None
        }
    }
}

/// `JitPerfSupport`: the files `+JPperf` asked for that could be opened (`modes`).
// Port of erts/emulator/beam/jit/beam_jit_metadata.cpp:510-559, OTP-29.1.1.
struct JitPerfSupport {
    mutex: ErtsMtx,
    dump: Option<JitPerfDump>,
    map: Option<JitPerfMap>,
}

// JitPerfSupport's static constructor starts in NONE mode, before beamasm_init.
static PERF: InitOnceStatic<JitPerfSupport> = InitOnceStatic::with_value(JitPerfSupport {
    mutex: ErtsMtx::new(),
    dump: None,
    map: None,
});

impl JitPerfSupport {
    /// `modes != NONE`.
    fn enabled(&self) -> bool {
        self.dump.is_some() || self.map.is_some()
    }

    // Port of erts/emulator/beam/jit/beam_jit_metadata.cpp:543-558 (JitPerfSupport::update),
    // OTP-29.1.1.
    fn update(&'static self, ranges: &[AsmRange]) {
        let _held = Pin::static_ref(&self.mutex).lock();
        if let Some(dump) = &self.dump {
            dump.update(ranges);
        }
        if let Some(map) = &self.map {
            map.update(ranges);
        }
    }
}

/// `beamasm_metadata_early_init()`: opens the files before the global fragments are named.
// Port of erts/emulator/beam/jit/beam_jit_metadata.cpp:525-541,563-571 (JitPerfSupport::init,
// beamasm_metadata_early_init), OTP-29.1.1.
pub(crate) fn beamasm_metadata_early_init() {
    let support = ERTS_JIT_PERF_SUPPORT.load(Ordering::Relaxed);
    let dump = (support & BEAMASM_PERF_DUMP != 0)
        .then(JitPerfDump::init)
        .flatten();
    let map = (support & BEAMASM_PERF_MAP != 0)
        .then(JitPerfMap::init)
        .flatten();
    PERF.init(JitPerfSupport {
        mutex: ErtsMtx::new(),
        dump,
        map,
    });
}

/// `beamasm_metadata_insert("global", ...)`: the shared fragments, `global::<fragment>`.
// Port of erts/emulator/beam/jit/x86/beam_asm_global.cpp:65-90 and
// arm/beam_asm_global.cpp:63-88, OTP-29.1.1.
pub(crate) fn beamasm_metadata_insert_global(fragments: &[(usize, usize, &str)]) {
    let perf = PERF.get();
    if !perf.enabled() {
        return;
    }
    let ranges: Vec<AsmRange> = fragments
        .iter()
        .map(|&(start, stop, name)| AsmRange {
            start,
            stop,
            name: format!("global::{name}").into_bytes(),
            lines: Vec::new(),
        })
        .collect();
    perf.update(&ranges);
}

/// `beamasm_register_metadata(ba, header)`: the ranges of the module image `[code_hdr,
/// code_hdr + code_size)` whose last function ends at `code_end`.
// Port of erts/emulator/beam/jit/beam_jit_common.cpp:370-492
// (BeamModuleAssembler::register_metadata), OTP-29.1.1.
pub(crate) fn beamasm_register_metadata(
    module: Atom,
    code_hdr: usize,
    code_size: usize,
    code_end: impl FnOnce() -> usize,
) {
    let perf = PERF.get();
    if !perf.enabled() {
        return;
    }
    let functions = hdr::code_header_functions(code_hdr);
    let num_functions = functions.len() - 1;
    let line_table = hdr::code_header_line_table(code_hdr);
    let mfa = |index| hdr::code_header_function_mfa(code_hdr, index);
    let module_name = arinsal_term::global_atoms().text(module);
    let code_end = code_end();
    let mut ranges = Vec::with_capacity(2 * num_functions + 2);

    // The header.
    ranges.push(AsmRange {
        start: code_hdr,
        stop: std::ptr::from_ref(&functions[num_functions]).addr(),
        name: format!("{module_name}::codeHeader").into_bytes(),
        lines: Vec::new(),
    });
    // All modules (except erts_beamasm, which is a JIT internal module) have a prologue that is
    // counted as part of the CodeInfo.
    let prologue = if module_name == "erts_beamasm" {
        0
    } else {
        arinsal_beamasm::common::beam_asm_h::BEAM_ASM_FUNC_PROLOGUE_SIZE
    };
    for (index, &code_info) in functions[..num_functions].iter().enumerate() {
        let name = function_name(mfa(index));
        let start = code_info + std::mem::size_of::<ErtsCodeInfo>() + prologue;
        // A symbol of its own for CodeInfo and prologue makes the perf disassembly better.
        ranges.push(AsmRange {
            start: code_info,
            stop: start,
            name: [&name, &b"-CodeInfoPrologue"[..]].concat(),
            lines: Vec::new(),
        });
        let stop = if index + 1 < num_functions {
            functions[index + 1]
        } else {
            code_end
        };
        let lines = if line_table == 0 {
            Vec::new()
        } else {
            function_lines(line_table, index, stop)
        };
        ranges.push(AsmRange {
            start,
            stop,
            name,
            lines,
        });
    }
    // The footer.
    ranges.push(AsmRange {
        start: code_end,
        stop: code_hdr + code_size,
        name: format!("{module_name}::codeFooter").into_bytes(),
        lines: Vec::new(),
    });
    perf.update(&ranges);
}

/// `"%T:%T/%d"` of an MFA.
fn function_name(mfa: &arinsal_term::ErtsCodeMfa) -> Vec<u8> {
    let mut name = crate::erl_printf::printf_t(mfa.module, -1);
    name.push(b':');
    name.extend(crate::erl_printf::printf_t(mfa.function, -1));
    drop(write!(name, "/{}", mfa.arity));
    name
}

/// All lines of function `index` that start before `stop`.
fn function_lines(line_table: usize, index: usize, stop: usize) -> Vec<LineData> {
    let fname_ptr = std::mem::MaybeUninit::new(hdr::line_tab_fname_ptr(line_table));
    let (items, first) = hdr::line_tab_function_items(line_table, index);
    items[..items.len() - 1]
        .iter()
        .take_while(|&&address| address < stop)
        .enumerate()
        .filter_map(|(i, &start)| {
            let loc = hdr::line_tab_loc(line_table, first + i);
            (loc != LINE_INVALID_LOCATION).then(|| LineData {
                start,
                file: file_name(hdr::fname_term(fname_ptr, loc_file(loc))),
                line: loc_line(loc),
            })
        })
        .collect()
}

/// The filename term of a location as text: at most `MAX_ATOM_SZ_LIMIT / 4` characters.
fn file_name(name: Term) -> String {
    const MAX_CHARS: usize = 255;
    crate::utils::erts_unicode_list_to_buf(name, MAX_CHARS).expect("a filename of a line table")
}

/// Beyond erts: names the tier-2 region of the function at `code_info` that is entered at
/// `region_entry`, once its range is published and before a process can enter it. A region is
/// one range, `M:F/A-Optimized`, with the lines of the baseline instructions its code stands for.
pub(crate) fn tier2_register_metadata(code_info: usize, region_entry: usize) {
    let perf = PERF.get();
    if !perf.enabled() {
        return;
    }
    let span = crate::beam_ranges::erts_tier2_region_span(region_entry)
        .expect("the published range of an installed region");
    let mfa = crate::natives::raw::code_info(code_info).mfa;
    let mut lines: Vec<LineData> = Vec::new();
    let mut last = LINE_INVALID_LOCATION;
    let entries = span
        .entries
        .iter()
        .map(|entry| span.start + entry.region_offset as usize);
    for start in std::iter::once(span.start).chain(entries) {
        let mut info = std::mem::MaybeUninit::uninit();
        let info =
            crate::beam_ranges::erts_lookup_function_info(&mut info, span.lookup(start), true);
        let loc = info.loc();
        if loc != LINE_INVALID_LOCATION && loc != last {
            last = loc;
            lines.push(LineData {
                start,
                file: file_name(info.file()),
                line: loc_line(loc),
            });
        }
    }
    perf.update(&[AsmRange {
        start: span.start,
        stop: span.end,
        name: [&function_name(&mfa), &b"-Optimized"[..]].concat(),
        lines,
    }]);
}
