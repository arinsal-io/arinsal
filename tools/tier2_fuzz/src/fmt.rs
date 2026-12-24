//! Pretty-printer from tier2_fuzz AST to valid Erlang source code.

use crate::ast::*;
use std::fmt::Write;

pub fn format_module(m: &Module) -> String {
    let mut out = String::with_capacity(4096);
    let _ = writeln!(out, "%% seed: {}", m.seed);
    let _ = writeln!(out, "-module({}).", m.name);
    let _ = writeln!(
        out,
        "-compile([nowarn_unused_vars, nowarn_unused_function, nowarn_shadow_vars, nowarn_nomatch, nowarn_useless_building])."
    );
    let mut exports: Vec<String> = vec!["fuzz_cases/0".to_string()];
    for f in &m.functions {
        if f.exported {
            exports.push(format!("{}/{}", f.name, f.arity));
        }
    }
    let _ = writeln!(out, "-export([{}]).\n", exports.join(", "));

    // fuzz_cases/0
    out.push_str("fuzz_cases() ->\n    [\n");
    for (i, tc) in m.cases.iter().enumerate() {
        let sep = if i + 1 < m.cases.len() { "," } else { "" };
        out.push_str("        {");
        out.push_str(&tc.func);
        out.push_str(", [");
        for (j, arg) in tc.args.iter().enumerate() {
            if j > 0 {
                out.push_str(", ");
            }
            fmt_expr(arg, &mut out);
        }
        let _ = writeln!(out, "]}}{sep}");
    }
    out.push_str("    ].\n\n");

    for f in &m.functions {
        for (i, cl) in f.clauses.iter().enumerate() {
            let term = if i + 1 < f.clauses.len() { ";" } else { "." };
            out.push_str(&f.name);
            out.push('(');
            for (j, p) in cl.patterns.iter().enumerate() {
                if j > 0 {
                    out.push_str(", ");
                }
                fmt_pat(p, &mut out);
            }
            out.push(')');
            if let Some(g) = &cl.guard {
                out.push_str(" when ");
                fmt_guard(g, &mut out);
            }
            out.push_str(" ->\n    ");
            fmt_body(&cl.body, &mut out);
            let _ = writeln!(out, "{term}");
        }
        out.push('\n');
    }

    out
}

fn fmt_lit(lit: &Lit, out: &mut String) {
    match lit {
        Lit::Int(s) | Lit::Float(s) | Lit::Atom(s) => out.push_str(s),
        Lit::Nil => out.push_str("[]"),
        Lit::Bytes(bytes) => {
            out.push_str("<<");
            for (i, b) in bytes.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{b}");
            }
            out.push_str(">>");
        }
    }
}

fn fmt_unop(op: UnOp) -> &'static str {
    match op {
        UnOp::Plus => "+",
        UnOp::Minus => "-",
        UnOp::Bnot => "bnot ",
        UnOp::Not => "not ",
    }
}

fn fmt_binop(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "div",
        BinOp::Rem => "rem",
        BinOp::FDiv => "/",
        BinOp::Band => "band",
        BinOp::Bor => "bor",
        BinOp::Bxor => "bxor",
        BinOp::Bsl => "bsl",
        BinOp::Bsr => "bsr",
        BinOp::Eq => "==",
        BinOp::Neq => "/=",
        BinOp::ExactEq => "=:=",
        BinOp::ExactNeq => "=/=",
        BinOp::Lt => "<",
        BinOp::Le => "=<",
        BinOp::Gt => ">",
        BinOp::Ge => ">=",
        BinOp::AndAlso => "andalso",
        BinOp::OrElse => "orelse",
        BinOp::Xor => "xor",
        BinOp::ListAppend => "++",
        BinOp::ListSub => "--",
        BinOp::Send => "!",
    }
}

fn fmt_seg_type(ty: BinSegType, out: &mut String) {
    match ty {
        BinSegType::Integer { signed, little } => {
            out.push_str("/integer");
            out.push_str(if signed { "-signed" } else { "-unsigned" });
            out.push_str(if little { "-little" } else { "-big" });
        }
        BinSegType::Float { little } => {
            out.push_str("/float");
            out.push_str(if little { "-little" } else { "-big" });
        }
        BinSegType::Binary => out.push_str("/binary"),
        BinSegType::Bitstring => out.push_str("/bitstring"),
        BinSegType::Unit(unit) => {
            let _ = write!(out, "/binary-unit:{unit}");
        }
        BinSegType::Utf8 => out.push_str("/utf8"),
        BinSegType::Utf16 { little } => {
            out.push_str(if little { "/utf16-little" } else { "/utf16" });
        }
        BinSegType::Utf32 => out.push_str("/utf32"),
    }
}

fn fmt_pat(pat: &Pattern, out: &mut String) {
    match pat {
        Pattern::Wild => out.push('_'),
        Pattern::Var(v) => out.push_str(v),
        Pattern::Lit(l) => fmt_lit(l, out),
        Pattern::Cons(h, t) => {
            out.push('[');
            fmt_pat(h, out);
            out.push_str(" | ");
            fmt_pat(t, out);
            out.push(']');
        }
        Pattern::Tuple(elems) => {
            out.push('{');
            for (i, e) in elems.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                fmt_pat(e, out);
            }
            out.push('}');
        }
        Pattern::Map(entries) => {
            out.push_str("#{");
            for (i, (k, v)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                match k {
                    MapKey::Lit(l) => fmt_lit(l, out),
                    MapKey::Var(s) => out.push_str(s),
                }
                out.push_str(" := ");
                fmt_pat(v, out);
            }
            out.push('}');
        }
        Pattern::Binary(segs) => {
            out.push_str("<<");
            for (i, seg) in segs.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                fmt_pat(&seg.pat, out);
                if let Some(sz) = &seg.size {
                    out.push(':');
                    match sz {
                        BinSize::Lit(n) => {
                            let _ = write!(out, "{n}");
                        }
                        BinSize::Var(v) => out.push_str(v),
                    }
                }
                fmt_seg_type(seg.ty, out);
            }
            out.push_str(">>");
        }
        Pattern::Match(a, b) => {
            out.push('(');
            fmt_pat(a, out);
            out.push_str(" = ");
            fmt_pat(b, out);
            out.push(')');
        }
    }
}

fn fmt_guard(g: &Guard, out: &mut String) {
    for (i, branch) in g.or_branches.iter().enumerate() {
        if i > 0 {
            out.push_str("; ");
        }
        for (j, expr) in branch.iter().enumerate() {
            if j > 0 {
                out.push_str(", ");
            }
            fmt_guard_expr(expr, out);
        }
    }
}

fn fmt_guard_expr(e: &GuardExpr, out: &mut String) {
    match e {
        GuardExpr::Lit(l) => fmt_lit(l, out),
        GuardExpr::Var(v) => out.push_str(v),
        GuardExpr::Unary(op, inner) => {
            out.push('(');
            out.push_str(fmt_unop(*op));
            out.push('(');
            fmt_guard_expr(inner, out);
            out.push_str("))");
        }
        GuardExpr::Binary(op, l, r) => {
            out.push('(');
            fmt_guard_expr(l, out);
            out.push(' ');
            out.push_str(fmt_binop(*op));
            out.push(' ');
            fmt_guard_expr(r, out);
            out.push(')');
        }
        GuardExpr::Bif(name, args) => {
            out.push_str(name);
            out.push('(');
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                fmt_guard_expr(a, out);
            }
            out.push(')');
        }
        GuardExpr::Tuple(elems) => {
            out.push('{');
            for (i, el) in elems.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                fmt_guard_expr(el, out);
            }
            out.push('}');
        }
        GuardExpr::Cons(h, t) => {
            out.push('[');
            fmt_guard_expr(h, out);
            out.push_str(" | ");
            fmt_guard_expr(t, out);
            out.push(']');
        }
        GuardExpr::Map(entries) => {
            out.push_str("#{");
            for (i, (k, v)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                fmt_guard_expr(k, out);
                out.push_str(" => ");
                fmt_guard_expr(v, out);
            }
            out.push('}');
        }
    }
}

fn fmt_body(body: &[Expr], out: &mut String) {
    for (i, e) in body.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        fmt_expr(e, out);
    }
}

fn fmt_expr(e: &Expr, out: &mut String) {
    match e {
        Expr::Lit(l) => fmt_lit(l, out),
        Expr::Var(v) => out.push_str(v),
        Expr::Unary(op, inner) => {
            out.push('(');
            out.push_str(fmt_unop(*op));
            out.push('(');
            fmt_expr(inner, out);
            out.push_str("))");
        }
        Expr::Binary(op, l, r) => {
            out.push('(');
            fmt_expr(l, out);
            out.push(' ');
            out.push_str(fmt_binop(*op));
            out.push(' ');
            fmt_expr(r, out);
            out.push(')');
        }
        Expr::Match(p, rhs) => {
            out.push('(');
            fmt_pat(p, out);
            out.push_str(" = ");
            fmt_expr(rhs, out);
            out.push(')');
        }
        Expr::Tuple(elems) => {
            out.push('{');
            for (i, el) in elems.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                fmt_expr(el, out);
            }
            out.push('}');
        }
        Expr::Cons(h, t) => {
            out.push('[');
            fmt_expr(h, out);
            out.push_str(" | ");
            fmt_expr(t, out);
            out.push(']');
        }
        Expr::List(elems) => {
            out.push('[');
            for (i, el) in elems.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                fmt_expr(el, out);
            }
            out.push(']');
        }
        Expr::MapNew(entries) => {
            out.push_str("#{");
            for (i, (k, v)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                fmt_expr(k, out);
                out.push_str(" => ");
                fmt_expr(v, out);
            }
            out.push('}');
        }
        Expr::MapUpdate(base, entries) => {
            let direct = matches!(base.as_ref(), Expr::Var(_) | Expr::MapNew(_));
            if direct {
                fmt_expr(base, out);
                out.push_str("#{");
                fmt_map_updates(entries, out);
                out.push('}');
            } else {
                out.push_str("(fun(MapBase) -> MapBase#{");
                fmt_map_updates(entries, out);
                out.push_str("} end)(");
                fmt_expr(base, out);
                out.push(')');
            }
        }
        Expr::BinConstruct(segs) => {
            out.push_str("<<");
            for (i, seg) in segs.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push('(');
                fmt_expr(&seg.expr, out);
                out.push(')');
                if let Some(sz) = &seg.size {
                    out.push_str(":(");
                    fmt_expr(sz, out);
                    out.push(')');
                }
                fmt_seg_type(seg.ty, out);
            }
            out.push_str(">>");
        }
        Expr::Case(scrut, clauses) => {
            out.push_str("(case ");
            fmt_expr(scrut, out);
            out.push_str(" of ");
            for (i, cl) in clauses.iter().enumerate() {
                if i > 0 {
                    out.push_str("; ");
                }
                fmt_pat(&cl.pattern, out);
                if let Some(g) = &cl.guard {
                    out.push_str(" when ");
                    fmt_guard(g, out);
                }
                out.push_str(" -> ");
                fmt_body(&cl.body, out);
            }
            out.push_str(" end)");
        }
        Expr::If(clauses) => {
            out.push_str("(if ");
            for (i, cl) in clauses.iter().enumerate() {
                if i > 0 {
                    out.push_str("; ");
                }
                fmt_guard(&cl.guard, out);
                out.push_str(" -> ");
                fmt_body(&cl.body, out);
            }
            out.push_str(" end)");
        }
        Expr::Block(exprs) => {
            out.push_str("(begin ");
            fmt_body(exprs, out);
            out.push_str(" end)");
        }
        Expr::LocalCall(name, args) => {
            out.push_str(name);
            out.push('(');
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                fmt_expr(a, out);
            }
            out.push(')');
        }
        Expr::RemoteCall(m, f, args) => {
            out.push_str(m);
            out.push(':');
            out.push_str(f);
            out.push('(');
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                fmt_expr(a, out);
            }
            out.push(')');
        }
        Expr::FunCall(callee, args) => {
            let direct = matches!(
                callee.as_ref(),
                Expr::Var(_)
                    | Expr::AnonFun(_, _)
                    | Expr::FunRefLocal(_, _)
                    | Expr::FunRefRemote(_, _, _)
            );
            if direct {
                if matches!(callee.as_ref(), Expr::Var(_)) {
                    fmt_expr(callee, out);
                } else {
                    out.push('(');
                    fmt_expr(callee, out);
                    out.push(')');
                }
                out.push('(');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    fmt_expr(a, out);
                }
                out.push(')');
            } else {
                // Bind arbitrary callee expressions so `(atom)(Args)` isn't parsed as a local call.
                out.push_str("(fun(FnCallee) -> FnCallee(");
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    fmt_expr(a, out);
                }
                out.push_str(") end)(");
                fmt_expr(callee, out);
                out.push(')');
            }
        }
        Expr::AnonFun(name, clauses) => {
            out.push_str("(fun ");
            for (i, cl) in clauses.iter().enumerate() {
                if i > 0 {
                    out.push_str("; ");
                }
                if let Some(n) = name {
                    out.push_str(n);
                }
                out.push('(');
                for (j, p) in cl.patterns.iter().enumerate() {
                    if j > 0 {
                        out.push_str(", ");
                    }
                    fmt_pat(p, out);
                }
                out.push(')');
                if let Some(g) = &cl.guard {
                    out.push_str(" when ");
                    fmt_guard(g, out);
                }
                out.push_str(" -> ");
                fmt_body(&cl.body, out);
            }
            out.push_str(" end)");
        }
        Expr::FunRefLocal(name, arity) => {
            let _ = write!(out, "fun {name}/{arity}");
        }
        Expr::FunRefRemote(m, f, arity) => {
            let _ = write!(out, "fun {m}:{f}/{arity}");
        }
        Expr::Try {
            body,
            of_clauses,
            catch_clauses,
            after,
        } => {
            out.push_str("(try ");
            fmt_body(body, out);
            if !of_clauses.is_empty() {
                out.push_str(" of ");
                for (i, cl) in of_clauses.iter().enumerate() {
                    if i > 0 {
                        out.push_str("; ");
                    }
                    fmt_pat(&cl.pattern, out);
                    if let Some(g) = &cl.guard {
                        out.push_str(" when ");
                        fmt_guard(g, out);
                    }
                    out.push_str(" -> ");
                    fmt_body(&cl.body, out);
                }
            }
            if !catch_clauses.is_empty() {
                out.push_str(" catch ");
                for (i, cl) in catch_clauses.iter().enumerate() {
                    if i > 0 {
                        out.push_str("; ");
                    }
                    match cl.class {
                        CatchClass::Error => out.push_str("error"),
                        CatchClass::Exit => out.push_str("exit"),
                        CatchClass::Throw => out.push_str("throw"),
                        CatchClass::Any => out.push('_'),
                        CatchClass::Var(id) => {
                            let _ = write!(out, "Cls{id}");
                        }
                    }
                    out.push(':');
                    fmt_pat(&cl.reason, out);
                    if let Some(st) = &cl.stack_var {
                        out.push(':');
                        out.push_str(st);
                    }
                    if let Some(g) = &cl.guard {
                        out.push_str(" when ");
                        fmt_guard(g, out);
                    }
                    out.push_str(" -> ");
                    fmt_body(&cl.body, out);
                }
            }
            if !after.is_empty() {
                out.push_str(" after ");
                fmt_body(after, out);
            }
            out.push_str(" end)");
        }
        Expr::OldCatch(inner) => {
            out.push_str("(catch (");
            fmt_expr(inner, out);
            out.push_str("))");
        }
        Expr::ListComp {
            elem,
            var,
            list,
            filter,
        } => {
            out.push('[');
            fmt_expr(elem, out);
            out.push_str(" || ");
            out.push_str(var);
            out.push_str(" <- ");
            fmt_expr(list, out);
            if let Some(f) = filter {
                out.push_str(", ");
                fmt_expr(f, out);
            }
            out.push(']');
        }
        Expr::BinComp {
            elem,
            var,
            bits,
            src,
        } => {
            let _ = write!(out, "<< <<(");
            fmt_expr(elem, out);
            let _ = write!(out, "):{bits}>> || <<{var}:{bits}>> <= ");
            fmt_expr(src, out);
            out.push_str(" >>");
        }
        Expr::SelfSendRecv {
            tag,
            payload,
            bind_var,
            guard,
            match_body,
            timeout_body,
        } => {
            out.push_str("(begin self() ! {");
            out.push_str(tag);
            out.push_str(", ");
            fmt_expr(payload, out);
            out.push_str("}, receive {");
            out.push_str(tag);
            out.push_str(", ");
            out.push_str(bind_var);
            out.push('}');
            if let Some(g) = guard {
                out.push_str(" when ");
                fmt_guard(g, out);
            }
            out.push_str(" -> ");
            fmt_body(match_body, out);
            out.push_str(" after 0 -> ");
            fmt_body(timeout_body, out);
            out.push_str(" end end)");
        }
    }
}

fn fmt_map_updates(entries: &[(Expr, MapOp, Expr)], out: &mut String) {
    for (i, (k, op, v)) in entries.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        fmt_expr(k, out);
        match op {
            MapOp::Assoc => out.push_str(" => "),
            MapOp::Exact => out.push_str(" := "),
        }
        fmt_expr(v, out);
    }
}
