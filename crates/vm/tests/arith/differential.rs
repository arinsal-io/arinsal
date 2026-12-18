use super::common;
use arinsal_arith as arith;
use arinsal_etf::{OwnedTerm, decode};
use arinsal_term::{ProcessHeap, Term, VecHeap, from_owned, to_owned};
use arinsal_test_child::CommandExt;
use common::{
    add_shifted, from_signed_i128, int_string, owned_integer, radix_string, words_add, words_pow2,
    words_sub,
};
use similar_asserts::assert_eq;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::process::Command;

const OPS: [&str; 24] = [
    "+",
    "-",
    "*",
    "/",
    "div",
    "rem",
    "band",
    "bor",
    "bxor",
    "bsl",
    "bsr",
    "-",
    "+",
    "abs",
    "bnot",
    "float",
    "trunc",
    "round",
    "ceil",
    "floor",
    "integer_to_list",
    "integer_to_binary",
    "list_to_integer",
    "binary_to_integer",
];

fn mix(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}
fn integer(seed: u64) -> OwnedTerm {
    match seed % 18 {
        0 => owned_integer(false, &words_pow2(1000)),
        1 => owned_integer(true, &words_pow2(1000)),
        2 => owned_integer(false, &words_pow2(64)),
        3 => owned_integer(true, &words_pow2(64)),
        4 => owned_integer(false, &words_pow2(63)),
        5 => owned_integer(true, &words_pow2(63)),
        6 => owned_integer(false, &words_pow2(59)),
        7 => owned_integer(true, &words_pow2(59)),
        8 => owned_integer(false, &words_add(&words_pow2(53), &[1])),
        9 => OwnedTerm::Int(0),
        10 => OwnedTerm::Int(1),
        11 => OwnedTerm::Int(-1),
        12 => {
            let value = add_shifted(&words_pow2(1000), seed, 900);
            owned_integer(false, &add_shifted(&value, mix(seed), 0))
        }
        13 => {
            let subtract = add_shifted(&words_pow2(971), seed, 0);
            owned_integer(false, &words_sub(&words_pow2(1024), &subtract))
        }
        15 => owned_integer(false, &words_add(&words_pow2(53), &[3])),
        16 => owned_integer(false, &words_add(&words_pow2(63), &[1])),
        17 => owned_integer(true, &words_add(&words_pow2(63), &[1])),
        _ => from_signed_i128(((seed as i64) >> 8) as i128),
    }
}
fn number(seed: u64) -> OwnedTerm {
    if seed.is_multiple_of(7) {
        return OwnedTerm::Atom("foo".into());
    }
    if seed.is_multiple_of(3) {
        return OwnedTerm::Float(match (seed >> 6) % 10 {
            0 => -0.0,
            1 => f64::MAX,
            2 => f64::from_bits(1),
            3 => 0.5,
            4 => -0.5,
            5 => 1.5,
            6 => -1.5,
            7 => 2.0_f64.powi(53),
            _ => ((seed as i32) as f64) / 1024.0,
        });
    }
    integer(seed)
}
fn string(seed: u64, base: u32) -> String {
    match seed % 13 {
        0 => String::new(),
        1 => "+".into(),
        2 => "-".into(),
        3 => " 1".into(),
        4 => "1 ".into(),
        5 => "0x10".into(),
        6 => "16#FF".into(),
        7 => "--1".into(),
        8 => "-0".into(),
        9 => "+001".into(),
        _ => radix_string(&integer(seed >> 9), base as usize).to_ascii_uppercase(),
    }
}
fn case(index: usize) -> (&'static str, OwnedTerm, Option<OwnedTerm>) {
    let op = OPS[index % OPS.len()];
    let seed = mix(index as u64 + 0x5a17_9c02);
    let other = mix(seed);
    match index % OPS.len() {
        9 | 10 => {
            let shift = match other % 11 {
                0 => owned_integer(false, &words_pow2(64)),
                1 => owned_integer(true, &words_pow2(64)),
                2 => OwnedTerm::Int(1000),
                3 => OwnedTerm::Int(-1000),
                4 => OwnedTerm::Int(64),
                5 => OwnedTerm::Int(-64),
                6 => OwnedTerm::Int(59),
                7 => OwnedTerm::Int(-59),
                8 => OwnedTerm::Int(0),
                9 => OwnedTerm::Float(1.0),
                _ => OwnedTerm::Int(1),
            };
            (op, integer(seed), Some(shift))
        }
        11..=19 => (op, number(seed), None),
        20 | 21 => (
            op,
            number(seed),
            Some(OwnedTerm::Int(2 + (other % 37) as i64)),
        ),
        22 => {
            let base = 2 + (other % 37) as u32;
            let s = string(seed, base.min(36));
            let value = OwnedTerm::list(s.bytes().map(|b| OwnedTerm::Int(b as i64)).collect());
            (op, value, Some(OwnedTerm::Int(base as i64)))
        }
        23 => {
            let base = 2 + (other % 35) as u32;
            let value = OwnedTerm::Binary(string(seed, base).into_bytes());
            (op, value, Some(OwnedTerm::Int(base as i64)))
        }
        _ => (op, number(seed), Some(number(other))),
    }
}
fn literal(value: &OwnedTerm) -> String {
    match value {
        OwnedTerm::Int(v) => v.to_string(),
        OwnedTerm::BigInt(_) => int_string(value),
        OwnedTerm::Float(v) => format!("{v:.17e}"),
        OwnedTerm::Atom(v) => v.clone(),
        OwnedTerm::Nil => "[]".into(),
        OwnedTerm::List { elems, tail } if **tail == OwnedTerm::Nil => {
            let mut s = "[".to_string();
            for (i, elem) in elems.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                write!(s, "{}", literal(elem)).unwrap();
            }
            s.push(']');
            s
        }
        OwnedTerm::Binary(bytes) => {
            let mut s = "<<".to_string();
            for (i, byte) in bytes.iter().enumerate() {
                if i > 0 {
                    s.push(',');
                }
                write!(s, "{byte}").unwrap();
            }
            s.push_str(">>");
            s
        }
        _ => unreachable!(),
    }
}
fn local(op: &str, a: Term, b: Option<Term>, heap: &mut ProcessHeap) -> arith::ArithResult {
    match op {
        "+" if b.is_none() => arith::plus(a, heap),
        "-" if b.is_none() => arith::neg(a, heap),
        "+" => {
            let result = arith::add(a, b.unwrap(), heap);
            if result != Term::NON_VALUE {
                return Ok(result);
            }
            match heap.abi.exc.freason {
                arinsal_term::exc::EXC_BADARITH => Err(arith::ArithError::Badarith),
                arinsal_term::exc::EXC_SYSTEM_LIMIT => Err(arith::ArithError::SystemLimit),
                reason => panic!("unexpected erts_mixed_plus exception reason {reason:#x}"),
            }
        }
        "-" => arith::sub(a, b.unwrap(), heap),
        "*" => arith::mul(a, b.unwrap(), heap),
        "/" => arith::fdiv(a, b.unwrap(), heap),
        "div" => arith::int_div(a, b.unwrap(), heap),
        "rem" => arith::rem(a, b.unwrap(), heap),
        "band" => arith::band(a, b.unwrap(), heap),
        "bor" => arith::bor(a, b.unwrap(), heap),
        "bxor" => arith::bxor(a, b.unwrap(), heap),
        "bsl" => arith::bsl(a, b.unwrap(), heap),
        "bsr" => arith::bsr(a, b.unwrap(), heap),
        "abs" => arith::abs(a, heap),
        "bnot" => arith::bnot(a, heap),
        "float" => arith::to_float(a, heap),
        "trunc" => arith::trunc(a, heap),
        "round" => arith::round(a, heap),
        "ceil" => arith::ceil(a, heap),
        "floor" => arith::floor(a, heap),
        // integer_to_list_2's argument checks (bif.c), then the conversion.
        "integer_to_list" => match b.unwrap().as_small() {
            Some(base @ 2..=36) if a.as_small().is_some() || a.bignum_digit_count().is_some() => {
                Ok(integer_to_list(a, base as usize, heap))
            }
            _ => Err(arith::ArithError::Badarg),
        },
        // integer_to_binary_2's argument checks (binary.c), then the conversion.
        "integer_to_binary" => match b.unwrap().as_small() {
            Some(base @ 2..=36) if a.as_small().is_some() || a.bignum_digit_count().is_some() => {
                Ok(integer_to_binary(a, base as usize, heap))
            }
            _ => Err(arith::ArithError::Badarg),
        },
        "list_to_integer" => arith::list_to_integer(a, b.unwrap(), heap),
        "binary_to_integer" => Ok(arinsal_term::erl_bits::with_aligned_bytes(a, |bytes| {
            arith::big::chars_to_integer(bytes, b.unwrap().as_small().unwrap() as usize)
        })
        .unwrap()),
        _ => unreachable!(),
    }
}
fn decode_hex(s: &str) -> OwnedTerm {
    let data: Vec<u8> = s
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
        .collect();
    decode(&data).unwrap()
}
fn normalized(v: OwnedTerm) -> String {
    match &v {
        OwnedTerm::BigInt(n) if let Ok(i) = n.to_string().parse::<i64>() => format!("Int({i})"),
        OwnedTerm::Float(f) => format!("FloatBits({:016x})", f.to_bits()),
        other => format!("{other:?}"),
    }
}
#[test]
fn differential_200_000() {
    common::init_test_runtime();
    if Command::new("escript").arg("-v").output_polled().is_err() {
        eprintln!("skipping differential_200_000: escript missing");
        return;
    }
    let dir = std::env::temp_dir().join(format!(
        "arinsal-arith-diff-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let input = dir.join("cases.tsv");
    let output = dir.join("expected.tsv");
    let mut writer = std::io::BufWriter::new(std::fs::File::create(&input).unwrap());
    for i in 0..200_000 {
        let (op, a, b) = case(i);
        writeln!(
            writer,
            "{op}\t{}\t{}",
            literal(&a),
            b.as_ref().map(literal).unwrap_or_default()
        )
        .unwrap();
    }
    writer.flush().unwrap();
    let status = Command::new("escript")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/arith/fixtures/reference.escript"
        ))
        .arg(&input)
        .arg(&output)
        .status_polled()
        .unwrap();
    assert!(status.success());
    let reader = BufReader::new(std::fs::File::open(output).unwrap());
    let mut count = 0;
    for (i, line) in reader.lines().enumerate() {
        let line = line.unwrap();
        let (kind, expected) = line.split_once('\t').unwrap();
        let (op, a, b) = case(i);
        let mut heap = ProcessHeap::new();
        let at = from_owned(&a, &mut heap).unwrap();
        let bt = b.as_ref().map(|v| from_owned(v, &mut heap).unwrap());
        let actual = local(op, at, bt, &mut heap);
        match (kind, actual) {
            ("O", Ok(term)) => {
                let actual = normalized(to_owned(term).unwrap());
                let expected = normalized(decode_hex(expected));
                assert_eq!(actual, expected, "case {i}: {op} {a:?} {b:?}");
            }
            ("E", Err(e)) => {
                let reason = match e {
                    arith::ArithError::Badarith => "badarith",
                    arith::ArithError::Badarg => "badarg",
                    arith::ArithError::SystemLimit => "system_limit",
                };
                assert_eq!(reason, expected, "case {i}: {op} {a:?} {b:?}");
            }
            other => panic!("case {i}: {op} {a:?} {b:?}: {other:?}, expected {kind} {expected}"),
        }
        count += 1;
    }
    assert_eq!(count, 200_000);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn all_base_round_trips() {
    common::init_test_runtime();
    let mut heap = VecHeap::new();
    for base in 2..=36 {
        let base = Term::small(base).unwrap();
        for value in [
            OwnedTerm::Int(0),
            OwnedTerm::Int(-1),
            owned_integer(false, &words_pow2(1000)),
            owned_integer(true, &words_pow2(1000)),
        ] {
            let n = from_owned(&value, &mut heap).unwrap();
            let list = integer_to_list(n, base.as_small().unwrap() as usize, &mut heap);
            let parsed = arith::list_to_integer(list, base, &mut heap).unwrap();
            let result = to_owned(parsed).unwrap();
            assert_eq!(normalized(result), normalized(value.clone()));
        }
    }
}

/// erts' `integer_to_binary(c_p, num, base)` without its reduction accounting: the arith
/// building blocks the `integer_to_binary/1,2` BIFs compose.
// Port of erts/emulator/beam/binary.c:82-117 (integer_to_binary), OTP-29.1.1.
fn integer_to_binary<H: arinsal_term::HeapAlloc + ?Sized>(
    num: arinsal_term::Term,
    base: usize,
    heap: &mut H,
) -> arinsal_term::Term {
    let mut builder = arinsal_term::TermBuilder::new(&mut *heap);
    if let Some(value) = num.as_small() {
        let mut s = [std::mem::MaybeUninit::uninit(); 128];
        return builder.new_binary_from_data(arith::big::sint_to_buf(value, base as u32, &mut s));
    }
    builder.new_binary_from_data(&common::big_text(num, base))
}

/// erts' `integer_to_list(c_p, num, base)` without its reduction accounting: the arith
/// building blocks the `integer_to_list/1,2` BIFs compose.
// Port of erts/emulator/beam/bif.c:3266-3311 (integer_to_list), OTP-29.1.1.
pub fn integer_to_list<H: arinsal_term::HeapAlloc + ?Sized>(
    num: arinsal_term::Term,
    base: usize,
    heap: &mut H,
) -> arinsal_term::Term {
    use arinsal_arith::big;
    if let Some(value) = num.as_small() {
        let mut s = [std::mem::MaybeUninit::uninit(); 128];
        let digits = big::sint_to_buf(value, base as u32, &mut s);
        let mut hp = heap.alloc_halloc(2 * digits.len()) as usize;
        return big::buf_to_intlist(&mut hp, digits, arinsal_term::Term::NIL);
    }
    let need = 2 * big::big_integer_estimate(num, base);
    let start = heap.alloc_halloc(need);
    let mut hp = start as usize;
    let res = big::erts_big_to_list(num, base, &mut hp);
    heap.hrelease(start.wrapping_add(need), hp as *mut u64);
    res
}
