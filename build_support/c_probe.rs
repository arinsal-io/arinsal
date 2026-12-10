//! Reads the constants of a C layout probe (`build_support/c_probe.h`) from the object file the
//! target C compiler produced with `-c`; the probe is never run, so cross builds work.
//! Included by build scripts with `#[path]`.

use std::path::Path;

const NAME_LEN: usize = 64;
const RECORD_LEN: usize = NAME_LEN + 8;
const BEGIN: &[u8] = b"ARINSAL_PROBE_BEGIN\0";
const END: &str = "ARINSAL_PROBE_END";

/// One probed constant: the name and its 64-bit two's complement value.
pub struct ProbeValue {
    pub name: String,
    pub value: i64,
}

/// Compile `source` for the target into `object` and return its records in source order.
pub fn read_probe(
    compiler: &cc::Tool,
    include_dirs: &[&Path],
    source: &str,
    object: &Path,
) -> Vec<ProbeValue> {
    let mut command = compiler.to_command();
    for dir in include_dirs {
        command.arg("-I").arg(dir);
    }
    let status = command
        .arg("-I")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../../build_support"))
        .arg("-c")
        .arg(source)
        .arg("-o")
        .arg(object)
        .status()
        .expect("compile layout probe");
    assert!(status.success(), "layout probe compilation failed");
    parse_records(&std::fs::read(object).expect("read layout probe object"))
}

fn parse_records(object: &[u8]) -> Vec<ProbeValue> {
    let mut starts = object
        .windows(BEGIN.len())
        .enumerate()
        .filter(|(_, window)| *window == BEGIN)
        .map(|(offset, _)| offset);
    let begin = starts.next().expect("probe table not found in object");
    assert!(starts.next().is_none(), "probe table found twice in object");
    let mut records = Vec::new();
    for record in object[begin + RECORD_LEN..].as_chunks::<RECORD_LEN>().0 {
        let name_bytes = &record[..NAME_LEN];
        let name_len = name_bytes.iter().position(|&b| b == 0).unwrap_or(NAME_LEN);
        let name = std::str::from_utf8(&name_bytes[..name_len]).expect("probe name is UTF-8");
        if name == END {
            return records;
        }
        let value = i64::from_le_bytes(record[NAME_LEN..].try_into().expect("8 value bytes"));
        records.push(ProbeValue {
            name: name.to_owned(),
            value,
        });
    }
    panic!("probe table has no END record");
}
