//! The native code a test emits, on every target: its offset while emitting, the bytes placed
//! in region memory, and their disassembly by the target's `objdump`.

use arinsal_beamasm::BeamModuleAssembler;
use arinsal_beamasm::common::tier2::Tier2Installed;
use arinsal_term::Term;
use arinsal_test_child::CommandExt as _;
use std::collections::HashMap;

/// Installed values for every literal, import and lambda of a module: placement patches each
/// site the code uses, and no code of these tests runs.
#[derive(Default)]
pub struct Placeholders {
    pub literals: HashMap<i64, u64>,
    pub imports: Vec<usize>,
    pub lambdas: Vec<usize>,
}

impl Placeholders {
    pub fn of(beam: &arinsal_beam::BeamFile) -> Self {
        let statics = beam.static_literals.entries().len() as i64;
        let dynamics = beam.dynamic_literals.entries().len() as i64;
        Self {
            literals: (0..statics)
                .chain((0..dynamics).map(|i| !i))
                .map(|i| (i, Term::NIL.word()))
                .collect(),
            imports: vec![0x3000_0000; beam.imports.entries().len()],
            lambdas: vec![0x3000_0000; beam.lambdas.entries().len()],
        }
    }
}

/// The offset of the next instruction `ba` emits.
pub fn code_offset(ba: &BeamModuleAssembler) -> usize {
    #[cfg(target_arch = "x86_64")]
    return ba.asm.get_offset();
    #[cfg(target_arch = "aarch64")]
    return ba.code_offset();
}

/// Places the code `ba` emitted in region memory, as a region is installed, and returns its
/// bytes (the text from offset 0, then the data).
pub fn placed_code(ba: &mut BeamModuleAssembler, placeholders: &Placeholders) -> Vec<u8> {
    let (region, size) = ba
        .tier2_codegen(
            None,
            &Tier2Installed {
                literals: &placeholders.literals,
                imports: &placeholders.imports,
                lambdas: &placeholders.lambdas,
                string_table: 0,
            },
        )
        .expect("place the emitted code");
    let mut bytes = vec![0; size];
    region.read(0, &mut bytes).expect("read the placed code");
    bytes
}

/// One disassembled instruction.
pub struct Insn {
    pub addr: u64,
    pub mnemonic: String,
    pub operands: String,
}

/// `objdump -D` of `bytes` as code of this target.
pub fn disassemble(bytes: &[u8]) -> Vec<Insn> {
    #[cfg(target_arch = "x86_64")]
    let (objdump, machine) = ("objdump", "i386:x86-64");
    #[cfg(target_arch = "aarch64")]
    let (objdump, machine) = ("aarch64-linux-gnu-objdump", "aarch64");
    let dir = std::env::temp_dir().join(format!(
        "arinsal-tier2-dis-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&dir).expect("create the disassembly dir");
    let bin = dir.join("code.bin");
    std::fs::write(&bin, bytes).expect("write the code to disassemble");
    let out = std::process::Command::new(objdump)
        .args(["-D", "-b", "binary", "-m", machine])
        .arg(&bin)
        .output_polled();
    drop(std::fs::remove_dir_all(&dir));
    let out = out.unwrap_or_else(|e| panic!("{objdump}: {e}"));
    assert!(out.status.success(), "{objdump} failed: {out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .filter_map(|line| {
            let (addr, rest) = line.trim_start().split_once(':')?;
            let addr = u64::from_str_radix(addr, 16).ok()?;
            // aarch64 adds the condition's other names or the immediate as a comment.
            let asm = rest.splitn(3, '\t').nth(2)?;
            let asm = asm.split("//").next()?.trim();
            let (mnemonic, operands) = asm.split_once([' ', '\t']).unwrap_or((asm, ""));
            (!mnemonic.is_empty()).then(|| Insn {
                addr,
                mnemonic: mnemonic.to_owned(),
                operands: operands.trim().to_owned(),
            })
        })
        .collect()
}

/// The number of instructions in `bytes`.
pub fn count_instructions(bytes: &[u8]) -> usize {
    disassemble(bytes).len()
}
