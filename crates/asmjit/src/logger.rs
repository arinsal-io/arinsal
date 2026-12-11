//! Port of erts/emulator/asmjit/core/logger.cpp, OTP-29.1.1.

use std::fs::File;
use std::io::Write;
use std::path::Path;

/// A CodeHolder's AsmJit logger and its output destination.
#[derive(Debug)]
pub enum Logger {
    /// `FileLogger` writes to the stream opened by the assembler.
    File(File),
    /// `StringLogger` collects the listing in memory.
    String(String),
}

impl Logger {
    /// Open the unbuffered stream installed by `BeamAssemblerCommon::setLogger`.
    // Port of erts/emulator/beam/jit/beam_jit_common.cpp:198-209, OTP-29.1.1.
    pub fn file(path: impl AsRef<Path>) -> Option<Self> {
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .ok()
            .map(Self::File)
    }

    /// Write one formatted AsmJit record.
    // Port of erts/emulator/asmjit/core/logger.cpp (FileLogger::_log, StringLogger::_log),
    // OTP-29.1.1.
    pub fn log(&mut self, text: &str) {
        match self {
            Self::File(file) => {
                // FileLogger returns kOk regardless of the stream's fwrite status.
                let _status = file.write_all(text.as_bytes());
            }
            Self::String(content) => content.push_str(text),
        }
    }

    /// Borrow the contents of a `StringLogger`.
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::String(content) => Some(content),
            Self::File(_) => None,
        }
    }
}
