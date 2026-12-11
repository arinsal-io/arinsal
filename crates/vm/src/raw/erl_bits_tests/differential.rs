use super::{invoke_erts_bs_start_match_3, process_with_heap};
use arinsal_bits::{
    MatchOps, SegFlags, SegSize, SegType, Segment, SegmentValue, create_bin, create_bin_size,
};
use arinsal_difftest::RefErl;
use arinsal_etf::OwnedTerm;
use arinsal_term::{Term, TermBuilder, VecHeap};

fn bytes_and_bits(term: Term) -> (Vec<u8>, usize) {
    let owned = arinsal_term::to_owned(term).unwrap();
    match &owned {
        OwnedTerm::Binary(bytes) => (bytes.clone(), bytes.len() * 8),
        OwnedTerm::BitString { bytes, bits } => {
            let len = (bytes.len() - 1) * 8 + usize::from(*bits);
            (bytes.clone(), len)
        }
        other => panic!("expected bitstring: {other:?}"),
    }
}

fn reference_bytes(term: OwnedTerm) -> (Vec<u8>, usize) {
    match &term {
        OwnedTerm::Binary(b) => {
            let bits = b.len() * 8;
            (b.clone(), bits)
        }
        OwnedTerm::BitString { bytes, bits } => {
            let len = (bytes.len() - 1) * 8 + usize::from(*bits);
            (bytes.clone(), len)
        }
        other => panic!("expected bitstring: {other:?}"),
    }
}

fn int(value: i64, bits: u64, flags: SegFlags) -> Segment<'static> {
    Segment {
        ty: SegType::Integer,
        index: 1,
        unit: 1,
        flags,
        value: SegmentValue::Term(Term::small(value).unwrap()),
        size: SegSize::Units(bits),
    }
}

#[test]
fn hundred_thousand_integer_constructions_against_erl() {
    let Ok(reference) = RefErl::shared() else {
        eprintln!("skipping: erl is unavailable");
        return;
    };
    let expression = r#"<< <<(case N rem 8 of
      0 -> <<V:32/little>>;
      1 -> <<V:3,V:13/little,V:16/signed-big>>;
      2 -> <<(-V):32/signed-little>>;
      3 -> <<V:1,V:31/big>>;
      4 -> <<V:17/little,V:15/big>>;
      5 -> <<V:32/big>>;
      6 -> <<V:4,V:24/little,V:4>>;
      7 -> <<V:16/signed-big,V:16/little>>
    end)/binary>> || N <- lists:seq(1,100000), V <- [N * 2654435761] >>"#;
    let (expected, bits) = reference_bytes(reference.eval(expression).unwrap());
    similar_asserts::assert_eq!(bits, 100_000 * 32);
    let little = SegFlags {
        little: true,
        ..SegFlags::default()
    };
    let signed = SegFlags {
        signed: true,
        ..SegFlags::default()
    };
    let signed_little = SegFlags {
        little: true,
        signed: true,
        native: false,
    };
    let mut heap = VecHeap::new();
    for n in 1..=100_000i64 {
        let v = n * 2_654_435_761;
        let segments = match n % 8 {
            0 => vec![int(v, 32, little)],
            1 => vec![
                int(v, 3, SegFlags::default()),
                int(v, 13, little),
                int(v, 16, signed),
            ],
            2 => vec![int(-v, 32, signed_little)],
            3 => vec![
                int(v, 1, SegFlags::default()),
                int(v, 31, SegFlags::default()),
            ],
            4 => vec![int(v, 17, little), int(v, 15, SegFlags::default())],
            5 => vec![int(v, 32, SegFlags::default())],
            6 => vec![
                int(v, 4, SegFlags::default()),
                int(v, 24, little),
                int(v, 4, SegFlags::default()),
            ],
            _ => vec![int(v, 16, signed), int(v, 16, little)],
        };
        let got = create_bin(&segments, &mut heap).unwrap();
        let (bytes, count) = bytes_and_bits(got);
        similar_asserts::assert_eq!(count, 32);
        similar_asserts::assert_eq!(
            bytes,
            expected[(n as usize - 1) * 4..n as usize * 4],
            "case {n}"
        );
    }
}

#[test]
fn integer_widths_and_endianness_against_erl() {
    let Ok(reference) = RefErl::shared() else {
        eprintln!("skipping: erl is unavailable");
        return;
    };
    let mut heap = VecHeap::new();
    let mut process = process_with_heap(16_384);
    for bits in 1..=128u64 {
        for (suffix, flags) in [
            ("big", SegFlags::default()),
            (
                "little",
                SegFlags {
                    little: true,
                    ..SegFlags::default()
                },
            ),
            (
                "native",
                SegFlags {
                    native: true,
                    ..SegFlags::default()
                },
            ),
        ] {
            let value = -(bits as i64 * 139 + 1);
            let expression = format!("<<({value}):{bits}/signed-{suffix}>>");
            let expected = reference_bytes(reference.eval(&expression).unwrap());
            let got = create_bin(&[int(value, bits, flags)], &mut heap).unwrap();
            similar_asserts::assert_eq!(bytes_and_bits(got), expected, "{bits} {suffix}");
            let ctx = invoke_erts_bs_start_match_3(&mut process.c_p(), got);
            let decoded = ctx
                .get_integer(
                    bits as usize,
                    SegFlags {
                        signed: true,
                        ..flags
                    },
                    &mut heap,
                )
                .unwrap()
                .unwrap();
            let mask = if bits >= 64 {
                value
            } else {
                (value << (64 - bits)) >> (64 - bits)
            };
            similar_asserts::assert_eq!(decoded.as_small(), Some(mask), "match {bits} {suffix}");
            assert!(ctx.ensure_exactly(0));
        }
    }
}

#[test]
fn binary_utf_float_and_unaligned_slices() {
    let Ok(reference) = RefErl::shared() else {
        eprintln!("skipping: erl is unavailable");
        return;
    };
    let mut heap = VecHeap::new();
    let mut process = process_with_heap(16_384);
    let source = TermBuilder::new(&mut heap).bitstring(&[0b1010_1010, 0b1100_0000], 10);
    let sub = TermBuilder::new(&mut heap)
        .sub_binary(source, 3, 7)
        .unwrap();
    let segments = [Segment {
        ty: SegType::Binary,
        index: 1,
        unit: 1,
        flags: SegFlags::default(),
        value: SegmentValue::Term(sub),
        size: SegSize::All,
    }];
    let got = create_bin(&segments, &mut heap).unwrap();
    similar_asserts::assert_eq!(
        bytes_and_bits(got),
        reference_bytes(
            reference
                .eval("<<_:3,B:7/bitstring>> = <<5:3, 43:7>>, B")
                .unwrap()
        )
    );
    for (ty, suffix, value) in [
        (SegType::Utf8, "utf8", 0x1f984),
        (SegType::Utf16, "utf16-little", 0x1f984),
        (SegType::Utf32, "utf32-big", 0x1f984),
    ] {
        let flags = SegFlags {
            little: suffix.ends_with("little"),
            ..SegFlags::default()
        };
        let seg = Segment {
            ty,
            index: 1,
            unit: 1,
            flags,
            value: SegmentValue::Term(Term::small(value).unwrap()),
            size: SegSize::Units(0),
        };
        let expected = reference_bytes(reference.eval(&format!("<<16#1F984/{suffix}>>")).unwrap());
        let got = create_bin(&[seg], &mut heap).unwrap();
        similar_asserts::assert_eq!(bytes_and_bits(got), expected, "{suffix}");
    }
    let float = TermBuilder::new(&mut heap).float(1.5);
    for bits in [16, 32, 64] {
        let seg = Segment {
            ty: SegType::Float,
            index: 1,
            unit: 1,
            flags: SegFlags::default(),
            value: SegmentValue::Term(float),
            size: SegSize::Units(bits),
        };
        let got = create_bin(&[seg], &mut heap).unwrap();
        similar_asserts::assert_eq!(
            bytes_and_bits(got),
            reference_bytes(reference.eval(&format!("<<1.5:{bits}/float>>")).unwrap())
        );
        let ctx = invoke_erts_bs_start_match_3(&mut process.c_p(), got);
        let extracted = ctx
            .get_float(bits as usize, SegFlags::default(), &mut heap)
            .unwrap()
            .unwrap();
        let owned = arinsal_term::to_owned(extracted).unwrap();
        assert!(matches!(&owned, OwnedTerm::Float(value) if *value == 1.5));
    }
    similar_asserts::assert_eq!(
        create_bin_size(&[int(1, 8, SegFlags::default())])
            .unwrap()
            .bits,
        8
    );
}

#[test]
fn hundred_thousand_integer_matches_against_erl() {
    let Ok(reference) = RefErl::shared() else {
        eprintln!("skipping: erl is unavailable");
        return;
    };
    let expression = r#"<< <<(begin
      V = N * 2654435761,
      B = case N rem 8 of
        0 -> <<V:32/little>>;
        1 -> <<V:3,V:13/little,V:16/signed-big>>;
        2 -> <<(-V):32/signed-little>>;
        3 -> <<V:1,V:31/big>>;
        4 -> <<V:17/little,V:15/big>>;
        5 -> <<V:32/big>>;
        6 -> <<V:4,V:24/little,V:4>>;
        7 -> <<V:16/signed-big,V:16/little>>
      end,
      case N rem 8 of
        0 -> <<X:32/little>> = B;
        1 -> <<X:3,_:13/little,_:16>> = B;
        2 -> <<X:32/signed-little>> = B;
        3 -> <<X:1,_:31>> = B;
        4 -> <<X:17/little,_:15>> = B;
        5 -> <<X:32/big>> = B;
        6 -> <<X:4,_:24/little,_:4>> = B;
        7 -> <<X:16/signed-big,_:16/little>> = B
      end,
      X
    end):32/big>> || N <- lists:seq(1,100000) >>"#;
    let (expected, bits) = reference_bytes(reference.eval(expression).unwrap());
    similar_asserts::assert_eq!(bits, 100_000 * 32);
    let mut heap = VecHeap::new();
    let mut process = process_with_heap(1_000_000);
    for n in 1..=100_000usize {
        let value = n as i64 * 2_654_435_761;
        let source = match n % 8 {
            0 => vec![int(
                value,
                32,
                SegFlags {
                    little: true,
                    ..SegFlags::default()
                },
            )],
            1 => vec![
                int(value, 3, SegFlags::default()),
                int(
                    value,
                    13,
                    SegFlags {
                        little: true,
                        ..SegFlags::default()
                    },
                ),
                int(value, 16, SegFlags::default()),
            ],
            2 => vec![int(
                -value,
                32,
                SegFlags {
                    little: true,
                    ..SegFlags::default()
                },
            )],
            3 => vec![
                int(value, 1, SegFlags::default()),
                int(value, 31, SegFlags::default()),
            ],
            4 => vec![
                int(
                    value,
                    17,
                    SegFlags {
                        little: true,
                        ..SegFlags::default()
                    },
                ),
                int(value, 15, SegFlags::default()),
            ],
            5 => vec![int(value, 32, SegFlags::default())],
            6 => vec![
                int(value, 4, SegFlags::default()),
                int(
                    value,
                    24,
                    SegFlags {
                        little: true,
                        ..SegFlags::default()
                    },
                ),
                int(value, 4, SegFlags::default()),
            ],
            _ => vec![
                int(value, 16, SegFlags::default()),
                int(
                    value,
                    16,
                    SegFlags {
                        little: true,
                        ..SegFlags::default()
                    },
                ),
            ],
        };
        let binary = create_bin(&source, &mut heap).unwrap();
        let ctx = invoke_erts_bs_start_match_3(&mut process.c_p(), binary);
        assert!(ctx.ensure_at_least(32, 1));
        let (size, flags) = match n % 8 {
            0 => (
                32,
                SegFlags {
                    little: true,
                    ..SegFlags::default()
                },
            ),
            1 => (3, SegFlags::default()),
            2 => (
                32,
                SegFlags {
                    little: true,
                    signed: true,
                    native: false,
                },
            ),
            3 => (1, SegFlags::default()),
            4 => (
                17,
                SegFlags {
                    little: true,
                    ..SegFlags::default()
                },
            ),
            5 => (32, SegFlags::default()),
            6 => (4, SegFlags::default()),
            _ => (
                16,
                SegFlags {
                    signed: true,
                    ..SegFlags::default()
                },
            ),
        };
        let got = ctx
            .get_integer(size, flags, &mut heap)
            .unwrap()
            .unwrap()
            .as_small()
            .unwrap();
        similar_asserts::assert_eq!(
            (got as u32).to_be_bytes(),
            expected[(n - 1) * 4..n * 4],
            "case {n}"
        );
    }
}

#[test]
fn unsigned_widths_bignums_and_errors() {
    let Ok(reference) = RefErl::shared() else {
        eprintln!("skipping: erl is unavailable");
        return;
    };
    let mut heap = VecHeap::new();
    let mut process = process_with_heap(16_384);
    for bits in 1..=128u64 {
        let value = bits as i64 * 123_456_789;
        for (suffix, flags) in [
            ("big", SegFlags::default()),
            (
                "little",
                SegFlags {
                    little: true,
                    ..SegFlags::default()
                },
            ),
            (
                "native",
                SegFlags {
                    native: true,
                    ..SegFlags::default()
                },
            ),
        ] {
            let expected = reference_bytes(
                reference
                    .eval(&format!("<<{value}:{bits}/unsigned-{suffix}>>"))
                    .unwrap(),
            );
            let binary = create_bin(&[int(value, bits, flags)], &mut heap).unwrap();
            similar_asserts::assert_eq!(
                bytes_and_bits(binary),
                expected,
                "unsigned {bits} {suffix}"
            );
            let ctx = invoke_erts_bs_start_match_3(&mut process.c_p(), binary);
            let got = ctx
                .get_integer(bits as usize, flags, &mut heap)
                .unwrap()
                .unwrap();
            let reference_match = reference.eval(&format!("begin B = <<{value}:{bits}/unsigned-{suffix}>>, <<X:{bits}/unsigned-{suffix}>> = B, X end")).unwrap();
            let expected_number = match reference_match {
                OwnedTerm::Int(n) => n,
                other => panic!("unexpected {other:?}"),
            };
            similar_asserts::assert_eq!(got.as_small(), Some(expected_number));
        }
    }
    let huge = arinsal_etf::BigInt::from_digits(vec![12_345, 0, 1 << 12], false);
    let big = TermBuilder::new(&mut heap)
        .int_from_digits(huge.digits(), huge.is_negative())
        .unwrap();
    for (suffix, flags) in [
        ("big", SegFlags::default()),
        (
            "little",
            SegFlags {
                little: true,
                ..SegFlags::default()
            },
        ),
    ] {
        let segment = Segment {
            ty: SegType::Integer,
            index: 1,
            unit: 1,
            flags,
            value: SegmentValue::Term(big),
            size: SegSize::Units(160),
        };
        let binary = create_bin(&[segment], &mut heap).unwrap();
        let expected = reference_bytes(
            reference
                .eval(&format!("<<((1 bsl 140)+12345):160/{suffix}>>"))
                .unwrap(),
        );
        similar_asserts::assert_eq!(bytes_and_bits(binary), expected);
        let ctx = invoke_erts_bs_start_match_3(&mut process.c_p(), binary);
        let matched = ctx.get_integer(160, flags, &mut heap).unwrap().unwrap();
        let owned = arinsal_term::to_owned(matched).unwrap();
        similar_asserts::assert_eq!(
            match &owned {
                OwnedTerm::BigInt(value) => value.clone(),
                OwnedTerm::Int(value) => arinsal_etf::BigInt::from(*value),
                other => panic!("expected integer: {other:?}"),
            },
            huge
        );
    }
    for ty in [SegType::Utf8, SegType::Utf16, SegType::Utf32] {
        for value in [-1, 0xd800, 0x110000] {
            let segment = Segment {
                ty,
                index: 7,
                unit: 1,
                flags: SegFlags::default(),
                value: SegmentValue::Term(Term::small(value).unwrap()),
                size: SegSize::Units(0),
            };
            // Port of erts/emulator/beam/emu/bs_instrs.tab:716-725 (BS_FAIL_INFO), OTP-29.1.1.
            similar_asserts::assert_eq!(
                create_bin_size(&[segment]),
                Err(arinsal_bits::BitsError::Detailed {
                    segment: 7,
                    reason: "badarg",
                    ty: match ty {
                        SegType::Utf8 => "utf8",
                        SegType::Utf16 => "utf16",
                        SegType::Utf32 => "utf32",
                        _ => unreachable!(),
                    },
                    field: "type",
                    value: Term::small(value).unwrap(),
                })
            );
        }
    }
    let bad_size = Segment {
        ty: SegType::Integer,
        index: 9,
        unit: 1,
        flags: SegFlags::default(),
        value: SegmentValue::Term(Term::small(1).unwrap()),
        size: SegSize::Term(Term::small(-1).unwrap()),
    };
    // Port of erts/emulator/beam/emu/bs_instrs.tab:424-440 (BS_FAIL_INFO), OTP-29.1.1.
    similar_asserts::assert_eq!(
        create_bin_size(&[bad_size]),
        Err(arinsal_bits::BitsError::Detailed {
            segment: 9,
            reason: "badarg",
            ty: "integer",
            field: "size",
            value: Term::small(-1).unwrap(),
        })
    );
    let large_size = Segment {
        size: SegSize::Term(big),
        ..bad_size
    };
    similar_asserts::assert_eq!(
        create_bin_size(&[large_size]),
        Err(arinsal_bits::BitsError::Detailed {
            segment: 9,
            reason: "system_limit",
            ty: "integer",
            field: "size",
            value: big,
        })
    );
}

#[test]
fn matching_short_fields_of_refc_bitstrings_copies_to_the_heap() {
    let reference = RefErl::shared().expect("OTP 29.1.1 reference");
    let expected = reference
        .eval(
            "B = binary:copy(<<171>>, 128), <<_:1011, M:13/bitstring>> = B, \
             {M, erts_debug:flat_size(M)}",
        )
        .expect("reference short bitstring and heap size");
    let mut process = process_with_heap(16_384);
    let mut heap = VecHeap::new();
    let source = TermBuilder::new(&mut heap).binary(&[0xab; 128]);
    let context = invoke_erts_bs_start_match_3(&mut process.c_p(), source);
    assert!(context.skip(1011));
    for field in [
        context.get_tail(&mut heap).unwrap(),
        context.get_binary(13, &mut heap).unwrap().unwrap(),
    ] {
        let value = arinsal_term::to_owned(field).unwrap();
        let words = arinsal_term::size_object(field) as i64;
        similar_asserts::assert_eq!(
            OwnedTerm::Tuple(vec![value, OwnedTerm::Int(words)]),
            expected
        );
    }
}

#[test]
fn matching_binary_tail_utf_and_float_rounding() {
    let Ok(reference) = RefErl::shared() else {
        eprintln!("skipping: erl is unavailable");
        return;
    };
    let mut heap = VecHeap::new();
    let mut process = process_with_heap(16_384);
    let binary = TermBuilder::new(&mut heap).binary(&[0xaa, 0xbb, 0xcc, 0xdd]);
    let ctx = invoke_erts_bs_start_match_3(&mut process.c_p(), binary);
    assert!(ctx.ensure_at_least(8, 8));
    similar_asserts::assert_eq!(
        ctx.get_integer(8, SegFlags::default(), &mut heap)
            .unwrap()
            .unwrap()
            .as_small(),
        Some(0xaa)
    );
    let pos = ctx.position();
    let middle = ctx.get_binary(16, &mut heap).unwrap().unwrap();
    similar_asserts::assert_eq!(
        bytes_and_bits(middle),
        reference_bytes(
            reference
                .eval("<<_:8,M:16/binary-unit:1,_:8>> = <<16#aa,16#bb,16#cc,16#dd>>, M")
                .unwrap()
        )
    );
    assert!(ctx.set_position(pos));
    let tail = ctx.get_tail_unit(8, &mut heap).unwrap().unwrap();
    similar_asserts::assert_eq!(bytes_and_bits(tail), (vec![0xbb, 0xcc, 0xdd], 24));
    similar_asserts::assert_eq!(ctx.position(), pos);
    assert!(ctx.skip(24));
    assert!(ctx.ensure_exactly(0));
    assert!(!ctx.skip(1));
    assert!(!ctx.set_position(33));

    for (expr, bits, value) in [
        ("<<0.333251953125:16/float>>", 16, 0.333251953125),
        ("<<-0.0:16/float-little>>", 16, -0.0),
        ("<<1.0e-10:32/float-little>>", 32, 1.0e-10),
        ("<<1.234567890123:64/float>>", 64, 1.234567890123),
    ] {
        let expected = reference_bytes(reference.eval(expr).unwrap());
        let float = TermBuilder::new(&mut heap).float(value);
        let flags = SegFlags {
            little: expr.contains("little"),
            ..SegFlags::default()
        };
        let segment = Segment {
            ty: SegType::Float,
            index: 1,
            unit: 1,
            flags,
            value: SegmentValue::Term(float),
            size: SegSize::Units(bits),
        };
        let got = create_bin(&[segment], &mut heap).unwrap();
        similar_asserts::assert_eq!(bytes_and_bits(got), expected, "{expr}");
        let ctx = invoke_erts_bs_start_match_3(&mut process.c_p(), got);
        assert!(
            ctx.get_float(bits as usize, flags, &mut heap)
                .unwrap()
                .is_some()
        );
    }
    let invalid = TermBuilder::new(&mut heap).binary(&[0xc0, 0xaf]);
    let ctx = invoke_erts_bs_start_match_3(&mut process.c_p(), invalid);
    assert!(ctx.get_utf8().is_none());
    similar_asserts::assert_eq!(ctx.position(), 0);
}

#[test]
fn utf_match_boundaries_against_erl() {
    let Ok(reference) = RefErl::shared() else {
        eprintln!("skipping: erl is unavailable");
        return;
    };
    let mut heap = VecHeap::new();
    let mut process = process_with_heap(16_384);
    for codepoint in [
        0, 0x7f, 0x80, 0x7ff, 0x800, 0xd7ff, 0xe000, 0xffff, 0x10000, 0x10ffff,
    ] {
        for (suffix, flags) in [
            ("utf8", SegFlags::default()),
            ("utf16", SegFlags::default()),
            (
                "utf16-little",
                SegFlags {
                    little: true,
                    ..SegFlags::default()
                },
            ),
            ("utf32", SegFlags::default()),
            (
                "utf32-little",
                SegFlags {
                    little: true,
                    ..SegFlags::default()
                },
            ),
        ] {
            let (bytes, count) = reference_bytes(
                reference
                    .eval(&format!("<<{codepoint}/{suffix}>>"))
                    .unwrap(),
            );
            let binary = TermBuilder::new(&mut heap).bitstring(&bytes, count);
            let ctx = invoke_erts_bs_start_match_3(&mut process.c_p(), binary);
            let got = if suffix == "utf8" {
                ctx.get_utf8()
            } else if suffix.starts_with("utf16") {
                ctx.get_utf16(flags)
            } else {
                ctx.get_utf32(flags)
            };
            similar_asserts::assert_eq!(
                got.unwrap().as_small(),
                Some(codepoint),
                "{suffix} {codepoint}"
            );
            similar_asserts::assert_eq!(ctx.position(), count);
            assert!(ctx.ensure_exactly(0));
        }
    }
}
