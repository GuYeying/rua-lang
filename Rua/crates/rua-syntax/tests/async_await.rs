//! `async fn` / `await expr` 的语法验收（ADR-067 B1）。
//!
//! B1 只承诺"读懂"：这里只验 AST 的形状，不看能不能执行 ——
//! 编译层现在会对 `await` 明确报"还不能执行"，那是 B3 的事。

use rua_syntax::ast::{Expr, ExprKind, Item, Stmt};
use rua_syntax::{parse_expr_source, parse_source};

fn only_fn(src: &str) -> rua_syntax::ast::FnDecl {
    let (m, bag) = parse_source(src);
    assert!(!bag.has_errors(), "不该有诊断：{}", src);
    let mut fns: Vec<_> = m
        .items
        .into_iter()
        .filter_map(|i| match i {
            Item::Fn(f) => Some(f),
            _ => None,
        })
        .collect();
    assert_eq!(fns.len(), 1, "应该有且只有一个函数：{}", src);
    fns.pop().unwrap()
}

fn expr(src: &str) -> Expr {
    let (e, bag) = parse_expr_source(src);
    assert!(!bag.has_errors(), "不该有诊断：{}", src);
    e.expect("应能解析")
}

#[test]
fn async_fn_sets_the_flag() {
    assert!(!only_fn("fn f() {}").is_async);
    assert!(only_fn("async fn f() {}").is_async);
    // `pub async fn` 两个修饰都要认出来
    let f = only_fn("pub async fn f() -> int { return 1; }");
    assert!(f.is_async && f.is_pub);
    // 反过来写不成立：`async pub fn` —— `async` 之后必须是 `fn`。
    // 只要求报错：错误恢复之后留下什么 item 不是这里的契约。
    let (_m, bag) = parse_source("async pub fn f() {}");
    assert!(bag.has_errors());
}

#[test]
fn async_without_fn_is_reported() {
    let (_m, bag) = parse_source("async struct S { }");
    assert!(bag.has_errors(), "`async` 后面不是 `fn` 就该报错");
}

#[test]
fn await_binds_the_primary_only() {
    // `await f(x) + 1` == `(await f(x)) + 1` —— 与 Python 的 await_primary 同一条
    match expr("await f(x) + 1").kind {
        ExprKind::Binary { lhs, rhs, .. } => {
            assert!(matches!(lhs.kind, ExprKind::Await(_)));
            assert!(matches!(rhs.kind, ExprKind::Int(1)));
        }
        other => panic!("顶层应当是二元运算，实际是 {other:?}"),
    }

    // 字段链跟着 primary 一起进 await：`await p.next` 里 `.next` 是操作数的一部分
    match expr("await p.next").kind {
        ExprKind::Await(inner) => assert!(matches!(inner.kind, ExprKind::Field { .. })),
        other => panic!("实际是 {other:?}"),
    }

    // 嵌套调用只 await 外层
    match expr("await f(g(x))").kind {
        ExprKind::Await(inner) => match inner.kind {
            ExprKind::Call { .. } => {}
            other => panic!("操作数应当是调用，实际是 {other:?}"),
        },
        other => panic!("实际是 {other:?}"),
    }
}

#[test]
fn await_without_operand_is_reported() {
    let (e, bag) = parse_expr_source("await");
    assert!(e.is_none());
    assert!(!!bag.has_errors());
    // `await -x` 不是合法写法：await 只接受 primary，不接受一元表达式
    let (e, bag) = parse_expr_source("await -x");
    assert!(e.is_none(), "`await -x` 不该通过");
    assert!(!!bag.has_errors());
}

#[test]
fn await_inside_async_fn_body() {
    let f = only_fn("async fn f() { await g(); }");
    let body = f.body.expect("有函数体");
    assert_eq!(body.stmts.len(), 1);
    match &body.stmts[0] {
        Stmt::Value { expr, .. } => assert!(matches!(expr.kind, ExprKind::Await(_))),
        other => panic!("实际是 {other:?}"),
    }
}
/// `return await f(x)`：`await` 必须能当 `return` 的操作数起头。
///
/// 踩过的坑：`return` 后面用 `can_start_expr()` 判断"有没有值"，而它原来不认
/// `await`，于是 `return` 被当成裸 `return;`，后面的 `await` 变成下一条语句 ——
/// 报"语句之间需要 `;`"。
#[test]
fn return_await_parses() {
    let f = only_fn("async fn f() -> int { return await g(5); }");
    let body = f.body.expect("有函数体");
    match &body.stmts[0] {
        Stmt::Value { expr, .. } => match &expr.kind {
            ExprKind::Return(Some(v)) => assert!(matches!(v.kind, ExprKind::Await(_))),
            other => panic!("实际是 {other:?}"),
        },
        other => panic!("实际是 {other:?}"),
    }
}
