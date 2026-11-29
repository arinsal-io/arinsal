//! BEAM chunk access.
//! Port of erts/emulator/beam/beam_file.c and beam_bif_load.c, OTP-29.1.1.

use crate::LoadError;

/// Return one nonempty IFF chunk payload from a BEAM image.
pub fn beamfile_chunk(bytes: &[u8], chunk_id: [u8; 4]) -> Result<Option<Vec<u8>>, LoadError> {
    // Port of erts/emulator/beam/beam_bif_load.c:166-203, OTP-29.1.1.
    if bytes.get(..4) != Some(b"FOR1") || bytes.get(8..12) != Some(b"BEAM") {
        return Ok(None);
    }
    let Some(form_len) = bytes
        .get(4..8)
        .and_then(|x| x.try_into().ok())
        .map(u32::from_be_bytes)
    else {
        return Ok(None);
    };
    if form_len as usize != bytes.len().saturating_sub(8) {
        return Ok(None);
    }
    let mut offset = 12usize;
    while offset < bytes.len() {
        let Some(header) = bytes.get(offset..offset.saturating_add(8)) else {
            return Ok(None);
        };
        let id: [u8; 4] = header[..4].try_into().map_err(|_| LoadError::Limit)?;
        let len =
            u32::from_be_bytes(header[4..].try_into().map_err(|_| LoadError::Limit)?) as usize;
        let start = offset.checked_add(8).ok_or(LoadError::Limit)?;
        let end = start.checked_add(len).ok_or(LoadError::Limit)?;
        let Some(payload) = bytes.get(start..end) else {
            return Ok(None);
        };
        if id == chunk_id {
            return Ok((!payload.is_empty()).then(|| payload.to_vec()));
        }
        offset = end.checked_add((4 - len % 4) % 4).ok_or(LoadError::Limit)?;
    }
    Ok(None)
}
