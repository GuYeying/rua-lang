//! `ExprKind` 的覆盖护栏。
//!
//! `rua-analysis/src/types.rs::expr` 和 `rua-compile/src/emit.rs::expr` 是两个
//! 并列的 dispatcher：前者定类型，后者发字节码。两者的 `match` 都是穷尽的，
//! 所以**漏掉一个变体不会编译失败** —— 只要在哪里补一条 `_ => ...` 兜底，
//! 新变体就会静默走兜底路径，症状是"类型推成 any"或"字节码少一步"，
//! 而且两条测试都可能是绿的。
//!
//! 这个测试把"两边都必须显式提到每个变体"变成可执行的东西：从 `ast.rs` 读出
//! 变体名单，再从两个文件各自的 `fn expr` 里读出真实出现的 `ExprKind::X`，
//! 比对差集。手写 `_ =>` 兜底会立刻让缺的那个变体露出来。

use std::collections::BTreeSet;
use std::path::Path;

fn read(rel: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("cannot read {}: {e}", p.display()))
}

/// `pub enum ExprKind {` 到下一个顶格 `}` 之间，缩进恰好 4 空格的标识符。
fn variants(src: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut inside = false;
    for line in src.lines() {
        if !inside {
            if line.starts_with("pub enum ExprKind") {
                inside = true;
            }
            continue;
        }
        if line.starts_with('}') {
            break;
        }
        let t = line.trim_start();
        if line.len() - t.len() != 4 {
            continue; // 变体的字段是 8 空格，注释行会被下面的首字符检查挡掉
        }
        let name: String = t
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if name.chars().next().is_some_and(|c| c.is_ascii_uppercase()) {
            out.insert(name);
        }
    }
    out
}

/// `fn expr(&mut self` 起、到下一个缩进 4 空格的 `fn ` 止，这把 `fn expr` 的
/// 函数体限定住，不会把 `expr_assign` 之类的邻居算进来。
fn handled(src: &str) -> BTreeSet<String> {
    let start = src
        .find("\n    fn expr(&mut self")
        .expect("cannot find fn expr(&mut self");
    let rest = &src[start + 1..];
    let end = rest.find("\n    fn ").unwrap_or(rest.len());
    let seg = &rest[..end];

    let mut out = BTreeSet::new();
    let mut i = 0;
    const PREFIX: &str = "ExprKind::";
    while let Some(p) = seg[i..].find(PREFIX) {
        let at = i + p + PREFIX.len();
        let name: String = seg[at..]
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        if !name.is_empty() {
            out.insert(name);
        }
        i = at;
    }
    out
}

#[test]
fn both_dispatchers_cover_every_expr_kind() {
    let all = variants(&read("../rua-syntax/src/ast.rs"));
    assert!(
        all.len() >= 30,
        "variant parsing looks wrong, only {} read: {all:?}",
        all.len()
    );

    for (who, rel) in [
        ("types.rs", "../rua-analysis/src/types.rs"),
        ("emit.rs", "../rua-compile/src/emit.rs"),
    ] {
        let have = handled(&read(rel));
        let missing: Vec<_> = all.difference(&have).collect();
        let extra: Vec<_> = have.difference(&all).collect();
        assert!(
            missing.is_empty(),
            "{who}: fn expr does not match these variants explicitly (probably hidden behind a `_ =>` arm): {missing:?}"
        );
        assert!(
            extra.is_empty(),
            "{who}: fn expr mentions names that are not variants: {extra:?}"
        );
    }
}
