//! Scope-aware, guaranteed-terminating random Erlang module generator for tier2_fuzz.

use crate::ast::*;
use crate::rng::Rng;

const ATOMS: &[&str] = &[
    "a",
    "b",
    "c",
    "d",
    "e",
    "f",
    "g",
    "h",
    "ok",
    "error",
    "true",
    "false",
    "undefined",
    "none",
    "some",
    "left",
    "right",
    "tag0",
    "tag1",
    "tag2",
    "tag3",
    "k0",
    "k1",
    "k2",
    "k3",
    "boom",
];

/// Small maps are ordered by the index of their atoms, and `M#{a := _, b := _}` names the first
/// key that is missing. The index of an atom that modules loaded at boot mention (`a`, `b`)
/// differs from one boot of erl to the next, since they load in parallel: the keys are atoms
/// that `fuzz_worker` creates, in this order, on both nodes.
const MAP_KEYS: &[&str] = &["k0", "k1", "k2", "k3", "k4", "k5", "tag0", "tag1"];

/// Edge-case integers around 60-bit small-int bounds, 32/64-bit bounds, and bignums.
const EDGE_INTS: &[&str] = &[
    "0",
    "1",
    "-1",
    "2",
    "-2",
    "7",
    "-7",
    "16",
    "255",
    "256",
    "-128",
    "32767",
    "-32768",
    "134217727",  // 2^27 - 1
    "-134217728", // -2^27
    "2147483647", // 2^31 - 1
    "-2147483648",
    "4294967295",
    "4294967296",
    "288230376151711743",   // 2^58 - 1
    "576460752303423486",   // MAX_SMALL - 1
    "576460752303423487",   // MAX_SMALL = 2^59 - 1
    "576460752303423488",   // MAX_SMALL + 1 (smallest positive bignum)
    "-576460752303423487",  // MIN_SMALL + 1
    "-576460752303423488",  // MIN_SMALL = -2^59
    "-576460752303423489",  // MIN_SMALL - 1 (largest negative bignum)
    "1152921504606846975",  // 2^60 - 1
    "9223372036854775807",  // 2^63 - 1
    "-9223372036854775808", // -2^63
    "18446744073709551615", // 2^64 - 1
    "18446744073709551616", // 2^64
    "340282366920938463463374607431768211455",
    "-340282366920938463463374607431768211456",
];

const EDGE_FLOATS: &[&str] = &[
    "0.0",
    "-0.0",
    "1.0",
    "-1.0",
    "0.5",
    "-0.5",
    "2.5",
    "1.0e15",
    "-1.0e15",
    "9007199254740992.0", // 2^53
    "9007199254740993.0",
    "1.0e-308",
    "5.0e-324",
    "1.7976931348623157e308",
    "-1.7976931348623157e308",
    "1.0e154",
];

#[derive(Clone, Debug)]
struct FuncSig {
    name: String,
    arity: usize,
    exported: bool,
    kind: FuncKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FuncKind {
    TailRec,
    BinLoop,
    BodyRec,
    SelectInt,
    SelectAtom,
    SelectTuple,
    Guards,
    EdgeArith,
    Compound,
}

struct GenCtx {
    rng: Rng,
    mod_name: String,
    next_var: u32,
    sigs: Vec<FuncSig>,
}

impl GenCtx {
    fn fresh_var(&mut self) -> String {
        let id = self.next_var;
        self.next_var += 1;
        format!("V{id}")
    }

    fn fresh_rec_var(&mut self) -> String {
        let id = self.next_var;
        self.next_var += 1;
        format!("Rec{id}")
    }

    fn gen_atom(&mut self) -> String {
        (*self.rng.pick(ATOMS)).to_string()
    }

    fn gen_edge_int(&mut self) -> String {
        if self.rng.chance(3, 4) {
            (*self.rng.pick(EDGE_INTS)).to_string()
        } else {
            self.rng.range_i64(-1000, 1000).to_string()
        }
    }

    fn gen_small_int(&mut self) -> String {
        self.rng.range_i64(-32, 32).to_string()
    }

    fn gen_edge_float(&mut self) -> String {
        (*self.rng.pick(EDGE_FLOATS)).to_string()
    }

    fn gen_lit(&mut self) -> Lit {
        match self.rng.range(6) {
            0 | 1 => Lit::Int(self.gen_edge_int()),
            2 => Lit::Float(self.gen_edge_float()),
            3 => Lit::Atom(self.gen_atom()),
            4 => Lit::Nil,
            _ => {
                let len = self.rng.range(9);
                let mut bytes = Vec::with_capacity(len);
                for _ in 0..len {
                    bytes.push(self.rng.range(256) as u8);
                }
                Lit::Bytes(bytes)
            }
        }
    }

    fn gen_simple_val_expr(&mut self, depth: usize) -> Expr {
        if depth == 0 {
            return match self.rng.range(8) {
                0..=5 => Expr::Lit(self.gen_lit()),
                6 => {
                    // Non-byte-aligned bitstring literal
                    let bits = self.rng.range(15) + 1;
                    let val = self.rng.range(256);
                    Expr::BinConstruct(vec![BinExprSeg {
                        expr: Expr::Lit(Lit::Int(val.to_string())),
                        size: Some(Expr::Lit(Lit::Int(bits.to_string()))),
                        ty: BinSegType::Integer {
                            signed: false,
                            little: false,
                        },
                    }])
                }
                _ => Expr::FunRefRemote("erlang".into(), "abs".into(), 1),
            };
        }
        match self.rng.range(11) {
            0..=3 => Expr::Lit(self.gen_lit()),
            4 => {
                // Proper list
                let len = self.rng.range(5);
                let elems = (0..len)
                    .map(|_| self.gen_simple_val_expr(depth - 1))
                    .collect();
                Expr::List(elems)
            }
            5 => {
                // Improper list
                Expr::Cons(
                    Box::new(self.gen_simple_val_expr(depth - 1)),
                    Box::new(self.gen_simple_val_expr(depth - 1)),
                )
            }
            6 => {
                // Tuple arity 0..5
                let len = self.rng.range(6);
                let elems = (0..len)
                    .map(|_| self.gen_simple_val_expr(depth - 1))
                    .collect();
                Expr::Tuple(elems)
            }
            7 => {
                // Map (small 0..5 keys, occasionally 35 keys to exercise HAMT)
                let len = if self.rng.chance(1, 20) {
                    35
                } else {
                    self.rng.range(5)
                };
                let mut entries = Vec::with_capacity(len);
                for i in 0..len {
                    let k = if len > 8 {
                        Expr::Lit(Lit::Int(i.to_string()))
                    } else if self.rng.chance(2, 3) {
                        Expr::Lit(Lit::Atom((*self.rng.pick(MAP_KEYS)).to_string()))
                    } else {
                        Expr::Lit(self.gen_lit())
                    };
                    let v = self.gen_simple_val_expr(depth - 1);
                    entries.push((k, v));
                }
                Expr::MapNew(entries)
            }
            8 => {
                // Constructed binary / bitstring with mixed segments
                let n = self.rng.range(4) + 1;
                let mut segs = Vec::with_capacity(n);
                for _ in 0..n {
                    segs.push(self.gen_const_bin_seg());
                }
                Expr::BinConstruct(segs)
            }
            9 => {
                // Simple anonymous fun
                let v = self.fresh_var();
                let delta = self.gen_small_int();
                Expr::AnonFun(
                    None,
                    vec![
                        Clause {
                            patterns: vec![Pattern::Var(v.clone())],
                            guard: Some(Guard {
                                or_branches: vec![vec![GuardExpr::Bif(
                                    "is_number".into(),
                                    vec![GuardExpr::Var(v.clone())],
                                )]],
                            }),
                            body: vec![Expr::Binary(
                                BinOp::Add,
                                Box::new(Expr::Var(v.clone())),
                                Box::new(Expr::Lit(Lit::Int(delta))),
                            )],
                        },
                        Clause {
                            patterns: vec![Pattern::Var(v.clone())],
                            guard: None,
                            body: vec![Expr::Tuple(vec![
                                Expr::Lit(Lit::Atom("other".into())),
                                Expr::Var(v),
                            ])],
                        },
                    ],
                )
            }
            _ => Expr::FunRefRemote("erlang".into(), "is_integer".into(), 1),
        }
    }

    fn gen_const_bin_seg(&mut self) -> BinExprSeg {
        match self.rng.range(5) {
            0 | 1 => {
                let sz = *[1, 3, 5, 7, 8, 12, 16, 24, 32, 64]
                    .get(self.rng.range(10))
                    .unwrap();
                BinExprSeg {
                    expr: Expr::Lit(Lit::Int(self.gen_edge_int())),
                    size: Some(Expr::Lit(Lit::Int(sz.to_string()))),
                    ty: BinSegType::Integer {
                        signed: self.rng.chance(1, 2),
                        little: self.rng.chance(1, 2),
                    },
                }
            }
            2 => {
                let sz = *[32, 64].get(self.rng.range(2)).unwrap();
                BinExprSeg {
                    expr: Expr::Lit(Lit::Float(self.gen_edge_float())),
                    size: Some(Expr::Lit(Lit::Int(sz.to_string()))),
                    ty: BinSegType::Float {
                        little: self.rng.chance(1, 2),
                    },
                }
            }
            3 => {
                // Valid UTF-8 codepoint
                let cp = *[65, 97, 233, 955, 128640].get(self.rng.range(5)).unwrap();
                BinExprSeg {
                    expr: Expr::Lit(Lit::Int(cp.to_string())),
                    size: None,
                    ty: BinSegType::Utf8,
                }
            }
            _ => {
                let len = self.rng.range(6) + 1;
                let bytes = (0..len).map(|_| self.rng.range(256) as u8).collect();
                BinExprSeg {
                    expr: Expr::Lit(Lit::Bytes(bytes)),
                    size: None,
                    ty: BinSegType::Binary,
                }
            }
        }
    }

    fn gen_pattern(
        &mut self,
        scope: &[String],
        bound: &mut Vec<String>,
        depth: usize,
        allow_existing: bool,
    ) -> Pattern {
        if depth == 0 {
            return match self.rng.range(5) {
                0 => Pattern::Wild,
                1 | 2 => {
                    let v = self.fresh_var();
                    bound.push(v.clone());
                    Pattern::Var(v)
                }
                3 if allow_existing && !scope.is_empty() => {
                    Pattern::Var(self.rng.pick(scope).clone())
                }
                _ => Pattern::Lit(self.gen_lit()),
            };
        }
        match self.rng.range(9) {
            0 => Pattern::Wild,
            1 | 2 => {
                let v = self.fresh_var();
                bound.push(v.clone());
                Pattern::Var(v)
            }
            3 => Pattern::Lit(self.gen_lit()),
            4 => {
                let h = self.gen_pattern(scope, bound, depth - 1, allow_existing);
                let t = self.gen_pattern(scope, bound, depth - 1, allow_existing);
                Pattern::Cons(Box::new(h), Box::new(t))
            }
            5 => {
                let n = self.rng.range(4);
                let elems = (0..n)
                    .map(|_| self.gen_pattern(scope, bound, depth - 1, allow_existing))
                    .collect();
                Pattern::Tuple(elems)
            }
            6 => {
                // Map pattern #{k := Pat}
                let n = self.rng.range(3) + 1;
                let mut entries = Vec::with_capacity(n);
                for _ in 0..n {
                    let k = if allow_existing && !scope.is_empty() && self.rng.chance(1, 4) {
                        MapKey::Var(self.rng.pick(scope).clone())
                    } else {
                        MapKey::Lit(Lit::Atom((*self.rng.pick(MAP_KEYS)).to_string()))
                    };
                    let vp = self.gen_pattern(scope, bound, depth - 1, allow_existing);
                    entries.push((k, vp));
                }
                Pattern::Map(entries)
            }
            7 => {
                // Binary pattern with integer/float/utf8 + rest
                let mut segs = Vec::new();
                let n = self.rng.range(2) + 1;
                for _ in 0..n {
                    let v = self.fresh_var();
                    bound.push(v.clone());
                    match self.rng.range(4) {
                        0 | 1 => {
                            let sz = *[1, 4, 8, 12, 16, 32].get(self.rng.range(6)).unwrap();
                            segs.push(BinPatSeg {
                                pat: Pattern::Var(v),
                                size: Some(BinSize::Lit(sz)),
                                ty: BinSegType::Integer {
                                    signed: self.rng.chance(1, 2),
                                    little: self.rng.chance(1, 2),
                                },
                            });
                        }
                        2 => {
                            segs.push(BinPatSeg {
                                pat: Pattern::Var(v),
                                size: Some(BinSize::Lit(64)),
                                ty: BinSegType::Float {
                                    little: self.rng.chance(1, 2),
                                },
                            });
                        }
                        _ => {
                            segs.push(BinPatSeg {
                                pat: Pattern::Var(v),
                                size: None,
                                ty: BinSegType::Utf8,
                            });
                        }
                    }
                }
                if self.rng.chance(3, 4) {
                    let rest = self.fresh_var();
                    bound.push(rest.clone());
                    segs.push(BinPatSeg {
                        pat: Pattern::Var(rest),
                        size: None,
                        ty: if self.rng.chance(2, 3) {
                            BinSegType::Binary
                        } else {
                            BinSegType::Bitstring
                        },
                    });
                }
                Pattern::Binary(segs)
            }
            _ => {
                // Alias pattern V = Pat
                let v = self.fresh_var();
                bound.push(v.clone());
                let inner = self.gen_pattern(scope, bound, depth - 1, allow_existing);
                Pattern::Match(Box::new(Pattern::Var(v)), Box::new(inner))
            }
        }
    }

    fn gen_guard(&mut self, scope: &[String]) -> Guard {
        let num_or = if self.rng.chance(1, 4) { 2 } else { 1 };
        let mut or_branches = Vec::with_capacity(num_or);
        for _ in 0..num_or {
            let num_and = self.rng.range(2) + 1;
            let mut ands = Vec::with_capacity(num_and);
            for _ in 0..num_and {
                ands.push(self.gen_guard_test(scope, 2));
            }
            or_branches.push(ands);
        }
        Guard { or_branches }
    }

    fn gen_guard_val(&mut self, scope: &[String], depth: usize) -> GuardExpr {
        if depth == 0 || scope.is_empty() {
            if !scope.is_empty() && self.rng.chance(2, 3) {
                return GuardExpr::Var(self.rng.pick(scope).clone());
            }
            return GuardExpr::Lit(self.gen_lit());
        }
        match self.rng.range(13) {
            0..=3 => GuardExpr::Var(self.rng.pick(scope).clone()),
            4 => GuardExpr::Lit(self.gen_lit()),
            5 => {
                let op = *self.rng.pick(&[
                    BinOp::Add,
                    BinOp::Sub,
                    BinOp::Mul,
                    BinOp::Div,
                    BinOp::Rem,
                    BinOp::Band,
                    BinOp::Bor,
                    BinOp::Bxor,
                    BinOp::Bsr,
                ]);
                let l = self.gen_guard_val(scope, depth - 1);
                let r = self.gen_guard_val(scope, depth - 1);
                GuardExpr::Binary(op, Box::new(l), Box::new(r))
            }
            6 => {
                // Bounded bsl in guard
                let l = self.gen_guard_val(scope, depth - 1);
                let sh = self.rng.range(64).to_string();
                GuardExpr::Binary(
                    BinOp::Bsl,
                    Box::new(l),
                    Box::new(GuardExpr::Lit(Lit::Int(sh))),
                )
            }
            7 => {
                let bif = *self.rng.pick(&[
                    "abs",
                    "trunc",
                    "round",
                    "floor",
                    "ceil",
                    "tuple_size",
                    "map_size",
                    "byte_size",
                    "bit_size",
                    "length",
                    "hd",
                    "tl",
                ]);
                let a = self.gen_guard_val(scope, depth - 1);
                GuardExpr::Bif(bif.into(), vec![a])
            }
            8 => {
                let bif = *self.rng.pick(&["min", "max", "element", "map_get"]);
                let a = if bif == "element" {
                    GuardExpr::Lit(Lit::Int((self.rng.range(3) + 1).to_string()))
                } else {
                    self.gen_guard_val(scope, depth - 1)
                };
                let b = self.gen_guard_val(scope, depth - 1);
                GuardExpr::Bif(bif.into(), vec![a, b])
            }
            9 => {
                let op = *self.rng.pick(&[UnOp::Minus, UnOp::Bnot]);
                GuardExpr::Unary(op, Box::new(self.gen_guard_val(scope, depth - 1)))
            }
            10 => GuardExpr::Tuple(vec![
                self.gen_guard_val(scope, depth - 1),
                self.gen_guard_val(scope, 0),
            ]),
            11 => GuardExpr::Cons(
                Box::new(self.gen_guard_val(scope, depth - 1)),
                Box::new(GuardExpr::Lit(Lit::Nil)),
            ),
            _ => GuardExpr::Map(vec![(
                GuardExpr::Lit(Lit::Atom((*self.rng.pick(MAP_KEYS)).to_string())),
                self.gen_guard_val(scope, 0),
            )]),
        }
    }

    fn gen_guard_test(&mut self, scope: &[String], depth: usize) -> GuardExpr {
        if depth == 0 {
            let v = if !scope.is_empty() {
                GuardExpr::Var(self.rng.pick(scope).clone())
            } else {
                GuardExpr::Lit(self.gen_lit())
            };
            let pred = *self.rng.pick(&[
                "is_integer",
                "is_float",
                "is_number",
                "is_atom",
                "is_list",
                "is_tuple",
                "is_map",
                "is_binary",
                "is_bitstring",
                "is_boolean",
                "is_function",
                "is_pid",
                "is_reference",
                "is_port",
            ]);
            return GuardExpr::Bif(pred.into(), vec![v]);
        }
        match self.rng.range(7) {
            0 | 1 => {
                // Type test BIF
                let v = self.gen_guard_val(scope, depth - 1);
                if self.rng.chance(1, 10) {
                    let arity = GuardExpr::Lit(Lit::Int(self.rng.range(3).to_string()));
                    GuardExpr::Bif("is_function".into(), vec![v, arity])
                } else if self.rng.chance(1, 10) {
                    let k = GuardExpr::Lit(Lit::Atom((*self.rng.pick(MAP_KEYS)).to_string()));
                    GuardExpr::Bif("is_map_key".into(), vec![k, v])
                } else {
                    let pred = *self.rng.pick(&[
                        "is_integer",
                        "is_float",
                        "is_number",
                        "is_atom",
                        "is_list",
                        "is_tuple",
                        "is_map",
                        "is_binary",
                        "is_bitstring",
                        "is_boolean",
                        "is_function",
                        "is_pid",
                        "is_reference",
                        "is_port",
                    ]);
                    GuardExpr::Bif(pred.into(), vec![v])
                }
            }
            2 | 3 => {
                // Comparison
                let op = *self.rng.pick(&[
                    BinOp::Eq,
                    BinOp::Neq,
                    BinOp::ExactEq,
                    BinOp::ExactNeq,
                    BinOp::Lt,
                    BinOp::Le,
                    BinOp::Gt,
                    BinOp::Ge,
                ]);
                let l = self.gen_guard_val(scope, depth - 1);
                let r = self.gen_guard_val(scope, depth - 1);
                GuardExpr::Binary(op, Box::new(l), Box::new(r))
            }
            4 => {
                // Boolean combinator
                let op = *self.rng.pick(&[BinOp::AndAlso, BinOp::OrElse, BinOp::Xor]);
                let l = self.gen_guard_test(scope, depth - 1);
                let r = self.gen_guard_test(scope, depth - 1);
                GuardExpr::Binary(op, Box::new(l), Box::new(r))
            }
            5 => GuardExpr::Unary(UnOp::Not, Box::new(self.gen_guard_test(scope, depth - 1))),
            _ => {
                // Guard binary_part comparison
                let b = self.gen_guard_val(scope, 0);
                let part = GuardExpr::Bif(
                    "binary_part".into(),
                    vec![
                        b,
                        GuardExpr::Lit(Lit::Int("0".into())),
                        GuardExpr::Lit(Lit::Int("1".into())),
                    ],
                );
                GuardExpr::Binary(
                    BinOp::ExactNeq,
                    Box::new(part),
                    Box::new(GuardExpr::Lit(Lit::Bytes(vec![0]))),
                )
            }
        }
    }

    fn gen_body(&mut self, func_idx: usize, scope: &[String], depth: usize) -> Vec<Expr> {
        let mut cur_scope = scope.to_vec();
        let n_stmts = if depth > 1 { self.rng.range(3) } else { 0 };
        let mut stmts = Vec::with_capacity(n_stmts + 1);
        for _ in 0..n_stmts {
            let v = self.fresh_var();
            let rhs = self.gen_expr(func_idx, &cur_scope, depth - 1);
            stmts.push(Expr::Match(Pattern::Var(v.clone()), Box::new(rhs)));
            cur_scope.push(v);
        }
        stmts.push(self.gen_expr(func_idx, &cur_scope, depth));
        stmts
    }

    fn gen_expr(&mut self, func_idx: usize, scope: &[String], depth: usize) -> Expr {
        if depth == 0 {
            if !scope.is_empty() && self.rng.chance(3, 5) {
                return Expr::Var(self.rng.pick(scope).clone());
            }
            return self.gen_simple_val_expr(1);
        }

        match self.rng.range(28) {
            0..=2 => {
                if !scope.is_empty() && self.rng.chance(2, 3) {
                    Expr::Var(self.rng.pick(scope).clone())
                } else {
                    self.gen_simple_val_expr(1)
                }
            }
            3..=5 => {
                // Arithmetic / bitwise / comparison / boolean / list ops
                let op = *self.rng.pick(&[
                    BinOp::Add,
                    BinOp::Sub,
                    BinOp::Mul,
                    BinOp::Div,
                    BinOp::Rem,
                    BinOp::FDiv,
                    BinOp::Band,
                    BinOp::Bor,
                    BinOp::Bxor,
                    BinOp::Bsl,
                    BinOp::Bsr,
                    BinOp::Eq,
                    BinOp::Neq,
                    BinOp::ExactEq,
                    BinOp::ExactNeq,
                    BinOp::Lt,
                    BinOp::Le,
                    BinOp::Gt,
                    BinOp::Ge,
                    BinOp::AndAlso,
                    BinOp::OrElse,
                    BinOp::Xor,
                    BinOp::ListAppend,
                    BinOp::ListSub,
                ]);
                let l = self.gen_expr(func_idx, scope, depth - 1);
                let r = if op == BinOp::Bsl {
                    // Always bound bsl shift so we never allocate gigabytes
                    let sh = self.rng.range(129) as i64 - 4;
                    Expr::Lit(Lit::Int(sh.to_string()))
                } else if matches!(op, BinOp::ListAppend | BinOp::ListSub) {
                    self.gen_small_list_expr(func_idx, scope, depth - 1)
                } else {
                    self.gen_expr(func_idx, scope, depth - 1)
                };
                Expr::Binary(op, Box::new(l), Box::new(r))
            }
            6 => {
                // Unary op
                let op = *self
                    .rng
                    .pick(&[UnOp::Plus, UnOp::Minus, UnOp::Bnot, UnOp::Not]);
                Expr::Unary(op, Box::new(self.gen_expr(func_idx, scope, depth - 1)))
            }
            7 => {
                // Tuple or list construction
                if self.rng.chance(1, 2) {
                    let n = self.rng.range(5);
                    let elems = (0..n)
                        .map(|_| self.gen_expr(func_idx, scope, depth - 1))
                        .collect();
                    Expr::Tuple(elems)
                } else if self.rng.chance(1, 2) {
                    let h = self.gen_expr(func_idx, scope, depth - 1);
                    let t = self.gen_expr(func_idx, scope, depth - 1);
                    Expr::Cons(Box::new(h), Box::new(t))
                } else {
                    self.gen_small_list_expr(func_idx, scope, depth - 1)
                }
            }
            8 => {
                // Map construction or update
                if self.rng.chance(1, 2) {
                    let n = self.rng.range(4);
                    let entries = (0..n)
                        .map(|_| {
                            let k = if self.rng.chance(2, 3) {
                                Expr::Lit(Lit::Atom((*self.rng.pick(MAP_KEYS)).to_string()))
                            } else {
                                self.gen_expr(func_idx, scope, depth - 1)
                            };
                            let v = self.gen_expr(func_idx, scope, depth - 1);
                            (k, v)
                        })
                        .collect();
                    Expr::MapNew(entries)
                } else {
                    let base = self.gen_expr(func_idx, scope, depth - 1);
                    let n = self.rng.range(2) + 1;
                    let entries = (0..n)
                        .map(|_| {
                            let k = Expr::Lit(Lit::Atom((*self.rng.pick(MAP_KEYS)).to_string()));
                            let op = if self.rng.chance(2, 3) {
                                MapOp::Assoc
                            } else {
                                MapOp::Exact
                            };
                            let v = self.gen_expr(func_idx, scope, depth - 1);
                            (k, op, v)
                        })
                        .collect();
                    Expr::MapUpdate(Box::new(base), entries)
                }
            }
            9 => {
                // Binary / bitstring construction
                let n = self.rng.range(3) + 1;
                let mut segs = Vec::with_capacity(n);
                for _ in 0..n {
                    match self.rng.range(4) {
                        0 | 1 => {
                            let sz = *[1, 4, 7, 8, 12, 16, 32, 64].get(self.rng.range(8)).unwrap();
                            segs.push(BinExprSeg {
                                expr: self.gen_expr(func_idx, scope, depth - 1),
                                size: Some(Expr::Lit(Lit::Int(sz.to_string()))),
                                ty: BinSegType::Integer {
                                    signed: self.rng.chance(1, 2),
                                    little: self.rng.chance(1, 2),
                                },
                            });
                        }
                        2 => {
                            let sz = *[32, 64].get(self.rng.range(2)).unwrap();
                            segs.push(BinExprSeg {
                                expr: self.gen_expr(func_idx, scope, depth - 1),
                                size: Some(Expr::Lit(Lit::Int(sz.to_string()))),
                                ty: BinSegType::Float {
                                    little: self.rng.chance(1, 2),
                                },
                            });
                        }
                        _ => segs.push(self.gen_const_bin_seg()),
                    }
                }
                Expr::BinConstruct(segs)
            }
            10 | 11 => {
                // case expression with patterns + guards
                let scrut = self.gen_expr(func_idx, scope, depth - 1);
                let n_clauses = self.rng.range(3) + 2;
                let mut clauses = Vec::with_capacity(n_clauses);
                for i in 0..n_clauses {
                    let mut bound = Vec::new();
                    let pat = if i + 1 == n_clauses && self.rng.chance(4, 5) {
                        let v = self.fresh_var();
                        bound.push(v.clone());
                        Pattern::Var(v)
                    } else {
                        self.gen_pattern(scope, &mut bound, 1, true)
                    };
                    let mut cscope = scope.to_vec();
                    cscope.extend(bound);
                    let guard = if i + 1 == n_clauses && self.rng.chance(4, 5) {
                        None
                    } else if self.rng.chance(1, 2) {
                        Some(self.gen_guard(&cscope))
                    } else {
                        None
                    };
                    let body = self.gen_body(func_idx, &cscope, depth - 1);
                    clauses.push(CaseClause {
                        pattern: pat,
                        guard,
                        body,
                    });
                }
                Expr::Case(Box::new(scrut), clauses)
            }
            12 => {
                // if expression
                let n = self.rng.range(3) + 1;
                let mut clauses = Vec::with_capacity(n + 1);
                for _ in 0..n {
                    let g = self.gen_guard(scope);
                    let body = self.gen_body(func_idx, scope, depth - 1);
                    clauses.push(IfClause { guard: g, body });
                }
                if self.rng.chance(4, 5) {
                    clauses.push(IfClause {
                        guard: Guard {
                            or_branches: vec![vec![GuardExpr::Lit(Lit::Atom("true".into()))]],
                        },
                        body: self.gen_body(func_idx, scope, depth - 1),
                    });
                }
                Expr::If(clauses)
            }
            13 | 14 => {
                // Local or remote call to a higher-indexed function in this module (DAG => terminates!)
                let higher: Vec<usize> = ((func_idx + 1)..self.sigs.len()).collect();
                if !higher.is_empty() {
                    let target_idx = *self.rng.pick(&higher);
                    let sig = self.sigs[target_idx].clone();
                    let args = self.gen_call_args_for_sig(func_idx, &sig, scope, depth - 1);
                    if sig.exported && self.rng.chance(1, 3) {
                        Expr::RemoteCall(self.mod_name.clone(), sig.name, args)
                    } else {
                        Expr::LocalCall(sig.name, args)
                    }
                } else {
                    self.gen_stdlib_call(func_idx, scope, depth - 1)
                }
            }
            15 | 16 => self.gen_stdlib_call(func_idx, scope, depth - 1),
            17 | 18 => {
                // Fun creation + immediate or indirect call (including closure & named recursive fun!)
                if self.rng.chance(1, 3) {
                    // Named recursive fun with bounded Fuel!
                    let rec = self.fresh_rec_var();
                    let fuel_v = self.fresh_var();
                    let acc_v = self.fresh_var();
                    let mut cscope = scope.to_vec();
                    cscope.push(fuel_v.clone());
                    cscope.push(acc_v.clone());
                    let step_expr = self.gen_expr(func_idx, &cscope, depth.saturating_sub(2));
                    let next_acc = Expr::Tuple(vec![Expr::Var(acc_v.clone()), step_expr]);
                    let fun_expr = Expr::AnonFun(
                        Some(rec.clone()),
                        vec![
                            Clause {
                                patterns: vec![
                                    Pattern::Var(fuel_v.clone()),
                                    Pattern::Var(acc_v.clone()),
                                ],
                                guard: Some(Guard {
                                    or_branches: vec![vec![GuardExpr::Binary(
                                        BinOp::Le,
                                        Box::new(GuardExpr::Var(fuel_v.clone())),
                                        Box::new(GuardExpr::Lit(Lit::Int("0".into()))),
                                    )]],
                                }),
                                body: vec![Expr::Var(acc_v.clone())],
                            },
                            Clause {
                                patterns: vec![Pattern::Var(fuel_v.clone()), Pattern::Var(acc_v)],
                                guard: None,
                                body: vec![Expr::FunCall(
                                    Box::new(Expr::Var(rec)),
                                    vec![
                                        Expr::Binary(
                                            BinOp::Sub,
                                            Box::new(Expr::Var(fuel_v)),
                                            Box::new(Expr::Lit(Lit::Int("1".into()))),
                                        ),
                                        if self.rng.chance(1, 2) {
                                            next_acc
                                        } else {
                                            self.gen_expr(func_idx, &cscope, 0)
                                        },
                                    ],
                                )],
                            },
                        ],
                    );
                    let init_fuel = self.rng.range(8) as i64;
                    let init_acc = self.gen_expr(func_idx, scope, depth - 1);
                    Expr::FunCall(
                        Box::new(fun_expr),
                        vec![Expr::Lit(Lit::Int(init_fuel.to_string())), init_acc],
                    )
                } else {
                    // Closure capturing outer scope variables
                    let arity = self.rng.range(3);
                    let mut params = Vec::with_capacity(arity);
                    let mut fscope = scope.to_vec();
                    for _ in 0..arity {
                        let pv = self.fresh_var();
                        fscope.push(pv.clone());
                        params.push(Pattern::Var(pv));
                    }
                    let body = self.gen_body(func_idx, &fscope, depth - 1);
                    let fun_expr = Expr::AnonFun(
                        None,
                        vec![Clause {
                            patterns: params,
                            guard: None,
                            body,
                        }],
                    );
                    if self.rng.chance(3, 4) {
                        let args = (0..arity)
                            .map(|_| self.gen_expr(func_idx, scope, depth - 1))
                            .collect();
                        Expr::FunCall(Box::new(fun_expr), args)
                    } else {
                        // Return the closure itself as a term!
                        fun_expr
                    }
                }
            }
            19 | 20 => {
                // try / of / catch / after
                let body = self.gen_body(func_idx, scope, depth - 1);
                let of_clauses = if self.rng.chance(1, 3) {
                    let v = self.fresh_var();
                    let mut oscope = scope.to_vec();
                    oscope.push(v.clone());
                    vec![CaseClause {
                        pattern: Pattern::Var(v),
                        guard: None,
                        body: self.gen_body(func_idx, &oscope, depth - 1),
                    }]
                } else {
                    Vec::new()
                };
                let cls_id = self.next_var;
                self.next_var += 1;
                let reason_v = self.fresh_var();
                let stack_v = self.fresh_var();
                let mut cscope = scope.to_vec();
                cscope.push(reason_v.clone());
                let (cls, use_cls_var) = match self.rng.range(5) {
                    0 => (CatchClass::Error, false),
                    1 => (CatchClass::Exit, false),
                    2 => (CatchClass::Throw, false),
                    3 => (CatchClass::Any, false),
                    _ => (CatchClass::Var(cls_id), true),
                };
                if use_cls_var {
                    cscope.push(format!("Cls{cls_id}"));
                }
                let want_stack = self.rng.chance(1, 2);
                let catch_body = if want_stack && self.rng.chance(1, 2) {
                    // Inspect stack depth or re-raise with erlang:raise/3!
                    if use_cls_var && self.rng.chance(1, 4) {
                        vec![Expr::RemoteCall(
                            "erlang".into(),
                            "raise".into(),
                            vec![
                                Expr::Var(format!("Cls{cls_id}")),
                                Expr::Var(reason_v.clone()),
                                Expr::Var(stack_v.clone()),
                            ],
                        )]
                    } else {
                        vec![Expr::Tuple(vec![
                            Expr::Lit(Lit::Atom("caught".into())),
                            Expr::Var(reason_v.clone()),
                            Expr::RemoteCall(
                                "erlang".into(),
                                "length".into(),
                                vec![Expr::Var(stack_v.clone())],
                            ),
                        ])]
                    }
                } else {
                    self.gen_body(func_idx, &cscope, depth - 1)
                };
                let catch_clauses = vec![CatchClause {
                    class: cls,
                    reason: Pattern::Var(reason_v),
                    stack_var: if want_stack { Some(stack_v) } else { None },
                    guard: None,
                    body: catch_body,
                }];
                let after = if self.rng.chance(1, 3) {
                    vec![self.gen_expr(func_idx, scope, 0)]
                } else {
                    Vec::new()
                };
                Expr::Try {
                    body,
                    of_clauses,
                    catch_clauses,
                    after,
                }
            }
            21 => {
                // Old-style catch
                Expr::OldCatch(Box::new(self.gen_expr(func_idx, scope, depth - 1)))
            }
            22 => {
                // Deliberate exception (error / throw / exit / badmatch / badfun)
                match self.rng.range(5) {
                    0 => Expr::RemoteCall(
                        "erlang".into(),
                        "error".into(),
                        vec![self.gen_expr(func_idx, scope, depth - 1)],
                    ),
                    1 => Expr::RemoteCall(
                        "erlang".into(),
                        "throw".into(),
                        vec![self.gen_expr(func_idx, scope, depth - 1)],
                    ),
                    2 => Expr::RemoteCall(
                        "erlang".into(),
                        "exit".into(),
                        vec![self.gen_expr(func_idx, scope, depth - 1)],
                    ),
                    3 => Expr::Match(
                        Pattern::Lit(Lit::Atom("boom".into())),
                        Box::new(self.gen_expr(func_idx, scope, depth - 1)),
                    ),
                    _ => Expr::FunCall(
                        Box::new(self.gen_expr(func_idx, scope, 0)),
                        vec![Expr::Lit(Lit::Int("1".into()))],
                    ),
                }
            }
            23 => {
                // List comprehension over a small list
                let v = self.fresh_var();
                let mut lscope = scope.to_vec();
                lscope.push(v.clone());
                let elem = self.gen_expr(func_idx, &lscope, depth - 1);
                let list = self.gen_small_list_expr(func_idx, scope, depth - 1);
                let filter = if self.rng.chance(1, 2) {
                    Some(Box::new(Expr::RemoteCall(
                        "erlang".into(),
                        "is_integer".into(),
                        vec![Expr::Var(v.clone())],
                    )))
                } else {
                    None
                };
                Expr::ListComp {
                    elem: Box::new(elem),
                    var: v,
                    list: Box::new(list),
                    filter,
                }
            }
            24 => {
                // Binary comprehension: << <<(X bxor K):B>> || <<X:B>> <= Src >>
                let v = self.fresh_var();
                let bits = *[4, 8, 16].get(self.rng.range(3)).unwrap();
                let mask = self.rng.range(255) as i64;
                let elem = Expr::Binary(
                    BinOp::Bxor,
                    Box::new(Expr::Var(v.clone())),
                    Box::new(Expr::Lit(Lit::Int(mask.to_string()))),
                );
                let len = self.rng.range(8) + 1;
                let bytes = (0..len).map(|_| self.rng.range(256) as u8).collect();
                let src = if !scope.is_empty() && self.rng.chance(1, 3) {
                    Expr::Var(self.rng.pick(scope).clone())
                } else {
                    Expr::Lit(Lit::Bytes(bytes))
                };
                Expr::BinComp {
                    elem: Box::new(elem),
                    var: v,
                    bits,
                    src: Box::new(src),
                }
            }
            25 => {
                // Deterministic self-send + receive ... after 0 (exercises ReceiveOrYield exits!)
                let tag = format!("tag{}", self.rng.range(4));
                let payload = self.gen_expr(func_idx, scope, depth - 1);
                let bv = self.fresh_var();
                let mut rscope = scope.to_vec();
                rscope.push(bv.clone());
                let guard = if self.rng.chance(1, 2) {
                    Some(self.gen_guard(&rscope))
                } else {
                    None
                };
                let match_body = self.gen_body(func_idx, &rscope, depth - 1);
                let timeout_body = self.gen_body(func_idx, scope, depth - 1);
                Expr::SelfSendRecv {
                    tag,
                    payload: Box::new(payload),
                    bind_var: bv,
                    guard,
                    match_body,
                    timeout_body,
                }
            }
            26 => {
                // begin ... end block with local binding
                let body = self.gen_body(func_idx, scope, depth - 1);
                Expr::Block(body)
            }
            _ => {
                // Local fun ref (`fun fJ/A`) invoked directly or passed to lists:map/foldl
                let higher: Vec<usize> = ((func_idx + 1)..self.sigs.len()).collect();
                if !higher.is_empty() {
                    let target_idx = *self.rng.pick(&higher);
                    let sig = self.sigs[target_idx].clone();
                    let fref = Expr::FunRefLocal(sig.name.clone(), sig.arity);
                    if self.rng.chance(2, 3) {
                        let args = self.gen_call_args_for_sig(func_idx, &sig, scope, depth - 1);
                        Expr::FunCall(Box::new(fref), args)
                    } else {
                        fref
                    }
                } else {
                    // lists:foldl with closure over small list
                    let xv = self.fresh_var();
                    let av = self.fresh_var();
                    let mut fscope = scope.to_vec();
                    fscope.push(xv.clone());
                    fscope.push(av.clone());
                    let fbody = vec![Expr::Tuple(vec![
                        Expr::Var(xv.clone()),
                        Expr::Var(av.clone()),
                    ])];
                    let fun_e = Expr::AnonFun(
                        None,
                        vec![Clause {
                            patterns: vec![Pattern::Var(xv), Pattern::Var(av)],
                            guard: None,
                            body: fbody,
                        }],
                    );
                    let init = self.gen_expr(func_idx, scope, 0);
                    let lst = self.gen_small_list_expr(func_idx, scope, 0);
                    Expr::RemoteCall("lists".into(), "foldl".into(), vec![fun_e, init, lst])
                }
            }
        }
    }

    fn gen_small_list_expr(&mut self, func_idx: usize, scope: &[String], depth: usize) -> Expr {
        let len = self.rng.range(5);
        let elems = (0..len)
            .map(|_| self.gen_expr(func_idx, scope, depth.min(1)))
            .collect();
        Expr::List(elems)
    }

    fn gen_stdlib_call(&mut self, func_idx: usize, scope: &[String], depth: usize) -> Expr {
        match self.rng.range(18) {
            0 => Expr::RemoteCall(
                "erlang".into(),
                "abs".into(),
                vec![self.gen_expr(func_idx, scope, depth)],
            ),
            1 => Expr::RemoteCall(
                "erlang".into(),
                "min".into(),
                vec![
                    self.gen_expr(func_idx, scope, depth),
                    self.gen_expr(func_idx, scope, depth),
                ],
            ),
            2 => Expr::RemoteCall(
                "erlang".into(),
                "max".into(),
                vec![
                    self.gen_expr(func_idx, scope, depth),
                    self.gen_expr(func_idx, scope, depth),
                ],
            ),
            3 => Expr::RemoteCall(
                "erlang".into(),
                "element".into(),
                vec![
                    Expr::Lit(Lit::Int((self.rng.range(3) + 1).to_string())),
                    self.gen_expr(func_idx, scope, depth),
                ],
            ),
            4 => Expr::RemoteCall(
                "erlang".into(),
                "setelement".into(),
                vec![
                    Expr::Lit(Lit::Int((self.rng.range(3) + 1).to_string())),
                    self.gen_expr(func_idx, scope, depth),
                    self.gen_expr(func_idx, scope, 0),
                ],
            ),
            5 => Expr::RemoteCall(
                "erlang".into(),
                "tuple_to_list".into(),
                vec![self.gen_expr(func_idx, scope, depth)],
            ),
            6 => Expr::RemoteCall(
                "erlang".into(),
                "list_to_tuple".into(),
                vec![self.gen_expr(func_idx, scope, depth)],
            ),
            7 => Expr::RemoteCall(
                "erlang".into(),
                "integer_to_binary".into(),
                vec![self.gen_expr(func_idx, scope, depth)],
            ),
            8 => Expr::RemoteCall(
                "lists".into(),
                "reverse".into(),
                vec![self.gen_small_list_expr(func_idx, scope, depth)],
            ),
            9 => Expr::RemoteCall(
                "lists".into(),
                "sort".into(),
                vec![self.gen_small_list_expr(func_idx, scope, depth)],
            ),
            10 => Expr::RemoteCall(
                "lists".into(),
                "sum".into(),
                vec![self.gen_small_list_expr(func_idx, scope, depth)],
            ),
            11 => Expr::RemoteCall(
                "maps".into(),
                "get".into(),
                vec![
                    Expr::Lit(Lit::Atom((*self.rng.pick(MAP_KEYS)).to_string())),
                    self.gen_expr(func_idx, scope, depth),
                    Expr::Lit(Lit::Atom("none".into())),
                ],
            ),
            12 => Expr::RemoteCall(
                "maps".into(),
                "put".into(),
                vec![
                    Expr::Lit(Lit::Atom((*self.rng.pick(MAP_KEYS)).to_string())),
                    self.gen_expr(func_idx, scope, depth),
                    self.gen_expr(func_idx, scope, depth),
                ],
            ),
            13 => Expr::RemoteCall(
                "maps".into(),
                "remove".into(),
                vec![
                    Expr::Lit(Lit::Atom((*self.rng.pick(MAP_KEYS)).to_string())),
                    self.gen_expr(func_idx, scope, depth),
                ],
            ),
            14 => Expr::RemoteCall(
                "maps".into(),
                "merge".into(),
                vec![
                    self.gen_expr(func_idx, scope, depth),
                    self.gen_expr(func_idx, scope, depth),
                ],
            ),
            15 => Expr::RemoteCall(
                "binary".into(),
                "encode_hex".into(),
                vec![self.gen_expr(func_idx, scope, depth)],
            ),
            16 => Expr::RemoteCall(
                "math".into(),
                "sqrt".into(),
                vec![self.gen_expr(func_idx, scope, depth)],
            ),
            _ => Expr::RemoteCall(
                "erlang".into(),
                "byte_size".into(),
                vec![self.gen_expr(func_idx, scope, depth)],
            ),
        }
    }

    fn gen_call_args_for_sig(
        &mut self,
        caller_idx: usize,
        sig: &FuncSig,
        scope: &[String],
        depth: usize,
    ) -> Vec<Expr> {
        let mut args = Vec::with_capacity(sig.arity);
        for i in 0..sig.arity {
            if i == 0
                && matches!(
                    sig.kind,
                    FuncKind::TailRec | FuncKind::BinLoop | FuncKind::BodyRec
                )
            {
                // Keep nested recursive calls strictly small so call trees stay O(10), never O(N^2).
                let fuel = match sig.kind {
                    FuncKind::TailRec => self.rng.range_i64(0, 6),
                    FuncKind::BinLoop => self.rng.range_i64(0, 8),
                    FuncKind::BodyRec => self.rng.range_i64(0, 5),
                    _ => 3,
                };
                args.push(Expr::Lit(Lit::Int(fuel.to_string())));
            } else if i == 1 && sig.kind == FuncKind::BinLoop {
                let len = self.rng.range(8) + 2;
                let bytes = (0..len).map(|_| self.rng.range(256) as u8).collect();
                args.push(Expr::Lit(Lit::Bytes(bytes)));
            } else {
                args.push(self.gen_expr(caller_idx, scope, depth));
            }
        }
        args
    }

    fn gen_function(&mut self, idx: usize) -> Function {
        let sig = self.sigs[idx].clone();
        let clauses = match sig.kind {
            FuncKind::TailRec => self.gen_tail_rec_clauses(idx, sig.arity, &sig.name),
            FuncKind::BinLoop => self.gen_bin_loop_clauses(idx, sig.arity, &sig.name),
            FuncKind::BodyRec => self.gen_body_rec_clauses(idx, sig.arity, &sig.name),
            FuncKind::SelectInt => self.gen_select_int_clauses(idx, sig.arity),
            FuncKind::SelectAtom => self.gen_select_atom_clauses(idx, sig.arity),
            FuncKind::SelectTuple => self.gen_select_tuple_clauses(idx, sig.arity),
            FuncKind::Guards => self.gen_guard_clauses(idx, sig.arity),
            FuncKind::EdgeArith => self.gen_edge_arith_clauses(idx, sig.arity),
            FuncKind::Compound => self.gen_compound_clauses(idx, sig.arity),
        };
        Function {
            name: sig.name,
            arity: sig.arity,
            exported: sig.exported,
            clauses,
        }
    }

    fn gen_tail_rec_clauses(&mut self, _idx: usize, arity: usize, name: &str) -> Vec<Clause> {
        let fuel = self.fresh_var();
        let acc = self.fresh_var();
        let extras: Vec<String> = (2..arity).map(|_| self.fresh_var()).collect();

        // Base clause: Fuel =< 0 or not is_integer(Fuel)
        let mut base_pats = vec![Pattern::Var(fuel.clone()), Pattern::Var(acc.clone())];
        for e in &extras {
            base_pats.push(Pattern::Var(e.clone()));
        }
        let base_guard = Guard {
            or_branches: vec![
                vec![GuardExpr::Unary(
                    UnOp::Not,
                    Box::new(GuardExpr::Bif(
                        "is_integer".into(),
                        vec![GuardExpr::Var(fuel.clone())],
                    )),
                )],
                vec![GuardExpr::Binary(
                    BinOp::Le,
                    Box::new(GuardExpr::Var(fuel.clone())),
                    Box::new(GuardExpr::Lit(Lit::Int("0".into()))),
                )],
            ],
        };
        let base_clause = Clause {
            patterns: base_pats,
            guard: Some(base_guard),
            body: vec![Expr::Var(acc)],
        };

        // Recursive clause(s): strictly decrement Fuel by 1
        let fuel2 = self.fresh_var();
        let acc2 = self.fresh_var();
        let extras2: Vec<String> = (2..arity).map(|_| self.fresh_var()).collect();
        let mut scope = vec![fuel2.clone(), acc2.clone()];
        scope.extend(extras2.clone());

        let next_acc = match self.rng.range(4) {
            0 => {
                // Integer / bignum accumulator update (safe on non-int via case/guard or direct)
                let step_op = *self.rng.pick(&[BinOp::Add, BinOp::Sub, BinOp::Bxor]);
                Expr::Case(
                    Box::new(Expr::Var(acc2.clone())),
                    vec![
                        CaseClause {
                            pattern: Pattern::Var(self.fresh_var()),
                            guard: Some(Guard {
                                or_branches: vec![vec![GuardExpr::Bif(
                                    "is_integer".into(),
                                    vec![GuardExpr::Var(acc2.clone())],
                                )]],
                            }),
                            body: vec![Expr::Binary(
                                step_op,
                                Box::new(Expr::Var(acc2.clone())),
                                Box::new(Expr::Var(fuel2.clone())),
                            )],
                        },
                        CaseClause {
                            pattern: Pattern::Wild,
                            guard: None,
                            body: vec![Expr::Var(fuel2.clone())],
                        },
                    ],
                )
            }
            1 => {
                // Fast pure integer arithmetic (stays 100% in tier-2 self-tail loop!)
                let k = self.rng.range_i64(1, 7).to_string();
                Expr::Binary(
                    BinOp::Add,
                    Box::new(Expr::Binary(
                        BinOp::Band,
                        Box::new(Expr::Var(acc2.clone())),
                        Box::new(Expr::Lit(Lit::Int("65535".into()))),
                    )),
                    Box::new(Expr::Binary(
                        BinOp::Add,
                        Box::new(Expr::Var(fuel2.clone())),
                        Box::new(Expr::Lit(Lit::Int(k))),
                    )),
                )
            }
            2 => {
                // List cons accumulator (triggers GC inside self-tail loop!)
                Expr::Cons(
                    Box::new(Expr::Binary(
                        BinOp::Rem,
                        Box::new(Expr::Var(fuel2.clone())),
                        Box::new(Expr::Lit(Lit::Int("17".into()))),
                    )),
                    Box::new(Expr::Var(acc2.clone())),
                )
            }
            _ => {
                // O(1) map or tuple update (keeps 4000-iter self-tail loop fast and non-nested!)
                let k = Expr::Lit(Lit::Atom((*self.rng.pick(MAP_KEYS)).to_string()));
                if self.rng.chance(1, 2) {
                    Expr::MapNew(vec![(k, Expr::Var(fuel2.clone()))])
                } else {
                    Expr::Tuple(vec![
                        Expr::Var(fuel2.clone()),
                        Expr::Binary(
                            BinOp::Bxor,
                            Box::new(Expr::Var(fuel2.clone())),
                            Box::new(Expr::Lit(Lit::Int("255".into()))),
                        ),
                    ])
                }
            }
        };

        let mut rec_args = vec![
            Expr::Binary(
                BinOp::Sub,
                Box::new(Expr::Var(fuel2.clone())),
                Box::new(Expr::Lit(Lit::Int("1".into()))),
            ),
            next_acc,
        ];
        for e in &extras2 {
            rec_args.push(Expr::Var(e.clone()));
        }

        let mut rec_pats = vec![Pattern::Var(fuel2), Pattern::Var(acc2)];
        for e in &extras2 {
            rec_pats.push(Pattern::Var(e.clone()));
        }
        let rec_clause = Clause {
            patterns: rec_pats,
            guard: None,
            body: vec![Expr::LocalCall(name.to_string(), rec_args)],
        };

        vec![base_clause, rec_clause]
    }

    fn gen_bin_loop_clauses(&mut self, idx: usize, arity: usize, name: &str) -> Vec<Clause> {
        // Signature: (Fuel, Bin, Acc, ...)
        let fuel = self.fresh_var();
        let bin = self.fresh_var();
        let acc = self.fresh_var();
        let extras: Vec<String> = (3..arity).map(|_| self.fresh_var()).collect();

        // Clause 1: Fuel =< 0 or not integer
        let mut p1 = vec![
            Pattern::Var(fuel.clone()),
            Pattern::Var(bin),
            Pattern::Var(acc.clone()),
        ];
        for e in &extras {
            p1.push(Pattern::Var(e.clone()));
        }
        let c1 = Clause {
            patterns: p1,
            guard: Some(Guard {
                or_branches: vec![
                    vec![GuardExpr::Unary(
                        UnOp::Not,
                        Box::new(GuardExpr::Bif(
                            "is_integer".into(),
                            vec![GuardExpr::Var(fuel.clone())],
                        )),
                    )],
                    vec![GuardExpr::Binary(
                        BinOp::Le,
                        Box::new(GuardExpr::Var(fuel)),
                        Box::new(GuardExpr::Lit(Lit::Int("0".into()))),
                    )],
                ],
            }),
            body: vec![Expr::Var(acc)],
        };

        // Clause 2: <<X:N/..., Rest/binary|bitstring>>
        let fuel2 = self.fresh_var();
        let x_var = self.fresh_var();
        let rest_var = self.fresh_var();
        let acc2 = self.fresh_var();
        let extras2: Vec<String> = (3..arity).map(|_| self.fresh_var()).collect();

        let (seg, rest_ty) = match self.rng.range(4) {
            0 => (
                BinPatSeg {
                    pat: Pattern::Var(x_var.clone()),
                    size: Some(BinSize::Lit(
                        *[8, 16, 24, 32].get(self.rng.range(4)).unwrap(),
                    )),
                    ty: BinSegType::Integer {
                        signed: self.rng.chance(1, 2),
                        little: self.rng.chance(1, 2),
                    },
                },
                BinSegType::Binary,
            ),
            1 => (
                BinPatSeg {
                    pat: Pattern::Var(x_var.clone()),
                    size: Some(BinSize::Lit(
                        *[1, 3, 4, 5, 7, 11].get(self.rng.range(6)).unwrap(),
                    )),
                    ty: BinSegType::Integer {
                        signed: self.rng.chance(1, 2),
                        little: self.rng.chance(1, 2),
                    },
                },
                BinSegType::Bitstring,
            ),
            2 => (
                BinPatSeg {
                    pat: Pattern::Var(x_var.clone()),
                    size: None,
                    ty: BinSegType::Utf8,
                },
                BinSegType::Binary,
            ),
            _ => {
                // Variable-size segment: <<Sz:3, X:(Sz)/integer, Rest/bitstring>>
                let sz_v = self.fresh_var();
                let mut p2 = vec![
                    Pattern::Var(fuel2.clone()),
                    Pattern::Binary(vec![
                        BinPatSeg {
                            pat: Pattern::Var(sz_v.clone()),
                            size: Some(BinSize::Lit(3)),
                            ty: BinSegType::Integer {
                                signed: false,
                                little: false,
                            },
                        },
                        BinPatSeg {
                            pat: Pattern::Var(x_var.clone()),
                            size: Some(BinSize::Var(sz_v)),
                            ty: BinSegType::Integer {
                                signed: false,
                                little: false,
                            },
                        },
                        BinPatSeg {
                            pat: Pattern::Var(rest_var.clone()),
                            size: None,
                            ty: BinSegType::Bitstring,
                        },
                    ]),
                    Pattern::Var(acc2.clone()),
                ];
                for e in &extras2 {
                    p2.push(Pattern::Var(e.clone()));
                }
                let mut args = vec![
                    Expr::Binary(
                        BinOp::Sub,
                        Box::new(Expr::Var(fuel2)),
                        Box::new(Expr::Lit(Lit::Int("1".into()))),
                    ),
                    Expr::Var(rest_var),
                    Expr::Cons(Box::new(Expr::Var(x_var)), Box::new(Expr::Var(acc2))),
                ];
                for e in &extras2 {
                    args.push(Expr::Var(e.clone()));
                }
                let c2 = Clause {
                    patterns: p2,
                    guard: None,
                    body: vec![Expr::LocalCall(name.to_string(), args)],
                };
                return vec![c1, c2, self.gen_bin_loop_done_clause(idx, arity)];
            }
        };

        let mut p2 = vec![
            Pattern::Var(fuel2.clone()),
            Pattern::Binary(vec![
                seg,
                BinPatSeg {
                    pat: Pattern::Var(rest_var.clone()),
                    size: None,
                    ty: rest_ty,
                },
            ]),
            Pattern::Var(acc2.clone()),
        ];
        for e in &extras2 {
            p2.push(Pattern::Var(e.clone()));
        }

        let is_body_rec = self.rng.chance(1, 3);
        let mut args = vec![
            Expr::Binary(
                BinOp::Sub,
                Box::new(Expr::Var(fuel2)),
                Box::new(Expr::Lit(Lit::Int("1".into()))),
            ),
            Expr::Var(rest_var),
            if is_body_rec {
                Expr::Var(acc2.clone())
            } else {
                Expr::Cons(
                    Box::new(Expr::Var(x_var.clone())),
                    Box::new(Expr::Var(acc2)),
                )
            },
        ];
        for e in &extras2 {
            args.push(Expr::Var(e.clone()));
        }
        let call = Expr::LocalCall(name.to_string(), args);
        let body = if is_body_rec {
            vec![Expr::Cons(Box::new(Expr::Var(x_var)), Box::new(call))]
        } else {
            vec![call]
        };
        let c2 = Clause {
            patterns: p2,
            guard: None,
            body,
        };

        vec![c1, c2, self.gen_bin_loop_done_clause(idx, arity)]
    }

    fn gen_bin_loop_done_clause(&mut self, _idx: usize, arity: usize) -> Clause {
        let rem = self.fresh_var();
        let acc = self.fresh_var();
        let mut pats = vec![
            Pattern::Wild,
            Pattern::Var(rem.clone()),
            Pattern::Var(acc.clone()),
        ];
        for _ in 3..arity {
            pats.push(Pattern::Wild);
        }
        Clause {
            patterns: pats,
            guard: None,
            body: vec![Expr::Tuple(vec![Expr::Var(acc), Expr::Var(rem)])],
        }
    }

    fn gen_body_rec_clauses(&mut self, idx: usize, arity: usize, name: &str) -> Vec<Clause> {
        let fuel = self.fresh_var();
        let extras: Vec<String> = (1..arity).map(|_| self.fresh_var()).collect();
        let mut base_scope = vec![fuel.clone()];
        base_scope.extend(extras.clone());

        let mut base_pats = vec![Pattern::Var(fuel.clone())];
        for e in &extras {
            base_pats.push(Pattern::Var(e.clone()));
        }
        let base = Clause {
            patterns: base_pats,
            guard: Some(Guard {
                or_branches: vec![
                    vec![GuardExpr::Unary(
                        UnOp::Not,
                        Box::new(GuardExpr::Bif(
                            "is_integer".into(),
                            vec![GuardExpr::Var(fuel.clone())],
                        )),
                    )],
                    vec![GuardExpr::Binary(
                        BinOp::Le,
                        Box::new(GuardExpr::Var(fuel)),
                        Box::new(GuardExpr::Lit(Lit::Int("0".into()))),
                    )],
                ],
            }),
            body: vec![self.gen_expr(idx, &base_scope, 1)],
        };

        let fuel2 = self.fresh_var();
        let extras2: Vec<String> = (1..arity).map(|_| self.fresh_var()).collect();
        let mut rec_scope = vec![fuel2.clone()];
        rec_scope.extend(extras2.clone());

        let saved = self.fresh_var();
        let saved_expr = self.gen_expr(idx, &rec_scope, 0);
        let sub_res = self.fresh_var();

        let mut call_args = vec![Expr::Binary(
            BinOp::Sub,
            Box::new(Expr::Var(fuel2.clone())),
            Box::new(Expr::Lit(Lit::Int("1".into()))),
        )];
        for e in &extras2 {
            call_args.push(Expr::Var(e.clone()));
        }

        let combine = match self.rng.range(3) {
            0 => Expr::Tuple(vec![
                Expr::Var(fuel2.clone()),
                Expr::Var(saved.clone()),
                Expr::Var(sub_res.clone()),
            ]),
            1 => Expr::Cons(
                Box::new(Expr::Var(saved.clone())),
                Box::new(Expr::Var(sub_res.clone())),
            ),
            _ => Expr::Case(
                Box::new(Expr::Tuple(vec![
                    Expr::Var(saved.clone()),
                    Expr::Var(sub_res.clone()),
                ])),
                vec![
                    CaseClause {
                        pattern: Pattern::Tuple(vec![
                            Pattern::Var(saved.clone()),
                            Pattern::Var(sub_res.clone()),
                        ]),
                        guard: Some(Guard {
                            or_branches: vec![vec![
                                GuardExpr::Bif(
                                    "is_integer".into(),
                                    vec![GuardExpr::Var(saved.clone())],
                                ),
                                GuardExpr::Bif(
                                    "is_integer".into(),
                                    vec![GuardExpr::Var(sub_res.clone())],
                                ),
                            ]],
                        }),
                        body: vec![Expr::Binary(
                            BinOp::Add,
                            Box::new(Expr::Var(saved.clone())),
                            Box::new(Expr::Var(sub_res.clone())),
                        )],
                    },
                    CaseClause {
                        pattern: Pattern::Wild,
                        guard: None,
                        body: vec![Expr::Tuple(vec![
                            Expr::Var(saved.clone()),
                            Expr::Var(sub_res.clone()),
                        ])],
                    },
                ],
            ),
        };

        let mut rec_pats = vec![Pattern::Var(fuel2)];
        for e in &extras2 {
            rec_pats.push(Pattern::Var(e.clone()));
        }
        let rec = Clause {
            patterns: rec_pats,
            guard: None,
            body: vec![
                Expr::Match(Pattern::Var(saved), Box::new(saved_expr)),
                Expr::Match(
                    Pattern::Var(sub_res),
                    Box::new(Expr::LocalCall(name.to_string(), call_args)),
                ),
                combine,
            ],
        };

        vec![base, rec]
    }

    fn gen_select_int_clauses(&mut self, idx: usize, arity: usize) -> Vec<Clause> {
        let keys = &[
            "-576460752303423488",
            "-2",
            "-1",
            "0",
            "1",
            "2",
            "7",
            "16",
            "255",
            "576460752303423487",
        ];
        let count = self.rng.range(5) + 5;
        let mut clauses = Vec::with_capacity(count + 1);
        for k in keys.iter().take(count) {
            let mut pats = vec![Pattern::Lit(Lit::Int((*k).to_string()))];
            let mut scope = Vec::new();
            for _ in 1..arity {
                let v = self.fresh_var();
                scope.push(v.clone());
                pats.push(Pattern::Var(v));
            }
            clauses.push(Clause {
                patterns: pats,
                guard: None,
                body: self.gen_body(idx, &scope, 1),
            });
        }
        if self.rng.chance(4, 5) {
            let mut pats = Vec::with_capacity(arity);
            let mut scope = Vec::new();
            for _ in 0..arity {
                let v = self.fresh_var();
                scope.push(v.clone());
                pats.push(Pattern::Var(v));
            }
            clauses.push(Clause {
                patterns: pats,
                guard: None,
                body: self.gen_body(idx, &scope, 1),
            });
        }
        clauses
    }

    fn gen_select_atom_clauses(&mut self, idx: usize, arity: usize) -> Vec<Clause> {
        let count = self.rng.range(5) + 5;
        let mut clauses = Vec::with_capacity(count + 1);
        for a in ATOMS.iter().take(count) {
            let mut pats = vec![Pattern::Lit(Lit::Atom((*a).to_string()))];
            let mut scope = Vec::new();
            for _ in 1..arity {
                let v = self.fresh_var();
                scope.push(v.clone());
                pats.push(Pattern::Var(v));
            }
            clauses.push(Clause {
                patterns: pats,
                guard: None,
                body: self.gen_body(idx, &scope, 1),
            });
        }
        if self.rng.chance(4, 5) {
            let mut pats = Vec::with_capacity(arity);
            let mut scope = Vec::new();
            for _ in 0..arity {
                let v = self.fresh_var();
                scope.push(v.clone());
                pats.push(Pattern::Var(v));
            }
            clauses.push(Clause {
                patterns: pats,
                guard: None,
                body: self.gen_body(idx, &scope, 1),
            });
        }
        clauses
    }

    fn gen_select_tuple_clauses(&mut self, idx: usize, arity: usize) -> Vec<Clause> {
        let mut clauses = Vec::new();
        for tlen in 0..=4 {
            let mut scope = Vec::new();
            let mut telems = Vec::with_capacity(tlen);
            for _ in 0..tlen {
                let v = self.fresh_var();
                scope.push(v.clone());
                telems.push(Pattern::Var(v));
            }
            let mut pats = vec![Pattern::Tuple(telems)];
            for _ in 1..arity {
                let v = self.fresh_var();
                scope.push(v.clone());
                pats.push(Pattern::Var(v));
            }
            clauses.push(Clause {
                patterns: pats,
                guard: None,
                body: self.gen_body(idx, &scope, 1),
            });
        }
        let mut pats = Vec::with_capacity(arity);
        let mut scope = Vec::new();
        for _ in 0..arity {
            let v = self.fresh_var();
            scope.push(v.clone());
            pats.push(Pattern::Var(v));
        }
        clauses.push(Clause {
            patterns: pats,
            guard: None,
            body: self.gen_body(idx, &scope, 1),
        });
        clauses
    }

    fn gen_guard_clauses(&mut self, idx: usize, arity: usize) -> Vec<Clause> {
        let n = self.rng.range(4) + 3;
        let mut clauses = Vec::with_capacity(n + 1);
        for _ in 0..n {
            let mut pats = Vec::with_capacity(arity);
            let mut scope = Vec::new();
            for _ in 0..arity {
                let v = self.fresh_var();
                scope.push(v.clone());
                pats.push(Pattern::Var(v));
            }
            let guard = Some(self.gen_guard(&scope));
            let body = self.gen_body(idx, &scope, 2);
            clauses.push(Clause {
                patterns: pats,
                guard,
                body,
            });
        }
        if self.rng.chance(4, 5) {
            let mut pats = Vec::with_capacity(arity);
            let mut scope = Vec::new();
            for _ in 0..arity {
                let v = self.fresh_var();
                scope.push(v.clone());
                pats.push(Pattern::Var(v));
            }
            clauses.push(Clause {
                patterns: pats,
                guard: None,
                body: self.gen_body(idx, &scope, 1),
            });
        }
        clauses
    }

    fn gen_edge_arith_clauses(&mut self, idx: usize, arity: usize) -> Vec<Clause> {
        let mut pats = Vec::with_capacity(arity);
        let mut scope = Vec::new();
        for _ in 0..arity {
            let v = self.fresh_var();
            scope.push(v.clone());
            pats.push(Pattern::Var(v));
        }
        let a = scope[0].clone();
        let b = if scope.len() > 1 {
            scope[1].clone()
        } else {
            scope[0].clone()
        };
        let ops = [
            BinOp::Add,
            BinOp::Sub,
            BinOp::Mul,
            BinOp::Div,
            BinOp::Rem,
            BinOp::FDiv,
            BinOp::Band,
            BinOp::Bor,
            BinOp::Bxor,
            BinOp::Bsr,
        ];
        let n = self.rng.range(3) + 2;
        let mut results = Vec::with_capacity(n);
        for _ in 0..n {
            let op = *self.rng.pick(&ops);
            let lhs = if self.rng.chance(1, 2) {
                Expr::Var(a.clone())
            } else if self.rng.chance(1, 2) {
                Expr::Lit(Lit::Int(self.gen_edge_int()))
            } else {
                Expr::Lit(Lit::Float(self.gen_edge_float()))
            };
            let rhs = if self.rng.chance(1, 2) {
                Expr::Var(b.clone())
            } else if self.rng.chance(1, 2) {
                Expr::Lit(Lit::Int(self.gen_edge_int()))
            } else {
                Expr::Lit(Lit::Float(self.gen_edge_float()))
            };
            let expr = Expr::Binary(op, Box::new(lhs), Box::new(rhs));
            // Wrap most sub-ops in try/catch so multiple edge ops run per call,
            // while occasionally letting badarith propagate uncaught!
            if self.rng.chance(4, 5) {
                let rv = self.fresh_var();
                results.push(Expr::Try {
                    body: vec![expr],
                    of_clauses: Vec::new(),
                    catch_clauses: vec![CatchClause {
                        class: CatchClass::Error,
                        reason: Pattern::Var(rv.clone()),
                        stack_var: None,
                        guard: None,
                        body: vec![Expr::Tuple(vec![
                            Expr::Lit(Lit::Atom("err".into())),
                            Expr::Var(rv),
                        ])],
                    }],
                    after: Vec::new(),
                });
            } else {
                results.push(expr);
            }
        }
        let mut body = vec![Expr::Tuple(results)];
        if self.rng.chance(1, 3) {
            body.insert(
                0,
                Expr::Match(Pattern::Wild, Box::new(self.gen_expr(idx, &scope, 1))),
            );
        }
        vec![Clause {
            patterns: pats,
            guard: None,
            body,
        }]
    }

    fn gen_compound_clauses(&mut self, idx: usize, arity: usize) -> Vec<Clause> {
        let n = self.rng.range(3) + 1;
        let mut clauses = Vec::with_capacity(n + 1);
        for i in 0..n {
            let mut bound = Vec::new();
            let mut pats = Vec::with_capacity(arity);
            for _ in 0..arity {
                if i + 1 == n && self.rng.chance(3, 4) {
                    let v = self.fresh_var();
                    bound.push(v.clone());
                    pats.push(Pattern::Var(v));
                } else {
                    pats.push(self.gen_pattern(&[], &mut bound, 1, false));
                }
            }
            let guard = if self.rng.chance(1, 2) && !bound.is_empty() {
                Some(self.gen_guard(&bound))
            } else {
                None
            };
            let body = self.gen_body(idx, &bound, 2);
            clauses.push(Clause {
                patterns: pats,
                guard,
                body,
            });
        }
        clauses
    }

    fn gen_test_cases(&mut self) -> Vec<TestCase> {
        let mut cases = Vec::new();
        let exported: Vec<FuncSig> = self.sigs.iter().filter(|s| s.exported).cloned().collect();
        let n_cases = self.rng.range(4) + 4; // 4..7 test calls per module
        for i in 0..n_cases {
            let sig = &exported[i % exported.len()];
            let mut args = Vec::with_capacity(sig.arity);
            for a in 0..sig.arity {
                if a == 0
                    && matches!(
                        sig.kind,
                        FuncKind::TailRec | FuncKind::BinLoop | FuncKind::BodyRec
                    )
                {
                    let fuel = match sig.kind {
                        FuncKind::TailRec if self.rng.chance(1, 6) => {
                            self.rng.range_i64(4005, 4150)
                        }
                        FuncKind::TailRec => self.rng.range_i64(-1, 30),
                        FuncKind::BinLoop => self.rng.range_i64(0, 24),
                        FuncKind::BodyRec => self.rng.range_i64(-1, 12),
                        _ => 5,
                    };
                    args.push(Expr::Lit(Lit::Int(fuel.to_string())));
                } else if a == 1 && sig.kind == FuncKind::BinLoop && self.rng.chance(4, 5) {
                    let len = self.rng.range(16) + 1;
                    let bytes = (0..len).map(|_| self.rng.range(256) as u8).collect();
                    args.push(Expr::Lit(Lit::Bytes(bytes)));
                } else if a == 0 && sig.kind == FuncKind::SelectInt && self.rng.chance(2, 3) {
                    args.push(Expr::Lit(Lit::Int(self.gen_edge_int())));
                } else if a == 0 && sig.kind == FuncKind::SelectAtom && self.rng.chance(2, 3) {
                    args.push(Expr::Lit(Lit::Atom(self.gen_atom())));
                } else if a == 0 && sig.kind == FuncKind::SelectTuple && self.rng.chance(3, 4) {
                    let tlen = self.rng.range(6);
                    let elems = (0..tlen).map(|_| self.gen_simple_val_expr(0)).collect();
                    args.push(Expr::Tuple(elems));
                } else if sig.kind == FuncKind::EdgeArith && self.rng.chance(3, 4) {
                    if self.rng.chance(2, 3) {
                        args.push(Expr::Lit(Lit::Int(self.gen_edge_int())));
                    } else {
                        args.push(Expr::Lit(Lit::Float(self.gen_edge_float())));
                    }
                } else {
                    args.push(self.gen_simple_val_expr(1));
                }
            }
            cases.push(TestCase {
                func: sig.name.clone(),
                args,
            });
        }
        cases
    }
}

/// The module of `seed`: two seeds of three generate the random recursive functions of
/// [`crate::loops`], the third the archetypes of this file.
pub fn generate_module(seed: u64) -> Module {
    if seed.is_multiple_of(3) {
        generate_archetypes(seed)
    } else {
        crate::loops::generate_loops(seed)
    }
}

fn generate_archetypes(seed: u64) -> Module {
    let mut rng = Rng::from_seed(seed);
    let mod_name = format!("fuzz_{seed}");
    let n_exported = rng.range(3) + 3; // 3..5 exported functions
    let n_local = rng.range(3) + 1; // 1..3 local helper functions
    let total = n_exported + n_local;

    let all_kinds = [
        FuncKind::TailRec,
        FuncKind::BinLoop,
        FuncKind::BodyRec,
        FuncKind::SelectInt,
        FuncKind::SelectAtom,
        FuncKind::SelectTuple,
        FuncKind::Guards,
        FuncKind::EdgeArith,
        FuncKind::Compound,
    ];

    let mut sigs = Vec::with_capacity(total);
    for i in 0..total {
        let exported = i < n_exported;
        let name = if exported {
            format!("f{i}")
        } else {
            format!("h{}", i - n_exported)
        };
        let kind = *rng.pick(&all_kinds);
        let arity = match kind {
            FuncKind::TailRec => rng.range(4) + 2,   // 2..5
            FuncKind::BinLoop => rng.range(3) + 3,   // 3..5
            FuncKind::BodyRec => rng.range(4) + 2,   // 2..5
            FuncKind::EdgeArith => rng.range(2) + 1, // 1..2
            _ => rng.range(5) + 1,                   // 1..5
        };
        sigs.push(FuncSig {
            name,
            arity,
            exported,
            kind,
        });
    }

    let mut ctx = GenCtx {
        rng,
        mod_name: mod_name.clone(),
        next_var: 0,
        sigs,
    };

    let mut functions = Vec::with_capacity(total);
    for i in 0..total {
        functions.push(ctx.gen_function(i));
    }
    let cases = ctx.gen_test_cases();

    Module {
        seed,
        name: mod_name,
        functions,
        cases,
    }
}
