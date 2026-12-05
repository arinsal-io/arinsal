//! Port of `erts/emulator/beam/erl_md5.c` and `erl_md5.h`, OTP-29.1.1.
//!
//! Computes the 16-byte MD5 checksum of a BEAM file's chunks (`beamfile_read` in
//! `erts/emulator/beam/beam_file.c:1753-1829`) without an external digest crate.
//! Each 64-byte block is hashed in four unrolled 16-round passes reading little-endian
//! words directly from `&[u8; 64]`, avoiding both erts's per-round branch dispatch and
//! stack-spilled 16-word copy buffers.

const A0: u32 = 0x6745_2301;
const B0: u32 = 0xefcd_ab89;
const C0: u32 = 0x98ba_dcfe;
const D0: u32 = 0x1032_5476;

/// `erts_md5_state`.
// Port of erts/emulator/beam/erl_md5.h:30-35 (erts_md5_state), OTP-29.1.1.
pub(crate) struct ErtsMd5State {
    a: u32,
    b: u32,
    c: u32,
    d: u32,
    tot_len: u64,
    len: usize,
    buf: [u8; 64],
}

impl ErtsMd5State {
    /// `erts_md5_init`.
    // Port of erts/emulator/beam/erl_md5.c:76-85 (erts_md5_init), OTP-29.1.1.
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            a: A0,
            b: B0,
            c: C0,
            d: D0,
            tot_len: 0,
            len: 0,
            buf: [0; 64],
        }
    }

    /// `erts_md5_update`.
    // Port of erts/emulator/beam/erl_md5.c:87-123 (erts_md5_update), OTP-29.1.1.
    #[inline]
    pub(crate) fn update(&mut self, mut msg: &[u8]) {
        if self.len > 0 {
            let need = 64 - self.len;
            if msg.len() < need {
                self.buf[self.len..self.len + msg.len()].copy_from_slice(msg);
                self.len += msg.len();
                return;
            }
            let (head, rest) = msg.split_at(need);
            self.buf[self.len..64].copy_from_slice(head);
            let block = self.buf;
            self.hash_part(&block);
            self.len = 0;
            self.tot_len += 64;
            msg = rest;
        }

        let (blocks, rem) = msg.as_chunks::<64>();
        for block in blocks {
            self.hash_part(block);
        }
        self.tot_len += (blocks.len() * 64) as u64;

        if !rem.is_empty() {
            self.buf[..rem.len()].copy_from_slice(rem);
            self.len = rem.len();
        }
    }

    /// `erts_md5_finish`.
    // Port of erts/emulator/beam/erl_md5.c:125-144 (erts_md5_finish), OTP-29.1.1.
    pub(crate) fn finish(mut self) -> [u8; 16] {
        let tot_bits = (self.tot_len + self.len as u64) * 8;
        let mut pad = [0u8; 64];
        pad[..self.len].copy_from_slice(&self.buf[..self.len]);
        pad[self.len] = 0x80;
        if self.len >= 56 {
            self.hash_part(&pad);
            pad = [0u8; 64];
        }
        pad[56..64].copy_from_slice(&tot_bits.to_le_bytes());
        self.hash_part(&pad);

        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.a.to_le_bytes());
        out[4..8].copy_from_slice(&self.b.to_le_bytes());
        out[8..12].copy_from_slice(&self.c.to_le_bytes());
        out[12..16].copy_from_slice(&self.d.to_le_bytes());
        out
    }

    /// `hash_part`: compresses one 64-byte block into `(a, b, c, d)`.
    // Port of erts/emulator/beam/erl_md5.c:156-219 (hash_part), OTP-29.1.1.
    fn hash_part(&mut self, block: &[u8; 64]) {
        #[inline(always)]
        fn word(block: &[u8; 64], idx: usize) -> u32 {
            let off = idx * 4;
            u32::from_le_bytes([block[off], block[off + 1], block[off + 2], block[off + 3]])
        }

        macro_rules! r1 {
            ($a:ident, $b:ident, $c:ident, $d:ident, $g:expr, $s:expr, $k:expr) => {
                $a = $a
                    .wrapping_add($d ^ ($b & ($c ^ $d)))
                    .wrapping_add(word(block, $g))
                    .wrapping_add($k)
                    .rotate_left($s)
                    .wrapping_add($b);
            };
        }
        macro_rules! r2 {
            ($a:ident, $b:ident, $c:ident, $d:ident, $g:expr, $s:expr, $k:expr) => {
                $a = $a
                    .wrapping_add($c ^ ($d & ($b ^ $c)))
                    .wrapping_add(word(block, $g))
                    .wrapping_add($k)
                    .rotate_left($s)
                    .wrapping_add($b);
            };
        }
        macro_rules! r3 {
            ($a:ident, $b:ident, $c:ident, $d:ident, $g:expr, $s:expr, $k:expr) => {
                $a = $a
                    .wrapping_add($b ^ $c ^ $d)
                    .wrapping_add(word(block, $g))
                    .wrapping_add($k)
                    .rotate_left($s)
                    .wrapping_add($b);
            };
        }
        macro_rules! r4 {
            ($a:ident, $b:ident, $c:ident, $d:ident, $g:expr, $s:expr, $k:expr) => {
                $a = $a
                    .wrapping_add($c ^ ($b | !$d))
                    .wrapping_add(word(block, $g))
                    .wrapping_add($k)
                    .rotate_left($s)
                    .wrapping_add($b);
            };
        }

        let mut a = self.a;
        let mut b = self.b;
        let mut c = self.c;
        let mut d = self.d;

        // Round 1 (i = 0..15).
        r1!(a, b, c, d, 0, 7, 0xd76a_a478);
        r1!(d, a, b, c, 1, 12, 0xe8c7_b756);
        r1!(c, d, a, b, 2, 17, 0x2420_70db);
        r1!(b, c, d, a, 3, 22, 0xc1bd_ceee);
        r1!(a, b, c, d, 4, 7, 0xf57c_0faf);
        r1!(d, a, b, c, 5, 12, 0x4787_c62a);
        r1!(c, d, a, b, 6, 17, 0xa830_4613);
        r1!(b, c, d, a, 7, 22, 0xfd46_9501);
        r1!(a, b, c, d, 8, 7, 0x6980_98d8);
        r1!(d, a, b, c, 9, 12, 0x8b44_f7af);
        r1!(c, d, a, b, 10, 17, 0xffff_5bb1);
        r1!(b, c, d, a, 11, 22, 0x895c_d7be);
        r1!(a, b, c, d, 12, 7, 0x6b90_1122);
        r1!(d, a, b, c, 13, 12, 0xfd98_7193);
        r1!(c, d, a, b, 14, 17, 0xa679_438e);
        r1!(b, c, d, a, 15, 22, 0x49b4_0821);

        // Round 2 (i = 16..31).
        r2!(a, b, c, d, 1, 5, 0xf61e_2562);
        r2!(d, a, b, c, 6, 9, 0xc040_b340);
        r2!(c, d, a, b, 11, 14, 0x265e_5a51);
        r2!(b, c, d, a, 0, 20, 0xe9b6_c7aa);
        r2!(a, b, c, d, 5, 5, 0xd62f_105d);
        r2!(d, a, b, c, 10, 9, 0x0244_1453);
        r2!(c, d, a, b, 15, 14, 0xd8a1_e681);
        r2!(b, c, d, a, 4, 20, 0xe7d3_fbc8);
        r2!(a, b, c, d, 9, 5, 0x21e1_cde6);
        r2!(d, a, b, c, 14, 9, 0xc337_07d6);
        r2!(c, d, a, b, 3, 14, 0xf4d5_0d87);
        r2!(b, c, d, a, 8, 20, 0x455a_14ed);
        r2!(a, b, c, d, 13, 5, 0xa9e3_e905);
        r2!(d, a, b, c, 2, 9, 0xfcef_a3f8);
        r2!(c, d, a, b, 7, 14, 0x676f_02d9);
        r2!(b, c, d, a, 12, 20, 0x8d2a_4c8a);

        // Round 3 (i = 32..47).
        r3!(a, b, c, d, 5, 4, 0xfffa_3942);
        r3!(d, a, b, c, 8, 11, 0x8771_f681);
        r3!(c, d, a, b, 11, 16, 0x6d9d_6122);
        r3!(b, c, d, a, 14, 23, 0xfde5_380c);
        r3!(a, b, c, d, 1, 4, 0xa4be_ea44);
        r3!(d, a, b, c, 4, 11, 0x4bde_cfa9);
        r3!(c, d, a, b, 7, 16, 0xf6bb_4b60);
        r3!(b, c, d, a, 10, 23, 0xbebf_bc70);
        r3!(a, b, c, d, 13, 4, 0x289b_7ec6);
        r3!(d, a, b, c, 0, 11, 0xeaa1_27fa);
        r3!(c, d, a, b, 3, 16, 0xd4ef_3085);
        r3!(b, c, d, a, 6, 23, 0x0488_1d05);
        r3!(a, b, c, d, 9, 4, 0xd9d4_d039);
        r3!(d, a, b, c, 12, 11, 0xe6db_99e5);
        r3!(c, d, a, b, 15, 16, 0x1fa2_7cf8);
        r3!(b, c, d, a, 2, 23, 0xc4ac_5665);

        // Round 4 (i = 48..63).
        r4!(a, b, c, d, 0, 6, 0xf429_2244);
        r4!(d, a, b, c, 7, 10, 0x432a_ff97);
        r4!(c, d, a, b, 14, 15, 0xab94_23a7);
        r4!(b, c, d, a, 5, 21, 0xfc93_a039);
        r4!(a, b, c, d, 12, 6, 0x655b_59c3);
        r4!(d, a, b, c, 3, 10, 0x8f0c_cc92);
        r4!(c, d, a, b, 10, 15, 0xffef_f47d);
        r4!(b, c, d, a, 1, 21, 0x8584_5dd1);
        r4!(a, b, c, d, 8, 6, 0x6fa8_7e4f);
        r4!(d, a, b, c, 15, 10, 0xfe2c_e6e0);
        r4!(c, d, a, b, 6, 15, 0xa301_4314);
        r4!(b, c, d, a, 13, 21, 0x4e08_11a1);
        r4!(a, b, c, d, 4, 6, 0xf753_7e82);
        r4!(d, a, b, c, 11, 10, 0xbd3a_f235);
        r4!(c, d, a, b, 2, 15, 0x2ad7_d2bb);
        r4!(b, c, d, a, 9, 21, 0xeb86_d391);

        self.a = self.a.wrapping_add(a);
        self.b = self.b.wrapping_add(b);
        self.c = self.c.wrapping_add(c);
        self.d = self.d.wrapping_add(d);
    }
}

#[cfg(test)]
mod tests {
    use super::ErtsMd5State;

    fn hex(bytes: [u8; 16]) -> String {
        let mut s = String::with_capacity(32);
        for b in bytes {
            s.push_str(&format!("{b:02x}"));
        }
        s
    }

    fn md5(input: &[u8]) -> String {
        let mut state = ErtsMd5State::new();
        state.update(input);
        hex(state.finish())
    }

    #[test]
    fn rfc1321_vectors() {
        assert_eq!(md5(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5(b"message digest"), "f96b697d7cb7938d525a2f31aaf161d0");
        assert_eq!(
            md5(b"abcdefghijklmnopqrstuvwxyz"),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
        assert_eq!(
            md5(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"),
            "d174ab98d277d9f5a5611c2c9f419d9f"
        );
        assert_eq!(
            md5(
                b"12345678901234567890123456789012345678901234567890123456789012345678901234567890"
            ),
            "57edf4a22be3c955ac49da2e2107b67a"
        );
    }

    #[test]
    fn streaming_boundaries_match_single_shot() {
        let data: Vec<u8> = (0..256).map(|i| (i * 37) as u8).collect();
        for len in [0, 1, 55, 56, 57, 63, 64, 65, 119, 120, 127, 128, 129, 255] {
            let expected = md5(&data[..len]);
            for step in [1, 3, 7, 16, 20, 63, 64] {
                let mut state = ErtsMd5State::new();
                for chunk in data[..len].chunks(step) {
                    state.update(chunk);
                }
                assert_eq!(hex(state.finish()), expected, "len={len} step={step}");
            }
        }
    }

    #[test]
    fn module_checksum_matches_erl_beam_lib() {
        let Ok(output) = std::process::Command::new("erl")
            .args([
                "-noshell",
                "-eval",
                "lists:foreach(fun(M) -> P = code:which(M), {ok,{M,Md5}} = beam_lib:md5(P), io:format(\"~s\\t~s\\n\", [P, [io_lib:format(\"~2.16.0b\", [B]) || <<B>> <= Md5]]) end, [lists, maps, gen_server, code_server, ets, file]), halt().",
            ])
            .output()
        else {
            eprintln!("erl unavailable; skipping");
            return;
        };
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        let mut checked = 0;
        for line in text.lines() {
            let (path, expected_hex) = line.split_once('\t').unwrap();
            let bytes = std::fs::read(path).unwrap();
            let beam = crate::parse(&bytes).unwrap();
            assert_eq!(hex(beam.checksum), expected_hex, "{path}");
            checked += 1;
        }
        assert_eq!(checked, 6);
    }
}
