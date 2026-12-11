//! Disassembly of assembled BeamAsm code for encoder tests.

use std::{
    collections::BTreeMap,
    fs, io,
    path::PathBuf,
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(test)]
static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Failure while creating an optional assembler dump.
#[derive(Debug)]
pub struct DumpError(String);

impl std::fmt::Display for DumpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DumpError {}

impl From<io::Error> for DumpError {
    fn from(error: io::Error) -> Self {
        Self(error.to_string())
    }
}

#[cfg(test)]
#[cfg(target_vendor = "apple")]
const ASSEMBLER: &str = "clang";
#[cfg(test)]
#[cfg(target_vendor = "apple")]
const ASSEMBLER_ARGS: &[&str] = &["-target", "arm64-apple-macos", "-c"];
#[cfg(test)]
#[cfg(target_vendor = "apple")]
const OBJDUMP: &str = "/usr/bin/objdump";
#[cfg(test)]
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
const OBJDUMP: &str = "aarch64-linux-gnu-objdump";
#[cfg(test)]
#[cfg(all(not(target_arch = "aarch64"), not(target_vendor = "apple")))]
const OBJDUMP: &str = "objdump";
#[cfg(test)]
#[cfg(target_vendor = "apple")]
const OBJDUMP_ARCH: &[&str] = &["--arch=arm64"];
#[cfg(test)]
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
const OBJDUMP_ARCH: &[&str] = &[];
#[cfg(test)]
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
const ASSEMBLER: &str = "aarch64-linux-gnu-gcc";
#[cfg(test)]
#[cfg(all(target_arch = "aarch64", not(target_vendor = "apple")))]
const ASSEMBLER_ARGS: &[&str] = &["-c"];
#[cfg(test)]
#[cfg(all(not(target_arch = "aarch64"), not(target_vendor = "apple")))]
const ASSEMBLER: &str = "cc";
#[cfg(test)]
#[cfg(all(not(target_arch = "aarch64"), not(target_vendor = "apple")))]
const ASSEMBLER_ARGS: &[&str] = &["-c"];
#[cfg(test)]
#[cfg(all(not(target_arch = "aarch64"), not(target_vendor = "apple")))]
const OBJDUMP_ARCH: &[&str] = &[];

#[cfg(test)]
#[cfg(target_vendor = "apple")]
const DUMP_PROLOGUE: &str =
    ".section __TEXT,__text,regular,pure_instructions\n.globl _arinsal_dump\n_arinsal_dump:\n";
#[cfg(test)]
#[cfg(not(target_vendor = "apple"))]
const DUMP_PROLOGUE: &str = ".text\n.globl arinsal_dump\narinsal_dump:\n";

#[cfg(test)]
pub(super) fn disassemble(bytes: &[u8]) -> Result<BTreeMap<usize, (String, String)>, DumpError> {
    let temp = TempDirectory::new()?;
    let assembly = temp.path.join("code.s");
    let object = temp.path.join("code.o");
    let mut source = String::from(DUMP_PROLOGUE);
    for chunk in bytes.chunks(16) {
        source.push_str(".byte ");
        for (index, byte) in chunk.iter().enumerate() {
            if index != 0 {
                source.push_str(", ");
            }
            source.push_str(&format!("0x{byte:02x}"));
        }
        source.push('\n');
    }
    fs::write(&assembly, source)?;
    let mut clang = Command::new(ASSEMBLER);
    clang.args(ASSEMBLER_ARGS);
    let clang = clang.arg(&assembly).arg("-o").arg(&object).output()?;
    if !clang.status.success() {
        return Err(DumpError(format!(
            "clang could not wrap dump bytes: {}",
            String::from_utf8_lossy(&clang.stderr).trim()
        )));
    }
    let objdump = Command::new(OBJDUMP)
        .args(["-D", "--disassemble-zeroes"])
        .args(OBJDUMP_ARCH)
        .arg(&object)
        .output()?;
    if !objdump.status.success() {
        return Err(DumpError(format!(
            "objdump could not disassemble dump bytes: {}",
            String::from_utf8_lossy(&objdump.stderr).trim()
        )));
    }
    Ok(parse_disassembly(&String::from_utf8_lossy(&objdump.stdout)))
}

#[cfg(test)]
fn parse_disassembly(output: &str) -> BTreeMap<usize, (String, String)> {
    let mut decoded = BTreeMap::new();
    for line in output.lines() {
        let Some((address, rest)) = line.trim().split_once(':') else {
            continue;
        };
        let Ok(address) = usize::from_str_radix(address.trim(), 16) else {
            continue;
        };
        let mut fields = rest.split_whitespace();
        let Some(word) = fields.next() else { continue };
        if word.len() != 8 || !word.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let mnemonic = fields.collect::<Vec<_>>().join(" ");
        decoded.insert(address, (word.to_owned(), mnemonic));
    }
    decoded
}

#[cfg(test)]
struct TempDirectory {
    path: PathBuf,
}

#[cfg(test)]
impl TempDirectory {
    fn new() -> Result<Self, DumpError> {
        for _ in 0..8 {
            let serial = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "arinsal-beamasm-dump-{}-{serial}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(DumpError(
            "could not allocate temporary dump directory".to_owned(),
        ))
    }
}

#[cfg(test)]
impl Drop for TempDirectory {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

#[cfg(test)]
mod tests {
    use super::parse_disassembly;
    use similar_asserts::assert_eq;

    #[test]
    fn parses_llvm_arm64_disassembly_lines() {
        let decoded = parse_disassembly(
            "       0: d65f03c0      ret\n       4: 910043e0      add x0, sp, #0x10\n",
        );
        assert_eq!(decoded[&0], ("d65f03c0".to_owned(), "ret".to_owned()));
        assert_eq!(decoded[&4].1, "add x0, sp, #0x10");
    }
}
