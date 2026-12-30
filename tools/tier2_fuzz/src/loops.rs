//! Random self-recursive functions: tail loops, body-recursive list builders and other body
//! recursion, over a list, a counter or a binary.
//!
//! Nothing in a loop is invariant by construction: every argument of the recursive call is drawn
//! from all values in scope (the arguments as they are, swapped or dropped, the locals, the head,
//! literals, arithmetic), and most locals are joins (`if`, `case`, `min`, `max`, nested) whose
//! branches are plain values. A pass that reads the value of another iteration, or of another
//! branch, therefore changes the result.
//!
//! Values are of two kinds so that no term grows faster than linearly in the iterations:
//! numbers (and leaves of any other type, for operations that then raise) and accumulators,
//! which hold numbers and at most one other accumulator.

use crate::ast::*;
use crate::rng::Rng;

/// What a function's recursion consumes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Driver {
    List,
    /// A list of pairs.
    Pairs,
    Counter,
    Binary,
}

/// What a recursive clause does with the recursive call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Rec {
    /// `f(..)`
    Tail,
    /// `[E | f(..)]`
    Cons,
    /// `[E1, E2 | f(..)]`
    Cons2,
    /// `E op f(..)`, `{E, f(..)}`, `X = f(..), E`
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Num,
    Acc,
    /// A fun, a module name and a process, the same in every iteration.
    Fun,
    Module,
    Process,
}

struct Loop {
    name: String,
    driver: Driver,
    /// Position of the driving argument.
    at: usize,
    /// Kind of every argument (the driving one's entry is unused).
    kinds: Vec<Kind>,
    /// Recursion shapes its clauses draw from.
    recs: Vec<Rec>,
    /// A binary taken byte by byte to its end, most arguments passed on as they are.
    bytes: bool,
}

/// The values a clause body may read.
#[derive(Clone, Default)]
struct Scope {
    nums: Vec<String>,
    accs: Vec<String>,
    funs: Vec<String>,
    modules: Vec<String>,
    processes: Vec<String>,
}

impl Scope {
    fn add(&mut self, kind: Kind, v: String) {
        match kind {
            Kind::Num => &mut self.nums,
            Kind::Acc => &mut self.accs,
            Kind::Fun => &mut self.funs,
            Kind::Module => &mut self.modules,
            Kind::Process => &mut self.processes,
        }
        .push(v);
    }
}

struct Gen {
    rng: Rng,
    next_var: u32,
}

const TYPED_INTS: &[&str] = &["0", "1", "2", "3", "7", "-1", "-5", "100", "255", "65536"];
const BORDER_INTS: &[&str] = &[
    "576460752303423486",
    "576460752303423487",
    "576460752303423488",
    "-576460752303423487",
    "-576460752303423488",
    "-576460752303423489",
    "134217727",
    "134217728",
    "-134217729",
    "2147483647",
    "-2147483648",
    "4294967296",
    "9223372036854775807",
    "-9223372036854775808",
    "18446744073709551616",
];
const FLOATS: &[&str] = &["0.0", "-0.0", "1.0", "2.5", "-3.0", "576460752303423488.0"];
const ATOMS: &[&str] = &["a", "b", "ok", "true", "false", "undefined"];
/// First elements of tuples.
const TAGS: &[&str] = &["a", "ok"];

fn int(s: impl ToString) -> Expr {
    Expr::Lit(Lit::Int(s.to_string()))
}

fn var(v: &str) -> Expr {
    Expr::Var(v.to_string())
}

fn bin(op: BinOp, l: Expr, r: Expr) -> Expr {
    Expr::Binary(op, Box::new(l), Box::new(r))
}

fn gvar(v: &str) -> GuardExpr {
    GuardExpr::Var(v.to_string())
}

fn gint(s: impl ToString) -> GuardExpr {
    GuardExpr::Lit(Lit::Int(s.to_string()))
}

fn guard1(e: GuardExpr) -> Guard {
    Guard {
        or_branches: vec![vec![e]],
    }
}

fn guard_true() -> Guard {
    guard1(GuardExpr::Lit(Lit::Atom("true".into())))
}

impl Gen {
    fn var(&mut self, prefix: &str) -> String {
        self.next_var += 1;
        format!("{prefix}{}", self.next_var)
    }

    fn pick_num(&mut self, s: &Scope) -> Expr {
        if s.nums.is_empty() || self.rng.chance(1, 10) {
            return self.num_lit();
        }
        // The newest values are the ones a merge produced.
        let n = s.nums.len();
        let i = if self.rng.chance(1, 3) {
            n - 1 - self.rng.range(n.min(3))
        } else {
            self.rng.range(n)
        };
        var(&s.nums[i])
    }

    fn num_lit(&mut self) -> Expr {
        match self.rng.range(24) {
            0..=19 => int(self.rng.pick(TYPED_INTS)),
            20 | 21 => int(self.rng.pick(BORDER_INTS)),
            22 => Expr::Lit(Lit::Float(self.rng.pick(FLOATS).to_string())),
            _ => Expr::Lit(Lit::Atom(self.rng.pick(ATOMS).to_string())),
        }
    }

    /// A bitwise operation on a remainder that is mostly or always below zero: the compiler knows
    /// a range of both operands, and writes one for the result into the type chunk (a wrong one
    /// for `bor` with a single bit above the other operand). The value is compared with a result
    /// it can have, or is an operand of the expressions around it.
    fn bits_below_zero(&mut self, s: &Scope) -> Expr {
        let modulus: i64 = *self.rng.pick(&[2, 3, 8, 17, 100]);
        let less = modulus - 1 + self.rng.range(20) as i64;
        let mask = match self.rng.range(4) {
            0 => *self.rng.pick(&[-1, -8, -16, 1, 7, 15, 255, 1023]),
            _ => 1i64 << self.rng.range(8),
        };
        let op = *self
            .rng
            .pick(&[BinOp::Bor, BinOp::Bor, BinOp::Band, BinOp::Bxor]);
        let mut dividend = self.pick_num(s);
        if self.rng.chance(1, 2) {
            dividend = Expr::Unary(UnOp::Minus, Box::new(dividend));
        }
        let low = bin(
            BinOp::Sub,
            bin(BinOp::Rem, dividend, int(modulus)),
            int(less),
        );
        let bits = if self.rng.chance(1, 4) {
            bin(op, int(mask), low)
        } else {
            bin(op, low, int(mask))
        };
        if self.rng.chance(1, 3) {
            return bits;
        }
        let result = |rest: i64| match op {
            BinOp::Bor => (rest - less) | mask,
            BinOp::Band => (rest - less) & mask,
            _ => (rest - less) ^ mask,
        };
        // The highest result is where a bound that is too low shows.
        let near = if self.rng.chance(1, 2) {
            (1 - modulus..modulus).map(result).max().unwrap_or(0)
        } else {
            result(self.rng.range(modulus as usize) as i64)
        };
        // The branch hands on two different numbers.
        let test = *self
            .rng
            .pick(&[BinOp::Lt, BinOp::Ge, BinOp::ExactEq, BinOp::ExactNeq]);
        let v = self.var("B");
        let guard = guard1(GuardExpr::Binary(
            test,
            Box::new(gvar(&v)),
            Box::new(GuardExpr::Lit(Lit::Int(near.to_string()))),
        ));
        Expr::Case(
            Box::new(bits),
            vec![
                CaseClause {
                    pattern: Pattern::Var(v),
                    guard: Some(guard),
                    body: vec![int(1)],
                },
                CaseClause {
                    pattern: Pattern::Wild,
                    guard: None,
                    body: vec![self.pick_num(s)],
                },
            ],
        )
    }

    /// An expression of kind [`Kind::Num`]: bounded growth per evaluation.
    fn num(&mut self, s: &Scope, depth: usize) -> Expr {
        if depth == 0 {
            return self.pick_num(s);
        }
        match self.rng.range(48) {
            0..=4 => self.pick_num(s),
            44..=47 => self.bits_below_zero(s),
            // A step that leaves the small range from an argument at its border.
            30..=33 => {
                let op = *self.rng.pick(&[BinOp::Add, BinOp::Sub]);
                let l = self.pick_num(s);
                bin(op, l, int(1 + self.rng.range(3)))
            }
            5..=8 => {
                let op = *self.rng.pick(&[BinOp::Add, BinOp::Sub]);
                let l = self.num(s, depth - 1);
                let r = self.num(s, depth - 1);
                bin(op, l, r)
            }
            9 => {
                let op = *self.rng.pick(&[BinOp::Band, BinOp::Bor, BinOp::Bxor]);
                let l = self.num(s, depth - 1);
                let r = self.num(s, depth - 1);
                bin(op, l, r)
            }
            // A product that stays bounded over the iterations.
            10 | 11 => {
                let l = self.pick_num(s);
                let r = self.pick_num(s);
                let mask = *self.rng.pick(&[
                    "255",
                    "134217727",
                    "576460752303423487",
                    "18446744073709551615",
                ]);
                let mut product = bin(BinOp::Mul, l, r);
                if self.rng.chance(1, 2) {
                    let c = self.pick_num(s);
                    product = bin(BinOp::Add, product, c);
                }
                if self.rng.chance(1, 2) {
                    bin(BinOp::Band, product, int(mask))
                } else {
                    let d = *self.rng.pick(&["3", "1024", "1000003", "-7"]);
                    bin(BinOp::Rem, product, int(d))
                }
            }
            12 => {
                let op = *self.rng.pick(&[BinOp::Div, BinOp::Rem]);
                let l = self.num(s, depth - 1);
                let r = if self.rng.chance(2, 3) {
                    int(self.rng.pick(&["1", "2", "3", "8", "-1", "-3"]))
                } else {
                    self.pick_num(s)
                };
                bin(op, l, r)
            }
            13 => {
                let l = self.num(s, depth - 1);
                let sh = self.rng.range(8);
                if self.rng.chance(1, 2) {
                    bin(BinOp::Bsr, l, int(sh))
                } else {
                    let shifted = bin(BinOp::Bsl, bin(BinOp::Band, l, int("65535")), int(sh * 9));
                    if self.rng.chance(1, 2) {
                        shifted
                    } else {
                        bin(BinOp::Bsr, shifted, int(self.rng.range(20)))
                    }
                }
            }
            14 | 15 => {
                let f = *self.rng.pick(&["min", "max"]);
                let l = self.num(s, depth - 1);
                let r = self.num(s, depth - 1);
                Expr::LocalCall(f.into(), vec![l, r])
            }
            16..=20 => self.join_if(s, depth - 1),
            21..=23 => self.join_case(s, depth - 1),
            24 => {
                let op = *self.rng.pick(&[UnOp::Minus, UnOp::Bnot]);
                Expr::Unary(op, Box::new(self.pick_num(s)))
            }
            25 => {
                let v = self.pick_num(s);
                let f = *self.rng.pick(&["abs", "round", "trunc"]);
                Expr::LocalCall(f.into(), vec![v])
            }
            26 => {
                // A tuple built and read again.
                let elems: Vec<Expr> = (0..3).map(|_| self.pick_num(s)).collect();
                let at = if self.rng.chance(4, 5) {
                    int(self.rng.range(3) + 1)
                } else {
                    self.pick_num(s)
                };
                Expr::LocalCall("element".into(), vec![at, Expr::Tuple(elems)])
            }
            27 => {
                let l = self.pick_num(s);
                let r = self.pick_num(s);
                Expr::LocalCall("aux".into(), vec![l, r])
            }
            28 => {
                let l = self.pick_num(s);
                let r = self.pick_num(s);
                Expr::RemoteCall(
                    "erlang".into(),
                    "phash2".into(),
                    vec![Expr::Tuple(vec![l, r]), int(1000)],
                )
            }
            34 => {
                let quotient = bin(BinOp::FDiv, self.pick_num(s), self.pick_num(s));
                if self.rng.chance(1, 2) {
                    Expr::LocalCall("trunc".into(), vec![quotient])
                } else {
                    quotient
                }
            }
            35 => {
                let op = *self.rng.pick(&[
                    BinOp::ExactNeq,
                    BinOp::ExactNeq,
                    BinOp::ExactEq,
                    BinOp::Neq,
                    BinOp::Ge,
                    BinOp::Lt,
                ]);
                bin(op, self.pick_num(s), self.pick_num(s))
            }
            36 => {
                let fun = match s.funs.first() {
                    Some(f) => var(f),
                    None => Expr::LocalCall("pick".into(), vec![self.pick_num(s)]),
                };
                Expr::FunCall(Box::new(fun), vec![self.pick_num(s), self.pick_num(s)])
            }
            37 => {
                // `apply`: the module is known at run time only.
                if let Some(m) = s.modules.first() {
                    let f = *self.rng.pick(&["max", "min"]);
                    let args = vec![self.pick_num(s), self.pick_num(s)];
                    return Expr::RemoteCall(m.clone(), f.into(), args);
                }
                let m = self.var("M");
                let module = Expr::LocalCall("module".into(), vec![self.pick_num(s)]);
                let f = *self.rng.pick(&["max", "min"]);
                Expr::Block(vec![
                    Expr::Match(Pattern::Var(m.clone()), Box::new(module)),
                    Expr::RemoteCall(m, f.into(), vec![self.pick_num(s), self.pick_num(s)]),
                ])
            }
            38 | 39 => self.join_tagged(s, depth - 1),
            40..=43 => self.join_binary(s, depth - 1),
            _ => {
                // A comparison as a value.
                let op = *self.rng.pick(&[
                    BinOp::Lt,
                    BinOp::Le,
                    BinOp::ExactEq,
                    BinOp::Eq,
                    BinOp::ExactNeq,
                ]);
                let l = self.pick_num(s);
                let r = self.pick_num(s);
                Expr::Case(
                    Box::new(bin(op, l, r)),
                    vec![
                        CaseClause {
                            pattern: Pattern::Lit(Lit::Atom("true".into())),
                            guard: None,
                            body: vec![self.pick_num(s)],
                        },
                        CaseClause {
                            pattern: Pattern::Lit(Lit::Atom("false".into())),
                            guard: None,
                            body: vec![self.pick_num(s)],
                        },
                    ],
                )
            }
        }
    }

    fn test(&mut self, s: &Scope) -> GuardExpr {
        let a = if s.nums.is_empty() {
            gint(0)
        } else {
            gvar(&self.rng.pick(&s.nums).clone())
        };
        match self.rng.range(20) {
            12..=16 => {
                let f = *self.rng.pick(&[
                    "is_binary",
                    "is_bitstring",
                    "is_map",
                    "is_pid",
                    "is_port",
                    "is_reference",
                    "is_boolean",
                    "is_tuple",
                    "is_function",
                ]);
                GuardExpr::Bif(f.into(), vec![a])
            }
            17 => GuardExpr::Bif("is_function".into(), vec![a, gint(self.rng.range(3))]),
            18 | 19 => {
                let f = *self.rng.pick(&["byte_size", "bit_size", "tuple_size"]);
                GuardExpr::Binary(
                    BinOp::Gt,
                    Box::new(GuardExpr::Bif(f.into(), vec![a])),
                    Box::new(gint(self.rng.range(3))),
                )
            }
            0..=6 => {
                let op = *self.rng.pick(&[
                    BinOp::Lt,
                    BinOp::Le,
                    BinOp::Gt,
                    BinOp::Ge,
                    BinOp::ExactEq,
                    BinOp::ExactNeq,
                    BinOp::Eq,
                    BinOp::Neq,
                ]);
                let r = if s.nums.is_empty() || self.rng.chance(1, 2) {
                    gint(self.rng.pick(TYPED_INTS))
                } else {
                    gvar(&self.rng.pick(&s.nums).clone())
                };
                GuardExpr::Binary(op, Box::new(a), Box::new(r))
            }
            7 => {
                let f =
                    *self
                        .rng
                        .pick(&["is_integer", "is_atom", "is_float", "is_number", "is_list"]);
                GuardExpr::Bif(f.into(), vec![a])
            }
            8 => GuardExpr::Binary(
                BinOp::ExactEq,
                Box::new(GuardExpr::Binary(
                    BinOp::Band,
                    Box::new(a),
                    Box::new(gint(self.rng.range(4) + 1)),
                )),
                Box::new(gint(0)),
            ),
            9 => GuardExpr::Binary(
                BinOp::Gt,
                Box::new(GuardExpr::Binary(
                    *self.rng.pick(&[BinOp::Add, BinOp::Sub, BinOp::Rem]),
                    Box::new(a),
                    Box::new(gint(self.rng.range(5) + 1)),
                )),
                Box::new(gint(self.rng.range(5))),
            ),
            10 => {
                let b = self.test_leaf(s);
                GuardExpr::Binary(BinOp::AndAlso, Box::new(b), Box::new(self.test_leaf(s)))
            }
            _ => {
                let b = self.test_leaf(s);
                GuardExpr::Binary(BinOp::OrElse, Box::new(b), Box::new(self.test_leaf(s)))
            }
        }
    }

    fn test_leaf(&mut self, s: &Scope) -> GuardExpr {
        let a = if s.nums.is_empty() {
            gint(1)
        } else {
            gvar(&self.rng.pick(&s.nums).clone())
        };
        let op = *self
            .rng
            .pick(&[BinOp::Lt, BinOp::Ge, BinOp::ExactEq, BinOp::ExactNeq]);
        GuardExpr::Binary(op, Box::new(a), Box::new(gint(self.rng.range(9))))
    }

    fn guard(&mut self, s: &Scope) -> Guard {
        let n = if self.rng.chance(1, 4) { 2 } else { 1 };
        Guard {
            or_branches: (0..n)
                .map(|_| {
                    let m = if self.rng.chance(1, 4) { 2 } else { 1 };
                    (0..m).map(|_| self.test(s)).collect()
                })
                .collect(),
        }
    }

    fn join_if(&mut self, s: &Scope, depth: usize) -> Expr {
        let n = self.rng.range(2) + 1;
        let mut clauses: Vec<IfClause> = (0..n)
            .map(|_| IfClause {
                guard: self.guard(s),
                body: vec![self.num(s, depth)],
            })
            .collect();
        if self.rng.chance(15, 16) {
            clauses.push(IfClause {
                guard: guard_true(),
                body: vec![self.num(s, depth)],
            });
        }
        Expr::If(clauses)
    }

    fn join_case(&mut self, s: &Scope, depth: usize) -> Expr {
        let scrut = self.num(s, depth.min(1));
        let n = self.rng.range(3) + 1;
        let mut clauses = Vec::new();
        for _ in 0..n {
            let pattern = match self.rng.range(6) {
                0 if !s.nums.is_empty() => Pattern::Var(self.rng.pick(&s.nums).clone()),
                1 => Pattern::Lit(Lit::Atom(self.rng.pick(ATOMS).to_string())),
                _ => Pattern::Lit(Lit::Int(self.rng.pick(TYPED_INTS).to_string())),
            };
            clauses.push(CaseClause {
                pattern,
                guard: None,
                body: vec![self.num(s, depth)],
            });
        }
        let v = self.var("C");
        let mut inner = s.clone();
        inner.nums.push(v.clone());
        if self.rng.chance(1, 2) {
            clauses.push(CaseClause {
                pattern: Pattern::Var(v.clone()),
                guard: Some(self.guard(&inner)),
                body: vec![self.num(&inner, depth)],
            });
        }
        if self.rng.chance(15, 16) {
            clauses.push(CaseClause {
                pattern: Pattern::Var(v),
                guard: None,
                body: vec![self.num(&inner, depth)],
            });
        }
        Expr::Case(Box::new(scrut), clauses)
    }

    /// A `case` of an accumulator between tuples that begin with an atom.
    fn join_tagged(&mut self, s: &Scope, depth: usize) -> Expr {
        let scrut = match s.accs.len() {
            0 => self.pick_num(s),
            n => var(&s.accs[self.rng.range(n)]),
        };
        let n = self.rng.range(2) + 1;
        let mut clauses: Vec<CaseClause> = (0..n)
            .map(|_| {
                let mut inner = s.clone();
                let mut elems = vec![Pattern::Lit(Lit::Atom(self.rng.pick(TAGS).to_string()))];
                for _ in 0..self.rng.range(2) + 1 {
                    let v = self.var("E");
                    inner.nums.push(v.clone());
                    elems.push(Pattern::Var(v));
                }
                CaseClause {
                    pattern: Pattern::Tuple(elems),
                    guard: None,
                    body: vec![self.num(&inner, depth)],
                }
            })
            .collect();
        clauses.push(CaseClause {
            pattern: Pattern::Wild,
            guard: None,
            body: vec![self.num(s, depth)],
        });
        Expr::Case(Box::new(scrut), clauses)
    }

    /// A `case` that matches a binary in the middle of a function: an accumulator or one built
    /// for it.
    fn join_binary(&mut self, s: &Scope, depth: usize) -> Expr {
        let scrut = if s.accs.is_empty() || self.rng.chance(1, 3) {
            self.binary(s, None)
        } else {
            var(&self.rng.pick(&s.accs).clone())
        };
        let n = self.rng.range(2) + 1;
        let mut clauses: Vec<CaseClause> = (0..n)
            .map(|_| {
                let mut inner = s.clone();
                let n = self.rng.range(3);
                let mut segs: Vec<BinPatSeg> = (0..n).map(|_| self.segment(&mut inner)).collect();
                if self.rng.chance(7, 8) {
                    let v = self.var("Sub");
                    let pat = if self.rng.chance(1, 3) {
                        Pattern::Wild
                    } else {
                        inner.accs.push(v.clone());
                        Pattern::Var(v)
                    };
                    let ty = self.tail_type();
                    segs.push(BinPatSeg {
                        pat,
                        size: None,
                        ty,
                    });
                }
                let guard = self.rng.chance(1, 4).then(|| self.guard(&inner));
                CaseClause {
                    pattern: Pattern::Binary(segs),
                    guard,
                    body: vec![self.num(&inner, depth)],
                }
            })
            .collect();
        clauses.push(CaseClause {
            pattern: Pattern::Wild,
            guard: None,
            body: vec![self.num(s, depth)],
        });
        Expr::Case(Box::new(scrut), clauses)
    }

    fn tail_type(&mut self) -> BinSegType {
        match self.rng.range(6) {
            0 | 1 => BinSegType::Binary,
            2 | 3 => BinSegType::Bitstring,
            4 => BinSegType::Unit(*self.rng.pick(&[2, 3, 16, 24])),
            _ => BinSegType::Unit(16),
        }
    }

    /// A binary of `old` and one to three segments of any type.
    fn binary(&mut self, s: &Scope, old: Option<Expr>) -> Expr {
        let mut segs: Vec<BinExprSeg> = old
            .map(|expr| BinExprSeg {
                expr,
                size: None,
                ty: if self.rng.chance(1, 2) {
                    BinSegType::Binary
                } else {
                    BinSegType::Bitstring
                },
            })
            .into_iter()
            .collect();
        let integer = |little| BinSegType::Integer {
            signed: false,
            little,
        };
        for _ in 0..self.rng.range(3) + 1 {
            let little = self.rng.chance(1, 3);
            let low = |e| bin(BinOp::Band, e, int(127));
            match self.rng.range(10) {
                0..=3 => segs.push(BinExprSeg {
                    expr: self.num(s, 1),
                    size: Some(int(self.rng.pick(&["3", "8", "8", "16", "32"]))),
                    ty: integer(little),
                }),
                4 | 5 => segs.push(BinExprSeg {
                    expr: self.pick_num(s),
                    size: Some(int(self.rng.pick(&["16", "32", "64", "64"]))),
                    ty: BinSegType::Float { little },
                }),
                // Constant bytes in a row are one string segment.
                6 | 7 => {
                    let n = self.rng.range(12) + 2;
                    segs.extend((0..n).map(|i| BinExprSeg {
                        expr: int(97 + i),
                        size: Some(int(8)),
                        ty: integer(false),
                    }));
                }
                8 => {
                    let ty = *self.rng.pick(&[
                        BinSegType::Utf8,
                        BinSegType::Utf8,
                        BinSegType::Utf16 { little },
                        BinSegType::Utf32,
                    ]);
                    let e = self.pick_num(s);
                    segs.push(BinExprSeg {
                        expr: if self.rng.chance(3, 4) { low(e) } else { e },
                        size: None,
                        ty,
                    });
                }
                _ => segs.push(BinExprSeg {
                    expr: self.pick_num(s),
                    size: Some(bin(BinOp::Band, self.pick_num(s), int(31))),
                    ty: integer(little),
                }),
            }
        }
        Expr::BinConstruct(segs)
    }

    /// The end of a loop as programs often write it: a pair joined from a list's parts and from
    /// one last sum, compared and mostly returned without an allocation. Nothing after the sum can
    /// leave the region then, so what an exit of the sum still needs dies in it.
    fn last_sum(&mut self, s: &Scope) -> Vec<Expr> {
        let scrut = var(&self.rng.pick(&s.accs).clone());
        let (h, t) = (self.var("H"), self.var("T"));
        let (p, q) = (self.var("J"), self.var("J"));
        let op = *self.rng.pick(&[BinOp::Add, BinOp::Sub]);
        let mut sum = vec![
            bin(
                op,
                var(&self.rng.pick(&s.nums).clone()),
                int(self.rng.range(3) + 1),
            ),
            scrut.clone(),
        ];
        let mut parts = vec![var(&t), var(&h)];
        if self.rng.chance(1, 2) {
            sum.swap(0, 1);
        }
        if self.rng.chance(1, 2) {
            parts.swap(0, 1);
        }
        let join = Expr::Case(
            Box::new(scrut),
            vec![
                CaseClause {
                    pattern: Pattern::Cons(Box::new(Pattern::Var(h)), Box::new(Pattern::Var(t))),
                    guard: None,
                    body: vec![Expr::Tuple(parts)],
                },
                CaseClause {
                    pattern: Pattern::Wild,
                    guard: None,
                    body: vec![Expr::Tuple(sum)],
                },
            ],
        );
        vec![
            Expr::Match(
                Pattern::Tuple(vec![Pattern::Var(p.clone()), Pattern::Var(q.clone())]),
                Box::new(join),
            ),
            Expr::If(vec![
                IfClause {
                    guard: guard1(GuardExpr::Binary(
                        BinOp::ExactEq,
                        Box::new(gvar(&p)),
                        Box::new(gvar(&q)),
                    )),
                    body: vec![Expr::Lit(Lit::Atom("eq".into()))],
                },
                IfClause {
                    guard: guard_true(),
                    body: vec![match self.rng.range(4) {
                        0 => Expr::Tuple(vec![var(&p), var(&q)]),
                        1 => var(&p),
                        _ => var(&q),
                    }],
                },
            ]),
        ]
    }

    /// `{A, B, ..} = if .. end` or `case .. end`: several values joined at one merge, some of
    /// them computed in one branch and only passed on in the other.
    fn join_many(&mut self, s: &mut Scope) -> Expr {
        let n = self.rng.range(2) + 2;
        let join = if self.rng.chance(1, 3) {
            Expr::If(vec![
                IfClause {
                    guard: self.guard(s),
                    body: vec![self.branch(s, n)],
                },
                IfClause {
                    guard: guard_true(),
                    body: vec![self.branch(s, n)],
                },
            ])
        } else {
            let scrut = if s.accs.is_empty() || self.rng.chance(1, 3) {
                self.pick_num(s)
            } else {
                var(&self.rng.pick(&s.accs).clone())
            };
            let mut inner = s.clone();
            let pattern = if self.rng.chance(2, 3) {
                let (h, t) = (self.var("H"), self.var("T"));
                inner.nums.push(h.clone());
                inner.accs.push(t.clone());
                Pattern::Cons(Box::new(Pattern::Var(h)), Box::new(Pattern::Var(t)))
            } else {
                Pattern::Lit(Lit::Int(self.rng.pick(TYPED_INTS).to_string()))
            };
            Expr::Case(
                Box::new(scrut),
                vec![
                    CaseClause {
                        pattern,
                        guard: None,
                        body: vec![self.branch(&inner, n)],
                    },
                    CaseClause {
                        pattern: Pattern::Wild,
                        guard: None,
                        body: vec![self.branch(s, n)],
                    },
                ],
            )
        };
        let names: Vec<String> = (0..n).map(|_| self.var("J")).collect();
        s.nums.extend(names.iter().cloned());
        Expr::Match(
            Pattern::Tuple(names.into_iter().map(Pattern::Var).collect()),
            Box::new(join),
        )
    }

    /// The `n` values one branch gives to a merge.
    fn branch(&mut self, s: &Scope, n: usize) -> Expr {
        Expr::Tuple(
            (0..n)
                .map(|_| {
                    if self.rng.chance(1, 2) {
                        self.num(s, 1)
                    } else {
                        self.pick_num(s)
                    }
                })
                .collect(),
        )
    }

    /// An accumulator: holds numbers and at most one other accumulator, or appends a
    /// number to a binary.
    fn acc(&mut self, s: &Scope) -> Expr {
        let old = if s.accs.is_empty() {
            Expr::Lit(Lit::Nil)
        } else {
            var(&self.rng.pick(&s.accs).clone())
        };
        match self.rng.range(18) {
            0..=3 => old,
            12 | 13 => self.binary(s, Some(old)),
            14 => Expr::Tuple(vec![
                Expr::Lit(Lit::Atom(self.rng.pick(TAGS).to_string())),
                self.pick_num(s),
            ]),
            15..=17 => Expr::BinComp {
                elem: Box::new(self.pick_num(s)),
                var: self.var("C"),
                bits: *self.rng.pick(&[4, 8, 8, 16]),
                src: Box::new(self.binary(s, None)),
            },
            4 | 5 => Expr::Cons(Box::new(self.num(s, 1)), Box::new(old)),
            6 => Expr::Tuple(vec![self.pick_num(s), old]),
            7 => Expr::Tuple(vec![self.pick_num(s), self.pick_num(s)]),
            8 => self.num(s, 1),
            9 => Expr::Lit(Lit::Nil),
            10 => Expr::If(vec![
                IfClause {
                    guard: self.guard(s),
                    body: vec![old.clone()],
                },
                IfClause {
                    guard: guard_true(),
                    body: vec![Expr::Cons(Box::new(self.pick_num(s)), Box::new(old))],
                },
            ]),
            _ => Expr::MapNew(vec![
                (Expr::Lit(Lit::Atom("k0".into())), self.pick_num(s)),
                (Expr::Lit(Lit::Atom("k1".into())), self.pick_num(s)),
            ]),
        }
    }

    /// A value for the result: anything in scope.
    fn elem(&mut self, s: &Scope) -> Expr {
        match self.rng.range(8) {
            0..=3 => self.num(s, 1),
            4 => self.num(s, 2),
            5 => Expr::Tuple(vec![self.pick_num(s), self.pick_num(s), self.pick_num(s)]),
            6 => Expr::Cons(Box::new(self.pick_num(s)), Box::new(self.pick_num(s))),
            _ => self.all(s),
        }
    }

    /// Every number in scope at once: all of them live to the end.
    fn all(&mut self, s: &Scope) -> Expr {
        Expr::Tuple(s.nums.iter().map(|v| var(v)).collect())
    }

    fn rec_call(&mut self, f: &Loop, params: &[String], s: &Scope, next: &Expr) -> Expr {
        let mut args = Vec::with_capacity(f.kinds.len());
        for (i, &kind) in f.kinds.iter().enumerate() {
            args.push(if i == f.at {
                next.clone()
            } else if !matches!(kind, Kind::Num | Kind::Acc)
                || self.rng.chance(if f.bytes { 5 } else { 2 }, 6)
            {
                var(&params[i])
            } else if kind == Kind::Num {
                match self.rng.range(4) {
                    0 | 1 => self.pick_num(s),
                    _ => self.num(s, 1),
                }
            } else {
                self.acc(s)
            });
        }
        if self.rng.chance(1, 12) {
            Expr::RemoteCall("?MODULE".into(), f.name.clone(), args)
        } else {
            Expr::LocalCall(f.name.clone(), args)
        }
    }

    /// The statements before the result, extending the scope.
    /// `small` bodies leave most values with one use, and the last operation that can fail with
    /// the values that die there.
    fn statements(&mut self, s: &mut Scope, small: bool) -> Vec<Expr> {
        let n = match self.rng.range(8) {
            _ if small => self.rng.range(2) + 1,
            0 => 0,
            1..=5 => self.rng.range(3) + 1,
            6 => self.rng.range(4) + 3,
            // More live values than registers.
            _ => self.rng.range(8) + 7,
        };
        let mut body = Vec::new();
        for _ in 0..n {
            match self.rng.range(24) {
                0 => {
                    // An effect, whose order the mailbox shows.
                    let v = self.pick_num(s);
                    let to = match s.processes.first() {
                        Some(p) => var(p),
                        None => Expr::LocalCall("self".into(), vec![]),
                    };
                    let message = Expr::Tuple(vec![Expr::Lit(Lit::Atom("eff".into())), v]);
                    body.push(if self.rng.chance(1, 2) {
                        bin(BinOp::Send, to, message)
                    } else {
                        Expr::RemoteCall("erlang".into(), "send".into(), vec![to, message])
                    });
                }
                1 => {
                    let v = self.pick_num(s);
                    let pat = Pattern::Var(self.var("M"));
                    let Pattern::Var(name) = &pat else {
                        unreachable!()
                    };
                    let name = name.clone();
                    body.push(Expr::Match(
                        Pattern::Tuple(vec![pat, Pattern::Wild]),
                        Box::new(Expr::Tuple(vec![v, self.pick_num(s)])),
                    ));
                    s.nums.push(name);
                }
                k if k < 4 || (small && k < 14) => body.push(self.join_many(s)),
                _ => {
                    let depth = if small { 1 } else { self.rng.range(3) + 1 };
                    let e = self.num(s, depth);
                    let v = self.var("L");
                    body.push(Expr::Match(Pattern::Var(v.clone()), Box::new(e)));
                    s.nums.push(v);
                }
            }
        }
        body
    }

    fn rec_tree(
        &mut self,
        f: &Loop,
        params: &[String],
        s: &Scope,
        next: &Expr,
        depth: usize,
    ) -> Expr {
        // The recursive calls may sit in different branches.
        if depth > 0 && self.rng.chance(1, 4) {
            let g = self.guard(s);
            let a = self.rec_tree(f, params, s, next, depth - 1);
            let b = self.rec_tree(f, params, s, next, depth - 1);
            return Expr::If(vec![
                IfClause {
                    guard: g,
                    body: vec![a],
                },
                IfClause {
                    guard: guard_true(),
                    body: vec![b],
                },
            ]);
        }
        let call = self.rec_call(f, params, s, next);
        let rec = *self.rng.pick(&f.recs);
        match rec {
            Rec::Tail => call,
            Rec::Cons => Expr::Cons(Box::new(self.elem(s)), Box::new(call)),
            Rec::Cons2 => Expr::Cons(
                Box::new(self.elem(s)),
                Box::new(Expr::Cons(Box::new(self.elem(s)), Box::new(call))),
            ),
            Rec::Other => {
                let r = self.var("R");
                match self.rng.range(4) {
                    0 => bin(BinOp::Add, self.pick_num(s), call),
                    1 => Expr::Tuple(vec![self.pick_num(s), call]),
                    2 => Expr::Block(vec![
                        Expr::Match(Pattern::Var(r.clone()), Box::new(call)),
                        Expr::Tuple(vec![self.elem(s), var(&r)]),
                    ]),
                    _ => Expr::Block(vec![
                        Expr::Match(Pattern::Var(r.clone()), Box::new(call)),
                        Expr::Cons(Box::new(self.elem(s)), Box::new(var(&r))),
                    ]),
                }
            }
        }
    }

    fn segment(&mut self, s: &mut Scope) -> BinPatSeg {
        let bits = *self
            .rng
            .pick(&[1, 3, 4, 7, 8, 8, 8, 12, 16, 16, 24, 32, 32, 40, 59, 60, 64]);
        let ty = BinSegType::Integer {
            signed: self.rng.chance(1, 3),
            little: self.rng.chance(1, 3),
        };
        if self.rng.chance(1, 8) {
            let v = self.var("Sub");
            s.accs.push(v.clone());
            return BinPatSeg {
                pat: Pattern::Var(v),
                size: Some(BinSize::Lit(self.rng.range(10) + 1)),
                ty: if self.rng.chance(1, 2) {
                    BinSegType::Binary
                } else {
                    BinSegType::Bitstring
                },
            };
        }
        if self.rng.chance(1, 8) {
            return self.special_segment(s);
        }
        let pat = match self.rng.range(8) {
            0 => Pattern::Lit(Lit::Int(self.rng.range(4).to_string())),
            1 => Pattern::Wild,
            _ => {
                let v = self.var("B");
                s.nums.push(v.clone());
                Pattern::Var(v)
            }
        };
        BinPatSeg {
            pat,
            size: Some(BinSize::Lit(bits)),
            ty,
        }
    }

    /// A segment that is no integer of a constant size.
    fn special_segment(&mut self, s: &mut Scope) -> BinPatSeg {
        let integer = BinSegType::Integer {
            signed: self.rng.chance(1, 3),
            little: self.rng.chance(1, 3),
        };
        let little = self.rng.chance(1, 3);
        let (ty, size) = match self.rng.range(10) {
            5..=7 => (BinSegType::Utf8, None),
            8 => (BinSegType::Utf16 { little }, None),
            9 => (BinSegType::Utf32, None),
            0 => {
                let bits = *self.rng.pick(&[16, 32, 64]);
                (BinSegType::Float { little }, Some(BinSize::Lit(bits)))
            }
            1 => (BinSegType::Utf8, None),
            // A size matched just before.
            k => match s.nums.iter().rev().find(|v| v.starts_with('B')) {
                Some(n) if k == 2 => (BinSegType::Binary, Some(BinSize::Var(n.clone()))),
                Some(n) => (integer, Some(BinSize::Var(n.clone()))),
                None => (integer, Some(BinSize::Lit(8))),
            },
        };
        if size.is_none() && self.rng.chance(1, 3) {
            return BinPatSeg {
                pat: Pattern::Wild,
                size,
                ty,
            };
        }
        let v = self.var("B");
        if ty == BinSegType::Binary {
            s.accs.push(v.clone());
        } else {
            s.nums.push(v.clone());
        }
        BinPatSeg {
            pat: Pattern::Var(v),
            size,
            ty,
        }
    }

    fn function(&mut self, f: &Loop) -> Function {
        let n_rec = self.rng.range(3) + 1;
        let mut rec_clauses = Vec::new();
        let small = self.rng.chance(1, 3);
        for c in 0..n_rec {
            let mut scope = Scope::default();
            let mut params = Vec::new();
            for (i, &k) in f.kinds.iter().enumerate() {
                let v = self.var("P");
                if i != f.at {
                    scope.add(k, v.clone());
                }
                params.push(v);
            }
            let mut patterns: Vec<Pattern> =
                params.iter().map(|v| Pattern::Var(v.clone())).collect();
            // Repeated variables and literals in the head.
            let nums: Vec<usize> = (0..f.kinds.len())
                .filter(|&i| i != f.at && f.kinds[i] == Kind::Num)
                .collect();
            if c + 1 < n_rec && !nums.is_empty() && self.rng.chance(1, 4) {
                let i = *self.rng.pick(&nums);
                let j = *self.rng.pick(&nums);
                if i != j && self.rng.chance(1, 2) {
                    scope.nums.retain(|v| *v != params[i]);
                    patterns[i] = Pattern::Var(params[j].clone());
                    params[i] = params[j].clone();
                } else {
                    let lit = Lit::Int(self.rng.pick(TYPED_INTS).to_string());
                    patterns[i] =
                        Pattern::Match(Box::new(Pattern::Lit(lit)), Box::new(patterns[i].clone()));
                }
            }
            let next = match f.driver {
                Driver::List => {
                    let h = self.var("H");
                    let t = self.var("T");
                    if self.rng.chance(1, 8) {
                        let h2 = self.var("H");
                        scope.nums.push(h2.clone());
                        patterns[f.at] = Pattern::Cons(
                            Box::new(Pattern::Var(h.clone())),
                            Box::new(Pattern::Cons(
                                Box::new(Pattern::Var(h2)),
                                Box::new(Pattern::Var(t.clone())),
                            )),
                        );
                    } else {
                        patterns[f.at] = Pattern::Cons(
                            Box::new(Pattern::Var(h.clone())),
                            Box::new(Pattern::Var(t.clone())),
                        );
                    }
                    scope.nums.push(h);
                    var(&t)
                }
                Driver::Pairs => {
                    let (a, b, t) = (self.var("H"), self.var("H"), self.var("T"));
                    patterns[f.at] = Pattern::Cons(
                        Box::new(Pattern::Tuple(vec![
                            Pattern::Var(a.clone()),
                            Pattern::Var(b.clone()),
                        ])),
                        Box::new(Pattern::Var(t.clone())),
                    );
                    scope.nums.push(a);
                    scope.nums.push(b);
                    var(&t)
                }
                Driver::Counter => {
                    let v = params[f.at].clone();
                    scope.nums.push(v.clone());
                    bin(BinOp::Sub, var(&v), int(self.rng.range(2) + 1))
                }
                Driver::Binary => {
                    let n = self.rng.range(4) + 1;
                    let mut segs: Vec<BinPatSeg> = Vec::new();
                    // Now and then the first clause takes few elements, those that begin with
                    // some byte, and has what a region leaves to the baseline: the loop is
                    // installed for the other clauses.
                    let rare = c == 0 && n_rec > 1 && !f.bytes && self.rng.chance(2, 3);
                    if rare {
                        segs.push(BinPatSeg {
                            pat: Pattern::Lit(Lit::Int(self.rng.range(4).to_string())),
                            size: Some(BinSize::Lit(8)),
                            ty: BinSegType::Integer {
                                signed: false,
                                little: false,
                            },
                        });
                        let special = self.special_segment(&mut scope);
                        segs.push(special);
                    } else if f.bytes {
                        let v = self.var("B");
                        scope.nums.push(v.clone());
                        segs.push(BinPatSeg {
                            pat: Pattern::Var(v),
                            size: Some(BinSize::Lit(8)),
                            ty: BinSegType::Integer {
                                signed: self.rng.chance(1, 3),
                                little: false,
                            },
                        });
                    } else {
                        segs.extend((0..n).map(|_| self.segment(&mut scope)));
                    }
                    let t = self.var("T");
                    if rare && self.rng.chance(1, 2) {
                        scope.accs.push(t.clone());
                    }
                    segs.push(BinPatSeg {
                        pat: Pattern::Var(t.clone()),
                        size: None,
                        ty: if self.rng.chance(1, 2) {
                            BinSegType::Bitstring
                        } else {
                            self.tail_type()
                        },
                    });
                    patterns[f.at] = Pattern::Binary(segs);
                    var(&t)
                }
            };
            let counter = (f.driver == Driver::Counter).then(|| {
                GuardExpr::Binary(BinOp::Gt, Box::new(gvar(&params[f.at])), Box::new(gint(0)))
            });
            let mut guard = (c + 1 < n_rec || self.rng.chance(1, 8)).then(|| self.guard(&scope));
            if let Some(positive) = counter {
                // The counter's test ends the loop: it is part of every alternative.
                let g = guard.get_or_insert(Guard {
                    or_branches: vec![vec![]],
                });
                for b in &mut g.or_branches {
                    b.insert(0, positive.clone());
                }
            }
            let mut body = self.statements(&mut scope, small);
            let depth = self.rng.range(3);
            let tail = self.rec_tree(f, &params, &scope, &next, depth);
            body.push(tail);
            rec_clauses.push(Clause {
                patterns,
                guard,
                body,
            });
        }
        // The end of the recursion.
        let mut scope = Scope::default();
        let mut patterns = Vec::new();
        for (i, &k) in f.kinds.iter().enumerate() {
            let v = self.var("P");
            patterns.push(match f.driver {
                Driver::List | Driver::Pairs if i == f.at => Pattern::Lit(Lit::Nil),
                Driver::Counter if i == f.at && self.rng.chance(1, 2) => {
                    Pattern::Lit(Lit::Int("0".into()))
                }
                // The leftovers of a match end the loop with an exception.
                Driver::Binary if i == f.at && (f.bytes || self.rng.chance(1, 2)) => {
                    Pattern::Binary(vec![])
                }
                _ => {
                    scope.add(if i == f.at { Kind::Acc } else { k }, v.clone());
                    Pattern::Var(v)
                }
            });
        }
        // The code after the loop is in the loop's region too.
        let mut body = if !f.bytes && self.rng.chance(1, 2) {
            let small = self.rng.chance(1, 2);
            self.statements(&mut scope, small)
        } else {
            Vec::new()
        };
        if f.driver != Driver::Counter
            && !scope.accs.is_empty()
            && !scope.nums.is_empty()
            && self.rng.chance(if f.bytes { 3 } else { 1 }, 4)
        {
            body.extend(self.last_sum(&scope));
            return self.whole(f, rec_clauses, patterns, body);
        }
        let builds_list = f.recs.iter().all(|r| matches!(r, Rec::Cons | Rec::Cons2));
        let end = if builds_list && self.rng.chance(1, 2) {
            Expr::Lit(Lit::Nil)
        } else {
            let all: Vec<Expr> = scope
                .nums
                .iter()
                .chain(&scope.accs)
                .map(|v| var(v))
                .collect();
            // Without an allocation the last operation that can fail is one of the statements.
            if self.rng.chance(1, 2) && !all.is_empty() {
                self.rng.pick(&all).clone()
            } else if builds_list {
                Expr::List(all)
            } else {
                Expr::Tuple(all)
            }
        };
        body.push(end);
        self.whole(f, rec_clauses, patterns, body)
    }

    /// The function of `f`: its recursive clauses and the end of the recursion, in some order.
    fn whole(
        &mut self,
        f: &Loop,
        rec_clauses: Vec<Clause>,
        patterns: Vec<Pattern>,
        body: Vec<Expr>,
    ) -> Function {
        let mut clauses = Vec::new();
        let end = Clause {
            patterns,
            guard: None,
            body,
        };
        // A binary's last clause takes what the others leave.
        if f.driver != Driver::Binary && self.rng.chance(1, 2) {
            clauses.push(end);
            clauses.extend(rec_clauses);
        } else {
            clauses.extend(rec_clauses);
            clauses.push(end);
        }
        if f.driver == Driver::Counter {
            // The end clause may match every counter.
            let end_at = clauses
                .iter()
                .position(|c| c.guard.is_none())
                .expect("the end clause");
            let end = clauses.remove(end_at);
            clauses.push(end);
        }
        Function {
            name: f.name.clone(),
            arity: f.kinds.len(),
            exported: true,
            clauses,
        }
    }

    /// An element of a driving list or a number argument; `wild` allows any type.
    fn arg_num(&mut self, wild: bool) -> Expr {
        if !wild {
            return if self.rng.chance(1, 30) {
                int(self.rng.pick(BORDER_INTS))
            } else {
                int(self.rng.range_i64(-3, 12))
            };
        }
        match self.rng.range(18) {
            17 => Expr::Tuple(vec![Expr::Lit(Lit::Atom("a".into())), int(3)]),
            12 | 13 => Expr::Lit(Lit::Bytes(
                (0..self.rng.range(4)).map(|b| b as u8).collect(),
            )),
            14 => Expr::MapNew(vec![(int(1), int(2))]),
            15 => Expr::Lit(Lit::Atom("true".into())),
            16 => Expr::FunRefRemote("erlang".into(), "abs".into(), 1),
            0..=4 => int(self.rng.range_i64(-3, 12)),
            5 | 6 => int(self.rng.pick(BORDER_INTS)),
            7 | 8 => Expr::Lit(Lit::Float(self.rng.pick(FLOATS).to_string())),
            9 => Expr::Lit(Lit::Atom(self.rng.pick(ATOMS).to_string())),
            10 => Expr::Lit(Lit::Nil),
            _ => Expr::Tuple(vec![int(1), Expr::Lit(Lit::Atom("a".into()))]),
        }
    }

    fn driver_arg(&mut self, f: &Loop, wild: bool) -> Expr {
        let long = self.rng.chance(1, 8);
        match f.driver {
            Driver::Counter => {
                if wild && self.rng.chance(1, 6) {
                    Expr::Lit(Lit::Float("7.0".into()))
                } else if long {
                    int(self.rng.range_i64(100, 400))
                } else {
                    int(self.rng.range_i64(-1, 40))
                }
            }
            Driver::Binary => {
                let n = if long { 400 } else { self.rng.range(60) };
                let small = self.rng.chance(1, 2);
                let bytes = (0..n)
                    .map(|_| self.rng.range(if small { 4 } else { 256 }) as u8)
                    .collect();
                Expr::Lit(Lit::Bytes(bytes))
            }
            Driver::List | Driver::Pairs => {
                if long && !wild {
                    // `lists:seq` keeps the source small.
                    let n = self.rng.range_i64(100, 600);
                    let seq = Expr::RemoteCall("lists".into(), "seq".into(), vec![int(1), int(n)]);
                    if f.driver == Driver::List {
                        return seq;
                    }
                    let v = self.var("Q");
                    return Expr::ListComp {
                        elem: Box::new(Expr::Tuple(vec![
                            bin(BinOp::Band, var(&v), int(7)),
                            var(&v),
                        ])),
                        var: v,
                        list: Box::new(seq),
                        filter: None,
                    };
                }
                let n = self.rng.range(24);
                // One element of another type late in the list.
                let odd = if wild { self.rng.range(n + 1) } else { n };
                let elems: Vec<Expr> = (0..n)
                    .map(|i| {
                        let w = i == odd;
                        if f.driver == Driver::Pairs {
                            Expr::Tuple(vec![self.arg_num(false), self.arg_num(w)])
                        } else {
                            self.arg_num(w)
                        }
                    })
                    .collect();
                if wild && self.rng.chance(1, 5) {
                    let tail = self.arg_num(true);
                    elems
                        .into_iter()
                        .rev()
                        .fold(tail, |t, h| Expr::Cons(Box::new(h), Box::new(t)))
                } else {
                    Expr::List(elems)
                }
            }
        }
    }

    /// An integer within 3 of an end of the small range: arithmetic on it in a loop, and once
    /// more after it, overflows in some iteration or not at all.
    fn near_border(&mut self) -> Expr {
        let end: i64 = if self.rng.chance(1, 2) {
            (1 << 59) - 1
        } else {
            -(1 << 59)
        };
        int(end + self.rng.range_i64(-3, 4))
    }

    fn case(&mut self, f: &Loop, wild: bool, border: bool) -> TestCase {
        let args = (0..f.kinds.len())
            .map(|i| {
                if i == f.at {
                    self.driver_arg(f, wild)
                } else if border && f.kinds[i] == Kind::Num && self.rng.chance(2, 3) {
                    self.near_border()
                } else if f.kinds[i] == Kind::Num {
                    let w = wild && self.rng.chance(1, 2);
                    self.arg_num(w)
                } else if f.kinds[i] == Kind::Fun {
                    Expr::LocalCall("pick".into(), vec![int(self.rng.range(6))])
                } else if f.kinds[i] == Kind::Module {
                    Expr::LocalCall("module".into(), vec![int(self.rng.range(8))])
                } else if f.kinds[i] == Kind::Process {
                    // The process that makes the call (`fuzz_worker:outcome/3`).
                    Expr::Lit(Lit::Atom("fuzz_self".into()))
                } else if self.rng.chance(1, 2) {
                    Expr::Lit(Lit::Nil)
                } else if self.rng.chance(1, 2) {
                    Expr::BinConstruct(vec![])
                } else {
                    self.arg_num(true)
                }
            })
            .collect();
        TestCase {
            func: f.name.clone(),
            args,
        }
    }
}

/// A module of 2-4 random self-recursive functions, each called with integers, with
/// arguments of any type and with integers at the ends of the small range.
pub fn generate_loops(seed: u64) -> Module {
    let mut g = Gen {
        rng: Rng::from_seed(seed ^ 0x6c6f_6f70_735f_7632),
        next_var: 0,
    };
    let n = g.rng.range(3) + 2;
    let mut loops = Vec::new();
    for i in 0..n {
        let arity = g.rng.range(6) + 1;
        let driver = *g.rng.pick(&[
            Driver::List,
            Driver::List,
            Driver::List,
            Driver::Pairs,
            Driver::Counter,
            Driver::Counter,
            Driver::Binary,
            Driver::Binary,
        ]);
        let recs = match g.rng.range(10) {
            0..=2 => vec![Rec::Tail],
            3..=5 => vec![Rec::Cons],
            6 => vec![Rec::Cons, Rec::Cons2],
            7 | 8 => vec![Rec::Cons, Rec::Cons, Rec::Tail],
            _ => vec![Rec::Other, Rec::Tail],
        };
        let at = g.rng.range(arity);
        let kinds = (0..arity)
            .map(|_| match g.rng.range(24) {
                0..=14 => Kind::Num,
                15..=20 => Kind::Acc,
                21 => Kind::Fun,
                22 => Kind::Module,
                _ => Kind::Process,
            })
            .collect();
        loops.push(Loop {
            name: format!("f{i}"),
            driver,
            at,
            kinds,
            recs,
            bytes: driver == Driver::Binary && g.rng.chance(1, 3),
        });
    }
    let mut functions: Vec<Function> = loops.iter().map(|f| g.function(f)).collect();
    let s = Scope {
        nums: vec!["X".into(), "Y".into()],
        ..Scope::default()
    };
    // The body of the function called from inside the loops; it calls nothing itself.
    let body = loop {
        let e = g.num(&s, 2);
        if !calls_aux(&e) {
            break e;
        }
    };
    functions.push(Function {
        name: "aux".into(),
        arity: 2,
        exported: true,
        clauses: vec![Clause {
            patterns: vec![Pattern::Var("X".into()), Pattern::Var("Y".into())],
            guard: None,
            body: vec![body],
        }],
    });
    functions.push(module_of());
    functions.push(fun_of());
    let mut cases = Vec::new();
    for f in &loops {
        for (wild, border) in [
            (false, false),
            (false, false),
            (true, false),
            (true, false),
            (false, true),
            (false, true),
        ] {
            cases.push(g.case(f, wild, border));
        }
    }
    Module {
        seed,
        name: format!("fuzz_{seed}"),
        functions,
        cases,
    }
}

/// `name(X)` returns one of `values` for the numbers from 1, and `other` for every other term.
fn chosen(name: &str, values: Vec<Expr>, other: Expr) -> Function {
    let clause = |pattern, value| Clause {
        patterns: vec![pattern],
        guard: None,
        body: vec![value],
    };
    let mut clauses: Vec<Clause> = values
        .into_iter()
        .zip(1..)
        .map(|(value, i)| clause(Pattern::Lit(Lit::Int(i.to_string())), value))
        .collect();
    clauses.push(clause(Pattern::Wild, other));
    Function {
        name: name.into(),
        arity: 1,
        exported: true,
        clauses,
    }
}

/// The module an `apply` calls: now and then one that does not exist.
fn module_of() -> Function {
    let atom = |a: &str| Expr::Lit(Lit::Atom(a.into()));
    chosen("module", vec![atom("no_module")], atom("erlang"))
}

/// The fun a call calls: local, external, with free variables or none, of a wrong arity.
fn fun_of() -> Function {
    let swap = Expr::AnonFun(
        None,
        vec![Clause {
            patterns: vec![Pattern::Var("A".into()), Pattern::Var("B".into())],
            guard: None,
            body: vec![bin(BinOp::Sub, var("B"), var("A"))],
        }],
    );
    chosen(
        "pick",
        vec![
            Expr::FunRefLocal("aux".into(), 2),
            swap,
            Expr::FunRefRemote("erlang".into(), "abs".into(), 1),
        ],
        Expr::FunRefRemote("erlang".into(), "max".into(), 2),
    )
}

/// Whether `e` calls the module's own functions, which may call `aux`.
fn calls_aux(e: &Expr) -> bool {
    let text = format!("{e:?}");
    ["aux", "pick", "module"]
        .iter()
        .any(|f| text.contains(&format!("LocalCall(\"{f}\"")))
}
