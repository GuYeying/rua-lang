//! 路径归一化：把 `crate::` / `self::` / `super::` 就地改写成**从 crate 根起的绝对路径**。
//!
//! 为什么在 AST 上做一次，而不是让每个解析器自己认前缀（ADR-078）：
//! `self::f()` 出现在表达式的调用点、`-> super::T` 出现在类型标注、
//! `m::E::A` 出现在模式里 —— 解析它们的地方有七八处（analysis 的函数/类型解析、
//! emit 的调用点与类型名、match 的变体判定）。在这些地方各写一遍前缀规则，
//! 迟早会有一处漏掉或写歪；在**模块登记时**统一归一化，后面所有环节只需要
//! 处理"绝对路径"这一种形态。
//!
//! 归一化需要两个信息，都只有模块图有：当前模块的逻辑名、根模块的逻辑名。

use crate::ast::*;
use rua_core::path::{join_module, split_module_prefix};

/// 把整个文件（含嵌套 `mod`）里的路径改写成绝对路径。
///
/// `logical` 是这个文件的入口模块逻辑名；`root` 是根模块逻辑名。
pub fn absolutize(module: &mut Module, logical: &str, root: &str) {
    items(&mut module.items, logical, root);
}

fn items(list: &mut [Item], logical: &str, root: &str) {
    for it in list {
        item(it, logical, root);
    }
}

fn item(it: &mut Item, logical: &str, root: &str) {
    match it {
        // `use super::*;` 的 `path` **只是那个前缀**，它指向哪个模块要由
        // "谁在用它"决定，所以留到分析阶段再折（`Analyzer::collect_glob`）。
        // 折成绝对路径会丢掉"这是相对谁说的"这条信息。
        Item::Use(u) if !u.glob => segs(&mut u.path, logical, root),
        Item::Use(_) => {}
        Item::Fn(f) => fn_decl(f, logical, root),
        Item::Struct(s) => {
            for f in &mut s.fields {
                ty(&mut f.ty, logical, root);
                if let Some(d) = &mut f.default {
                    expr(d, logical, root);
                }
            }
        }
        Item::Enum(e) => {
            for v in &mut e.variants {
                match &mut v.kind {
                    VariantKind::Unit => {}
                    VariantKind::Tuple(list) => {
                        for t in list {
                            ty(t, logical, root);
                        }
                    }
                    VariantKind::Struct(fields) => {
                        for f in fields {
                            ty(&mut f.ty, logical, root);
                            if let Some(d) = &mut f.default {
                                expr(d, logical, root);
                            }
                        }
                    }
                }
            }
        }
        Item::Trait(t) => {
            for m in &mut t.methods {
                for p in &mut m.params {
                    if let Some(t) = &mut p.ty {
                        ty(t, logical, root);
                    }
                }
                if let Some(r) = &mut m.ret {
                    ty(r, logical, root);
                }
            }
        }
        Item::Impl(i) => {
            if let Some(n) = &mut i.trait_name {
                name(n, logical, root);
            }
            name(&mut i.target, logical, root);
            for f in &mut i.fns {
                fn_decl(f, logical, root);
            }
        }
        Item::TypeAlias(t) => ty(&mut t.ty, logical, root),
        Item::Const(c) => {
            ty(&mut c.ty, logical, root);
            expr(&mut c.value, logical, root);
        }
        Item::Mod(m) => {
            // 子模块的路径按"声明处的目录"推：根的直接子模块不带前缀。
            let child = if logical == root {
                m.name.clone()
            } else {
                format!("{logical}.{}", m.name)
            };
            items(&mut m.items, &child, root);
        }
    }
}

fn fn_decl(f: &mut FnDecl, logical: &str, root: &str) {
    for p in &mut f.params {
        if let Some(t) = &mut p.ty {
            ty(t, logical, root);
        }
    }
    if let Some(r) = &mut f.ret {
        ty(r, logical, root);
    }
    if let Some(b) = &mut f.body {
        block(b, logical, root);
    }
}

fn block(b: &mut Block, logical: &str, root: &str) {
    for s in &mut b.stmts {
        match s {
            Stmt::Let(l) => {
                if let Some(t) = &mut l.ty {
                    ty(t, logical, root);
                }
                expr(&mut l.value, logical, root);
            }
            Stmt::Value { expr: e, .. } => expr(e, logical, root),
        }
    }
}

fn ty(t: &mut TypeRef, logical: &str, root: &str) {
    name(&mut t.name, logical, root);
    for a in &mut t.args {
        ty(a, logical, root);
    }
    if let Some(sig) = &mut t.fn_sig {
        for p in &mut sig.params {
            ty(p, logical, root);
        }
        if let Some(r) = &mut sig.ret {
            ty(r, logical, root);
        }
    }
}

fn pat(p: &mut Pattern, logical: &str, root: &str) {
    match &mut p.kind {
        PatternKind::Path(path) => segs(&mut path.segments, logical, root),
        PatternKind::Struct { path, fields, .. } => {
            segs(&mut path.segments, logical, root);
            for f in fields {
                if let Some(p) = &mut f.pat {
                    pat(p, logical, root);
                }
            }
        }
        PatternKind::Variant { path, items } => {
            segs(&mut path.segments, logical, root);
            for p in items {
                pat(p, logical, root);
            }
        }
        PatternKind::Or(list) => {
            for p in list {
                pat(p, logical, root);
            }
        }
        PatternKind::Type(t) => ty(t, logical, root),
        _ => {}
    }
}

fn expr(e: &mut Expr, logical: &str, root: &str) {
    match &mut e.kind {
        ExprKind::Path(p) => segs(&mut p.segments, logical, root),
        ExprKind::Interp(pieces) => {
            for p in pieces {
                if let StrPiece::Expr(e) = p {
                    expr(e, logical, root);
                }
            }
        }
        ExprKind::Await(x) | ExprKind::Unary { rhs: x, .. } | ExprKind::Try(x) => {
            expr(x, logical, root)
        }
        ExprKind::Binary { lhs, rhs, .. } => {
            expr(lhs, logical, root);
            expr(rhs, logical, root);
        }
        ExprKind::Assign { target, value, .. } => {
            expr(target, logical, root);
            expr(value, logical, root);
        }
        ExprKind::Range { start, end, .. } => {
            if let Some(s) = start {
                expr(s, logical, root);
            }
            if let Some(t) = end {
                expr(t, logical, root);
            }
        }
        ExprKind::Field { obj, .. } => expr(obj, logical, root),
        ExprKind::Index { obj, index } => {
            expr(obj, logical, root);
            expr(index, logical, root);
        }
        ExprKind::Call { callee, args } => {
            expr(callee, logical, root);
            for a in args {
                expr(a, logical, root);
            }
        }
        ExprKind::MethodCall { recv, args, .. } => {
            expr(recv, logical, root);
            for a in args {
                expr(a, logical, root);
            }
        }
        ExprKind::StructLit { path, fields } => {
            segs(&mut path.segments, logical, root);
            for f in fields {
                expr(&mut f.value, logical, root);
            }
        }
        ExprKind::Array(list) => {
            for x in list {
                expr(x, logical, root);
            }
        }
        ExprKind::Block(b) => block(b, logical, root),
        ExprKind::If { cond, then, else_ } => {
            expr(cond, logical, root);
            block(then, logical, root);
            if let Some(e) = else_ {
                expr(e, logical, root);
            }
        }
        ExprKind::Match { scrutinee, arms } => {
            expr(scrutinee, logical, root);
            for a in arms {
                pat(&mut a.pattern, logical, root);
                if let Some(g) = &mut a.guard {
                    expr(g, logical, root);
                }
                expr(&mut a.body, logical, root);
            }
        }
        ExprKind::While { cond, body } => {
            expr(cond, logical, root);
            block(body, logical, root);
        }
        ExprKind::Loop { body } => block(body, logical, root),
        ExprKind::For { iter, body, .. } => {
            expr(iter, logical, root);
            block(body, logical, root);
        }
        ExprKind::Return(v) | ExprKind::Break(v) => {
            if let Some(x) = v {
                expr(x, logical, root);
            }
        }
        ExprKind::Dict(pairs) => {
            for (k, v) in pairs {
                expr(k, logical, root);
                expr(v, logical, root);
            }
        }
        ExprKind::Closure { params, ret, body } => {
            for p in params {
                if let Some(t) = &mut p.ty {
                    ty(t, logical, root);
                }
            }
            if let Some(t) = ret {
                ty(t, logical, root);
            }
            expr(body, logical, root);
        }
        ExprKind::Cast { expr: x, ty: t } => {
            expr(x, logical, root);
            ty(t, logical, root);
        }
        ExprKind::Has { expr: x, trait_name } => {
            expr(x, logical, root);
            name(trait_name, logical, root);
        }
        _ => {}
    }
}

/// 改写 `::` 分段的路径。
fn segs(v: &mut Vec<String>, logical: &str, root: &str) {
    let (base, used) = split_module_prefix(v, logical, root);
    if used == 0 {
        return;
    }
    let rest = v[used..].to_vec();
    let joined = join_module(&base, &rest, root);
    if joined.is_empty() {
        *v = vec![root.to_string()];
        return;
    }
    // 指向**本模块**的路径写成裸名（`self::g` 在 `a.b` 里就是 `g`）：
    // 本模块的符号表按裸名存，绝对名只有外部表才有。
    if !logical.is_empty()
        && let Some(rest) = joined.strip_prefix(logical)
        && let Some(rest) = rest.strip_prefix('.')
    {
        *v = rest.split('.').map(String::from).collect();
        return;
    }
    *v = joined.split('.').map(String::from).collect();
}

/// 改写字符串形态的路径（`TypeRef.name` / `impl` 的 target / `has Trait`）。
fn name(s: &mut String, logical: &str, root: &str) {
    if !s.contains("::") {
        return;
    }
    let mut v: Vec<String> = s.split("::").map(String::from).collect();
    segs(&mut v, logical, root);
    *s = v.join("::");
}
