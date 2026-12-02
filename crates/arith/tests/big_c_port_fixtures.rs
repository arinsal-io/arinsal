use arinsal_arith as arith;
use arinsal_term::{Term, VecHeap};
use arinsal_term_test_symbols as _;
use similar_asserts::assert_eq;
use std::collections::BTreeMap;

type RenderedFixture = (usize, bool, String);
type Fixtures = (BTreeMap<String, String>, Vec<RenderedFixture>);

fn fixtures() -> Fixtures {
    let mut operations = BTreeMap::new();
    let mut rendered = Vec::new();
    for line in include_str!("fixtures/big_c_port_4096.tsv").lines() {
        let mut fields = line.splitn(3, '\t');
        match fields.next().unwrap() {
            "op" => {
                let name = fields.next().unwrap().to_owned();
                let value = fields.next().unwrap().to_owned();
                operations.insert(name, value);
            }
            name @ ("render_positive" | "render_negative") => {
                let base = fields.next().unwrap().parse().unwrap();
                let value = fields.next().unwrap().to_owned();
                rendered.push((base, name == "render_negative", value));
            }
            other => panic!("unknown fixture row {other}"),
        }
    }
    (operations, rendered)
}

fn parse_decimal(value: &str, heap: &mut VecHeap) -> Term {
    arith::big::parse_bytes(value.as_bytes(), 10, heap).unwrap()
}

fn list_bytes(mut list: Term) -> Vec<u8> {
    let mut bytes = Vec::new();
    while list != Term::NIL {
        let cons = arinsal_term::raw::Cons::try_from(list).unwrap();
        let (head, tail) = cons.pair();
        bytes.push(u8::try_from(head.as_small().unwrap()).unwrap());
        list = tail;
    }
    bytes
}

#[test]
fn arithmetic_matches_otp_4096_digit_fixtures() {
    arinsal_difftest::start_test_allocators();
    let (expected, _) = fixtures();
    let a_text = "9".repeat(4096);
    let b_text = "7".repeat(2048);
    for (name, value) in expected {
        let (left_negative, op) = name
            .strip_prefix("negative_")
            .map_or((false, name.as_str()), |op| (true, op));
        let mut heap = VecHeap::new();
        let mut left = parse_decimal(&a_text, &mut heap);
        if left_negative {
            left = parse_decimal(&format!("-{a_text}"), &mut heap);
        }
        let right = parse_decimal(&b_text, &mut heap);
        let result = match op {
            "add" => arith::add(left, right, &mut heap),
            "sub" => arith::sub(left, right, &mut heap),
            "mul" => arith::mul(left, right, &mut heap),
            "div" => arith::int_div(left, right, &mut heap),
            "rem" => arith::rem(left, right, &mut heap),
            "band" => arith::band(left, right, &mut heap),
            "bor" => arith::bor(left, right, &mut heap),
            "bxor" => arith::bxor(left, right, &mut heap),
            "bsl" => arith::bsl(left, Term::small(137).unwrap(), &mut heap),
            "bsr" => arith::bsr(left, Term::small(137).unwrap(), &mut heap),
            other => panic!("unknown arithmetic fixture {other}"),
        }
        .unwrap();
        assert_eq!(arith::big::to_string(result, 10).unwrap(), value, "{name}");
    }
}

#[test]
fn integer_text_matches_otp_all_bases_through_4096_digits() {
    arinsal_difftest::start_test_allocators();
    let (_, rendered) = fixtures();
    let positive = "9".repeat(4096);
    let negative = format!("-{positive}");
    for (base, is_negative, expected) in rendered {
        let mut heap = VecHeap::new();
        let source = if is_negative { &negative } else { &positive };
        let integer = parse_decimal(source, &mut heap);
        assert_eq!(
            arith::big::to_string(integer, base).unwrap(),
            expected,
            "base {base}, negative {is_negative}"
        );

        let base_term = Term::small(base as i64).unwrap();
        let list = arith::integer_to_list(integer, base_term, &mut heap).unwrap();
        assert_eq!(
            String::from_utf8(list_bytes(list)).unwrap(),
            expected,
            "integer_to_list base {base}, negative {is_negative}"
        );

        let input_list = arith::big::ascii_to_list(expected.as_bytes(), &mut heap).unwrap();
        let parsed = arith::list_to_integer(input_list, base_term, &mut heap).unwrap();
        assert_eq!(
            arith::big::to_string(parsed, 10).unwrap(),
            source.as_str(),
            "list_to_integer base {base}, negative {is_negative}"
        );
    }
}
