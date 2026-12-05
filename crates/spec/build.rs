use std::{env, fmt::Write as _, fs, path::PathBuf};

fn main() {
    let otp = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../third_party/otp");
    let genop = otp.join("lib/compiler/src/genop.tab");
    let bif = otp.join("erts/emulator/beam/bif.tab");
    assert!(
        genop.is_file() && bif.is_file(),
        "OTP spec files missing under {}; run ./tools/otp_sources.sh build",
        otp.display()
    );
    println!("cargo:rerun-if-changed={}", genop.display());
    println!("cargo:rerun-if-changed={}", bif.display());
    let ops = fs::read_to_string(genop).expect("genop.tab");
    let bifs = fs::read_to_string(bif).expect("bif.tab");
    let format_number: u32 = ops
        .lines()
        .find_map(|line| line.trim().strip_prefix("BEAM_FORMAT_NUMBER="))
        .expect("BEAM_FORMAT_NUMBER")
        .parse()
        .expect("format number");
    assert_eq!(format_number, 0, "unsupported BEAM format");
    let mut entries = Vec::new();
    for line in ops.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() || !line.as_bytes()[0].is_ascii_digit() {
            continue;
        }
        let (number, rest) = line.split_once(':').expect("opcode colon");
        let number: usize = number.parse().expect("opcode number");
        assert_eq!(number, entries.len() + 1, "opcodes must be contiguous");
        let rest = rest.trim();
        let deprecated = rest.starts_with('-');
        let (name, arity) = rest
            .trim_start_matches('-')
            .split_once('/')
            .expect("opcode arity");
        let arity: u8 = arity.trim().parse().expect("opcode arity integer");
        entries.push((name.trim().to_owned(), arity, deprecated));
    }
    assert_eq!(entries.len(), 191);
    let mut out = format!(
        "/// Generic BEAM instruction set identifier.\npub const BEAM_FORMAT_NUMBER: u32 = {format_number};\n"
    );
    out.push_str(&format!(
        "/// FNV-1a checksum of genop.tab.\npub const GENOP_TAB_HASH: &str = \"{:016x}\";\n",
        checksum(ops.as_bytes())
    ));
    out.push_str(&format!(
        "/// FNV-1a checksum of bif.tab.\npub const BIF_TAB_HASH: &str = \"{:016x}\";\n",
        checksum(bifs.as_bytes())
    ));
    out.push_str("/// An OTP generic BEAM opcode.\n#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]\n#[repr(u8)]\npub enum Opcode {\n");
    for (i, (name, _, _)) in entries.iter().enumerate() {
        let variant = camel(name);
        out.push_str(&format!("    /// `{name}`.\n    {variant} = {},\n", i + 1));
    }
    out.push_str("}\nimpl Opcode {\n    /// Number of generic opcodes.\n    pub const COUNT: usize = 191;\n    /// Decode an opcode byte.\n    pub fn from_u8(n: u8) -> Option<Self> { Some(match n {\n");
    for (i, (name, _, _)) in entries.iter().enumerate() {
        out.push_str(&format!("        {} => Self::{},\n", i + 1, camel(name)));
    }
    out.push_str("        _ => return None,\n    }) }\n    /// Source mnemonic.\n    pub fn name(self) -> &'static str { match self {\n");
    for (name, _, _) in &entries {
        out.push_str(&format!("        Self::{} => {:?},\n", camel(name), name));
    }
    out.push_str(
        "    } }\n    /// Generic operand count.\n    pub fn arity(self) -> u8 { match self {\n",
    );
    for (name, arity, _) in &entries {
        out.push_str(&format!("        Self::{} => {arity},\n", camel(name)));
    }
    out.push_str("    } }\n    /// The loader rejects obsolete opcodes.\n    pub fn is_deprecated(self) -> bool { matches!(self,\n");
    let deprecated: Vec<_> = entries
        .iter()
        .filter(|e| e.2)
        .map(|e| format!("Self::{}", camel(&e.0)))
        .collect();
    out.push_str(&format!(
        "        {}\n    ) }}\n}}\n",
        deprecated.join(" | ")
    ));
    let dest = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    generate_bifs(&bifs, &mut out, &dest);
    fs::write(dest.join("tables.rs"), out).expect("write tables");
}

// Port of erts/emulator/utils/make_tables:89-155, 213-297, OTP-29.1.1.
fn generate_bifs(bifs: &str, out: &mut String, dest: &std::path::Path) {
    let mut constants = String::new();
    let mut numbers = String::new();
    let mut entries = String::new();
    let mut declarations = String::new();
    let mut size = 0;
    for line in bifs.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<_> = line.split_whitespace().collect();
        assert!((2..=3).contains(&parts.len()), "bad bif line: {line}");
        let kind = match parts[0] {
            "bif" => "Bif",
            "ubif" => "Ubif",
            "hbif" => "Hbif",
            _ => panic!("bad bif kind"),
        };
        let (module, rest) = parts[1].split_once(':').expect("bif module");
        let (name, arity) = rest.rsplit_once('/').expect("bif arity");
        let name = name.trim_matches('\'');
        let arity: u8 = arity.parse().expect("bif arity integer");
        let c_name = parts.get(2).copied();
        let alias = c_name.map_or_else(
            || {
                if module == "erlang" {
                    format!("{name}_{arity}")
                } else {
                    format!("{module}_{name}_{arity}")
                }
            },
            str::to_owned,
        );
        let number = format!("BIF_{alias}").to_ascii_uppercase();
        writeln!(constants, "/// `{module}:{name}/{arity}`.").unwrap();
        writeln!(constants, "pub const {number}: usize = {size};").unwrap();
        writeln!(
            numbers,
            "        (b{module:?}, b{name:?}, {arity}) => {number},"
        )
        .unwrap();
        writeln!(
            entries,
            "            $crate::erl_bif_table::BifEntry {{ module: const {{ $atom({module:?}) }}, name: const {{ $atom({name:?}) }}, arity: {arity}, f: $functions[{size}].expect({number:?}), implementation: $implementations[{size}].expect({number:?}), kind: $crate::BifKind::{kind} }},"
        )
        .unwrap();
        writeln!(
            declarations,
            "    BifSpec {{ index: {size}, kind: BifKind::{kind}, module: {module:?}, name: {name:?}, arity: {arity}, c_name: {c_name:?} }},"
        )
        .unwrap();
        size += 1;
    }
    assert_eq!(size, 553);
    writeln!(
        out,
        "/// BIF declarations in the original table order.\npub static BIFS: [BifSpec; erl_bif_table::BIF_SIZE] = [\n{declarations}];"
    )
    .unwrap();
    let header = format!(
        r#"// Generated from third_party/otp bif.tab by the port of make_tables.
/// Number of entries in bif_table.
pub const BIF_SIZE: usize = {size};
{constants}
/// Resolve an MFA in a constant Rust body binding.
pub const fn bif_index(module: &str, name: &str, arity: u8) -> usize {{
    match (module.as_bytes(), name.as_bytes(), arity) {{
{numbers}        _ => panic!("BIF is absent from OTP bif.tab"),
    }}
}}

/// Initialize the VM's BIF table from the generated declarations in table order.
#[macro_export]
macro_rules! bif_entries {{
    ($atom:ident, $functions:ident, $implementations:ident) => {{
        [
{entries}        ]
    }};
}}
"#
    );
    fs::write(dest.join("erl_bif_table.rs"), header).expect("write erl_bif_table.rs");
}

fn camel(name: &str) -> String {
    name.split('_')
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}
