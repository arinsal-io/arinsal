//! A decoder of the generic instructions of a read `BeamFile`'s code into [`Instr`]s with
//! [`Operand`]s, for the disassembler and the tests that look at a module's instructions. The
//! loader reads the code with `beamcodereader_next` (`arinsal_beamops`), not with this.

use crate::BeamFile;
use arinsal_etf::{BigInt, DecodeError};
use arinsal_spec::Opcode;

/// Parse failure with a byte offset into the affected chunk when available.
#[derive(Debug, thiserror::Error)]
pub enum BeamError {
    /// Malformed file or unsupported format.
    #[error("{context} at offset {offset}: {message}")]
    Invalid {
        context: String,
        offset: usize,
        message: String,
    },
    /// A literal's ETF bytes could not be decoded.
    #[error("literal ETF: {0}")]
    Literal(#[from] DecodeError),
}

fn bad(context: &str, offset: usize, message: impl Into<String>) -> BeamError {
    BeamError::Invalid {
        context: context.into(),
        offset,
        message: message.into(),
    }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
    context: &'static str,
}
impl<'a> Reader<'a> {
    fn new(data: &'a [u8], context: &'static str) -> Self {
        Self {
            data,
            pos: 0,
            context,
        }
    }
    fn take(&mut self, len: usize) -> Result<&'a [u8], BeamError> {
        let end = self
            .pos
            .checked_add(len)
            .filter(|&n| n <= self.data.len())
            .ok_or_else(|| bad(self.context, self.pos, "truncated data"))?;
        let out = &self.data[self.pos..end];
        self.pos = end;
        Ok(out)
    }
    fn u8(&mut self) -> Result<u8, BeamError> {
        Ok(self.take(1)?[0])
    }
}

/// Allocation request type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocKind {
    /// Heap words.
    Words,
    /// Float objects.
    Floats,
    /// Fun objects.
    Funs,
}
/// One allocation request.
#[derive(Clone, Debug)]
pub struct Allocation {
    /// Allocation category.
    pub kind: AllocKind,
    /// Requested quantity.
    pub count: u64,
}
/// One lossless generic BEAM operand.
#[derive(Clone, Debug)]
pub enum Operand {
    /// Unsigned compact value.
    U(u64),
    /// Signed integer fitting in i64.
    Int(i64),
    /// Integer outside the compact unsigned and signed 64-bit ranges.
    BigInt(Box<BigInt>),
    /// One-based atom index.
    Atom(u32),
    /// X register index.
    X(u32),
    /// Y register index.
    Y(u32),
    /// Float register index.
    FR(u32),
    /// Label index; zero is a failure sentinel.
    Label(u32),
    /// Character code point.
    Char(u32),
    /// Extended list operand.
    List(Box<Vec<Operand>>),
    /// Extended allocation list.
    Alloc(Box<Vec<Allocation>>),
    /// Zero-based literal index.
    Literal(u32),
    TypedReg {
        reg: Box<Operand>,
        type_index: u32,
    },
    /// The empty list encoded as atom index zero.
    Nil,
}
/// Generic instruction, with offset from the start of the `Code` chunk.
#[derive(Clone, Debug)]
pub struct Instr {
    /// Generic opcode.
    pub op: Opcode,
    /// Decoded operands in source order.
    pub args: Vec<Operand>,
    /// Byte offset from the start of the Code chunk.
    pub offset: usize,
}
// Port of erts/emulator/beam/beam_file.c:167 (beamreader_read_tagged), OTP-29.1.1.
fn compact(r: &mut Reader<'_>) -> Result<(u8, BigInt), BeamError> {
    compact_inner(r, 0)
}

fn compact_inner(r: &mut Reader<'_>, depth: usize) -> Result<(u8, BigInt), BeamError> {
    if depth > 32 {
        return Err(bad(r.context, r.pos, "compact length nesting too deep"));
    }
    let first = r.u8()?;
    let tag = first & 7;
    let number = if first & 8 == 0 {
        BigInt::from(first >> 4)
    } else if first & 16 == 0 {
        BigInt::from((((first >> 5) as u16) << 8) | r.u8()? as u16)
    } else {
        let code = first >> 5;
        let len = if code < 7 {
            code as usize + 2
        } else {
            let extra = compact_u_inner(r, depth + 1)?;
            let len = extra
                .checked_add(9)
                .ok_or_else(|| bad(r.context, r.pos, "compact length overflow"))?;
            usize::try_from(len).map_err(|_| bad(r.context, r.pos, "compact length overflow"))?
        };
        let bytes = r.take(len)?;
        if tag == 1 {
            BigInt::from_signed_bytes_be(bytes)
        } else {
            BigInt::from_bytes_be(false, bytes)
        }
    };
    Ok((tag, number))
}
fn small_u(n: BigInt, context: &str, offset: usize) -> Result<u64, BeamError> {
    n.to_u64()
        .ok_or_else(|| bad(context, offset, "integer out of range"))
}
fn compact_u(r: &mut Reader<'_>) -> Result<u64, BeamError> {
    compact_u_inner(r, 0)
}
fn compact_u_inner(r: &mut Reader<'_>, depth: usize) -> Result<u64, BeamError> {
    let (tag, n) = compact_inner(r, depth)?;
    if tag != 0 {
        return Err(bad(r.context, r.pos, "expected unsigned compact integer"));
    }
    small_u(n, r.context, r.pos)
}
fn register(n: u64, context: &str, offset: usize) -> Result<u32, BeamError> {
    if n >= 1024 {
        Err(bad(context, offset, "register exceeds MAX_REG"))
    } else {
        Ok(n as u32)
    }
}
fn operand(
    r: &mut Reader<'_>,
    atoms: usize,
    literals: usize,
    types: Option<usize>,
    depth: usize,
) -> Result<Operand, BeamError> {
    if depth > 32 {
        return Err(bad(r.context, r.pos, "operand nesting too deep"));
    }
    let (tag, value) = compact(r)?;
    let u = || small_u(value.clone(), r.context, r.pos);
    match tag {
        0 => Ok(value
            .to_u64()
            .map_or_else(|| Operand::BigInt(Box::new(value)), Operand::U)),
        1 => Ok(value
            .to_i64()
            .map_or_else(|| Operand::BigInt(Box::new(value)), Operand::Int)),
        2 => {
            let n = u()?;
            if n == 0 {
                Ok(Operand::Nil)
            } else {
                if n as usize > atoms {
                    return Err(bad(r.context, r.pos, "atom index out of range"));
                }
                Ok(Operand::Atom(u32::try_from(n).map_err(|_| {
                    bad(r.context, r.pos, "atom index overflow")
                })?))
            }
        }
        3 => Ok(Operand::X(register(u()?, r.context, r.pos)?)),
        4 => Ok(Operand::Y(register(u()?, r.context, r.pos)?)),
        5 => Ok(Operand::Label(
            u32::try_from(u()?).map_err(|_| bad(r.context, r.pos, "label overflow"))?,
        )),
        6 => {
            Ok(Operand::Char(u32::try_from(u()?).map_err(|_| {
                bad(r.context, r.pos, "character overflow")
            })?))
        }
        7 => {
            let sub = u()?;
            match sub {
                0 => Err(bad(r.context, r.pos, "obsolete inline float operand")),
                1 => {
                    let n = compact_u(r)? as usize;
                    if n > r.data.len() - r.pos {
                        return Err(bad(r.context, r.pos, "list count exceeds code"));
                    }
                    let mut items = Vec::with_capacity(n);
                    for _ in 0..n {
                        items.push(operand(r, atoms, literals, types, depth + 1)?);
                    }
                    Ok(Operand::List(Box::new(items)))
                }
                2 => Ok(Operand::FR(register(compact_u(r)?, r.context, r.pos)?)),
                3 => {
                    let n = compact_u(r)? as usize;
                    if n > (r.data.len() - r.pos) / 2 {
                        return Err(bad(r.context, r.pos, "allocation count exceeds code"));
                    }
                    let mut items = Vec::with_capacity(n);
                    for _ in 0..n {
                        let kind = match compact_u(r)? {
                            0 => AllocKind::Words,
                            1 => AllocKind::Floats,
                            2 => AllocKind::Funs,
                            _ => return Err(bad(r.context, r.pos, "invalid allocation kind")),
                        };
                        items.push(Allocation {
                            kind,
                            count: compact_u(r)?,
                        });
                    }
                    Ok(Operand::Alloc(Box::new(items)))
                }
                4 => {
                    let index = compact_u(r)?;
                    if index as usize >= literals {
                        return Err(bad(r.context, r.pos, "literal index out of range"));
                    }
                    Ok(Operand::Literal(u32::try_from(index).map_err(|_| {
                        bad(r.context, r.pos, "literal index overflow")
                    })?))
                }
                5 => {
                    let reg = operand(r, atoms, literals, types, depth + 1)?;
                    if !matches!(reg, Operand::X(_) | Operand::Y(_)) {
                        return Err(bad(r.context, r.pos, "typed operand requires register"));
                    }
                    let index = compact_u(r)?;
                    if let Some(count) = types
                        && index as usize >= count
                    {
                        return Err(bad(r.context, r.pos, "type index out of range"));
                    }
                    Ok(Operand::TypedReg {
                        reg: Box::new(reg),
                        type_index: u32::try_from(index)
                            .map_err(|_| bad(r.context, r.pos, "type index overflow"))?,
                    })
                }
                _ => Err(bad(r.context, r.pos, format!("unknown extended tag {sub}"))),
            }
        }
        _ => unreachable!(),
    }
}
/// The generic instructions of `beam`'s code, which was read from `input`.
pub fn decode(beam: &BeamFile, input: &[u8]) -> Result<Vec<Instr>, BeamError> {
    let types = (beam.types.fallback == 0).then_some(beam.types.count());
    decode_instructions(
        beam.code.slice(input),
        beam.code.max_opcode as u32,
        beam.code.label_count as u32,
        beam.code.function_count as u32,
        (beam.atoms.count as usize).saturating_sub(1),
        beam.static_literals.count as usize,
        types,
    )
}

/// The instruction sequence of a Code chunk body (the bytes after its header).
fn decode_instructions(
    data: &[u8],
    max_opcode: u32,
    label_count: u32,
    function_count: u32,
    atoms: usize,
    literals: usize,
    types: Option<usize>,
) -> Result<Vec<Instr>, BeamError> {
    let mut r = Reader::new(data, "Code");
    let mut instructions = Vec::new();
    while r.pos < data.len() {
        let offset = r.pos;
        let byte = r.u8()?;
        let op = Opcode::from_u8(byte)
            .ok_or_else(|| bad("Code", offset, format!("unknown opcode {byte}")))?;
        if byte as u32 > max_opcode {
            return Err(bad(
                "Code",
                offset,
                format!("opcode {} exceeds max opcode", op.name()),
            ));
        }
        if op.is_deprecated() {
            return Err(bad(
                "Code",
                offset,
                format!("deprecated opcode {}", op.name()),
            ));
        }
        let mut args = Vec::with_capacity(op.arity() as usize);
        for index in 0..op.arity() {
            let arg = operand(&mut r, atoms, literals, types, 0)?;
            if matches!(arg, Operand::List(_)) && index + 1 != op.arity() {
                return Err(bad("Code", offset, "list operand must be last"));
            }
            args.push(arg);
        }
        instructions.push(Instr { op, args, offset });
    }
    if !instructions
        .last()
        .is_some_and(|instr| instr.op == Opcode::IntCodeEnd)
    {
        return Err(bad("Code", r.pos, "missing final int_code_end"));
    }
    let actual_functions = instructions
        .iter()
        .filter(|instr| instr.op == Opcode::FuncInfo)
        .count();
    if actual_functions != function_count as usize {
        return Err(bad("Code", r.pos, "function count mismatch"));
    }
    for instr in &instructions {
        for arg in &instr.args {
            validate_labels(arg, label_count, instr.offset)?;
        }
    }
    Ok(instructions)
}

fn validate_labels(arg: &Operand, count: u32, offset: usize) -> Result<(), BeamError> {
    match arg {
        Operand::Label(n) if *n >= count => Err(bad("Code", offset, "label index out of range")),
        Operand::List(items) => {
            for item in items.iter() {
                validate_labels(item, count, offset)?;
            }
            Ok(())
        }
        Operand::TypedReg { reg, .. } => validate_labels(reg, count, offset),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_integer_and_extended_operands() {
        let mut r = Reader::new(&[0x19, 0xff, 0xff], "test");
        assert!(matches!(
            operand(&mut r, 0, 0, None, 0).unwrap(),
            Operand::Int(-1)
        ));
        let mut big = vec![0xf9, 0x00, 0x01];
        big.extend([0; 8]);
        let mut r = Reader::new(&big, "test");
        assert!(matches!(
            operand(&mut r, 0, 0, None, 0).unwrap(),
            Operand::BigInt(_)
        ));
        let mut r = Reader::new(&[0x17, 0x20, 0x03, 0x12], "test");
        assert!(
            matches!(operand(&mut r, 1, 0, None, 0).unwrap(), Operand::List(v) if v.len() == 2)
        );
        let mut r = Reader::new(&[0x57, 0x03, 0x00], "test");
        assert!(matches!(
            operand(&mut r, 0, 0, None, 0).unwrap(),
            Operand::TypedReg { type_index: 0, .. }
        ));
    }

    #[test]
    fn deprecated_opcode_error_names_instruction() {
        let code = [Opcode::AllocateZero as u8];
        let error = decode_instructions(&code, 191, 1, 0, 0, 0, None).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("deprecated opcode allocate_zero")
        );
    }

    #[test]
    fn nested_compact_length_is_rejected() {
        let bytes = [0xf8; 100];
        let mut r = Reader::new(&bytes, "test");
        assert!(compact(&mut r).is_err());
    }
}
