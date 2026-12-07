use flate2::{
    Compression,
    write::{GzEncoder, ZlibEncoder},
};
use std::{fs, io::Write};

use crate::support;
use arinsal_beamops::BeamFileReadError;

fn lists() -> Option<Vec<u8>> {
    let path = support::otp_root()?.join("lib/stdlib-8.1/ebin/lists.beam");
    match fs::read(path) {
        Ok(bytes) => Some(bytes),
        Err(_) => {
            eprintln!("OTP 29 lists.beam absent; skipping");
            None
        }
    }
}

// erts reads no gzip container: `erlang:load_module/2` unzips one before
// `erlang:prepare_loading/2`, which rejects it (`{error, badfile}`).
#[test]
fn gzip_container_is_a_corrupt_file_header() {
    crate::common::init_test_runtime();
    let Some(bytes) = lists() else { return };
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&bytes).unwrap();
    let compressed = encoder.finish().unwrap();
    assert!(crate::read(&bytes).is_ok());
    assert_eq!(
        crate::beamfile_read(&compressed),
        Err(BeamFileReadError::CorruptFileHeader)
    );
}

#[test]
fn compressed_literals_match_otp29_uncompressed_literals() {
    crate::common::init_test_runtime();
    let Some(bytes) = lists() else { return };
    let old = crate::read(&bytes).unwrap();
    let mut rewritten = b"FOR1\0\0\0\0BEAM".to_vec();
    let mut pos = 12;
    while pos < bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_be_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let data = &bytes[pos + 8..pos + 8 + size];
        rewritten.extend_from_slice(id);
        if id == b"LitT" {
            assert_eq!(&data[..4], &[0, 0, 0, 0]);
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&data[4..]).unwrap();
            let compressed = encoder.finish().unwrap();
            let mut payload = (data.len() as u32 - 4).to_be_bytes().to_vec();
            payload.extend(compressed);
            rewritten.extend_from_slice(&(payload.len() as u32).to_be_bytes());
            rewritten.extend_from_slice(&payload);
            rewritten.resize(rewritten.len() + (4 - payload.len() % 4) % 4, 0);
        } else {
            rewritten.extend_from_slice(&(size as u32).to_be_bytes());
            rewritten.extend_from_slice(data);
            rewritten.resize(rewritten.len() + (4 - size % 4) % 4, 0);
        }
        pos += 8 + size + (4 - size % 4) % 4;
    }
    let form_size = (rewritten.len() - 8) as u32;
    rewritten[4..8].copy_from_slice(&form_size.to_be_bytes());
    let new = crate::read(&rewritten).unwrap();
    let count = old.beam.static_literals.count();
    assert_eq!(new.beam.static_literals.count(), count);
    for index in 0..count as u32 {
        assert_eq!(new.literal(index), old.literal(index));
    }
}

// A file with the pre-OTP 21 `Atom` chunk and no `AtU8` chunk:
// `BEAMFILE_READ_OBSOLETE_ATOM_TABLE` (beam_file.c beamfile_read).
#[test]
fn legacy_atom_chunk_is_obsolete() {
    crate::common::init_test_runtime();
    let Some(bytes) = lists() else { return };
    let mut rewritten = b"FOR1\0\0\0\0BEAM".to_vec();
    let mut pos = 12;
    while pos < bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_be_bytes(bytes[pos + 4..pos + 8].try_into().unwrap()) as usize;
        let data = &bytes[pos + 8..pos + 8 + size];
        let id = if id == b"AtU8" {
            b"Atom".as_slice()
        } else {
            id
        };
        rewritten.extend(id);
        rewritten.extend((data.len() as u32).to_be_bytes());
        rewritten.extend(data);
        rewritten.resize(rewritten.len() + (4 - data.len() % 4) % 4, 0);
        pos += 8 + size + (4 - size % 4) % 4;
    }
    let form_size = (rewritten.len() - 8) as u32;
    rewritten[4..8].copy_from_slice(&form_size.to_be_bytes());
    assert_eq!(
        crate::beamfile_read(&rewritten),
        Err(BeamFileReadError::ObsoleteAtomTable)
    );
}
