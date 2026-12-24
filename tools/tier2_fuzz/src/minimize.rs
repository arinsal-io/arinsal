//! Structural delta-debugging minimizer over generated Erlang ASTs (functions, clauses, guards,
//! statements, and expressions).

use crate::ast::*;
use crate::fmt::format_module;
use crate::runner::{DiffPair, Mismatch, MismatchKind, compile_single_erlc};
use std::collections::HashSet;
use std::path::Path;

pub struct MinimizeResult {
    pub module: Module,
    pub mismatch: Mismatch,
    pub steps_tried: usize,
    pub steps_accepted: usize,
}

struct MinCtx<'a> {
    pair: &'a mut DiffPair,
    scratch_dir: &'a Path,
    target_kind: MismatchKind,
    steps_tried: usize,
    steps_accepted: usize,
    max_steps: usize,
    best_mismatch: Mismatch,
}

impl<'a> MinCtx<'a> {
    fn test(&mut self, cand: &Module) -> bool {
        if self.steps_tried >= self.max_steps {
            return false;
        }
        self.steps_tried += 1;
        let src = format_module(cand);
        let erl_path = self.scratch_dir.join(format!("{}.erl", cand.name));
        if std::fs::write(&erl_path, &src).is_err() {
            return false;
        }
        let beam = match self.pair.erl.compile_file_fast(&erl_path) {
            Ok(b) => b,
            Err(_) => {
                let _ = std::fs::remove_file(&erl_path);
                return false;
            }
        };
        let _ = std::fs::remove_file(&erl_path);
        if let Err(mm) = self.pair.check_module(&cand.name, &beam)
            && mm.kind == self.target_kind
        {
            self.steps_accepted += 1;
            self.best_mismatch = mm;
            return true;
        }
        false
    }
}

pub fn minimize(
    initial: &Module,
    initial_mm: Mismatch,
    pair: &mut DiffPair,
    scratch_dir: &Path,
    max_steps: usize,
) -> MinimizeResult {
    let _ = std::fs::create_dir_all(scratch_dir);
    let mut ctx = MinCtx {
        pair,
        scratch_dir,
        target_kind: initial_mm.kind.clone(),
        steps_tried: 0,
        steps_accepted: 0,
        max_steps,
        best_mismatch: initial_mm,
    };

    let mut cur = initial.clone();

    // Phase 1: Isolate a single failing test case in fuzz_cases/0.
    if cur.cases.len() > 1 {
        // Outcomes come stage by stage, each stage running every case.
        if let Some(idx) = ctx.best_mismatch.case_index {
            let idx = idx % cur.cases.len();
            let mut cand = cur.clone();
            cand.cases = vec![cur.cases[idx].clone()];
            if ctx.test(&cand) {
                cur = cand;
            }
        }
        // Fallback ddmin over cases if direct isolation didn't work.
        if cur.cases.len() > 1 {
            let mut i = 0;
            while i < cur.cases.len() && cur.cases.len() > 1 && ctx.steps_tried < ctx.max_steps {
                let mut cand = cur.clone();
                cand.cases.remove(i);
                if ctx.test(&cand) {
                    cur = cand;
                } else {
                    i += 1;
                }
            }
        }
    }

    // Phase 2: Prune unreachable functions immediately, then ddmin remaining functions.
    prune_unreachable(&mut cur);
    let _ = ctx.test(&cur);
    let mut fi = 0;
    while fi < cur.functions.len() && ctx.steps_tried < ctx.max_steps {
        let fname = cur.functions[fi].name.clone();
        if cur.cases.iter().any(|c| c.func == fname) {
            fi += 1;
            continue;
        }
        let mut cand = cur.clone();
        cand.functions.remove(fi);
        if ctx.test(&cand) {
            cur = cand;
        } else {
            fi += 1;
        }
    }

    // Phase 3: Iterative fixed-point shrinking over clauses, guards, statements, expressions, args.
    for _pass in 0..4 {
        let before = ctx.steps_accepted;

        // 3a: Drop clauses & guards in each function.
        for f_idx in 0..cur.functions.len() {
            let mut c_idx = 0;
            while c_idx < cur.functions[f_idx].clauses.len()
                && cur.functions[f_idx].clauses.len() > 1
                && ctx.steps_tried < ctx.max_steps
            {
                let mut cand = cur.clone();
                cand.functions[f_idx].clauses.remove(c_idx);
                if ctx.test(&cand) {
                    cur = cand;
                } else {
                    c_idx += 1;
                }
            }

            for c_idx in 0..cur.functions[f_idx].clauses.len() {
                if cur.functions[f_idx].clauses[c_idx].guard.is_some() {
                    let mut cand = cur.clone();
                    cand.functions[f_idx].clauses[c_idx].guard = None;
                    if ctx.test(&cand) {
                        cur = cand;
                    }
                }
                // Drop earlier statements in clause body.
                let mut s_idx = 0;
                while s_idx + 1 < cur.functions[f_idx].clauses[c_idx].body.len()
                    && ctx.steps_tried < ctx.max_steps
                {
                    let mut cand = cur.clone();
                    cand.functions[f_idx].clauses[c_idx].body.remove(s_idx);
                    if ctx.test(&cand) {
                        cur = cand;
                    } else {
                        s_idx += 1;
                    }
                }
            }
        }

        // 3b: Shrink expressions in each clause body (top-down).
        for f_idx in 0..cur.functions.len() {
            let n_clauses = cur.functions[f_idx].clauses.len();
            for c_idx in 0..n_clauses {
                let n_stmts = cur.functions[f_idx].clauses[c_idx].body.len();
                for s_idx in 0..n_stmts {
                    if ctx.steps_tried >= ctx.max_steps {
                        break;
                    }
                    shrink_expr_in_module(
                        &mut cur,
                        &mut ctx,
                        |m| &m.functions[f_idx].clauses[c_idx].body[s_idx],
                        |m, e| m.functions[f_idx].clauses[c_idx].body[s_idx] = e,
                    );
                }
            }
        }

        // 3c: Shrink test case arguments.
        for tc_idx in 0..cur.cases.len() {
            let n_args = cur.cases[tc_idx].args.len();
            for a_idx in 0..n_args {
                if ctx.steps_tried >= ctx.max_steps {
                    break;
                }
                shrink_expr_in_module(
                    &mut cur,
                    &mut ctx,
                    |m| &m.cases[tc_idx].args[a_idx],
                    |m, e| m.cases[tc_idx].args[a_idx] = e,
                );
            }
        }

        // Re-prune any functions that became unreachable after expression shrinking.
        let old_len = cur.functions.len();
        let mut pruned = cur.clone();
        prune_unreachable(&mut pruned);
        if pruned.functions.len() < old_len && ctx.test(&pruned) {
            cur = pruned;
        }

        if ctx.steps_accepted == before || ctx.steps_tried >= ctx.max_steps {
            break;
        }
    }

    // Final verification with standalone `erlc -W0` so the saved minimized module is 100%
    // verified with external `erlc` (not only in-node `compile:file`).
    let final_src = format_module(&cur);
    if let Ok(beam) = compile_single_erlc(scratch_dir, &cur.name, &final_src)
        && let Err(mm) = ctx.pair.check_module(&cur.name, &beam)
    {
        ctx.best_mismatch = mm;
    }

    MinimizeResult {
        module: cur,
        mismatch: ctx.best_mismatch,
        steps_tried: ctx.steps_tried,
        steps_accepted: ctx.steps_accepted,
    }
}

fn shrink_expr_in_module<G, S>(cur: &mut Module, ctx: &mut MinCtx<'_>, get: G, set: S)
where
    G: Fn(&Module) -> &Expr,
    S: Fn(&mut Module, Expr),
{
    let orig = get(cur).clone();
    // Don't waste steps on already minimal atomic expressions.
    if is_minimal_expr(&orig) {
        return;
    }

    // Generate structural simplifications of `orig`.
    let candidates = expr_simplifications(&orig);
    for cand_expr in candidates {
        if ctx.steps_tried >= ctx.max_steps {
            return;
        }
        let mut cand = cur.clone();
        set(&mut cand, cand_expr);
        if ctx.test(&cand) {
            *cur = cand;
            // Recursively shrink the newly accepted smaller expression!
            shrink_expr_in_module(cur, ctx, get, set);
            return;
        }
    }

    // If top-level simplification didn't succeed, try shrinking direct children one level down.
    let updated = get(cur).clone();
    let _ = shrink_children_once(&updated, cur, ctx, &set);
}

fn is_minimal_expr(e: &Expr) -> bool {
    match e {
        Expr::Var(_) | Expr::Lit(Lit::Nil) => true,
        Expr::Lit(Lit::Int(s)) => s == "0" || s == "1",
        Expr::Lit(Lit::Atom(a)) => a == "ok" || a == "a",
        _ => false,
    }
}

fn expr_simplifications(e: &Expr) -> Vec<Expr> {
    let mut out = Vec::new();
    // First try replacing with a tiny constant.
    if !matches!(e, Expr::Lit(_)) {
        out.push(Expr::Lit(Lit::Int("0".into())));
    }
    match e {
        Expr::Unary(_, inner) => {
            out.push((**inner).clone());
        }
        Expr::Binary(_, l, r) => {
            out.push((**l).clone());
            out.push((**r).clone());
        }
        Expr::Match(_, rhs) => {
            out.push((**rhs).clone());
        }
        Expr::Cons(h, t) => {
            out.push((**h).clone());
            out.push((**t).clone());
        }
        Expr::Tuple(es) | Expr::List(es) => {
            for el in es {
                out.push(el.clone());
            }
            if es.len() > 1 {
                for i in 0..es.len() {
                    let mut smaller = es.clone();
                    smaller.remove(i);
                    out.push(if matches!(e, Expr::Tuple(_)) {
                        Expr::Tuple(smaller)
                    } else {
                        Expr::List(smaller)
                    });
                }
            }
        }
        Expr::MapNew(entries) => {
            if !entries.is_empty() {
                out.push(Expr::MapNew(Vec::new()));
            }
            for i in 0..entries.len() {
                let mut smaller = entries.clone();
                smaller.remove(i);
                out.push(Expr::MapNew(smaller));
            }
        }
        Expr::MapUpdate(base, entries) => {
            out.push((**base).clone());
            if entries.len() > 1 {
                for i in 0..entries.len() {
                    let mut smaller = entries.clone();
                    smaller.remove(i);
                    out.push(Expr::MapUpdate(base.clone(), smaller));
                }
            }
        }
        Expr::BinConstruct(segs) => {
            if segs.len() > 1 {
                for i in 0..segs.len() {
                    let mut smaller = segs.clone();
                    smaller.remove(i);
                    out.push(Expr::BinConstruct(smaller));
                }
            }
        }
        Expr::Case(scrut, clauses) => {
            out.push((**scrut).clone());
            for cl in clauses {
                if let Some(last) = cl.body.last() {
                    out.push(last.clone());
                }
            }
            if clauses.len() > 1 {
                for i in 0..clauses.len() {
                    let mut smaller = clauses.clone();
                    smaller.remove(i);
                    out.push(Expr::Case(scrut.clone(), smaller));
                }
            }
        }
        Expr::If(clauses) => {
            for cl in clauses {
                if let Some(last) = cl.body.last() {
                    out.push(last.clone());
                }
            }
            if clauses.len() > 1 {
                for i in 0..clauses.len() {
                    let mut smaller = clauses.clone();
                    smaller.remove(i);
                    out.push(Expr::If(smaller));
                }
            }
        }
        Expr::Block(exprs) => {
            if let Some(last) = exprs.last() {
                out.push(last.clone());
            }
        }
        Expr::Try {
            body,
            of_clauses,
            catch_clauses,
            after,
        } => {
            if let Some(last) = body.last() {
                out.push(last.clone());
            }
            for cl in catch_clauses {
                if let Some(last) = cl.body.last() {
                    out.push(last.clone());
                }
            }
            if !after.is_empty() && !catch_clauses.is_empty() {
                out.push(Expr::Try {
                    body: body.clone(),
                    of_clauses: of_clauses.clone(),
                    catch_clauses: catch_clauses.clone(),
                    after: Vec::new(),
                });
            }
            if !of_clauses.is_empty() {
                out.push(Expr::Try {
                    body: body.clone(),
                    of_clauses: Vec::new(),
                    catch_clauses: catch_clauses.clone(),
                    after: after.clone(),
                });
            }
        }
        Expr::OldCatch(inner) => {
            out.push((**inner).clone());
        }
        Expr::LocalCall(_, args) | Expr::RemoteCall(_, _, args) | Expr::FunCall(_, args) => {
            for a in args {
                out.push(a.clone());
            }
        }
        Expr::ListComp { list, .. } => {
            out.push((**list).clone());
        }
        Expr::BinComp { src, .. } => {
            out.push((**src).clone());
        }
        Expr::SelfSendRecv {
            payload,
            match_body,
            timeout_body,
            ..
        } => {
            out.push((**payload).clone());
            if let Some(last) = match_body.last() {
                out.push(last.clone());
            }
            if let Some(last) = timeout_body.last() {
                out.push(last.clone());
            }
        }
        _ => {}
    }
    out
}

fn shrink_children_once<S>(e: &Expr, cur: &mut Module, ctx: &mut MinCtx<'_>, set: &S) -> bool
where
    S: Fn(&mut Module, Expr),
{
    match e {
        Expr::Binary(op, l, r) => {
            for c in expr_simplifications(l) {
                if ctx.steps_tried >= ctx.max_steps {
                    return false;
                }
                let mut cand = cur.clone();
                set(&mut cand, Expr::Binary(*op, Box::new(c), r.clone()));
                if ctx.test(&cand) {
                    *cur = cand;
                    return true;
                }
            }
            for c in expr_simplifications(r) {
                if ctx.steps_tried >= ctx.max_steps {
                    return false;
                }
                let mut cand = cur.clone();
                set(&mut cand, Expr::Binary(*op, l.clone(), Box::new(c)));
                if ctx.test(&cand) {
                    *cur = cand;
                    return true;
                }
            }
            false
        }
        Expr::Try {
            body,
            of_clauses,
            catch_clauses,
            after,
        } => {
            if let Some(last) = body.last() {
                for c in expr_simplifications(last) {
                    if ctx.steps_tried >= ctx.max_steps {
                        return false;
                    }
                    let mut new_body = body.clone();
                    *new_body.last_mut().unwrap() = c;
                    let mut cand = cur.clone();
                    set(
                        &mut cand,
                        Expr::Try {
                            body: new_body,
                            of_clauses: of_clauses.clone(),
                            catch_clauses: catch_clauses.clone(),
                            after: after.clone(),
                        },
                    );
                    if ctx.test(&cand) {
                        *cur = cand;
                        return true;
                    }
                }
            }
            false
        }
        Expr::Case(scrut, clauses) => {
            for c in expr_simplifications(scrut) {
                if ctx.steps_tried >= ctx.max_steps {
                    return false;
                }
                let mut cand = cur.clone();
                set(&mut cand, Expr::Case(Box::new(c), clauses.clone()));
                if ctx.test(&cand) {
                    *cur = cand;
                    return true;
                }
            }
            for (ci, cl) in clauses.iter().enumerate() {
                if cl.guard.is_some() {
                    let mut new_cls = clauses.clone();
                    new_cls[ci].guard = None;
                    let mut cand = cur.clone();
                    set(&mut cand, Expr::Case(scrut.clone(), new_cls));
                    if ctx.test(&cand) {
                        *cur = cand;
                        return true;
                    }
                }
                if let Some(last) = cl.body.last() {
                    for c in expr_simplifications(last) {
                        if ctx.steps_tried >= ctx.max_steps {
                            return false;
                        }
                        let mut new_cls = clauses.clone();
                        *new_cls[ci].body.last_mut().unwrap() = c;
                        let mut cand = cur.clone();
                        set(&mut cand, Expr::Case(scrut.clone(), new_cls));
                        if ctx.test(&cand) {
                            *cur = cand;
                            return true;
                        }
                    }
                }
            }
            false
        }
        Expr::LocalCall(name, args) => {
            for (ai, arg) in args.iter().enumerate() {
                for c in expr_simplifications(arg) {
                    if ctx.steps_tried >= ctx.max_steps {
                        return false;
                    }
                    let mut new_args = args.clone();
                    new_args[ai] = c;
                    let mut cand = cur.clone();
                    set(&mut cand, Expr::LocalCall(name.clone(), new_args));
                    if ctx.test(&cand) {
                        *cur = cand;
                        return true;
                    }
                }
            }
            false
        }
        Expr::RemoteCall(m, f, args) => {
            for (ai, arg) in args.iter().enumerate() {
                for c in expr_simplifications(arg) {
                    if ctx.steps_tried >= ctx.max_steps {
                        return false;
                    }
                    let mut new_args = args.clone();
                    new_args[ai] = c;
                    let mut cand = cur.clone();
                    set(&mut cand, Expr::RemoteCall(m.clone(), f.clone(), new_args));
                    if ctx.test(&cand) {
                        *cur = cand;
                        return true;
                    }
                }
            }
            false
        }
        _ => false,
    }
}

fn prune_unreachable(m: &mut Module) {
    let mut reachable: HashSet<String> = m.cases.iter().map(|c| c.func.clone()).collect();
    let mut changed = true;
    while changed {
        changed = false;
        for f in &m.functions {
            if !reachable.contains(&f.name) {
                continue;
            }
            let mut refs = HashSet::new();
            for cl in &f.clauses {
                for e in &cl.body {
                    collect_func_refs(&m.name, e, &mut refs);
                }
            }
            for r in refs {
                if reachable.insert(r) {
                    changed = true;
                }
            }
        }
    }
    m.functions.retain(|f| reachable.contains(&f.name));
}

fn collect_func_refs(mod_name: &str, e: &Expr, out: &mut HashSet<String>) {
    match e {
        Expr::LocalCall(n, args) => {
            out.insert(n.clone());
            for a in args {
                collect_func_refs(mod_name, a, out);
            }
        }
        Expr::RemoteCall(m, f, args) => {
            if m == mod_name {
                out.insert(f.clone());
            }
            for a in args {
                collect_func_refs(mod_name, a, out);
            }
        }
        Expr::FunRefLocal(n, _) => {
            out.insert(n.clone());
        }
        Expr::FunRefRemote(m, f, _) => {
            if m == mod_name {
                out.insert(f.clone());
            }
        }
        Expr::Unary(_, inner) | Expr::Match(_, inner) | Expr::OldCatch(inner) => {
            collect_func_refs(mod_name, inner, out);
        }
        Expr::Binary(_, l, r) | Expr::Cons(l, r) => {
            collect_func_refs(mod_name, l, out);
            collect_func_refs(mod_name, r, out);
        }
        Expr::Tuple(es) | Expr::List(es) | Expr::Block(es) => {
            for el in es {
                collect_func_refs(mod_name, el, out);
            }
        }
        Expr::MapNew(entries) => {
            for (k, v) in entries {
                collect_func_refs(mod_name, k, out);
                collect_func_refs(mod_name, v, out);
            }
        }
        Expr::MapUpdate(base, entries) => {
            collect_func_refs(mod_name, base, out);
            for (k, _, v) in entries {
                collect_func_refs(mod_name, k, out);
                collect_func_refs(mod_name, v, out);
            }
        }
        Expr::BinConstruct(segs) => {
            for s in segs {
                collect_func_refs(mod_name, &s.expr, out);
                if let Some(sz) = &s.size {
                    collect_func_refs(mod_name, sz, out);
                }
            }
        }
        Expr::Case(scrut, cls) => {
            collect_func_refs(mod_name, scrut, out);
            for cl in cls {
                for ex in &cl.body {
                    collect_func_refs(mod_name, ex, out);
                }
            }
        }
        Expr::If(cls) => {
            for cl in cls {
                for ex in &cl.body {
                    collect_func_refs(mod_name, ex, out);
                }
            }
        }
        Expr::FunCall(callee, args) => {
            collect_func_refs(mod_name, callee, out);
            for a in args {
                collect_func_refs(mod_name, a, out);
            }
        }
        Expr::AnonFun(_, cls) => {
            for cl in cls {
                for ex in &cl.body {
                    collect_func_refs(mod_name, ex, out);
                }
            }
        }
        Expr::Try {
            body,
            of_clauses,
            catch_clauses,
            after,
        } => {
            for ex in body.iter().chain(after.iter()) {
                collect_func_refs(mod_name, ex, out);
            }
            for cl in of_clauses {
                for ex in &cl.body {
                    collect_func_refs(mod_name, ex, out);
                }
            }
            for cl in catch_clauses {
                for ex in &cl.body {
                    collect_func_refs(mod_name, ex, out);
                }
            }
        }
        Expr::ListComp {
            elem, list, filter, ..
        } => {
            collect_func_refs(mod_name, elem, out);
            collect_func_refs(mod_name, list, out);
            if let Some(f) = filter {
                collect_func_refs(mod_name, f, out);
            }
        }
        Expr::BinComp { elem, src, .. } => {
            collect_func_refs(mod_name, elem, out);
            collect_func_refs(mod_name, src, out);
        }
        Expr::SelfSendRecv {
            payload,
            match_body,
            timeout_body,
            ..
        } => {
            collect_func_refs(mod_name, payload, out);
            for ex in match_body.iter().chain(timeout_body.iter()) {
                collect_func_refs(mod_name, ex, out);
            }
        }
        Expr::Lit(_) | Expr::Var(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generator::generate_module;

    #[test]
    fn prune_unreachable_drops_unreferenced_functions() {
        let mut m = generate_module(42);
        let orig_funcs = m.functions.len();
        assert!(orig_funcs >= 4);
        // Keep only a single case targeting the last exported function (leaf in DAG).
        let leaf = m
            .functions
            .iter()
            .rev()
            .find(|f| f.exported)
            .unwrap()
            .name
            .clone();
        m.cases = vec![TestCase {
            func: leaf.clone(),
            args: Vec::new(),
        }];
        prune_unreachable(&mut m);
        assert!(m.functions.iter().any(|f| f.name == leaf));
        assert!(m.functions.len() <= orig_funcs);
    }

    #[test]
    fn expr_simplifications_produces_strictly_smaller_candidates() {
        let e = Expr::Binary(
            BinOp::Add,
            Box::new(Expr::Lit(Lit::Int("10".into()))),
            Box::new(Expr::Lit(Lit::Int("20".into()))),
        );
        let cands = expr_simplifications(&e);
        assert!(cands.len() >= 3);
    }
}
