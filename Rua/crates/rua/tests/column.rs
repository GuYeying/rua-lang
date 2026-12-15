//! `column<P>`：列式容器（ADR-090）。
//!
//! 这一组测试盯四件事：
//!
//! 1. **值语义**：`c[i]` 是拷贝，改它不回写 —— 这是列式存储的必然，
//!    也是它和 `array<P>` 唯一会让写错的地方，必须有测试钉住。
//! 2. 行式 ⇄ 列式的往返不丢东西（`to_column` → `to_array`）。
//! 3. `c.map(|p| p.f)` 走**列式快路径**（`fused_runs` 加一，结果与逐元素一致）。
//! 4. 不在快路径上的方法（`filter` / `reduce` / `sort_by`）结果照样对 ——
//!    它们内部先 `to_array()`，语义与行式数组逐位相同。

#![allow(dead_code)]

use std::sync::Arc;

use rua::core::MemoryLoader;
use rua::{Compiler, ExternalSymbols, Vm};

/// 跑一段脚本，返回 `(main 的返回值, 融合次数)`。
fn run(src: &str) -> (String, usize) {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let diags: Vec<String> = graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect();
    assert!(diags.is_empty(), "分析阶段不该报错：{}", diags.join("; "));

    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    let unit = cc
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("编译失败：{}", e.message));

    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));

    let v = vm.call(&unit, "main::main").expect("运行不该失败");
    (vm.display_value(&v), vm.fused_runs)
}

/// 分析阶段的报错也走这条（用于"该报错的地方确实报错"）。
fn diags_of(src: &str) -> Vec<String> {
    let inner = MemoryLoader::new(vec![("main".to_string(), src.to_string())]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    graph
        .modules
        .iter()
        .flat_map(|m| m.diagnostics.iter().map(|d| d.message.clone()))
        .collect()
}

#[test]
fn read_a_field_of_every_row() {
    let (out, fused) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let ps: array<P> = [P { hp: 10, mp: 1 }, P { hp: 20, mp: 2 }, P { hp: 30, mp: 3 }];
    let c: column<P> = ps.to_column();
    let xs = c.map(|p: P| -> int { p.hp });
    xs[0] + xs[1] + xs[2]
}
"#,
    );
    assert_eq!(out, "60");
    assert!(fused >= 1, "`|p| p.hp` 在列上该走快路径");
}

/// 列式快路径的结果必须与行式数组逐位相同 —— 同一段脚本，只换容器。
#[test]
fn column_and_array_agree_on_the_same_map() {
    let body = r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let ps: array<P> = [P { hp: 10, mp: 1 }, P { hp: 20, mp: 2 }, P { hp: 30, mp: 3 }];
    let from_array = ps.map(|p: P| -> int { p.hp });
    let c: column<P> = ps.to_column();
    let from_column = c.map(|p: P| -> int { p.hp });
    let i = 0;
    let acc = 0;
    while i < 3 {
        if from_array[i] != from_column[i] { return -1; }
        acc = acc + from_column[i];
        i = i + 1;
    }
    acc
}
"#;
    let (out, _) = run(body);
    assert_eq!(out, "60");
}

/// 下标读出来是**拷贝**：改它不回写。这是列式存储语义的一部分，不是 bug。
#[test]
fn a_row_read_is_a_copy() {
    let (out, _) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 1 }].to_column();
    let p = c[0];
    p.hp = 99;
    let q = c[0];
    q.hp
}
"#,
    );
    assert_eq!(out, "1", "改拷贝不该影响列里的那一行");
}

/// 写回要用 `c[i] = ...`。
#[test]
fn writing_a_row_back() {
    let (out, _) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 1 }, P { hp: 2 }].to_column();
    let p = c[0];
    p.hp = 42;
    c[0] = p;
    let q = c[0];
    q.hp
}
"#,
    );
    assert_eq!(out, "42");
}

#[test]
fn len_counts_rows_and_push_appends() {
    let (out, _) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 1 }, P { hp: 2 }].to_column();
    c.push(P { hp: 3 });
    let n = c.len();
    let last = c[n - 1];
    n * 10 + last.hp
}
"#,
    );
    assert_eq!(out, "33");
}

/// 往返：`to_column` 再 `to_array`，内容一样。
#[test]
fn round_trip_keeps_every_field() {
    let (out, _) = run(
        r#"
struct P { hp: int, mp: int, alive: bool }

fn main() -> int {
    let ps: array<P> = [P { hp: 1, mp: 2, alive: true }, P { hp: 3, mp: 4, alive: false }];
    let back = ps.to_column().to_array();
    if back[0].hp != 1 { return -1; }
    if back[0].mp != 2 { return -2; }
    if back[0].alive != true { return -3; }
    if back[1].hp != 3 { return -4; }
    if back[1].mp != 4 { return -5; }
    if back[1].alive != false { return -6; }
    back.len()
}
"#,
    );
    assert_eq!(out, "2");
}

/// 不在快路径上的方法：先 `to_array()` 再走原路，结果照样对。
#[test]
fn filter_reduce_sort_by_still_work() {
    let (out, _) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let ps: array<P> = [P { hp: 30 }, P { hp: 10 }, P { hp: 20 }];
    let c: column<P> = ps.to_column();

    let kept = c.filter(|p: P| -> bool { p.hp > 15 });
    let total = c.reduce(0, |a: int, p: P| -> int { a + p.hp });
    let sorted = c.to_array();
    sorted.sort_by(|p: P| -> int { p.hp });

    if kept.len() != 2 { return -1; }
    if total != 60 { return -2; }
    if sorted[0].hp != 10 { return -3; }
    if sorted[2].hp != 30 { return -4; }
    1
}
"#,
    );
    assert_eq!(out, "1");
}

/// 闭包不是"只读一个字段"时不走列式快路径，但结果必须一样。
#[test]
fn a_closure_with_arithmetic_falls_back_instead_of_failing() {
    let (out, fused) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 10 }, P { hp: 20 }].to_column();
    let xs = c.map(|p: P| -> int { p.hp + 1 });
    xs[0] + xs[1]
}
"#,
    );
    assert_eq!(out, "32");
    // 带算术不是"整列拷走"，所以这条不该被记成列式快路径。
    assert_eq!(fused, 0, "带算术的闭包不该算命中列式快路径");
}

/// 混类型的数组不能变成列：列的形状只能有一种。
#[test]
fn a_mixed_array_cannot_become_a_column() {
    let inner = MemoryLoader::new(vec![(
        "main".to_string(),
        r#"
struct P { hp: int }
struct Q { hp: int }

fn main() -> int {
    let xs: array<any> = [P { hp: 1 }, Q { hp: 2 }];
    let c = xs.to_column();
    0
}
"#
        .to_string(),
    )]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    let unit = cc
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("编译失败：{}", e.message));
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let err = vm
        .call(&unit, "main::main")
        .expect_err("混类型的数组不该能变成列");
    assert!(
        err.message.contains("not `P`") || err.message.contains("column"),
        "报错要说清楚是哪一行不对劲：{}",
        err.message
    );
}

/// `column` 必须写一个类型参数 —— 裸 `column` 说不出有哪几列。
#[test]
fn a_bare_column_is_rejected() {
    let ds = diags_of(
        r#"
fn main() -> int {
    let c: column = 0;
    0
}
"#,
    );
    assert!(
        ds.iter().any(|d| d.contains("`column` takes exactly one")),
        "该报裸 `column`：{ds:?}"
    );
}

/// 方法名写错要点出可用清单。
#[test]
fn unknown_column_method_lists_the_available_ones() {
    let ds = diags_of(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [P { hp: 1 }].to_column();
    c.nope();
    0
}
"#,
    );
    assert!(
        ds.iter().any(|d| d.contains("column has no method `nope`")),
        "该报未知方法：{ds:?}"
    );
}

// ---------------------------------------------------------------- 空列 (§6)

/// 空列的形状只能来自标注：`[]` 里没有行，运行期推不出来。
///
/// 这是"逐帧往同一个列里灌数据"的起点 —— 没有它，`push` 之前必须先生造
/// 一个元素、翻成列、再清空，纯属绕路。
#[test]
fn an_empty_column_is_built_from_its_annotation() {
    let (out, _) = run(
        r#"
struct P { hp: int, mp: int }

fn main() -> int {
    let c: column<P> = [];
    if c.len() != 0 { return -1; }
    c.push(P { hp: 7, mp: 1 });
    c.push(P { hp: 8, mp: 2 });
    let last = c[1];
    c.len() * 100 + last.hp * 10 + last.mp
}
"#,
    );
    assert_eq!(out, "282", "2 行 + 第二行 hp=8 mp=2");
}

/// 空列建成之后，类型校验照常 —— 依据是列组自己的 descriptor。
#[test]
fn an_empty_column_still_checks_the_row_type() {
    let inner = MemoryLoader::new(vec![(
        "main".to_string(),
        r#"
struct P { hp: int }
struct Q { hp: int }

fn main() -> int {
    let c: column<P> = [];
    c.push(Q { hp: 1 });
    0
}
"#
        .to_string(),
    )]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    let unit = cc
        .compile_graph(&graph)
        .unwrap_or_else(|e| panic!("编译失败：{}", e.message));
    let mut vm = Vm::new();
    rua::std::install(&mut vm);
    vm.attach_unit(Arc::clone(&unit));
    let err = vm
        .call(&unit, "main::main")
        .expect_err("空列也只能收自己的行类型");
    assert!(
        err.message.contains("not `Q`") || err.message.contains("this column holds"),
        "报错要说清是哪一种类型对不上：{}",
        err.message
    );
}

/// 空列上 `map` 返回空数组：没有行，就没有可拷的列。
#[test]
fn mapping_an_empty_column_gives_an_empty_array() {
    let (out, _) = run(
        r#"
struct P { hp: int }

fn main() -> int {
    let c: column<P> = [];
    let xs = c.map(|p: P| -> int { p.hp });
    xs.len()
}
"#,
    );
    assert_eq!(out, "0");
}

/// 列的形状是"一行有哪些字段"，`int` 没有字段可拆 —— 编译期就该拦。
#[test]
fn a_column_of_a_non_struct_is_rejected() {
    let inner = MemoryLoader::new(vec![(
        "main".to_string(),
        r#"
fn main() -> int {
    let c: column<int> = [];
    0
}
"#
        .to_string(),
    )]);
    let loader = rua::StdLoader::new(Box::new(inner));
    let mut ext = ExternalSymbols::default();
    rua::std::declare(&mut ext);
    let graph = rua::load_module_graph_with("main", &loader, &ext);
    let mut cc = Compiler::new(Box::new(loader));
    for h in rua::std::hosts() {
        cc = cc.with_host(h.name, h.params.len());
    }
    let err = match cc.compile_graph(&graph) {
        Ok(_) => panic!("`column<int>` 建不出列，编译该失败"),
        Err(e) => e,
    };
    assert!(
        err.message.contains("struct row type") || err.message.contains("columns to store"),
        "报错要说清「列需要 struct」：{}",
        err.message
    );
}