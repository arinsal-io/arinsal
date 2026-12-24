//! Structured Erlang AST for tier2_fuzz generation and structural delta-debugging minimization.

#[derive(Clone, Debug)]
pub struct Module {
    pub seed: u64,
    pub name: String,
    pub functions: Vec<Function>,
    pub cases: Vec<TestCase>,
}

#[derive(Clone, Debug)]
pub struct TestCase {
    pub func: String,
    pub args: Vec<Expr>,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub name: String,
    pub arity: usize,
    pub exported: bool,
    pub clauses: Vec<Clause>,
}

#[derive(Clone, Debug)]
pub struct Clause {
    pub patterns: Vec<Pattern>,
    pub guard: Option<Guard>,
    pub body: Vec<Expr>,
}

#[derive(Clone, Debug)]
pub struct CaseClause {
    pub pattern: Pattern,
    pub guard: Option<Guard>,
    pub body: Vec<Expr>,
}

#[derive(Clone, Debug)]
pub struct IfClause {
    pub guard: Guard,
    pub body: Vec<Expr>,
}

#[derive(Clone, Debug)]
pub struct CatchClause {
    pub class: CatchClass,
    pub reason: Pattern,
    pub stack_var: Option<String>,
    pub guard: Option<Guard>,
    pub body: Vec<Expr>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatchClass {
    Error,
    Exit,
    Throw,
    Any,
    Var(u32),
}

#[derive(Clone, Debug)]
pub enum Lit {
    Int(String),
    Float(String),
    Atom(String),
    Nil,
    Bytes(Vec<u8>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Plus,
    Minus,
    Bnot,
    Not,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    FDiv,
    Band,
    Bor,
    Bxor,
    Bsl,
    Bsr,
    Eq,
    Neq,
    ExactEq,
    ExactNeq,
    Lt,
    Le,
    Gt,
    Ge,
    AndAlso,
    OrElse,
    Xor,
    ListAppend,
    ListSub,
    Send,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapOp {
    Assoc, // =>
    Exact, // :=
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinSegType {
    Integer {
        signed: bool,
        little: bool,
    },
    Float {
        little: bool,
    },
    Binary,
    Bitstring,
    /// The rest of the bits, whose number is a multiple of the unit.
    Unit(u16),
    Utf8,
    Utf16 {
        little: bool,
    },
    Utf32,
}

#[derive(Clone, Debug)]
pub struct BinPatSeg {
    pub pat: Pattern,
    pub size: Option<BinSize>,
    pub ty: BinSegType,
}

#[derive(Clone, Debug)]
pub enum BinSize {
    Lit(usize),
    Var(String),
}

#[derive(Clone, Debug)]
pub struct BinExprSeg {
    pub expr: Expr,
    pub size: Option<Expr>,
    pub ty: BinSegType,
}

#[derive(Clone, Debug)]
pub enum Pattern {
    Wild,
    Var(String),
    Lit(Lit),
    Cons(Box<Pattern>, Box<Pattern>),
    Tuple(Vec<Pattern>),
    Map(Vec<(MapKey, Pattern)>),
    Binary(Vec<BinPatSeg>),
    Match(Box<Pattern>, Box<Pattern>),
}

#[derive(Clone, Debug)]
pub enum MapKey {
    Lit(Lit),
    Var(String),
}

/// Disjunction (`;`) of conjunctions (`,`) of guard expressions.
#[derive(Clone, Debug)]
pub struct Guard {
    pub or_branches: Vec<Vec<GuardExpr>>,
}

#[derive(Clone, Debug)]
pub enum GuardExpr {
    Lit(Lit),
    Var(String),
    Unary(UnOp, Box<GuardExpr>),
    Binary(BinOp, Box<GuardExpr>, Box<GuardExpr>),
    Bif(String, Vec<GuardExpr>),
    Tuple(Vec<GuardExpr>),
    Cons(Box<GuardExpr>, Box<GuardExpr>),
    Map(Vec<(GuardExpr, GuardExpr)>),
}

#[derive(Clone, Debug)]
pub enum Expr {
    Lit(Lit),
    Var(String),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    Match(Pattern, Box<Expr>),
    Tuple(Vec<Expr>),
    Cons(Box<Expr>, Box<Expr>),
    List(Vec<Expr>),
    MapNew(Vec<(Expr, Expr)>),
    MapUpdate(Box<Expr>, Vec<(Expr, MapOp, Expr)>),
    BinConstruct(Vec<BinExprSeg>),
    Case(Box<Expr>, Vec<CaseClause>),
    If(Vec<IfClause>),
    Block(Vec<Expr>),
    LocalCall(String, Vec<Expr>),
    RemoteCall(String, String, Vec<Expr>),
    FunCall(Box<Expr>, Vec<Expr>),
    AnonFun(Option<String>, Vec<Clause>),
    FunRefLocal(String, usize),
    FunRefRemote(String, String, usize),
    Try {
        body: Vec<Expr>,
        of_clauses: Vec<CaseClause>,
        catch_clauses: Vec<CatchClause>,
        after: Vec<Expr>,
    },
    OldCatch(Box<Expr>),
    ListComp {
        elem: Box<Expr>,
        var: String,
        list: Box<Expr>,
        filter: Option<Box<Expr>>,
    },
    BinComp {
        elem: Box<Expr>,
        var: String,
        bits: usize,
        src: Box<Expr>,
    },
    SelfSendRecv {
        tag: String,
        payload: Box<Expr>,
        bind_var: String,
        guard: Option<Guard>,
        match_body: Vec<Expr>,
        timeout_body: Vec<Expr>,
    },
}
